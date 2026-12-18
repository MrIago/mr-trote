// What the program shares between the window and the background work: folders, the WhatsApp session, the video
// library, the call going on and what the last call left. The window reads these every time it draws; the background
// changes them and asks the window to draw again (repaint), so nothing polls.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use tokio::sync::Mutex as AsyncMutex;
use whatsapp_rust::bot::BotHandle;

use crate::calls::Call;
use crate::videos::Video;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Status {
    /// Starting the client.
    Starting,
    /// Showing a QR, waiting for the phone.
    Pairing,
    /// Linked and online.
    Connected,
    /// The phone removed this device, or it was disconnected here.
    LoggedOut,
}

pub struct Session {
    pub status: Status,
    pub qr: Option<String>,
    pub handle: Option<BotHandle>,
}

/// The connection as the window shows it.
#[derive(Clone)]
pub struct Connection {
    pub status: Status,
    pub qr: Option<String>,
    pub phone: Option<String>,
}

/// What the last call left: how it went and where its recording is.
#[derive(Clone, Default)]
pub struct LastCall {
    pub phone: String,
    pub answered: bool,
    pub seconds: Option<u64>,
    /// The recording is being built.
    pub building: bool,
    pub recording: Option<PathBuf>,
    pub recording_error: Option<String>,
}

pub struct App {
    pub base: PathBuf,
    pub data: PathBuf,
    pub session: AsyncMutex<Session>,
    pub connection: Mutex<Connection>,
    pub videos: Mutex<Vec<Video>>,
    pub call: Mutex<Option<Arc<Call>>>,
    pub last_call: Mutex<Option<LastCall>>,
    /// A message for the person (an error from something they asked).
    pub notice: Mutex<Option<String>>,
    ctx: OnceLock<egui::Context>,
}

pub type SharedApp = Arc<App>;

impl App {
    pub fn new(base: PathBuf) -> SharedApp {
        let data = base.join("dados");
        for folder in ["sessao", "videos", "gravacoes"] {
            let _ = std::fs::create_dir_all(data.join(folder));
        }
        Arc::new(Self {
            base,
            data,
            session: AsyncMutex::new(Session { status: Status::Starting, qr: None, handle: None }),
            connection: Mutex::new(Connection { status: Status::Starting, qr: None, phone: None }),
            videos: Mutex::new(Vec::new()),
            call: Mutex::new(None),
            last_call: Mutex::new(None),
            notice: Mutex::new(None),
            ctx: OnceLock::new(),
        })
    }

    pub fn session_dir(&self) -> PathBuf {
        self.data.join("sessao")
    }

    pub fn videos_dir(&self) -> PathBuf {
        self.data.join("videos")
    }

    pub fn recordings_dir(&self) -> PathBuf {
        self.data.join("gravacoes")
    }

    /// Packet captures of the calls, only in a development run (capture.rs).
    pub fn captures_dir(&self) -> PathBuf {
        self.data.join("capturas")
    }

    /// The window's context, once it exists: from then on every change asks for a repaint.
    pub fn attach_window(&self, ctx: egui::Context) {
        let _ = self.ctx.set(ctx);
    }

    pub fn repaint(&self) {
        if let Some(ctx) = self.ctx.get() {
            ctx.request_repaint();
        }
    }

    pub fn tell(&self, message: impl Into<String>) {
        if let Ok(mut notice) = self.notice.lock() {
            *notice = Some(message.into());
        }
        self.repaint();
    }

    /// Copies the session's state into what the window reads.
    pub async fn refresh_connection(&self) {
        let snapshot = {
            let session = self.session.lock().await;
            let phone = session.handle.as_ref().and_then(|h| h.client().pn()).map(|jid| {
                jid.to_string().split(['@', ':']).next().unwrap_or_default().to_string()
            });
            Connection { status: session.status, qr: session.qr.clone(), phone }
        };
        if let Ok(mut connection) = self.connection.lock() {
            *connection = snapshot;
        }
        self.repaint();
    }

    pub fn current_call(&self) -> Option<Arc<Call>> {
        self.call.lock().ok().and_then(|c| c.clone())
    }

    pub fn update_last_call(&self, change: impl FnOnce(&mut LastCall)) {
        if let Ok(mut last) = self.last_call.lock() {
            change(last.get_or_insert_with(LastCall::default));
        }
        self.repaint();
    }
}
