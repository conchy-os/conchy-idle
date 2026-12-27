//! Main event coordinator uniting Wayland idle timers, D-Bus inhibitors,
//! monitor DPMS IPC, battery policy, and elogind `PrepareForSleep` pre-lock.

use crate::control;
use crate::modes::{self, Hardware, Modes, now};
use std::path::{Path, PathBuf};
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
    suspend_to_hibernate_at: Option<u64>,
    rtcwake_program: String,
    modes: Modes,
    lid_inhibitor: Option<OwnedFd>,
    preparing: bool,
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
            suspend_to_hibernate_at: None,
            rtcwake_program: "rtcwake".to_string(),
            modes: Modes::default(),
            lid_inhibitor: None,
            preparing: false,
        }
    }

    #[cfg(test)]
    pub fn set_rtcwake_program_for_test(&mut self, program: impl Into<String>) {
        self.rtcwake_program = program.into();
    }

    fn arm_rtcwake(&self, delay_secs: u64) -> bool {
        match std::process::Command::new(&self.rtcwake_program)
            .args(["-m", "no", "-s", &delay_secs.to_string()])
            .status()
        {
            Ok(s) if s.success() => true,
            Ok(s) => {
                warn!("rtcwake fallback arm exited with {s}");
                false
            }
            Err(err) => {
                warn!("failed to launch {}: {err:#}", self.rtcwake_program);
                false
            }
        }
    }

    fn disarm_rtcwake(&self) {
        let _ = std::process::Command::new(&self.rtcwake_program)
            .args(["-m", "disable"])
            .status();
    }

    pub fn active_wayland_config(&self) -> IdleConfig {
        if self.local_inhibited {
            IdleConfig {
                lock_secs: 0,
                screen_off_secs: 0,
                suspend_secs: 0,
                suspend_on_battery_only: self.config.suspend_on_battery_only,
                hibernate_delay_secs: self.config.hibernate_delay_secs,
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
                if self.modes.prevent_lock() {
                    self.modes.lock_due = true;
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
                if self.modes.guard.active() {
                    self.modes.sleep_due = true;
                    return;
                }
                if self.config.suspend_on_battery_only
                    && !self.modes.desktop()
                    && !is_on_battery(&self.power_supply_dir)
                {
                    debug!(
                        "skipping idle suspend because AC mains is online or no battery present"
                    );
                    return;
                }
                info!("idle suspend threshold reached");
                self.sleep().await;
            }
            IdleEvent::Resumed(Stage::Lock) => self.modes.lock_due = false,
            IdleEvent::Resumed(Stage::Suspend) => self.modes.sleep_due = false,
        }
    }

    async fn sleep(&mut self) {
        if self.preparing {
            return;
        }
        self.modes.sleep_due = false;
        self.modes.lock_due = false;
        if self.config.lock_secs > 0
            && let Err(err) = self.locker.lock_and_wait_ready(LOCK_READY_TIMEOUT).await
        {
            warn!("pre-suspend idle lock failed: {err:#}");
        }
        if let Some(login1) = &self.login1 {
            let delay = self.config.hibernate_delay_secs;
            if delay > 0 {
                match login1.can_suspend_then_hibernate().await.as_deref() {
                    Ok("yes") => {
                        info!("requesting elogind SuspendThenHibernate");
                        if let Err(err) = login1.suspend_then_hibernate(true).await {
                            warn!("login1.SuspendThenHibernate failed: {err:#}");
                        }
                        return;
                    }
                    other => {
                        let can_hib = matches!(login1.can_hibernate().await.as_deref(), Ok("yes"));
                        if can_hib && self.arm_rtcwake(delay) {
                            info!(
                                "elogind SuspendThenHibernate unavailable ({other:?}); armed rtcwake fallback for {delay}s"
                            );
                            self.suspend_to_hibernate_at = Some(now().saturating_add(delay));
                        }
                    }
                }
            }
            if let Err(err) = login1.suspend(true).await {
                warn!("login1.Suspend failed: {err:#}");
                self.suspend_to_hibernate_at = None;
                self.disarm_rtcwake();
            }
        } else {
            warn!("cannot suspend: org.freedesktop.login1 client unavailable");
        }
    }

    pub async fn handle_prepare_for_sleep(&mut self, before_sleep: bool) {
        self.preparing = before_sleep;
        if before_sleep {
            self.modes.lock_due = false;
            self.modes.sleep_due = false;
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
            if let Some(deadline) = self.suspend_to_hibernate_at.take() {
                self.disarm_rtcwake();
                if now() >= deadline {
                    info!("rtcwake hibernate deadline reached; requesting Hibernate");
                    if let Some(login1) = &self.login1
                        && let Err(err) = login1.hibernate(true).await
                    {
                        warn!("login1.Hibernate failed after rtcwake: {err:#}");
                    }
                    return;
                }
                info!("resumed before hibernate delay elapsed; pending hibernate cancelled");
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
        self.modes.lock_due = false;
        self.modes.sleep_due = false;
        self.apply_wayland_config();
    }

    pub fn reload_config(&mut self) {
        match load_idle_config(self.custom_config.as_deref()) {
            Ok(new_cfg) if new_cfg != self.config => {
                info!("reloaded idle config: {new_cfg:?}");
                self.modes.lock_due = false;
                self.modes.sleep_due = false;
                self.config = new_cfg;
                self.apply_wayland_config();
            }
            Ok(_) => {}
            Err(err) => warn!("failed to reload session.kdl idle settings: {err:#}"),
        }
    }

    async fn hardware(&mut self) {
        let mut hw = Hardware::detect(
            &self.power_supply_dir,
            Path::new("/sys/class/drm"),
            Path::new("/proc/acpi/button/lid"),
        );
        if hw.closed.is_none()
            && let Some(client) = &self.login1
        {
            hw.closed = client.lid_closed().await;
        }
        let was_desktop = self.modes.desktop();
        self.modes.hw = hw;
        if was_desktop != self.modes.desktop() {
            info!("desktop mode: {}", self.modes.desktop());
        }
        if hw.closed.is_none() {
            self.lid_inhibitor = None;
        } else if self.lid_inhibitor.is_none()
            && let Some(client) = &self.login1
        {
            match client.inhibit_lid().await {
                Ok(fd) => self.lid_inhibitor = Some(fd),
                Err(err) => warn!("lid inhibitor unavailable: {err:#}"),
            }
        }
        self.modes.lid_managed = self.lid_inhibitor.is_some();
    }

    async fn policy_tick(&mut self, time: u64) {
        if self.preparing {
            return;
        }
        self.hardware().await;
        let ended = self.modes.expire(time);
        if ended {
            notify("Agent Mode ended", "Time limit or critical battery");
        }
        if let Some(deadline) = self.modes.guard.deadline
            && deadline <= time + 600
            && !self.modes.guard.warned
        {
            self.modes.guard.warned = true;
            notify("Agent Mode", "10 minutes left · Open ;power to extend");
        }
        if self.modes.hw.critical
            && ended
            && let Some(client) = &self.login1
        {
            if let Err(e) = self.locker.lock_and_wait_ready(LOCK_READY_TIMEOUT).await {
                warn!("critical battery pre-lock: {e:#}");
            }
            if let Err(e) = client.hibernate(false).await {
                warn!("critical battery hibernate: {e:#}");
                if let Err(e) = client.suspend(false).await {
                    warn!("critical battery suspend: {e:#}");
                }
            }
            return;
        }
        if self.modes.lid_due(time) {
            info!("lid closed without a protected workload or desktop");
            self.sleep().await;
            return;
        }
        // Wayland emits a single Idled event at each threshold. Replay overdue
        // actions only if no matching Resumed event has since arrived.
        if self.modes.lock_due && !self.modes.prevent_lock() {
            self.modes.lock_due = false;
            self.handle_idle_event(IdleEvent::Idled(Stage::Lock)).await;
        }
        if self.modes.sleep_due && !self.modes.guard.active() {
            self.modes.sleep_due = false;
            self.handle_idle_event(IdleEvent::Idled(Stage::Suspend))
                .await;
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

        self.modes = Modes::load();
        self.hardware().await;
        let (desktop, current) = watch::channel(self.modes.desktop());
        let mut requests = match control::listen(current).await {
            Ok(rx) => rx,
            Err(e) => {
                warn!("mode controls unavailable: {e:#}");
                mpsc::channel(1).1
            }
        };
        let (monitor, mut samples) = modes::watch_agents();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            desktop.send_if_modified(|previous| {
                let mode = self.modes.desktop();
                let changed = *previous != mode;
                *previous = mode;
                changed
            });
            let enabled = self.modes.monitor(now());
            monitor.send_if_modified(|old| {
                let changed = *old != enabled;
                *old = enabled;
                changed
            });
            tokio::select! {
                _ = tick.tick() => self.policy_tick(now()).await,
                Some(req) = requests.recv() => {
                    let time = now();
                    let active = self.modes.guard.active();
                    let result = self.modes.command(&req.command, time).unwrap_or_else(|err| serde_json::json!({"error":err.to_string()}));
                    if active != self.modes.guard.active() { agent_notice(&self.modes); }
                    let _ = req.reply.send(result);
                }
                Ok(()) = samples.changed() => {
                    let active = self.modes.guard.active();
                    self.modes.sample(now(), samples.borrow_and_update().clone());
                    if active != self.modes.guard.active() { agent_notice(&self.modes); }
                }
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
                inhibited = next_inhibit(&mut inhibit_rx) => {
                    self.handle_inhibit_change(inhibited);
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

fn notify(title: &'static str, text: &'static str) {
    tokio::task::spawn_blocking(move || {
        let _ = std::process::Command::new("notify-send")
            .args(["-a", "Conchy", title, text])
            .status();
    });
}

fn agent_notice(modes: &Modes) {
    if modes.guard.active() {
        notify(
            "Agent Mode",
            if modes.prevent_lock() {
                "Automatic lock and sleep paused"
            } else {
                "Automatic sleep paused"
            },
        );
    } else {
        notify("Agent Mode", "Normal power policy restored");
    }
}

// The compositor normally owns ScreenSaver. A closed fallback channel
// must never make the coordinator's select loop continuously ready.
async fn next_inhibit(rx: &mut watch::Receiver<bool>) -> bool {
    if rx.changed().await.is_err() {
        return std::future::pending().await;
    }
    *rx.borrow_and_update()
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

    #[tokio::test]
    async fn closed_inhibitor_does_not_spin() {
        let (tx, mut rx) = watch::channel(false);
        tx.send(true).unwrap();
        drop(tx);
        assert!(next_inhibit(&mut rx).await);
        assert!(futures_util::poll!(Box::pin(next_inhibit(&mut rx))).is_pending());
    }

    struct TestLogin1 {
        suspends: Arc<Mutex<usize>>,
        suspends_then_hibernate: Arc<Mutex<usize>>,
        hibernates: Arc<Mutex<usize>>,
        can_sth: &'static str,
        can_hib: &'static str,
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

        fn can_suspend_then_hibernate(&self) -> &'static str {
            self.can_sth
        }

        fn can_hibernate(&self) -> &'static str {
            self.can_hib
        }

        fn suspend_then_hibernate(&self, _interactive: bool) {
            *self.suspends_then_hibernate.lock().unwrap() += 1;
        }

        fn hibernate(&self, _interactive: bool) {
            *self.hibernates.lock().unwrap() += 1;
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
        let suspends_then_hibernate = Arc::new(Mutex::new(0usize));
        let hibernates = Arc::new(Mutex::new(0usize));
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
                        suspends_then_hibernate: suspends_then_hibernate.clone(),
                        hibernates: hibernates.clone(),
                        can_sth: "yes",
                        can_hib: "yes",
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
            "while [ $# -gt 0 ] && [ \"$1\" != \"--ready-fd\" ]; do shift; done; fd=\"$2\"; sleep 0.05; touch {}; printf 'READY=1\\n' > \"/proc/self/fd/$fd\"; sleep 5",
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

        // Even with a dock, Agent Mode suppresses auto lock/sleep but not DPMS.
        coord.modes.hw.ac = true;
        coord.modes.hw.external = 1;
        coord.modes.guard.start(0, 60);
        coord.handle_idle_event(IdleEvent::Idled(Stage::Lock)).await;
        coord
            .handle_idle_event(IdleEvent::Idled(Stage::Suspend))
            .await;
        assert!(coord.modes.sleep_due && coord.modes.lock_due);
        assert!(!marker.exists());
        assert_eq!(*suspends_then_hibernate.lock().unwrap(), 0);
        coord
            .handle_idle_event(IdleEvent::Idled(Stage::ScreenOff))
            .await;
        coord
            .handle_idle_event(IdleEvent::Resumed(Stage::ScreenOff))
            .await;
        assert_eq!(ipc_log.lock().unwrap().len(), 2);

        coord
            .handle_idle_event(IdleEvent::Resumed(Stage::Lock))
            .await;
        coord
            .handle_idle_event(IdleEvent::Resumed(Stage::Suspend))
            .await;
        assert!(!coord.modes.sleep_due && !coord.modes.lock_due);

        // PrepareForSleep(true) must wait until locker writes READY=1 before releasing inhibitor.
        coord.handle_prepare_for_sleep(true).await;
        assert!(marker.exists());
        assert!(coord.sleep_inhibitor.is_none());

        // PrepareForSleep(false) must re-acquire inhibitor cleanly.
        coord.handle_prepare_for_sleep(false).await;
        assert!(coord.sleep_inhibitor.is_some());

        coord.modes.guard.stop();
        coord
            .handle_idle_event(IdleEvent::Idled(Stage::Suspend))
            .await;
        assert_eq!(*suspends_then_hibernate.lock().unwrap(), 1);

        // Prevent hanging background mock server or locker child.
        coord.locker.terminate_for_test();
        let _ = srv_conn;
    }

    #[tokio::test]
    async fn rtcwake_fallback_transitions_to_hibernate_after_delay() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let power_dir = dir.path().join("power_supply");
        std::fs::create_dir_all(&power_dir).unwrap();
        let sock_path = dir.path().join("wm.sock");

        let rtc_log = dir.path().join("rtcwake.log");
        let rtc_script = dir.path().join("fake-rtcwake");
        std::fs::write(
            &rtc_script,
            format!("#!/bin/sh\necho \"$*\" >> {}\n", rtc_log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&rtc_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (s1, s2) = UnixStream::pair().unwrap();
        s1.set_nonblocking(true).unwrap();
        s2.set_nonblocking(true).unwrap();
        let suspends = Arc::new(Mutex::new(0usize));
        let sth = Arc::new(Mutex::new(0usize));
        let hibs = Arc::new(Mutex::new(0usize));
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
                        suspends_then_hibernate: sth.clone(),
                        hibernates: hibs.clone(),
                        can_sth: "na",
                        can_hib: "yes",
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

        let cfg = IdleConfig {
            lock_secs: 0,
            suspend_on_battery_only: false,
            hibernate_delay_secs: 1,
            ..IdleConfig::default()
        };

        let mut coord = Coordinator::new(CoordinatorSetup {
            config: cfg,
            custom_config: None,
            power_supply_dir: power_dir,
            locker: LockerManager::with_command("true", vec![]),
            ipc: CompositorIpc::with_socket(sock_path),
            login1: Some(login1),
            sleep_inhibitor: None,
            wayland: None,
        });
        coord.set_rtcwake_program_for_test(rtc_script.to_str().unwrap());

        coord
            .handle_idle_event(IdleEvent::Idled(Stage::Suspend))
            .await;
        assert_eq!(*suspends.lock().unwrap(), 1);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        coord.handle_prepare_for_sleep(false).await;
        assert_eq!(*hibs.lock().unwrap(), 1);
        let rtc_txt = std::fs::read_to_string(&rtc_log).unwrap();
        assert!(rtc_txt.contains("-m no -s 1"));
        assert!(rtc_txt.contains("-m disable"));
        let _ = srv_conn;
    }
}
