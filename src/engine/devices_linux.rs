//! Captura de Linux: pantalla/ventana por portal o X11, cámara por V4L2 y
//! micrófono/audio del sistema por PipeWire/ALSA.

use super::audio::AudioInput;
use super::capture::FrameSlot;
use crate::config::VideoSettings;
use parking_lot::Mutex;
use platform::capture::{self as linux, AudioHandler, FrameHandler, Session};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const CAPTURE_PLAYOUT: Duration = Duration::from_millis(50);
const STALLED_AFTER: Duration = Duration::from_secs(3);
const REOPEN_AFTER: Duration = Duration::from_secs(3);

pub fn screen_permission() -> bool {
    linux::screen_permission()
}

pub fn request_screen_permission() -> bool {
    linux::request_screen_permission()
}

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub uuid: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareableContent {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

pub fn list_shareable() -> ShareableContent {
    let mut windows: Vec<WindowInfo> = linux::windows()
        .into_iter()
        .map(|w| WindowInfo { id: w.id, title: w.title, app: w.app, width: w.width, height: w.height })
        .collect();
    // En Wayland no hay una lista global de ventanas: el portal pregunta cuál
    // compartir al arrancar la captura. Se ofrece una entrada para poder crear
    // la fuente.
    if windows.is_empty() && std::env::var("WAYLAND_DISPLAY").is_ok() {
        windows.push(WindowInfo {
            id: 0,
            title: "Elegir ventana al capturar".to_string(),
            app: "Portal".to_string(),
            width: 1920,
            height: 1080,
        });
    }
    ShareableContent {
        displays: linux::displays()
            .into_iter()
            .map(|d| DisplayInfo { id: d.id, uuid: String::new(), width: d.width, height: d.height })
            .collect(),
        windows,
    }
}

pub fn display_names() -> HashMap<u32, String> {
    linux::display_names()
}

pub fn main_display_id() -> u32 {
    linux::main_display_id()
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    linux::cameras().into_iter().map(|d| DeviceInfo { id: d.id, name: d.name }).collect()
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    linux::microphones().into_iter().map(|d| DeviceInfo { id: d.id, name: d.name }).collect()
}

pub fn default_microphone() -> Option<DeviceInfo> {
    linux::default_microphone().map(|d| DeviceInfo { id: d.id, name: d.name })
}

pub fn name_from_unique_id(_id: &str) -> Option<String> {
    None
}

pub fn set_hide_notifications(_on: bool) {}

#[derive(Clone, Debug)]
pub enum ScreenTarget {
    Display { display: super::capture::DisplayRef, cursor: bool },
    Window(u32),
    SystemAudio,
}

impl ScreenTarget {
    fn linux_target(&self) -> Option<linux::ScreenTarget> {
        match self {
            ScreenTarget::Display { display, .. } => {
                let ids = linux::displays().into_iter().map(|d| d.id).collect::<Vec<_>>();
                let id = display.resolve(ids, |_| String::new()).or_else(|| {
                    let main = linux::main_display_id();
                    (main != 0).then_some(main)
                })?;
                Some(linux::ScreenTarget::Display(id))
            }
            ScreenTarget::Window(id) => Some(linux::ScreenTarget::Window(*id)),
            ScreenTarget::SystemAudio => Some(linux::ScreenTarget::SystemAudio),
        }
    }
}

pub struct ScreenCapture {
    _session: Mutex<Option<Session>>,
}

impl ScreenCapture {
    pub fn start(
        target: ScreenTarget,
        slot: Option<Arc<FrameSlot>>,
        audio: Option<Arc<AudioInput>>,
        video: &VideoSettings,
        active: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Self {
        let session = match target.linux_target() {
            Some(linux::ScreenTarget::SystemAudio) => {
                let Some(input) = audio else { return Self { _session: Mutex::new(None) } };
                let handler: AudioHandler = Box::new(move |samples, _rate, channels| {
                    input.push_interleaved(samples, channels, Some(Instant::now()));
                });
                match linux::start_system_audio(handler) {
                    Ok(session) => Some(session),
                    Err(e) => {
                        log::warn!("{e}");
                        None
                    }
                }
            }
            Some(target) => {
                let Some(slot) = slot else { return Self { _session: Mutex::new(None) } };
                let handler: FrameHandler = Box::new(move |image, at| {
                    if active.as_ref().is_some_and(|a| !a.load(Ordering::Relaxed)) {
                        return;
                    }
                    slot.schedule(at + CAPTURE_PLAYOUT, image);
                });
                match linux::start_screen(target, video.fps.max(1), handler) {
                    Ok(session) => Some(session),
                    Err(e) => {
                        log::warn!("No se pudo iniciar la captura de pantalla: {e}");
                        None
                    }
                }
            }
            None => None,
        };
        Self { _session: Mutex::new(session) }
    }
}

pub struct AvCapture {
    video: bool,
    seen: Arc<AtomicU64>,
    started: Instant,
    _session: Mutex<Option<Session>>,
}

impl AvCapture {
    pub fn camera(device_id: &str, slot: Arc<FrameSlot>, canvas: (u32, u32), active: Arc<std::sync::atomic::AtomicBool>) -> Self {
        let seen = Arc::new(AtomicU64::new(0));
        let seen2 = seen.clone();
        let handler: FrameHandler = Box::new(move |image, at| {
            seen2.store(super::sys::now_ns(), Ordering::Relaxed);
            if active.load(Ordering::Relaxed) {
                slot.schedule(at + CAPTURE_PLAYOUT, image);
            }
        });
        let session = linux::start_camera(device_id, canvas.0, canvas.0, canvas.1.max(1), handler).ok();
        Self { video: true, seen, started: Instant::now(), _session: Mutex::new(session) }
    }

    pub fn microphone(device_id: Option<&str>, input: Arc<AudioInput>) -> Self {
        let seen = Arc::new(AtomicU64::new(0));
        let seen2 = seen.clone();
        let handler: AudioHandler = Box::new(move |samples, rate, channels| {
            seen2.store(super::sys::now_ns(), Ordering::Relaxed);
            let frames = samples.len() / channels.max(1);
            input.push_resampled(frames, rate, Some(Instant::now()), |i| {
                let base = i * channels.max(1);
                let left = samples.get(base).copied().unwrap_or(0.0);
                let right = samples.get(base + 1).copied().unwrap_or(left);
                [left, right]
            });
        });
        let session = linux::start_microphone(device_id, handler).ok();
        Self { video: false, seen, started: Instant::now(), _session: Mutex::new(session) }
    }

    pub fn needs_restart(&self, _follow_default: bool) -> bool {
        let now = super::sys::now_ns();
        let seen = self.seen.load(Ordering::Relaxed);
        if seen == 0 {
            return self.started.elapsed() >= REOPEN_AFTER;
        }
        now.saturating_sub(seen) >= STALLED_AFTER.as_nanos() as u64
    }

    pub fn is_camera(&self) -> bool {
        self.video
    }
}
