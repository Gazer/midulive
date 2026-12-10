//! Quitar el fondo sin croma en Linux: pendiente. La fuente sigue mostrando la
//! cámara sin recortar; el motor no reserva hilo ni GPU para la máscara.

use super::capture::{FrameSlot, MaskedSlot};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub struct Segmenter {
    pub output: Arc<MaskedSlot>,
    pub fast: bool,
    _stop: Arc<AtomicBool>,
}

impl Segmenter {
    pub fn start(_input: Arc<FrameSlot>, fast: bool, _active: Arc<AtomicBool>) -> Self {
        log::warn!("Quitar el fondo aún no está disponible en Linux; se mostrará la cámara completa");
        Self { output: Arc::new(MaskedSlot::default()), fast, _stop: Arc::new(AtomicBool::new(false)) }
    }
}
