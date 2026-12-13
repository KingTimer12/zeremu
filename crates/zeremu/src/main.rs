//! zeremu: emulador de PlayStation 2 (experimental) com suporte a controle.
#![windows_subsystem = "windows"]

mod audio;
mod app;
mod config;
mod controls;
mod emu;
mod library;
mod screen;
mod settings;

use higanbana_gpui::prelude::*;
use higanbana_gpui::{WindowPlacement, size};

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cfg = config::Config::load();
    let placement = cfg.placement.as_deref().and_then(WindowPlacement::decode);
    let view = app::Zeremu::new(cfg);
    let mut app = App::new();
    app::spawn_ticker(app.mailbox::<app::Zeremu>());
    app.icons(IconSet::new().add("gamepad", include_bytes!("../assets/gamepad.svg")))
        .run(
            WindowOptions {
                title: "zeremu".into(),
                size: size(1180.0, 760.0),
                min_size: Some(size(860.0, 560.0)),
                decorations: Decorations::Custom,
                placement,
                ..Default::default()
            },
            view,
        )?;
    Ok(())
}
