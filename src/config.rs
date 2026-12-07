//! Layered `session.kdl` loader and watcher for `conchy-idle`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use conchy_config::{
    ast::merge_documents_mut,
    schema::session::{IdleConfig, default_session_kdl, parse_session_config},
    store::{resolve_defaults_dir, resolve_system_dir},
};
use kdl::KdlDocument;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

/// Returns `$XDG_CONFIG_HOME/conchy/session.kdl` or `~/.config/conchy/session.kdl`.
pub fn user_session_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("conchy").join("session.kdl"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return Some(
            PathBuf::from(home)
                .join(".config")
                .join("conchy")
                .join("session.kdl"),
        );
    }
    None
}

/// Loads `idle { ... }` settings from explicit file or layered `session.kdl` sources.
pub fn load_idle_config(custom_path: Option<&Path>) -> Result<IdleConfig> {
    if let Some(path) = custom_path {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let doc: KdlDocument = raw
            .parse()
            .with_context(|| format!("failed to parse KDL in {}", path.display()))?;
        return Ok(parse_session_config(&doc)?.idle);
    }

    load_idle_config_from_dirs(
        &resolve_defaults_dir(),
        &resolve_system_dir(),
        user_session_config_path().as_deref(),
    )
}

/// Merges factory defaults -> system overrides -> user overrides for `session.kdl`.
pub fn load_idle_config_from_dirs(
    defaults_dir: &Path,
    system_dir: &Path,
    user_path: Option<&Path>,
) -> Result<IdleConfig> {
    let defaults_file = defaults_dir.join("session.kdl");
    let mut doc: KdlDocument = if defaults_file.is_file() {
        let raw = std::fs::read_to_string(&defaults_file)
            .with_context(|| format!("failed to read {}", defaults_file.display()))?;
        raw.parse()
            .with_context(|| format!("failed to parse {}", defaults_file.display()))?
    } else {
        default_session_kdl()
            .parse()
            .context("failed to parse built-in session.kdl defaults")?
    };

    let sys_file = system_dir.join("session.kdl");
    if sys_file.is_file() {
        let raw = std::fs::read_to_string(&sys_file)
            .with_context(|| format!("failed to read {}", sys_file.display()))?;
        let sys_doc: KdlDocument = raw
            .parse()
            .with_context(|| format!("failed to parse {}", sys_file.display()))?;
        merge_documents_mut(&mut doc, &sys_doc);
    }

    if let Some(user_file) = user_path.filter(|p| p.is_file()) {
        let raw = std::fs::read_to_string(user_file)
            .with_context(|| format!("failed to read {}", user_file.display()))?;
        let user_doc: KdlDocument = raw
            .parse()
            .with_context(|| format!("failed to parse {}", user_file.display()))?;
        merge_documents_mut(&mut doc, &user_doc);
    }

    Ok(parse_session_config(&doc)?.idle)
}

/// Watches relevant config directories for `session.kdl` (or custom file) changes.
pub fn spawn_config_watcher(
    custom_path: Option<PathBuf>,
) -> Result<(RecommendedWatcher, mpsc::UnboundedReceiver<()>)> {
    let (tx, rx) = mpsc::unbounded_channel();
    let target_name = custom_path
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| "session.kdl".into());

    let mut dirs = HashSet::new();
    if let Some(custom) = &custom_path {
        if let Some(parent) = custom.parent() {
            dirs.insert(parent.to_path_buf());
        }
    } else {
        dirs.insert(resolve_defaults_dir());
        dirs.insert(resolve_system_dir());
        if let Some(parent) = user_session_config_path().and_then(|p| p.parent().map(PathBuf::from))
        {
            dirs.insert(parent);
        }
    }

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(event) = res else {
            return;
        };
        if matches!(
            event.kind,
            EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
        ) && event
            .paths
            .iter()
            .any(|p| p.file_name() == Some(target_name.as_os_str()))
        {
            let _ = tx.send(());
        }
    })
    .context("failed to initialize config file watcher")?;

    for dir in dirs {
        if dir.is_dir() {
            let _ = watcher.watch(&dir, RecursiveMode::NonRecursive);
        }
    }

    Ok((watcher, rx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn layered_idle_config_merges_overrides() {
        let dir = TempDir::new().unwrap();
        let def = dir.path().join("def");
        let sys = dir.path().join("sys");
        let usr = dir.path().join("usr");
        std::fs::create_dir_all(&def).unwrap();
        std::fs::create_dir_all(&sys).unwrap();
        std::fs::create_dir_all(&usr).unwrap();

        std::fs::write(
            def.join("session.kdl"),
            r#"
idle {
    lock 300
    screen-off 330
    suspend 900
    suspend-on-battery-only true
}
"#,
        )
        .unwrap();

        std::fs::write(
            sys.join("session.kdl"),
            r#"
idle {
    suspend 600
}
"#,
        )
        .unwrap();

        let user_file = usr.join("session.kdl");
        std::fs::write(
            &user_file,
            r#"
idle {
    lock 120
    suspend-on-battery-only false
}
"#,
        )
        .unwrap();

        let cfg = load_idle_config_from_dirs(&def, &sys, Some(&user_file)).unwrap();
        assert_eq!(cfg.lock_secs, 120);
        assert_eq!(cfg.screen_off_secs, 330);
        assert_eq!(cfg.suspend_secs, 600);
        assert!(!cfg.suspend_on_battery_only);
    }

    #[test]
    fn missing_files_fall_back_to_builtin_defaults() {
        let dir = TempDir::new().unwrap();
        let cfg = load_idle_config_from_dirs(
            &dir.path().join("missing-def"),
            &dir.path().join("missing-sys"),
            None,
        )
        .unwrap();
        assert_eq!(cfg, IdleConfig::default());
    }
}
