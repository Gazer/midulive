//! Codificador H.264 en Linux con libavcodec (libx264 o el encoder H.264 del
//! sistema). La app trabaja con `PixelBuffer` NV12 y recibe paquetes en formato
//! AVCC, el que entienden sus muxers FLV/MP4.

use crate::cv::{PixelBuffer, kCVPixelFormatType_32BGRA};
use anyhow::{Context, Result, anyhow};
use ffmpeg_next as ffmpeg;
use ffmpeg::codec::{self, encoder, packet};
use ffmpeg::picture;
use ffmpeg::{Dictionary, Rational};
use std::sync::Once;

#[derive(Clone, Debug)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub keyframe_sec: u32,
    pub profile: String,
    pub real_time: bool,
    /// Fuerza bitrate constante (CBR) en vez de ABR.
    pub cbr: bool,
    /// Calidad constante 0..=1 (0.0 = peor, 1.0 = casi sin pérdida). Si viene,
    /// usa CRF en vez de CBR.
    pub quality: Option<f32>,
}

/// Un access unit codificada, lista para el muxer.
pub struct EncodedPacket {
    /// NALUs con prefijo de longitud de 4 bytes (AVCC).
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub pts_ms: u32,
    pub dts_ms: u32,
}

pub struct H264Encoder {
    encoder: encoder::Video,
    cfg: EncoderConfig,
    frame_index: u64,
    last_config: Option<Vec<u8>>,
    fetched_config: bool,
    hardware: Option<bool>,
}

static INIT: Once = Once::new();

fn init() -> Result<()> {
    let mut result = Ok(());
    INIT.call_once(|| {
        if let Err(e) = ffmpeg::init() {
            result = Err(anyhow!("No se pudo inicializar FFmpeg: {e}"));
        }
    });
    result
}

impl H264Encoder {
    pub fn new(cfg: &EncoderConfig) -> Result<Self> {
        init()?;
        let cfg = EncoderConfig {
            width: cfg.width.clamp(16, 7680) & !1,
            height: cfg.height.clamp(16, 4320) & !1,
            fps: cfg.fps.clamp(1, 240),
            bitrate_kbps: cfg.bitrate_kbps.max(100),
            keyframe_sec: cfg.keyframe_sec.clamp(1, 10),
            ..cfg.clone()
        };
        let codec = encoder::find_by_name("libx264")
            .or_else(|| encoder::find(codec::Id::H264))
            .ok_or_else(|| anyhow!("FFmpeg no tiene encoder H.264 (instala libx264)"))?;
        let mut ctx = codec::context::Context::new_with_codec(codec).encoder().video().context("encoder H.264")?;
        ctx.set_width(cfg.width);
        ctx.set_height(cfg.height);
        ctx.set_format(ffmpeg::format::Pixel::NV12);
        ctx.set_frame_rate(Some(Rational::new(i32::try_from(cfg.fps).unwrap_or(30), 1)));
        ctx.set_time_base(Rational::new(1, i32::try_from(cfg.fps).unwrap_or(30)));
        ctx.set_gop(cfg.fps * cfg.keyframe_sec);
        ctx.set_max_b_frames(0);
        ctx.set_flags(codec::Flags::GLOBAL_HEADER | codec::Flags::CLOSED_GOP);

        let bps = u64::from(cfg.bitrate_kbps) * 1000;
        let mut opts = Dictionary::new();
        opts.set("preset", if cfg.real_time { "veryfast" } else { "medium" });
        if cfg.real_time {
            opts.set("tune", "zerolatency");
        }
        match cfg.profile.to_ascii_lowercase().as_str() {
            "baseline" => opts.set("profile", "baseline"),
            "main" => opts.set("profile", "main"),
            _ => opts.set("profile", "high"),
        }
        if let Some(quality) = cfg.quality {
            let crf = (51.0 - quality.clamp(0.0, 1.0) * 33.0).round() as u32;
            opts.set("crf", &crf.to_string());
        } else {
            opts.set("b", &bps.to_string());
            let max = if cfg.cbr { bps } else { bps * 3 / 2 };
            opts.set("maxrate", &max.to_string());
            opts.set("bufsize", &(bps * 2).to_string());
        }
        opts.set("g", &(cfg.fps * cfg.keyframe_sec).to_string());
        // Sin lookahead ni escenas: la latencia del directo manda.
        let hrd = if cfg.quality.is_some() || !cfg.cbr { "" } else { ":nal-hrd=cbr:force-cfr=1:rc=cbr" };
        opts.set("x264-params", &format!(
            "scenecut=0:rc-lookahead=0:sync-lookahead=0{hrd}:keyint={}:min-keyint={}:repeat-headers=1",
            cfg.fps * cfg.keyframe_sec,
            cfg.fps * cfg.keyframe_sec
        ));

        let encoder = ctx.open_with(opts).context("abriendo el codificador H.264")?;
        Ok(Self {
            encoder,
            cfg,
            frame_index: 0,
            last_config: None,
            fetched_config: false,
            hardware: Some(false),
        })
    }

    pub fn hardware(&self) -> Option<bool> {
        self.hardware
    }

    pub fn set_bitrate(&self, _kbps: u32) -> bool {
        // libx264 no permite cambiar el bitrate de una sesión ya abierta de
        // forma fiable: el motor mantiene el bitrate de la sesión.
        false
    }

    /// Extradata en formato avcC (SPS/PPS), si el encoder la expone.
    pub fn sequence_header(&mut self) -> Option<Vec<u8>> {
        if self.fetched_config {
            return self.last_config.clone();
        }
        self.fetched_config = true;
        let raw = self.encoder.extradata()?.to_vec();
        let avcc = if raw.first().copied() == Some(1) {
            raw
        } else {
            avcc_from_annexb(&raw)?
        };
        self.last_config = Some(avcc.clone());
        Some(avcc)
    }

    /// Codifica un frame NV12. `force_keyframe` pide un IDR en este frame.
    pub fn encode(&mut self, frame: &PixelBuffer, pts_ms: u32, force_keyframe: bool) -> Result<Vec<EncodedPacket>> {
        let (w, h) = (self.cfg.width, self.cfg.height);
        let mut input = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::NV12, w, h);
        copy_nv12(frame, &mut input)?;
        input.set_pts(Some(self.frame_index as i64));
        if force_keyframe {
            input.set_kind(picture::Type::I);
        }
        self.frame_index += 1;
        if let Err(e) = self.encoder.send_frame(&input) {
            // EAGAIN significa que aún hay salida pendiente; se drena abajo.
            match e {
                ffmpeg::Error::Other { errno } if errno == libc::EAGAIN => {}
                e => return Err(anyhow!("enviando frame a H.264: {e}")),
            }
        }
        let mut out = Vec::new();
        loop {
            let mut pkt = packet::Packet::empty();
            match self.encoder.receive_packet(&mut pkt) {
                Ok(()) => {
                    let Some(data) = pkt.data() else { continue };
                    if data.is_empty() {
                        continue;
                    }
                    let keyframe = pkt.is_key() || annexb_is_keyframe(data);
                    out.push(EncodedPacket {
                        data: to_avcc(data),
                        keyframe,
                        pts_ms,
                        dts_ms: pts_ms,
                    });
                }
                Err(ffmpeg::Error::Eof) => break,
                Err(ffmpeg::Error::Other { errno }) if errno == libc::EAGAIN => break,
                Err(e) => return Err(anyhow!("recibiendo paquete H.264: {e}")),
            }
        }
        Ok(out)
    }
}

fn copy_nv12(src: &PixelBuffer, dst: &mut ffmpeg::frame::Video) -> Result<()> {
    if src.pixel_format() == kCVPixelFormatType_32BGRA {
        // El compositor siempre entrega NV12, pero un caller directo puede dar BGRA.
        return Err(anyhow!("el codificador H.264 espera NV12, no BGRA"));
    }
    let lock = src.lock_read().context("bloqueando el frame NV12")?;
    let y = lock.plane(0).context("plano Y")?;
    let uv = lock.plane(1).context("plano UV")?;
    let stride_y = dst.stride(0);
    let dst_y = dst.data_mut(0);
    for row in 0..y.height {
        let src_row = y.row(row, y.width);
        let dst_row = &mut dst_y[row * stride_y..row * stride_y + src_row.len()];
        dst_row.copy_from_slice(src_row);
    }
    let stride_uv = dst.stride(1);
    let dst_uv = dst.data_mut(1);
    for row in 0..uv.height {
        let src_row = uv.row(row, uv.width * 2);
        let dst_row = &mut dst_uv[row * stride_uv..row * stride_uv + src_row.len()];
        dst_row.copy_from_slice(src_row);
    }
    Ok(())
}

/// Convierte NALUs Annex B a AVCC y elimina AUD (tipo 9), que el muxer FLV no
/// necesita y algunos servidores rechazan.
fn to_avcc(data: &[u8]) -> Vec<u8> {
    let nalus = split_annexb(data);
    if nalus.is_empty() {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    for nalu in nalus {
        if nalu.is_empty() || nalu[0] & 0x1F == 9 {
            continue;
        }
        out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
        out.extend_from_slice(nalu);
    }
    out
}

fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = None;
    let mut i = 0;
    while i + 3 <= data.len() {
        let four = i + 4 <= data.len() && data[i..i + 4] == [0, 0, 0, 1];
        let three = data[i..i + 3] == [0, 0, 1];
        if four || three {
            if let Some(s) = start {
                let end = if four { i } else { i };
                if end > s {
                    out.push(&data[s..end]);
                }
            }
            i += if four { 4 } else { 3 };
            start = Some(i);
            continue;
        }
        i += 1;
    }
    if let Some(s) = start
        && s < data.len()
    {
        out.push(&data[s..]);
    }
    out
}

fn annexb_is_keyframe(data: &[u8]) -> bool {
    split_annexb(data).iter().any(|nalu| !nalu.is_empty() && nalu[0] & 0x1F == 5)
}

fn avcc_from_annexb(data: &[u8]) -> Option<Vec<u8>> {
    let nalus = split_annexb(data);
    let sps: Vec<&[u8]> = nalus.iter().copied().filter(|n| !n.is_empty() && n[0] & 0x1F == 7).collect();
    let pps: Vec<&[u8]> = nalus.iter().copied().filter(|n| !n.is_empty() && n[0] & 0x1F == 8).collect();
    let sps0 = *sps.first()?;
    if sps0.len() < 4 {
        return None;
    }
    let mut out = Vec::with_capacity(32 + sps0.len() + pps.iter().map(|p| p.len() + 2).sum::<usize>());
    out.extend_from_slice(&[1, sps0[1], sps0[2], sps0[3], 0xFF, 0xE0 | (sps.len().min(31) as u8)]);
    for sps in sps.iter().take(31) {
        out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        out.extend_from_slice(sps);
    }
    out.push(pps.len().min(255) as u8);
    for pps in pps.iter().take(255) {
        out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        out.extend_from_slice(pps);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cv::PixelBuffer;

    fn black(width: usize, height: usize) -> PixelBuffer {
        let luma = vec![16u8; width * height];
        let chroma = vec![128u8; width * height / 2];
        PixelBuffer::from_nv12(width, height, luma, chroma, true, false).unwrap()
    }

    #[test]
    fn encodes_h264_with_a_sequence_header_and_periodic_keyframes() {
        let cfg = EncoderConfig {
            width: 320,
            height: 180,
            fps: 30,
            bitrate_kbps: 800,
            keyframe_sec: 1,
            profile: "high".into(),
            real_time: true,
            cbr: true,
            quality: None,
        };
        let mut encoder = H264Encoder::new(&cfg).expect("encoder");
        let frame = black(320, 180);
        let header = encoder.sequence_header().expect("avcC");
        assert_eq!(header.first().copied(), Some(1), "avcC");
        let mut packets = 0;
        let mut keys = 0;
        for i in 0..60u32 {
            for packet in encoder.encode(&frame, i * 1000 / 30, i == 0).unwrap() {
                assert!(packet.data.len() >= 4);
                let mut at = 0usize;
                let mut units = 0;
                while at + 4 <= packet.data.len() {
                    let length = u32::from_be_bytes(packet.data[at..at + 4].try_into().unwrap()) as usize;
                    at += 4 + length;
                    units += 1;
                }
                assert_eq!(at, packet.data.len(), "AVCC bien formado");
                assert!(units >= 1);
                packets += 1;
                keys += usize::from(packet.keyframe);
            }
        }
        assert!(packets >= 30, "sólo {packets} paquetes");
        assert!(keys >= 2, "sólo {keys} keyframes");
    }
}
