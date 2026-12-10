//! Botones extra del ratón en Linux.
//!
//! A diferencia de macOS, Linux no tiene un event tap global portable sin
//! permisos especiales: leer `/dev/input` requiere pertenecer al grupo `input`
//! y conocer el dispositivo. El MVP deja el gancho inactivo; la interfaz sigue
//! funcionando y los atajos de teclado cubren el uso normal.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Primer botón que se puede asignar (la rueda).
pub const FIRST_EXTRA_BUTTON: i64 = 2;

pub struct MouseButtonHook {
    buttons: Arc<AtomicU64>,
    learning: Arc<AtomicBool>,
}

impl MouseButtonHook {
    pub fn start(_on_press: impl Fn(i64) + Send + 'static) -> Self {
        log::info!("Los botones extra del ratón no están disponibles en Linux (MVP)");
        Self { buttons: Arc::new(AtomicU64::new(0)), learning: Arc::new(AtomicBool::new(false)) }
    }

    pub fn set_buttons(&self, buttons: impl IntoIterator<Item = i64>) {
        let mask = buttons
            .into_iter()
            .filter(|b| (FIRST_EXTRA_BUTTON..64).contains(b))
            .fold(0u64, |mask, b| mask | 1 << b);
        self.buttons.store(mask, Ordering::Relaxed);
    }

    pub fn set_learning(&self, on: bool) {
        self.learning.store(on, Ordering::Relaxed);
    }
}

/// En Linux no hay un permiso equivalente al de Accesibilidad de macOS.
pub fn has_permission() -> bool {
    true
}
