// The window. Three screens, picked by the state: connect (QR) → prepare (video + number) → the call, live.
// Everything slow (WhatsApp, ffmpeg, yt-dlp, the file picker) runs in the background; the window only reads state.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use egui::{Align, Color32, ColorImage, CornerRadius, Layout, Margin, RichText, Stroke, TextureHandle, TextureOptions, Vec2};

use crate::calls::{self, Mode, StartRequest};
use crate::live::{Live, Screen};
use crate::state::{SharedApp, Status};
use crate::{videos, whatsapp};

const BG: Color32 = Color32::from_rgb(0x0b, 0x14, 0x1a);
const PANEL: Color32 = Color32::from_rgb(0x11, 0x1b, 0x21);
const CARD: Color32 = Color32::from_rgb(0x20, 0x2c, 0x33);
const CARD_HOVER: Color32 = Color32::from_rgb(0x2a, 0x39, 0x42);
const GREEN: Color32 = Color32::from_rgb(0x00, 0xa8, 0x84);
const GREEN_DARK: Color32 = Color32::from_rgb(0x00, 0x5c, 0x4b);
const TEXT: Color32 = Color32::from_rgb(0xe9, 0xed, 0xef);
const MUTED: Color32 = Color32::from_rgb(0x86, 0x96, 0xa0);
const RED: Color32 = Color32::from_rgb(0xea, 0x00, 0x38);
const AMBER: Color32 = Color32::from_rgb(0xf5, 0xb0, 0x41);

const VIDEO_EXTENSIONS: [&str; 12] = ["mp4", "mov", "mkv", "webm", "avi", "m4v", "3gp", "wmv", "flv", "mpeg", "mpg", "ts"];

pub struct TroteApp {
    app: SharedApp,
    runtime: tokio::runtime::Handle,
    qr: Option<(String, TextureHandle)>,
    thumbs: HashMap<String, Option<TextureHandle>>,
    phone: String,
    mode: Mode,
    selected: Option<String>,
    repeat: bool,
    /// The video's picture goes without its sound (on by default): with a voiced sound, the phone plays our picture
    /// slowed and skipping, as it ties the picture to the sound (18/12/2026).
    mute: bool,
    record: bool,
    link: String,
    live: Option<(String, Live)>,
    peer_texture: Option<(u64, TextureHandle)>,
    own_texture: Option<(u64, TextureHandle)>,
    recordings: Vec<PathBuf>,
    recordings_seen: Option<PathBuf>,
    confirm_logout: bool,
}

impl TroteApp {
    pub fn new(cc: &eframe::CreationContext<'_>, app: SharedApp, runtime: tokio::runtime::Handle) -> Self {
        style(&cc.egui_ctx);
        app.attach_window(cc.egui_ctx.clone());
        let mut this = Self {
            app,
            runtime,
            qr: None,
            thumbs: HashMap::new(),
            phone: "+55 ".into(),
            mode: Mode::Video,
            selected: None,
            repeat: false,
            mute: true,
            record: true,
            link: String::new(),
            live: None,
            peer_texture: None,
            own_texture: None,
            recordings: Vec::new(),
            recordings_seen: None,
            confirm_logout: false,
        };
        this.reload_recordings();
        this
    }

    fn reload_recordings(&mut self) {
        let mut files: Vec<PathBuf> = std::fs::read_dir(self.app.recordings_dir())
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.is_file() && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')))
                    .collect()
            })
            .unwrap_or_default();
        files.sort_by(|a, b| b.cmp(a));
        self.recordings = files;
    }
}

impl eframe::App for TroteApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        #[cfg(debug_assertions)]
        self.dev_screenshot(&ctx);
        self.take_dropped_files(&ctx);
        self.follow_call(&ctx);
        let connection = self.app.connection.lock().map(|c| c.clone()).ok();
        let Some(connection) = connection else { return };

        egui::Panel::top("topo")
            .frame(egui::Frame::new().fill(PANEL).inner_margin(Margin::symmetric(20, 12)))
            .show(ui, |ui| self.top_bar(ui, &connection));

        let in_call = self.live.is_some();
        if connection.status == Status::Connected && !in_call {
            egui::Panel::left("videos")
                .resizable(false)
                .exact_size(390.0)
                .frame(egui::Frame::new().fill(PANEL).inner_margin(Margin::same(18)))
                .show(ui, |ui| self.videos_panel(ui));
        }
        egui::CentralPanel::no_frame()
            .frame(egui::Frame::new().fill(BG).inner_margin(Margin::same(24)))
            .show(ui, |ui| {
                if in_call {
                    self.call_screen(ui);
                } else if connection.status == Status::Connected {
                    self.call_form(ui);
                } else {
                    self.connect_screen(ui, &connection);
                }
            });
    }
}

impl TroteApp {
    /// Development only: a file dados/.print asks for a picture of the window in dados/print.png (on Wayland nothing
    /// outside can take one).
    #[cfg(debug_assertions)]
    fn dev_screenshot(&self, ctx: &egui::Context) {
        let trigger = self.app.data.join(".print");
        if std::fs::remove_file(&trigger).is_ok() {
            let target = self.app.data.join("print.png");
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |shot| {
                let bytes: Vec<u8> = shot.as_raw().to_vec();
                if let Some(image) = image::RgbaImage::from_raw(shot.resolution()[0] as u32, shot.resolution()[1] as u32, bytes) {
                    let _ = image.save(&target);
                }
            })));
        }
        // dados/.link: a link to download, as if pasted in the field
        if let Ok(url) = std::fs::read_to_string(self.app.data.join(".link")) {
            let _ = std::fs::remove_file(self.app.data.join(".link"));
            let app = self.app.clone();
            self.runtime.spawn(async move { videos::add_link(app, url.trim().to_string()) });
        }
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    // ---------- top bar ----------

    fn top_bar(&mut self, ui: &mut egui::Ui, connection: &crate::state::Connection) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Mr. Trote").size(26.0).strong().color(GREEN));
            ui.label(RichText::new("ligações de vídeo que ninguém esquece").color(MUTED));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if connection.status == Status::Connected {
                    if self.confirm_logout {
                        if ui.add(button("Cancelar", CARD)).clicked() {
                            self.confirm_logout = false;
                        }
                        if ui.add(button("Sim, desconectar", RED)).clicked() {
                            self.confirm_logout = false;
                            let app = self.app.clone();
                            self.runtime.spawn(async move {
                                whatsapp::logout(&app).await;
                                let _ = whatsapp::start(&app).await;
                            });
                        }
                        ui.label(RichText::new("Desconectar este WhatsApp do Mr. Trote?").color(AMBER));
                    } else if ui.add(button("Desconectar", CARD)).clicked() {
                        self.confirm_logout = true;
                    }
                    let phone = connection.phone.as_deref().map(format_phone).unwrap_or_default();
                    ui.label(RichText::new(format!("Conectado {phone}")).color(GREEN));
                    dot(ui, GREEN);
                } else {
                    let (text, color) = match connection.status {
                        Status::Starting => ("Abrindo o WhatsApp…", MUTED),
                        Status::Pairing => ("Esperando o QR Code", AMBER),
                        Status::LoggedOut => ("Desconectado", RED),
                        Status::Connected => ("", GREEN),
                    };
                    ui.label(RichText::new(text).color(color));
                    dot(ui, color);
                }
            });
        });
        if let Some(message) = self.app.notice.lock().ok().and_then(|n| n.clone()) {
            ui.add_space(8.0);
            egui::Frame::new().fill(Color32::from_rgb(0x3b, 0x1e, 0x24)).corner_radius(8).inner_margin(Margin::symmetric(12, 8)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(message).color(TEXT));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(button("Ok", CARD)).clicked() {
                            if let Ok(mut notice) = self.app.notice.lock() {
                                *notice = None;
                            }
                        }
                    });
                });
            });
        }
    }

    // ---------- connect ----------

    fn connect_screen(&mut self, ui: &mut egui::Ui, connection: &crate::state::Connection) {
        ui.vertical_centered(|ui| {
            ui.add_space(30.0);
            card(ui, |ui| {
                ui.set_width(560.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("Conecte o seu WhatsApp").size(26.0).strong().color(TEXT));
                    ui.add_space(6.0);
                    ui.label(RichText::new("A ligação sai do seu número. Nada fica neste computador: tudo mora no pendrive.").color(MUTED));
                    ui.add_space(18.0);
                    match (&connection.status, &connection.qr) {
                        (Status::Pairing, Some(code)) => {
                            let texture = self.qr_texture(ui.ctx(), code);
                            ui.add(egui::Image::new(&texture).fit_to_exact_size(Vec2::splat(300.0)).corner_radius(12));
                            ui.add_space(16.0);
                            for (number, step) in [
                                ("1", "Abra o WhatsApp no celular"),
                                ("2", "Toque nos três pontinhos (ou em Configurações) e em Aparelhos conectados"),
                                ("3", "Toque em Conectar um aparelho e aponte para este QR Code"),
                            ] {
                                ui.label(RichText::new(format!("{number}.  {step}")).size(16.0).color(TEXT));
                            }
                        }
                        (Status::Starting, _) => {
                            ui.add(egui::Spinner::new().size(40.0).color(GREEN));
                            ui.label(RichText::new("Abrindo o WhatsApp…").color(MUTED));
                        }
                        _ => {
                            let text = if connection.status == Status::LoggedOut { "Este aparelho foi desconectado." } else { "O QR Code expirou." };
                            ui.label(RichText::new(text).size(16.0).color(TEXT));
                            ui.add_space(10.0);
                            if ui.add(big_button("Gerar novo QR Code", GREEN)).clicked() {
                                let app = self.app.clone();
                                self.runtime.spawn(async move {
                                    if let Err(error) = whatsapp::start(&app).await {
                                        app.tell(format!("Não consegui abrir o WhatsApp: {error}"));
                                    }
                                });
                            }
                        }
                    }
                });
            });
        });
    }

    fn qr_texture(&mut self, ctx: &egui::Context, code: &str) -> TextureHandle {
        if let Some((current, texture)) = &self.qr {
            if current == code {
                return texture.clone();
            }
        }
        let image = qr_image(code);
        let texture = ctx.load_texture("qr", image, TextureOptions::NEAREST);
        self.qr = Some((code.to_string(), texture.clone()));
        texture
    }

    // ---------- videos ----------

    fn videos_panel(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("1. Escolha o vídeo").size(20.0).strong().color(TEXT));
        ui.label(RichText::new("É o que a pessoa vai ver quando atender.").color(MUTED));
        ui.add_space(12.0);
        if ui.add(big_button("+  Vídeo do computador", GREEN_DARK).min_size(Vec2::new(ui.available_width(), 44.0))).clicked() {
            let (app, runtime) = (self.app.clone(), self.runtime.clone());
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new().set_title("Escolha um vídeo").add_filter("Vídeos", &VIDEO_EXTENSIONS).pick_file();
                if let Some(path) = picked {
                    runtime.spawn(async move { videos::add_file(app, path) });
                }
            });
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let field = egui::TextEdit::singleline(&mut self.link)
                .hint_text("ou cole um link (YouTube, TikTok, Instagram…)")
                .desired_width(ui.available_width() - 80.0)
                .margin(Margin::symmetric(10, 9));
            let response = ui.add(field);
            let enter = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.add(button("Baixar", CARD)).clicked() || enter) && self.link.trim().starts_with("http") {
                let (app, url) = (self.app.clone(), self.link.trim().to_string());
                self.link.clear();
                self.runtime.spawn(async move { videos::add_link(app, url) });
            }
        });
        ui.label(RichText::new("Dá também para arrastar um vídeo para esta janela.").size(12.0).color(MUTED));
        ui.add_space(12.0);

        let list = self.app.videos.lock().map(|v| v.clone()).unwrap_or_default();
        if self.selected.as_ref().is_none_or(|id| !list.iter().any(|v| &v.id == id && v.status == "pronto")) {
            self.selected = list.iter().find(|v| v.status == "pronto").map(|v| v.id.clone());
        }
        if list.is_empty() {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| ui.label(RichText::new("Nenhum vídeo ainda.").color(MUTED)));
        }
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for video in &list {
                self.video_card(ui, video);
                ui.add_space(8.0);
            }
        });
    }

    fn video_card(&mut self, ui: &mut egui::Ui, video: &videos::Video) {
        let selected = self.selected.as_deref() == Some(video.id.as_str());
        let ready = video.status == "pronto";
        let fill = if selected { GREEN_DARK } else { CARD };
        let response = egui::Frame::new()
            .fill(fill)
            .corner_radius(10)
            .stroke(if selected { Stroke::new(1.5, GREEN) } else { Stroke::NONE })
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let thumb = if ready { self.thumb(ui.ctx(), &video.id) } else { None };
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(64.0, 64.0), egui::Sense::hover());
                    ui.painter().rect_filled(rect, 6, BG);
                    if let Some(texture) = thumb {
                        let size = texture.resolution_vec2();
                        let scale = (64.0 / size.x).min(64.0 / size.y);
                        let fit = egui::Rect::from_center_size(rect.center(), size * scale);
                        egui::Image::new(&texture).corner_radius(6).paint_at(ui, fit);
                    }
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&video.name).strong().color(TEXT));
                        match video.status.as_str() {
                            "pronto" => {
                                ui.label(RichText::new(format_seconds(video.seconds.round() as u64)).color(MUTED));
                            }
                            "erro" => {
                                ui.label(RichText::new(video.error.as_deref().unwrap_or("Deu erro")).size(12.0).color(RED));
                            }
                            status => {
                                let label = if status == "baixando" { "Baixando" } else { "Convertendo" };
                                ui.add(
                                    egui::ProgressBar::new(video.progress)
                                        .desired_width(ui.available_width() - 8.0)
                                        .desired_height(14.0)
                                        .fill(GREEN)
                                        .text(RichText::new(format!("{label} {:.0}%", video.progress * 100.0)).size(11.0)),
                                );
                            }
                        }
                        ui.horizontal(|ui| {
                            if ui.add(egui::Button::new(RichText::new("Apagar").size(12.0).color(MUTED)).frame(false)).clicked() {
                                videos::delete(&self.app, &video.id);
                                self.thumbs.remove(&video.id);
                            }
                        });
                    });
                });
            })
            .response;
        let response = response.interact(egui::Sense::click());
        if ready && response.clicked() {
            self.selected = Some(video.id.clone());
            self.mode = Mode::Video;
        }
        if ready && response.hovered() && !selected {
            ui.painter().rect_stroke(response.rect, 10, Stroke::new(1.0, CARD_HOVER), egui::StrokeKind::Inside);
        }
    }

    fn thumb(&mut self, ctx: &egui::Context, id: &str) -> Option<TextureHandle> {
        if let Some(found) = self.thumbs.get(id) {
            return found.clone();
        }
        let path = videos::folder(&self.app, id).join("thumb.jpg");
        let texture = image::open(&path).ok().map(|img| {
            let rgba = img.to_rgba8();
            let image = ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw());
            ctx.load_texture(format!("thumb-{id}"), image, TextureOptions::LINEAR)
        });
        self.thumbs.insert(id.to_string(), texture.clone());
        texture
    }

    fn take_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect());
        for path in dropped {
            let is_video = path.extension().is_some_and(|e| VIDEO_EXTENSIONS.contains(&e.to_string_lossy().to_lowercase().as_str()));
            if is_video {
                let app = self.app.clone();
                self.runtime.spawn(async move { videos::add_file(app, path) });
            } else {
                self.app.tell("Esse arquivo não parece um vídeo.");
            }
        }
    }

    // ---------- the call form ----------

    fn call_form(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.set_max_width(640.0);
            ui.label(RichText::new("2. Para quem ligar").size(20.0).strong().color(TEXT));
            ui.add_space(10.0);
            card(ui, |ui| {
                ui.label(RichText::new("Número com DDD").color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut self.phone)
                        .font(egui::FontId::proportional(24.0))
                        .desired_width(ui.available_width())
                        .margin(Margin::symmetric(12, 10)),
                );
                ui.add_space(14.0);
                ui.label(RichText::new("O que a pessoa vai ver").color(MUTED));
                ui.add_space(4.0);
                let selected_name = self
                    .selected
                    .as_ref()
                    .and_then(|id| self.app.videos.lock().ok().and_then(|v| v.iter().find(|x| &x.id == id).map(|x| x.name.clone())));
                let video_label = match &selected_name {
                    Some(name) => format!("O vídeo: {name}"),
                    None => "O vídeo (escolha um à esquerda)".into(),
                };
                ui.radio_value(&mut self.mode, Mode::Video, RichText::new(video_label).size(16.0).color(TEXT));
                ui.radio_value(&mut self.mode, Mode::Mirror, RichText::new("Espelho: a pessoa vê e ouve ela mesma").size(16.0).color(TEXT));
                ui.add_space(10.0);
                if self.mode == Mode::Video {
                    ui.checkbox(&mut self.repeat, RichText::new("Repetir o vídeo até alguém desligar").color(TEXT));
                    ui.checkbox(&mut self.mute, RichText::new("Vídeo sem som (recomendado: a imagem roda lisa)").color(TEXT));
                    if !self.mute {
                        ui.label(
                            RichText::new("Com som, o celular pode mostrar a imagem com atraso, em câmera lenta e pulando trechos.")
                                .size(13.0)
                                .color(AMBER),
                        );
                    }
                }
                ui.checkbox(&mut self.record, RichText::new("Gravar a ligação (a reação fica salva no pendrive)").color(TEXT));
                ui.add_space(18.0);
                let can_call = calls::normalize_phone(&self.phone).is_some() && (self.mode == Mode::Mirror || self.selected.is_some());
                let call_button = big_button("Ligar com vídeo", if can_call { GREEN } else { CARD }).min_size(Vec2::new(ui.available_width(), 52.0));
                if ui.add_enabled(can_call, call_button).clicked() {
                    self.start_call();
                }
            });

            ui.add_space(16.0);
            self.last_call_box(ui);
            ui.add_space(16.0);
            self.recordings_box(ui);
        });
    }

    fn start_call(&mut self) {
        let request = StartRequest {
            phone: self.phone.clone(),
            mode: self.mode,
            video_id: self.selected.clone(),
            repeat: self.repeat,
            mute: self.mute,
            record: self.record,
        };
        let app = self.app.clone();
        self.runtime.spawn(async move {
            if let Err(error) = calls::start(&app, request).await {
                app.tell(error);
            }
        });
    }

    fn last_call_box(&mut self, ui: &mut egui::Ui) {
        let Some(last) = self.app.last_call.lock().ok().and_then(|l| l.clone()) else { return };
        if last.recording.is_some() && self.recordings_seen != last.recording {
            self.recordings_seen = last.recording.clone();
            self.reload_recordings();
        }
        card(ui, |ui| {
            let summary = match (last.answered, last.seconds) {
                (true, Some(seconds)) => format!("Ligação para {} durou {}", format_phone(&last.phone), format_seconds(seconds)),
                _ => format!("{} não atendeu", format_phone(&last.phone)),
            };
            ui.label(RichText::new(summary).size(16.0).strong().color(TEXT));
            if last.building {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().color(GREEN));
                    ui.label(RichText::new("Montando a gravação…").color(MUTED));
                });
            } else if let Some(path) = &last.recording {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("A gravação está pronta.").color(GREEN));
                    if ui.add(button("Assistir", GREEN_DARK)).clicked() {
                        let _ = open::that_detached(path);
                    }
                });
            } else if let Some(error) = &last.recording_error {
                ui.label(RichText::new(format!("A gravação não saiu: {}", error.lines().next().unwrap_or(""))).size(12.0).color(RED));
            }
        });
    }

    fn recordings_box(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Gravações").size(18.0).strong().color(TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(button("Abrir a pasta", CARD)).clicked() {
                    let _ = open::that_detached(self.app.recordings_dir());
                }
                if ui.add(button("Atualizar", CARD)).clicked() {
                    self.reload_recordings();
                }
            });
        });
        ui.add_space(6.0);
        if self.recordings.is_empty() {
            ui.label(RichText::new("As ligações gravadas aparecem aqui.").color(MUTED));
        }
        for path in self.recordings.clone() {
            let name = path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            egui::Frame::new().fill(CARD).corner_radius(8).inner_margin(Margin::symmetric(12, 8)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(name).color(TEXT));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(button("Assistir", GREEN_DARK)).clicked() {
                            let _ = open::that_detached(&path);
                        }
                    });
                });
            });
            ui.add_space(4.0);
        }
    }

    // ---------- the call ----------

    /// A call appeared or went away: start or stop showing it.
    fn follow_call(&mut self, ctx: &egui::Context) {
        let current = self.app.current_call();
        match (&current, &self.live) {
            (Some(call), None) => {
                self.live = Some((call.call_id.clone(), Live::attach(call, ctx.clone(), &self.runtime)));
            }
            (Some(call), Some((id, _))) if &call.call_id != id => {
                self.live = Some((call.call_id.clone(), Live::attach(call, ctx.clone(), &self.runtime)));
                self.peer_texture = None;
                self.own_texture = None;
            }
            (None, Some(_)) => {
                self.live = None;
                self.peer_texture = None;
                self.own_texture = None;
            }
            _ => {}
        }
        if current.is_some() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn call_screen(&mut self, ui: &mut egui::Ui) {
        let Some(call) = self.app.current_call() else { return };
        let Some((_, live)) = &self.live else { return };
        let (peer, own, muted) = (live.peer.clone(), live.own.clone(), live.muted.clone());
        let active = call.active.load(Ordering::Relaxed);

        ui.horizontal(|ui| {
            let status = if active {
                format!("Em ligação com {}  ·  {}", format_phone(&call.phone), format_seconds(call.talking_seconds().unwrap_or(0)))
            } else {
                format!("Chamando {}…", format_phone(&call.phone))
            };
            ui.label(RichText::new(status).size(22.0).strong().color(TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(big_button("Desligar", RED)).clicked() {
                    let call = call.clone();
                    self.runtime.spawn(async move { call.hang_up().await });
                }
                let is_muted = muted.load(Ordering::Relaxed);
                if ui.add(big_button(if is_muted { "Ligar o som" } else { "Tirar o som" }, CARD)).clicked() {
                    muted.store(!is_muted, Ordering::Relaxed);
                }
            });
        });
        if let Some(name) = &call.video_name {
            let progress = call.progress.load(Ordering::Relaxed);
            let total = call.total_seconds.max(1.0);
            ui.add_space(6.0);
            ui.add(
                egui::ProgressBar::new((progress as f32 / total as f32).clamp(0.0, 1.0))
                    .fill(GREEN)
                    .desired_height(10.0)
                    .text(RichText::new(format!("{name}  {} / {}", format_seconds(progress), format_seconds(total.round() as u64))).size(11.0)),
            );
        } else {
            ui.label(RichText::new("Espelho: a pessoa está se vendo e se ouvindo.").color(MUTED));
        }
        ui.add_space(14.0);

        let width = (ui.available_width() - 16.0) / 2.0;
        let height = ui.available_height() - 30.0;
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new("Quem atendeu").color(MUTED));
                let waiting = if !active {
                    "Tocando…"
                } else if !call.peer_video.load(Ordering::Relaxed) {
                    "A pessoa desligou a câmera"
                } else {
                    "Esperando a imagem…"
                };
                show_screen(ui, &peer, &mut self.peer_texture, "peer", Vec2::new(width, height), waiting);
            });
            ui.add_space(16.0);
            ui.vertical(|ui| {
                ui.label(RichText::new("O que a pessoa está vendo").color(MUTED));
                show_screen(ui, &own, &mut self.own_texture, "own", Vec2::new(width, height), if active { "Começando…" } else { "Começa quando atender" });
            });
        });
    }
}

/// One live picture, fitted in its box, or a message while there is none.
fn show_screen(ui: &mut egui::Ui, screen: &Arc<Screen>, texture: &mut Option<(u64, TextureHandle)>, name: &str, size: Vec2, waiting: &str) {
    let generation = screen.generation.load(Ordering::Relaxed);
    if generation > 0 && texture.as_ref().is_none_or(|(seen, _)| *seen != generation) {
        if let Some(picture) = screen.picture.lock().ok().and_then(|p| p.as_ref().map(|p| ColorImage::from_rgba_unmultiplied([p.width, p.height], &p.rgba))) {
            match texture {
                Some((seen, handle)) => {
                    handle.set(picture, TextureOptions::LINEAR);
                    *seen = generation;
                }
                None => *texture = Some((generation, ui.ctx().load_texture(name, picture, TextureOptions::LINEAR))),
            }
        }
    }
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect_filled(rect, 14, Color32::BLACK);
    match texture {
        Some((_, handle)) => {
            let picture = handle.resolution_vec2();
            let scale = (size.x / picture.x).min(size.y / picture.y);
            let fit = egui::Rect::from_center_size(rect.center(), picture * scale);
            egui::Image::new(&*handle).corner_radius(10).paint_at(ui, fit);
        }
        None => {
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, waiting, egui::FontId::proportional(18.0), MUTED);
        }
    }
}

// ---------- look ----------

fn style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = Vec2::new(10.0, 8.0);
        style.spacing.button_padding = Vec2::new(14.0, 8.0);
        style.spacing.interact_size.y = 30.0;
        let visuals = &mut style.visuals;
        visuals.panel_fill = BG;
        visuals.window_fill = PANEL;
        visuals.extreme_bg_color = Color32::from_rgb(0x2a, 0x39, 0x42);
        visuals.selection.bg_fill = GREEN_DARK;
        visuals.selection.stroke = Stroke::new(1.0, GREEN);
        visuals.hyperlink_color = GREEN;
        visuals.override_text_color = Some(TEXT);
        visuals.widgets.inactive.corner_radius = CornerRadius::same(8);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(8);
        visuals.widgets.active.corner_radius = CornerRadius::same(8);
        visuals.widgets.inactive.bg_fill = CARD;
        visuals.widgets.inactive.weak_bg_fill = CARD;
        visuals.widgets.hovered.weak_bg_fill = CARD_HOVER;
        visuals.widgets.hovered.bg_fill = CARD_HOVER;
        visuals.widgets.active.weak_bg_fill = GREEN_DARK;
        for text in style.text_styles.values_mut() {
            text.size *= 1.12;
        }
    });
}

/// The status light beside the connection text.
fn dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 5.0, color);
}

fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new().fill(PANEL).corner_radius(14).inner_margin(Margin::same(20)).show(ui, add).inner
}

fn button(text: &str, fill: Color32) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_string()).color(TEXT)).fill(fill).corner_radius(8)
}

fn big_button(text: &str, fill: Color32) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_string()).size(18.0).strong().color(TEXT)).fill(fill).corner_radius(10).min_size(Vec2::new(150.0, 44.0))
}

/// The QR as pixels: 8 per module, with the white border scanners need.
fn qr_image(code: &str) -> ColorImage {
    let Ok(qr) = qrcode::QrCode::new(code) else { return ColorImage::new([8, 8], vec![Color32::WHITE; 64]) };
    let modules = qr.width();
    let colors = qr.to_colors();
    let (scale, border) = (8usize, 4usize);
    let side = (modules + border * 2) * scale;
    let mut pixels = vec![Color32::WHITE; side * side];
    for y in 0..modules {
        for x in 0..modules {
            if colors[y * modules + x] == qrcode::Color::Dark {
                for dy in 0..scale {
                    let row = (y + border) * scale + dy;
                    let start = row * side + (x + border) * scale;
                    pixels[start..start + scale].fill(Color32::from_rgb(0x11, 0x1b, 0x21));
                }
            }
        }
    }
    ColorImage::new([side, side], pixels)
}

/// 5531984388226 → +55 31 98438-8226
fn format_phone(phone: &str) -> String {
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
    if digits.len() >= 12 && digits.starts_with("55") {
        let (area, number) = (&digits[2..4], &digits[4..]);
        let cut = number.len().saturating_sub(4);
        return format!("+55 {area} {}-{}", &number[..cut], &number[cut..]);
    }
    format!("+{digits}")
}

fn format_seconds(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}
