//! Builder-owned stream construction and control-thread handles.
use crate::anchor::Anchor;
use crate::pipeline::*;
use crate::resample::RubatoResampler;
use crate::stats::{CaptureStats, DeviceStats};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Instant;
use wye_platform::*;

type Job = Box<dyn FnOnce() + Send>;

pub(super) struct Builder(mpsc::Sender<Job>);
impl Builder {
    pub fn new(name: &str) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                for job in rx {
                    job();
                }
            })?;
        Ok(Self(tx))
    }
    pub fn run(&self, f: impl FnOnce() + Send + 'static) {
        let _ = self.0.send(Box::new(f));
    }
}

/// The callback polls the ring; retain commands that did not fit until it catches up.
pub(super) fn flush<T>(queue: &mut VecDeque<T>, tx: &mut rtrb::Producer<T>) {
    while let Some(cmd) = queue.pop_front() {
        if let Err(rtrb::PushError::Full(cmd)) = tx.push(cmd) {
            queue.push_front(cmd);
            break;
        }
    }
}

pub(super) struct Capture {
    pub stream: Box<dyn Stream>,
    pub ctl: CaptureControl,
    pub pending: VecDeque<CaptureCmd>,
    pub stats: Arc<CaptureStats>,
}
impl Capture {
    pub fn open(
        p: &dyn Platform,
        rate: f64,
        mute: bool,
        anchor: Arc<Anchor>,
    ) -> Result<Self, PlatformError> {
        let stats = Arc::new(CaptureStats::default());
        let (handler, ctl) = CaptureFanout::new(rate, anchor, stats.clone());
        let stream = p.open_capture(
            CaptureConfig {
                mute_original: mute,
                preferred_block_frames: 256,
            },
            Box::new(handler),
        )?;
        Ok(Self {
            stream,
            ctl,
            pending: VecDeque::new(),
            stats,
        })
    }
    pub fn update(&mut self) {
        while self.ctl.graveyard.pop().is_ok() {}
        flush(&mut self.pending, &mut self.ctl.cmds);
    }
}

#[derive(Clone, Debug)]
pub(super) struct OutputSpec {
    pub id: DeviceId,
    pub cfg: RendererConfig,
    pub capacity: usize,
    pub block: u32,
    pub high_quality: bool,
}

pub(super) struct Output {
    pub stream: Box<dyn Stream>,
    pub spec: OutputSpec,
    pub shared: Arc<SlotShared>,
    pub stats: Arc<DeviceStats>,
    pub ctl: RenderControl,
    pub attach: Option<rtrb::Producer<f32>>,
    pub slot: usize,
    pub pending: VecDeque<RenderCmd>,
    pub underruns: u64,
    pub discontinuities: u64,
    pub saturated_since: Option<Instant>,
    pub opened_host: u64,
}
impl Output {
    pub fn open(
        p: &dyn Platform,
        spec: OutputSpec,
        slot: usize,
        anchor: Arc<Anchor>,
    ) -> Result<Self, PlatformError> {
        let (producer, consumer) = slot_ring(spec.capacity);
        let shared = Arc::new(SlotShared::new());
        let stats = Arc::new(DeviceStats::default());
        let resampler =
            RubatoResampler::new(spec.cfg.src_rate, spec.cfg.out_rate, spec.high_quality)
                .map_err(|_| PlatformError::Unsupported("resampler format"))?;
        let (renderer, ctl) = MirrorRenderer::new(
            consumer,
            shared.clone(),
            anchor,
            Box::new(resampler),
            stats.clone(),
            spec.cfg,
        );
        let stream = p.open_output(
            &spec.id,
            OutputConfig {
                preferred_block_frames: spec.block,
            },
            Box::new(renderer),
        )?;
        Ok(Self {
            stream,
            spec,
            shared,
            stats,
            ctl,
            slot,
            attach: Some(producer),
            pending: VecDeque::new(),
            underruns: 0,
            discontinuities: 0,
            saturated_since: None,
            opened_host: p.now(),
        })
    }
    pub fn update(&mut self, next: &OutputSpec, jump: bool) {
        if self.spec.high_quality != next.high_quality {
            if let Ok(rs) =
                RubatoResampler::new(next.cfg.src_rate, next.cfg.out_rate, next.high_quality)
            {
                self.pending
                    .push_back(RenderCmd::SwapResampler(Box::new(rs)));
                self.spec.high_quality = next.high_quality;
            }
        }
        let old = &self.spec.cfg;
        let new = &next.cfg;
        if old.target_lambda_ns != new.target_lambda_ns
            || old.margin_frames != new.margin_frames
            || jump
        {
            self.pending.push_back(RenderCmd::SetTarget {
                lambda_ns: new.target_lambda_ns,
                jump: jump || old.target_lambda_ns.abs_diff(new.target_lambda_ns) > 4_000_000,
                margin_frames: new.margin_frames,
            });
        }
        if old.gain != new.gain {
            self.pending.push_back(RenderCmd::SetGain(new.gain));
        }
        if old.calibrated_after_ns != new.calibrated_after_ns {
            self.pending
                .push_back(RenderCmd::SetCalibratedAfter(new.calibrated_after_ns));
        }
        if old.muted != new.muted {
            self.pending.push_back(RenderCmd::Mute(new.muted));
        }
        self.spec.cfg = *new;
        self.drain();
    }
    pub fn drain(&mut self) {
        while self.ctl.graveyard.pop().is_ok() {}
        flush(&mut self.pending, &mut self.ctl.cmds);
    }
}

/// The reference output has no mirror ring. Schedule its clicks on the same host clock as
/// the train in the capture ring; a zero start disables the train immediately.
pub(super) struct ClickRenderer {
    pub start: Arc<AtomicU64>,
    pub rate: f64,
}
impl RenderHandler for ClickRenderer {
    fn on_render(&mut self, stereo: &mut [f32], info: &RenderInfo) {
        let start = self.start.load(Ordering::Acquire);
        stereo.fill(0.);
        if start == 0 {
            return;
        }
        for (k, lr) in stereo.chunks_exact_mut(2).enumerate() {
            let host = info
                .host_time
                .saturating_add((k as f64 * 1e9 / self.rate).round() as u64);
            if let Some(dt) = host.checked_sub(start) {
                let offset = (dt % 1_000_000_000) as f64;
                if offset < CLICK_SECONDS * 1e9 {
                    lr.fill(click_sample(
                        (offset * self.rate / 1e9).round() as usize,
                        click_len(self.rate),
                        self.rate,
                    ));
                }
            }
        }
    }
}
