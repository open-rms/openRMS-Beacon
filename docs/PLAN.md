# openrms-beacon: build plan

Sysop-side agent, Rust, MIT. Not an SDR tool (that is openRMS-Watch). Server side is live:
Spec `c345a65`, Atlas `19399ac` (see openRMS-Spec `atlas/openapi.yaml`).

## What it does
1. Reads the radio's current frequency (and optionally rig mode) from Hamlib `rigctld`, **read-only**.
2. Heartbeats to Atlas: `POST /api/v1/gateways/{id}/heartbeat` with `currentFrequencyHz`,
   `currentModem`, `busy`, `software`, optional `mode` and `detected`. Response has `warnings`.
3. Optionally syncs channels: `PUT /api/v1/me/gateways/{id}/channels` (merge, ids kept; not for
   claimed Winlink listings, which get 409). Each channel is sent whole.
4. Confirms which modems are really running by TCP probes (config is the source of truth).

Gateway ids come from `GET /api/v1/me/gateways` (key with `gateways:read`): own/club openRMS
listings first, then claimed Winlink ones (`source`, `channelsReadOnly`).

## Auth
v0.1: the sysop pastes an `ormk_` key minted at https://auth.openrms.dev/keys with scopes
`heartbeat`, `gateways:read`, `gateways:write` (audience: Atlas). Key from a 0600 file or env
`ORMK_KEY`, never from the TOML. v0.2 (done): `login` via the Accounts device flow, client
`openrms-beacon` (public; must be registered in Accounts, identity.md §8, linked to the issuer,
key policy Atlas `heartbeat gateways:read gateways:write`, renewable, at least 90 days), scope
`openid keys`, `resource={issuer}` only, no refresh token; then `POST {issuer}/api/v1/keys`.
Key renewal ported from openRMS-Watch `src/keys.rs` (`POST /api/v1/keys/renew`, 30 days ahead,
a third of the lifetime at most). Hand-rolled with ureq (`openrms-auth` is unpublished).

## Rules that matter
- **Never key the radio.** rigctld client allowlist: `f` and `m` only (use the `+` extended form).
  A unit test asserts nothing else can be written to the socket. No serial ports opened.
- **Rate**: Atlas allows 120 heartbeats/hour per key. Poll rigctld every 5 s locally; send a
  heartbeat every 120 s plus one on a frequency change (min 20 s apart, at most 60/h
  so periodic beats always get through; cap 90/h). Honour 429
  `Retry-After`; no retry loops. Never send a heartbeat that omits the frequency when it is known
  (a beat without a frequency stores null).
- **Opt-in privacy**: live frequency and busy state are public. `report_frequency`,
  `report_busy`, `report_mode`, `sync_channels` default to **off**; README says so. Send only
  key, callsign/grid (sync), frequency, modem, busy, software, mode, detected. No hostnames/IPs.
- Warn when a channel's modem id disagrees with its service code (service code names the modem,
  openRMS-Spec `atlas/modes.md`).

## Config (TOML), per-OS paths below
```toml
[atlas]  url = "https://atlas.openrms.dev"  key_file = "key"   # relative to the config dir
[rig]    rigctld = "127.0.0.1:4532"  poll_s = 5  report_mode = false
[beacon] heartbeat_s = 120  report_frequency = false  report_busy = false  sync_channels = false
[[node]] callsign = "N0CALL-10"  id = ""   # empty: look up by callsign via GET /me/gateways
  [[node.channel]] modem = "vara-hf" variant = "2300" frequency_hz = 7101500 service_code = "PUBLIC" host = "127.0.0.1:8300"
[detect] enabled = false  interval_s = 60  processes = false   # [beacon] report_detected = false
```

## Detection (v0.2)
**Do not connect to a port a gateway program may be using.** VARA's host port accepts ONE client, so
a probe on 8300/8301 could refuse or disturb the sysop's own Pat/BPQ/gateway connection. Prefer
"is something listening" checks that open no connection (Linux `/proc/net/tcp{,6}`, Windows
`netstat -an` as a child process; built that way in v0.2, no connect probes at all), plus the
optional process-name check (log only). Connect probes only
for ports that tolerate several clients (e.g. a KISS TCP port the sysop marks as shareable) and
never send commands. The rest of this section was drafted before that caveat: re-read it that way.
Read-only TCP connect, 1 s timeout, never send PTT/CONNECT. VARA-family (VARA HF/FM, Mercury,
XARA, Data2G, Aether via Trimode, ION HF, VardeFM) share the VARA host on 8300 (control) and 8301
(data); send `VERSION\r` on 8300 at most. KISS modem73 on 8001; XARA/Aether KISS on 8100; ARDOP
default 8515 (unverified, confirm against ardopcf); Pat web UI 8080 (software hint only).
Port open only means "some VARA-style modem": outcomes are confirmed / config-only (warn) /
detected-but-unconfigured (info). Process-name checks (`sysinfo` crate) are optional, off by default.
Unknown modems (Whale, FreeDATA) report "unconfirmed". Detection never changes the listing.

## Layout and build
Single binary crate, blocking std (no tokio), `ureq` with rustls (no OpenSSL), `serde`, `toml`,
`clap`. Tiny rigctld client written here (~60 lines). Modules: `config`, `rig`, `detect`, `atlas`,
`keys`, `main`. Foreground process: `openrms-beacon run` (logs to stderr); every service wrapper is
trivial. No `openrms-auth` dependency: Libs is unpublished, so the device flow is hand-rolled.

Targets (CI on tag `v*`, GitHub Actions). The only C is `ring` (rustls's crypto), which
windows-latest MSVC and `cargo zigbuild` build fine; the Windows compile was not verified locally
(no MSVC/mingw toolchain on the dev box). Targets: linux musl x86_64, aarch64, armv7
(`cargo zigbuild` or `cross`), armv6 and riscv64gc best effort; windows msvc x86_64 (static CRT)
and aarch64 (build-only); macOS aarch64 and x86_64. `cargo test` natively on Linux, Windows, macOS.
Release assets: `openrms-beacon-<ver>-<os>-<arch>.tar.gz` / `.zip` (binary, LICENSE, README,
`beacon.example.toml`, `packaging/`) plus one `sha256sums.txt` (same layout as rigctlWeb). Unsigned
for v0.1 (document Windows SmartScreen). Priority: Linux first, Windows second; macOS is deferred (no CI or release builds).

Per-OS paths (`--config` and `OPENRMS_BEACON_CONFIG` override):

| | Config and key | Logs |
|---|---|---|
| Linux service | `/etc/openrms-beacon/` (key 0600) | journald |
| Linux user | `~/.config/openrms-beacon/` | stderr |
| macOS | `~/Library/Application Support/openrms-beacon/` | `~/Library/Logs/openrms-beacon/` |
| Windows | `%APPDATA%\openrms-beacon\` (default; private) or `%ProgramData%\openrms-beacon\` with an icacls-restricted key | `beacon.log` size-capped, same dir |

Background running: systemd unit (`packaging/systemd`), launchd plist (`packaging/launchd`),
Windows **Task Scheduler** recipe as the documented default (VARA, Trimode and rigctld often run
only while the sysop is logged in), WinSW XML in `packaging/` as the alternative. No native
Windows service mode unless asked. Key storage: a file with tight permissions everywhere; no
`keyring` crate in v0.1.

## Daemon, control and install (phase 1, 2026-12-09)
Decisions (coordinator, user-confirmed): one shipped binary `openrms-beacon`. Cargo feature `gui`
adds a tray and an egui window to the same binary (`tray` and `gui` subcommands exist only in that
build); the default build is daemon + CLI + TUI (feature `tui`, default on), never pulls GUI crates, and must build and
test on rustc 1.85.1. "Start on boot" is the daemon/service; "start the tray at login" is
separate. Windows has a real Windows Service (phase 6). The daemon may rewrite its own
config atomically. One daemon may serve several nodes (state is per node; config still allows one
`[[node]]` until the 120/h per-key heartbeat budget is shared between nodes).

**Control socket** (done, `src/ipc.rs`): newline-delimited JSON, request
`{"id","method","params"}`, response `{"id","ok":true,"result"}` / `{"id","ok":false,"error"}`.
Unix socket `$RUNTIME_DIRECTORY/ctl.sock` (systemd: `/run/openrms-beacon/ctl.sock`, group
`openrms-beacon`, 0660) or `$XDG_RUNTIME_DIR/openrms-beacon/ctl.sock`; `OPENRMS_BEACON_SOCKET`
overrides. Windows (phase 6): loopback TCP plus a token file (below). Methods: `status`, `config.get`
(file text; the key is never in it), `config.set` (`{set:{dotted:value}}` or `{toml}`; validated;
refuses `atlas.url`, `atlas.issuer`, `atlas.key_file`; atomic with `.bak`; then reload), `reload`
(keeps each unchanged node's limiter: no burst), `logs.tail {n}`, `check`, `state.get`,
`state.set {state: maintenance|offline, note?, until?}`, `state.clear`; state methods take an
optional `node` (callsign or index, default the first). CLI: `status [--json]`,
`status down|offline|ok [--note --until --node]`, `logs -n`, `reload`, `config get|set`; exit 3
when no daemon answers.

**Headless installer** (phase 1b: built for Linux systemd, system and `--user`; Windows in phase 6;
macOS says "not implemented", exit 3). Changes from the design below: `--no-start` exits 0 (it is
the requested outcome; the JSON says why it isn't running), a missing key exits 3; `--root <dir>`
installs under a fake root and runs no commands (tests); the global `--config` is the file to
install; the polkit rule covers start/stop/restart only (polkit can't scope enable/disable to one
unit). Release archives stay static musl builds (`linux-x86_64`, `linux-aarch64`, `linux-armv7`)
with `sha256sums.txt`; no separate gnu builds. Always available, with or without the GUI, for
ssh/Ansible:

```
openrms-beacon service install --yes [--user] [--config <file>]
    [--callsign X --atlas-url U --rigctld host:port]
    [--key-file F | --key-from-env ORMK_KEY]
    [--no-start] [--enable | --no-enable] [--no-gui-autostart] [--dry-run] [--json]
openrms-beacon service uninstall --yes [--user] [--purge] [--dry-run] [--json]
openrms-beacon service status [--json]
```

- No prompt when `--yes` is given; without it and without a TTY it refuses (exit 2) rather than
  hang. `--dry-run` prints every step (files, users, units, commands) and changes nothing.
- System mode (default, root): user/group `openrms-beacon`, `/etc/openrms-beacon/beacon.toml`
  (owned by the service user, 0640), key in `/var/lib/openrms-beacon/key` (0600), the systemd
  unit from `packaging/systemd` (embedded in the binary), `systemctl enable --now` unless
  `--no-enable` / `--no-start`. `--user`: `~/.config/openrms-beacon/`, a systemd user unit,
  `loginctl enable-linger` hint. Windows (later): the Windows Service; Task Scheduler for `--user`.
- Config: an existing `--config` file is copied in; otherwise one is generated from the flags
  (`--callsign` required). Existing config is never overwritten unless flags change it, and then
  through the same validated atomic write with `.bak`.
- Key: `--key-file F` copies a pre-minted key (checked: `ormk_`, one line) to the key path, 0600,
  atomically; `--key-from-env VAR` reads it from the environment (never from argv, which `ps`
  shows). No key flag: the install still succeeds and reports `"key": "missing"`; run
  `openrms-beacon login` (interactive device flow; `--no-browser` only prints the code and URL).
- Idempotent: a re-run with the same flags changes nothing and says so (`"changed": false`).
- Exit codes: 0 done (or nothing to do), 1 failed, 2 refused (needs `--yes`, root, or a missing
  required flag), 3 installed but not running (`--no-start`, or start failed: see `journalctl`).
- `--json`: one object `{"ok","changed","steps":[{"action","path","changed"}],"service":{...},
  "key":"present|missing","errors":[]}`; never contains the key.
- `uninstall` stops and disables the unit and removes it and the binary's unit files; `--purge`
  also removes config, key and the user. Re-running is safe.
- `install.sh` (POSIX sh, curl or wget): detects OS/arch, downloads
  `openrms-beacon-<ver>-<os>-<arch>.tar.gz` and `sha256sums.txt` from the GitHub release (pinned
  `--version`, default latest), verifies the checksum (`sha256sum` or `shasum -a 256`; mismatch is
  fatal), installs the binary to `/usr/local/bin` (or `~/.local/bin` with `--user`), then runs
  `openrms-beacon service install` with the remaining flags passed through. `install.ps1`: the
  same for Windows (phase 6).

## TUI (phase 2, 2026-12-09)
`openrms-beacon tui` (`src/tui.rs`, feature `tui`, default on): ratatui 0.29 with its crossterm
0.28 re-export (ratatui 0.30 needs rustc 1.86+; no C deps). A pure client of the control socket:
`status`, `logs.tail` and `config.get` every 2 s; `state.get` (asks Atlas) on start, on `r`, after a
declare and once a minute; `state.set`/`state.clear` and `config.set` from the forms. The snapshot
gained per-node `limiter` (`sentLastHour`, `hourlyCap`, `failures`, `nextBeat`, `holdUntil`) and
`channels` (`modem`, `frequencyHz`, `host`, `current`; same 3 kHz match as the heartbeat's modem).
`App` (state) / `draw` / `on_key` take the transport and the clock as arguments; tests render with
ratatui's TestBackend against snapshots in `src/tui_snapshots/` (`UPDATE_SNAPSHOTS=1` rewrites
them) and drive the declare form end to end over a real socket and the mock Atlas.

## Tray and window (phase 3, 2026-12-09)
Feature `gui` (off by default; the headless/Pi build and the 1.85.1 job never see it):
`tray-icon =0.24.2` (feature `gtk`, no `libxdo`) and `eframe =0.32.3` (glow, accesskit,
wayland, x11), pinned with `=` because tray-icon 0.25+ needs rustc 1.90 and eframe 0.33+ 1.88.
`gui` implies `tui`: the window draws the TUI's view-model (`tui::App`: status lines, channels,
declare, config set/save), so both say the same things.
- `src/tray.rs`: `level(status)` (ok / warning / error / not running, with reasons in words),
  `menu(host, level)` (the exact menu, enabled/checked from the unit's state), icon shapes, and
  start-at-login (XDG autostart: a per-user entry, `Hidden=true` to turn off the system one;
  Windows: `reg` on HKCU\...\Run). Linux runs the GTK main loop (tray-icon's own); Windows pumps
  messages. Service verbs go through `service::control` on a thread (polkit may prompt; the
  rule allows start/stop/restart for the group, enable/disable may ask for a password). No
  StatusNotifierWatcher on the session bus (checked over gio): print the GNOME hint and run the
  window instead (close = exit); started at login (`tray --autostart`) it waits up to 15 s for the
  panel, then exits quietly so GNOME without the extension gets no window at every login. A
  missing libayatana-appindicator (libappindicator-sys panics on load) is caught the same way.
  Linux tray icons have no tooltip (AppIndicator), so the first menu label carries the state in
  words ("Open GUI (beacon: Warning)"); a socket that won't answer while systemd says the unit is
  active reads as "join the openrms-beacon group".
- `src/gui.rs`: egui window as a child of the tray (one at a time; the tray writes `focus` to
  its stdin). Sign in runs `login --no-browser` as a child and shows its output.
- `service install` writes the tray's autostart entry only in gui builds, unless
  `--no-gui-autostart`; uninstall removes it.
- Release: `openrms-beacon-gui-<ver>-linux-x86_64` (glibc, built on Ubuntu 22.04) and
  `-windows-x86_64`; the musl assets stay the default for `install.sh`. No aarch64 desktop asset:
  GTK doesn't cross-build with zig, and arm runners aren't free for private repos.
- **Known risk:** tray-icon uses the gtk-rs GTK 3 bindings (0.18), which RustSec lists as
  unmaintained (gtk3-rs advisories). No version of tray-icon avoids them. If that becomes a
  problem: `ksni` (pure-Rust StatusNotifierItem over D-Bus, rust-version 1.80) on Linux, keeping
  tray-icon on Windows. CI runs `cargo audit` as an advisory, non-blocking job.
- **cargo audit on 7bd37b4** (11 advisories; the job is advisory):
  - *Vulnerabilities* (gui build only): quick-xml 0.38.4, RUSTSEC-2026-0194 (quadratic duplicate
    attribute check) and -0195 (unbounded namespace allocation), both denial of service, via
    zbus_xml < accesskit's AT-SPI (screen reader) bridge, parsing D-Bus introspection XML from the
    local session bus. Fixed in quick-xml 0.41; needs a newer accesskit/zbus than eframe 0.32 pins.
  - *Unsound*: glib 0.18.5 (RUSTSEC-2024-0429, `VariantStrIter`; gui build only, we never iterate
    variant strings). lru 0.12.5 (RUSTSEC-2026-0253 `pop` panic safety, -0002 `IterMut`) via
    ratatui 0.29, so in the **default** build; ratatui only calls `resize` and `get_or_insert`.
  - *Unmaintained*: paste (via ratatui: default build), proc-macro-error (glib-macros),
    ttf-parser (egui fonts), zbus_names / zvariant / zvariant_derive (accesskit); gui build except
    paste.

## Windows service and control channel (phase 6, 2026-12-09)
- **Control channel** (`src/ipc.rs`, portable): the daemon binds 127.0.0.1:0 and writes
  `port\ntoken\n` (256 random bits from ring, hex) to `%ProgramData%\openrms-beacon\ctl` (service)
  or `%LOCALAPPDATA%\openrms-beacon\ctl` (`run`), via a temp file and rename; removed on a clean
  stop; it refuses to start if a live beacon answers there. Each connection's first line is the
  token (read with a 10 s timeout and a length cap, compared in constant time); a wrong one gets
  `{"ok":false,"error":"bad token"}` and the connection closes. Non-loopback peers are dropped.
  Then the same JSON protocol as the Unix socket (one shared loop). Clients try each file and
  treat a refused connection or token as "no beacon there". `OPENRMS_BEACON_CTL` selects it on any
  OS, so Linux CI tests it end to end. The token is never logged (tested).
- **Decided:** the service's ctl file is readable by local Users (the tray needs it without UAC).
  So any local user can change config (not `atlas.url`, `atlas.issuer`, `atlas.key_file`) and
  declare state; the key is never reachable through the channel.
- **Service** (`src/winsvc.rs`, windows-service =0.8.1, rustc 1.71, cfg(windows) only): `run
  --service` enters the SCM dispatcher; RUNNING is reported before any network call; Stop and
  Shutdown set a flag the 1 s loop checks. Atlas lookups are retried every 60 s in service mode; a
  config or key error ends with STOPPED and service-specific code 1 (no restart loop: failure
  actions only fire on a crash). Log also to `%ProgramData%\openrms-beacon\logs\beacon.log`
  (1 MiB, one `.1`). Runs as LocalService.
- **Installer** (`src/winplan.rs`, a pure planner compiled for Windows and tests; the system side in
  winsvc.rs): flags + %ProgramFiles% + %ProgramData% + probed facts in, steps out; `--root` drops
  the drive and puts files under the fake root. Program in `%ProgramFiles%\openrms-beacon`; data
  folder: owner Administrators, protected DACL, SYSTEM F, Administrators F, LocalService M, Users RX
  (OI)(CI); `private\` (the key) the same without Users, set first and before the key is written
  (renewal's temp file inherits it). Well-known SIDs only. A data folder owned by anyone but
  Administrators/SYSTEM is refused (users can pre-create folders in ProgramData); ACL drift on our
  own is repaired; idempotence by comparing `Get-Acl`'s SDDL. `sc create` (quoted binPath with
  `--config`, `obj= NT AUTHORITY\LocalService`), `description`, `failure` (restart 5 s/5 s/60 s, reset
  1 day), `sdset`:
  `D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWRPWPDTLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)S:(AU;FA;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;WD)`,
  the default plus interactive users start/stop/pause. Never DC (change config) for users: binPath
  would then run anything as LocalService. Upgrade: stop, wait for STOPPED (queried through the
  service API, not localized `sc` text), replace (rename aside if locked), start. Not admin (`net
  session`): exit 2; `--user`: exit 2. Uninstall `--purge` removes data, program and the PATH entry;
  run from the installed copy, the folder goes a few seconds after exit (detached `cmd /c`).
- enable/disable = start type auto/demand (admin; a running service keeps running). The tray
  starts/stops directly and asks UAC for "Start on boot" (runs our own `service enable|disable`
  elevated). With the desktop build, `service install` starts the tray at login for every user (HKLM Run,
  decided: the elevating account may not be the desktop user); a user's "Start tray at login" off
  sets `HKCU\Software\openrms-beacon\TrayAtLogin=0` and the tray started by that entry exits.
  Without a service install the tray's own toggle is HKCU Run as before. The window's sign-in can write the
  service's key only when elevated.
- `install.ps1`: self-elevating; download + sha256sums.txt check, or `-FromFile`; machine PATH
  (unexpanded, REG_EXPAND_SZ); then `service install --yes`. `-KeyFromEnv` only when already
  elevated (UAC starts a fresh environment; never argv). CI: PSScriptAnalyzer (advisory) and a
  non-blocking `windows-service` job that installs, controls and purges the real service against
  a Python mock Atlas.
- **Round 2 (CI run 48494505319):** a re-install cost the service its key ("Access is denied"): the
  private folder's grant ran with /T, pushing folder entries onto the key file. Now folder ACLs
  never recurse; the key gets `icacls /reset` plus an explicit LocalService grant. The ACL probe
  came back empty because Windows PowerShell inherited PowerShell 7's PSModulePath; it runs
  without it now. The SDDL constants matched what Windows reports.
- **Only verifiable on a real machine:** the LocalService service reaching rigctld/VARA running in
  a user session (should work: loopback TCP crosses sessions), the tray in the overflow area,
  SmartScreen/Defender on the unsigned exe, and UAC prompts from the tray and install.ps1.

## Milestones
- **v0.1**: config + pasted key, rigctld `f` poll, heartbeat (frequency, modem, busy, software),
  node id lookup, `check` subcommand (validates config, key, rigctld, Atlas reachability without
  sending a heartbeat), systemd/launchd/Task Scheduler/WinSW packaging, CI matrix, README.
- **v0.2**: TCP detection + warnings, `login` device flow, key renewal.
- **v0.3**: channel sync via `PUT .../channels` (explicit `sync` subcommand first).
- **v0.4**: optional rig `m` mode report.
