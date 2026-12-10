//! Codificador de vídeo en Linux con libx264 (FFmpeg). H.264 en CPU; los
//! perfiles HEVC del ajuste se sirven como H.264 para que cualquier destino
//! funcione.

use super::flv::{self, MediaPacket};
use crate::config::{EncoderKind, H264Profile, RateControl};
use anyhow::{Result, anyhow};
use parking_lot::Mutex;
use platform::encode::{EncoderConfig, H264Encoder};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

#[derive(Clone, Debug)]
pub struct VideoEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub keyframe_sec: u32,
    pub kind: EncoderKind,
    pub profile: H264Profile,
    pub rate_control: RateControl,
    pub real_time: bool,
    pub quality: Option<f32>,
}

pub type PacketSink = Box<dyn Fn(MediaPacket) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyframeNeed {
    Now,
    Recovery,
}

pub type KeyframeRequester = Arc<dyn Fn(Option<u8>, KeyframeNeed) + Send + Sync>;

#[derive(Clone, Copy, Debug)]
pub struct FrameTick {
    pub index: u64,
    pub fps: u32,
    pub align: u64,
}

const RECOVERY_MAX_WAIT_SEC: u64 = 3;
const NO_GOP: u64 = u64::MAX;

pub struct KeyframeClock(Mutex<ClockState>);

struct ClockState {
    now: bool,
    recovery: bool,
    last_gop: u64,
    last_key_tick: u64,
    decided: Option<(u64, bool)>,
}

impl KeyframeClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(ClockState {
            now: true,
            recovery: false,
            last_gop: NO_GOP,
            last_key_tick: NO_GOP,
            decided: None,
        })))
    }

    fn request(&self, need: KeyframeNeed) {
        let mut state = self.0.lock();
        match need {
            KeyframeNeed::Now => state.now = true,
            KeyframeNeed::Recovery => state.recovery = true,
        }
    }

    fn decide(&self, tick: FrameTick, keyframe_sec: u32) -> bool {
        let mut state = self.0.lock();
        if let Some((index, keyframe)) = state.decided
            && index == tick.index
        {
            return keyframe;
        }
        if !tick.index.is_multiple_of(tick.align.max(1)) {
            return false;
        }
        let fps = u64::from(tick.fps.max(1));
        let gop_ticks = (fps * u64::from(keyframe_sec.clamp(1, 10))).max(1);
        let gop = tick.index / gop_ticks;
        let scheduled = std::mem::replace(&mut state.last_gop, gop) != gop;
        let now = std::mem::take(&mut state.now);
        let recovery = state.recovery && {
            let max_wait = RECOVERY_MAX_WAIT_SEC * fps;
            let until_next = gop_ticks - tick.index % gop_ticks;
            let last = state.last_key_tick;
            until_next > max_wait && (last == NO_GOP || tick.index.saturating_sub(last) >= max_wait)
        };
        let keyframe = scheduled || now || recovery;
        if keyframe {
            state.recovery = false;
            state.last_key_tick = tick.index;
        }
        state.decided = Some((tick.index, keyframe));
        keyframe
    }
}

/// En Linux no hay codificadores HEVC fiables en todas las GPUs y el H.264
/// siempre va por libx264 (CPU): se informa como software para que la interfaz
/// no prometa aceleración por hardware.
pub fn effective_kind(kind: EncoderKind) -> EncoderKind {
    let _ = kind;
    EncoderKind::H264Software
}

struct Shared {
    encoder: Mutex<H264Encoder>,
    keyframes: Arc<KeyframeClock>,
    sink: PacketSink,
    track: u8,
    cfg: VideoEncoderConfig,
    hardware: Option<bool>,
    encoded: AtomicU64,
    failed: AtomicU64,
    bitrate: AtomicU32,
    header_sent: AtomicBool,
}

pub struct VideoEncoder {
    shared: Arc<Shared>,
}

impl VideoEncoder {
    pub fn new(cfg: &VideoEncoderConfig, sink: PacketSink) -> Result<Self> {
        Self::new_track(cfg, 0, (cfg.width, cfg.height), sink)
    }

    pub fn new_track(cfg: &VideoEncoderConfig, track: u8, _input_size: (u32, u32), sink: PacketSink) -> Result<Self> {
        Self::new_in_group(cfg, track, _input_size, sink, KeyframeClock::new())
    }

    pub fn new_in_group(
        cfg: &VideoEncoderConfig,
        track: u8,
        _input_size: (u32, u32),
        sink: PacketSink,
        keyframes: Arc<KeyframeClock>,
    ) -> Result<Self> {
        let cfg = VideoEncoderConfig { kind: effective_kind(cfg.kind), ..cfg.clone() };
        let platform_cfg = EncoderConfig {
            width: cfg.width,
            height: cfg.height,
            fps: cfg.fps,
            bitrate_kbps: cfg.bitrate_kbps,
            keyframe_sec: cfg.keyframe_sec,
            profile: cfg.profile.label().to_string(),
            real_time: cfg.real_time,
            cbr: cfg.rate_control == RateControl::Cbr,
            quality: cfg.quality,
        };
        let encoder = H264Encoder::new(&platform_cfg).map_err(|e| anyhow!("{e:#}"))?;
        let bitrate = cfg.bitrate_kbps;
        Ok(Self {
            shared: Arc::new(Shared {
                encoder: Mutex::new(encoder),
                keyframes,
                sink,
                track,
                cfg,
                hardware: Some(false),
                encoded: AtomicU64::new(0),
                failed: AtomicU64::new(0),
                bitrate: AtomicU32::new(bitrate),
                header_sent: AtomicBool::new(false),
            }),
        })
    }

    pub fn hardware(&self) -> Option<bool> {
        self.shared.hardware
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.shared.bitrate.load(Ordering::Relaxed)
    }

    pub fn set_bitrate(&self, _kbps: u32) -> bool {
        false
    }

    pub fn request(&self, need: KeyframeNeed) {
        self.shared.keyframes.request(need);
    }

    fn keyframe_at(&self, tick: FrameTick) -> bool {
        self.shared.keyframes.decide(tick, self.shared.cfg.keyframe_sec)
    }

    #[cfg(test)]
    pub fn encode(&self, frame: &platform::cv::PixelBuffer, pts_ms: u64, _duration_ms: u64) -> bool {
        let fps = self.shared.cfg.fps.max(1);
        let tick = FrameTick { index: pts_ms * u64::from(fps) / 1000, fps, align: 1 };
        self.encode_at(frame, pts_ms, _duration_ms, tick)
    }

    pub fn encode_at(&self, frame: &platform::cv::PixelBuffer, pts_ms: u64, _duration_ms: u64, tick: FrameTick) -> bool {
        let force = self.keyframe_at(tick);
        let shared = &self.shared;
        let mut encoder = shared.encoder.lock();
        if !shared.header_sent.load(Ordering::Relaxed) {
            if let Some(header) = encoder.sequence_header() {
                (shared.sink)(flv::video_sequence_header_track(&header, false, shared.track));
                shared.header_sent.store(true, Ordering::Relaxed);
            }
        }
        match encoder.encode(frame, pts_ms.min(u64::from(u32::MAX)) as u32, force) {
            Ok(packets) => {
                for pkt in packets {
                    let packet = flv::video_frame_track(
                        pkt.data.len(),
                        pkt.keyframe,
                        pkt.pts_ms,
                        0,
                        false,
                        shared.track,
                        |body| {
                            body.extend_from_slice(&pkt.data);
                            true
                        },
                    );
                    if let Some(packet) = packet {
                        (shared.sink)(packet);
                    }
                }
                shared.encoded.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(e) => {
                shared.failed.fetch_add(1, Ordering::Relaxed);
                log::warn!("Codificador H.264: {e:#}");
                false
            }
        }
    }

    pub fn frames_encoded(&self) -> u64 {
        self.shared.encoded.load(Ordering::Relaxed)
    }

    pub fn frames_failed(&self) -> u64 {
        self.shared.failed.load(Ordering::Relaxed)
    }
}

#[allow(dead_code)]
fn _started() -> Instant {
    Instant::now()
}
