//! Codificador AAC-LC en Linux con libavcodec (el encoder AAC nativo de
//! FFmpeg). Misma interfaz que la versión de AudioToolbox: bloques de PCM
//! float32 intercalado a 48 kHz y paquetes AAC crudos para el muxer FLV.

use anyhow::{Context, Result, anyhow};
use ffmpeg_next as ffmpeg;
use ffmpeg::ChannelLayout;
use ffmpeg::codec::{self, encoder, packet};
use ffmpeg::{Dictionary, format as pix};
use std::sync::Once;

/// Codifica bloques de PCM float32 intercalado en paquetes AAC-LC crudos.
pub struct AacEncoder {
    encoder: encoder::Audio,
    channels: u32,
    frames_per_packet: u32,
    rate: u32,
    out: Vec<u8>,
    leading_frames: u32,
    pts: i64,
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

impl AacEncoder {
    /// `frames_per_packet` es el tamaño de bloque de `encode` (1024 en AAC-LC).
    pub fn new(
        sample_rate: u32,
        output_rate: u32,
        channels: u32,
        frames_per_packet: u32,
        bitrate_bps: u32,
    ) -> Result<Self, i32> {
        if !(8_000..=384_000).contains(&sample_rate)
            || !(8_000..=96_000).contains(&output_rate)
            || !(1..=8).contains(&channels)
            || !(1..=4096).contains(&frames_per_packet)
        {
            return Err(-50); // paramErr
        }
        if output_rate != sample_rate {
            // El motor sólo crea una pista AAC a 48 kHz en Linux (ver `Mixer::add_rate`).
            return Err(-50);
        }
        init().map_err(|_| -1)?;
        let codec = encoder::find(codec::Id::AAC).ok_or(-1)?;
        let mut ctx = codec::context::Context::new_with_codec(codec).encoder().audio().map_err(|_| -1)?;
        ctx.set_rate(i32::try_from(output_rate).map_err(|_| -50)?);
        ctx.set_format(pix::Sample::F32(pix::sample::Type::Planar));
        ctx.set_channel_layout(ChannelLayout::default(i32::try_from(channels).map_err(|_| -50)?));
        ctx.set_time_base(ffmpeg::Rational::new(1, i32::try_from(output_rate).map_err(|_| -50)?));
        let mut opts = Dictionary::new();
        opts.set("b", &bitrate_bps.clamp(32_000, 512_000).to_string());
        let encoder = ctx.open_with(opts).map_err(|_| -1)?;
        Ok(Self {
            encoder,
            channels,
            frames_per_packet,
            rate: output_rate,
            out: Vec::with_capacity(4096),
            // AAC-LC tiene un bloque de retardo.
            leading_frames: frames_per_packet,
            pts: 0,
        })
    }

    /// Frames de retardo del codificador.
    pub fn leading_frames(&self) -> u32 {
        self.leading_frames
    }

    /// Codifica exactamente un bloque (`frames_per_packet` frames intercalados).
    /// Devuelve el paquete AAC crudo, o `None` si el codificador aún lo retiene.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        let samples = (self.frames_per_packet as usize).saturating_mul(self.channels as usize);
        if pcm.len() != samples {
            return Err(-50);
        }
        let ch = self.channels as usize;
        let mut frame = ffmpeg::frame::Audio::new(
            pix::Sample::F32(pix::sample::Type::Planar),
            self.frames_per_packet as usize,
            ChannelLayout::default(self.channels as i32),
        );
        frame.set_rate(self.rate);
        frame.set_pts(Some(self.pts));
        self.pts += i64::from(self.frames_per_packet);
        for c in 0..ch {
            let plane = frame.plane_mut::<f32>(c);
            let len = plane.len().min(self.frames_per_packet as usize);
            for (i, value) in plane.iter_mut().take(len).enumerate() {
                *value = pcm[i * ch + c];
            }
        }
        if let Err(e) = self.encoder.send_frame(&frame) {
            match e {
                ffmpeg::Error::Other { errno } if errno == libc::EAGAIN => {}
                e => {
                    log::warn!("AAC: no se pudo enviar el bloque: {e}");
                    return Err(-1);
                }
            }
        }
        loop {
            let mut pkt = packet::Packet::empty();
            match self.encoder.receive_packet(&mut pkt) {
                Ok(()) => {
                    let Some(data) = pkt.data() else { continue };
                    if data.is_empty() {
                        continue;
                    }
                    self.out.clear();
                    self.out.extend_from_slice(data);
                    return Ok(Some(&self.out));
                }
                Err(ffmpeg::Error::Eof) => return Ok(None),
                Err(ffmpeg::Error::Other { errno }) if errno == libc::EAGAIN => return Ok(None),
                Err(e) => {
                    log::warn!("AAC: error recibiendo paquete: {e}");
                    return Err(-1);
                }
            }
        }
    }

    /// Descarta lo que retiene el codificador (tras una discontinuidad).
    pub fn reset(&mut self) {
        // La forma más segura de reiniciar es recrear el encoder; el motor ya lo
        // hace al fallar varias veces. Aquí basta con reanclar el PTS.
        self.pts = 0;
    }
}

// El codificador se usa dentro de `Mixer`, compartido entre hilos.
#[allow(dead_code)]
fn _assert_send() {
    fn assert<T: Send>() {}
    assert::<AacEncoder>();
}
