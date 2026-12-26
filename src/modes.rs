//! Policies independent of Wayland. Time is in seconds since boot including sleep.
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::agents::{Agent, Guard, Tracker, valid_id};
use crate::config::user_session_config_path;

pub fn now() -> u64 {
    let mut time = std::mem::MaybeUninit::uninit();
    // SAFETY: clock_gettime initializes the timespec on success.
    unsafe {
        assert_eq!(
            libc::clock_gettime(libc::CLOCK_BOOTTIME, time.as_mut_ptr()),
            0
        );
        time.assume_init().tv_sec as u64
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Profile {
    #[default]
    Auto,
    Laptop,
    Desktop,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Preferences {
    profile: Profile,
    auto: bool,
    allow_lock: bool,
    minutes: u64,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            profile: Profile::Auto,
            auto: false,
            allow_lock: false,
            minutes: 240,
        }
    }
}

fn settings_path() -> Result<PathBuf> {
    Ok(user_session_config_path()
        .context("no configuration directory")?
        .with_file_name("power-modes.json"))
}

fn read(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hardware {
    pub ac: bool,
    pub external: usize,
    pub closed: Option<bool>,
    pub critical: bool,
}

impl Hardware {
    pub fn detect(power: &Path, drm: &Path, lid: &Path) -> Self {
        let mut hw = Self::default();
        for entry in fs::read_dir(power).into_iter().flatten().flatten() {
            let path = entry.path();
            match read(path.join("type")).as_str() {
                "Mains" => hw.ac |= read(path.join("online")) == "1",
                "Battery" => {
                    hw.critical |= read(path.join("status")) == "Discharging"
                        && (read(path.join("capacity_level")) == "Critical"
                            || read(path.join("capacity"))
                                .parse::<u8>()
                                .is_ok_and(|v| v <= 5))
                }
                _ => {}
            }
        }
        // Physical connection survives DPMS. Do not treat the panel as an external output.
        for entry in fs::read_dir(drm).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some((_, kind)) = name.to_str().and_then(|n| n.split_once('-')) else {
                continue;
            };
            if ["eDP-", "DSI-", "LVDS-", "Writeback-", "Virtual-"]
                .iter()
                .any(|k| kind.starts_with(k))
            {
                continue;
            }
            if read(entry.path().join("status")) == "connected" {
                hw.external += 1;
            }
        }
        for entry in fs::read_dir(lid).into_iter().flatten().flatten() {
            match read(entry.path().join("state")).split_whitespace().last() {
                Some("closed") => {
                    hw.closed = Some(true);
                    break;
                }
                Some("open") => hw.closed = Some(false),
                _ => {}
            }
        }
        hw
    }
}

#[derive(Default)]
pub struct Modes {
    prefs: Preferences,
    pub hw: Hardware,
    pub guard: Guard,
    pub lid_managed: bool,
    lid_since: Option<u64>,
    lid_handled: bool,
    pub lock_due: bool,
    pub sleep_due: bool,
    pub inspect_until: u64,
}

impl Modes {
    pub fn load() -> Self {
        let mut modes = Self::default();
        if let Ok(path) = settings_path()
            && path.exists()
        {
            match serde_json::from_str::<Preferences>(&read(path)) {
                Ok(prefs) if (1..=1440).contains(&prefs.minutes) => modes.prefs = prefs,
                _ => tracing::warn!("invalid power mode preferences, using defaults"),
            }
        }
        modes
    }
    pub fn desktop(&self) -> bool {
        self.hw.external > 0
            && match self.prefs.profile {
                Profile::Auto => self.hw.ac,
                Profile::Laptop => false,
                Profile::Desktop => true,
            }
    }
    pub fn prevent_lock(&self) -> bool {
        self.guard.active() && !self.prefs.allow_lock
    }
    pub fn monitor(&self, time: u64) -> bool {
        self.prefs.auto || self.guard.active() || self.inspect_until > time
    }
    pub fn sample(&mut self, time: u64, sample: Option<Vec<Agent>>) {
        self.guard.sample(
            time,
            sample,
            self.prefs.auto && !self.hw.critical,
            self.prefs.minutes,
        );
    }
    pub fn expire(&mut self, time: u64) -> bool {
        if self
            .guard
            .deadline
            .is_some_and(|end| time >= end || self.hw.critical)
        {
            self.guard.stop();
            return true;
        }
        false
    }
    pub fn lid_due(&mut self, time: u64) -> bool {
        if !self.lid_managed
            || self.hw.closed != Some(true)
            || self.desktop()
            || self.guard.active()
        {
            self.lid_since = None;
            self.lid_handled = false;
            return false;
        }
        let since = *self.lid_since.get_or_insert(time);
        if !self.lid_handled && time.saturating_sub(since) >= 7 {
            self.lid_handled = true;
            return true;
        }
        false
    }
    pub fn status(&self, time: u64) -> Value {
        json!({
            "profile":self.prefs.profile, "desktop":self.desktop(), "external":self.hw.external,
            "ac":self.hw.ac, "closed":self.hw.closed, "lid_managed":self.lid_managed,
            "auto":self.prefs.auto, "allow_lock":self.prefs.allow_lock,
            "minutes":self.prefs.minutes, "remaining":self.guard.deadline.unwrap_or(0).saturating_sub(time),
            "phase":self.guard.phase(), "selected":self.guard.selected, "agents":self.guard.agents,
            "connected":self.guard.connected, "holds":self.guard.holds
        })
    }

    pub fn command(&mut self, command: &str, time: u64) -> Result<Value> {
        self.inspect_until = time + 8;
        let mut prefs = self.prefs.clone();
        let args: Vec<_> = command.split_whitespace().collect();
        let mut save = true;
        match args.as_slice() {
            ["profile", value] => {
                prefs.profile = match *value {
                    "auto" => Profile::Auto,
                    "desktop" => Profile::Desktop,
                    "laptop" => Profile::Laptop,
                    _ => bail!("expected auto, desktop or laptop"),
                }
            }
            ["agent", "auto", val @ ("on" | "off")] => prefs.auto = *val == "on",
            ["agent", "lock", val @ ("on" | "off")] => prefs.allow_lock = *val == "on",
            ["agent", "limit", value] => prefs.minutes = minutes(value)?,
            args => {
                save = false;
                match args {
                    ["status"] => {}
                    ["agent", "start"] | ["agent", "start", _] => {
                        ensure!(!self.guard.active(), "Agent Mode already running");
                        ensure!(!self.hw.critical, "battery critical");
                        let limit = args
                            .get(2)
                            .map(|s| minutes(s))
                            .transpose()?
                            .unwrap_or(prefs.minutes);
                        self.guard.start(time, limit);
                    }
                    ["agent", "stop"] => {
                        if self.guard.active() {
                            self.guard.stop();
                        }
                    }
                    ["agent", "extend"] => {
                        let end = self
                            .guard
                            .deadline
                            .as_mut()
                            .context("Agent Mode inactive")?;
                        ensure!(
                            *end > time && *end + 3600 <= time + 86400,
                            "invalid deadline"
                        );
                        *end += 3600;
                        self.guard.warned = false;
                    }
                    ["agent", "select", "all"] => self.guard.selected.clear(),
                    ["agent", "select", ids @ ..] if !ids.is_empty() => {
                        ensure!(
                            ids.iter().all(|id| valid_id(id) && *id != "all"),
                            "invalid pane identifier"
                        );
                        self.guard.selected = ids.iter().map(|s| s.to_string()).collect();
                    }
                    ["agent", action @ ("hold" | "release"), id] if valid_id(id) => {
                        ensure!(self.guard.active(), "Agent Mode inactive");
                        if *action == "hold" {
                            self.guard.hold(id);
                        } else {
                            self.guard.holds.remove(*id);
                        }
                    }
                    _ => bail!("unknown power mode command"),
                }
            }
        }
        if save {
            let path = settings_path()?;
            fs::create_dir_all(path.parent().unwrap())?;
            let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
            fs::write(&tmp, serde_json::to_vec_pretty(&prefs)?)?;
            fs::rename(tmp, path)?;
            self.prefs = prefs;
        }
        Ok(self.status(time))
    }
}

fn minutes(value: &str) -> Result<u64> {
    let minutes = value.parse::<u64>()?;
    ensure!((1..=1440).contains(&minutes), "expected 1 to 1440 minutes");
    Ok(minutes)
}

/// Keep potentially slow socket and procfs reads out of the sleep coordinator.
pub fn watch_agents() -> (watch::Sender<bool>, watch::Receiver<Option<Vec<Agent>>>) {
    let (enable, mut enabled) = watch::channel(false);
    let (send, receive) = watch::channel(None);
    let path = std::env::var_os("HERDR_SOCKET_PATH")
        .map(PathBuf::from)
        .or_else(|| {
            user_session_config_path()?
                .parent()?
                .parent()
                .map(|p| p.join("herdr/herdr.sock"))
        });
    tokio::spawn(async move {
        let mut tracker = Tracker::default();
        while enabled.wait_for(|v| *v).await.is_ok() {
            let socket = path.clone();
            let Ok((next, snapshot)) = tokio::task::spawn_blocking(move || {
                let snapshot = socket.as_deref().and_then(|p| tracker.sample(p).ok());
                (tracker, snapshot)
            })
            .await
            else {
                break;
            };
            tracker = next;
            if send.send(snapshot).is_err() {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(3)) => (),
                _ = enabled.changed() => (),
            }
        }
    });
    (enable, receive)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profile_matrix_and_safety_fallback() {
        let mut m = Modes::default();
        for ac in [true, false] {
            for external in 0..=2 {
                m.hw = Hardware {
                    ac,
                    external,
                    ..Default::default()
                };
                m.prefs.profile = Profile::Auto;
                assert_eq!(m.desktop(), ac && external > 0);
                m.prefs.profile = Profile::Laptop;
                assert!(!m.desktop());
                m.prefs.profile = Profile::Desktop;
                assert_eq!(m.desktop(), external > 0);
            }
        }
    }

    #[test]
    fn disconnect_grace_is_cancelled_by_redock_and_agent_guard() {
        let mut m = Modes {
            lid_managed: true,
            hw: Hardware {
                ac: true,
                external: 1,
                closed: Some(true),
                critical: false,
            },
            ..Default::default()
        };
        assert!(!m.lid_due(0));
        m.hw.ac = false;
        assert!(!m.lid_due(1));
        assert!(!m.lid_due(7));
        m.hw.ac = true;
        assert!(!m.lid_due(8));
        m.hw.external = 0;
        m.command("agent start 1", 9).unwrap();
        assert!(!m.lid_due(68));
        assert!(m.expire(69));
        assert!(!m.lid_due(69));
        assert!(m.lid_due(76));
        assert!(!m.lid_due(77));
        m.hw.closed = Some(false);
        assert!(!m.lid_due(78));
    }

    #[test]
    fn timeout_is_absolute_and_critical_battery_wins() {
        let mut m = Modes::default();
        m.prefs.auto = true;
        let sample = || {
            Some(vec![Agent {
                name: "codex".into(),
                id: "p1".into(),
                state: "working".into(),
            }])
        };
        m.sample(0, sample());
        assert!(m.prevent_lock());
        m.command("agent hold build", 1).unwrap();
        assert!(!m.expire(14399));
        assert!(m.expire(14400));
        m.sample(14401, sample());
        assert!(!m.guard.active());
        m.command("agent start 15", 14402).unwrap();
        m.command("agent extend", 14403).unwrap();
        assert_eq!(m.guard.deadline, Some(18902));
        m.hw.critical = true;
        assert!(m.expire(14404));
        assert!(m.command("agent start", 14405).is_err());
    }

    #[test]
    fn manual_start_waits_for_work_and_checks_arguments() {
        let mut m = Modes::default();
        assert!(m.command("agent start 0", 0).is_err());
        assert!(m.command("agent limit 1441", 0).is_err());
        assert!(m.command("agent select ../bad", 0).is_err());
        m.command("agent select w1:p2 w1:p3", 0).unwrap();
        m.command("agent start", 1).unwrap();
        m.sample(2, Some(vec![]));
        m.sample(180, Some(vec![]));
        assert_eq!(m.status(180)["phase"], "ready");
        assert_eq!(m.guard.selected.len(), 2);
        m.command("agent select all", 181).unwrap();
        assert!(m.guard.selected.is_empty());
    }
    #[test]
    fn detect_physical_displays_even_when_powered_down() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (file, value) in [
            ("power/ac/type", "Mains"),
            ("power/ac/online", "1"),
            ("power/bat/type", "Battery"),
            ("power/bat/status", "Discharging"),
            ("power/bat/capacity", "5"),
            ("drm/card0-eDP-1/status", "connected"),
            ("drm/card0-DP-1/status", "connected"),
            ("drm/card0-DP-1/dpms", "Off"),
            ("drm/card0-HDMI-A-1/status", "disconnected"),
            ("lid/LID0/state", "state: closed"),
        ] {
            let p = root.join(file);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, value).unwrap();
        }
        let hw = Hardware::detect(&root.join("power"), &root.join("drm"), &root.join("lid"));
        assert_eq!(
            hw,
            Hardware {
                ac: true,
                critical: true,
                closed: Some(true),
                external: 1
            }
        );
    }
}
