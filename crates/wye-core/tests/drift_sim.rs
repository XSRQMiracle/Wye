//! A day on independent capture and playback clocks. Callback delivery follows the jittered
//! wake-up clock. The oracle timestamps the actual source frame against the hardware clocks,
//! independently of the (possibly noisy) timestamps supplied to the renderer.
#[path = "support/rng.rs"]
mod rng;
use rng::Rng;
use std::sync::{atomic::Ordering::Relaxed, Arc};
use std::time::Duration;
use wye_core::pipeline::{
    slot_ring, CaptureCmd, CaptureFanout, MirrorRenderer, RendererConfig, SlotShared,
};
use wye_core::resample::VarResampler;
use wye_platform::{CaptureHandler, CaptureInfo, RenderHandler, RenderInfo, TimestampQuality};

const DAY: f64 = 86_400.;
const WARMUP: f64 = 120.;
const RATE: f64 = 48000.;
const CAP: usize = 512;
const REFERENCE: f64 = 0.250;
const STALL_RESERVE: f64 = 0.300;
const GROUP_DELAY: f64 = 64.;

// Ratio changes preserve the fractional source-frame position. Only sample values are
// immaterial to a timing simulation. The ring, read accounting, fades, controller and
// resyncs all run in the production renderer.
struct ClockResampler {
    nominal_step: f64,
    step: f64,
    fraction: f64,
}

impl VarResampler for ClockResampler {
    fn set_correction(&mut self, delta: f64) {
        self.step = self.nominal_step / (1.0 + delta);
    }
    fn input_needed(&mut self, n: usize) -> usize {
        (self.fraction + n as f64 * self.step).floor() as usize
    }
    fn process(&mut self, _: &[f32], _: &[f32], valid: usize, out: &mut [f32]) -> usize {
        let end = self.fraction + (out.len() / 2) as f64 * self.step;
        self.fraction = end.fract();
        valid.min(end as usize)
    }
    fn delay_input_frames(&self) -> f64 {
        GROUP_DELAY
    }
    fn max_out_frames(&self) -> usize {
        4096
    }
    fn reset(&mut self) {
        self.fraction = 0.;
    }
}

#[derive(Clone, Copy)]
struct Output {
    rate: f64,
    ppm: f64,
    block: usize,
    safety: f64,
    after: f64,
    start: f64,
}
fn outputs(scenario: u8) -> Vec<Output> {
    let configs: &[(f64, f64, usize, f64, f64, f64)] = match scenario {
        1..=3 => &[
            (48000., -200., 512, 0.5, 12., 0.21),
            (48000., -50., 480, 1., 5., 0.33),
            (44100., 100., 1024, 2., 150., 0.47),
            (
                48000.,
                if scenario == 3 { 900. } else { 300. },
                256,
                1.,
                40.,
                0.55,
            ),
        ],
        4 => &[
            (48000., 50., 512, 0.5, 12., 0.21),
            (48000., 5., 512, 0.5, 12., 0.29),
            (48000., 50., 480, 0.5, 12., 0.37),
        ],
        5 => &[
            (44100., 80., 512, 0.5, 12., 0.21),
            (16000., -150., 256, 2., 120., 0.33),
            (96000., 20., 1024, 0.5, 8., 0.47),
            (24000., -400., 480, 2., 100., 0.55),
        ],
        6 => &[(48000., 1500., 512, 0.5, 10., 0.21)],
        _ => unreachable!(),
    };
    configs
        .iter()
        .map(|&(rate, ppm, block, safety_ms, after_ms, start)| Output {
            rate,
            ppm,
            block,
            safety: safety_ms / 1000.,
            after: after_ms / 1000.,
            start,
        })
        .collect()
}
fn jitter(rng: &mut Rng, heavy: bool) -> f64 {
    let (sigma, p, lo, hi) = if heavy {
        (0.001, 0.03, 0.002, 0.008)
    } else {
        (0.0003, 0.01, 0.001, 0.003)
    };
    let base = 0.0005 + (rng.normal() * sigma).abs();
    if rng.uniform() < p {
        base + rng.range(lo, hi)
    } else {
        base
    }
}
struct Stalls {
    windows: Vec<(f64, f64)>,
    next: usize,
}
impl Stalls {
    fn new(enabled: bool, producer: bool, rng: &mut Rng) -> Self {
        let (mean, min, max) = if producer {
            (300., 0.020, 0.080)
        } else {
            (600., 0.005, 0.060)
        };
        let mut windows = Vec::new();
        if enabled {
            let mut begin = rng.exp(mean);
            while begin < DAY {
                let end = begin + rng.range(min, max);
                windows.push((begin, end));
                begin = end + rng.exp(mean);
            }
        }
        Self { windows, next: 0 }
    }
    fn available_at(&mut self, wake: f64) -> f64 {
        while self.next < self.windows.len() && self.windows[self.next].1 < wake {
            self.next += 1;
        }
        self.windows
            .get(self.next)
            .filter(|(begin, _)| *begin <= wake)
            .map_or(wake, |(_, end)| *end)
    }
}
struct Measurements {
    // Each bin's upper edge is an upper bound on the absolute acoustic error in microseconds.
    histogram: Vec<u64>,
    samples: u64,
    max_error_ms: f64,
    first: (f64, u64),
    last: (f64, u64),
    delta_mean: f64,
    hf_squared: f64,
    last_runaway: Option<f64>,
    min_spacing: f64,
    max_spacing: f64,
}
impl Measurements {
    fn new() -> Self {
        Self {
            histogram: vec![0; 40_001],
            samples: 0,
            max_error_ms: 0.,
            first: (0., 0),
            last: (0., 0),
            delta_mean: 0.,
            hf_squared: 0.,
            last_runaway: None,
            min_spacing: f64::INFINITY,
            max_spacing: 0.,
        }
    }
    fn observe(&mut self, time: f64, period: f64, error: f64, delta: f64, runaway: bool) {
        let ppm = delta * 1e6;
        self.delta_mean += (1. - (-period / 5.).exp()) * (ppm - self.delta_mean);
        if time < WARMUP {
            return;
        }
        let ms = error * 1000.;
        let bin = ((ms.abs() * 1000.).ceil() as usize).min(self.histogram.len() - 1);
        self.histogram[bin] += 1;
        self.samples += 1;
        self.max_error_ms = self.max_error_ms.max(ms.abs());
        if time < WARMUP + 1800. {
            self.first.0 += ms;
            self.first.1 += 1;
        }
        if time > DAY - 1800. {
            self.last.0 += ms;
            self.last.1 += 1;
        }
        self.hf_squared += (ppm - self.delta_mean).powi(2);
        if runaway {
            if let Some(last) = self.last_runaway {
                self.min_spacing = self.min_spacing.min(time - last);
                self.max_spacing = self.max_spacing.max(time - last);
            }
            self.last_runaway = Some(time);
        }
    }
    fn p999_ms(&self) -> f64 {
        let rank = self.samples / 1000 + 1;
        let mut n = 0;
        for (i, &count) in self.histogram.iter().enumerate().rev() {
            n += count;
            if n >= rank {
                return i as f64 / 1000.;
            }
        }
        unreachable!()
    }
}
struct Device {
    config: Output,
    renderer: MirrorRenderer,
    stats: Measurements,
    out: Vec<f32>,
    next_dac: f64,
    next_wake: f64,
    stalls: Stalls,
    lost: bool,
    impossible_deadlines: u64,
    unforced_underruns: u64,
}
fn timestamp(t: f64) -> u64 {
    ((t + 1.) * 1e9).round() as u64
}
fn run(scenario: u8, quality: TimestampQuality, target: f64) {
    let mut rng = Rng::new(7);
    let heavy = scenario == 3;
    let stalls = matches!(scenario, 2 | 3 | 5);
    let mut cap_stalls = Stalls::new(stalls, true, &mut rng);
    let (mut fan, mut control) = CaptureFanout::new(RATE, Default::default(), Default::default());
    let mut devices = Vec::new();
    for (i, config) in outputs(scenario).into_iter().enumerate() {
        let (tx, rx) = slot_ring((2. * RATE) as usize);
        let shared = Arc::new(SlotShared::new());
        assert!(control
            .cmds
            .push(CaptureCmd::Attach {
                slot: i,
                producer: tx,
                shared: shared.clone()
            })
            .is_ok());
        let step = RATE / config.rate;
        let (renderer, _control) = MirrorRenderer::new(
            rx,
            shared,
            fan.anchor.clone(),
            Box::new(ClockResampler {
                nominal_step: step,
                step,
                fraction: 0.,
            }),
            Default::default(),
            RendererConfig::new(RATE, config.rate, (target * 1e9) as i64, CAP as u32),
        );
        let period = config.block as f64 / config.rate;
        devices.push(Device {
            config,
            renderer,
            stats: Measurements::new(),
            out: vec![0.; config.block * 2],
            next_dac: config.start + period + config.safety,
            next_wake: config.start + jitter(&mut rng, heavy),
            stalls: Stalls::new(stalls, false, &mut rng),
            lost: false,
            impossible_deadlines: 0,
            unforced_underruns: 0,
        });
    }
    let capture_ppm = |t: f64| match scenario {
        4 => 0.,
        3 => 15. + 20. * (std::f64::consts::TAU * t / 1200.).sin(),
        _ => 15.,
    };
    let period = CAP as f64 / RATE;
    let mut end = period / (1. + capture_ppm(0.) * 1e-6);
    let mut delivery = cap_stalls.available_at(end + jitter(&mut rng, heavy));
    let mut cap_block = 0usize;
    // The 2 s device rings bound the source-clock history needed by the oracle.
    let mut boundaries = [0.; 256];
    let silence = [0.; CAP * 2];
    loop {
        let (i, next) = devices
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| a.next_wake.total_cmp(&b.next_wake))
            .map(|(i, d)| (i, d.next_wake))
            .unwrap();
        if delivery.min(next) > DAY {
            break;
        }
        if delivery <= next {
            let measured = match quality {
                TimestampQuality::Device => end + rng.normal() * 5e-6,
                TimestampQuality::CallbackClock => delivery - 0.0005,
            };
            fan.on_capture(
                &silence,
                &CaptureInfo {
                    host_time: timestamp(measured - period),
                    quality,
                    discontinuity: false,
                },
            );
            cap_block += 1;
            boundaries[cap_block % 256] = end;
            end += period / (1. + capture_ppm(end) * 1e-6);
            delivery = cap_stalls
                .available_at(end + jitter(&mut rng, heavy))
                .max(delivery);
            continue;
        }
        let d = &mut devices[i];
        let c = d.config;
        let period = c.block as f64 / c.rate;
        let dac = d.next_dac;
        let available = d.stalls.available_at(next);
        let missed = available > next && available > dac - c.safety / 2.;
        if available > next && !missed {
            d.next_wake = available;
            continue;
        }
        let ppm = c.ppm
            + if heavy {
                match i {
                    0 => 30. * (std::f64::consts::TAU * dac / 900.).sin(),
                    1 if dac >= DAY / 2. => 80.,
                    2 => 30. * (std::f64::consts::TAU * dac / 1500.).sin(),
                    _ => 0.,
                }
            } else {
                0.
            };
        d.next_dac += period / (1. + ppm * 1e-6);
        d.next_wake = (d.next_dac - period - c.safety + jitter(&mut rng, heavy)).max(next);
        if missed {
            d.lost = true;
            continue;
        }
        let measured = match quality {
            TimestampQuality::Device => dac + rng.normal() * 5e-6,
            TimestampQuality::CallbackClock => next + period + c.safety - 0.0005,
        };
        let r = &mut d.renderer;
        let source = r.p_next_input as f64 - GROUP_DELAY;
        let pending = r.silence_out as f64 / c.rate;
        let runaway = r.controller.stats.runaway_resyncs;
        // The last frame due in this callback must already have been captured,
        // including the filter's source lookahead. A pause in delivery can
        // make exact acoustic alignment impossible for a slow output.
        let latest_required = dac + c.after + period - target + GROUP_DELAY / RATE;
        let latest_captured = boundaries[cap_block % 256];
        let impossible = latest_required > latest_captured;
        d.impossible_deadlines += u64::from(impossible);
        let underruns_before = r.stats.underruns.load(Relaxed);
        r.on_render(
            &mut d.out,
            &RenderInfo {
                host_time: timestamp(measured),
                quality,
                after_timestamp: Duration::from_secs_f64(c.after),
                discontinuity: quality == TimestampQuality::Device && d.lost,
            },
        );
        if !impossible && r.stats.underruns.load(Relaxed) > underruns_before {
            d.unforced_underruns += 1;
        }
        d.lost = false;
        if source >= 0. {
            let b = (source / CAP as f64).floor() as usize;
            assert!(cap_block - b < 255 && b < cap_block);
            let begin = boundaries[b % 256];
            let cap_time =
                begin + (boundaries[(b + 1) % 256] - begin) * (source / CAP as f64 - b as f64);
            let error = dac + c.after + pending - cap_time - target;
            d.stats.observe(
                next,
                period,
                error,
                r.stats.delta.load(),
                r.controller.stats.runaway_resyncs != runaway,
            );
        }
    }
    assert_eq!(fan.stats.overflows.load(Relaxed), 0);
    for d in devices {
        let m = d.stats;
        let p999 = m.p999_ms();
        let drift = (m.last.0 / m.last.1 as f64 - m.first.0 / m.first.1 as f64).abs();
        let hf = (m.hf_squared / m.samples as f64).sqrt();
        let underruns = d.renderer.stats.underruns.load(Relaxed);
        let reference_ms = target * 1e3;
        let spacing = if scenario == 6 {
            format!(
                " runaway interval {:.2}..{:.2}s",
                m.min_spacing, m.max_spacing
            )
        } else {
            String::new()
        };
        eprintln!("S{scenario} {quality:?} {}Hz/{:+}ppm target={reference_ms:.0}ms: p99.9={p999:.3}ms drift={drift:.5}ms HF={hf:.2}ppm peak={:.3}ms underruns={underruns} impossible={} unforced={}{}", d.config.rate, d.config.ppm, m.max_error_ms, d.impossible_deadlines, d.unforced_underruns, spacing);
        // At a 250 ms target, 150 ms of acoustic delay and two 1024-frame blocks
        // at 44.1 kHz leave under 54 ms for the source, which may stall for 80 ms.
        // Compare each observed starvation with the independently timed deadline.
        let starved_baseline =
            target == REFERENCE && matches!(scenario, 2 | 3) && d.config.rate == 44_100.;
        if starved_baseline {
            assert!(underruns > 0);
            assert_eq!(d.unforced_underruns, 0);
            assert!(underruns <= d.impossible_deadlines);
        } else {
            assert_eq!(underruns, 0);
        }
        if scenario == 6 {
            assert!(m.max_error_ms <= 11. && drift <= 0.1);
            assert!(m.min_spacing.is_finite() && m.min_spacing >= 15. && m.max_spacing <= 25.);
            let expected_min = ((DAY - WARMUP) / 25.).floor() as u64;
            assert!(d.renderer.controller.stats.runaway_resyncs >= expected_min);
        } else {
            let (limit, hf_limit) = if quality == TimestampQuality::Device {
                (0.5, 5.)
            } else {
                (4., 30.)
            };
            assert!(drift <= 0.05);
            if !starved_baseline || quality == TimestampQuality::CallbackClock {
                assert!(p999 <= limit && hf <= hf_limit);
            }
        }
    }
}
macro_rules! scenario {
    ($test:ident,$id:literal) => {
        #[test]
        #[ignore = "24 hours on simulated hardware clocks"]
        fn $test() {
            for quality in [TimestampQuality::Device, TimestampQuality::CallbackClock] {
                run($id, quality, REFERENCE);
                if matches!($id, 2 | 3) {
                    run($id, quality, STALL_RESERVE);
                }
            }
        }
    };
}
scenario!(steady, 1);
scenario!(stalls, 2);
scenario!(harsh, 3);
scenario!(beat, 4);
scenario!(rates, 5);
scenario!(overlimit, 6);
