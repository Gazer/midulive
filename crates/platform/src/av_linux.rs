//! Lectura de archivos de vídeo/audio en Linux con libavformat y libavcodec.
//!
//! Sustituye a `AVAssetReader` de macOS: entrega fotogramas BGRA y bloques de
//! audio float32 intercalado a la frecuencia que pida el motor.

use crate::cv::PixelBuffer;
use ffmpeg_next as ffmpeg;
use ffmpeg::ChannelLayout;
use ffmpeg::codec::{self, decoder};
use ffmpeg::format::{self, Pixel};
use ffmpeg::software::scaling;
use ffmpeg::{frame, media};
use std::collections::VecDeque;
use std::time::Duration;

pub struct Asset {
    path: String,
    duration: f64,
    has_audio: bool,
    has_video: bool,
}

pub struct VideoSample {
    pub pts: Duration,
    pub image: PixelBuffer,
}

pub struct AudioSample {
    pub pts: Duration,
    pub samples: Vec<f32>,
    pub rate: u32,
    pub channels: usize,
}

impl Asset {
    pub fn open(path: &str) -> Self {
        let (duration, has_audio, has_video) = match format::input(path) {
            Ok(input) => {
                let duration = if input.duration() > 0 { input.duration() as f64 / 1_000_000.0 } else { 0.0 };
                let has_audio = input.streams().best(media::Type::Audio).is_some();
                let has_video = input.streams().best(media::Type::Video).is_some();
                (duration, has_audio, has_video)
            }
            Err(e) => {
                log::warn!("No se pudo abrir el vídeo {path}: {e}");
                (0.0, false, false)
            }
        };
        Self { path: path.to_string(), duration, has_audio, has_video }
    }

    pub fn duration_secs(&self) -> f64 {
        self.duration
    }

    pub fn has_audio(&self) -> bool {
        self.has_audio
    }

    pub fn has_video(&self) -> bool {
        self.has_video
    }

    /// Tamaño de la primera pista de vídeo (sin decodificar).
    pub fn video_size(&self) -> Option<(u32, u32)> {
        let input = format::input(&self.path).ok()?;
        let stream = input.streams().best(media::Type::Video)?;
        let ctx = codec::context::Context::from_parameters(stream.parameters()).ok()?;
        let decoder = ctx.decoder().video().ok()?;
        (decoder.width() > 0 && decoder.height() > 0).then_some((decoder.width(), decoder.height()))
    }

    pub fn reader(&self, start: Duration, with_video: bool, audio_rate: u32, channels: u32) -> Result<Reader, String> {
        if !(8_000..=384_000).contains(&audio_rate) || !(1..=32).contains(&channels) {
            return Err("Formato PCM fuera de rango".into());
        }
        ffmpeg::init().map_err(|e| format!("FFmpeg: {e}"))?;
        let mut input = format::input(&self.path).map_err(|e| format!("No se pudo abrir el vídeo: {e}"))?;
        if !start.is_zero() {
            let ts = i64::try_from(start.as_micros()).map_err(|_| String::from("Posición fuera de rango"))?;
            let _ = input.seek(ts, ..);
        }
        let mut video = None;
        if with_video
            && let Some(stream) = input.streams().best(media::Type::Video)
        {
            let tb = stream.time_base();
            let ctx = codec::context::Context::from_parameters(stream.parameters())
                .map_err(|e| format!("Vídeo: {e}"))?;
            let dec = ctx.decoder().video().map_err(|e| format!("Vídeo: {e}"))?;
            video = Some(VideoDecoder {
                decoder: dec,
                scaler: None,
                time_base: (tb.numerator(), tb.denominator()),
                frames: VecDeque::new(),
            });
        }
        let mut audio = None;
        if self.has_audio
            && let Some(stream) = input.streams().best(media::Type::Audio)
        {
            let tb = stream.time_base();
            let ctx = codec::context::Context::from_parameters(stream.parameters())
                .map_err(|e| format!("Audio: {e}"))?;
            let dec = ctx.decoder().audio().map_err(|e| format!("Audio: {e}"))?;
            audio = Some(AudioDecoder {
                decoder: dec,
                resampler: None,
                time_base: (tb.numerator(), tb.denominator()),
                rate: audio_rate,
                channels,
                frames: VecDeque::new(),
            });
        }
        let video_index = input.streams().best(media::Type::Video).map(|s| s.index());
        let audio_index = input.streams().best(media::Type::Audio).map(|s| s.index());
        Ok(Reader {
            input,
            video,
            video_index,
            audio,
            audio_index,
            eof: false,
            error: None,
            video_eof: false,
            audio_eof: false,
        })
    }
}

struct VideoDecoder {
    decoder: decoder::Video,
    scaler: Option<scaling::Context>,
    time_base: (i32, i32),
    frames: VecDeque<VideoSample>,
}

struct AudioDecoder {
    decoder: decoder::Audio,
    resampler: Option<ffmpeg::software::resampling::Context>,
    time_base: (i32, i32),
    rate: u32,
    channels: u32,
    frames: VecDeque<AudioSample>,
}

pub struct Reader {
    input: format::context::Input,
    video: Option<VideoDecoder>,
    video_index: Option<usize>,
    audio: Option<AudioDecoder>,
    audio_index: Option<usize>,
    video_eof: bool,
    audio_eof: bool,
    eof: bool,
    error: Option<String>,
}

fn seconds(tb: (i32, i32), pts: i64) -> Duration {
    if tb.1 <= 0 {
        return Duration::ZERO;
    }
    let secs = pts as f64 * f64::from(tb.0) / f64::from(tb.1);
    if secs.is_finite() && secs >= 0.0 { Duration::from_secs_f64(secs) } else { Duration::ZERO }
}

impl Reader {
    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    pub fn next_video(&mut self) -> Option<VideoSample> {
        loop {
            if let Some(sample) = self.video.as_mut().and_then(|v| v.frames.pop_front()) {
                return Some(sample);
            }
            if self.video_eof || !self.pump() {
                return None;
            }
        }
    }

    pub fn next_audio(&mut self) -> Option<AudioSample> {
        loop {
            if let Some(sample) = self.audio.as_mut().and_then(|a| a.frames.pop_front()) {
                return Some(sample);
            }
            if self.audio_eof || !self.pump() {
                return None;
            }
        }
    }

    /// Lee un paquete y drena los decodificadores. `false` al llegar al final.
    fn pump(&mut self) -> bool {
        if self.eof {
            return false;
        }
        let next = {
            let mut packets = self.input.packets();
            packets.next().map(|(stream, packet)| (stream.index(), packet))
        };
        match next {
            Some((index, packet)) => {
                if Some(index) == self.video_index
                    && let Some(video) = self.video.as_mut()
                {
                    d_video(video, &packet, &mut self.error);
                } else if Some(index) == self.audio_index
                    && let Some(audio) = self.audio.as_mut()
                {
                    d_audio(audio, &packet, &mut self.error);
                }
                true
            }
            None => {
                if let Some(video) = self.video.as_mut() {
                    let _ = video.decoder.send_eof();
                    flush_video(video, &mut self.error);
                }
                if let Some(audio) = self.audio.as_mut() {
                    let _ = audio.decoder.send_eof();
                    flush_audio(audio, &mut self.error);
                }
                self.eof = true;
                false
            }
        }
    }

    pub fn finish(&self) -> Option<String> {
        self.error.clone()
    }
}

fn d_video(video: &mut VideoDecoder, packet: &ffmpeg::Packet, error: &mut Option<String>) {
    if let Err(e) = video.decoder.send_packet(packet) {
        *error = Some(format!("decodificando vídeo: {e}"));
        return;
    }
    flush_video(video, error);
}

fn flush_video(video: &mut VideoDecoder, _error: &mut Option<String>) {
    let mut frame = frame::Video::empty();
    while video.decoder.receive_frame(&mut frame).is_ok() {
        let (w, h) = (frame.width(), frame.height());
        if w == 0 || h == 0 {
            continue;
        }
        if video.scaler.as_ref().is_none_or(|s| s.input().width != w || s.input().height != h) {
            let src = frame.format();
            video.scaler = scaling::Context::get(src, w, h, Pixel::BGRA, w, h, scaling::Flags::BILINEAR).ok();
        }
        let Some(scaler) = video.scaler.as_mut() else { continue };
        let mut out = frame::Video::empty();
        if scaler.run(&frame, &mut out).is_err() {
            continue;
        }
        let stride = out.stride(0);
        let row = w as usize * 4;
        let data = out.data(0);
        let mut bgra = Vec::with_capacity(row * h as usize);
        for y in 0..h as usize {
            let start = y * stride;
            let Some(line) = data.get(start..start + row) else { break };
            bgra.extend_from_slice(line);
        }
        if let Some(image) = PixelBuffer::from_bgra(w as usize, h as usize, bgra, false) {
            let pts = seconds(video.time_base, frame.pts().unwrap_or(0));
            video.frames.push_back(VideoSample { pts, image });
        }
    }
}

fn d_audio(audio: &mut AudioDecoder, packet: &ffmpeg::Packet, error: &mut Option<String>) {
    if let Err(e) = audio.decoder.send_packet(packet) {
        *error = Some(format!("decodificando audio: {e}"));
        return;
    }
    flush_audio(audio, error);
}

fn flush_audio(audio: &mut AudioDecoder, _error: &mut Option<String>) {
    let mut frame = frame::Audio::empty();
    while audio.decoder.receive_frame(&mut frame).is_ok() {
        if audio.resampler.is_none() {
            let layout = ChannelLayout::default(audio.channels as i32);
            audio.resampler = ffmpeg::software::resampling::Context::get(
                frame.format(),
                frame.channel_layout(),
                frame.rate(),
                ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Packed),
                layout,
                audio.rate,
            )
            .ok();
        }
        let Some(resampler) = audio.resampler.as_mut() else { continue };
        let mut out = frame::Audio::empty();
        if resampler.run(&frame, &mut out).is_err() {
            continue;
        }
        let samples = out.plane::<f32>(0);
        let pts = seconds(audio.time_base, frame.pts().unwrap_or(0));
        audio.frames.push_back(AudioSample {
            pts,
            samples: samples.to_vec(),
            rate: audio.rate,
            channels: audio.channels as usize,
        });
    }
}
