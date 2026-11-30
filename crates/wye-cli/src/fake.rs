//! A clocked stereo loopback for exercising the same commands without opening an OS device.

use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use wye_core::testing::{device, FakePlatform, ManualClock};
use wye_platform::{DeviceId, Transport};

pub const MIRROR: &str = "fake-headphones";
const RATE: f64 = 48_000.0;
const FRAMES: usize = 256;

pub struct Audio {
    pub platform: Arc<FakePlatform>,
    stop: Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl Audio {
    pub fn start() -> Self {
        let clock = ManualClock::new();
        let default = device("fake-speakers", Transport::BuiltIn, RATE, 85.0);
        let mirror = device(MIRROR, Transport::Usb, RATE, 8.0);
        let mut mic = device("fake-mic", Transport::BuiltIn, RATE, 5.0);
        mic.buffer_frames = FRAMES as u32;
        let mic_id = mic.id.clone();
        let platform = FakePlatform::new(vec![default, mirror], Some("fake-speakers"))
            .with_clock(clock.clone());
        platform.inputs.lock().unwrap().push(mic);
        let platform = Arc::new(platform);
        let (stop, rx) = mpsc::channel();
        let audio = platform.clone();
        let worker = thread::spawn(move || {
            let start = Instant::now();
            let mut frames = 0u64;
            let source = vec![0.02; FRAMES * 2];
            let mut microphone = [0.0; FRAMES];
            loop {
                let host = clock.host_ns();
                audio.drive_capture_with(&source, host);
                microphone.fill(0.0);
                for id in audio.live_outputs() {
                    mix(&audio, &id, host, &mut microphone);
                }
                audio.drive_input(&mic_id, &microphone, host);
                frames += FRAMES as u64;
                let elapsed = Duration::from_secs_f64(frames as f64 / RATE);
                if rx.recv_timeout((start + elapsed).saturating_duration_since(Instant::now()))
                    != Err(mpsc::RecvTimeoutError::Timeout)
                {
                    break;
                }
                clock.advance(elapsed.saturating_sub(clock.elapsed()));
            }
        });
        Self {
            platform,
            stop,
            worker: Some(worker),
        }
    }
}

fn mix(audio: &FakePlatform, id: &DeviceId, host: u64, mic: &mut [f32]) {
    let output = audio.drive_render(id, FRAMES, host);
    for (dst, stereo) in mic.iter_mut().zip(output.chunks_exact(2)) {
        *dst += (stereo[0] + stereo[1]) * 0.5;
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
