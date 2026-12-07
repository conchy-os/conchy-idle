//! Compositor monitor DPMS control (`conchy-wm` IPC) and power-source detection.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

const SOCKET_ENV: &str = "CONCHY_SOCKET";
pub const DEFAULT_POWER_SUPPLY_DIR: &str = "/sys/class/power_supply";

/// Client for sending monitor power actions to `conchy-wm`.
#[derive(Debug, Clone, Default)]
pub struct CompositorIpc {
    socket_override: Option<PathBuf>,
}

impl CompositorIpc {
    pub fn from_env() -> Self {
        Self {
            socket_override: None,
        }
    }

    #[cfg(test)]
    pub fn with_socket(path: PathBuf) -> Self {
        Self {
            socket_override: Some(path),
        }
    }

    fn resolve_socket(&self) -> Result<PathBuf> {
        if let Some(path) = &self.socket_override {
            return Ok(path.clone());
        }
        let val = std::env::var(SOCKET_ENV)
            .with_context(|| format!("{SOCKET_ENV} environment variable is not set"))?;
        if val.is_empty() {
            anyhow::bail!("{SOCKET_ENV} environment variable is empty");
        }
        Ok(PathBuf::from(val))
    }

    /// Powers off all outputs managed by `conchy-wm`.
    pub async fn power_off_monitors(&self) -> Result<()> {
        self.send_action("PowerOffMonitors").await
    }

    /// Powers on all outputs managed by `conchy-wm`.
    pub async fn power_on_monitors(&self) -> Result<()> {
        self.send_action("PowerOnMonitors").await
    }

    async fn send_action(&self, action_name: &str) -> Result<()> {
        let socket_path = self.resolve_socket()?;
        let stream = UnixStream::connect(&socket_path).await.with_context(|| {
            format!(
                "failed to connect to compositor socket {}",
                socket_path.display()
            )
        })?;
        let (reader_half, mut writer_half) = stream.into_split();

        let payload = format!("{}\n", json!({ "Action": { action_name: {} } }));
        writer_half
            .write_all(payload.as_bytes())
            .await
            .context("failed to write action to compositor IPC socket")?;
        writer_half.flush().await.ok();

        let mut reader = BufReader::new(reader_half);
        let mut reply = String::new();
        reader
            .read_line(&mut reply)
            .await
            .context("failed to read compositor IPC reply")?;
        let reply = reply.trim();
        let parsed: serde_json::Value = serde_json::from_str(reply)
            .with_context(|| format!("invalid JSON reply from compositor: {reply:?}"))?;
        if let Some(err) = parsed.get("Err") {
            return Err(anyhow!("compositor rejected {action_name}: {err}"));
        }
        Ok(())
    }
}

/// Checks whether a battery device exists and no AC mains supply reports `online == 1`.
///
/// Systems with no `Battery` device under `/sys/class/power_supply` (desktops and VMs)
/// return `false` so `suspend-on-battery-only true` does not suspend AC-only systems.
pub fn is_on_battery(power_supply_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(power_supply_dir) else {
        return false;
    };

    let mut has_battery = false;
    let mut mains_online = false;

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = std::fs::read_to_string(path.join("type")) else {
            continue;
        };
        match kind.trim() {
            "Mains" => {
                if let Ok(online) = std::fs::read_to_string(path.join("online"))
                    && online.trim() == "1"
                {
                    mains_online = true;
                }
            }
            "Battery" => {
                has_battery = true;
            }
            _ => {}
        }
    }

    has_battery && !mains_online
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::net::UnixListener;

    #[test]
    fn battery_detection_handles_desktop_ac_and_battery_states() {
        let empty = TempDir::new().unwrap();
        assert!(!is_on_battery(empty.path()));

        let ac_only = TempDir::new().unwrap();
        std::fs::create_dir(ac_only.path().join("AC")).unwrap();
        std::fs::write(ac_only.path().join("AC/type"), "Mains\n").unwrap();
        std::fs::write(ac_only.path().join("AC/online"), "1\n").unwrap();
        assert!(!is_on_battery(ac_only.path()));

        let laptop_ac = TempDir::new().unwrap();
        std::fs::create_dir(laptop_ac.path().join("AC")).unwrap();
        std::fs::write(laptop_ac.path().join("AC/type"), "Mains\n").unwrap();
        std::fs::write(laptop_ac.path().join("AC/online"), "1\n").unwrap();
        std::fs::create_dir(laptop_ac.path().join("BAT0")).unwrap();
        std::fs::write(laptop_ac.path().join("BAT0/type"), "Battery\n").unwrap();
        assert!(!is_on_battery(laptop_ac.path()));

        std::fs::write(laptop_ac.path().join("AC/online"), "0\n").unwrap();
        assert!(is_on_battery(laptop_ac.path()));
    }

    #[tokio::test]
    async fn compositor_ipc_sends_power_off_and_on_actions() {
        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("conchy.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                seen.push(line.trim().to_string());
                w.write_all(b"{\"Ok\":\"Handled\"}\n").await.unwrap();
            }
            seen
        });

        let ipc = CompositorIpc::with_socket(sock_path);
        ipc.power_off_monitors().await.unwrap();
        ipc.power_on_monitors().await.unwrap();

        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].contains("\"PowerOffMonitors\""));
        assert!(seen[1].contains("\"PowerOnMonitors\""));
    }
}
