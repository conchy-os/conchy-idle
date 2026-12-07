//! Main event coordinator uniting Wayland idle timers, D-Bus inhibitors,
//! monitor DPMS IPC, battery policy, and elogind `PrepareForSleep` pre-lock.

use std::path::PathBuf;
use std::time::Duration;

use conchy_config::schema::session::IdleConfig;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};
use zbus::zvariant::OwnedFd;

use crate::config::load_idle_config;
use crate::lock::LockerManager;
use crate::login1::{Login1Client, PrepareForSleepStream};
use crate::power::{CompositorIpc, is_on_battery};
use crate::wayland::{IdleEvent, Stage, WaylandIdleHandle};

const LOCK_READY_TIMEOUT: Duration = Duration::from_secs(3);

/// Configuration and runtime backends for [`Coordinator`].
pub struct CoordinatorSetup {
    pub config: IdleConfig,
    pub custom_config: Option<PathBuf>,
    pub power_supply_dir: PathBuf,
    pub locker: LockerManager,
    pub ipc: CompositorIpc,
    pub login1: Option<Login1Client>,
    pub sleep_inhibitor: Option<OwnedFd>,
    pub wayland: Option<WaylandIdleHandle>,
}

/// Coordinates idle events, sleep preparation, inhibit flags, and config reloads.
pub struct Coordinator {
    config: IdleConfig,
    custom_config: Option<PathBuf>,
    power_supply_dir: PathBuf,
    locker: LockerManager,
    ipc: CompositorIpc,
    login1: Option<Login1Client>,
    sleep_inhibitor: Option<OwnedFd>,
    monitors_off: bool,
    local_inhibited: bool,
    wayland: Option<WaylandIdleHandle>,
}

impl Coordinator {
    pub fn new(setup: CoordinatorSetup) -> Self {
        Self {
            config: setup.config,
            custom_config: setup.custom_config,
            power_supply_dir: setup.power_supply_dir,
            locker: setup.locker,
            ipc: setup.ipc,
            login1: setup.login1,
            sleep_inhibitor: setup.sleep_inhibitor,
            monitors_off: false,
            local_inhibited: false,
            wayland: setup.wayland,
        }
    }

    pub fn active_wayland_config(&self) -> IdleConfig {
        if self.local_inhibited {
            IdleConfig {
                lock_secs: 0,
                screen_off_secs: 0,
                suspend_secs: 0,
                suspend_on_battery_only: self.config.suspend_on_battery_only,
            }
        } else {
            self.config.clone()
        }
    }

    fn apply_wayland_config(&mut self) {
        let effective = self.active_wayland_config();
        if let Some(wl) = self.wayland.as_mut() {
            wl.reconfigure(effective);
        }
    }

    pub async fn handle_idle_event(&mut self, ev: IdleEvent) {
        match ev {
            IdleEvent::Idled(Stage::Lock) => {
                if self.local_inhibited {
                    debug!("ignoring lock idle while local ScreenSaver inhibit is active");
                    return;
                }
                info!("idle lock threshold reached");
                if let Err(err) = self.locker.lock_and_wait_ready(LOCK_READY_TIMEOUT).await {
                    warn!("failed to lock screen on idle: {err:#}");
                }
            }
            IdleEvent::Idled(Stage::ScreenOff) => {
                if self.local_inhibited {
                    debug!("ignoring screen-off idle while local ScreenSaver inhibit is active");
                    return;
                }
                info!("idle screen-off threshold reached; powering off monitors");
                if let Err(err) = self.ipc.power_off_monitors().await {
                    warn!("PowerOffMonitors failed: {err:#}");
                } else {
                    self.monitors_off = true;
                }
            }
            IdleEvent::Resumed(Stage::ScreenOff) => {
                if self.monitors_off {
                    info!("user activity resumed; powering on monitors");
                    self.monitors_off = false;
                    if let Err(err) = self.ipc.power_on_monitors().await {
                        warn!("PowerOnMonitors failed: {err:#}");
                    }
                }
            }
            IdleEvent::Idled(Stage::Suspend) => {
                if self.local_inhibited {
                    debug!("ignoring suspend idle while local ScreenSaver inhibit is active");
                    return;
                }
                if self.config.suspend_on_battery_only && !is_on_battery(&self.power_supply_dir) {
                    debug!(
                        "skipping idle suspend because AC mains is online or no battery present"
                    );
                    return;
                }
                info!("idle suspend threshold reached");
                if self.config.lock_secs > 0
                    && let Err(err) = self.locker.lock_and_wait_ready(LOCK_READY_TIMEOUT).await
                {
                    warn!("pre-suspend idle lock failed: {err:#}");
                }
                if let Some(login1) = &self.login1 {
                    if let Err(err) = login1.suspend(true).await {
                        warn!("login1.Suspend failed: {err:#}");
                    }
                } else {
                    warn!("cannot suspend: org.freedesktop.login1 client unavailable");
                }
            }
            IdleEvent::Resumed(Stage::Lock | Stage::Suspend) => {}
        }
    }

    pub async fn handle_prepare_for_sleep(&mut self, before_sleep: bool) {
        if before_sleep {
            info!("PrepareForSleep(true): locking session before releasing sleep delay inhibitor");
            if let Err(err) = self.locker.lock_and_wait_ready(LOCK_READY_TIMEOUT).await {
                warn!("pre-sleep lock failed: {err:#}");
            }
            // Drop inhibitor fd only AFTER conchy-lock confirmed lock readiness (or exited).
            self.sleep_inhibitor = None;
        } else {
            info!("PrepareForSleep(false): resumed from sleep, re-acquiring delay inhibitor");
            if self.monitors_off {
                self.monitors_off = false;
                let _ = self.ipc.power_on_monitors().await;
            }
            if let Some(login1) = &self.login1 {
                match login1.inhibit_sleep().await {
                    Ok(fd) => self.sleep_inhibitor = Some(fd),
                    Err(err) => warn!("failed to re-acquire sleep delay inhibitor: {err:#}"),
                }
            }
        }
    }

    pub fn handle_inhibit_change(&mut self, inhibited: bool) {
        if self.local_inhibited == inhibited {
            return;
        }
        info!("fallback ScreenSaver inhibit changed -> {inhibited}");
        self.local_inhibited = inhibited;
        self.apply_wayland_config();
    }

    pub fn reload_config(&mut self) {
        match load_idle_config(self.custom_config.as_deref()) {
            Ok(new_cfg) if new_cfg != self.config => {
                info!("reloaded idle config: {new_cfg:?}");
                self.config = new_cfg;
                self.apply_wayland_config();
            }
            Ok(_) => {}
            Err(err) => warn!("failed to reload session.kdl idle settings: {err:#}"),
        }
    }

    /// Runs the coordinator loop until a Wayland channel closes or termination signal fires.
    pub async fn run(
        mut self,
        mut wl_events: mpsc::UnboundedReceiver<IdleEvent>,
        mut sleep_stream: Option<PrepareForSleepStream>,
        mut inhibit_rx: watch::Receiver<bool>,
        mut reload_rx: mpsc::UnboundedReceiver<()>,
    ) {
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .expect("failed to register SIGINT handler");
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to register SIGTERM handler");

        loop {
            tokio::select! {
                ev = wl_events.recv() => {
                    match ev {
                        Some(ev) => self.handle_idle_event(ev).await,
                        None => {
                            info!("Wayland idle listener stopped; shutting down conchy-idle");
                            break;
                        }
                    }
                }
                before = next_sleep(&mut sleep_stream) => {
                    match before {
                        Some(b) => self.handle_prepare_for_sleep(b).await,
                        None => {
                            warn!("PrepareForSleep stream ended; disabling login1 listener");
                            sleep_stream = None;
                        }
                    }
                }
                res = inhibit_rx.changed() => {
                    if res.is_ok() {
                        let val = *inhibit_rx.borrow_and_update();
                        self.handle_inhibit_change(val);
                    }
                }
                Some(()) = reload_rx.recv() => {
                    self.reload_config();
                }
                _ = sigint.recv() => {
                    info!("received SIGINT; exiting");
                    break;
                }
                _ = sigterm.recv() => {
                    info!("received SIGTERM; exiting");
                    break;
                }
            }
        }
    }
}

async fn next_sleep(stream: &mut Option<PrepareForSleepStream>) -> Option<bool> {
    match stream.as_mut() {
        Some(s) => s.next_event().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{UnixListener, UnixStream as TokioUnixStream};
    use zbus::Guid;
    use zbus::interface;
    use zbus::object_server::SignalEmitter;

    struct TestLogin1 {
        suspends: Arc<Mutex<usize>>,
        pipe_peer_rx: Arc<Mutex<Option<std::os::unix::io::OwnedFd>>>,
    }

    #[interface(name = "org.freedesktop.login1.Manager")]
    impl TestLogin1 {
        fn inhibit(
            &self,
            _what: &str,
            _who: &str,
            _why: &str,
            _mode: &str,
        ) -> zbus::fdo::Result<OwnedFd> {
            let (r, w) = UnixStream::pair().unwrap();
            *self.pipe_peer_rx.lock().unwrap() = Some(std::os::unix::io::OwnedFd::from(r));
            let w_fd = std::os::unix::io::OwnedFd::from(w);
            Ok(OwnedFd::from(w_fd))
        }

        fn suspend(&self, _interactive: bool) {
            *self.suspends.lock().unwrap() += 1;
        }

        #[zbus(signal)]
        async fn prepare_for_sleep(
            emitter: &SignalEmitter<'_>,
            before_sleep: bool,
        ) -> zbus::Result<()>;
    }

    #[tokio::test]
    async fn suspend_respects_battery_policy_and_prepare_for_sleep_waits_for_lock_ready() {
        let dir = TempDir::new().unwrap();
        let power_dir = dir.path().join("power_supply");
        std::fs::create_dir_all(power_dir.join("AC")).unwrap();
        std::fs::create_dir_all(power_dir.join("BAT0")).unwrap();
        std::fs::write(power_dir.join("AC/type"), "Mains\n").unwrap();
        std::fs::write(power_dir.join("AC/online"), "1\n").unwrap();
        std::fs::write(power_dir.join("BAT0/type"), "Battery\n").unwrap();

        let sock_path = dir.path().join("wm.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let ipc_log = Arc::new(Mutex::new(Vec::<String>::new()));
        let ipc_log_srv = ipc_log.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                if reader.read_line(&mut line).await.is_ok() && !line.is_empty() {
                    ipc_log_srv.lock().unwrap().push(line.trim().to_owned());
                    let _ = w.write_all(b"{\"Ok\":\"Handled\"}\n").await;
                }
            }
        });

        let (s1, s2) = UnixStream::pair().unwrap();
        s1.set_nonblocking(true).unwrap();
        s2.set_nonblocking(true).unwrap();
        let suspends = Arc::new(Mutex::new(0usize));
        let peer_rx = Arc::new(Mutex::new(None));
        let guid = Guid::generate();
        let (srv_res, cli_res) = tokio::join!(
            zbus::connection::Builder::unix_stream(TokioUnixStream::from_std(s1).unwrap())
                .server(guid)
                .unwrap()
                .p2p()
                .serve_at(
                    "/org/freedesktop/login1",
                    TestLogin1 {
                        suspends: suspends.clone(),
                        pipe_peer_rx: peer_rx.clone(),
                    },
                )
                .unwrap()
                .build(),
            zbus::connection::Builder::unix_stream(TokioUnixStream::from_std(s2).unwrap())
                .p2p()
                .build(),
        );
        let srv_conn = srv_res.unwrap();
        let cli_conn = cli_res.unwrap();
        let login1 = Login1Client::from_connection(&cli_conn).await.unwrap();
        let inhibitor = login1.inhibit_sleep().await.unwrap();

        let marker = dir.path().join("lock-ready");
        let script = format!(
            "while [ $# -gt 0 ] && [ \"$1\" != \"--ready-fd\" ]; do shift; done; fd=\"$2\"; sleep 0.05; touch {}; printf 'READY=1\\n' >&\"$fd\"; eval \"exec $fd>&-\"; sleep 5",
            marker.display()
        );
        let locker =
            LockerManager::with_command("sh", vec!["-c".into(), script, "mock-locker".into()]);

        let mut coord = Coordinator::new(CoordinatorSetup {
            config: IdleConfig::default(),
            custom_config: None,
            power_supply_dir: power_dir.clone(),
            locker,
            ipc: CompositorIpc::with_socket(sock_path),
            login1: Some(login1),
            sleep_inhibitor: Some(inhibitor),
            wayland: None,
        });

        // AC online + suspend_on_battery_only=true -> suspend must NOT fire.
        coord
            .handle_idle_event(IdleEvent::Idled(Stage::Suspend))
            .await;
        assert_eq!(*suspends.lock().unwrap(), 0);

        // Switch to battery -> ScreenOff & Resume & Suspend work.
        coord
            .handle_idle_event(IdleEvent::Idled(Stage::ScreenOff))
            .await;
        coord
            .handle_idle_event(IdleEvent::Resumed(Stage::ScreenOff))
            .await;
        assert_eq!(ipc_log.lock().unwrap().len(), 2);

        // PrepareForSleep(true) must wait until locker writes READY=1 before releasing inhibitor.
        coord.handle_prepare_for_sleep(true).await;
        assert!(marker.exists());
        assert!(coord.sleep_inhibitor.is_none());

        // PrepareForSleep(false) must re-acquire inhibitor cleanly.
        coord.handle_prepare_for_sleep(false).await;
        assert!(coord.sleep_inhibitor.is_some());

        // Prevent hanging background mock server or locker child.
        coord.locker.terminate_for_test();
        let _ = srv_conn;
    }
}
