//! Real-time objects: capture fan-out and per-device renderer.
//! Everything here runs on OS real-time threads: no allocation, no locks, no I/O, no logging.
//! Structural changes arrive through SPSC command rings; objects that must be freed are sent
//! back to the control thread through "graveyard" rings.
//!
//! Timeline model: every captured frame has a global index (0 = first frame delivered to the
//! current [`CaptureFanout`]). The capture callback publishes `(W, t_W)` = (index after the
//! last written frame, host time of that frame boundary) through the [`Anchor`]. A renderer
//! knows the global index `R` of the next frame it will read from its ring, so the capture
//! time of any frame `p` is `t_W − (W − p)/f_in` and the latency of the frame it is about to
//! play is measured directly from device timestamps:
//!
//! ```text
//! λ = A + S/f_out − (t_W − (W − (R − LA))/f_in)
//! ```
//!
//! with `A` = host time at which the first output frame becomes audible, `S` = output frames
//! of inserted silence still to play and `LA` = the resampler's group delay in input frames.

use crate::anchor::Anchor;
use crate::control::{Controller, ControllerParams, Correction};
use crate::gain::GainSmoother;
use crate::resample::VarResampler;
use crate::stats::{CaptureStats, DeviceStats};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use wye_platform::{CaptureHandler, CaptureInfo, RenderHandler, RenderInfo, TimestampQuality};

/// Maximum simultaneously rendered devices.
pub const MAX_OUTPUTS: usize = 8;
/// Capacity of every control → real-time command ring.
pub const CMD_RING_CAPACITY: usize = 64;
/// Capacity of every real-time → control graveyard ring (drained by the control thread).
pub const GRAVEYARD_CAPACITY: usize = 32;
/// Commands handled per callback at most (bounded work per callback).
pub const MAX_CMDS_PER_CALLBACK: usize = 8;
/// Largest capture block (frames) the real-time scratch buffers are sized for.
pub const MAX_BLOCK_FRAMES: usize = 4096;
/// Length (output frames) of the fade-out / fade-in used around re-positions and resyncs.
pub const FADE_FRAMES: usize = 128;
/// Duration of one alignment click (seconds).
pub const CLICK_SECONDS: f64 = 0.002;
/// Peak amplitude of an alignment click (−6 dBFS).
pub const CLICK_AMPLITUDE: f32 = 0.5;
/// Carrier frequency of an alignment click (Hz).
const CLICK_HZ: f64 = 3000.0;
/// Ring capacity limits (seconds of source audio).
const RING_MIN_S: f64 = 2.0;
const RING_MAX_S: f64 = 8.0;
/// Headroom above the target latency kept in each device ring (seconds).
const RING_HEADROOM_S: f64 = 1.0;

/// Frames per device ring for a device with target latency `target_lambda_ns`, IO lead
/// (`lead_ns` = device buffer + safety offset) and output latency `after_ns`, when the capture
/// stream runs at `f_in` Hz: `clamp(λ_target − lead − after + 1 s, 2 s, 8 s) · f_in`.
/// The ring itself holds twice as many `f32` (interleaved stereo); see [`slot_ring`].
pub fn ring_capacity_frames(
    target_lambda_ns: i64,
    lead_ns: i64,
    after_ns: i64,
    f_in: f64,
) -> usize {
    let s = (target_lambda_ns as f64 - lead_ns as f64 - after_ns as f64) / 1e9 + RING_HEADROOM_S;
    let s = if s.is_finite() {
        s.clamp(RING_MIN_S, RING_MAX_S)
    } else {
        RING_MIN_S
    };
    (s * f_in.max(1.0)).ceil() as usize
}

/// Creates the interleaved-stereo ring between the capture slot (producer) and one renderer
/// (consumer), holding `capacity_frames` frames. Not real-time safe (allocates).
pub fn slot_ring(capacity_frames: usize) -> (rtrb::Producer<f32>, rtrb::Consumer<f32>) {
    rtrb::RingBuffer::new(capacity_frames.max(1) * 2)
}

/// Number of samples of one alignment click at `rate` Hz.
pub fn click_len(rate: f64) -> usize {
    ((CLICK_SECONDS * rate).round() as usize).max(1)
}

/// Sample `i` (0-based, `< len`) of an alignment click of `len` samples at `rate` Hz: a
/// Hann-windowed 3 kHz burst with peak [`CLICK_AMPLITUDE`]. Shared by the capture fan-out and
/// any renderer that synthesizes the same click directly. Real-time safe.
pub fn click_sample(i: usize, len: usize, rate: f64) -> f32 {
    if i >= len || len == 0 {
        return 0.0;
    }
    let x = (i as f64 + 0.5) / len as f64;
    let w = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * x).cos();
    let c = (2.0 * std::f64::consts::PI * CLICK_HZ * i as f64 / rate.max(1.0)).sin();
    (CLICK_AMPLITUDE as f64 * w * c) as f32
}

/// State shared between the capture slot feeding one device ring and that device's renderer.
pub struct SlotShared {
    /// Global frame index of the first frame written into the ring (`u64::MAX` = not yet).
    pub start_frame: AtomicU64,
    /// Set by the capture callback when the ring was full and a block was dropped.
    pub overflowed: AtomicBool,
    /// Number of captured blocks dropped for this output since it was attached.
    pub overflows: AtomicU64,
    /// Set by the renderer when its target was unreachable: λ_eff − λ_target in ns (0 = ok).
    pub late_ns: AtomicI64,
    /// Absolute acoustic latency selected by an unreachable position or resync (0 = reachable).
    reachable_ns: AtomicI64,
    /// Host time (ns) of the first sample of the last test signal played (calibration).
    pub test_start_host_ns: AtomicU64,
}

impl SlotShared {
    pub fn new() -> Self {
        SlotShared {
            start_frame: AtomicU64::new(u64::MAX),
            overflowed: AtomicBool::new(false),
            overflows: AtomicU64::new(0),
            late_ns: AtomicI64::new(0),
            reachable_ns: AtomicI64::new(0),
            test_start_host_ns: AtomicU64::new(0),
        }
    }
    /// The renderer's last reachable target, or the requested target when it was attainable.
    pub fn effective_target_ns(&self, requested_ns: i64) -> i64 {
        match self.reachable_ns.load(Ordering::Relaxed) {
            0 => requested_ns,
            measured => measured,
        }
    }
}

impl Default for SlotShared {
    fn default() -> Self {
        Self::new()
    }
}

/// Commands from the control thread to the capture callback.
pub enum CaptureCmd {
    /// Start feeding `producer` (interleaved stereo f32 ring) in `slot`.
    Attach {
        slot: usize,
        producer: rtrb::Producer<f32>,
        shared: Arc<SlotShared>,
    },
    /// Stop feeding `slot`; producer and shared handle go back through the graveyard.
    Detach { slot: usize },
    /// Add a click train to every slot (alignment helper): clicks start at
    /// global frame `start_frame`, every `period_frames`, `count` times.
    InjectClicks {
        start_frame: u64,
        period_frames: u64,
        count: u32,
    },
}

/// Things the capture callback hands back for deallocation on the control thread.
pub enum CaptureGarbage {
    Slot(rtrb::Producer<f32>, Arc<SlotShared>),
}

/// Control-thread ends of a [`CaptureFanout`]'s rings.
pub struct CaptureControl {
    /// Send [`CaptureCmd`]s here.
    pub cmds: rtrb::Producer<CaptureCmd>,
    /// Drain regularly (every ~100 ms) and drop the items on the control thread.
    pub graveyard: rtrb::Consumer<CaptureGarbage>,
}

/// Fixed-size holding area for objects the graveyard ring could not take yet (it was full).
/// Items are retried on every callback, so nothing is ever dropped on a real-time thread.
struct Stash<T, const N: usize> {
    items: [Option<T>; N],
}

impl<T, const N: usize> Stash<T, N> {
    fn new() -> Self {
        Stash {
            items: std::array::from_fn(|_| None),
        }
    }

    fn free(&self) -> usize {
        self.items.iter().filter(|i| i.is_none()).count()
    }

    /// Retry pushing every held item.
    fn flush(&mut self, gy: &mut rtrb::Producer<T>) {
        for it in self.items.iter_mut() {
            if let Some(x) = it.take() {
                if let Err(rtrb::PushError::Full(x)) = gy.push(x) {
                    *it = Some(x);
                    return; // ring full: keep the rest for the next callback
                }
            }
        }
    }

    /// Hand `x` to the control thread (now, or later if the ring is full). Callers check
    /// `free()` first; if the stash were nevertheless full the object is leaked rather than
    /// freed on the real-time thread.
    fn put(&mut self, gy: &mut rtrb::Producer<T>, x: T) {
        let x = match gy.push(x) {
            Ok(()) => return,
            Err(rtrb::PushError::Full(x)) => x,
        };
        if let Some(slot) = self.items.iter_mut().find(|i| i.is_none()) {
            *slot = Some(x);
        } else {
            debug_assert!(false, "graveyard stash overflow");
            std::mem::forget(x);
        }
    }
}

/// Active alignment click train (global capture frame numbers).
#[derive(Clone, Copy)]
struct ClickTrain {
    start: u64,
    period: u64,
    count: u32,
    len: u64,
}

impl ClickTrain {
    /// Does any click overlap frames `[f, f + n)`?
    fn overlaps(&self, f: u64, n: u64) -> bool {
        let end = f.saturating_add(n);
        if self.count == 0 || n == 0 || end <= self.start {
            return false;
        }
        let offset = f.saturating_sub(self.start);
        let index = offset.checked_div(self.period).unwrap_or(0);
        if index >= self.count as u64 {
            return false;
        }
        let phase = offset - index * self.period;
        phase < self.len
            || (self.period > 0
                && index + 1 < self.count as u64
                && end - self.start > (index + 1).saturating_mul(self.period))
    }

    /// Click sample at global frame `g` (0 outside the clicks).
    fn value_at(&self, g: u64, rate: f64) -> f32 {
        if g < self.start {
            return 0.0;
        }
        let d = g - self.start;
        let k = d.checked_div(self.period).unwrap_or(0);
        let off = d - k * self.period;
        if k >= self.count as u64 || off >= self.len {
            return 0.0;
        }
        click_sample(off as usize, self.len as usize, rate)
    }
}

/// Capture callback: copies every block into each attached device ring and publishes the anchor.
pub struct CaptureFanout {
    pub slots: [Option<(rtrb::Producer<f32>, Arc<SlotShared>)>; MAX_OUTPUTS],
    pub cmds: rtrb::Consumer<CaptureCmd>,
    pub graveyard: rtrb::Producer<CaptureGarbage>,
    pub anchor: Arc<Anchor>,
    pub rate: f64,
    /// Global index of the next frame (counts inserted silence too). Starts at 0; a new
    /// CaptureFanout and Anchor are created on every capture rebuild.
    pub frames: u64,
    pub stats: Arc<CaptureStats>,
    pending_garbage: Stash<CaptureGarbage, MAX_OUTPUTS>,
    clicks: Option<ClickTrain>,
    /// Peak of the current one-second window and of the previous one.
    peak_window: f32,
    peak_prev: f32,
    peak_window_frames: u64,
}

impl CaptureFanout {
    /// Creates the capture callback for a stream running at `rate` Hz together with the
    /// control-thread ends of its command ring ([`CMD_RING_CAPACITY`]) and graveyard ring
    /// ([`GRAVEYARD_CAPACITY`]). `anchor` must be fresh (one per capture stream). No slot is
    /// attached yet: send [`CaptureCmd::Attach`] for each device after its output stream opened.
    /// Not real-time safe (allocates).
    pub fn new(rate: f64, anchor: Arc<Anchor>, stats: Arc<CaptureStats>) -> (Self, CaptureControl) {
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(CMD_RING_CAPACITY);
        let (gy_tx, gy_rx) = rtrb::RingBuffer::new(GRAVEYARD_CAPACITY);
        let fanout = CaptureFanout {
            slots: std::array::from_fn(|_| None),
            cmds: cmd_rx,
            graveyard: gy_tx,
            anchor,
            rate,
            frames: 0,
            stats,
            pending_garbage: Stash::new(),
            clicks: None,
            peak_window: 0.0,
            peak_prev: 0.0,
            peak_window_frames: 0,
        };
        (
            fanout,
            CaptureControl {
                cmds: cmd_tx,
                graveyard: gy_rx,
            },
        )
    }

    /// C1: apply at most [`MAX_CMDS_PER_CALLBACK`] commands. A command that releases an object
    /// is left queued while the graveyard stash is full.
    fn process_commands(&mut self) {
        self.pending_garbage.flush(&mut self.graveyard);
        for _ in 0..MAX_CMDS_PER_CALLBACK {
            let releases = match self.cmds.peek() {
                Ok(CaptureCmd::InjectClicks { .. }) => false,
                Ok(_) => true,
                Err(_) => break,
            };
            if releases && self.pending_garbage.free() == 0 {
                break;
            }
            let Ok(cmd) = self.cmds.pop() else { break };
            match cmd {
                CaptureCmd::Attach {
                    slot,
                    producer,
                    shared,
                } => {
                    if slot < MAX_OUTPUTS {
                        shared.start_frame.store(self.frames, Ordering::Release);
                        if let Some((p, s)) = self.slots[slot].replace((producer, shared)) {
                            self.pending_garbage
                                .put(&mut self.graveyard, CaptureGarbage::Slot(p, s));
                        }
                    } else {
                        debug_assert!(false, "slot {slot} out of range");
                        self.pending_garbage
                            .put(&mut self.graveyard, CaptureGarbage::Slot(producer, shared));
                    }
                }
                CaptureCmd::Detach { slot } => {
                    if let Some((p, s)) = self.slots.get_mut(slot).and_then(Option::take) {
                        self.pending_garbage
                            .put(&mut self.graveyard, CaptureGarbage::Slot(p, s));
                    }
                }
                CaptureCmd::InjectClicks {
                    start_frame,
                    period_frames,
                    count,
                } => {
                    self.clicks = (count > 0).then_some(ClickTrain {
                        start: start_frame,
                        period: period_frames,
                        count,
                        len: click_len(self.rate) as u64,
                    });
                }
            }
        }
    }

    fn update_peak(&mut self, stereo: &[f32], n: usize) -> bool {
        let mut peak = 0.0f32;
        for &s in stereo {
            peak = peak.max(s.abs());
        }
        self.peak_window = self.peak_window.max(peak);
        self.peak_window_frames = self.peak_window_frames.saturating_add(n as u64);
        if self.peak_window_frames as f64 >= self.rate {
            self.peak_prev = self.peak_window;
            self.peak_window = 0.0;
            self.peak_window_frames = 0;
        }
        self.stats
            .peak
            .store(self.peak_prev.max(self.peak_window) as f64);
        peak == 0.0
    }
}

/// Copies `src` into `dst`, adding the click train when it overlaps (global frame of
/// `src[0]` = `first_frame`).
fn write_block(
    dst: &mut [MaybeUninit<f32>],
    src: &[f32],
    first_frame: u64,
    clicks: Option<&ClickTrain>,
    rate: f64,
) {
    match clicks {
        None => {
            for (d, s) in dst.iter_mut().zip(src) {
                d.write(*s);
            }
        }
        Some(c) => {
            for (i, (d, s)) in dst.iter_mut().zip(src).enumerate() {
                let g = first_frame + (i / 2) as u64;
                d.write(*s + c.value_at(g, rate));
            }
        }
    }
}

impl CaptureHandler for CaptureFanout {
    fn on_capture(&mut self, stereo: &[f32], info: &CaptureInfo) {
        let n = stereo.len() / 2;
        let stereo = &stereo[..n * 2];
        // C1
        self.process_commands();

        // C2: whole block into every ring, or the whole block is dropped for that ring.
        let f0 = self.frames;
        let clicks = self.clicks.filter(|c| c.overlaps(f0, n as u64));
        let mut dropped_blocks = 0;
        if n > 0 {
            for (producer, shared) in self.slots.iter_mut().flatten() {
                match producer.write_chunk_uninit(n * 2) {
                    Ok(mut chunk) => {
                        let (a, b) = chunk.as_mut_slices();
                        let split = a.len();
                        write_block(a, &stereo[..split], f0, clicks.as_ref(), self.rate);
                        let f_b = f0 + (split / 2) as u64;
                        write_block(b, &stereo[split..], f_b, clicks.as_ref(), self.rate);
                        // SAFETY: both slices were fully initialized above (a + b = 2n samples).
                        unsafe { chunk.commit_all() };
                    }
                    Err(_) => {
                        dropped_blocks += 1;
                        shared.overflows.fetch_add(1, Ordering::Relaxed);
                        shared.overflowed.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
        if let Some(c) = self.clicks {
            // Forget a finished train.
            let end = f0 + n as u64;
            if !c.overlaps(end, u64::MAX - end) {
                self.clicks = None;
            }
        }

        // C3: publish the end of this block.
        self.frames = self.frames.saturating_add(n as u64);
        let dur_ns = (n as f64 * 1e9 / self.rate.max(1.0)).round() as u64;
        self.anchor
            .publish(self.frames, info.host_time.saturating_add(dur_ns));

        // C4 / C5
        let st = &self.stats;
        st.callback_clock.store(
            info.quality == TimestampQuality::CallbackClock,
            Ordering::Relaxed,
        );
        st.callbacks.fetch_add(1, Ordering::Relaxed);
        st.frames.fetch_add(n as u64, Ordering::Relaxed);
        st.last_callback_host_ns
            .store(info.host_time, Ordering::Relaxed);
        if dropped_blocks != 0 {
            st.overflows.fetch_add(dropped_blocks, Ordering::Relaxed);
        }
        if info.discontinuity {
            st.discontinuities.fetch_add(1, Ordering::Relaxed);
        }
        if self.update_peak(stereo, n) {
            self.stats
                .all_zero_callbacks
                .fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Commands from the control thread to a render callback. Boxed payloads are moved in and the
/// replaced objects go back through the renderer's graveyard.
pub enum RenderCmd {
    /// New target λ in ns. `jump = true` performs an immediate crossfaded re-position;
    /// otherwise the PI loop slews to it. `margin_frames` = (capture block + jitter allowance)
    /// · f_in: the headroom kept between the read position and the newest captured frame when
    /// positioning, so the minimum latency the planner computes is exactly reachable.
    /// Clears `late_ns`.
    SetTarget {
        lambda_ns: i64,
        jump: bool,
        margin_frames: u32,
    },
    /// Linear gain: slider gain already combined with the system-volume factor.
    SetGain(f32),
    /// Calibrated output-timestamp → acoustic latency (ns); `None` = use `RenderInfo::after_timestamp`.
    SetCalibratedAfter(Option<i64>),
    Mute(bool),
    /// Replace the resampler (source or device rate changed). Implies a jump.
    SwapResampler(Box<dyn VarResampler>),
    /// Play a pre-generated mono test signal directly into the output after gain (calibration).
    PlayTestSignal(Box<[f32]>),
}

pub enum RenderGarbage {
    Resampler(Box<dyn VarResampler>),
    TestSignal(Box<[f32]>),
}

/// Control-thread ends of a [`MirrorRenderer`]'s rings.
pub struct RenderControl {
    /// Send [`RenderCmd`]s here.
    pub cmds: rtrb::Producer<RenderCmd>,
    /// Drain regularly (every ~100 ms) and drop the items on the control thread.
    pub graveyard: rtrb::Consumer<RenderGarbage>,
}

/// Initial settings of a [`MirrorRenderer`].
#[derive(Clone, Copy, Debug)]
pub struct RendererConfig {
    /// Capture stream rate f_in (Hz).
    pub src_rate: f64,
    /// Device rate f_out (Hz).
    pub out_rate: f64,
    /// Target latency λ_target (ns): capture → acoustic output.
    pub target_lambda_ns: i64,
    /// Positioning headroom in source frames (see [`RenderCmd::SetTarget`]).
    pub margin_frames: u32,
    /// Linear gain.
    pub gain: f32,
    pub muted: bool,
    /// Calibrated output latency (ns) overriding the reported one.
    pub calibrated_after_ns: Option<i64>,
    pub controller: ControllerParams,
}

impl RendererConfig {
    /// Defaults for everything except rates and target: unity gain, not muted, no calibration,
    /// default controller.
    pub fn new(src_rate: f64, out_rate: f64, target_lambda_ns: i64, margin_frames: u32) -> Self {
        RendererConfig {
            src_rate,
            out_rate,
            target_lambda_ns,
            margin_frames,
            gain: 1.0,
            muted: false,
            calibrated_after_ns: None,
            controller: ControllerParams::DEFAULT,
        }
    }
}

/// Garbage held back while the graveyard ring is full.
const RENDER_STASH: usize = 4;

/// Render callback for one output device.
pub struct MirrorRenderer {
    pub ring: rtrb::Consumer<f32>,
    pub shared: Arc<SlotShared>,
    pub cmds: rtrb::Consumer<RenderCmd>,
    pub graveyard: rtrb::Producer<RenderGarbage>,
    pub anchor: Arc<Anchor>,
    pub resampler: Box<dyn VarResampler>,
    pub controller: Controller,
    pub gain: GainSmoother,
    pub target_gain: f32,
    pub muted: bool,
    pub src_rate: f64,
    pub out_rate: f64,
    pub target_lambda_ns: i64,
    /// Effective target actually used by the controller (= target, or the reachable λ when the
    /// target is unreachable; then `shared.late_ns = lambda_eff_ns − target_lambda_ns`).
    pub lambda_eff_ns: i64,
    pub margin_frames: u32,
    pub calibrated_after_ns: Option<i64>,
    /// Global index of the next input frame to read from the ring (= ring read pointer,
    /// `start_frame + frames popped`). Advanced only by frames actually read or skipped.
    pub p_next_input: u64,
    /// Output frames of silence still to emit before resuming (inserted delay).
    pub silence_out: u64,
    /// Remaining frames of fade-in after a (re)position.
    pub fade_in_left: u32,
    pub positioned: bool,
    /// Test signal being played and its read position.
    pub test_signal: Option<(Box<[f32]>, usize)>,
    pub stats: Arc<DeviceStats>,
    /// `start_frame` has been seen and `p_next_input` initialized from it.
    started: bool,
    /// Audio from the ring has been output since the last (re)position: a re-position must
    /// fade the old stream out first.
    playing: bool,
    /// Replacement resampler, swapped in at the next positioning (after the fade-out that
    /// still needs the old one).
    pending_resampler: Option<Box<dyn VarResampler>>,
    pending_garbage: Stash<RenderGarbage, RENDER_STASH>,
}

/// Per-chunk timing context of one render callback.
#[derive(Clone, Copy)]
struct ChunkCtx {
    /// A − t_W (ns) for the first frame of the chunk.
    a_rel_ns: f64,
    /// Anchor frame index W.
    w: u64,
    discontinuity: bool,
}

impl MirrorRenderer {
    /// Creates the renderer for one device together with the control-thread ends of its
    /// command ring ([`CMD_RING_CAPACITY`]) and graveyard ring ([`GRAVEYARD_CAPACITY`]).
    /// `ring` is the consumer half of [`slot_ring`]; the producer half is attached to the
    /// capture fan-out with `CaptureCmd::Attach` using the same `shared`. The renderer plays
    /// silence until the slot is attached and positions itself on its first callback after
    /// that. Not real-time safe (allocates).
    pub fn new(
        ring: rtrb::Consumer<f32>,
        shared: Arc<SlotShared>,
        anchor: Arc<Anchor>,
        resampler: Box<dyn VarResampler>,
        stats: Arc<DeviceStats>,
        cfg: RendererConfig,
    ) -> (Self, RenderControl) {
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(CMD_RING_CAPACITY);
        let (gy_tx, gy_rx) = rtrb::RingBuffer::new(GRAVEYARD_CAPACITY);
        let gain = if cfg.muted { 0.0 } else { cfg.gain };
        let r = MirrorRenderer {
            ring,
            shared,
            cmds: cmd_rx,
            graveyard: gy_tx,
            anchor,
            resampler,
            controller: Controller::new(cfg.controller),
            gain: GainSmoother::new(cfg.out_rate, gain),
            target_gain: cfg.gain,
            muted: cfg.muted,
            src_rate: cfg.src_rate,
            out_rate: cfg.out_rate,
            target_lambda_ns: cfg.target_lambda_ns,
            lambda_eff_ns: cfg.target_lambda_ns,
            margin_frames: cfg.margin_frames,
            calibrated_after_ns: cfg.calibrated_after_ns,
            p_next_input: 0,
            silence_out: 0,
            fade_in_left: 0,
            positioned: false,
            test_signal: None,
            stats,
            started: false,
            playing: false,
            pending_resampler: None,
            pending_garbage: Stash::new(),
        };
        (
            r,
            RenderControl {
                cmds: cmd_tx,
                graveyard: gy_rx,
            },
        )
    }

    /// R1. Commands that release an object are accepted only while two stash entries are
    /// free (one for the object itself, one reserved for a deferred resampler swap).
    fn process_commands(&mut self) {
        self.pending_garbage.flush(&mut self.graveyard);
        for _ in 0..MAX_CMDS_PER_CALLBACK {
            let releases = match self.cmds.peek() {
                Ok(RenderCmd::SwapResampler(_)) | Ok(RenderCmd::PlayTestSignal(_)) => true,
                Ok(_) => false,
                Err(_) => break,
            };
            if releases && self.pending_garbage.free() < 2 {
                break;
            }
            let Ok(cmd) = self.cmds.pop() else { break };
            match cmd {
                RenderCmd::SetTarget {
                    lambda_ns,
                    jump,
                    margin_frames,
                } => {
                    self.target_lambda_ns = lambda_ns;
                    self.lambda_eff_ns = lambda_ns;
                    self.margin_frames = margin_frames;
                    self.set_late();
                    if jump {
                        self.positioned = false;
                    }
                }
                RenderCmd::SetGain(g) => self.target_gain = g,
                RenderCmd::SetCalibratedAfter(a) => self.calibrated_after_ns = a,
                RenderCmd::Mute(m) => self.muted = m,
                RenderCmd::SwapResampler(r) => {
                    if let Some(old) = self.pending_resampler.replace(r) {
                        self.pending_garbage
                            .put(&mut self.graveyard, RenderGarbage::Resampler(old));
                    }
                    self.positioned = false;
                }
                RenderCmd::PlayTestSignal(sig) => {
                    if let Some((old, _)) = self.test_signal.replace((sig, 0)) {
                        self.pending_garbage
                            .put(&mut self.graveyard, RenderGarbage::TestSignal(old));
                    }
                }
            }
        }
    }

    #[inline]
    fn la(&self) -> f64 {
        self.resampler.delay_input_frames()
    }

    /// λ (ns) of the next stream frame, which becomes audible at `t_W + a_rel_ns`.
    fn measure(&self, a_rel_ns: f64, w: u64) -> f64 {
        let back = w as f64 - (self.p_next_input as f64 - self.la());
        a_rel_ns + self.silence_out as f64 * 1e9 / self.out_rate + back * 1e9 / self.src_rate
    }

    fn avail_frames(&self) -> usize {
        self.ring.slots() / 2
    }

    /// Drop up to `k` frames from the ring; returns the frames actually skipped.
    fn skip(&mut self, k: usize) -> usize {
        let k = k.min(self.avail_frames());
        if k == 0 {
            return 0;
        }
        match self.ring.read_chunk(k * 2) {
            Ok(chunk) => {
                chunk.commit_all();
                self.p_next_input = self.p_next_input.saturating_add(k as u64);
                k
            }
            Err(_) => 0,
        }
    }

    /// Output the current stream into `out`: pending silence first, then resampled ring data.
    /// Advances `p_next_input` by the frames actually read and applies the fade-in.
    fn render_stream(&mut self, out: &mut [f32], delta: f64) {
        let frames = out.len() / 2;
        let sil = (self.silence_out.min(frames as u64)) as usize;
        out[..sil * 2].fill(0.0);
        self.silence_out -= sil as u64;
        let m = frames - sil;
        if m == 0 {
            return;
        }
        let seg = &mut out[sil * 2..frames * 2];
        self.resampler.set_correction(delta);
        let need = self.resampler.input_needed(m);
        let take = need.min(self.avail_frames());
        let used = match self.ring.read_chunk(take * 2) {
            Ok(chunk) => {
                let (a, b) = chunk.as_slices();
                let used = self.resampler.process(a, b, take, seg).min(take);
                chunk.commit(used * 2);
                used
            }
            Err(_) => {
                seg.fill(0.0);
                0
            }
        };
        self.p_next_input = self.p_next_input.saturating_add(used as u64);
        if used < need {
            self.stats.underruns.fetch_add(1, Ordering::Relaxed);
        }
        self.playing = true;
        if self.fade_in_left > 0 {
            for fr in seg.chunks_exact_mut(2) {
                if self.fade_in_left == 0 {
                    break;
                }
                let g = (FADE_FRAMES as u32 - self.fade_in_left + 1) as f32 / FADE_FRAMES as f32;
                fr[0] *= g;
                fr[1] *= g;
                self.fade_in_left -= 1;
            }
        }
    }

    /// Continue the old stream for `min(len, FADE_FRAMES)` frames with a linear fade-out.
    /// Returns the number of frames written.
    fn fade_out_old(&mut self, out: &mut [f32]) -> usize {
        let f = (out.len() / 2).min(FADE_FRAMES);
        if f == 0 {
            return 0;
        }
        let delta = self.controller.delta();
        self.render_stream(&mut out[..f * 2], delta);
        for (i, fr) in out[..f * 2].chunks_exact_mut(2).enumerate() {
            let g = (f - i) as f32 / (f + 1) as f32;
            fr[0] *= g;
            fr[1] *= g;
        }
        f
    }

    fn set_late(&self) {
        let late = self
            .lambda_eff_ns
            .saturating_sub(self.target_lambda_ns)
            .max(0);
        self.shared.late_ns.store(late, Ordering::Relaxed);
        self.shared.reachable_ns.store(
            if late > 0 { self.lambda_eff_ns } else { 0 },
            Ordering::Relaxed,
        );
    }

    /// R4: choose the read position so that the frame audible at `t_W + a_rel_ns` has λ equal
    /// to the target (or the closest reachable value). `m` = output frames still to render
    /// in this chunk.
    fn position(&mut self, a_rel_ns: f64, w: u64, m: usize) {
        if let Some(new) = self.pending_resampler.take() {
            let old = std::mem::replace(&mut self.resampler, new);
            self.pending_garbage
                .put(&mut self.graveyard, RenderGarbage::Resampler(old));
        }
        let fin = self.src_rate;
        let target = self.target_lambda_ns as f64;
        let ideal = w as f64 + self.la() + (a_rel_ns - target) * fin / 1e9;
        let mut p_star = ideal.round() as i64;
        let need = self.resampler.input_needed(m.max(1)) as i64;
        let wi = w as i64;
        let limit = wi - need - self.margin_frames as i64;
        let unreachable = p_star > limit;
        if unreachable {
            p_star = limit;
        }
        let r = self.p_next_input as i64;
        if p_star >= r {
            self.skip((p_star - r) as usize);
            self.silence_out = 0;
        } else {
            self.silence_out = ((r - p_star) as f64 * self.out_rate / fin).round() as u64;
        }
        self.resampler.reset();
        self.controller.reset_error();
        self.fade_in_left = FADE_FRAMES as u32;
        self.positioned = true;
        self.lambda_eff_ns = if unreachable {
            (self.measure(a_rel_ns, w).round() as i64).max(self.target_lambda_ns)
        } else {
            self.target_lambda_ns
        };
        self.set_late();
    }

    /// R7: remove a measured latency step of `s` seconds (positive = late).
    fn resync(&mut self, s: f64, m: usize) {
        let fout = self.out_rate;
        let fin = self.src_rate;
        if s > 0.0 {
            let d = self.silence_out.min((s * fout).round().max(0.0) as u64);
            self.silence_out -= d;
            let s2 = (s - d as f64 / fout).max(0.0);
            let want = s2 * fin;
            let k_want = want.round() as usize;
            let need = self.resampler.input_needed(m.max(1));
            let k_max = self
                .avail_frames()
                .saturating_sub(need)
                .saturating_sub(self.margin_frames as usize);
            let k = self.skip(k_want.min(k_max));
            if k < k_want {
                let rest_ns = (want - k as f64) / fin * 1e9;
                self.lambda_eff_ns = self.lambda_eff_ns.saturating_add(rest_ns.round() as i64);
                self.set_late();
            }
        } else if s < 0.0 {
            self.silence_out = self.silence_out.saturating_add((-s * fout).round() as u64);
        }
        self.resampler.reset();
        self.fade_in_left = FADE_FRAMES as u32;
        self.stats.resyncs.fetch_add(1, Ordering::Relaxed);
    }

    /// R4–R8 for one chunk of at most `max_out_frames()` frames.
    fn render_chunk(&mut self, out: &mut [f32], ctx: ChunkCtx) {
        let m = out.len() / 2;
        let frame_ns = 1e9 / self.out_rate;
        let mut pos = 0usize;
        let mut faded = false;
        // R4
        if !self.positioned {
            if self.playing {
                pos = self.fade_out_old(out);
                faded = true;
            }
            self.position(ctx.a_rel_ns + pos as f64 * frame_ns, ctx.w, m - pos);
        }
        // R5
        let a_rel = ctx.a_rel_ns + pos as f64 * frame_ns;
        let lambda = self.measure(a_rel, ctx.w);
        let e = lambda - self.lambda_eff_ns as f64;
        // R6
        let (delta, corr) =
            self.controller
                .update(e / 1e9, m as f64 / self.out_rate, ctx.discontinuity);
        // R7
        if let Correction::Resync { seconds } = corr {
            if !faded && self.playing {
                pos += self.fade_out_old(&mut out[pos * 2..]);
            }
            self.resync(seconds, m - pos);
        }
        // R8
        if pos < m {
            self.render_stream(&mut out[pos * 2..m * 2], delta);
        }
        let st = &self.stats;
        st.error_raw.store(e / 1e9);
        st.lambda.store(lambda / 1e9);
        st.delta.store(delta);
    }

    /// R9 (part): write the test signal over the output, after gain, ignoring mute.
    fn play_test_signal(&mut self, out: &mut [f32], host_time: u64) {
        let Some((sig, at)) = self.test_signal.as_mut() else {
            return;
        };
        if *at < sig.len() {
            if *at == 0 {
                self.shared
                    .test_start_host_ns
                    .store(host_time, Ordering::Release);
            }
            for fr in out.chunks_exact_mut(2) {
                let Some(&v) = sig.get(*at) else { break };
                fr[0] = v;
                fr[1] = v;
                *at += 1;
            }
        }
        if *at >= sig.len() && self.pending_garbage.free() >= 2 {
            if let Some((sig, _)) = self.test_signal.take() {
                self.pending_garbage
                    .put(&mut self.graveyard, RenderGarbage::TestSignal(sig));
            }
        }
    }
}

impl RenderHandler for MirrorRenderer {
    fn on_render(&mut self, stereo: &mut [f32], info: &RenderInfo) {
        let n = stereo.len() / 2;
        let out = &mut stereo[..n * 2];
        {
            let st = &self.stats;
            st.callbacks.fetch_add(1, Ordering::Relaxed);
            st.last_callback_host_ns
                .store(info.host_time, Ordering::Relaxed);
            if info.discontinuity {
                st.discontinuities.fetch_add(1, Ordering::Relaxed);
            }
        }
        // R1
        self.process_commands();

        // R2
        let start = self.shared.start_frame.load(Ordering::Acquire);
        let anchor = self.anchor.read();
        let (Some((w, t_w)), false) = (anchor, start == u64::MAX) else {
            out.fill(0.0);
            self.play_test_signal(out, info.host_time);
            return;
        };
        if !self.started {
            self.started = true;
            self.p_next_input = start;
            self.positioned = false;
            self.playing = false;
            self.shared.overflowed.store(false, Ordering::Relaxed);
        }

        // R3
        let after_ns = self
            .calibrated_after_ns
            .unwrap_or_else(|| info.after_timestamp.as_nanos().min(i64::MAX as u128) as i64);
        let a_ns = (info.host_time as i64).saturating_add(after_ns);
        let a_rel_ns = a_ns.saturating_sub(t_w as i64) as f64;

        // R4–R8, chunked to the resampler's limit.
        let max = self.resampler.max_out_frames().max(1);
        let mut off = 0usize;
        while off < n {
            let m = (n - off).min(max);
            let ctx = ChunkCtx {
                a_rel_ns: a_rel_ns + off as f64 * 1e9 / self.out_rate,
                w,
                discontinuity: info.discontinuity && off == 0,
            };
            self.render_chunk(&mut out[off * 2..(off + m) * 2], ctx);
            off += m;
        }

        // R9
        let g = if self.muted { 0.0 } else { self.target_gain };
        self.gain.apply(g, out);
        self.play_test_signal(out, info.host_time);

        // R10
        let st = &self.stats;
        st.error_filtered.store(self.controller.filtered_error());
        let buffered = w.saturating_sub(self.p_next_input) as f64 / self.src_rate;
        st.buffered.store(buffered);
        st.saturated_callbacks
            .store(self.controller.stats.saturated_updates, Ordering::Relaxed);
    }
}
