use super::*;
use crate::testing::{device, FakePlatform, ManualClock, OpenRecord};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc,
};
use std::time::Duration;
use wye_platform::*;

struct Rig {
    engine: Option<Engine>,
    fake: Arc<FakePlatform>,
    clock: Arc<ManualClock>,
    tick: mpsc::Sender<()>,
    dir: PathBuf,
}

impl Rig {
    fn new() -> Self {
        static ID: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wye-engine-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        let clock = ManualClock::new();
        let fake = Arc::new(
            FakePlatform::new(
                vec![
                    device("speakers", Transport::BuiltIn, 48_000., 85.),
                    device("headphones", Transport::Usb, 48_000., 4.),
                ],
                Some("speakers"),
            )
            .with_clock(clock.clone()),
        );
        let (tick, rx) = mpsc::channel();
        let engine = Engine::start(
            fake.clone(),
            EngineOptions {
                settings_path: dir.join("settings.json"),
                clock: clock.clone(),
                manual_tick: Some(rx),
            },
            Box::new(|_| {}),
        )
        .unwrap();
        Self {
            engine: Some(engine),
            fake,
            clock,
            tick,
            dir,
        }
    }
    fn send(&self, c: EngineCommand) {
        self.engine.as_ref().unwrap().send(c);
    }
    fn enable(&self, on: bool) {
        self.send(EngineCommand::SetEnabled {
            id: DeviceId("headphones".into()),
            on,
        });
    }
    fn sync(&self) -> EngineSnapshot {
        let (tx, rx) = mpsc::channel();
        self.engine
            .as_ref()
            .unwrap()
            .tx
            .send(runtime::Message::Barrier(tx))
            .unwrap();
        rx.recv_timeout(Duration::from_secs(4)).unwrap()
    }
    fn step(&self, ms: u64) -> EngineSnapshot {
        self.clock.advance(Duration::from_millis(ms));
        self.tick.send(()).unwrap();
        self.sync()
    }
    fn until(&self, pred: impl Fn(&EngineSnapshot) -> bool) -> EngineSnapshot {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let s = self.sync();
            if pred(&s) {
                return s;
            }
            assert!(
                Instant::now() < deadline,
                "engine status {:?}, notices {:?}, stream log {:?}",
                s.status,
                s.notices,
                self.fake.log()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn audio(&self) {
        let host = self.clock.host_ns();
        self.fake.drive_capture(256, host);
        for id in self.fake.live_outputs() {
            self.fake.drive_render(&id, 256, host);
        }
    }
    fn running(&self) {
        self.until(|s| matches!(s.status, EngineStatus::Running { .. }));
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        *self.fake.block_capture.lock().unwrap() = None;
        drop(self.engine.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn permission_refusal_releases_outputs_and_waits_for_user() {
    let r = Rig::new();
    assert!(r.fake.log().is_empty());
    *r.fake.capture_permission.lock().unwrap() = PermissionState::Denied;
    r.enable(true);
    let s = r.until(|s| s.status == EngineStatus::NeedsPermission);
    assert!(s.notices.contains(&Notice::PermissionNeeded));
    r.step(4000);
    assert_eq!(r.fake.capture_attempts.lock().unwrap().len(), 1);
    *r.fake.capture_permission.lock().unwrap() = PermissionState::Granted;
    r.send(EngineCommand::Refresh);
    r.running();
    assert!(!r.sync().notices.contains(&Notice::PermissionNeeded));
}

#[test]
fn slow_capture_keeps_control_responsive_and_ignores_stale_opens() {
    let r = Rig::new();
    *r.fake.block_capture.lock().unwrap() = Some(Duration::from_secs(5));
    r.enable(true);
    r.until(|_| !r.fake.capture_attempts.lock().unwrap().is_empty());
    let s = r.step(3000);
    assert!(s.notices.contains(&Notice::CaptureSlow));
    r.send(EngineCommand::SetVolume {
        id: DeviceId("headphones".into()),
        volume: 0.42,
    });
    assert_eq!(r.sync().devices[1].volume, Some(0.42));
    r.send(EngineCommand::SetPaused { paused: true });
    assert_eq!(r.sync().status, EngineStatus::Paused);
    r.step(2000);
    r.until(|_| r.fake.log().contains(&OpenRecord::CloseCapture));
    assert!(r.fake.live_outputs().is_empty());
    assert_eq!(r.fake.capture_attempts.lock().unwrap().len(), 1);
}
#[test]
fn capture_failure_uses_exponential_backoff_until_recovery() {
    let r = Rig::new();
    *r.fake.fail_captures.lock().unwrap() = 8;
    r.enable(true);
    for (n, delay) in [500, 1000, 2000, 4000, 8000, 16000, 30000, 30000]
        .into_iter()
        .enumerate()
    {
        r.until(|s| {
            s.status
                == EngineStatus::Recovering {
                    attempt: n as u32 + 1,
                }
        });
        r.step(delay - 1);
        assert_eq!(r.fake.capture_attempts.lock().unwrap().len(), n + 1);
        r.step(1);
    }
    r.running();
    assert_eq!(r.fake.capture_attempts.lock().unwrap().len(), 9);
}
#[test]
fn unplug_and_replug_restore_the_selection() {
    let r = Rig::new();
    r.enable(true);
    r.running();
    let original = r.fake.devices.lock().unwrap().clone();
    r.fake.set_devices(vec![original[0].clone()]);
    r.sync();
    r.step(300);
    let s = r.until(|s| s.status == EngineStatus::Idle);
    assert!(s
        .devices
        .iter()
        .any(|d| d.id.0 == "headphones" && d.enabled && d.state == DeviceState::Absent));
    r.fake.set_devices(original);
    r.sync();
    r.step(300);
    r.running();
    let s = r.sync();
    assert!(s
        .devices
        .iter()
        .any(|d| d.id.0 == "headphones" && d.enabled && d.state == DeviceState::Playing));
    assert!(!s
        .notices
        .iter()
        .any(|n| matches!(n, Notice::DeviceDisconnected { .. })));
}
#[test]
fn default_event_burst_rebuilds_once_and_keeps_previous_default_selected() {
    let r = Rig::new();
    r.enable(true);
    r.running();
    r.fake.clear_log();
    let mut list = r.fake.devices.lock().unwrap().clone();
    list.push(device("new", Transport::Usb, 48_000., 120.));
    r.fake.set_devices(list);
    for _ in 0..10 {
        r.fake.set_default(Some("new"));
    }
    r.sync();
    r.step(299);
    assert!(r.fake.log().is_empty());
    r.step(1);
    let s =
        r.until(|s| matches!(s.status, EngineStatus::Running { .. }) && s.devices[0].id.0 == "new");
    assert!(s.devices[0].enabled);
    assert!(s.devices.iter().any(|d| d.id.0 == "speakers" && d.enabled));
    assert!(s
        .notices
        .iter()
        .any(|n| matches!(n,Notice::FormerDefaultMirrored{device,..} if device.0=="speakers")));
    for _ in 0..10 {
        r.fake.emit(PlatformEvent::DevicesChanged);
    }
    r.sync();
    r.audio();
    r.step(300);
    let log = r.fake.log();
    assert_eq!(
        log.iter()
            .filter(|e| matches!(e, OpenRecord::Capture { .. }))
            .count(),
        1,
        "{log:?}"
    );
    let closed = log
        .iter()
        .position(|e| matches!(e, OpenRecord::CloseCapture))
        .unwrap();
    let output = log
        .iter()
        .position(|e| matches!(e, OpenRecord::Output { .. }))
        .unwrap();
    let opened = log
        .iter()
        .position(|e| matches!(e, OpenRecord::Capture { .. }))
        .unwrap();
    assert!(closed < output && output < opened, "{log:?}");
}
#[test]
fn microphone_permission_and_windows_confirmation_precede_input() {
    let r = Rig::new();
    *r.fake.mic_permission.lock().unwrap() = PermissionState::Denied;
    r.send(EngineCommand::CalibrateAll);
    assert!(r.sync().notices.contains(&Notice::MicPermissionNeeded));
    *r.fake.mic_permission.lock().unwrap() = PermissionState::Granted;
    r.fake
        .inputs
        .lock()
        .unwrap()
        .push(device("headset_mic", Transport::Bluetooth, 48_000., 5.));
    r.send(EngineCommand::CalibrateAll);
    assert!(r.sync().notices.iter().any(|n| matches!(
        n,
        Notice::CalibrationFailed {
            reason: "no_mic",
            ..
        }
    )));
    r.fake
        .inputs
        .lock()
        .unwrap()
        .push(device("mic", Transport::BuiltIn, 48_000., 5.));
    r.fake.caps.lock().unwrap().can_mute_capture = false;
    r.send(EngineCommand::CalibrateAll);
    assert!(r
        .sync()
        .notices
        .iter()
        .any(|n| matches!(n, Notice::CalibrationAwaitingStart { .. })));
    assert!(r.fake.log().is_empty());
    r.send(EngineCommand::ConfirmCalibration);
    r.sync();
    r.step(100);
    r.until(|_| !r.fake.live_inputs().is_empty());
    assert_eq!(r.fake.live_inputs(), vec![DeviceId("mic".into())]);
    r.send(EngineCommand::CancelCalibration);
    let s = r.sync();
    assert!(!s.calibrating);
    assert!(s.notices.iter().any(|n| matches!(
        n,
        Notice::CalibrationFailed {
            reason: "cancelled",
            ..
        }
    )));
}

#[test]
fn all_sweeps_measure_relative_delay_and_restore_the_reference_path() {
    use std::collections::VecDeque;
    let r = Rig::new();
    r.fake
        .inputs
        .lock()
        .unwrap()
        .push(device("microphone", Transport::BuiltIn, 48_000., 5.));
    r.send(EngineCommand::SetPolicy {
        policy: AlignPolicy::PreferReference,
    });
    r.enable(true);
    r.running();
    r.send(EngineCommand::CalibrateAll);
    r.sync();
    r.step(100);
    r.until(|_| !r.fake.live_inputs().is_empty());
    let mut delay = VecDeque::from(vec![0f32; 480]);
    let mic = DeviceId("microphone".into());
    // One device's acoustic path adds exactly 10 ms to the same microphone clock.
    let mut done = None;
    for n in 0..6000 {
        let host = r.clock.host_ns();
        r.fake.drive_capture(480, host);
        let mut recording = [0.; 480];
        for id in r.fake.live_outputs() {
            let output = r.fake.drive_render(&id, 480, host);
            if id.0 == "headphones" {
                for (dst, lr) in recording.iter_mut().zip(output.chunks_exact(2)) {
                    *dst += delay.pop_front().unwrap();
                    delay.push_back(lr[0]);
                }
            } else {
                for (dst, lr) in recording.iter_mut().zip(output.chunks_exact(2)) {
                    *dst += lr[0];
                }
            }
        }
        r.fake.drive_input(&mic, &recording, host);
        r.clock.advance(Duration::from_millis(10));
        if n % 10 == 0 {
            let s = r.step(0);
            if !s.calibrating {
                done = Some(s);
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let s = done.expect("calibration finished");
    let h = s.devices.iter().find(|d| d.id.0 == "headphones").unwrap();
    assert!(h.calibrated, "{:?}", s.notices);
    assert!(
        (h.calibrated_latency_ms.unwrap() - 95.).abs() < 0.1,
        "{h:?}"
    );
    r.running();
    assert!(r.fake.live_inputs().is_empty());
    assert_eq!(r.fake.live_outputs(), vec![DeviceId("headphones".into())]);
    assert!(r.fake.log().contains(&OpenRecord::Capture {
        mute: true,
        ok: true
    }));
}
#[test]
fn quality_swap_and_recoverable_output_failure_keep_the_system_route() {
    let r = Rig::new();
    *r.fake.fail_next.lock().unwrap() =
        Some(PlatformError::DeviceBusy(DeviceId("headphones".into())));
    r.enable(true);
    r.until(|s| matches!(s.status, EngineStatus::Recovering { .. }));
    r.step(500);
    r.running();
    r.fake.clear_log();
    r.send(EngineCommand::SetHighQuality { on: true });
    r.sync();
    r.audio();
    assert!(r.fake.log().is_empty());
    assert!(r.sync().settings.high_quality);
}
#[test]
fn reference_clicks_are_scheduled_on_the_host_clock_without_allocating() {
    use super::streams::ClickRenderer;
    let mut clicks = ClickRenderer {
        start: Arc::new(AtomicU64::new(1_000_000_000)),
        rate: 48_000.,
    };
    let mut out = [0.; 512];
    let info = RenderInfo {
        host_time: 999_000_000,
        quality: TimestampQuality::Device,
        discontinuity: false,
        after_timestamp: Duration::ZERO,
    };
    let (_, allocs) = crate::test_alloc::count_allocs(|| clicks.on_render(&mut out, &info));
    assert_eq!(allocs, 0);
    assert!(out[..96].iter().all(|v| *v == 0.));
    assert!(out[96..288].iter().any(|v| v.abs() > 0.4));
    assert!(out[288..].iter().all(|v| *v == 0.));
}

#[test]
fn timed_out_capture_finishes_before_the_next_attempt_and_backoff_starts_on_return() {
    let r = Rig::new();
    *r.fake.block_capture.lock().unwrap() = Some(Duration::from_secs(65));
    r.enable(true);
    r.until(|_| !r.fake.capture_attempts.lock().unwrap().is_empty());
    let s = r.step(60_000);
    assert!(matches!(s.status, EngineStatus::Recovering { .. }));
    r.step(4900);
    assert_eq!(r.fake.capture_attempts.lock().unwrap().len(), 1);
    *r.fake.block_capture.lock().unwrap() = None;
    r.until(|_| r.fake.log().contains(&OpenRecord::CloseCapture));
    r.step(499);
    assert_eq!(r.fake.capture_attempts.lock().unwrap().len(), 1);
    r.step(1);
    r.running();
    assert_eq!(
        r.fake.capture_attempts.lock().unwrap()[1],
        Duration::from_millis(65_400)
    );
}

#[test]
fn measured_callback_lead_is_accounted_for_once() {
    let r = Rig::new();
    let mut devices = r.fake.devices.lock().unwrap().clone();
    devices[0].reported_latency.after_timestamp = Duration::from_millis(8);
    r.fake.set_devices(devices);
    r.sync();
    r.step(300);
    r.send(EngineCommand::SetPolicy {
        policy: AlignPolicy::PreferReference,
    });
    r.send(EngineCommand::SetDebugStreaming { on: true });
    r.enable(true);
    r.running();
    let id = DeviceId("headphones".into());
    let mut settled = None;
    for block in 0..5800 {
        let host = r.clock.host_ns();
        r.fake.drive_capture(512, host);
        r.fake.drive_render(&id, 512, host + 30_000_000);
        r.clock.advance(Duration::from_nanos(10_666_667));
        if block % 10 == 0 {
            let s = r.step(0);
            if block == 1000 || block == 5700 {
                let d = s
                    .devices
                    .iter()
                    .find(|v| v.id == id)
                    .unwrap()
                    .debug
                    .as_ref()
                    .unwrap();
                assert!((d.lambda_ms - d.target_ms).abs() < 0.1, "{d:?}");
                if let Some(j) = settled {
                    assert_eq!(d.jitter_ms, j, "headroom moved again");
                }
                settled = Some(d.jitter_ms);
            }
        }
    }
}

#[test]
fn forced_reference_uses_delivered_frames_and_restores_reserve_after_starvation() {
    let r = Rig::new();
    let id = DeviceId("headphones".into());
    let mut devices = r.fake.devices.lock().unwrap().clone();
    devices[0].reported_latency.after_timestamp = Duration::from_micros(28_050);
    devices[1].reported_latency = ReportedLatency {
        after_timestamp: Duration::ZERO,
        total: Duration::from_nanos(10_666_667),
    };
    r.fake.set_devices(devices);
    r.sync();
    r.step(300);
    r.send(EngineCommand::SetPolicy {
        policy: AlignPolicy::PreferReference,
    });
    r.send(EngineCommand::SetDebugStreaming { on: true });
    r.enable(true);
    r.running();

    let period = 10_666_667;
    let mut emitted = vec![];
    let mut received = vec![];
    for block in 0..180 {
        let host = r.clock.host_ns();
        let mut input = [0.; 256 * 2];
        if block % 20 == 10 {
            input[100..102].fill(1.);
            emitted.push(host + 50 * 1_000_000_000 / 48_000);
        }
        r.fake.drive_capture_with(&input, host);
        r.fake.drive_capture(256, host + period / 2);
        // BlackHole requires a complete 512-frame block before its first output frame.
        let output_time = host + 25_560_000;
        let out = r.fake.drive_render(&id, 512, output_time);
        for (i, frame) in out.chunks_exact(2).enumerate() {
            if frame[0].abs() > 0.5 {
                received.push(output_time + i as u64 * 1_000_000_000 / 48_000);
            }
        }
        r.clock.advance(Duration::from_nanos(period));
        if block % 10 == 0 {
            r.step(0);
        }
    }
    let snapshot = r.step(0);
    let output = snapshot.devices.iter().find(|d| d.id == id).unwrap();
    let timing = output.debug.as_ref().unwrap();
    assert_eq!(timing.underruns, 0);
    assert!(output.late_by_ms < 0.1);
    assert_eq!(
        received.len(),
        emitted.len(),
        "{received:?} {emitted:?} {timing:?}"
    );
    for (input, output) in emitted.iter().zip(received) {
        assert!(output.abs_diff(input + 28_050_000) < 100_000);
    }

    // Keep the renderer running while two complete input blocks miss their deadlines.
    for _ in 0..2 {
        r.fake
            .drive_render(&id, 512, r.clock.host_ns() + 25_560_000);
        r.clock.advance(Duration::from_nanos(period));
    }
    r.step(0);
    for _ in 0..30 {
        let host = r.clock.host_ns();
        r.fake.drive_capture(512, host);
        r.fake.drive_render(&id, 512, host + 25_560_000);
        r.clock.advance(Duration::from_nanos(period));
        r.step(0);
    }
    let snapshot = r.sync();
    let output = snapshot.devices.iter().find(|d| d.id == id).unwrap();
    let timing = output.debug.as_ref().unwrap();
    assert_eq!(timing.underruns, 2);
    assert!(output.late_by_ms > 2.);
    assert!(timing.buffered_ms > 4.);
}

#[test]
fn takeover_adopts_a_mirrors_absolute_reachable_target_before_the_underrun_cooldown() {
    let r = Rig::new();
    r.send(EngineCommand::SetPolicy {
        policy: AlignPolicy::PreferTakeover,
    });
    r.send(EngineCommand::SetDebugStreaming { on: true });
    r.enable(true);
    r.running();
    let speaker = DeviceId("speakers".into());
    let mirror = DeviceId("headphones".into());
    let debug = |s: &EngineSnapshot, id: &DeviceId| {
        s.devices
            .iter()
            .find(|v| &v.id == id)
            .unwrap()
            .debug
            .clone()
            .unwrap()
    };
    let initial = debug(&r.sync(), &speaker).target_ms;
    let mut first = None;
    let mut settled = 0.;
    for block in 0..600 {
        let host = r.clock.host_ns();
        r.fake.drive_capture(256, host);
        if block % 2 == 1 {
            r.fake.drive_render(&speaker, 512, host + 11_000_000);
            // This endpoint reports less latency than the speaker, but its render timestamp
            // already lies beyond the common startup target. Its callback phase shifts again.
            let lead = if block < 200 {
                120_000_000
            } else {
                140_000_000
            };
            r.fake.drive_render(&mirror, 512, host + lead);
        }
        r.clock.advance(Duration::from_nanos(5_333_333));
        if block % 20 == 19 {
            let s = r.step(0);
            if matches!(block, 179 | 539 | 599) {
                let a = debug(&s, &speaker);
                let b = debug(&s, &mirror);
                assert_eq!(a.target_ms, b.target_ms, "speaker {a:?}, mirror {b:?}");
                assert!(
                    (a.lambda_ms - b.lambda_ms).abs() < 0.1,
                    "speaker {a:?}, mirror {b:?}"
                );
                assert!(a.target_ms > initial + 10.);
                if block == 179 {
                    first = Some(a.target_ms);
                } else {
                    assert!(a.target_ms > first.unwrap() + 5.);
                    assert!(a.target_ms < first.unwrap() + 30.);
                    if block == 539 {
                        settled = a.target_ms;
                    } else {
                        assert_eq!(a.target_ms, settled);
                    }
                }
            }
        }
    }

    r.send(EngineCommand::SetEnabled {
        id: speaker,
        on: false,
    });
    r.send(EngineCommand::SetPolicy {
        policy: AlignPolicy::PreferReference,
    });
    let s = r.sync();
    assert_eq!(
        s.status,
        EngineStatus::Running {
            mode: Mode::Takeover
        }
    );
    assert_eq!(debug(&s, &mirror).target_ms, settled);
}
