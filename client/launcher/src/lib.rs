mod accounts;
mod auth;
mod baked;
mod commands;
mod console;
mod diagnostics;
mod format;
mod logging;
pub mod media;
pub mod motion;
pub mod preload;
mod runtime;
mod service;
mod setup;
mod ui;
pub mod universe;

pub use ui::{loader, scene};

use std::sync::Arc;

slint::include_modules!();

pub fn run() {
    // Let the parent restore its backup before opening a mismatched client.
    if preload::unexpected_replacement() {
        std::process::exit(1);
    }
    let name = setup::storage_name();
    let data_dir = setup::adopt_legacy(dirs::data_dir(), &name);
    setup::adopt_legacy(dirs::config_dir(), &name);
    let log_dir = data_dir.as_deref().map(logging::log_dir);
    let _log_guard = log_dir.as_ref().and_then(|dir| logging::init(dir));
    tracing::info!(
        version = preload::VERSION,
        distribution = laminara_core::update::DISTRIBUTION,
        release = concat!("Universe/version/", env!("UNIVERSE_RELEASE"), "/"),
        engine = env!("LAMINARA_VERSION"),
        "launcher starting"
    );

    let state = {
        let _context = runtime::get().enter();
        setup::init_state()
    };
    let state = match state {
        Ok(state) => Arc::new(state),
        Err(error) => {
            tracing::error!("init failed: {error}");
            if let Some(dir) = data_dir.as_deref() {
                diagnostics::started(dir, diagnostics::Outcome::StartupError);
            }
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("Лаунчер не запустился")
                .set_description(format!("Не удалось подготовить лаунчер: {error}"))
                .show();
            std::process::exit(1);
        }
    };
    tracing::info!("launcher initialised");

    if let Err(error) = ui::loader::run(state) {
        tracing::error!(%error, "окно лаунчера не открылось");
        if let Some(dir) = data_dir.as_deref() {
            diagnostics::started(dir, diagnostics::Outcome::StartupError);
        }
        std::process::exit(1);
    }
}
