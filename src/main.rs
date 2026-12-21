mod app;
mod config;
mod fonts;
mod input;
mod layout;
mod links;
#[cfg(target_os = "macos")]
mod macos;
mod pane;
mod plugin_api;
mod plugin_fs;
mod plugin_system;
mod plugin_ui;
mod plugins;
mod pty;
mod render;
mod replay;
mod takeover;
#[cfg(test)]
mod tests;
mod theme;
mod themes;

use anyhow::{Context, Result, bail};

fn main() -> Result<()> {
    let mut path = config::Config::path()?;
    let mut check = false;
    let mut init = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => path = args.next().context("--config needs a path")?.into(),
            "--check-config" => check = true,
            "--init-config" => init = true,
            "--list-themes" => {
                for name in theme::names() {
                    println!("{name}");
                }
                return Ok(());
            }
            "--generate-plugin-sdk" => {
                let target =
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sdk/src/generated.ts");
                std::fs::write(&target, plugin_api::typescript())?;
                println!("Generated {}", target.display());
                return Ok(());
            }
            "--version" => {
                println!("slerm {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" | "-h" => {
                println!(
                    "slerm [--config PATH] [--check-config | --init-config | --list-themes | --generate-plugin-sdk]\n\nDefault config: {}",
                    path.display()
                );
                return Ok(());
            }
            _ => bail!("Unknown argument: {arg}"),
        }
    }
    if init {
        use std::io::Write;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| {
                format!(
                    "Cannot create {} (existing files are never overwritten)",
                    path.display()
                )
            })?;
        file.write_all(config::EXAMPLE.as_bytes())?;
        println!("Created {}", path.display());
        return Ok(());
    }
    let config = config::Config::load(&path)?;
    if check {
        println!(
            "Configuration valid: {}{}",
            path.display(),
            if path.exists() {
                ""
            } else {
                " (built-in defaults)"
            }
        );
        return Ok(());
    }
    libghostty_vt::kitty::graphics::set_png_decoder(Some(Box::new(render::PngDecoder)))?;
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("slerm")
        .with_inner_size([config.window_width, config.window_height])
        .with_min_inner_size([320.0, 200.0])
        .with_app_id("slerm");
    if cfg!(target_os = "macos") {
        // Hide the titlebar and draw under it; the traffic lights stay on top of
        // the tab bar, which reserves room for them (see app::TITLEBAR_INSET).
        viewport = viewport
            .with_fullsize_content_view(true)
            .with_titlebar_shown(false)
            .with_title_shown(false);
    }
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    eframe::run_native(
        "slerm",
        options,
        Box::new(move |cc| {
            #[cfg(target_os = "macos")]
            let window_config = path.clone();
            let app = app::App::new(cc, config, path)?;
            #[cfg(target_os = "macos")]
            if let Err(e) = macos::track_view(cc) {
                eprintln!("slerm: file drops will go to the active pane: {e:#}");
            }
            #[cfg(target_os = "macos")]
            macos::install(&cc.egui_ctx, move || {
                // Independent windows keep running when their opener closes.
                let mut child = std::process::Command::new(std::env::current_exe()?)
                    .arg("--config")
                    .arg(&window_config)
                    .spawn()?;
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                Ok(())
            })?;
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("Cannot start slerm: {e}"))
}
