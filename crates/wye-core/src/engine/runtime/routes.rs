use super::*;

impl State {
    fn render_budget(&self, d: &DeviceInfo) -> f64 {
        let lookahead = if self.settings.high_quality {
            128.
        } else {
            64.
        };
        d.buffer_frames as f64 / d.nominal_rate + lookahead / self.cap_format.rate
    }

    fn forced_reference(&self) -> Option<&DeviceInfo> {
        if self.settings.policy != AlignPolicy::PreferReference {
            return None;
        }
        self.default
            .as_ref()
            .and_then(|id| self.device(id))
            .filter(|d| self.settings.devices[&d.id.0].enabled && !d.busy && d.nominal_rate > 0.)
    }

    // In forced reference mode, use the samples already delivered when the native deadline
    // fits one output block and the filter, but cannot accommodate the full jitter reserve.
    fn use_native_deadline(&self, d: &DeviceInfo) -> bool {
        if self.timing[&d.id].jitter > BASE_JITTER {
            return false;
        }
        let Some(reference) = self.forced_reference() else {
            return false;
        };
        let reference_settings = &self.settings.devices[&reference.id.0];
        if d.id == reference.id {
            return false;
        }
        let offset = self.settings.devices[&d.id.0].offset_ms - reference_settings.offset_ms;
        let wanted = self.after(reference) + f64::from(offset) / 1000.;
        let earliest = self.after(d) + lead(d) + self.render_budget(d);
        let reserve = self.cap_format.block_frames as f64 / self.cap_format.rate + BASE_JITTER;
        (earliest..earliest + reserve).contains(&wanted)
    }

    pub(super) fn minimum(&self, d: &DeviceInfo) -> f64 {
        let render = self.render_budget(d);
        if self.use_native_deadline(d) {
            return render;
        }
        let buffer = render
            + self.cap_format.block_frames as f64 / self.cap_format.rate
            + self.timing[&d.id].jitter;
        if self.forced_reference().is_some() {
            buffer
        } else {
            buffer.max(self.timing[&d.id].takeover_buffer)
        }
    }
    fn planning(&self) -> align::AlignPlan {
        let devices = self
            .devices
            .iter()
            .filter(|d| d.nominal_rate > 0.)
            .map(|d| {
                let s = &self.settings.devices[&d.id.0];
                align::AlignDevice {
                    id: d.id.clone(),
                    checked: s.enabled && !d.busy,
                    is_default: self.default.as_ref() == Some(&d.id),
                    after_timestamp: self.after(d),
                    lead: lead(d),
                    b_min: self.minimum(d),
                    offset: s.offset_ms as f64 / 1000.,
                }
            })
            .collect();
        align::plan(&align::AlignInput {
            devices,
            policy: self.settings.policy,
            can_mute_capture: self.p.capabilities().can_mute_capture,
            capture_to_output_ts: 0.,
            tolerance: 0.002,
            lipsync_threshold: 0.045,
            max_lambda: MAX_LATENCY_SECONDS,
        })
    }
    pub(super) fn read_system_gain(&self) -> f32 {
        let Some(id) = self.default.as_ref() else {
            return 1.;
        };
        let Some((scalar, muted)) = self.p.output_volume(id) else {
            return 1.;
        };
        match (
            self.p.capture_follows_system_volume(),
            self.settings.follow_system_volume,
        ) {
            (false, true) => {
                if muted {
                    0.
                } else {
                    scalar
                }
            }
            (true, false) => {
                1.0 / self
                    .p
                    .output_linear_gain(id)
                    .unwrap_or(1.)
                    .max(0.01)
                    .max(10f32.powf(-12. / 20.))
            }
            _ => 1.,
        }
    }
    fn desired(&self) -> Vec<OutputSpec> {
        if self.paused {
            return Vec::new();
        }
        let mut targets = self.plan.targets.clone();
        let cal = self.calibration.as_ref().filter(|s| !s.awaiting_user);
        if let Some(id) = cal.and_then(|c| c.devices.front()) {
            if !targets.iter().any(|t| &t.id == id) {
                if let Some(d) = self.device(id) {
                    // Muted mirrors may temporarily give up a slot to the device being measured.
                    if targets.len() >= MAX_OUTPUTS {
                        targets.pop();
                    }
                    targets.push(align::Target {
                        id: id.clone(),
                        lambda: self.after(d) + lead(d) + self.minimum(d),
                        late_by: 0.,
                    });
                }
            }
        }
        let factor = self.system_gain;
        let rate = self.cap_format.rate;
        targets
            .iter()
            .filter_map(|t| {
                let d = self.device(&t.id)?;
                let s = &self.settings.devices[&d.id.0];
                let margin = if cal.is_none() && self.use_native_deadline(d) {
                    0
                } else {
                    self.cap_format.block_frames
                        + (self.timing[&d.id].ring_margin * rate).round() as u32
                };
                let mut cfg = RendererConfig::new(rate, d.nominal_rate, ns(t.lambda), margin);
                cfg.gain = slider_to_gain(s.volume) * factor;
                cfg.muted = cal.is_some();
                cfg.calibrated_after_ns = s.calibrated_latency_ms.map(|ms| ns(ms as f64 / 1e3));
                Some(OutputSpec {
                    id: d.id.clone(),
                    cfg,
                    high_quality: self.settings.high_quality,
                    block: d.buffer_frames,
                    capacity: ring_capacity_frames(
                        ns(t.lambda),
                        ns(lead(d)),
                        ns(self.after(d)),
                        rate,
                    ),
                })
            })
            .collect()
    }
    pub(super) fn remove_output(&mut self, id: &DeviceId) {
        if let Some(out) = self.outputs.remove(id) {
            if let Some(c) = self.cap.as_mut() {
                c.pending.push_back(CaptureCmd::Detach { slot: out.slot });
                c.update();
            }
            self.io.run(move || drop(out));
        }
    }
    pub(super) fn retire(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.stop_click_stream();
        let outs = std::mem::take(&mut self.outputs);
        if !outs.is_empty() {
            self.io.run(move || drop(outs));
        }
        if let Some(cap) = self.cap.take() {
            self.closing += 1;
            let tx = self.tx.clone();
            self.cap_builder.run(move || {
                drop(cap);
                let _ = tx.send(Message::Retired);
            });
        }
        self.anchor = Arc::new(Anchor::new());
        self.notices
            .retain(|n| !matches!(n, Notice::CaptureSlow | Notice::ClockOutOfRange { .. }));
    }
    pub(super) fn reconcile(&mut self) {
        let plan = self.planning();
        if plan.mode != self.plan.mode {
            self.retire();
        }
        self.plan = plan;
        let desired = self.desired();
        if self.enumeration_pending {
            return;
        }
        if desired.is_empty() {
            if self.cap.is_some() || !self.outputs.is_empty() {
                self.retire();
            }
            if !matches!(self.status, EngineStatus::Failed { .. }) {
                self.status = if self.paused {
                    EngineStatus::Paused
                } else {
                    EngineStatus::Idle
                };
            }
            return;
        }
        if self.retry.is_some()
            || matches!(
                self.status,
                EngineStatus::NeedsPermission | EngineStatus::Failed { .. }
            )
        {
            return;
        }
        let stale: Vec<_> = self
            .outputs
            .iter()
            .filter(|(id, o)| {
                !desired.iter().any(|s| {
                    &s.id == *id
                        && s.block == o.spec.block
                        && s.cfg.out_rate == o.spec.cfg.out_rate
                        && s.capacity <= o.spec.capacity
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.remove_output(&id);
        }
        let jump_together =
            self.plan.mode == Mode::Takeover && self.outputs.keys().any(|id| self.timing[id].jump);
        for s in &desired {
            if let Some(o) = self.outputs.get_mut(&s.id) {
                let jump = std::mem::take(&mut self.timing.get_mut(&s.id).unwrap().jump);
                let common_changed =
                    jump_together && o.spec.cfg.target_lambda_ns != s.cfg.target_lambda_ns;
                o.update(s, jump || common_changed);
            }
        }
        self.attach();
        if self.pending.is_some() || self.closing != 0 {
            return;
        }
        let taken: BTreeSet<_> = self.outputs.values().map(|o| o.slot).collect();
        let free = (0..MAX_OUTPUTS).filter(|s| !taken.contains(s));
        let missing: Vec<_> = desired
            .into_iter()
            .filter(|s| !self.outputs.contains_key(&s.id) && !self.failures.contains_key(&s.id))
            .zip(free)
            .collect();
        if !missing.is_empty() {
            self.pending = Some(Pending {
                kind: Opening::Outputs,
                at: self.now(),
                expired: false,
            });
            if self.cap.is_none() {
                self.status = EngineStatus::Starting;
            }
            let (tx, p, anchor, epoch) = (
                self.tx.clone(),
                self.p.clone(),
                self.anchor.clone(),
                self.epoch,
            );
            self.io.run(move || {
                let mut results = vec![];
                for (spec, slot) in missing {
                    let id = spec.id.clone();
                    results.push((id, Output::open(&*p, spec, slot, anchor.clone())));
                }
                let _ = tx.send(Message::Outputs(epoch, results));
            });
        } else if self.cap.is_none() && !self.outputs.is_empty() {
            self.status = EngineStatus::Starting;
            self.pending = Some(Pending {
                kind: Opening::Capture,
                at: self.now(),
                expired: false,
            });
            let (tx, p, anchor, epoch, rate) = (
                self.tx.clone(),
                self.p.clone(),
                self.anchor.clone(),
                self.epoch,
                self.cap_format.rate,
            );
            let mute = self.p.capabilities().can_mute_capture
                && (self.plan.mode == Mode::Takeover
                    || self.calibration.as_ref().is_some_and(|c| !c.awaiting_user));
            self.cap_builder.run(move || {
                let _ = tx.send(Message::Capture(
                    epoch,
                    Capture::open(&*p, rate, mute, anchor),
                ));
            });
        } else if self.cap.is_some() {
            self.status = EngineStatus::Running {
                mode: self.plan.mode,
            };
        } else if let Some(attempt) = self
            .timing
            .values()
            .filter(|t| t.retry_output.is_some())
            .map(|t| t.open_failures)
            .max()
        {
            self.status = EngineStatus::Recovering { attempt };
        } else {
            self.status = EngineStatus::Idle;
        }
    }
    fn attach(&mut self) {
        if let Some(c) = &mut self.cap {
            for o in self.outputs.values_mut() {
                if let Some(producer) = o.attach.take() {
                    c.pending.push_back(CaptureCmd::Attach {
                        slot: o.slot,
                        producer,
                        shared: o.shared.clone(),
                    });
                }
            }
            c.update();
        }
    }
}
