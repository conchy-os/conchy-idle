//! `conchy-idle` CLI entry point.

mod agents;
mod config;
mod control;
mod coordinator;
mod lock;
mod login1;
mod modes;
mod power;
mod screensaver;
mod wayland;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use tracing::{info, warn};

use config::{load_idle_config, spawn_config_watcher};
use coordinator::{Coordinator, CoordinatorSetup};
use lock::LockerManager;
use login1::Login1Client;
use power::{CompositorIpc, DEFAULT_POWER_SUPPLY_DIR};
use screensaver::start_fallback_service;
use wayland::WaylandIdleHandle;

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Idle management and pre-sleep locking daemon for Conchy OS"
)]
struct Cli {
    /// Override path to session.kdl.
    #[arg(short, long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// status | profile auto|laptop|desktop | agent start [MINUTES] | agent stop |
    /// agent extend | agent auto on|off | agent lock on|off | agent limit MINUTES |
    /// agent select all|ID... | agent hold TOKEN | agent release TOKEN
    #[arg(value_name = "COMMAND")]
    command: Vec<String>,
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    if !cli.command.is_empty() {
        return match control::client(&cli.command).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("conchy-idle: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    let cfg = match load_idle_config(cli.config.as_deref()) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("conchy-idle: failed to load configuration: {err:#}");
            return ExitCode::FAILURE;
        }
    };

    info!(
        "starting conchy-idle (lock={}s screen-off={}s suspend={}s battery-only={})",
        cfg.lock_secs, cfg.screen_off_secs, cfg.suspend_secs, cfg.suspend_on_battery_only
    );

    let (wayland, wl_events) = match WaylandIdleHandle::start(cfg.clone()) {
        Ok(res) => res,
        Err(err) => {
            eprintln!("conchy-idle: {err:#}");
            return ExitCode::FAILURE;
        }
    };

    let (inhibit_rx, _screensaver_guard) = match start_fallback_service().await {
        Ok(res) => res,
        Err(err) => {
            warn!("failed to start ScreenSaver fallback service: {err:#}");
            let (_tx, rx) = tokio::sync::watch::channel(false);
            (rx, None)
        }
    };

    let (login1, sleep_inhibitor, sleep_stream) = match Login1Client::connect_system().await {
        Ok(client) => {
            let inh = match client.inhibit_sleep().await {
                Ok(fd) => Some(fd),
                Err(err) => {
                    warn!("login1 sleep delay inhibitor unavailable: {err:#}");
                    None
                }
            };
            let stream = match client.subscribe_prepare_for_sleep().await {
                Ok(s) => Some(s),
                Err(err) => {
                    warn!("login1 PrepareForSleep subscription unavailable: {err:#}");
                    None
                }
            };
            (Some(client), inh, stream)
        }
        Err(err) => {
            warn!("system D-Bus / elogind unavailable; running without pre-sleep lock: {err:#}");
            (None, None, None)
        }
    };

    let (_watcher, reload_rx) = match spawn_config_watcher(cli.config.clone()) {
        Ok(w) => w,
        Err(err) => {
            warn!("config hot-reload disabled: {err:#}");
            let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
            return run_without_watcher(
                Coordinator::new(CoordinatorSetup {
                    config: cfg,
                    custom_config: cli.config,
                    power_supply_dir: PathBuf::from(DEFAULT_POWER_SUPPLY_DIR),
                    locker: LockerManager::new(),
                    ipc: CompositorIpc::from_env(),
                    login1,
                    sleep_inhibitor,
                    wayland: Some(wayland),
                }),
                wl_events,
                sleep_stream,
                inhibit_rx,
                rx,
            )
            .await;
        }
    };

    Coordinator::new(CoordinatorSetup {
        config: cfg,
        custom_config: cli.config,
        power_supply_dir: PathBuf::from(DEFAULT_POWER_SUPPLY_DIR),
        locker: LockerManager::new(),
        ipc: CompositorIpc::from_env(),
        login1,
        sleep_inhibitor,
        wayland: Some(wayland),
    })
    .run(wl_events, sleep_stream, inhibit_rx, reload_rx)
    .await;

    ExitCode::SUCCESS
}

async fn run_without_watcher(
    coord: Coordinator,
    wl_events: tokio::sync::mpsc::UnboundedReceiver<wayland::IdleEvent>,
    sleep_stream: Option<login1::PrepareForSleepStream>,
    inhibit_rx: tokio::sync::watch::Receiver<bool>,
    reload_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
) -> ExitCode {
    coord
        .run(wl_events, sleep_stream, inhibit_rx, reload_rx)
        .await;
    ExitCode::SUCCESS
}
