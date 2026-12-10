//! Estado de la GPU en Linux para la barra de estado: uso por
//! `/sys/class/drm`, temperatura por `/sys/class/thermal` y si la composición
//! va por CPU (el compositor del MVP es de CPU, no Metal).

use crate::config::EncoderKind;
use crate::i18n::tr;
use std::time::{Duration, Instant};

/// Estado del compositor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Renderer {
    #[default]
    Pending,
    /// Compone en la CPU (el compositor Linux del MVP).
    Cpu { name: String },
    /// Sólo para que la interfaz compartida compile; no se usa en Linux.
    #[allow(dead_code)]
    Metal { name: String, registry_id: u64 },
    /// No se pudo preparar el compositor.
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Thermal {
    #[default]
    Nominal,
    Fair,
    Serious,
    Critical,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderStatus {
    pub canvas: crate::config::Canvas,
    pub kind: EncoderKind,
    pub hardware: Option<bool>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuStats {
    pub renderer: Renderer,
    pub utilization: Option<f32>,
    pub utilization_avg: Option<f32>,
    pub thermal: Thermal,
    pub low_power_mode: bool,
}

#[derive(Default)]
pub(crate) struct GpuSampler {
    last: Option<Instant>,
    utilization: Option<f32>,
    avg: Option<f32>,
    thermal: Thermal,
}

impl GpuSampler {
    pub fn sample(&mut self, renderer: &Renderer) -> GpuStats {
        let now = Instant::now();
        if !self.last.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(900)) {
            self.last = Some(now);
            self.utilization = busy_percent();
            self.avg = match (self.avg, self.utilization) {
                (Some(avg), Some(u)) => Some(avg + (u - avg) * 0.35),
                (_, u) => u,
            };
            self.thermal = thermal();
        }
        GpuStats {
            renderer: renderer.clone(),
            utilization: self.utilization,
            utilization_avg: self.avg,
            thermal: self.thermal,
            low_power_mode: false,
        }
    }
}

/// Uso del primer GPU con estadísticas expuestas por el driver (AMD/Intel).
fn busy_percent() -> Option<f32> {
    let entries = std::fs::read_dir("/sys/class/drm").ok()?;
    for entry in entries.flatten() {
        let path = entry.path().join("device/gpu_busy_percent");
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(value) = text.trim().parse::<f32>()
        {
            return Some(value.clamp(0.0, 100.0));
        }
    }
    None
}

fn thermal() -> Thermal {
    let entries = match std::fs::read_dir("/sys/class/thermal") {
        Ok(entries) => entries,
        Err(_) => return Thermal::Nominal,
    };
    let mut max = 0.0f32;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("thermal_zone") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(entry.path().join("temp"))
            && let Ok(raw) = text.trim().parse::<f32>()
        {
            let celsius = if raw > 200.0 { raw / 1000.0 } else { raw };
            max = max.max(celsius);
        }
    }
    match max {
        t if t >= 95.0 => Thermal::Critical,
        t if t >= 85.0 => Thermal::Serious,
        t if t >= 75.0 => Thermal::Fair,
        _ => Thermal::Nominal,
    }
}

// ---------- Diagnóstico ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Warn,
    Bad,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fix {
    UseHardwareEncoder,
    OpenBatterySettings,
    OpenVideoSettings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    pub title: String,
    pub why: String,
    pub fix: String,
    pub action: Option<Fix>,
}

pub const BUSY_PERCENT: f32 = 90.;

pub fn diagnose(
    gpu: &GpuStats,
    encoders: &[EncoderStatus],
    configured: EncoderKind,
    frames_lagged: u64,
) -> Vec<Finding> {
    let mut out = Vec::new();
    if gpu.renderer == Renderer::Failed {
        out.push(Finding {
            level: Level::Bad,
            title: tr("La composición no arrancó", "Compositing did not start").into(),
            why: tr(
                "El compositor de CPU no pudo prepararse: la escena no se compone y el preview, la emisión y la grabación se quedan sin imagen.",
                "The CPU compositor could not start: the scene is not composited and the preview, stream and recording get no picture.",
            )
            .into(),
            fix: tr(
                "Reinicia Midulive y revisa el registro en ~/.local/state/midulive/midulive.log.",
                "Restart Midulive and check the log at ~/.local/state/midulive/midulive.log.",
            )
            .into(),
            action: None,
        });
    }
    let software_live = encoders.iter().any(|e| e.kind == EncoderKind::H264Software);
    if software_live || (encoders.is_empty() && configured == EncoderKind::H264Software) {
        out.push(Finding {
            level: Level::Warn,
            title: tr("Codificación por software", "Software encoding").into(),
            why: tr(
                "La codificación H.264 de Linux usa libx264 en la CPU. Es compatible con todo, pero gasta más CPU que un codificador VAAPI/NVENC.",
                "Linux H.264 encoding uses libx264 on the CPU. It works everywhere, but costs more CPU than a VAAPI/NVENC encoder.",
            )
            .into(),
            fix: tr(
                "Si tu GPU lo soporta, en próximas versiones se podrá usar VAAPI. Mientras tanto, baja los fps o la resolución si la CPU va al límite.",
                "If your GPU supports it, VAAPI will be available in a future version. Meanwhile, lower the fps or resolution if the CPU is maxed out.",
            )
            .into(),
            action: None,
        });
    }
    if gpu.thermal >= Thermal::Serious {
        let critical = gpu.thermal == Thermal::Critical;
        out.push(Finding {
            level: if critical { Level::Bad } else { Level::Warn },
            title: tr("El equipo se está calentando", "The machine is heating up").into(),
            why: if critical {
                tr(
                    "Temperatura crítica: Linux puede bajar la frecuencia de la CPU y perderse frames.",
                    "Critical temperature: Linux may lower the CPU clock speed and frames may be dropped.",
                )
            } else {
                tr(
                    "Temperatura alta: Linux puede bajar la frecuencia de la CPU y perderse frames.",
                    "High temperature: Linux may lower the CPU clock speed and frames may be dropped.",
                )
            }
            .into(),
            fix: tr(
                "Deja espacio para la ventilación, cierra apps pesadas o baja los fps o la resolución.",
                "Leave room for ventilation, close heavy apps or lower the fps or resolution.",
            )
            .into(),
            action: Some(Fix::OpenVideoSettings),
        });
    }
    if let Some(avg) = gpu.utilization_avg.filter(|u| *u >= BUSY_PERCENT) {
        let lagged = if frames_lagged > 0 {
            trf!(
                " Ya se han perdido {frames_lagged} frames por retraso de renderizado.",
                " {frames_lagged} frames have already been dropped due to rendering lag."
            )
        } else {
            String::new()
        };
        out.push(Finding {
            level: Level::Warn,
            title: trf!("GPU casi al límite ({avg:.0} %)", "GPU almost maxed out ({avg:.0}%)"),
            why: trf!(
                "La GPU del sistema está ocupada: la composición puede no llegar a tiempo a cada frame.{lagged}",
                "The system GPU is busy: compositing may not make it in time for every frame.{lagged}"
            )
            .into(),
            fix: tr(
                "Cierra apps que usen la GPU o baja los fps o la resolución.",
                "Close apps that use the GPU or lower the fps or resolution.",
            )
            .into(),
            action: Some(Fix::OpenVideoSettings),
        });
    }
    out.sort_by(|a, b| b.level.cmp(&a.level));
    out
}

pub fn level(findings: &[Finding]) -> Level {
    findings.iter().map(|f| f.level).max().unwrap_or(Level::Ok)
}
