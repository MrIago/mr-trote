// Mr. Trote: double-click on the pendrive, connect WhatsApp by QR, call someone, and they see a video (or themselves).
// Flow: one copy at a time (a lock port) → folders beside the program → WhatsApp client in the background
//       → the window on the main thread (egui: wgpu first, the OpenGL renderer if wgpu cannot start).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod calls;
mod capture;
mod live;
mod outgoing;
mod paths;
mod state;
mod ui;
mod videos;
mod whatsapp;

use state::App;

/// Held while the program runs: a second double-click finds it taken and only says so.
const LOCK_PORT: u16 = 47_474;

fn main() {
    let base = paths::base_dir();
    let app = App::new(base.clone());
    start_log(&app.data);

    let Ok(_lock) = std::net::TcpListener::bind(("127.0.0.1", LOCK_PORT)) else {
        let _ = rfd::MessageDialog::new()
            .set_title("Mr. Trote")
            .set_description("O Mr. Trote já está aberto.")
            .set_level(rfd::MessageLevel::Info)
            .show();
        return;
    };

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio");
    let _inside = runtime.enter();
    videos::load_library(&app);
    {
        let app = app.clone();
        runtime.spawn(async move {
            if let Err(error) = whatsapp::start(&app).await {
                app.tell(format!("Não consegui abrir o WhatsApp: {error}"));
            }
        });
    }
    log::info!("Mr. Trote aberto em {}", base.display());

    let mut renderers = vec![eframe::Renderer::Wgpu, eframe::Renderer::Glow];
    if std::env::var("MRTROTE_RENDERER").is_ok_and(|v| v == "glow") {
        renderers.reverse();
    }
    for renderer in renderers {
        let options = eframe::NativeOptions {
            renderer,
            viewport: egui::ViewportBuilder::default()
                .with_title("Mr. Trote")
                .with_inner_size([1180.0, 780.0])
                .with_min_inner_size([980.0, 640.0])
                .with_icon(icon()),
            ..Default::default()
        };
        let (app, handle) = (app.clone(), runtime.handle().clone());
        match eframe::run_native("Mr. Trote", options, Box::new(move |cc| Ok(Box::new(ui::TroteApp::new(cc, app, handle))))) {
            Ok(()) => break,
            Err(error) => log::error!("a janela não abriu com {renderer:?}: {error}"),
        }
    }

    // Closing the window ends a call going on
    if let Some(call) = app.current_call() {
        runtime.block_on(call.hang_up());
    }
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
}

/// The log: the terminal while developing, a file on the pendrive otherwise (dados/mr-trote.log).
fn start_log(data: &std::path::Path) {
    let mut builder = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,whatsapp_rust=warn,wacore=warn"));
    if !cfg!(debug_assertions) {
        if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(data.join("mr-trote.log")) {
            builder.target(env_logger::Target::Pipe(Box::new(file)));
        }
    }
    builder.init();
}

/// The window icon: a green circle with a white play mark, drawn here (no image file to carry).
fn icon() -> egui::IconData {
    let side = 64usize;
    let mut rgba = vec![0u8; side * side * 4];
    let center = side as f32 / 2.0;
    for y in 0..side {
        for x in 0..side {
            let (dx, dy) = (x as f32 + 0.5 - center, y as f32 + 0.5 - center);
            let inside_circle = dx * dx + dy * dy <= (center - 1.0) * (center - 1.0);
            // A triangle pointing right
            let (px, py) = (x as f32 - 24.0, (y as f32 - center).abs());
            let inside_play = (0.0..=22.0).contains(&px) && py <= (22.0 - px) * 0.6;
            let i = (y * side + x) * 4;
            if inside_play {
                rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            } else if inside_circle {
                rgba[i..i + 4].copy_from_slice(&[0x00, 0xa8, 0x84, 255]);
            }
        }
    }
    egui::IconData { rgba, width: side as u32, height: side as u32 }
}
