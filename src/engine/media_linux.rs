//! Fuente de vídeo en Linux: decodifica un archivo con FFmpeg en su propio hilo
//! y publica cada fotograma a su hora. El audio entra en el mezclador como una
//! entrada más, al mismo reloj que la imagen.

use super::audio::{AudioInput, SAMPLE_RATE};
use super::capture::FrameSlot;
use platform::av::Asset;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const VIDEO_LEAD: Duration = Duration::from_millis(45);
const AUDIO_LEAD: Duration = Duration::from_millis(110);
const MAX_WAIT: Duration = Duration::from_millis(20);
const CHANNELS: usize = 2;

pub struct VideoControl {
    pub audio: Arc<AudioInput>,
    pub looping: AtomicBool,
}

impl Default for VideoControl {
    fn default() -> Self {
        Self { audio: Arc::new(AudioInput::default()), looping: AtomicBool::new(true) }
    }
}

/// Reproduce mientras existe; al soltarlo se detiene.
pub struct VideoPlayer {
    cancelled: Arc<AtomicBool>,
    control: Arc<VideoControl>,
}

impl VideoPlayer {
    pub fn start(path: &str, slot: Arc<FrameSlot>, control: Arc<VideoControl>, _active: Arc<AtomicBool>, fps: u32) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (path, stop, ctl) = (path.to_string(), cancelled.clone(), control.clone());
        let spawned = std::thread::Builder::new()
            .name("midulive-video".into())
            .spawn(move || play(&path, &slot, &ctl, &stop, fps));
        if let Err(e) = spawned {
            log::warn!("No se pudo arrancar el hilo de vídeo: {e}");
        }
        Self { cancelled, control }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.control.audio.clear();
    }
}

fn play(path: &str, slot: &FrameSlot, control: &VideoControl, cancelled: &AtomicBool, fps: u32) {
    if path.is_empty() {
        return;
    }
    let mut warned = false;
    while !std::path::Path::new(path).is_file() {
        if !warned {
            warned = true;
            log::warn!("Vídeo no encontrado: {path}; se esperará a que aparezca");
        }
        for _ in 0..20 {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let mut failures = 0;
    while !cancelled.load(Ordering::Relaxed) {
        let asset = Asset::open(path);
        let duration = asset.duration_secs();
        let known = duration.is_finite() && duration > 0.0 && duration < 1.0e7;
        let duration = Duration::from_secs_f64(if known { duration } else { 0.0 });
        let origin = super::sys::video_ticks(Instant::now(), fps).2;
        let reader = asset.reader(Duration::ZERO, true, SAMPLE_RATE, CHANNELS as u32);
        let mut reader = match reader {
            Ok(reader) => reader,
            Err(e) => {
                failures += 1;
                if failures <= 3 {
                    log::warn!("No se pudo leer el vídeo {path}: {e}");
                }
                if cancelled.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        let mut video = reader.next_video();
        let mut audio = reader.next_audio();
        let mut produced = false;
        while !cancelled.load(Ordering::Relaxed) {
            let elapsed = origin.elapsed();
            // Audio primero: el vídeo puede tardar y no debe retrasarlo.
            while let Some(sample) = &audio {
                if sample.pts > elapsed + AUDIO_LEAD {
                    break;
                }
                if let Some(at) = origin.checked_add(sample.pts) {
                    control.audio.push_interleaved(&sample.samples, sample.channels, Some(at));
                    produced = true;
                }
                audio = reader.next_audio();
            }
            while let Some(sample) = &video {
                if sample.pts > elapsed + VIDEO_LEAD {
                    break;
                }
                if let Some(at) = origin.checked_add(sample.pts) {
                    slot.schedule(at, sample.image.clone());
                    produced = true;
                }
                video = reader.next_video();
            }
            if video.is_none() && audio.is_none() {
                break;
            }
            let mut wait = MAX_WAIT;
            if let Some(sample) = &video {
                wait = wait.min(sample.pts.saturating_sub(elapsed + VIDEO_LEAD));
            }
            if let Some(sample) = &audio {
                wait = wait.min(sample.pts.saturating_sub(elapsed + AUDIO_LEAD));
            }
            std::thread::sleep(wait.max(Duration::from_millis(1)));
        }
        if let Some(error) = reader.finish() {
            log::warn!("Error leyendo el vídeo: {error}");
        }
        if cancelled.load(Ordering::Relaxed) {
            return;
        }
        if produced || failures > 0 {
            failures = 0;
        } else {
            failures += 1;
        }
        // Sin bucle: se queda el último fotograma hasta que se active o se quite la fuente.
        while !control.looping.load(Ordering::Relaxed) {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let next = origin + duration;
        let now = Instant::now();
        if known && now < next {
            std::thread::sleep((next - now).min(Duration::from_millis(250)));
        }
    }
}
