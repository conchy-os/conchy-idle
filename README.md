# Conchy Idle

Decide when to lock the session, turn off a display or suspend a laptop. Run `conchy-idle status` to inspect the active policy, including whether the service is managing the lid.

[Conchy OS](https://github.com/conchy-os/conchy-os) · [Session](https://github.com/conchy-os/conchy-session) · [Lock screen](https://github.com/conchy-os/conchy-lock) · [Shell](https://github.com/conchy-os/conchy-shell)

## Features
- Monitors Wayland user idle state via `ext-idle-notify-v1`.
- Fallback `org.freedesktop.ScreenSaver` D-Bus service when no compositor owns the name.
- Configurable stages in `session.kdl` (`idle { lock 300; screen-off 330; suspend 900; suspend-on-battery-only true }`).
- DPMS monitor power control via `conchy-wm` IPC (`PowerOffMonitors` / `PowerOnMonitors`).
- Holds an `elogind` `sleep` delay inhibitor and waits for `conchy-lock --ready-fd` (`READY=1\n`) on `PrepareForSleep` before allowing system suspend.

## Desktop and Agent modes

Open `;power` in Conchy Shell and select **Desktop Mode · Agent Mode**.
The service exposes the same controls through `conchy-idle`. Without arguments
the program runs the session daemon. Commands use a private socket at
`$XDG_RUNTIME_DIR/conchy-idle.sock` and return a JSON status snapshot.

VPNx can subscribe to the effective Desktop Mode over the same private
socket. Send `watch-desktop` followed by a newline to receive one JSON line
such as `{"desktop":true}` immediately and on each change. The subscription
does not request agent inspection.

### Lid policy

- `conchy-idle profile auto` uses Desktop when mains power and at least one external
  display are connected. A projector on battery stays in Laptop. Display power
  saving alone does not count as unplugging the display.
- `conchy-idle profile laptop` sleeps on close even when docked.
- `conchy-idle profile desktop` allows operation on battery with an external
  display. Disconnecting the last external display returns to Laptop.
- A closed lid in Laptop starts a seven-second grace period. Reopening the lid,
  reconnecting the dock or starting Agent Mode cancels it. The daemon takes an
  elogind lid-switch inhibitor while monitoring the lid. Check `lid_managed` in
  `conchy-idle status` before relying on it. The compositor handles the panel.
- Desktop uses the session idle lock, display power and sleep timeouts even
  with `suspend-on-battery-only true`. The latter still applies to Laptop.
  The native SuspendThenHibernate path delegates the hibernation delay to
  elogind. The RTC fallback uses the session hibernation delay.

### Agent Mode

Manual activation is the default. Start before launching work or during an
active task. The default limit is four hours. The mode postpones automatic
lock, lid sleep and idle sleep. Display power saving stays enabled. Manual
lock and manual sleep remain available, including the lock before sleep.
A discharging battery at 5% or critical status ends a running guard and
requests hibernation, falling back to sleep.

```sh
conchy-idle status
conchy-idle agent start 90
conchy-idle agent select w1:p2 w1:p3
conchy-idle agent select all
conchy-idle agent extend
conchy-idle agent stop
conchy-idle agent limit 240
conchy-idle agent auto on
conchy-idle agent lock on
```

- `start [minutes]` takes a one-time limit. `limit` sets the default for future
  runs. Both accept 1–1440 minutes. `extend` adds an hour. Activity never
  extends a deadline. `stop` restores the power policy without killing agents.
- `auto on|off` controls future automatic starts. `lock on|off` allows or
  postpones automatic locking while protected. With locking postponed, anyone
  with physical access can use the session. Preferences live in
  `$XDG_CONFIG_HOME/conchy/power-modes.json` (default `~/.config/conchy`).
  The current guard, holds and pane selection are session-only.
- All panes in the local Herdr server are watched by default. Monitoring
  runs during Agent Mode, automatic detection or a status inspection. The
  first status request may precede the first background sample. The UI refreshes
  every two seconds. A missing Herdr connection leaves the hard timer in charge.
- Working, waiting and blocked agents keep the session awake. The tracker
  supplements Herdr with local Codex turn markers from open rollout files
  and live tool children identified through procfs. These are best-effort
  signals. The tracker does not export transcripts, prompts or shell commands.
  Once work has been seen, all selected agents must be idle, done or gone
  for two minutes. Unknown states and disconnected samples reset this grace
  period. After a stop or timeout the same workload cannot immediately restart
  the guard. If no task is detected, a manual guard lasts until its limit.
- To cover an external event that survives the end of a turn, issue
  `conchy-idle agent hold build` while the guard is active and
  `conchy-idle agent release build` after the event. Use a distinct token per
  task. A hold cannot outlive the deadline. The daemon cannot infer arbitrary
  future work after a terminal and its associated agent have both gone idle.
