// The WhatsApp client: one number, its session in dados/sessao (on the pendrive, so it comes back on any computer).
// Flow: open SQLite → QR while pairing (to the page as SVG) → connected → call signaling to calls.rs
//       logout here or on the phone → session files dropped, a fresh QR on the next start.

use std::time::Duration;

use whatsapp_rust::prelude::*;

use crate::state::{SharedApp, Status};

const PAIRED_MARKER: &str = "pareado";

async fn set_status(app: &SharedApp, status: Status) {
    {
        let mut session = app.session.lock().await;
        if session.status == status {
            return;
        }
        session.status = status;
        if status != Status::Pairing {
            session.qr = None;
        }
    }
    app.refresh_connection().await;
}

/// Drops a QR once its time is over, unless a newer one took its place.
fn expire_after(app: SharedApp, value: String, timeout: Duration) {
    tokio::spawn(async move {
        tokio::time::sleep(timeout + Duration::from_secs(3)).await;
        let expired = {
            let mut session = app.session.lock().await;
            let same = session.qr.as_deref() == Some(value.as_str());
            if same {
                session.qr = None;
            }
            same
        };
        if expired {
            app.refresh_connection().await;
        }
    });
}

/// Starts the client unless it is already running (a client whose QR expired is restarted).
pub async fn start(app: &SharedApp) -> Result<(), String> {
    let mut session = app.session.lock().await;
    if let Some(handle) = session.handle.as_ref() {
        let expired = session.status == Status::Pairing && session.qr.is_none();
        if !expired && session.status != Status::LoggedOut {
            return Ok(());
        }
        handle.abort();
        session.handle = None;
    }
    session.status = Status::Starting;
    session.qr = None;

    let db = app.session_dir().join("whatsapp.db");
    let store = SqliteStore::open(db.to_string_lossy().as_ref()).await.map_err(|e| e.to_string())?;

    let (on_qr, on_connected, on_logout, on_any) = (app.clone(), app.clone(), app.clone(), app.clone());
    let builder = Bot::builder()
        .with_backend(store)
        // Shown in the phone's "Linked devices" list
        .with_device_props(whatsapp_rust::wacore::store::DevicePropsOverride::new().with_os("Mr. Trote"))
        .on_qr_code(move |code, timeout| {
            let app = on_qr.clone();
            async move {
                {
                    let mut session = app.session.lock().await;
                    session.qr = Some(code.clone());
                    session.status = Status::Pairing;
                }
                app.refresh_connection().await;
                expire_after(app.clone(), code, timeout);
            }
        })
        .on_connected(move |_client| {
            let app = on_connected.clone();
            async move {
                log::info!("WhatsApp conectado");
                let _ = std::fs::write(app.session_dir().join(PAIRED_MARKER), b"");
                set_status(&app, Status::Connected).await;
            }
        })
        .on_logged_out(move |_info| {
            let app = on_logout.clone();
            async move {
                log::warn!("o celular desconectou este aparelho");
                forget_session(&app);
                set_status(&app, Status::LoggedOut).await;
            }
        })
        .on_event(move |event, _client| {
            let app = on_any.clone();
            async move {
                match &*event {
                    Event::PairSuccess(_) => {
                        let _ = std::fs::write(app.session_dir().join(PAIRED_MARKER), b"");
                        set_status(&app, Status::Connected).await;
                    }
                    Event::IncomingCall(call) => crate::calls::on_signal(&app, call),
                    _ => {}
                }
            }
        });

    let bot = builder.build().await.map_err(|e| e.to_string())?;
    let handle = bot.spawn();
    if crate::capture::enabled() {
        // A development run records every call's packet headers (capture.rs), before any call is placed
        let provider = crate::capture::CapturingProvider { dir: app.captures_dir() };
        handle.client().set_relay_transport_provider(std::sync::Arc::new(provider));
    }
    session.handle = Some(handle);
    drop(session);
    app.refresh_connection().await;
    Ok(())
}

/// Unlinks the number (the phone stops listing "Mr. Trote") and drops the session from the pendrive.
pub async fn logout(app: &SharedApp) {
    let handle = app.session.lock().await.handle.take();
    if let Some(handle) = handle {
        let _ = handle.client().logout().await;
        handle.abort();
    }
    forget_session(app);
    {
        let mut session = app.session.lock().await;
        session.status = Status::LoggedOut;
        session.qr = None;
    }
    app.refresh_connection().await;
}

fn forget_session(app: &SharedApp) {
    let dir = app.session_dir();
    for name in [PAIRED_MARKER, "whatsapp.db", "whatsapp.db-shm", "whatsapp.db-wal"] {
        let _ = std::fs::remove_file(dir.join(name));
    }
}
