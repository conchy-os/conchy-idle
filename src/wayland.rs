//! Wayland `ext-idle-notify-v1` listener running on a dedicated thread.

use std::io::{Read, Write};
use std::os::unix::io::{AsFd, AsRawFd, FromRawFd, OwnedFd};

use anyhow::{Context, Result, anyhow};
use conchy_config::schema::session::IdleConfig;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};

/// Which idle stage crossed a timeout threshold or saw user activity resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Lock,
    ScreenOff,
    Suspend,
}

/// Idle state transitions sent to the async coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleEvent {
    Idled(Stage),
    Resumed(Stage),
}

enum WaylandCommand {
    Configure(IdleConfig),
    Shutdown,
}

/// Handle for pushing updated timeout settings to the Wayland idle listener thread.
pub struct WaylandIdleHandle {
    cmd_tx: std::sync::mpsc::Sender<WaylandCommand>,
    wake_tx: std::fs::File,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WaylandIdleHandle {
    /// Connects to `$WAYLAND_DISPLAY` and starts monitoring `ext-idle-notify-v1`.
    pub fn start(initial: IdleConfig) -> Result<(Self, mpsc::UnboundedReceiver<IdleEvent>)> {
        let conn = Connection::connect_to_env().context("failed to connect to Wayland display")?;
        let mut queue: EventQueue<WaylandState> = conn.new_event_queue();
        let qh = queue.handle();
        let display = conn.display();

        let (wake_rx_fd, wake_tx_fd) = create_pipe()?;
        let wake_tx = std::fs::File::from(wake_tx_fd);

        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();

        let mut state = WaylandState {
            notifier: None,
            seats: Vec::new(),
            notifications: Vec::new(),
            config: initial,
            event_tx,
        };

        let _registry = display.get_registry(&qh, ());
        queue
            .roundtrip(&mut state)
            .context("initial Wayland roundtrip failed")?;

        if state.notifier.is_none() {
            anyhow::bail!("compositor does not advertise ext_idle_notifier_v1");
        }
        if state.seats.is_empty() {
            warn!("no wl_seat bound yet; waiting for seat announcement");
        }

        state.arm_notifications(&qh);
        conn.flush().context("failed to flush Wayland connection")?;

        let thread = std::thread::Builder::new()
            .name("conchy-idle-wl".into())
            .spawn(move || {
                run_wayland_loop(conn, queue, qh, wake_rx_fd, cmd_rx, state);
            })
            .context("failed to spawn Wayland idle thread")?;

        Ok((
            Self {
                cmd_tx,
                wake_tx,
                thread: Some(thread),
            },
            event_rx,
        ))
    }

    /// Reconfigures active idle timers (`0` disables a stage).
    pub fn reconfigure(&mut self, cfg: IdleConfig) {
        let _ = self.cmd_tx.send(WaylandCommand::Configure(cfg));
        let _ = self.wake_tx.write_all(&[1]);
    }
}

impl Drop for WaylandIdleHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(WaylandCommand::Shutdown);
        let _ = self.wake_tx.write_all(&[1]);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

struct WaylandState {
    notifier: Option<ExtIdleNotifierV1>,
    seats: Vec<wl_seat::WlSeat>,
    notifications: Vec<ExtIdleNotificationV1>,
    config: IdleConfig,
    event_tx: mpsc::UnboundedSender<IdleEvent>,
}

impl WaylandState {
    fn arm_notifications(&mut self, qh: &QueueHandle<Self>) {
        for notif in self.notifications.drain(..) {
            notif.destroy();
        }

        let Some(notifier) = self.notifier.as_ref() else {
            return;
        };
        if self.seats.is_empty() {
            return;
        }

        let stages = [
            (Stage::Lock, self.config.lock_secs),
            (Stage::ScreenOff, self.config.screen_off_secs),
            (Stage::Suspend, self.config.suspend_secs),
        ];

        for seat in &self.seats {
            for (stage, secs) in stages {
                if secs == 0 {
                    continue;
                }
                let timeout_ms = u32::try_from(secs.saturating_mul(1000)).unwrap_or(u32::MAX);
                let notif = notifier.get_idle_notification(timeout_ms, seat, qh, stage);
                debug!(
                    "armed ext-idle-notify stage={stage:?} timeout_ms={timeout_ms} seat={}",
                    seat.id()
                );
                self.notifications.push(notif);
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "ext_idle_notifier_v1" => {
                    let notifier =
                        registry.bind::<ExtIdleNotifierV1, _, _>(name, version.min(2), qh, ());
                    state.notifier = Some(notifier);
                    state.arm_notifications(qh);
                }
                "wl_seat" => {
                    let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ());
                    state.seats.push(seat);
                    state.arm_notifications(qh);
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtIdleNotifierV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &ExtIdleNotifierV1,
        _: <ExtIdleNotifierV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtIdleNotificationV1, Stage> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        stage: &Stage,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => {
                let _ = state.event_tx.send(IdleEvent::Idled(*stage));
            }
            ext_idle_notification_v1::Event::Resumed => {
                let _ = state.event_tx.send(IdleEvent::Resumed(*stage));
            }
            _ => {}
        }
    }
}

fn run_wayland_loop(
    conn: Connection,
    mut queue: EventQueue<WaylandState>,
    qh: QueueHandle<WaylandState>,
    wake_rx_fd: OwnedFd,
    cmd_rx: std::sync::mpsc::Receiver<WaylandCommand>,
    mut state: WaylandState,
) {
    let mut wake_file = std::fs::File::from(wake_rx_fd);
    let wake_raw = wake_file.as_raw_fd();

    loop {
        if let Err(err) = queue.dispatch_pending(&mut state) {
            warn!("Wayland dispatch error: {err}");
            break;
        }
        if let Err(err) = conn.flush() {
            warn!("Wayland flush error: {err}");
            break;
        }

        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let wl_raw = guard.connection_fd().as_fd().as_raw_fd();

        let mut pfds = [
            libc::pollfd {
                fd: wl_raw,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_raw,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        // SAFETY: `pfds` is a stack-allocated 2-element `pollfd` array.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            drop(guard);
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            warn!("Wayland poll failed: {err}");
            break;
        }

        if pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            if let Err(err) = guard.read() {
                warn!("Wayland read failed: {err}");
                break;
            }
        } else {
            drop(guard);
        }

        if pfds[1].revents & libc::POLLIN != 0 {
            let mut drain = [0u8; 64];
            while let Ok(n) = wake_file.read(&mut drain) {
                if n == 0 {
                    break;
                }
            }
            let mut shutdown = false;
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    WaylandCommand::Configure(cfg) => {
                        info!(
                            "updating Wayland idle timers: lock={}s screen-off={}s suspend={}s",
                            cfg.lock_secs, cfg.screen_off_secs, cfg.suspend_secs
                        );
                        state.config = cfg;
                        state.arm_notifications(&qh);
                    }
                    WaylandCommand::Shutdown => {
                        shutdown = true;
                        break;
                    }
                }
            }
            if shutdown {
                break;
            }
        }
    }

    for notif in state.notifications.drain(..) {
        notif.destroy();
    }
    let _ = conn.flush();
}

fn create_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` points to a valid 2-element `c_int` buffer.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(anyhow!(std::io::Error::last_os_error())).context("pipe2 failed");
    }
    // SAFETY: `pipe2` returned two open fds.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: `pipe2` returned two open fds.
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}
