//! Fuente de navegador en Linux: pendiente de WebKitGTK. Por ahora la fuente
//! existe y no entrega frames; la app sigue funcionando sin ella.

use super::capture::FrameSlot;
use crate::config::BrowserSource;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub struct BrowserCapture {
    _slot: Arc<FrameSlot>,
}

impl BrowserCapture {
    pub fn start(source: &BrowserSource, slot: Arc<FrameSlot>, _active: Arc<AtomicBool>) -> Self {
        log::warn!(
            "La fuente de navegador aún no está disponible en Linux (se ignorará): {}",
            source.url
        );
        Self { _slot: slot }
    }
}
