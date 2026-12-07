# conchy-idle

Idle and power-management daemon for Conchy OS (`conchy-session`).

## Features
- Monitors Wayland user idle state via `ext-idle-notify-v1`.
- Fallback `org.freedesktop.ScreenSaver` D-Bus service when no compositor owns the name.
- Configurable stages in `session.kdl` (`idle { lock 300; screen-off 330; suspend 900; suspend-on-battery-only true }`).
- DPMS monitor power control via `conchy-wm` IPC (`PowerOffMonitors` / `PowerOnMonitors`).
- Holds an `elogind` `sleep` delay inhibitor and waits for `conchy-lock --ready-fd` (`READY=1\n`) on `PrepareForSleep` before allowing system suspend.
