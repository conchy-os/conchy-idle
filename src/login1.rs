//! `org.freedesktop.login1` (`elogind` / `systemd-logind`) integration.
//!
//! Holds a `sleep` delay inhibitor and waits for `conchy-lock --ready-fd`
//! upon receiving `PrepareForSleep(true)` before closing the inhibitor fd.

use anyhow::{Context, Result};
use futures_util::StreamExt;
use zbus::proxy::SignalStream;
use zbus::zvariant::OwnedFd;
use zbus::{Connection, Proxy};

const LOGIN1_DEST: &str = "org.freedesktop.login1";
const LOGIN1_PATH: &str = "/org/freedesktop/login1";
const LOGIN1_IFACE: &str = "org.freedesktop.login1.Manager";

/// Async client for `org.freedesktop.login1.Manager`.
#[derive(Clone)]
pub struct Login1Client {
    proxy: Proxy<'static>,
}

impl Login1Client {
    /// Connects to the system D-Bus and builds a proxy for `org.freedesktop.login1.Manager`.
    pub async fn connect_system() -> Result<Self> {
        let conn = Connection::system()
            .await
            .context("failed to connect to system D-Bus")?;
        Self::from_connection(&conn).await
    }

    /// Builds a proxy over an existing D-Bus connection (used in tests and custom setups).
    pub async fn from_connection(conn: &Connection) -> Result<Self> {
        let proxy = Proxy::new(conn, LOGIN1_DEST, LOGIN1_PATH, LOGIN1_IFACE)
            .await
            .context("failed to build org.freedesktop.login1.Manager proxy")?;
        Ok(Self { proxy })
    }

    /// Acquires a `sleep` delay inhibitor lock (`mode = "delay"`).
    pub async fn inhibit_sleep(&self) -> Result<OwnedFd> {
        let fd: OwnedFd = self
            .proxy
            .call(
                "Inhibit",
                &(
                    "sleep",
                    "conchy-idle",
                    "Lock screen before suspend",
                    "delay",
                ),
            )
            .await
            .context("org.freedesktop.login1.Manager.Inhibit failed")?;
        Ok(fd)
    }

    pub async fn lid_closed(&self) -> Option<bool> {
        self.proxy.get_property("LidClosed").await.ok()
    }

    /// Take over lid handling only while the session power coordinator is alive.
    pub async fn inhibit_lid(&self) -> Result<OwnedFd> {
        self.proxy
            .call(
                "Inhibit",
                &(
                    "handle-lid-switch",
                    "conchy-idle",
                    "External monitors and Agent Mode",
                    "block",
                ),
            )
            .await
            .context("cannot take over lid switch")
    }

    /// Requests system suspend via `org.freedesktop.login1.Manager.Suspend`.
    pub async fn suspend(&self, interactive: bool) -> Result<()> {
        let _: () = self
            .proxy
            .call("Suspend", &(interactive,))
            .await
            .context("org.freedesktop.login1.Manager.Suspend failed")?;
        Ok(())
    }

    /// Queries whether `org.freedesktop.login1.Manager.SuspendThenHibernate` is supported.
    pub async fn can_suspend_then_hibernate(&self) -> Result<String> {
        self.proxy
            .call("CanSuspendThenHibernate", &())
            .await
            .context("org.freedesktop.login1.Manager.CanSuspendThenHibernate failed")
    }

    /// Queries whether `org.freedesktop.login1.Manager.Hibernate` is supported.
    pub async fn can_hibernate(&self) -> Result<String> {
        self.proxy
            .call("CanHibernate", &())
            .await
            .context("org.freedesktop.login1.Manager.CanHibernate failed")
    }

    /// Requests suspend followed by hibernation via `org.freedesktop.login1.Manager`.
    pub async fn suspend_then_hibernate(&self, interactive: bool) -> Result<()> {
        let _: () = self
            .proxy
            .call("SuspendThenHibernate", &(interactive,))
            .await
            .context("org.freedesktop.login1.Manager.SuspendThenHibernate failed")?;
        Ok(())
    }

    /// Requests immediate hibernation via `org.freedesktop.login1.Manager.Hibernate`.
    pub async fn hibernate(&self, interactive: bool) -> Result<()> {
        let _: () = self
            .proxy
            .call("Hibernate", &(interactive,))
            .await
            .context("org.freedesktop.login1.Manager.Hibernate failed")?;
        Ok(())
    }

    /// Subscribes to `PrepareForSleep(before_sleep: bool)` signals.
    pub async fn subscribe_prepare_for_sleep(&self) -> Result<PrepareForSleepStream> {
        let stream = self
            .proxy
            .receive_signal("PrepareForSleep")
            .await
            .context("failed to subscribe to PrepareForSleep signal")?;
        Ok(PrepareForSleepStream { stream })
    }
}

/// Stream wrapper yielding `before_sleep` booleans from `PrepareForSleep`.
pub struct PrepareForSleepStream {
    stream: SignalStream<'static>,
}

impl PrepareForSleepStream {
    pub async fn next_event(&mut self) -> Option<bool> {
        while let Some(msg) = self.stream.next().await {
            if let Ok(before_sleep) = msg.body().deserialize::<bool>() {
                return Some(before_sleep);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};
    use tokio::net::UnixStream as TokioUnixStream;
    use zbus::Guid;
    use zbus::interface;
    use zbus::object_server::SignalEmitter;

    struct MockLogin1 {
        suspended: Arc<Mutex<Vec<bool>>>,
        write_end: Arc<Mutex<Option<std::fs::File>>>,
    }

    #[interface(name = "org.freedesktop.login1.Manager")]
    impl MockLogin1 {
        fn inhibit(
            &self,
            what: &str,
            who: &str,
            why: &str,
            mode: &str,
        ) -> zbus::fdo::Result<OwnedFd> {
            assert_eq!(what, "sleep");
            assert_eq!(who, "conchy-idle");
            assert!(!why.is_empty());
            assert_eq!(mode, "delay");

            let (r, w) = UnixStream::pair().unwrap();
            *self.write_end.lock().unwrap() =
                Some(std::fs::File::from(std::os::unix::io::OwnedFd::from(w)));
            let owned = std::os::unix::io::OwnedFd::from(r);
            Ok(OwnedFd::from(owned))
        }

        fn suspend(&self, interactive: bool) {
            self.suspended.lock().unwrap().push(interactive);
        }

        fn can_suspend_then_hibernate(&self) -> &'static str {
            "yes"
        }

        fn can_hibernate(&self) -> &'static str {
            "yes"
        }

        fn suspend_then_hibernate(&self, interactive: bool) {
            self.suspended.lock().unwrap().push(interactive);
        }

        fn hibernate(&self, interactive: bool) {
            self.suspended.lock().unwrap().push(interactive);
        }

        #[zbus(signal)]
        async fn prepare_for_sleep(
            emitter: &SignalEmitter<'_>,
            before_sleep: bool,
        ) -> zbus::Result<()>;
    }

    #[tokio::test]
    async fn inhibit_suspend_and_prepare_for_sleep_work_over_dbus() {
        let (s1, s2) = UnixStream::pair().unwrap();
        s1.set_nonblocking(true).unwrap();
        s2.set_nonblocking(true).unwrap();
        let ts1 = TokioUnixStream::from_std(s1).unwrap();
        let ts2 = TokioUnixStream::from_std(s2).unwrap();

        let suspended = Arc::new(Mutex::new(Vec::new()));
        let write_end = Arc::new(Mutex::new(None));
        let mock = MockLogin1 {
            suspended: suspended.clone(),
            write_end: write_end.clone(),
        };

        let guid = Guid::generate();
        let (srv_res, cli_res) = tokio::join!(
            zbus::connection::Builder::unix_stream(ts1)
                .server(guid)
                .unwrap()
                .p2p()
                .serve_at(LOGIN1_PATH, mock)
                .unwrap()
                .build(),
            zbus::connection::Builder::unix_stream(ts2).p2p().build(),
        );
        let srv_conn = srv_res.unwrap();
        let cli_conn = cli_res.unwrap();

        let client = Login1Client::from_connection(&cli_conn).await.unwrap();
        let mut sleep_stream = client.subscribe_prepare_for_sleep().await.unwrap();

        let inhibitor = client.inhibit_sleep().await.unwrap();
        let mut peer_end = write_end.lock().unwrap().take().unwrap();
        drop(inhibitor);
        // Closing the returned OwnedFd must close peer's SCM_RIGHTS duplicated fd? Note: in p2p mock
        // the server returned a read end wrapped in OwnedFd; wait for peer_end EOF check via write or clone:
        let _ = peer_end.read(&mut [0u8; 1]);

        let iface_ref = srv_conn
            .object_server()
            .interface::<_, MockLogin1>(LOGIN1_PATH)
            .await
            .unwrap();
        MockLogin1::prepare_for_sleep(iface_ref.signal_emitter(), true)
            .await
            .unwrap();
        assert_eq!(sleep_stream.next_event().await, Some(true));

        MockLogin1::prepare_for_sleep(iface_ref.signal_emitter(), false)
            .await
            .unwrap();
        assert_eq!(sleep_stream.next_event().await, Some(false));

        client.suspend(true).await.unwrap();
        assert_eq!(client.can_suspend_then_hibernate().await.unwrap(), "yes");
        assert_eq!(client.can_hibernate().await.unwrap(), "yes");
        client.suspend_then_hibernate(true).await.unwrap();
        client.hibernate(true).await.unwrap();
        assert_eq!(*suspended.lock().unwrap(), vec![true, true, true]);
    }
}
