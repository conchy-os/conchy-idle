# conchy-idle

Idle management and pre-sleep screen locking daemon for Conchy OS.

## Workspace Rules
- Language: English in all code, comments, commit messages, and documentation.
- Verification gate before finishing changes:
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`

## Architecture
- `src/config.rs` — layered `session.kdl` (`idle { ... }`) loader via `conchy-config` and filesystem watcher.
- `src/wayland.rs` — `ext-idle-notify-v1` client listener managing `lock`, `screen-off`, and `suspend` notifications.
- `src/screensaver.rs` — fallback `org.freedesktop.ScreenSaver` D-Bus service claimed only if not already owned by `conchy-wm`.
- `src/power.rs` — DPMS off/on via `conchy-wm` IPC (`$CONCHY_SOCKET`) and battery/mains detection from `/sys/class/power_supply`.
- `src/lock.rs` — `conchy-lock` supervisor using `--ready-fd` readiness handshake (`READY=1\n`) to prevent duplicate lockers and pre-sleep lock races.
- `src/login1.rs` — `org.freedesktop.login1` sleep delay inhibitor (`Inhibit("sleep", ..., "delay")`), `PrepareForSleep` pre-lock hook, and `Suspend`.
- `src/coordinator.rs` — main event coordinator uniting idle timers, inhibits, DPMS, suspend policy, and pre-sleep lock.
