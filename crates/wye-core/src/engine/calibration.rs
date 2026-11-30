use crate::calib::{self, BlockStamp};
use rtrb::{Consumer, Producer, RingBuffer};
use std::collections::VecDeque;
use std::time::Instant;
use wye_platform::{CaptureInfo, DeviceId, InputHandler, Stream};

struct Microphone {
    audio: Producer<f32>,
    stamps: Producer<BlockStamp>,
    frame: u64,
}
impl InputHandler for Microphone {
    fn on_input(&mut self, mono: &[f32], info: &CaptureInfo) {
        if mono.is_empty() || self.stamps.slots() == 0 {
            return;
        }
        if let Ok(mut chunk) = self.audio.write_chunk_uninit(mono.len()) {
            let (a, b) = chunk.as_mut_slices();
            for (dst, src) in a.iter_mut().chain(b).zip(mono) {
                dst.write(*src);
            }
            // Both slices together contain exactly mono.len() initialized samples.
            unsafe { chunk.commit_all() };
            let _ = self.stamps.push(BlockStamp {
                first_index: self.frame,
                host_ns: info.host_time,
            });
            self.frame += mono.len() as u64;
        }
    }
}

pub(super) struct Recording {
    audio: Consumer<f32>,
    timestamps: Consumer<BlockStamp>,
    samples: Vec<f32>,
    stamps: Vec<BlockStamp>,
    base: u64,
}
impl Recording {
    pub fn new(rate: f64) -> (Self, Box<dyn InputHandler>) {
        let (audio, rx) = RingBuffer::new((2. * rate).ceil() as usize);
        let (stamps, tr) = RingBuffer::new(8192);
        (
            Self {
                audio: rx,
                timestamps: tr,
                samples: Vec::new(),
                stamps: Vec::new(),
                base: 0,
            },
            Box::new(Microphone {
                audio,
                stamps,
                frame: 0,
            }),
        )
    }
    pub fn drain(&mut self) {
        // The callback publishes the stamp after committing its samples.
        while let Ok(s) = self.timestamps.pop() {
            self.stamps.push(s);
        }
        let n = self.audio.slots();
        if let Ok(chunk) = self.audio.read_chunk(n) {
            self.samples.extend(chunk);
        }
    }
    pub fn clear(&mut self) {
        self.drain();
        self.base += self.samples.len() as u64;
        self.stamps.clear();
        self.samples.clear();
    }
    pub fn window(&self, start: u64, rate: f64, total: f64, mic: f64) -> Option<Window> {
        let (lo, hi) = calib::search_window(total, mic);
        let i0 = calib::index_of(&self.stamps, rate, start as f64 + lo * 1e9)
            .unwrap_or(self.base as f64)
            .floor()
            .max(self.base.max(self.stamps.first()?.first_index) as f64) as u64;
        let i1 = calib::index_of(&self.stamps, rate, start as f64 + hi * 1e9)?
            .ceil()
            .max(i0 as f64) as u64;
        let first = (i0 - self.base) as usize;
        let end = ((i1 - self.base) as usize).min(self.samples.len());
        let samples = self.samples.get(first..end)?;
        Some(Window {
            samples: samples.to_vec(),
            first: i0,
            stamps: self.stamps.clone(),
        })
    }
}

pub(super) struct Window {
    samples: Vec<f32>,
    first: u64,
    stamps: Vec<BlockStamp>,
}
impl Window {
    pub fn apparent(&self, start: u64, rate: f64) -> Option<f64> {
        let reference = calib::exp_sweep(
            rate,
            calib::SWEEP_F1,
            calib::SWEEP_F2,
            calib::SWEEP_SECS,
            calib::SWEEP_AMP,
        );
        let detected = calib::locate(&self.samples, &reference)?;
        let host = calib::host_of(&self.stamps, rate, self.first as f64 + detected.lag_frac)?;
        Some((host - start as f64) * 1e-9)
    }
}

pub(super) struct Calibration {
    pub serial: u64,
    pub mic: DeviceId,
    pub devices: VecDeque<DeviceId>,
    pub reference: DeviceId,
    pub reference_after: f64,
    pub reference_apparent: Option<f64>,
    pub awaiting_user: bool,
    pub opening: bool,
    pub input: Option<Box<dyn Stream>>,
    pub recording: Option<Recording>,
    pub rate: f64,
    pub mic_latency: f64,
    pub trials: Vec<Option<f64>>,
    pub sent: Option<Instant>,
    pub next: Instant,
    pub analyzing: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mic_records_blocks_without_allocating() {
        let (mut reader, mut mic) = Recording::new(48_000.);
        let info = CaptureInfo {
            host_time: 1_000_000_000,
            quality: wye_platform::TimestampQuality::Device,
            discontinuity: false,
        };
        let (_, allocs) = crate::test_alloc::count_allocs(|| mic.on_input(&[0.25; 256], &info));
        assert_eq!(allocs, 0);
        reader.drain();
        assert_eq!(reader.samples, vec![0.25; 256]);
        assert_eq!(reader.stamps[0].host_ns, info.host_time);
    }
}
