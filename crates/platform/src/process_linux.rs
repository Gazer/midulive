//! Información y ajustes del proceso en Linux: CPU, memoria, entorno y limpieza
//! de sesiones nativas. La QoS de macOS no tiene equivalente directo; se usa la
//! prioridad normal del hilo.

use std::ffi::CStr;
use std::sync::{Arc, Mutex};

/// Ejecuta `work` en un hilo propio llamado `name` (con captura de pánicos).
pub fn spawn_detached(name: &str, work: impl FnOnce() + Send + 'static) {
    let clean: String = name.chars().filter(|&c| c != '\0').collect();
    let slot = Arc::new(Mutex::new(Some(work)));
    let inner = slot.clone();
    let spawned = std::thread::Builder::new().name(clean).spawn(move || {
        let work = inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            crate::from_system(work);
        }
    });
    if let Err(e) = spawned {
        log::error!("No se pudo crear el hilo {name}: {e}; se ejecuta en el hilo actual");
        let work = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            crate::from_system(work);
        }
    }
}

/// Segundos de CPU (usuario + sistema) que lleva consumidos el proceso.
pub fn cpu_time_secs() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` es una estructura rusage que getrusage rellena.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return 0.0;
    }
    // SAFETY: estructura de enteros: inicializada a cero y rellenada por el sistema.
    let usage = unsafe { usage.assume_init() };
    let secs = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
    secs(usage.ru_utime) + secs(usage.ru_stime)
}

/// Clase de calidad de servicio de un hilo. En Linux no hay API equivalente
/// portable; se acepta por compatibilidad con el motor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadQos {
    UserInteractive,
    UserInitiated,
    Utility,
}

/// Fija la QoS del hilo actual. Devuelve `false`: Linux no la implementa.
pub fn set_thread_qos(_qos: ThreadQos) -> bool {
    false
}

/// Memoria residente del proceso (como «Memoria» del monitor del sistema).
pub fn phys_footprint() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb = text
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .trim()
        .trim_end_matches(" kB")
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(kb * 1024)
}

/// `sysctl` de macOS: en Linux se traducen los nombres que usa la app.
pub fn sysctl_string(name: &str) -> Option<String> {
    match name {
        "kern.osproductversion" | "kern.osrelease" => uname_release(),
        "machdep.cpu.brand_string" => {
            let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
            text.lines()
                .find_map(|line| line.strip_prefix("model name"))
                .and_then(|rest| rest.split_once(':'))
                .map(|(_, value)| value.trim().to_string())
        }
        _ => None,
    }
}

pub fn sysctl_u64(name: &str) -> Option<u64> {
    match name {
        "hw.memsize" => meminfo_kb("MemTotal").map(|kb| kb * 1024),
        "hw.pagesize" => Some(4096),
        "vm.page_free_count" => meminfo_kb("MemAvailable").map(|kb| kb / 4),
        "hw.logicalcpu" => {
            let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
            Some(text.lines().filter(|line| line.starts_with("processor")).count() as u64)
        }
        "hw.physicalcpu" => {
            let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
            let mut cores = std::collections::HashSet::new();
            let (mut physical, mut core) = (0u64, 0u64);
            for line in text.lines() {
                if let Some((key, value)) = line.split_once(':') {
                    match key.trim() {
                        "physical id" => physical = value.trim().parse().unwrap_or(0),
                        "core id" => core = value.trim().parse().unwrap_or(0),
                        _ => {}
                    }
                } else if line.trim().is_empty() && core > 0 {
                    cores.insert((physical, core));
                }
            }
            if cores.is_empty() {
                sysctl_u64("hw.logicalcpu")
            } else {
                Some(cores.len() as u64)
            }
        }
        _ => None,
    }
}

fn meminfo_kb(key: &str) -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|rest| rest.split_once(':'))
        .and_then(|(_, value)| value.split_whitespace().next())
        .and_then(|value| value.parse().ok())
}

fn uname_release() -> Option<String> {
    let mut uname = std::mem::MaybeUninit::<libc::utsname>::zeroed();
    // SAFETY: `uname` rellena la estructura; el puntero es válido.
    if unsafe { libc::uname(uname.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: estructura inicializada por el sistema.
    let uname = unsafe { uname.assume_init() };
    // SAFETY: `release` es una cadena terminada en nulo dentro de la estructura.
    let release = unsafe { CStr::from_ptr(uname.release.as_ptr()) };
    Some(release.to_string_lossy().into_owned())
}

/// Actividad de energía del proceso. En Linux no hace falta (y el escritorio
/// ya gestiona la suspensión); existe para no tocar el hilo de composición.
pub struct Activity;

impl Activity {
    pub fn begin() -> Self {
        Self
    }
}

impl Drop for Activity {
    fn drop(&mut self) {}
}
