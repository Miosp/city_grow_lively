#![windows_subsystem = "windows"]

use std::path::Path;
use std::{env::current_exe, path::PathBuf};

use anyhow::{Context, Result};
use app::App;
use tracing::{debug, info};
use tracing_appender::non_blocking::WorkerGuard;
use window::Window;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

use crate::config::CityGrowConfig;
use crate::{city_grow::CityGrowScene, window::WindowConfigBuilder};

#[macro_use]
mod profiling;
mod app;
mod city_grow;
mod config;
mod ext;
mod renderer;
mod scene;
mod window;

#[cfg(feature = "profiling")]
#[global_allocator]
static GLOBAL: tracy_client::ProfiledAllocator<std::alloc::System> =
    tracy_client::ProfiledAllocator::new(std::alloc::System, 100);

fn initialize_logging(level: tracing::Level, log_dir: &Path) -> WorkerGuard {
    let file_appender = tracing_appender::rolling::never(log_dir, "city_grow.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(non_blocking)
        .with_target(false)
        .with_level(true)
        .with_line_number(true)
        .with_max_level(level)
        .init();

    debug!(
        "Log file location: {}",
        log_dir.join("city_grow.log").display()
    );

    guard
}

fn main() -> Result<()> {
    // Tracy client must be running before any profile_zone!/span! is hit.
    let _tracy = profiling::init();

    let app_dir = current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    // Enable per-monitor DPI awareness v2 (must be called before any windows are created)
    // This prevents blurry rendering on high-DPI displays (4K monitors, etc.)
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            // On older Windows versions, this might fail - continue anyway
            // The fallback behavior is acceptable (system DPI scaling)
        }
    }

    if !CityGrowConfig::exists(&app_dir) {
        CityGrowConfig::write_default(&app_dir).context("Failed to write default config")?;
    }

    let config = CityGrowConfig::load_config(&app_dir).context("Failed to load config")?;

    let _guard = initialize_logging(config.app.log_level.into(), &app_dir);
    info!("Starting City Grow animation");

    let scene = CityGrowScene::with_config(
        config.app.default_width,
        config.app.default_height,
        config.scene,
    ); // Initial size, will be updated on first resize
    let app = App::new(scene, config.app.framerate, config.app.dirty_rect_optimization);
    let window = Window::create(
        WindowConfigBuilder::default()
            .title("City Grow".to_string())
            .fullscreen(true) // Borderless fullscreen for Lively wallpaper
            .build()?,
        app,
    )
    .context("Failed to create window")?;

    debug!("Entering message loop");
    let result = window.run::<App<CityGrowScene>>().context("Message loop failed");
    info!("Exiting");

    drop(_guard); // Keep guard alive by explicitly dropping it at the end

    result
}
