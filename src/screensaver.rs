//! Fallback `org.freedesktop.ScreenSaver` D-Bus service.
//!
//! When `conchy-wm --session` is running, the compositor already owns
//! `org.freedesktop.ScreenSaver` and inhibits `ext-idle-notify-v1` itself.
//! When running standalone or in non-session mode, `conchy-idle` claims the name
//! with `DoNotQueue` so portal/app `Inhibit` calls still pause idle timers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use tokio::sync::watch;
use tracing::{debug, warn};
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::message::Header;
use zbus::{Connection, interface};

const SERVICE_NAME: &str = "org.freedesktop.ScreenSaver";

#[derive(Clone)]
struct ScreenSaverIface {
    inhibitors: Arc<Mutex<HashMap<u32, String>>>,
    next_cookie: Arc<AtomicU32>,
    inhibited_tx: watch::Sender<bool>,
}

impl ScreenSaverIface {
    fn new(inhibited_tx: watch::Sender<bool>) -> Self {
        Self {
            inhibitors: Arc::new(Mutex::new(HashMap::new())),
            next_cookie: Arc::new(AtomicU32::new(1)),
            inhibited_tx,
        }
    }

    fn update_inhibited(inhibitors: &Mutex<HashMap<u32, String>>, tx: &watch::Sender<bool>) {
        let active = !inhibitors.lock().unwrap().is_empty();
        let _ = tx.send(active);
    }
}

#[interface(name = "org.freedesktop.ScreenSaver")]
impl ScreenSaverIface {
    async fn inhibit(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        application_name: &str,
        reason: &str,
    ) -> u32 {
        let sender = hdr
            .sender()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "direct".to_owned());

        let mut cookie = self.next_cookie.fetch_add(1, Ordering::SeqCst);
        if cookie == 0 {
            cookie = self.next_cookie.fetch_add(1, Ordering::SeqCst);
        }

        debug!("ScreenSaver.Inhibit app={application_name:?} reason={reason:?} sender={sender}");
        {
            let mut map = self.inhibitors.lock().unwrap();
            map.insert(cookie, sender);
        }
        Self::update_inhibited(&self.inhibitors, &self.inhibited_tx);
        cookie
    }

    async fn un_inhibit(&self, cookie: u32) {
        let removed = {
            let mut map = self.inhibitors.lock().unwrap();
            map.remove(&cookie).is_some()
        };
        if removed {
            debug!("ScreenSaver.UnInhibit cookie={cookie}");
            Self::update_inhibited(&self.inhibitors, &self.inhibited_tx);
        }
    }
}

/// Active registration guard holding the session bus connection when claimed.
pub struct ScreenSaverGuard {
    _conn: Connection,
    _monitor_task: Option<tokio::task::JoinHandle<()>>,
}

/// Attempts to register fallback `org.freedesktop.ScreenSaver` on `conn`.
///
/// Returns `(inhibited_rx, Some(guard))` if claimed, or `(inhibited_rx, None)`
/// if another owner (such as `conchy-wm --session`) already owns the name.
pub async fn try_start_on_connection(
    conn: Connection,
    is_bus: bool,
) -> Result<(watch::Receiver<bool>, Option<ScreenSaverGuard>)> {
    let (tx, rx) = watch::channel(false);
    let iface = ScreenSaverIface::new(tx.clone());
    let inhibitors = iface.inhibitors.clone();

    conn.object_server()
        .at("/org/freedesktop/ScreenSaver", iface.clone())
        .await
        .context("failed to export /org/freedesktop/ScreenSaver")?;
    conn.object_server()
        .at("/ScreenSaver", iface)
        .await
        .context("failed to export /ScreenSaver")?;

    let monitor_task = if is_bus {
        let reply = conn
            .request_name_with_flags(SERVICE_NAME, RequestNameFlags::DoNotQueue.into())
            .await
            .context("failed to request org.freedesktop.ScreenSaver")?;
        if !matches!(
            reply,
            RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner
        ) {
            debug!("org.freedesktop.ScreenSaver already owned by compositor; skipping fallback");
            return Ok((rx, None));
        }

        let dbus = DBusProxy::new(&conn)
            .await
            .context("failed to create DBusProxy for NameOwnerChanged")?;
        let mut stream = dbus
            .receive_name_owner_changed()
            .await
            .context("failed to subscribe to NameOwnerChanged")?;
        let inhibitors_ref = inhibitors.clone();
        Some(tokio::spawn(async move {
            while let Some(sig) = stream.next().await {
                let Ok(args) = sig.args() else {
                    continue;
                };
                if args.new_owner.is_none() {
                    let owner = args.name.as_str();
                    let changed = {
                        let mut map = inhibitors_ref.lock().unwrap();
                        let before = map.len();
                        map.retain(|_, v| v != owner);
                        map.len() != before
                    };
                    if changed {
                        ScreenSaverIface::update_inhibited(&inhibitors_ref, &tx);
                    }
                }
            }
        }))
    } else {
        None
    };

    Ok((
        rx,
        Some(ScreenSaverGuard {
            _conn: conn,
            _monitor_task: monitor_task,
        }),
    ))
}

/// Connects to the session D-Bus and claims `org.freedesktop.ScreenSaver` if unowned.
pub async fn start_fallback_service() -> Result<(watch::Receiver<bool>, Option<ScreenSaverGuard>)> {
    let conn = match Connection::session().await {
        Ok(c) => c,
        Err(err) => {
            warn!("session D-Bus unavailable; skipping ScreenSaver fallback: {err}");
            let (_tx, rx) = watch::channel(false);
            return Ok((rx, None));
        }
    };
    try_start_on_connection(conn, true).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use tokio::net::UnixStream as TokioUnixStream;
    use zbus::Guid;

    #[tokio::test]
    async fn inhibit_and_uninhibit_toggle_watch_state() {
        let (s1, s2) = UnixStream::pair().unwrap();
        s1.set_nonblocking(true).unwrap();
        s2.set_nonblocking(true).unwrap();
        let ts1 = TokioUnixStream::from_std(s1).unwrap();
        let ts2 = TokioUnixStream::from_std(s2).unwrap();

        let guid = Guid::generate();
        let (srv_res, cli_res) = tokio::join!(
            zbus::connection::Builder::unix_stream(ts1)
                .server(guid)
                .unwrap()
                .p2p()
                .build(),
            zbus::connection::Builder::unix_stream(ts2).p2p().build(),
        );
        let srv_conn = srv_res.unwrap();
        let cli_conn = cli_res.unwrap();

        let (mut rx, _guard) = try_start_on_connection(srv_conn, false).await.unwrap();
        assert!(!*rx.borrow());

        let proxy = zbus::Proxy::new(
            &cli_conn,
            SERVICE_NAME,
            "/org/freedesktop/ScreenSaver",
            SERVICE_NAME,
        )
        .await
        .unwrap();

        let cookie: u32 = proxy.call("Inhibit", &("mpv", "video")).await.unwrap();
        rx.changed().await.unwrap();
        assert!(*rx.borrow());

        let _: () = proxy.call("UnInhibit", &(cookie,)).await.unwrap();
        rx.changed().await.unwrap();
        assert!(!*rx.borrow());
    }
}
