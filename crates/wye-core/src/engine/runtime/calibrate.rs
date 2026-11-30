use super::*;

impl State {
    pub(super) fn start_calibration(&mut self, target: Option<DeviceId>) {
        self.cancel_calibration(None);
        self.notices.retain(|n| {
            !matches!(
                n,
                Notice::CalibrationDone { .. }
                    | Notice::CalibrationFailed { .. }
                    | Notice::MicPermissionNeeded
            )
        });
        let enabled: Vec<_> = self
            .devices
            .iter()
            .filter(|d| self.settings.devices[&d.id.0].enabled && !d.busy)
            .collect();
        let reference = if self.plan.mode == Mode::Reference {
            self.default.clone()
        } else {
            enabled
                .iter()
                .min_by_key(|d| {
                    (
                        d.transport.is_wireless(),
                        d.reported_latency.after_timestamp,
                    )
                })
                .map(|d| d.id.clone())
        };
        let mut devices: VecDeque<_> = match target {
            Some(id) => VecDeque::from([id]),
            None => enabled.into_iter().map(|d| d.id.clone()).collect(),
        };
        let Some(first) = devices.front().cloned().or_else(|| reference.clone()) else {
            return;
        };
        let reject = |s: &mut State, reason| {
            s.notice(Notice::CalibrationFailed {
                device: first.clone(),
                name: s.name(&first),
                reason,
            })
        };
        let Some(reference) = reference else {
            reject(self, "cancelled");
            return;
        };
        let Some(ref_dev) = self.device(&reference) else {
            reject(self, "cancelled");
            return;
        };
        if self.paused
            || devices
                .iter()
                .any(|id| self.device(id).is_none_or(|d| d.busy))
        {
            reject(self, "cancelled");
            return;
        }
        let after = self.after(ref_dev);
        if self.p.microphone_permission() == PermissionState::Denied {
            reject(self, "mic_denied");
            self.notice(Notice::MicPermissionNeeded);
            return;
        }
        let mic = self
            .p
            .calibration_inputs()
            .unwrap_or_default()
            .into_iter()
            .filter(|d| !bt(d.transport) && d.nominal_rate > 0.)
            .min_by_key(|d| match d.transport {
                Transport::BuiltIn => 0,
                Transport::Usb => 1,
                _ => 2,
            });
        let Some(mic) = mic else {
            reject(self, "no_mic");
            return;
        };
        let mic_latency = self
            .p
            .input_latency(&mic.id)
            .unwrap_or_default()
            .as_secs_f64();
        devices.retain(|id| id != &reference);
        devices.push_front(reference.clone());
        let awaiting_user = !self.p.capabilities().can_mute_capture;
        if awaiting_user {
            self.notice(Notice::CalibrationAwaitingStart {
                device: first.clone(),
                name: self.name(&first),
            });
        }
        self.cal_serial = self.cal_serial.wrapping_add(1);
        self.calibration = Some(Calibration {
            serial: self.cal_serial,
            mic: mic.id,
            devices,
            reference,
            reference_after: after,
            reference_apparent: None,
            awaiting_user,
            opening: false,
            input: None,
            recording: None,
            rate: mic.nominal_rate,
            mic_latency,
            trials: vec![],
            sent: None,
            next: self.now(),
            analyzing: false,
        });
        self.stop_click_stream();
        if !awaiting_user {
            self.retire();
        }
    }

    pub(super) fn cancel_calibration(&mut self, reason: Option<&'static str>) {
        let Some(mut c) = self.calibration.take() else {
            return;
        };
        self.notices.retain(|n| {
            !matches!(
                n,
                Notice::CalibrationProgress { .. } | Notice::CalibrationAwaitingStart { .. }
            )
        });
        if let (Some(reason), Some(id)) = (reason, c.devices.front()) {
            self.notice(Notice::CalibrationFailed {
                device: id.clone(),
                name: self.name(id),
                reason,
            });
        }
        if let Some(input) = c.input.take() {
            self.io.run(move || drop(input));
        }
        if !c.awaiting_user {
            self.retire();
        }
    }

    pub(super) fn advance_calibration(&mut self) {
        let now = self.now();
        let Some(c) = self.calibration.as_mut() else {
            return;
        };
        if c.awaiting_user {
            return;
        }
        let Some(id) = c.devices.front().cloned() else {
            self.cancel_calibration(None);
            return;
        };
        if self.failures.contains_key(&id)
            || matches!(
                self.status,
                EngineStatus::NeedsPermission | EngineStatus::Failed { .. }
            )
        {
            self.cancel_calibration(Some("cancelled"));
            return;
        }
        if let Some(rec) = &mut c.recording {
            rec.drain();
        }
        if c.analyzing || self.cap.is_none() || !self.outputs.contains_key(&id) {
            return;
        }
        if c.input.is_none() {
            if !c.opening {
                let (rec, handler) = Recording::new(c.rate);
                c.recording = Some(rec);
                c.opening = true;
                let (p, tx, serial, mic) =
                    (self.p.clone(), self.tx.clone(), c.serial, c.mic.clone());
                self.io.run(move || {
                    let _ = tx.send(Message::Microphone(serial, p.open_input(&mic, handler)));
                });
            }
            return;
        }
        let total = self
            .devices
            .iter()
            .find(|d| d.id == id)
            .unwrap()
            .reported_latency
            .total
            .as_secs_f64();
        let output = self.outputs.get_mut(&id).unwrap();
        if let Some(sent) = c.sent {
            let start = output.shared.test_start_host_ns.load(Ordering::Acquire);
            let end_window = calib::search_window(total, c.mic_latency).1;
            if start == 0 {
                if now - sent > Duration::from_secs(3) {
                    self.cancel_calibration(Some("too_quiet"));
                }
                return;
            }
            if self.p.now().saturating_sub(start) < ns(end_window + 0.1) as u64 {
                return;
            }
            let rate = c.rate;
            let data = c
                .recording
                .as_ref()
                .unwrap()
                .window(start, rate, total, c.mic_latency);
            let (tx, serial) = (self.tx.clone(), c.serial);
            c.analyzing = true;
            self.io.run(move || {
                let result = data.and_then(|w| w.apparent(start, rate));
                let _ = tx.send(Message::Measurement(serial, result));
            });
        } else if now >= c.next {
            c.recording.as_mut().unwrap().clear();
            let samples = calib::exp_sweep(
                output.spec.cfg.out_rate,
                calib::SWEEP_F1,
                calib::SWEEP_F2,
                calib::SWEEP_SECS,
                calib::SWEEP_AMP,
            );
            output.shared.test_start_host_ns.store(0, Ordering::Release);
            output
                .pending
                .push_back(RenderCmd::PlayTestSignal(samples.into_boxed_slice()));
            output.drain();
            c.sent = Some(now);
            c.next = now + Duration::from_secs_f64(calib::repetition_interval(total));
            let step = (c.trials.len() + 1) as u8;
            self.notices
                .retain(|n| !matches!(n, Notice::CalibrationProgress { .. }));
            self.notice(Notice::CalibrationProgress {
                device: id.clone(),
                name: self.name(&id),
                step,
                of: calib::REPETITIONS as u8,
            });
        }
    }
    pub(super) fn measurement(&mut self, serial: u64, value: Option<f64>) {
        let now = self.now();
        let Some(c) = self.calibration.as_mut().filter(|c| c.serial == serial) else {
            return;
        };
        c.trials.push(value);
        c.sent = None;
        c.analyzing = false;
        if c.trials.len() < calib::REPETITIONS {
            return;
        }
        let measured = match calib::aggregate(&c.trials) {
            Ok(r) => r.median,
            Err(e) => {
                self.cancel_calibration(Some(e.reason()));
                return;
            }
        };
        let id = c.devices.pop_front().unwrap();
        c.trials.clear();
        if id == c.reference {
            c.reference_apparent = Some(measured);
        }
        let after = calib::calibrated_after(
            c.reference_after,
            measured,
            c.reference_apparent.unwrap_or(measured),
        );
        let done = c.devices.is_empty();
        let device = self.devices.iter().find(|d| d.id == id).unwrap();
        let settings = self.settings.devices.get_mut(&id.0).unwrap();
        settings.calibrated_latency_ms = Some((after * 1000.) as f32);
        settings.calibrated_reported_ms =
            Some((device.reported_latency.after_timestamp.as_secs_f64() * 1000.) as f32);
        settings.calibration_provisional =
            bt(device.transport) && now - self.timing[&id].connected < Duration::from_secs(1800);
        self.dirty();
        self.notices
            .retain(|n| !matches!(n,Notice::RecalibrateSuggested{device,..} if device==&id));
        self.notice(Notice::CalibrationDone {
            device: id.clone(),
            name: self.name(&id),
            latency_ms: after * 1000.,
        });
        if done {
            self.cancel_calibration(None);
        }
    }
}
