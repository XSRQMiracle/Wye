use super::{fake, load_settings, usage_error, CmdResult};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};
use wye_core::align::AlignPolicy;
use wye_core::engine::{
    Engine, EngineCommand, EngineOptions, EngineSnapshot, EngineStatus, Notice, SystemClock,
};
use wye_core::settings::{DeviceSettings, Settings};
use wye_platform::{DeviceId, DeviceInfo, Platform};

static STOP: AtomicBool = AtomicBool::new(false);
static SIGNALS: OnceLock<Result<(), String>> = OnceLock::new();

fn signals() -> Result<(), String> {
    SIGNALS
        .get_or_init(|| {
            ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed)).map_err(|e| e.to_string())
        })
        .clone()?;
    STOP.store(false, Ordering::Relaxed);
    Ok(())
}

#[derive(Default)]
struct Options {
    targets: Option<Vec<String>>,
    offsets: Vec<(String, f32)>,
    policy: Option<AlignPolicy>,
    seconds: Option<u64>,
    independent_volume: bool,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            if flag == "--no-follow-system-volume" {
                options.independent_volume = true;
                continue;
            }
            let value = it
                .next()
                .ok_or_else(|| format!("missing value for {flag}"))?;
            match flag.as_str() {
                "--to" => {
                    let targets = options.targets.get_or_insert_with(Vec::new);
                    for id in value.split(',') {
                        if id.is_empty() {
                            return Err("empty output UID".into());
                        }
                        targets.push(id.to_owned());
                    }
                }
                "--policy" => {
                    options.policy = Some(match value.as_str() {
                        "auto" => AlignPolicy::Auto,
                        "prefer_reference" => AlignPolicy::PreferReference,
                        "prefer_takeover" => AlignPolicy::PreferTakeover,
                        _ => return Err(format!("unknown policy {value}")),
                    })
                }
                "--offset" => {
                    let (id, ms) = value
                        .rsplit_once('=')
                        .ok_or("--offset expects UID=milliseconds")?;
                    let ms: f32 = ms.parse().map_err(|_| "invalid offset in milliseconds")?;
                    if id.is_empty() || !ms.is_finite() {
                        return Err("invalid device offset".into());
                    }
                    options.offsets.push((id.to_owned(), ms));
                }
                "--secs" => {
                    options.seconds = Some(
                        value
                            .parse()
                            .map_err(|_| "--secs expects a whole number of seconds")?,
                    )
                }
                _ => return Err(format!("unknown option {flag}")),
            }
        }
        Ok(options)
    }

    fn apply(
        &self,
        cfg: &mut Settings,
        devices: &[DeviceInfo],
        default: Option<&DeviceId>,
    ) -> Result<(), String> {
        let require = |id: &str| {
            if devices.iter().any(|d| d.id.0 == id) {
                Ok(())
            } else {
                Err(format!("output device not found: {id}"))
            }
        };
        if let Some(ids) = &self.targets {
            for id in ids {
                require(id)?;
            }
            // A later hotplug must not add an unrequested, previously selected output.
            for entry in cfg.devices.values_mut() {
                entry.enabled = false;
            }
            for d in devices {
                let entry = cfg.devices.entry(d.id.0.clone()).or_default();
                entry.enabled = Some(&d.id) == default || ids.contains(&d.id.0);
                entry.name.clone_from(&d.name);
            }
        }
        if self.independent_volume {
            cfg.follow_system_volume = false;
        }
        if let Some(p) = self.policy {
            cfg.policy = p;
        }
        for (id, ms) in &self.offsets {
            require(id)?;
            let entry = cfg
                .devices
                .entry(id.clone())
                .or_insert_with(|| DeviceSettings {
                    enabled: default.is_some_and(|d| d.0 == *id),
                    ..DeviceSettings::default()
                });
            entry.offset_ms = *ms;
        }
        Ok(())
    }
}

fn start(
    platform: Arc<dyn Platform>,
    path: &Path,
) -> Result<(Engine, mpsc::Receiver<EngineSnapshot>), wye_core::Error> {
    let (tx, rx) = mpsc::channel();
    let opts = EngineOptions {
        settings_path: path.into(),
        clock: Arc::new(SystemClock),
        manual_tick: None,
    };
    let engine = Engine::start(
        platform,
        opts,
        Box::new(move |s| {
            let _ = tx.send(s);
        }),
    )?;
    Ok((engine, rx))
}

pub fn run(
    args: &[String],
    platform: Arc<dyn Platform>,
    path: &Path,
    simulated: bool,
    out: &mut dyn Write,
) -> CmdResult {
    let mut opt = match Options::parse(args) {
        Ok(o) => o,
        Err(e) => return usage_error(&e),
    };
    if simulated && opt.targets.is_none() {
        opt.targets = Some(vec![fake::MIRROR.to_owned()]);
    }
    let mut settings = load_settings(path)?;
    platform.set_show_virtual(settings.show_virtual);
    let devices = platform.output_devices()?;
    if let Err(e) = opt.apply(&mut settings, &devices, platform.default_output()?.as_ref()) {
        return usage_error(&e);
    }
    // Debugging a route must not replace the user's normal playback configuration.
    let session = tempfile::tempdir()?;
    let route = session.path().join("settings.json");
    std::fs::write(&route, serde_json::to_vec(&settings)?)?;
    signals()?;
    let (engine, snapshots) = start(platform, &route)?;
    engine.send(EngineCommand::SetDebugStreaming { on: true });
    let begin = Instant::now();
    let mut next_report = begin + Duration::from_secs(1);
    let mut state = engine.snapshot();
    let mut exit = 0;
    loop {
        match snapshots.recv_timeout(Duration::from_millis(100)) {
            Ok(s) => state = s,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("engine stopped".into()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if let Some(reason) = failure(&state.status) {
            writeln!(out, "{reason}")?;
            exit = 1;
            break;
        }
        if Instant::now() >= next_report {
            writeln!(out, "status={:?}", state.status)?;
            if let Some(cap) = &state.capture {
                writeln!(
                    out,
                    "capture rate={}Hz callbacks={} peak={:.1}dBFS zero={:.1}s quality={}",
                    cap.rate, cap.callbacks, cap.peak_dbfs, cap.zero_secs, cap.quality
                )?;
            }
            for d in &state.devices {
                if !d.enabled {
                    continue;
                }
                if let Some(s) = &d.debug {
                    writeln!(out, "{} lambda={:.4}ms target={:.4}ms error={:.4}ms delta={:.2}ppm buffer={:.2}ms underruns={} resyncs={} overflows={}", d.id, s.lambda_ms, s.target_ms, s.error_ms, s.delta_ppm, s.buffered_ms, s.underruns, s.resyncs, s.overflows)?;
                } else {
                    writeln!(out, "{} {:?}", d.id, d.state)?;
                }
            }
            out.flush()?;
            next_report += Duration::from_secs(1);
        }
        if STOP.load(Ordering::Relaxed)
            || opt.seconds.is_some_and(|n| begin.elapsed().as_secs() >= n)
        {
            break;
        }
    }
    engine.send(EngineCommand::Shutdown);
    Ok(exit)
}

fn failure(status: &EngineStatus) -> Option<String> {
    match status {
        EngineStatus::NeedsPermission => Some("system audio permission is required".into()),
        EngineStatus::Failed { reason } => Some(format!("audio engine failed: {reason}")),
        _ => None,
    }
}

pub fn calibrate(
    args: &[String],
    platform: Arc<dyn Platform>,
    path: &Path,
    simulated: bool,
    out: &mut dyn Write,
) -> CmdResult {
    let [target] = args else {
        return usage_error("calibrate expects a device UID or --all");
    };
    let mut cfg = load_settings(path)?;
    platform.set_show_virtual(cfg.show_virtual);
    let devices = platform.output_devices()?;
    if target != "--all" && !devices.iter().any(|d| d.id.0 == *target) {
        return usage_error(&format!("output device not found: {target}"));
    }
    if simulated {
        cfg.devices.insert(
            fake::MIRROR.into(),
            DeviceSettings {
                enabled: true,
                ..Default::default()
            },
        );
        std::fs::write(path, serde_json::to_vec(&cfg)?)?;
    }
    signals()?;
    let (engine, snapshots) = start(platform.clone(), path)?;
    let cmd = if target == "--all" {
        EngineCommand::CalibrateAll
    } else {
        EngineCommand::StartCalibration {
            id: DeviceId(target.clone()),
        }
    };
    writeln!(
        out,
        "Place the output device next to the built-in microphone."
    )?;
    if !platform.capabilities().can_mute_capture {
        write!(
            out,
            "Pause playback, then press Enter to start calibration. "
        )?;
        out.flush()?;
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            return Err("calibration requires confirmation".into());
        }
    }
    engine.send(cmd);
    let begin = Instant::now();
    let mut seen = Vec::new();
    let mut confirmed = false;
    let result = 'session: loop {
        if STOP.load(Ordering::Relaxed) {
            break 130;
        }
        // Per-device sweeps may span multiple minutes for a full set of outputs.
        if begin.elapsed().as_secs() > 120 + 75 * devices.len() as u64 {
            return Err("calibration timed out".into());
        }
        let s = match snapshots.recv_timeout(Duration::from_millis(200)) {
            Ok(s) => s,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("engine stopped".into()),
        };
        if let Some(reason) = failure(&s.status) {
            writeln!(out, "{reason}")?;
            break 1;
        }
        for notice in &s.notices {
            match notice {
                Notice::CalibrationAwaitingStart { .. } if !confirmed => {
                    confirmed = true;
                    engine.send(EngineCommand::ConfirmCalibration);
                }
                Notice::CalibrationDone {
                    device,
                    name,
                    latency_ms,
                } if !seen.contains(device) => {
                    writeln!(out, "{name} calibrated={latency_ms:.3}ms")?;
                    seen.push(device.clone());
                }
                Notice::CalibrationFailed { name, reason, .. } => {
                    writeln!(out, "{name}: {reason}")?;
                    break 'session 1;
                }
                _ => {}
            }
        }
        if !s.calibrating && !seen.is_empty() {
            break 0;
        }
    };
    engine.send(EngineCommand::Shutdown);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn run_from_saved_settings_enables_only_the_requested_route() {
        let d =
            wye_core::testing::device("speaker", wye_platform::Transport::BuiltIn, 48_000.0, 10.0);
        let mut h = d.clone();
        h.id = DeviceId("headphones".into());
        let mut cfg = Settings::default();
        cfg.devices.insert(
            "unplugged".into(),
            DeviceSettings {
                enabled: true,
                ..Default::default()
            },
        );
        let args = [
            "--to",
            "headphones",
            "--offset",
            "headphones=-2.5",
            "--policy",
            "prefer_reference",
            "--secs",
            "4",
        ]
        .map(String::from);
        let options = Options::parse(&args).unwrap();
        options
            .apply(&mut cfg, &[d.clone(), h], Some(&d.id))
            .unwrap();
        assert!(cfg.devices["speaker"].enabled && cfg.devices["headphones"].enabled);
        assert!(!cfg.devices["unplugged"].enabled);
        assert_eq!(cfg.devices["headphones"].offset_ms, -2.5);
        assert_eq!(cfg.policy, AlignPolicy::PreferReference);
    }
}
