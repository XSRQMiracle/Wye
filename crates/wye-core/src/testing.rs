//! Test doubles for the engine: an in-memory [`FakePlatform`] whose streams are driven
//! synchronously by the test, and a [`ManualClock`] that only moves when told to.
//!
//! Available with the `testing` feature (and in this crate's own unit tests).

use crate::engine::Clock;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use wye_platform::{
    Capabilities, CaptureConfig, CaptureHandler, CaptureInfo, DeviceId, DeviceInfo, DeviceMode,
    EventSink, HostNanos, InputHandler, OutputConfig, PermissionState, Platform, PlatformError,
    PlatformEvent, RenderHandler, RenderInfo, ReportedLatency, Stream, StreamFormat,
    TimestampQuality, Transport, WatchGuard,
};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Clock for deterministic tests: starts at the moment of creation and advances only through
/// [`ManualClock::advance`].
pub struct ManualClock {
    base: Instant,
    offset: Mutex<Duration>,
}

impl ManualClock {
    pub fn new() -> Arc<ManualClock> {
        Arc::new(ManualClock {
            base: Instant::now(),
            offset: Mutex::new(Duration::ZERO),
        })
    }
    pub fn advance(&self, d: Duration) {
        *lock(&self.offset) += d;
    }
    /// Time advanced so far.
    pub fn elapsed(&self) -> Duration {
        *lock(&self.offset)
    }
    /// Host time matching [`ManualClock::elapsed`] (offset by 1 s so it is never 0).
    pub fn host_ns(&self) -> HostNanos {
        1_000_000_000 + self.elapsed().as_nanos() as u64
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.base + self.elapsed()
    }
}

/// One entry of the fake's call log, in call order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenRecord {
    /// `open_capture` was called (`ok` = it returned a stream).
    Capture {
        mute: bool,
        ok: bool,
    },
    Output {
        id: DeviceId,
        ok: bool,
    },
    Input {
        id: DeviceId,
        ok: bool,
    },
    /// A stream was dropped.
    CloseCapture,
    CloseOutput(DeviceId),
    CloseInput(DeviceId),
    SetDefault(DeviceId),
}

type Live<H> = Arc<Mutex<Vec<(u64, DeviceId, Box<H>)>>>;

/// In-memory platform. Streams store their handlers; the test runs the callbacks with
/// [`FakePlatform::drive_capture`], [`FakePlatform::drive_render`] and
/// [`FakePlatform::drive_input`].
pub struct FakePlatform {
    pub devices: Mutex<Vec<DeviceInfo>>,
    pub default: Mutex<Option<DeviceId>>,
    /// Devices returned by `calibration_inputs`.
    pub inputs: Mutex<Vec<DeviceInfo>>,
    pub sink: Mutex<Option<EventSink>>,
    /// Every open/close call, in order.
    pub opened: Arc<Mutex<Vec<OpenRecord>>>,
    /// Clock time (`ManualClock::elapsed`) of every `open_capture` call.
    pub capture_attempts: Mutex<Vec<Duration>>,
    /// Error returned by the next `open_*` call of any kind.
    pub fail_next: Mutex<Option<PlatformError>>,
    /// Number of upcoming `open_capture` calls that fail with an OS error.
    pub fail_captures: Mutex<u32>,
    /// `open_capture` blocks this long (measured on the attached [`ManualClock`] when there is
    /// one, otherwise real time) before returning.
    pub block_capture: Mutex<Option<Duration>>,
    pub caps: Mutex<Capabilities>,
    /// `Denied` makes `open_capture` fail with `PermissionDenied`.
    pub capture_permission: Mutex<PermissionState>,
    pub mic_permission: Mutex<PermissionState>,
    pub volumes: Mutex<HashMap<DeviceId, (f32, bool)>>,
    /// Format reported by capture streams.
    pub capture_format: Mutex<StreamFormat>,
    pub input_latency: Mutex<Duration>,
    clock: Option<Arc<ManualClock>>,
    captures: Live<dyn CaptureHandler>,
    outputs: Live<dyn RenderHandler>,
    input_streams: Live<dyn InputHandler>,
    next_stream: AtomicU64,
}

/// A plain output device description for tests.
pub fn device(id: &str, transport: Transport, rate: f64, after_ms: f64) -> DeviceInfo {
    DeviceInfo {
        id: DeviceId(id.into()),
        name: id.to_string(),
        transport,
        nominal_rate: rate,
        output_channels: 2,
        mode: DeviceMode::Normal,
        reported_latency: ReportedLatency {
            after_timestamp: Duration::from_secs_f64(after_ms / 1e3),
            total: Duration::from_secs_f64((after_ms + 11.0) / 1e3),
        },
        physical_group: None,
        can_be_default: true,
        buffer_frames: 512,
        busy: false,
    }
}

impl FakePlatform {
    /// Fake with the given devices; `default` is the system default output. Capture can mute
    /// (takeover available) and permissions are granted.
    pub fn new(devices: Vec<DeviceInfo>, default: Option<&str>) -> FakePlatform {
        FakePlatform {
            devices: Mutex::new(devices),
            default: Mutex::new(default.map(|d| DeviceId(d.into()))),
            inputs: Mutex::new(Vec::new()),
            sink: Mutex::new(None),
            opened: Arc::new(Mutex::new(Vec::new())),
            capture_attempts: Mutex::new(Vec::new()),
            fail_next: Mutex::new(None),
            fail_captures: Mutex::new(0),
            block_capture: Mutex::new(None),
            caps: Mutex::new(Capabilities {
                can_mute_capture: true,
                can_set_default_output: true,
                device_timestamps: true,
            }),
            capture_permission: Mutex::new(PermissionState::Unknown),
            mic_permission: Mutex::new(PermissionState::Granted),
            volumes: Mutex::new(HashMap::new()),
            capture_format: Mutex::new(StreamFormat {
                rate: 48_000.0,
                block_frames: 256,
            }),
            input_latency: Mutex::new(Duration::from_millis(5)),
            clock: None,
            captures: Arc::new(Mutex::new(Vec::new())),
            outputs: Arc::new(Mutex::new(Vec::new())),
            input_streams: Arc::new(Mutex::new(Vec::new())),
            next_stream: AtomicU64::new(1),
        }
    }

    /// Uses `clock` for `now()` and for `block_capture`.
    pub fn with_clock(mut self, clock: Arc<ManualClock>) -> FakePlatform {
        self.clock = Some(clock);
        self
    }

    /// Injects a platform event as the OS adapter would.
    pub fn emit(&self, ev: PlatformEvent) {
        if let Some(sink) = lock(&self.sink).as_ref() {
            sink(ev);
        }
    }

    /// Changes the default device and emits `DefaultOutputChanged`.
    pub fn set_default(&self, id: Option<&str>) {
        let id = id.map(|d| DeviceId(d.into()));
        *lock(&self.default) = id.clone();
        self.emit(PlatformEvent::DefaultOutputChanged(id));
    }

    /// Replaces the device list and emits `DevicesChanged`.
    pub fn set_devices(&self, devices: Vec<DeviceInfo>) {
        *lock(&self.devices) = devices;
        self.emit(PlatformEvent::DevicesChanged);
    }

    pub fn set_volume(&self, id: &str, scalar: f32, muted: bool) {
        lock(&self.volumes).insert(DeviceId(id.into()), (scalar, muted));
    }

    /// Snapshot of the call log.
    pub fn log(&self) -> Vec<OpenRecord> {
        lock(&self.opened).clone()
    }
    pub fn clear_log(&self) {
        lock(&self.opened).clear();
    }

    /// Number of live capture streams.
    pub fn live_captures(&self) -> usize {
        lock(&self.captures).len()
    }
    /// Devices with a live output stream (one entry per stream, in open order).
    pub fn live_outputs(&self) -> Vec<DeviceId> {
        lock(&self.outputs)
            .iter()
            .map(|(_, id, _)| id.clone())
            .collect()
    }
    pub fn live_inputs(&self) -> Vec<DeviceId> {
        lock(&self.input_streams)
            .iter()
            .map(|(_, id, _)| id.clone())
            .collect()
    }

    /// Runs the capture callback of every live capture stream with `frames` frames of silence.
    pub fn drive_capture(&self, frames: usize, host_ns: HostNanos) {
        let buf = vec![0.0f32; frames * 2];
        self.drive_capture_with(&buf, host_ns);
    }

    /// Runs the capture callbacks with the given interleaved stereo block.
    pub fn drive_capture_with(&self, stereo: &[f32], host_ns: HostNanos) {
        let info = CaptureInfo {
            host_time: host_ns,
            quality: TimestampQuality::Device,
            discontinuity: false,
        };
        for (_, _, h) in lock(&self.captures).iter_mut() {
            h.on_capture(stereo, &info);
        }
    }

    /// Runs the render callback of every live output stream of `id` for `frames` frames and
    /// returns the interleaved stereo output of the most recently opened one (empty when the
    /// device has no stream).
    pub fn drive_render(&self, id: &DeviceId, frames: usize, host_ns: HostNanos) -> Vec<f32> {
        let after = lock(&self.devices)
            .iter()
            .find(|d| &d.id == id)
            .map(|d| d.reported_latency.after_timestamp)
            .unwrap_or_default();
        let info = RenderInfo {
            host_time: host_ns,
            quality: TimestampQuality::Device,
            discontinuity: false,
            after_timestamp: after,
        };
        let mut last = Vec::new();
        for (_, sid, h) in lock(&self.outputs).iter_mut() {
            if sid == id {
                let mut buf = vec![0.0f32; frames * 2];
                h.on_render(&mut buf, &info);
                last = buf;
            }
        }
        last
    }

    /// Runs the input callback of every live input stream of `id`.
    pub fn drive_input(&self, id: &DeviceId, mono: &[f32], host_ns: HostNanos) {
        let info = CaptureInfo {
            host_time: host_ns,
            quality: TimestampQuality::Device,
            discontinuity: false,
        };
        for (_, sid, h) in lock(&self.input_streams).iter_mut() {
            if sid == id {
                h.on_input(mono, &info);
            }
        }
    }

    fn take_failure(&self) -> Option<PlatformError> {
        lock(&self.fail_next).take()
    }

    fn device_info(&self, id: &DeviceId) -> Option<DeviceInfo> {
        lock(&self.devices).iter().find(|d| &d.id == id).cloned()
    }

    fn wait_blocked(&self) {
        let Some(d) = *lock(&self.block_capture) else {
            return;
        };
        match &self.clock {
            Some(c) => {
                let until = c.elapsed() + d;
                while c.elapsed() < until && lock(&self.block_capture).is_some() {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            None => std::thread::sleep(d),
        }
    }

    fn stream<H: ?Sized + Send + 'static>(
        &self,
        reg: &Live<H>,
        id: DeviceId,
        handler: Box<H>,
        format: StreamFormat,
        close: OpenRecord,
    ) -> Box<dyn Stream> {
        let sid = self.next_stream.fetch_add(1, Ordering::Relaxed);
        lock(reg).push((sid, id, handler));
        let reg = reg.clone();
        let log = self.opened.clone();
        Box::new(FakeStream {
            format,
            on_drop: Some(Box::new(move || {
                let removed = {
                    let mut g = lock(&reg);
                    g.iter()
                        .position(|(s, _, _)| *s == sid)
                        .map(|i| g.remove(i))
                };
                drop(removed);
                lock(&log).push(close);
            })),
        })
    }
}

struct FakeStream {
    format: StreamFormat,
    on_drop: Option<Box<dyn FnOnce() + Send>>,
}

impl Stream for FakeStream {
    fn format(&self) -> StreamFormat {
        self.format
    }
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        if let Some(f) = self.on_drop.take() {
            f();
        }
    }
}

struct FakeWatch;
impl WatchGuard for FakeWatch {}

impl Platform for FakePlatform {
    fn capabilities(&self) -> Capabilities {
        *lock(&self.caps)
    }
    fn output_devices(&self) -> Result<Vec<DeviceInfo>, PlatformError> {
        Ok(lock(&self.devices).clone())
    }
    fn default_output(&self) -> Result<Option<DeviceId>, PlatformError> {
        Ok(lock(&self.default).clone())
    }
    fn set_default_output(&self, id: &DeviceId) -> Result<(), PlatformError> {
        lock(&self.opened).push(OpenRecord::SetDefault(id.clone()));
        self.set_default(Some(&id.0));
        Ok(())
    }
    fn calibration_inputs(&self) -> Result<Vec<DeviceInfo>, PlatformError> {
        Ok(lock(&self.inputs).clone())
    }
    fn watch(&self, sink: EventSink) -> Result<Box<dyn WatchGuard>, PlatformError> {
        *lock(&self.sink) = Some(sink);
        Ok(Box::new(FakeWatch))
    }
    fn capture_permission(&self) -> PermissionState {
        *lock(&self.capture_permission)
    }
    fn open_permission_settings(&self) -> Result<(), PlatformError> {
        Ok(())
    }
    fn open_microphone_settings(&self) -> Result<(), PlatformError> {
        Ok(())
    }
    fn open_sound_settings(&self) -> Result<(), PlatformError> {
        Ok(())
    }
    fn open_capture(
        &self,
        cfg: CaptureConfig,
        handler: Box<dyn CaptureHandler>,
    ) -> Result<Box<dyn Stream>, PlatformError> {
        let at = self.clock.as_ref().map(|c| c.elapsed()).unwrap_or_default();
        lock(&self.capture_attempts).push(at);
        self.wait_blocked();
        let fail = self.take_failure().or_else(|| {
            if *lock(&self.capture_permission) == PermissionState::Denied {
                return Some(PlatformError::PermissionDenied);
            }
            let mut n = lock(&self.fail_captures);
            if *n > 0 {
                *n -= 1;
                return Some(PlatformError::Os {
                    call: "fake_open_capture",
                    code: -1,
                });
            }
            None
        });
        lock(&self.opened).push(OpenRecord::Capture {
            mute: cfg.mute_original,
            ok: fail.is_none(),
        });
        if let Some(e) = fail {
            return Err(e);
        }
        let format = *lock(&self.capture_format);
        Ok(self.stream(
            &self.captures,
            DeviceId("capture".into()),
            handler,
            format,
            OpenRecord::CloseCapture,
        ))
    }
    fn open_output(
        &self,
        id: &DeviceId,
        _cfg: OutputConfig,
        handler: Box<dyn RenderHandler>,
    ) -> Result<Box<dyn Stream>, PlatformError> {
        let info = self.device_info(id);
        let fail = self.take_failure().or_else(|| match &info {
            None => Some(PlatformError::DeviceNotFound(id.clone())),
            Some(d) if d.busy => Some(PlatformError::DeviceBusy(id.clone())),
            Some(_) => None,
        });
        lock(&self.opened).push(OpenRecord::Output {
            id: id.clone(),
            ok: fail.is_none(),
        });
        if let Some(e) = fail {
            return Err(e);
        }
        let d = info.expect("checked above");
        let format = StreamFormat {
            rate: d.nominal_rate,
            block_frames: d.buffer_frames,
        };
        Ok(self.stream(
            &self.outputs,
            id.clone(),
            handler,
            format,
            OpenRecord::CloseOutput(id.clone()),
        ))
    }
    fn open_input(
        &self,
        id: &DeviceId,
        handler: Box<dyn InputHandler>,
    ) -> Result<Box<dyn Stream>, PlatformError> {
        let info = lock(&self.inputs).iter().find(|d| &d.id == id).cloned();
        let fail = self.take_failure().or_else(|| match &info {
            None => Some(PlatformError::DeviceNotFound(id.clone())),
            Some(_) => None,
        });
        lock(&self.opened).push(OpenRecord::Input {
            id: id.clone(),
            ok: fail.is_none(),
        });
        if let Some(e) = fail {
            return Err(e);
        }
        let d = info.expect("checked above");
        let format = StreamFormat {
            rate: d.nominal_rate,
            block_frames: d.buffer_frames,
        };
        Ok(self.stream(
            &self.input_streams,
            id.clone(),
            handler,
            format,
            OpenRecord::CloseInput(id.clone()),
        ))
    }
    fn input_latency(&self, _id: &DeviceId) -> Result<Duration, PlatformError> {
        Ok(*lock(&self.input_latency))
    }
    fn output_volume(&self, id: &DeviceId) -> Option<(f32, bool)> {
        lock(&self.volumes).get(id).copied()
    }
    fn microphone_permission(&self) -> PermissionState {
        *lock(&self.mic_permission)
    }
    fn now(&self) -> HostNanos {
        match &self.clock {
            Some(c) => c.host_ns(),
            None => {
                static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
                let s = *START.get_or_init(Instant::now);
                1_000_000_000 + s.elapsed().as_nanos() as u64
            }
        }
    }
}
