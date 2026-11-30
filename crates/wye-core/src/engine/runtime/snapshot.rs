use super::*;

impl State {
    pub(super) fn publish(&mut self, force: bool) {
        let now = self.now();
        if !force && now - self.last_publish < Duration::from_millis(100) {
            self.publication_pending = true;
            return;
        }
        self.publication_pending = false;
        self.last_publish = now;
        let previous = self
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let debug_due =
            self.debug && (force || now - self.last_debug >= Duration::from_millis(250));
        if debug_due {
            self.last_debug = now;
        }
        let mut devices = Vec::new();
        let mut notices = self.notices.clone();
        if !self.debug {
            notices.retain(|n| !matches!(n, Notice::ClockOutOfRange { .. }));
        }
        for a in &self.plan.advice {
            notices.push(match a {
                align::Advice::MirrorLate { id, by } => Notice::MirrorLate {
                    device: id.clone(),
                    name: self.name(id),
                    ms: by * 1000.,
                },
                align::Advice::LipSync { lag, suggest } => Notice::LipSync {
                    ms: lag * 1000.,
                    suggest: suggest.clone(),
                    suggest_name: self.name(suggest),
                },
                align::Advice::CannotMuteDefault { id } => Notice::CannotMuteDefault {
                    device: id.clone(),
                    name: self.name(id),
                },
            });
        }
        for (key, s) in &self.settings.devices {
            let id = DeviceId(key.clone());
            let d = self.device(&id);
            let default = self.default.as_ref() == Some(&id);
            let system = default && self.plan.mode == Mode::Reference && s.enabled && !self.paused;
            let output = self.outputs.get(&id);
            let state = match d {
                None => DeviceState::Absent,
                Some(_) if !s.enabled || self.paused => DeviceState::Off,
                Some(d) if d.busy => DeviceState::Busy,
                Some(d) if d.mode == DeviceMode::BluetoothHandsFree => {
                    notices.push(Notice::HandsFree {
                        device: id.clone(),
                        name: d.name.clone(),
                        app: self.occupants.get(&id).cloned().flatten(),
                    });
                    DeviceState::HandsFree
                }
                _ if self.failures.contains_key(&id) => DeviceState::Error {
                    message: self.failures[&id].clone(),
                },
                _ if system => DeviceState::SystemPlays,
                _ if output.is_some() && self.cap.is_some() => DeviceState::Playing,
                _ => DeviceState::Starting,
            };
            let reported = d.map_or(0., |d| {
                d.reported_latency.after_timestamp.as_secs_f64() * 1000.
            });
            let calibrated = s.calibrated_latency_ms.map(f64::from);
            let target = self.plan.targets.iter().find(|t| t.id == id);
            let mut late = target.map_or(0., |t| t.late_by * 1000.);
            if let Some(o) = output {
                let requested = o.spec.cfg.target_lambda_ns;
                let extra = o
                    .shared
                    .effective_target_ns(requested)
                    .saturating_sub(requested)
                    .max(0) as f64
                    / 1e6;
                late += extra;
                if extra > 0. && late > 2. && self.plan.mode == Mode::Reference {
                    notices.retain(|n| !matches!(n,Notice::MirrorLate{device,..} if device==&id));
                    notices.push(Notice::MirrorLate {
                        device: id.clone(),
                        name: s.name.clone(),
                        ms: late,
                    });
                }
            }
            let debug = if debug_due {
                output.zip(d).map(|(o, d)| DeviceDebug {
                    lambda_ms: o.stats.lambda.load() * 1000.,
                    target_ms: o.shared.effective_target_ns(o.spec.cfg.target_lambda_ns) as f64
                        / 1e6,
                    error_ms: o.stats.error_filtered.load() * 1000.,
                    delta_ppm: o.stats.delta.load() * 1e6,
                    buffered_ms: o.stats.buffered.load() * 1000.,
                    underruns: o.stats.underruns.load(Ordering::Relaxed),
                    resyncs: o.stats.resyncs.load(Ordering::Relaxed),
                    overflows: o.shared.overflows.load(Ordering::Relaxed),
                    saturated: o.stats.saturated_callbacks.load(Ordering::Relaxed),
                    rate_in: o.spec.cfg.src_rate,
                    rate_out: o.stream.format().rate,
                    block_frames: o.stream.format().block_frames,
                    reported_latency_ms: reported,
                    calibrated_latency_ms: calibrated,
                    b_min_ms: self.minimum(d) * 1000.,
                    jitter_ms: self.timing[&id].jitter * 1000.,
                })
            } else if self.debug && output.is_some() {
                previous
                    .devices
                    .iter()
                    .find(|d| d.id == id)
                    .and_then(|d| d.debug.clone())
            } else {
                None
            };
            devices.push(DeviceView {
                id: id.clone(),
                name: s.name.clone(),
                transport: d.map_or(Transport::Other, |d| d.transport),
                is_default: default,
                enabled: s.enabled,
                volume: (!system).then_some(s.volume),
                offset_ms: s.offset_ms,
                calibrated: calibrated.is_some(),
                reported_latency_ms: reported,
                calibrated_latency_ms: calibrated,
                needs_calibration: d.is_some_and(|d| bt(d.transport)) && calibrated.is_none(),
                high_latency: reported > 500.,
                state,
                late_by_ms: late,
                debug,
            });
        }
        devices.sort_by(|a, b| {
            b.is_default
                .cmp(&a.is_default)
                .then_with(|| b.enabled.cmp(&a.enabled))
                .then_with(|| a.name.cmp(&b.name))
        });
        let capture = if debug_due {
            self.cap.as_ref().map(|c| CaptureDebug {
                mode: Some(self.plan.mode),
                rate: c.stream.format().rate,
                callbacks: c.stats.callbacks.load(Ordering::Relaxed),
                peak_dbfs: 20. * c.stats.peak.load().max(1e-9).log10(),
                zero_secs: (now - self.last_signal).as_secs_f64(),
                quality: if c.stats.callback_clock.load(Ordering::Relaxed) {
                    "callback"
                } else {
                    "device"
                },
            })
        } else if self.debug && self.cap.is_some() {
            previous.capture.clone()
        } else {
            None
        };
        let mut settings = Preferences::from(&self.settings);
        settings.alignment_clicks = self.clicks;
        let snap = EngineSnapshot {
            status: self.status.clone(),
            devices,
            notices,
            policy: self.settings.policy,
            capture,
            settings,
            calibrating: self.calibration.is_some(),
        };
        if force || previous != snap {
            *self.snapshot.write().unwrap_or_else(|e| e.into_inner()) = snap.clone();
            (self.on_change)(snap);
        }
    }
}
