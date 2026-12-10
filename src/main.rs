// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Midulive: alternativa nativa a OBS. Todo el código `unsafe` (FFI con las
//! APIs del sistema) vive en `crates/platform`, tras APIs seguras.
#![forbid(unsafe_code)]

#[macro_use]
mod i18n;
mod config;
mod engine;
mod logging;
mod obs_import;
mod selftest;
mod twitch;
mod youtube;
mod ui;

fn main() {
    #[cfg(target_os = "macos")]
    macos_startup();
    logging::init();
    log::info!(
        "Midulive {} · {} · {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        platform::process::sysctl_string("machdep.cpu.brand_string").unwrap_or_default(),
    );
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--import-obs") {
        std::process::exit(obs_import::cli(&args));
    }
    if args.iter().any(|a| a == "--selftest") {
        #[cfg(target_os = "macos")]
        {
            // La prueba corre en un hilo; el principal atiende el run loop como en la app real
            // (AVFoundation lo necesita para entregar muestras).
            std::thread::spawn(move || std::process::exit(selftest::run(&args)));
            // Las fuentes de navegador necesitan NSApplication (sin icono en el Dock).
            if let Some(mtm) = objc2::MainThreadMarker::new() {
                let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
                app.setActivationPolicy(objc2_app_kit::NSApplicationActivationPolicy::Accessory);
            }
            objc2_core_foundation::CFRunLoop::run();
            return;
        }
        #[cfg(not(target_os = "macos"))]
        std::process::exit(selftest::run(&args));
    }
    ui::run();
}

/// Ajustes que sólo necesita macOS antes de arrancar la interfaz.
#[cfg(target_os = "macos")]
fn macos_startup() {
    // WebKit (fuentes de navegador) usa en este proceso su propio asignador, cuyo
    // hilo de limpieza suspende periódicamente todos los hilos (también los de
    // audio y composición) y gasta ~1,5 puntos de CPU con una página abierta. Con
    // el `malloc` del sistema (`Malloc=1`) no existe ese hilo. Sólo afecta a este
    // proceso (la página se ejecuta en el suyo).
    if std::env::var_os("Malloc").is_none() {
        relaunch_with_env("Malloc", "1");
    }
}

/// Reemplaza el proceso por el mismo ejecutable, con los mismos argumentos y
/// `key=value` en el entorno. Sólo vuelve si no se pudo (y se sigue sin ella).
#[cfg(target_os = "macos")]
fn relaunch_with_env(key: &str, value: &str) {
    use std::os::unix::process::CommandExt;
    let Ok(exe) = std::env::current_exe() else { return };
    let mut args = std::env::args_os();
    let arg0 = args.next().unwrap_or_else(|| exe.clone().into_os_string());
    let error = std::process::Command::new(&exe).arg0(arg0).args(args).env(key, value).exec();
    eprintln!("[WARN] No se pudo relanzar con {key}={value}: {error}");
}
