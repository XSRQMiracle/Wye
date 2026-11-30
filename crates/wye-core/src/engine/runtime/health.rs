use super::*;

impl State {
    fn process_events(&mut self) {
        let mut refresh = false;
        let mut stream_failed = false;
        for ev in std::mem::take(&mut self.events) {
            match ev {
                PlatformEvent::DevicesChanged
                | PlatformEvent::DefaultOutputChanged(_)
                | PlatformEvent::DeviceFormatChanged(_) => refresh = true,
                PlatformEvent::DeviceModeChanged { id, mode, occupant } => {
                    self.occupants.insert(id.clone(), occupant);
                    if mode == DeviceMode::Normal {
                        self.occupants.remove(&id);
                    }
                    refresh = true;
                }
                PlatformEvent::VolumeChanged { id, .. } => {
                    if self.default.as_ref() == Some(&id) {
                        self.system_gain = self.read_system_gain();
                    }
                }
                PlatformEvent::SystemAudioActive(on) => self.active = on,
                PlatformEvent::PermissionChanged(_) => self.notice(Notice::RestartRequired),
                PlatformEvent::StreamFailed { stream, .. } => match stream {
                    StreamKind::Capture => stream_failed = true,
                    StreamKind::Output(id) => {
                        self.remove_output(&id);
                        self.failures.remove(&id);
                        refresh = true;
                    }
                    StreamKind::Input(_) => self.cancel_calibration(Some("no_mic")),
                },
            }
        }
        if refresh {
            self.refresh();
        }
        if stream_failed {
            self.cancel_calibration(Some("cancelled"));
            self.retire();
            self.backoff();
        }
    }
    pub(super) fn tick(&mut self) {
        let now = self.now();
        if self.debounce.is_some_and(|t| t <= now) {
            self.debounce = None;
            self.process_events();
        }
        if self.save_at.is_some_and(|t| t <= now) {
            self.save_at = if settings::save(&self.settings, &self.opts.settings_path).is_ok() {
                None
            } else {
                Some(now + Duration::from_secs(1))
            };
        }
        for (id, t) in &mut self.timing {
            if t.retry_output.is_some_and(|at| at <= now) {
                t.retry_output = None;
                self.failures.remove(id);
            }
        }
        if self.retry.is_some_and(|t| t <= now) {
            self.retry = None;
            self.status = EngineStatus::Starting;
            self.failures.clear();
            if self.enumeration_pending {
                self.refresh();
            }
        }
        if let Some(p) = &mut self.pending {
            if p.kind == Opening::Capture {
                let age = now.saturating_duration_since(p.at);
                if age >= Duration::from_secs(60) {
                    p.expired = true;
                    self.status = EngineStatus::Recovering {
                        attempt: self.attempt + 1,
                    };
                }
                if age >= Duration::from_secs(3) {
                    self.notice(Notice::CaptureSlow);
                }
            }
        }
        self.health();
        self.reconcile();
        self.advance_calibration();
        self.update_clicks();
    }
    fn health(&mut self) {
        let now = self.now();
        let host = self.p.now();
        if let Some(c) = self.cap.as_mut() {
            c.update();
            let stats = &c.stats;
            let last = stats
                .last_callback_host_ns
                .load(Ordering::Relaxed)
                .max(self.started_host);
            if host.saturating_sub(last) > 500_000_000 {
                self.cancel_calibration(Some("cancelled"));
                self.retire();
                return;
            }
            let nonzero_blocks = stats
                .callbacks
                .load(Ordering::Relaxed)
                .saturating_sub(stats.all_zero_callbacks.load(Ordering::Relaxed));
            let signal = nonzero_blocks > self.last_nonzero_blocks;
            self.last_nonzero_blocks = nonzero_blocks;
            if signal {
                self.last_signal = now;
                self.zero_restarted = false;
            } else if now - self.last_signal >= Duration::from_secs(10)
                && self.active
                && !self.zero_restarted
            {
                self.zero_restarted = true;
                self.retire();
                return;
            }
        } else {
            return;
        }
        let mut remove = vec![];
        let mut clock_notices = vec![];
        for d in &self.devices {
            let id = &d.id;
            let Some(o) = self.outputs.get_mut(id) else {
                continue;
            };
            o.drain();
            let last = o
                .stats
                .last_callback_host_ns
                .load(Ordering::Relaxed)
                .max(o.opened_host)
                .max(self.started_host);
            if host.saturating_sub(last) > 1_000_000_000
                || o.shared.overflowed.load(Ordering::Acquire)
            {
                remove.push(id.clone());
                continue;
            }
            let t = self.timing.get_mut(id).unwrap();
            let u = o.stats.underruns.load(Ordering::Relaxed);
            let disc = o.stats.discontinuities.load(Ordering::Relaxed);
            let requested = o.spec.cfg.target_lambda_ns;
            let reachable = o.shared.effective_target_ns(requested);
            let late = reachable.saturating_sub(requested).max(0) as f64 / 1e9;
            let underrun = u > o.underruns && disc == o.discontinuities;
            // A native reference trial can settle at its observed physical deadline. An
            // actual starvation needs the usual jitter reserve and a fresh position.
            let native = o.spec.cfg.margin_frames == 0;
            // Subtract the retained ring tail from the observed latency to find the earliest
            // complete output block. Retry a late startup position once that deadline fits.
            if native
                && !underrun
                && late > 0.0001
                && o.stats.lambda.load() - o.stats.buffered.load() + 0.0001
                    < o.spec.cfg.target_lambda_ns as f64 / 1e9
            {
                t.jump = true;
            }
            if underrun || (!native && late > 0.) {
                t.last_fault = now;
                if self.plan.mode == Mode::Takeover && late > 0. {
                    let after = o
                        .spec
                        .cfg
                        .calibrated_after_ns
                        .map_or(d.reported_latency.after_timestamp.as_secs_f64(), |ns| {
                            ns as f64 / 1e9
                        });
                    // Capture and render callbacks can meet anywhere within a capture block.
                    // Keep this phase allowance in the plan, outside the renderer's reserved frames.
                    let phase = self.cap_format.block_frames as f64 / self.cap_format.rate;
                    let buffer =
                        (reachable as f64 / 1e9 - after - lead(d) + phase).min(MAX_LATENCY_SECONDS);
                    if buffer > t.takeover_buffer {
                        t.takeover_buffer = buffer;
                        t.jump = true;
                    }
                }
                let reference_late = self.plan.mode == Mode::Reference && !native && late > 0.;
                if (underrun || reference_late)
                    && t.changed.is_none_or(|c| now - c >= Duration::from_secs(30))
                    && t.jitter < 0.040
                {
                    let increase = if reference_late {
                        late.max(0.004)
                    } else {
                        0.004
                    };
                    t.jitter = (t.jitter + increase).min(0.040);
                    if underrun {
                        t.ring_margin = (t.ring_margin + 0.004).min(t.jitter);
                    }
                    t.changed = Some(now);
                    t.jump = true;
                }
            } else if now - t.last_fault >= Duration::from_secs(600)
                && t.changed.is_none_or(|c| now - c >= Duration::from_secs(60))
                && (t.jitter > BASE_JITTER || t.takeover_buffer > 0.)
            {
                t.jitter = (t.jitter - 0.001).max(BASE_JITTER);
                t.ring_margin = t.ring_margin.min(t.jitter);
                t.takeover_buffer = (t.takeover_buffer - 0.001).max(0.);
                t.changed = Some(now);
            }
            o.underruns = u;
            o.discontinuities = disc;
            if o.stats.delta.load().abs() >= 0.00099999 {
                let since = o.saturated_since.get_or_insert(now);
                if now - *since >= Duration::from_secs(60) {
                    clock_notices.push(id.clone());
                }
            } else {
                o.saturated_since = None;
            }
        }
        for id in remove {
            self.remove_output(&id);
        }
        for id in clock_notices {
            self.notice(Notice::ClockOutOfRange {
                device: id.clone(),
                name: self.name(&id),
            });
        }
        let reminders: Vec<_> = self
            .devices
            .iter()
            .filter(|d| {
                self.settings.devices[&d.id.0].calibration_provisional
                    && now - self.timing[&d.id].connected >= Duration::from_secs(1800)
            })
            .map(|d| (d.id.clone(), d.name.clone()))
            .collect();
        for (device, name) in reminders {
            self.notice(Notice::RecalibrateSuggested { device, name });
        }
    }
}
