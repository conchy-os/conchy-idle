//! Herdr agent discovery and bounded Codex turn tracking. Never copy transcripts
//! into IPC responses or logs. A missing sample is not a completion signal.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Agent {
    #[serde(alias = "pane_id")]
    pub id: String,
    #[serde(alias = "agent")]
    pub name: String,
    #[serde(alias = "agent_status")]
    pub state: String,
}

#[derive(Deserialize)]
struct Reply {
    result: Agents,
}
#[derive(Deserialize)]
struct Agents {
    agents: Vec<Agent>,
}

pub fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b":._-".contains(&c))
}

fn herdr(socket: &Path) -> Result<Vec<Agent>> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(b"{\"id\":\"conchy-idle\",\"method\":\"agent.list\",\"params\":{}}\n")?;
    let mut line = String::new();
    BufReader::new(stream.take(1048576)).read_line(&mut line)?;
    let mut agents = serde_json::from_str::<Reply>(&line)?.result.agents;
    agents.retain(|a| valid_id(&a.id));
    Ok(agents)
}

#[derive(Default)]
struct Turn {
    offset: u64,
    active: Option<bool>,
}

impl Turn {
    fn update(&mut self, path: &Path) -> Result<Option<bool>> {
        let file = fs::File::open(path)?;
        let len = file.metadata()?.len();
        if self.offset > len {
            *self = Self::default();
        }
        if self.offset == len {
            return Ok(self.active);
        }
        let mut reader = BufReader::new(file);
        // Initial lookup is bounded even for very long sessions. On later
        // samples read only complete lines appended since the previous poll.
        if len - self.offset > 8 * 1024 * 1024 {
            reader.seek(SeekFrom::Start(len - 8 * 1024 * 1024))?;
            reader.skip_until(b'\n')?;
            self.offset = reader.stream_position()?;
        } else {
            reader.seek(SeekFrom::Start(self.offset))?;
        }
        let mut header = Vec::new();
        while self.offset < len {
            header.clear();
            let count = reader.by_ref().take(512).read_until(b'\n', &mut header)?;
            let skipped = if count == 512 && !header.ends_with(b"\n") {
                reader.skip_until(b'\n')?
            } else if !header.ends_with(b"\n") {
                break;
            } else {
                0
            };
            if self.offset + (count + skipped) as u64 > len {
                break;
            }
            self.offset += (count + skipped) as u64;
            let Ok(header) = std::str::from_utf8(&header) else {
                continue;
            };
            let Some((prefix, payload)) =
                header.split_once("\"type\":\"event_msg\",\"payload\":{\"type\":\"")
            else {
                continue;
            };
            if prefix.contains("\"payload\"") {
                continue;
            }
            match payload.split('"').next() {
                Some("task_started") => self.active = Some(true),
                Some("task_complete" | "turn_aborted") => self.active = Some(false),
                _ => {}
            }
        }
        Ok(self.active)
    }
}

// Only count commands launched as tools. Codex also owns persistent helper
// processes (including the code-mode host) for the lifetime of the UI.
fn has_running_tool(dir: &Path) -> bool {
    let Some(procfs) = dir.parent() else {
        return false;
    };
    fs::read_dir(dir.join("task"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|task| {
            let children = fs::read_to_string(task.path().join("children")).unwrap_or_default();
            children.split_whitespace().any(|pid| {
                pid.bytes().all(|c| c.is_ascii_digit())
                    && fs::read(procfs.join(pid).join("environ")).is_ok_and(|env| {
                        env.split(|c| *c == 0)
                            .any(|s| s.starts_with(b"CODEX_TOOL_CALL_ID="))
                    })
            })
        })
}

#[derive(Default)]
pub struct Tracker {
    turns: BTreeMap<PathBuf, Turn>,
}

impl Tracker {
    pub fn sample(&mut self, socket: &Path) -> Result<Vec<Agent>> {
        let mut agents = herdr(socket)?;
        if !agents.iter().any(|a| a.name == "codex") {
            self.turns.clear();
            return Ok(agents);
        }
        let mut alive = BTreeSet::new();
        for proc in fs::read_dir("/proc")?.flatten() {
            if !proc
                .file_name()
                .as_encoded_bytes()
                .iter()
                .all(u8::is_ascii_digit)
            {
                continue;
            }
            let dir = proc.path();
            if !fs::read_to_string(dir.join("comm")).is_ok_and(|s| s.trim() == "codex") {
                continue;
            }
            let Ok(env) = fs::read(dir.join("environ")) else {
                continue;
            };
            let var = |key: &[u8]| env.split(|c| *c == 0).find_map(|v| v.strip_prefix(key));
            if var(b"HERDR_SOCKET_PATH=") != Some(socket.as_os_str().as_encoded_bytes()) {
                continue;
            }
            let Some(agent) = agents
                .iter_mut()
                .find(|a| a.name == "codex" && Some(a.id.as_bytes()) == var(b"HERDR_PANE_ID="))
            else {
                continue;
            };
            if !matches!(agent.state.as_str(), "working" | "blocked") && has_running_tool(&dir) {
                agent.state = "waiting".into();
            }
            let Ok(files) = fs::read_dir(dir.join("fd")) else {
                continue;
            };
            for fd in files.flatten() {
                let Ok(path) = fs::read_link(fd.path()) else {
                    continue;
                };
                if !path
                    .file_name()
                    .and_then(|f| f.to_str())
                    .is_some_and(|s| s.starts_with("rollout-") && s.ends_with(".jsonl"))
                {
                    continue;
                }
                alive.insert(path.clone());
                let turn = self.turns.entry(path).or_default();
                if turn.update(&fd.path()).ok().flatten() == Some(true)
                    && !matches!(agent.state.as_str(), "working" | "blocked")
                {
                    agent.state = "waiting".into();
                }
            }
        }
        self.turns.retain(|p, _| alive.contains(p));
        Ok(agents)
    }
}

pub const GRACE: u64 = 120;

#[derive(Default, Debug)]
pub struct Guard {
    pub deadline: Option<u64>,
    pub selected: BTreeSet<String>,
    pub holds: BTreeSet<String>,
    pub agents: Vec<Agent>,
    pub connected: bool,
    seen: bool,
    quiet: Option<u64>,
    suppressed: bool,
    pub warned: bool,
}

impl Guard {
    pub fn active(&self) -> bool {
        self.deadline.is_some()
    }
    pub fn start(&mut self, now: u64, minutes: u64) {
        self.deadline = Some(now + minutes * 60);
        self.seen = self.busy();
        self.suppressed = false;
        self.quiet = None;
        self.warned = minutes <= 10;
    }
    pub fn stop(&mut self) {
        self.deadline = None;
        self.holds.clear();
        self.suppressed = true;
        self.quiet = None;
    }
    pub fn phase(&self) -> &str {
        if !self.active() {
            return "off";
        }
        if !self.holds.is_empty() {
            return "waiting";
        }
        if !self.connected {
            return "timer";
        }
        if self.quiet.is_some() {
            return "finishing";
        }
        for state in ["blocked", "working", "waiting", "unknown"] {
            if self.targets().any(|a| a.state == state) {
                return state;
            }
        }
        "ready"
    }
    fn targets(&self) -> impl Iterator<Item = &Agent> {
        self.agents
            .iter()
            .filter(|a| self.selected.is_empty() || self.selected.contains(&a.id))
    }
    fn busy(&self) -> bool {
        !self.holds.is_empty()
            || self
                .targets()
                .any(|a| matches!(a.state.as_str(), "working" | "waiting" | "blocked"))
    }
    /// Only confirmed idle samples can end a guard or re-arm auto start.
    pub fn sample(&mut self, now: u64, sample: Option<Vec<Agent>>, auto: bool, minutes: u64) {
        let Some(agents) = sample else {
            self.connected = false;
            self.quiet = None;
            return;
        };
        self.connected = true;
        self.agents = agents;
        if self.busy() {
            self.seen = true;
            self.quiet = None;
            if auto && !self.active() && !self.suppressed {
                self.start(now, minutes);
            }
        } else if self
            .targets()
            .any(|a| !matches!(a.state.as_str(), "done" | "idle"))
        {
            self.quiet = None;
        } else if self.suppressed || (self.active() && self.seen) {
            let since = *self.quiet.get_or_insert(now);
            if now.saturating_sub(since) >= GRACE {
                self.deadline = None;
                self.suppressed = false;
                self.quiet = None;
            }
        }
    }
    pub fn hold(&mut self, token: &str) {
        self.holds.insert(token.to_owned());
        self.seen = true;
        self.quiet = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(states: &[&str]) -> Option<Vec<Agent>> {
        Some(
            states
                .iter()
                .enumerate()
                .map(|(i, s)| Agent {
                    id: format!("p{i}"),
                    name: "codex".into(),
                    state: s.to_string(),
                })
                .collect(),
        )
    }

    #[test]
    fn wait_for_all_and_do_not_confuse_gaps_with_completion() {
        let mut g = Guard::default();
        for (t, s) in [
            (0, "working"),
            (30, "idle"),
            (125, "waiting"),
            (250, "blocked"),
            (400, "idle"),
        ] {
            g.sample(t, sample(&["done", s]), true, 240);
            assert!(g.active());
        }
        g.sample(500, None, true, 240);
        g.sample(560, sample(&["done"]), true, 240);
        assert!(g.active());
        g.sample(680, sample(&["idle"]), true, 240);
        assert!(!g.active());
    }
    #[test]
    fn select_manual_hold_and_suppress_same_job_after_stop() {
        let mut g = Guard::default();
        g.selected.insert("p1".into());
        g.sample(0, sample(&["working", "idle"]), true, 4);
        assert!(!g.active());
        g.start(1, 15);
        g.hold("build");
        g.sample(250, sample(&["working", "idle"]), true, 4);
        assert_eq!(g.phase(), "waiting");
        g.stop();
        g.sample(300, sample(&["working", "working"]), true, 4);
        assert!(!g.active());
        g.sample(310, sample(&[]), true, 4);
        g.sample(430, sample(&[]), true, 4);
        g.sample(450, sample(&["idle", "working"]), true, 4);
        assert_eq!(g.deadline, Some(690));
    }
    #[test]
    fn only_count_active_codex_tools() {
        let root = tempfile::tempdir().unwrap();
        let process = root.path().join("1");
        fs::create_dir_all(process.join("task/1")).unwrap();
        fs::create_dir_all(root.path().join("2")).unwrap();
        fs::write(process.join("task/1/children"), "2 3").unwrap();
        let env = root.path().join("2/environ");
        fs::write(&env, b"NAME=helper\0").unwrap();
        assert!(!has_running_tool(&process));
        fs::write(&env, b"NAME=tool\0CODEX_TOOL_CALL_ID=call\0").unwrap();
        assert!(has_running_tool(&process));
    }
    #[test]
    fn incomplete_rollout_lines_cannot_end_a_turn() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        let mut turn = Turn::default();
        writeln!(
            f,
            r#"{{"type":"event_msg","payload":{{"type":"task_started"}}}}"#
        )
        .unwrap();
        assert_eq!(turn.update(f.path()).unwrap(), Some(true));
        write!(
            f,
            r#"{{"type":"event_msg","payload":{{"type":"task_complete"}}}}"#
        )
        .unwrap();
        assert_eq!(turn.update(f.path()).unwrap(), Some(true));
        writeln!(f).unwrap();
        assert_eq!(turn.update(f.path()).unwrap(), Some(false));
    }
}
