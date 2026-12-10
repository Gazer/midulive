//! Captura en Linux: pantalla/ventana con XDG Desktop Portal (PipeWire) o X11,
//! cámara con V4L2 y micrófono/audio del sistema con ALSA/PipeWire.
//!
//! Cada sesión entrega sus frames o bloques de audio por callback en un hilo
//! propio; soltar `Session` la detiene y espera a que termine.

use crate::cv::PixelBuffer;
use nokhwa::pixel_format::RgbFormat;
use nokhwa::utils::{ApiBackend, CameraIndex, RequestedFormat, RequestedFormatType};
use nokhwa::{Camera, query};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    pub id: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

pub type FrameHandler = Box<dyn FnMut(PixelBuffer, Instant) + Send>;
/// `(muestras intercaladas, frecuencia, canales)`.
pub type AudioHandler = Box<dyn FnMut(&[f32], u32, usize) + Send>;

pub struct Session {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn spawn<F>(name: &str, work: F) -> Result<Session, String>
where
    F: FnOnce(Arc<AtomicBool>) + Send + 'static,
{
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let join = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || work(flag))
        .map_err(|e| format!("No se pudo crear el hilo de captura: {e}"))?;
    Ok(Session { stop, join: Some(join) })
}

fn wayland() -> bool {
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
    session.eq_ignore_ascii_case("wayland") || display.to_lowercase().contains("wayland")
}

// ---------- Enumeración ----------

pub fn displays() -> Vec<Display> {
    static CACHE: std::sync::OnceLock<parking_lot::Mutex<(Instant, Vec<Display>)>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| parking_lot::Mutex::new((Instant::now() - Duration::from_secs(60), Vec::new())));
    {
        let guard = cache.lock();
        if guard.0.elapsed() < Duration::from_secs(30) {
            return guard.1.clone();
        }
    }
    let list: Vec<Display> = xcap::Monitor::all()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|m| {
            Some(Display {
                id: m.id().ok()?,
                name: m.name().or_else(|_| m.friendly_name()).unwrap_or_else(|_| "Pantalla".to_string()),
                width: m.width().ok()?,
                height: m.height().ok()?,
            })
        })
        .collect();
    *cache.lock() = (Instant::now(), list.clone());
    list
}

pub fn windows() -> Vec<Window> {
    let own_pid = std::process::id();
    xcap::Window::all()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|w| {
            let title = w.title().ok()?;
            if title.trim().is_empty() || w.pid().ok() == Some(own_pid) || w.width().ok()? < 120 || w.height().ok()? < 80 {
                return None;
            }
            Some(Window {
                id: w.id().ok()?,
                title,
                app: w.app_name().unwrap_or_default(),
                width: w.width().ok()?,
                height: w.height().ok()?,
            })
        })
        .collect()
}

pub fn display_names() -> HashMap<u32, String> {
    displays().into_iter().map(|d| (d.id, d.name)).collect()
}

pub fn main_display_id() -> u32 {
    let all = xcap::Monitor::all().unwrap_or_default();
    all.iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .or_else(|| all.first())
        .and_then(|m| m.id().ok())
        .unwrap_or(0)
}

pub fn cameras() -> Vec<Device> {
    match query(ApiBackend::Video4Linux) {
        Ok(mut list) => {
            // El mismo dispositivo expone /dev/video0 (captura) y /dev/video1
            // (metadatos): se conserva el índice menor, que es el de captura.
            list.sort_by_key(|c| c.index().as_index().unwrap_or(u32::MAX));
            let mut out: Vec<Device> = Vec::new();
            for c in list {
                let name = c.human_name();
                if out.iter().any(|d| d.name == name) {
                    continue;
                }
                out.push(Device { id: c.index().as_string(), name });
            }
            out
        }
        Err(e) => {
            log::warn!("No se pudieron enumerar las cámaras: {e}");
            Vec::new()
        }
    }
}

fn device_name(device: &cpal::Device) -> Option<String> {
    use cpal::traits::DeviceTrait;
    device.description().ok().map(|d| d.name().to_string())
}

pub fn microphones() -> Vec<Device> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    let default = host.default_input_device().and_then(|d| device_name(&d));
    let mut out: Vec<Device> = host
        .input_devices()
        .map(|devices| {
            devices
                .filter_map(|d| device_name(&d))
                .filter(|name| !is_alsa_plugin(name))
                .fold(Vec::new(), |mut list: Vec<Device>, name| {
                    if list.iter().all(|d| d.name != name) {
                        list.push(Device { id: name.clone(), name });
                    }
                    list
                })
        })
        .unwrap_or_default();
    if let Some(default) = default {
        if out.iter().all(|d| d.name != default) {
            out.insert(0, Device { id: default.clone(), name: default.clone() });
        }
        for device in &mut out {
            if device.name == default {
                device.name = format!("{} (predeterminado)", device.name);
            }
        }
    }
    out
}

/// Los plugins de ALSA aparecen como «dispositivos» pero no son micrófonos.
fn is_alsa_plugin(name: &str) -> bool {
    ["Discard all", "Rate Converter", "JACK", "Open Sound System", "PipeWire Sound Server",
     "PulseAudio Sound Server", "Plugin ", "Default ALSA Output", "dmix", "null"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

pub fn default_microphone() -> Option<Device> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let name = device_name(&cpal::default_host().default_input_device()?)?;
    Some(Device { id: name.clone(), name: format!("{name} (predeterminado)") })
}

pub fn connected_device_id(video: bool, wanted: Option<&str>) -> Option<String> {
    let list = if video { cameras() } else { microphones() };
    match wanted {
        Some(wanted) => list
            .into_iter()
            .find(|d| d.id == wanted || d.name == wanted || d.name.starts_with(&format!("{wanted} (")))
            .map(|d| d.id),
        None => list.first().map(|d| d.id.clone()),
    }
}

pub fn screen_permission() -> bool {
    true
}

pub fn request_screen_permission() -> bool {
    true
}

pub fn set_hide_notifications(_on: bool) {}

// ---------- Pantalla y ventanas ----------

#[derive(Clone, Debug)]
pub enum ScreenTarget {
    Display(u32),
    Window(u32),
    SystemAudio,
}

fn find_monitor(id: Option<u32>) -> Result<xcap::Monitor, String> {
    let all = xcap::Monitor::all().map_err(|e| format!("No se pudieron listar las pantallas: {e}"))?;
    let chosen = match id {
        Some(id) => all.iter().find(|m| m.id().ok() == Some(id)),
        None => all.iter().find(|m| m.is_primary().unwrap_or(false)),
    };
    chosen
        .or_else(|| all.first())
        .cloned()
        .ok_or_else(|| "No hay ninguna pantalla disponible".to_string())
}

pub fn start_screen(target: ScreenTarget, fps: u32, handler: FrameHandler) -> Result<Session, String> {
    if matches!(target, ScreenTarget::SystemAudio) {
        return start_system_audio(Box::new(|_samples, _rate, _channels| {}));
    }
    let fps = fps.clamp(1, 120);
    let interval = Duration::from_nanos(1_000_000_000 / u64::from(fps));
    let portal = wayland();
    spawn("midulive-screen", move |stop| {
        let mut handler = handler;
        if portal {
            // En Wayland el portal pregunta al usuario qué pantalla o ventana
            // compartir; el id de destino sólo elige la pantalla por defecto.
            let monitor = match find_monitor(match target {
                ScreenTarget::Display(id) => Some(id),
                _ => None,
            }) {
                Ok(monitor) => monitor,
                Err(e) => {
                    log::warn!("{e}");
                    return;
                }
            };
            let (recorder, receiver) = match monitor.video_recorder() {
                Ok(pair) => pair,
                Err(e) => {
                    log::warn!("No se pudo abrir la captura de pantalla (portal): {e}");
                    return;
                }
            };
            if let Err(e) = recorder.start() {
                log::warn!("No se pudo iniciar la captura de pantalla: {e}");
                return;
            }
            log::info!("Captura de pantalla iniciada (portal) a {fps} fps");
            let mut next = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                match receiver.recv_timeout(Duration::from_millis(100)) {
                    Ok(frame) => {
                        let now = Instant::now();
                        if now < next {
                            continue;
                        }
                        next = now + interval;
                        if let Some(image) = PixelBuffer::from_rgba(
                            frame.width as usize,
                            frame.height as usize,
                            frame.raw,
                        ) {
                            handler(image, now);
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            let _ = recorder.stop();
            return;
        }

        // X11: se captura la región (o la ventana) a los fps pedidos.
        let window = match target {
            ScreenTarget::Window(id) => xcap::Window::all()
                .ok()
                .and_then(|all| all.into_iter().find(|w| w.id().ok() == Some(id))),
            _ => None,
        };
        let monitor = match (&window, target.clone()) {
            (Some(_), _) => None,
            (None, ScreenTarget::Display(id)) => find_monitor(Some(id)).ok(),
            (None, _) => find_monitor(None).ok(),
        };
        if window.is_none() && monitor.is_none() {
            log::warn!("No hay pantalla ni ventana que capturar");
            return;
        }
        log::info!("Captura de pantalla iniciada (X11) a {fps} fps");
        let mut next = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            if now < next {
                std::thread::sleep((next - now).min(Duration::from_millis(20)));
                continue;
            }
            next = now + interval;
            let image = match &window {
                Some(window) => window.capture_image().ok(),
                None => monitor.as_ref().and_then(|m| m.capture_image().ok()),
            };
            if let Some(image) = image
                && let Some(frame) = PixelBuffer::from_rgba(image.width() as usize, image.height() as usize, image.into_raw())
            {
                handler(frame, now);
            }
        }
    })
}

// ---------- Cámara ----------

pub fn start_camera(id: &str, width: u32, height: u32, fps: u32, mut handler: FrameHandler) -> Result<Session, String> {
    let index = if id.trim().is_empty() {
        cameras()
            .first()
            .and_then(|d| d.id.parse::<u32>().ok())
            .map(CameraIndex::Index)
            .unwrap_or(CameraIndex::Index(0))
    } else {
        id.parse::<u32>().map(CameraIndex::Index).unwrap_or_else(|_| CameraIndex::String(id.to_string()))
    };
    let _ = (width, height);
    let fps = fps.clamp(1, 120);
    spawn("midulive-camera", move |stop| {
        let format = RequestedFormat::new::<RgbFormat>(RequestedFormatType::AbsoluteHighestFrameRate);
        let mut camera = match Camera::new(index, format) {
            Ok(camera) => camera,
            Err(e) => {
                log::warn!("No se pudo abrir la cámara: {e}");
                return;
            }
        };
        if let Err(e) = camera.open_stream() {
            log::warn!("No se pudo iniciar la cámara: {e}");
            return;
        }
        log::info!("Cámara iniciada: {}", camera.info().human_name());
        let interval = Duration::from_nanos(1_000_000_000 / u64::from(fps));
        let mut next = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            if now < next {
                std::thread::sleep((next - now).min(Duration::from_millis(5)));
                continue;
            }
            next = now + interval;
            match camera.frame() {
                Ok(buffer) => {
                    let resolution = buffer.resolution();
                    match buffer.decode_image::<RgbFormat>() {
                        Ok(rgb) => {
                            let mut bgra = Vec::with_capacity(rgb.len() / 3 * 4);
                            for px in rgb.chunks_exact(3) {
                                bgra.extend_from_slice(&[px[2], px[1], px[0], 255]);
                            }
                            if let Some(frame) = PixelBuffer::from_bgra(
                                resolution.width() as usize,
                                resolution.height() as usize,
                                bgra,
                                false,
                            ) {
                                handler(frame, now);
                            }
                        }
                        Err(e) => log::warn!("No se pudo decodificar un frame de cámara: {e}"),
                    }
                }
                Err(e) => {
                    log::warn!("La cámara dejó de entregar frames: {e}");
                    break;
                }
            }
        }
        let _ = camera.stop_stream();
    })
}

// ---------- Micrófono y audio del sistema ----------

pub fn start_microphone(id: Option<&str>, handler: AudioHandler) -> Result<Session, String> {
    let wanted = id.map(str::to_string);
    spawn("midulive-mic", move |stop| {
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
        let host = cpal::default_host();
        let device = wanted
            .as_deref()
            .and_then(|name| {
                let name = name.strip_suffix(" (predeterminado)").unwrap_or(name);
                host.input_devices().ok()?.find(|d| device_name(d).as_deref() == Some(name))
            })
            .or_else(|| host.default_input_device());
        let Some(device) = device else {
            log::warn!("No hay micrófono disponible");
            return;
        };
        let config = match device.default_input_config() {
            Ok(config) => config,
            Err(e) => {
                log::warn!("No se pudo leer la configuración del micrófono: {e}");
                return;
            }
        };
        let rate = config.sample_rate();
        let channels = config.channels() as usize;
        let sample_format = config.sample_format();
        let stream_config = config.config();
        let mut handler = handler;
        let stream = match sample_format {
            cpal::SampleFormat::F32 => device.build_input_stream(
                stream_config,
                move |data: &[f32], _| handler(data, rate, channels),
                |e| log::warn!("Error del micrófono: {e}"),
                None,
            ),
            cpal::SampleFormat::I16 => device.build_input_stream(
                stream_config,
                move |data: &[i16], _| {
                    let converted: Vec<f32> = data.iter().map(|&s| f32::from(s) / 32768.0).collect();
                    handler(&converted, rate, channels);
                },
                |e| log::warn!("Error del micrófono: {e}"),
                None,
            ),
            cpal::SampleFormat::U16 => device.build_input_stream(
                stream_config,
                move |data: &[u16], _| {
                    let converted: Vec<f32> = data.iter().map(|&s| (f32::from(s) - 32768.0) / 32768.0).collect();
                    handler(&converted, rate, channels);
                },
                |e| log::warn!("Error del micrófono: {e}"),
                None,
            ),
            other => {
                log::warn!("Formato de micrófono no soportado: {other:?}");
                return;
            }
        };
        let stream = match stream {
            Ok(stream) => stream,
            Err(e) => {
                log::warn!("No se pudo abrir el micrófono: {e}");
                return;
            }
        };
        if let Err(e) = stream.play() {
            log::warn!("No se pudo iniciar el micrófono: {e}");
            return;
        }
        log::info!("Micrófono iniciado a {rate} Hz, {channels} canales");
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(stream);
    })
}

pub fn start_system_audio(handler: AudioHandler) -> Result<Session, String> {
    let monitor = monitor_source().ok_or_else(|| "No se encontró una salida de audio con monitor".to_string())?;
    spawn("midulive-sysaudio", move |stop| {
        let mut child = match Command::new("parec")
            .args(["--device", &monitor, "--format=float32le", "--rate=48000", "--channels=2", "--raw"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                log::warn!("No se pudo abrir el audio del sistema con parec: {e}");
                return;
            }
        };
        let Some(mut out) = child.stdout.take() else { return };
        log::info!("Audio del sistema iniciado desde {monitor}");
        let mut handler = handler;
        let mut bytes = vec![0u8; 4096];
        let mut pending: Vec<u8> = Vec::with_capacity(8192);
        while !stop.load(Ordering::Relaxed) {
            match out.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => {
                    pending.extend_from_slice(&bytes[..n]);
                    let usable = pending.len() / 4 * 4;
                    if usable >= 4 {
                        let mut samples = Vec::with_capacity(usable / 4);
                        for chunk in pending[..usable].chunks_exact(4) {
                            samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                        }
                        pending.drain(..usable);
                        handler(&samples, 48_000, 2);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    log::warn!("Error leyendo el audio del sistema: {e}");
                    break;
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    })
}

fn monitor_source() -> Option<String> {
    let output = Command::new("pactl").args(["list", "short", "sources"]).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let monitors: Vec<String> = text
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter(|name| name.ends_with(".monitor"))
        .map(str::to_string)
        .collect();
    monitors.into_iter().next()
}

// Se mantiene para que el motor pueda consultar el estado sin bloquear.
#[allow(dead_code)]
fn _shared_mutex(_: Arc<Mutex<()>>) {}

#[allow(dead_code)]
fn _child(_: Child) {}
