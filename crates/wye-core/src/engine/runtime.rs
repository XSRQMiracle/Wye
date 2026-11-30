mod calibrate;
mod health;
mod routes;
mod snapshot;

use super::calibration::{Calibration, Recording};
use super::streams::*;
use super::*;
use crate::{
    align,
    anchor::Anchor,
    calib,
    gain::slider_to_gain,
    pipeline::*,
    settings::{self, Settings},
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc::{self, Receiver, Sender},
    RwLock,
};
use std::time::Duration;
use wye_platform::*;

const MAX_LATENCY_SECONDS: f64 = 7.;

type StreamResult = Result<Box<dyn Stream>, PlatformError>;
pub(super) enum Message {
    #[cfg(test)]
    Barrier(Sender<EngineSnapshot>),
    Command(EngineCommand),
    Event(PlatformEvent),
    Outputs(u64, Vec<(DeviceId, Result<Output, PlatformError>)>),
    Capture(u64, Result<Capture, PlatformError>),
    Retired,
    Clicks(u64, StreamResult),
    Microphone(u64, StreamResult),
    Measurement(u64, Option<f64>),
}

#[derive(Clone, Copy, PartialEq)]
enum Opening {
    Outputs,
    Capture,
}
struct Pending {
    kind: Opening,
    at: Instant,
    expired: bool,
}
const BASE_JITTER: f64 = 0.008;

struct Timing {
    connected: Instant,
    jitter: f64,
    ring_margin: f64,
    /// Measured minimum buffering for a shared takeover target, including capture phase.
    takeover_buffer: f64,
    open_failures: u32,
    retry_output: Option<Instant>,
    last_fault: Instant,
    changed: Option<Instant>,
    jump: bool,
}
impl Timing {
    fn new(now: Instant) -> Self {
        Self {
            connected: now,
            jitter: BASE_JITTER,
            ring_margin: BASE_JITTER,
            takeover_buffer: 0.,
            open_failures: 0,
            retry_output: None,
            last_fault: now,
            changed: None,
            jump: false,
        }
    }
}

struct State {
    p: Arc<dyn Platform>,
    opts: EngineOptions,
    on_change: SnapshotSink,
    tx: Sender<Message>,
    snapshot: Arc<RwLock<EngineSnapshot>>,
    cap_builder: Builder,
    io: Builder,
    settings: Settings,
    save_at: Option<Instant>,
    devices: Vec<DeviceInfo>,
    default: Option<DeviceId>,
    occupants: BTreeMap<DeviceId, Option<String>>,
    timing: BTreeMap<DeviceId, Timing>,
    status: EngineStatus,
    paused: bool,
    debug: bool,
    events: Vec<PlatformEvent>,
    debounce: Option<Instant>,
    plan: align::AlignPlan,
    notices: Vec<Notice>,
    failures: BTreeMap<DeviceId, String>,
    anchor: Arc<Anchor>,
    cap: Option<Capture>,
    outputs: BTreeMap<DeviceId, Output>,
    cap_format: StreamFormat,
    pending: Option<Pending>,
    closing: usize,
    epoch: u64,
    attempt: u32,
    retry: Option<Instant>,
    active: bool,
    enumeration_pending: bool,
    last_signal: Instant,
    zero_restarted: bool,
    last_debug: Instant,
    last_publish: Instant,
    publication_pending: bool,
    system_gain: f32,
    last_nonzero_blocks: u64,
    started_host: u64,
    clicks: bool,
    click_start: Arc<AtomicU64>,
    click_stream: Option<Box<dyn Stream>>,
    click_pending: bool,
    click_serial: u64,
    train_synced: bool,
    calibration: Option<Calibration>,
    cal_serial: u64,
}

pub(super) fn start(
    p: Arc<dyn Platform>,
    opts: EngineOptions,
    on_change: SnapshotSink,
) -> Result<Engine, crate::Error> {
    let (tx, rx) = mpsc::channel();
    let watch_tx = tx.clone();
    let (settings, _) = settings::load(&opts.settings_path);
    p.set_show_virtual(settings.show_virtual);
    let watch = p.watch(Box::new(move |e| {
        let _ = watch_tx.send(Message::Event(e));
    }))?;
    let now = opts.clock.now();
    let initial = EngineSnapshot {
        status: EngineStatus::Idle,
        devices: vec![],
        notices: vec![],
        policy: settings.policy,
        capture: None,
        calibrating: false,
        settings: Preferences::from(&settings),
    };
    let snapshot = Arc::new(RwLock::new(initial));
    let mut s = State {
        p,
        opts,
        on_change,
        tx: tx.clone(),
        snapshot: snapshot.clone(),
        cap_builder: Builder::new("wye-capture-builder")?,
        io: Builder::new("wye-io-builder")?,
        settings,
        save_at: None,
        devices: vec![],
        default: None,
        occupants: BTreeMap::new(),
        timing: BTreeMap::new(),
        status: EngineStatus::Idle,
        paused: false,
        debug: false,
        events: vec![],
        debounce: None,
        plan: align::AlignPlan {
            mode: Mode::Reference,
            targets: vec![],
            advice: vec![],
        },
        notices: vec![],
        failures: BTreeMap::new(),
        anchor: Arc::new(Anchor::new()),
        cap: None,
        outputs: BTreeMap::new(),
        cap_format: StreamFormat {
            rate: 48_000.,
            block_frames: 256,
        },
        pending: None,
        closing: 0,
        epoch: 0,
        attempt: 0,
        retry: None,
        active: false,
        enumeration_pending: false,
        last_signal: now,
        zero_restarted: false,
        last_debug: now,
        last_publish: now,
        publication_pending: false,
        system_gain: 1.,
        last_nonzero_blocks: 0,
        started_host: 0,
        clicks: false,
        click_start: Arc::new(AtomicU64::new(0)),
        click_stream: None,
        click_pending: false,
        click_serial: 0,
        train_synced: false,
        calibration: None,
        cal_serial: 0,
    };
    let (ready, init) = mpsc::sync_channel(0);
    let thread = std::thread::Builder::new()
        .name("wye-engine".into())
        .spawn(move || {
            let _watch = watch;
            s.refresh();
            s.reconcile();
            s.publish(true);
            let _ = ready.send(());
            s.run(rx);
        })?;
    let _ = init.recv();
    Ok(Engine {
        tx,
        snapshot,
        thread: Some(thread),
    })
}

fn backoff_delay(attempt: u32) -> Duration {
    Duration::from_millis((500u64 << attempt.saturating_sub(1).min(6)).min(30_000))
}

fn ns(s: f64) -> i64 {
    (s * 1e9).round() as i64
}
fn lead(d: &DeviceInfo) -> f64 {
    d.reported_latency
        .total
        .saturating_sub(d.reported_latency.after_timestamp)
        .as_secs_f64()
}
fn format_changed(a: &DeviceInfo, b: &DeviceInfo) -> bool {
    a.nominal_rate != b.nominal_rate
        || a.buffer_frames != b.buffer_frames
        || a.output_channels != b.output_channels
        || a.mode != b.mode
}
fn bt(t: Transport) -> bool {
    matches!(t, Transport::Bluetooth | Transport::BluetoothLe)
}

impl State {
    fn now(&self) -> Instant {
        self.opts.clock.now()
    }
    fn dirty(&mut self) {
        self.save_at = Some(self.now() + Duration::from_secs(1));
    }
    fn notice(&mut self, n: Notice) {
        if !self.notices.contains(&n) {
            self.notices.push(n);
        }
    }
    fn run(&mut self, rx: Receiver<Message>) {
        let mut next = Instant::now() + Duration::from_millis(100);
        loop {
            let manual = self.opts.manual_tick.is_some();
            let timed_audio = self.pending.is_some()
                || self.cap.is_some()
                || self.calibration.is_some()
                || self.closing != 0;
            let deadline = [
                self.debounce,
                self.save_at,
                self.retry,
                self.publication_pending
                    .then_some(self.last_publish + Duration::from_millis(100)),
            ]
            .into_iter()
            .flatten()
            .chain(self.timing.values().filter_map(|t| t.retry_output))
            .min();
            let result = if manual {
                rx.recv_timeout(Duration::from_millis(10))
            } else if timed_audio {
                rx.recv_timeout(next.saturating_duration_since(Instant::now()))
            } else if let Some(at) = deadline {
                rx.recv_timeout(at.saturating_duration_since(self.now()))
            } else {
                rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            };
            match result {
                Ok(Message::Command(EngineCommand::Shutdown))
                | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(msg) => self.message(msg),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            let tick = if let Some(ticks) = &self.opts.manual_tick {
                ticks.try_iter().count() > 0
            } else {
                Instant::now() >= next || deadline.is_some_and(|at| self.now() >= at)
            };
            if tick {
                self.tick();
                next = Instant::now() + Duration::from_millis(100);
            }
            if tick
                || self.now().saturating_duration_since(self.last_publish)
                    >= Duration::from_millis(100)
            {
                self.publish(false);
            }
        }
        drop(rx);
        self.cancel_calibration(None);
        self.retire();
        if self.save_at.is_some() {
            let _ = settings::save(&self.settings, &self.opts.settings_path);
        }
        // Drain both queues before returning so a normal application exit releases its tap.
        // A blocked OS open is allowed to finish independently of the UI.
        let (tx, rx) = mpsc::channel();
        let cap_tx = tx.clone();
        self.cap_builder.run(move || {
            let _ = cap_tx.send(());
        });
        self.io.run(move || {
            let _ = tx.send(());
        });
        for _ in 0..2 {
            if rx.recv_timeout(Duration::from_secs(2)).is_err() {
                break;
            }
        }
    }
    fn refresh(&mut self) {
        let list = match self.p.output_devices() {
            Ok(l) => l,
            Err(e) => {
                self.enumeration_pending = true;
                self.error(e);
                return;
            }
        };
        let def = match self.p.default_output() {
            Ok(d) => d,
            Err(e) => {
                self.enumeration_pending = true;
                self.error(e);
                return;
            }
        };
        let now = self.now();
        self.enumeration_pending = false;
        let mut changed = false;
        let mut reset = def != self.default;
        if let Some(old) = &self.default {
            if reset && self.settings.devices.get(&old.0).is_some_and(|s| s.enabled) {
                self.notice(Notice::FormerDefaultMirrored {
                    device: old.clone(),
                    name: self.name(old),
                });
            }
        }
        let old = std::mem::take(&mut self.devices);
        for d in &old {
            let cur = list.iter().find(|x| x.id == d.id);
            if cur.is_none() {
                self.notice(Notice::DeviceDisconnected {
                    name: d.name.clone(),
                });
                self.timing.remove(&d.id);
                self.occupants.remove(&d.id);
                self.failures.remove(&d.id);
            }
            if cur.is_none_or(|c| format_changed(c, d)) {
                if self.default.as_ref() == Some(&d.id) {
                    reset = true;
                }
                self.remove_output(&d.id);
                self.failures.remove(&d.id);
            }
        }
        for d in &list {
            self.timing
                .entry(d.id.clone())
                .or_insert_with(|| Timing::new(now));
            let r = self
                .settings
                .devices
                .entry(d.id.0.clone())
                .or_insert_with(|| {
                    changed = true;
                    settings::DeviceSettings {
                        enabled: def.as_ref() == Some(&d.id),
                        ..Default::default()
                    }
                });
            if r.name != d.name {
                changed = true;
                r.name = d.name.clone();
            }
            if r.calibrated_reported_ms.is_some_and(|v| {
                (f64::from(v) - d.reported_latency.after_timestamp.as_secs_f64() * 1000.).abs() > 5.
            }) {
                changed = true;
                r.calibrated_latency_ms = None;
                r.calibrated_reported_ms = None;
                r.calibration_provisional = false;
                self.notice(Notice::RecalibrateSuggested {
                    device: d.id.clone(),
                    name: d.name.clone(),
                });
            }
        }
        let topology_changed = old != list || self.default != def;
        if topology_changed && self.calibration.is_some() {
            self.cancel_calibration(Some("cancelled"));
        }
        self.default = def;
        self.devices = list;
        self.system_gain = self.read_system_gain();
        self.notices.retain(|n| !matches!(n, Notice::DeviceDisconnected {name} if self.devices.iter().any(|d|&d.name==name)));
        if reset {
            self.retire();
            self.unblock();
        }
        if changed {
            self.dirty();
        }
        if topology_changed {
            self.failures.clear();
        }
    }
    fn unblock(&mut self) {
        self.attempt = 0;
        self.retry = None;
        self.status = EngineStatus::Idle;
        self.notices
            .retain(|n| !matches!(n, Notice::PermissionNeeded));
    }
    fn error(&mut self, e: PlatformError) {
        self.retire();
        match e {
            PlatformError::PermissionDenied => {
                self.status = EngineStatus::NeedsPermission;
                self.notice(Notice::PermissionNeeded);
            }
            PlatformError::UnsupportedOs(_) => {
                self.status = EngineStatus::Failed {
                    reason: "os_too_old",
                }
            }
            PlatformError::Unsupported("rdp") => {
                self.status = EngineStatus::Failed { reason: "rdp" }
            }
            _ => self.backoff(),
        }
    }
    fn backoff(&mut self) {
        self.attempt = self.attempt.saturating_add(1);
        self.retry = Some(self.now() + backoff_delay(self.attempt));
        self.status = EngineStatus::Recovering {
            attempt: self.attempt,
        };
    }
    fn name(&self, id: &DeviceId) -> String {
        self.settings
            .devices
            .get(&id.0)
            .map_or_else(|| id.0.clone(), |s| s.name.clone())
    }
    fn device(&self, id: &DeviceId) -> Option<&DeviceInfo> {
        self.devices.iter().find(|d| &d.id == id)
    }
    fn after(&self, d: &DeviceInfo) -> f64 {
        self.settings.devices[&d.id.0]
            .calibrated_latency_ms
            .map_or(d.reported_latency.after_timestamp.as_secs_f64(), |v| {
                v as f64 / 1000.
            })
    }
    fn message(&mut self, msg: Message) {
        match msg {
            #[cfg(test)]
            Message::Barrier(reply) => {
                if self
                    .opts
                    .manual_tick
                    .as_ref()
                    .is_some_and(|rx| rx.try_iter().count() > 0)
                {
                    self.tick();
                }
                self.publish(true);
                let _ = reply.send(self.snapshot.read().unwrap().clone());
                return;
            }
            Message::Command(cmd) => {
                self.command(cmd);
                self.reconcile();
                self.publish(false);
                return;
            }
            Message::Event(ev) => {
                self.events.push(ev);
                self.debounce = Some(self.now() + Duration::from_millis(300));
                return;
            }
            Message::Retired => {
                self.closing = self.closing.saturating_sub(1);
            }
            Message::Outputs(epoch, outs) => {
                self.pending = None;
                for (id, r) in outs {
                    match r {
                        Ok(o) if epoch == self.epoch => {
                            if let Some(t) = self.timing.get_mut(&id) {
                                t.open_failures = 0;
                                t.retry_output = None;
                            }
                            self.outputs.insert(id, o);
                        }
                        Ok(o) => self.io.run(move || drop(o)),
                        Err(e) if epoch == self.epoch => {
                            // Keep working devices live while the failed output retries.
                            let now = self.now();
                            if let Some(t) = self.timing.get_mut(&id) {
                                t.open_failures += 1;
                                t.retry_output = Some(now + backoff_delay(t.open_failures));
                            }
                            self.failures.insert(id, e.to_string());
                        }
                        _ => {}
                    }
                }
            }
            Message::Capture(epoch, result) => {
                let expired = self.pending.take().is_some_and(|t| t.expired);
                self.notices.retain(|n| !matches!(n, Notice::CaptureSlow));
                match result {
                    Ok(cap) if epoch == self.epoch && !expired => {
                        let format = cap.stream.format();
                        let changed = format.rate != self.cap_format.rate;
                        self.cap = Some(cap);
                        self.started_host = self.p.now();
                        self.last_signal = self.now();
                        self.last_nonzero_blocks = 0;
                        self.cap_format = format;
                        self.retry = None;
                        self.attempt = 0;
                        if changed {
                            self.retire();
                        }
                    }
                    Ok(cap) => {
                        self.closing += 1;
                        let tx = self.tx.clone();
                        self.cap_builder.run(move || {
                            drop(cap);
                            let _ = tx.send(Message::Retired);
                        });
                    }
                    Err(e) if epoch == self.epoch && !expired => self.error(e),
                    Err(_) => {}
                }
                if expired {
                    self.retire();
                    self.backoff();
                }
            }
            Message::Clicks(serial, result) => {
                if serial == self.click_serial {
                    self.click_pending = false;
                    if let Ok(s) = result {
                        self.click_stream = Some(s);
                    } else {
                        self.clicks = false;
                        self.stop_click_stream();
                    }
                } else if let Ok(s) = result {
                    self.io.run(move || drop(s));
                }
            }
            Message::Microphone(serial, result) => match result {
                Ok(s)
                    if self
                        .calibration
                        .as_ref()
                        .is_some_and(|c| c.serial == serial) =>
                {
                    let c = self.calibration.as_mut().unwrap();
                    c.rate = s.format().rate;
                    c.input = Some(s);
                    c.opening = false;
                }
                Ok(s) => self.io.run(move || drop(s)),
                Err(e)
                    if self
                        .calibration
                        .as_ref()
                        .is_some_and(|c| c.serial == serial) =>
                {
                    let reason = if matches!(e, PlatformError::PermissionDenied) {
                        self.notice(Notice::MicPermissionNeeded);
                        "mic_denied"
                    } else {
                        "no_mic"
                    };
                    self.cancel_calibration(Some(reason));
                }
                Err(_) => {}
            },
            Message::Measurement(serial, value) => self.measurement(serial, value),
        }
        self.reconcile();
        self.advance_calibration();
        self.update_clicks();
        self.publish(false);
    }
    fn command(&mut self, cmd: EngineCommand) {
        use EngineCommand::*;
        match cmd {
            SetEnabled { id, on } => {
                if self.device(&id).is_none() && !self.settings.devices.contains_key(&id.0) {
                    return;
                }
                if on
                    && self.device(&id).is_some()
                    && !self.settings.devices[&id.0].enabled
                    && self
                        .devices
                        .iter()
                        .filter(|d| self.settings.devices[&d.id.0].enabled)
                        .count()
                        >= MAX_OUTPUTS
                {
                    self.notice(Notice::TooManyDevices {
                        max: MAX_OUTPUTS as u8,
                    });
                    return;
                }
                if let Some(s) = self.settings.devices.get_mut(&id.0) {
                    s.enabled = on;
                }
                self.notices.retain(|n| {
                    !matches!(n, Notice::TooManyDevices { .. } | Notice::PermissionNeeded)
                });
                self.failures.remove(&id);
                self.unblock();
            }
            SetVolume { id, volume } => {
                if let Some(s) = self.settings.devices.get_mut(&id.0) {
                    s.volume = volume.clamp(0., 1.);
                }
            }
            SetOffset { id, ms } => {
                if let Some(s) = self.settings.devices.get_mut(&id.0) {
                    s.offset_ms = ms;
                    if self.clicks && self.default.as_ref() == Some(&id) {
                        self.train_synced = false;
                    }
                }
            }
            SetPolicy { policy } => self.settings.policy = policy,
            SetLaunchAtLogin { on } => self.settings.launch_at_login = on,
            SetShowAdvanced { on } => self.settings.show_advanced = on,
            SetHighQuality { on } => self.settings.high_quality = on,
            SetShowVirtual { on } => {
                self.settings.show_virtual = on;
                self.p.set_show_virtual(on);
                self.refresh();
            }
            SetFollowSystemVolume { on } => {
                self.settings.follow_system_volume = on;
                self.system_gain = self.read_system_gain();
            }
            SetShowDebug { on } => self.settings.show_debug = on,
            SetLanguage { tag } => self.settings.language = tag,
            ForgetDevice { id } => {
                if self.device(&id).is_none() {
                    self.settings.devices.remove(&id.0);
                }
            }
            ClearCalibration { id } => {
                if let Some(s) = self.settings.devices.get_mut(&id.0) {
                    s.calibrated_latency_ms = None;
                    s.calibrated_reported_ms = None;
                    s.calibration_provisional = false;
                }
            }
            SetPaused { paused } => {
                if self.paused != paused {
                    self.paused = paused;
                    self.cancel_calibration(Some("cancelled"));
                    self.retire();
                    self.unblock();
                }
                return;
            }
            SetDebugStreaming { on } => {
                self.debug = on;
                self.publish(true);
                return;
            }
            Refresh => {
                self.unblock();
                self.failures.clear();
                self.refresh();
                return;
            }
            MakeDefault { id } => {
                if !self.p.capabilities().can_set_default_output
                    || self.p.set_default_output(&id).is_err()
                {
                    let _ = self.p.open_sound_settings();
                }
                return;
            }
            OpenPermissionSettings => {
                let _ = self.p.open_permission_settings();
                return;
            }
            OpenMicSettings => {
                let _ = self.p.open_microphone_settings();
                return;
            }
            OpenSoundSettings => {
                let _ = self.p.open_sound_settings();
                return;
            }
            AlignmentClicks { on } => {
                self.clicks = on;
                if !on {
                    self.stop_click_stream();
                } else {
                    self.update_clicks();
                }
                return;
            }
            StartCalibration { id } => {
                self.start_calibration(Some(id));
                return;
            }
            CalibrateAll => {
                self.start_calibration(None);
                return;
            }
            ConfirmCalibration => {
                if let Some(c) = &mut self.calibration {
                    c.awaiting_user = false;
                }
                self.notices
                    .retain(|n| !matches!(n, Notice::CalibrationAwaitingStart { .. }));
                return;
            }
            CancelCalibration => {
                self.cancel_calibration(Some("cancelled"));
                return;
            }
            Shutdown => return,
        }
        self.dirty();
    }
    fn stop_click_stream(&mut self) {
        self.click_serial = self.click_serial.wrapping_add(1);
        self.click_pending = false;
        self.train_synced = false;
        self.click_start.store(0, Ordering::Release);
        if let Some(s) = self.click_stream.take() {
            self.io.run(move || drop(s));
        }
        if let Some(c) = &mut self.cap {
            c.pending.push_back(CaptureCmd::InjectClicks {
                start_frame: 0,
                period_frames: 1,
                count: 0,
            });
            c.update();
        }
    }
    fn update_clicks(&mut self) {
        if !self.clicks || self.train_synced || self.cap.is_none() || self.calibration.is_some() {
            return;
        }
        let Some((frame, host)) = self.anchor.read() else {
            return;
        };
        if self.plan.mode == Mode::Reference
            && self.p.capabilities().can_mute_capture
            && self.click_stream.is_none()
        {
            if self.click_pending {
                return;
            }
            let Some(d) = self.default.as_ref().and_then(|id| self.device(id)) else {
                return;
            };
            let (p, id, tx, serial) = (
                self.p.clone(),
                d.id.clone(),
                self.tx.clone(),
                self.click_serial,
            );
            let cfg = OutputConfig {
                preferred_block_frames: d.buffer_frames,
            };
            let handler = ClickRenderer {
                rate: d.nominal_rate,
                start: self.click_start.clone(),
            };
            self.click_pending = true;
            self.io.run(move || {
                let _ = tx.send(Message::Clicks(
                    serial,
                    p.open_output(&id, cfg, Box::new(handler)),
                ));
            });
            return;
        }
        let rate = self.cap_format.rate;
        let reference_offset = self
            .default
            .as_ref()
            .and_then(|d| self.settings.devices.get(&d.0))
            .map_or(0., |s| s.offset_ms as f64);
        self.click_start.store(
            (host as f64 + 500_000_000. + reference_offset * 1e6).max(1.) as u64,
            Ordering::Release,
        );
        let c = self.cap.as_mut().unwrap();
        c.pending.push_back(CaptureCmd::InjectClicks {
            start_frame: frame + (rate / 2.).round() as u64,
            period_frames: rate.round() as u64,
            count: u32::MAX,
        });
        c.update();
        self.train_synced = true;
    }
}
