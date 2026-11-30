//! Drive the audio callbacks with hardware frame counters, independently of wall-clock time.
use std::sync::{atomic::Ordering::Relaxed, Arc};
use std::time::Duration;
use wye_core::pipeline::*;
use wye_core::resample::RubatoResampler;
use wye_platform::{CaptureHandler, CaptureInfo, RenderHandler, RenderInfo, TimestampQuality};

#[global_allocator]
static ALLOCATOR: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

const RATE: f64 = 48_000.;
const START: u64 = 5_000_000_000;
fn timestamp(seconds: f64) -> u64 {
    START + (seconds * 1e9).round() as u64
}
fn capture(fan: &mut CaptureFanout, block: &[f32], time: f64) {
    fan.on_capture(
        block,
        &CaptureInfo {
            host_time: timestamp(time),
            quality: TimestampQuality::Device,
            discontinuity: false,
        },
    );
}
fn render(renderer: &mut MirrorRenderer, block: &mut [f32], time: f64) {
    renderer.on_render(
        block,
        &RenderInfo {
            host_time: timestamp(time),
            quality: TimestampQuality::Device,
            after_timestamp: Duration::ZERO,
            discontinuity: false,
        },
    );
}
fn attach(
    fan: &CaptureFanout,
    control: &mut CaptureControl,
    i: usize,
    rate: f64,
    target: i64,
    margin: u32,
) -> (MirrorRenderer, RenderControl) {
    let (producer, reader) = slot_ring(96_000);
    let shared = Arc::new(SlotShared::new());
    assert!(control
        .cmds
        .push(CaptureCmd::Attach {
            slot: i,
            producer,
            shared: shared.clone()
        })
        .is_ok());
    MirrorRenderer::new(
        reader,
        shared,
        fan.anchor.clone(),
        Box::new(RubatoResampler::new(RATE, rate, false).unwrap()),
        Default::default(),
        RendererConfig::new(RATE, rate, target, margin),
    )
}
fn no_alloc(f: impl FnOnce()) {
    let before = assert_no_alloc::violation_count();
    assert_no_alloc::assert_no_alloc(f);
    assert_eq!(assert_no_alloc::violation_count(), before);
}

#[test]
fn position_against_the_acoustic_output() {
    for (target, margin, reachable) in [(310_000_000, 0, true), (0, 640, false)] {
        let (mut fan, mut control) =
            CaptureFanout::new(RATE, Default::default(), Default::default());
        let (mut r, _) = attach(&fan, &mut control, 0, RATE, target, margin);
        let mut out = [0.; 960];
        let mut input = [0.; 960];
        let mut peak = (0.0f32, 0.);
        no_alloc(|| {
            for i in 0..400 {
                let t = i as f64 * 0.010;
                input.fill(0.);
                if i == 100 {
                    input[0] = 1.;
                    input[1] = 1.;
                }
                capture(&mut fan, &input, t);
                render(&mut r, &mut out, t + 0.010);
                if i == 0 {
                    assert!(r.stats.error_raw.load().abs() < 1. / RATE);
                    assert_eq!(r.shared.late_ns.load(Relaxed) == 0, reachable);
                }
                for (j, fr) in out.chunks_exact(2).enumerate() {
                    if fr[0].abs() > peak.0 {
                        peak = (fr[0].abs(), t + 0.010 + j as f64 / RATE);
                    }
                }
            }
        });
        let target_seconds = (target + r.shared.late_ns.load(Relaxed)) as f64 / 1e9;
        assert!(peak.0 > 0.5);
        assert!((peak.1 - 1. - target_seconds).abs() <= 1.1 / RATE);
        assert_eq!(r.stats.underruns.load(Relaxed), 0);
        assert_eq!(r.stats.resyncs.load(Relaxed), 0);
    }
}

#[test]
fn twenty_milliseconds_of_starvation_produce_one_resync() {
    let (mut fan, mut control) = CaptureFanout::new(RATE, Default::default(), Default::default());
    // Two complete 480-frame source blocks remain in the ring when the capture callback stalls.
    let (mut r, _) = attach(&fan, &mut control, 0, RATE, 31_354_167, 0);
    let mut out = [0.; 960];
    let mut captured = 0usize;
    let mut baseline = 0.;
    let mut missing = 0;
    no_alloc(|| {
        for i in 0..250 {
            if !(100..104).contains(&i) {
                while captured <= i {
                    capture(&mut fan, &[0.2; 960], captured as f64 * 0.010);
                    captured += 1;
                }
            }
            let before = r.p_next_input;
            render(&mut r, &mut out, (i + 1) as f64 * 0.010);
            if (100..104).contains(&i) {
                missing += 480 - (r.p_next_input - before);
            }
            if i == 99 {
                baseline = r.stats.lambda.load();
            }
            if i == 104 {
                assert!((r.stats.lambda.load() - baseline - 0.020).abs() < 1. / RATE);
            }
        }
    });
    assert_eq!(missing, 960);
    assert_eq!(r.stats.underruns.load(Relaxed), 2);
    assert_eq!(r.stats.resyncs.load(Relaxed), 1);
    assert!((r.stats.lambda.load() - baseline).abs() < 1. / RATE);
}

#[test]
fn fanout_drops_whole_blocks_and_returns_detached_slots() {
    let (mut fan, mut control) = CaptureFanout::new(RATE, Default::default(), Default::default());
    let slots: Vec<_> = (0..3)
        .map(|i| {
            let (producer, reader) = slot_ring(16);
            let shared = Arc::new(SlotShared::new());
            assert!(control
                .cmds
                .push(CaptureCmd::Attach {
                    slot: i,
                    producer,
                    shared: shared.clone()
                })
                .is_ok());
            (reader, shared)
        })
        .collect();
    no_alloc(|| {
        capture(&mut fan, &[0.3; 32], 0.);
        fan.on_capture(
            &[0.5; 32],
            &CaptureInfo {
                host_time: timestamp(16. / RATE),
                quality: TimestampQuality::CallbackClock,
                discontinuity: false,
            },
        );
        assert!(fan.stats.callback_clock.load(Relaxed));
        for i in 0..3 {
            assert!(control.cmds.push(CaptureCmd::Detach { slot: i }).is_ok());
        }
        capture(&mut fan, &[0.8; 32], 32. / RATE);
    });
    assert_eq!(fan.stats.overflows.load(Relaxed), 3);
    assert!(!fan.stats.callback_clock.load(Relaxed));
    assert_eq!(control.graveyard.slots(), 3);
    for (mut reader, shared) in slots {
        assert!(shared.overflowed.load(Relaxed));
        assert_eq!(shared.overflows.load(Relaxed), 1);
        assert_eq!(reader.slots(), 32);
        assert!((0..32).all(|_| reader.pop().unwrap() == 0.3));
    }
}

#[test]
fn alignment_clicks_cross_callback_and_ring_boundaries() {
    let (mut fan, mut commands) = CaptureFanout::new(RATE, Default::default(), Default::default());
    let (producer, mut reader) = slot_ring(149);
    assert!(commands
        .cmds
        .push(CaptureCmd::Attach {
            slot: 0,
            producer,
            shared: Arc::new(SlotShared::new()),
        })
        .is_ok());
    assert!(commands
        .cmds
        .push(CaptureCmd::InjectClicks {
            start_frame: 43,
            period_frames: 250,
            count: 2,
        })
        .is_ok());
    let len = click_len(RATE);
    let mut peak = 0.0f32;
    for block in 0usize..10 {
        no_alloc(|| capture(&mut fan, &[0.125; 128], block as f64 * 64. / RATE));
        for sample in 0..64 {
            let frame = block * 64 + sample;
            let click = [43, 293]
                .into_iter()
                .find_map(|start| frame.checked_sub(start).filter(|&offset| offset < len))
                .map_or(0., |offset| click_sample(offset, len, RATE));
            let left = reader.pop().unwrap();
            assert_eq!(left, 0.125 + click);
            assert_eq!(reader.pop().unwrap(), left);
            peak = peak.max(click.abs());
        }
    }
    assert!(peak > 0.45);
}

#[test]
fn test_signal_bypasses_mute_and_is_reclaimed() {
    let (mut fan, mut cap) = CaptureFanout::new(RATE, Default::default(), Default::default());
    let (mut r, mut control) = attach(&fan, &mut cap, 0, RATE, 20_000_000, 0);
    let replacement = Box::new(RubatoResampler::new(RATE, RATE, true).unwrap());
    assert!(control
        .cmds
        .push(RenderCmd::SwapResampler(replacement))
        .is_ok());
    assert!(control.cmds.push(RenderCmd::Mute(true)).is_ok());
    assert!(control
        .cmds
        .push(RenderCmd::PlayTestSignal(
            vec![0.25; 400].into_boxed_slice()
        ))
        .is_ok());
    let mut out = [0.; 512];
    no_alloc(|| {
        capture(&mut fan, &[0.; 512], 0.);
        render(&mut r, &mut out, 256. / RATE);
        assert!(out.iter().all(|x| *x == 0.25));
        capture(&mut fan, &[0.; 512], 256. / RATE);
        render(&mut r, &mut out, 512. / RATE);
    });
    assert!(out[..288].iter().all(|x| *x == 0.25));
    assert!(out[288..].iter().all(|x| *x == 0.));
    assert_eq!(
        r.shared.test_start_host_ns.load(Relaxed),
        timestamp(256. / RATE)
    );
    assert!(matches!(
        control.graveyard.pop(),
        Ok(RenderGarbage::Resampler(_))
    ));
    assert!(matches!(
        control.graveyard.pop(),
        Ok(RenderGarbage::TestSignal(_))
    ));
}

#[test]
fn three_drifting_devices_run_for_ten_minutes_without_allocation() {
    let (mut fan, mut control) = CaptureFanout::new(RATE, Default::default(), Default::default());
    let rates = [48_000., 44_100., 16_000.];
    let blocks = [256usize, 441, 160];
    let ppms = [0., 300., -300.];
    let mut devices = rates
        .into_iter()
        .enumerate()
        .map(|(i, rate)| attach(&fan, &mut control, i, rate, 60_000_000, 256))
        .collect::<Vec<_>>();
    let mut outs = blocks.map(|n| vec![0.; n * 2]);
    let mut samples = [0u64; 3];
    let mut captured = 0;
    let mut peak_ms = [0.0f64; 3];
    no_alloc(|| loop {
        let cap_end = (captured + 256) as f64 / RATE;
        let next = [0, 1, 2].map(|i| samples[i] as f64 / (rates[i] * (1. + ppms[i] / 1e6)));
        let i = (0..3).min_by(|&i, &j| next[i].total_cmp(&next[j])).unwrap();
        if next[i].min(cap_end) > 600. {
            break;
        }
        if cap_end <= next[i] {
            capture(&mut fan, &[0.3; 512], captured as f64 / RATE);
            captured += 256;
        } else {
            let r = &mut devices[i].0;
            render(r, &mut outs[i], next[i] + blocks[i] as f64 / rates[i]);
            samples[i] += blocks[i] as u64;
            if next[i] > 60. {
                peak_ms[i] = peak_ms[i].max(r.stats.error_raw.load().abs() * 1e3);
            }
        }
    });
    assert_eq!(fan.stats.overflows.load(Relaxed), 0);
    for (i, (r, _)) in devices.into_iter().enumerate() {
        assert!(peak_ms[i] < 0.1, "{} Hz: {:.4} ms", rates[i], peak_ms[i]);
        assert!((r.stats.delta.load() * 1e6 - ppms[i]).abs() < 1.);
        assert_eq!(r.stats.resyncs.load(Relaxed), 0);
        assert_eq!(r.stats.underruns.load(Relaxed), 0);
    }
}
