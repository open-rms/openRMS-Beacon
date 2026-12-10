# openRMS-Beacon

**Provides:** `openrms-beacon`, a small sysop-side agent that tells openRMS Atlas what an RMS
gateway is doing right now: that it is up, the modem in use and, if you opt in, the radio's
current frequency (read from Hamlib `rigctld`, read-only). No SDR needed.
**Consumes:** openRMS Atlas API (heartbeat, `/me/gateways`), an Accounts-minted `ormk_` key, and
optionally `rigctld`. **Status:** v0.2. **License:** MIT.

Runs on Linux and Windows (x86_64, aarch64, and best-effort armv7/armv6/riscv64); macOS is not
a target yet.
**User guide: [`docs/`](docs/README.md)** (install, configuration reference, channels and sync,
declared state, tray/TUI/GUI, troubleshooting). Design and milestones: `docs/PLAN.md`.

## What it sends

A heartbeat (`POST /api/v1/gateways/{id}/heartbeat`) every 120 s, plus one when the dial
frequency changes (at least 20 s apart). Change beats get at most 60 an hour, so the periodic ones
always get through; the total stays within 90 an hour. Each heartbeat holds only:

- `software`: `openrms-beacon <version>`
- `currentModem`: from your configured channels (see `beacon.example.toml`)
- `currentFrequencyHz`: **only if `report_frequency = true`**
- `detected`: which configured modems are running, **only if `report_detected = true`** and
  `[detect] enabled = true` (see Detection)

Nothing else: no hostnames, IPs or other machine details. Atlas `warnings` in the reply
(`frequency_unlisted`, `modem_unlisted`) are logged.

### Privacy: opt in to live frequency

The live frequency and busy state are **public** on Atlas. `report_frequency`, `report_busy`,
`report_detected` and `[detect] enabled` are all **off** by default. With `report_frequency`
off, `run` never talks to rigctld. `report_busy` is accepted but **not yet sent**: the beacon has
no way to observe busy yet.

### The radio is never keyed

The rigctld client can only send `+f` (read frequency); every other command is refused in code
before it reaches the socket, and a unit test proves it. No serial port is ever opened.

## Install

### Linux, unattended (ssh, Ansible)

`install.sh` downloads the release for this machine (x86_64, aarch64, armv7), checks it against
the release's `sha256sums.txt`, installs `/usr/local/bin/openrms-beacon` and runs
`openrms-beacon service install --yes` with your flags. It never prompts.

```
sudo sh install.sh --version X.Y.Z --callsign N0CALL-10 --key-from-env ORMK_KEY
sudo sh install.sh --from-file ./openrms-beacon --callsign N0CALL-10   # offline: a binary you copied
sh install.sh --user --version X.Y.Z --callsign N0CALL-10              # no root: a user service
```

Without `--version` it installs the latest release, or the newest pre-release while there is
no full release yet.

The installer is in the binary, so the same works without the script:

```
sudo openrms-beacon service install --yes --callsign N0CALL-10 --key-from-env ORMK_KEY
     [--user] [--config beacon.toml] [--atlas-url U] [--rigctld host:port] [--key-file F]
     [--no-start] [--enable | --no-enable] [--dry-run] [--json]
sudo openrms-beacon service uninstall --yes [--purge]
openrms-beacon service start|stop|restart|enable|disable|status [--user]
```

It creates the `openrms-beacon` user, `/etc/openrms-beacon/beacon.toml` (privacy opt-ins off),
the key in `/var/lib/openrms-beacon/key` (0600, owned by the service user), the systemd unit and
a polkit rule that lets members of the `openrms-beacon` group start, stop and restart the service
without a password (`usermod -aG openrms-beacon <you>`; enable/disable still need sudo). Give the
key with `--key-file` or `--key-from-env` (never as an argument, which `ps` shows), or leave it
out and run `sudo -u openrms-beacon openrms-beacon --config /etc/openrms-beacon/beacon.toml login`
afterwards. Re-running with the same flags changes nothing; changed flags rewrite only what
changed (the old config is kept as `.bak`) and restart the service. `--dry-run` prints every
action and changes nothing; `--json` prints one object (never the key). Exit codes: 0 done (also
with `--no-start`), 1 failed, 2 refused (no `--yes`, not root, a missing flag), 3 installed but
not running (no key yet, or it failed to start: `journalctl -u openrms-beacon`).
Windows: the same command from an elevated terminal installs a Windows service, or use
`install.ps1`; see [docs/install.md](docs/install.md#windows). macOS: not a target.

### By hand

Download the archive for your system from the GitHub release, check it against
`sha256sums.txt`, and unpack it. Binaries are unsigned in v0.1:

- **macOS**: not a supported target yet (no CI or release builds); it should build from source with `cargo build --release`.
- **Windows**: SmartScreen may say "Windows protected your PC": **More info → Run anyway**.
  See `packaging/windows/README.md`.

Or build it: `cargo build --release --locked` (Rust **1.85 or newer**, so Debian 13's packaged
`rustc` works; keep `--locked`, since newer versions of some dependencies need a newer Rust. Plus a C compiler: rustls uses `ring`, which has
some C; the release builds use MSVC on Windows and `cargo zigbuild` for Linux).

### Desktop: tray and window

Each release has two kinds of archive:

- `openrms-beacon-<ver>-linux-<arch>.tar.gz` / `-windows-<arch>.zip`: the **headless** build
  (daemon, CLI, `tui`). Static on Linux, runs anywhere, Raspberry Pi included. `install.sh`
  installs this one. Pick it for servers, Pis and SSH-only machines.
- `openrms-beacon-gui-<ver>-linux-x86_64.tar.gz` / `-windows-x86_64.zip`: the same plus the
  **tray icon** (`openrms-beacon tray`) and the **window** (`openrms-beacon gui`). Linux needs
  glibc 2.35+ and GTK 3 (`libgtk-3-0`, plus `libayatana-appindicator3-1` for the tray icon).
  There is no aarch64 desktop build yet.

With the desktop build, `service install` also starts the tray at desktop login for every user
(`/etc/xdg/autostart/openrms-beacon-tray.desktop`, or `~/.config/autostart/` with `--user`);
`--no-gui-autostart` skips that. The tray's colour **and shape** show the state (green circle:
ok; amber triangle: a warning such as a rigctld error, `frequency_unlisted` or a declared
state; red crossed circle: an error such as failed heartbeats; grey ring: not running). The
first menu entry says the state in words; on Windows the tooltip also says why (Linux tray
icons have no tooltip; the window's header line does). Its menu: Open GUI, Open config, Start/Stop/Restart service, Start on boot,
Start tray at login, Exit tray (exits only the tray; the beacon keeps running). The window has
the TUI's screens plus Sign in (runs `login` and shows the address and code). Both only talk to
the beacon's control socket; neither ever reads the key.

Linux trays need a StatusNotifier host (KDE, most panels such as waybar; on **GNOME** install the
"AppIndicator and KStatusNotifierItem Support" extension). Without one, `tray` opens the window
instead, except at login (the autostart entry runs `tray --autostart`, which waits up to 15 s
for the panel and then exits quietly). Build it yourself with `cargo build --release --locked --features gui` (Debian:
`apt install pkg-config libgtk-3-dev`).

## Key

The easy way, once `beacon.toml` exists (see Config):

```
openrms-beacon login
```

It prints a web address and a code. Open the address on any device, sign in to openRMS and enter
the code. The beacon then mints its own Atlas key (scopes `heartbeat`, `gateways:read`,
`gateways:write`; 90 days; renewable) and saves it as `key_file` next to `beacon.toml`, readable
only by you (0600 on Linux; on Windows keep the config in `%APPDATA%\openrms-beacon\`, which only
your account can read). The file is replaced atomically, so a failed login leaves an old key
untouched. Neither the sign-in token nor the key is ever printed or logged. `[atlas] issuer`
chooses the Accounts server (default `https://auth.openrms.dev`).

Or by hand: mint a key at **https://auth.openrms.dev/keys** for the **Atlas** audience with the
scopes `heartbeat`, `gateways:read` and `gateways:write` (`gateways:write` is for channel push
and declaring the gateway down). Save it, one line, as the file `key` next to `beacon.toml` (`chmod 600 key`; the beacon
refuses a key file others can read on Linux). Or set the `ORMK_KEY` environment variable, which
wins over the file. The key never goes in `beacon.toml` (a config containing one is refused).

### Renewal

While `run` is active it checks the key's expiry every hour. A **renewable** key from `key_file`
(what `login` makes) renews itself 30 days before it expires (`POST {issuer}/api/v1/keys/renew`;
Accounts emails you each time). The new key is written to a temp file and renamed over the old
one, so the old key is never lost before the new one is saved. If Accounts can't be reached the
beacon retries every 30 s for 10 minutes, then tries again each hour; if Accounts refuses, it
stops and asks you to run `login`. Renewal needs write access to the key's folder: the systemd
unit keeps the key in `/var/lib/openrms-beacon/` for that (see its install steps). Keys pasted from the keys page are not renewable, and a key from `ORMK_KEY` is
never renewed (the variable would still hold the old, revoked key): for those the beacon logs a
warning 14 days and 3 days before expiry.

## Detection

With `[detect] enabled = true` the beacon checks every `interval_s` (default 60) which modems are
really running, **without ever connecting to their ports**: VARA's host port accepts one client,
so even a probe could disturb your gateway's own connection. It only asks the OS which local TCP
ports are listening:

- Linux: reads `/proc/net/tcp` and `/proc/net/tcp6`.
- Windows: runs `netstat -an` (10 s timeout). The state word is matched in English
  (`LISTENING`); in other languages a listener is still recognised by its `0.0.0.0:0` remote end.
- Other systems: detection logs "unsupported" and does nothing.

Each channel is checked at its `host` (`host:port`; only this machine: a remote host is logged as
"not checked") or at its modem's usual port: VARA family (vara-hf, vara-fm, mercury, xara, data2g,
aether-hf, ion-hf, vardefm) 8300, XARA and Aether also 8100 (KISS), modem73 8001, ARDOP 8515
(unverified). A listening 8300 means *some* VARA-family modem; which one can't be told. Results
are logged when they change:

- **confirmed**: the channel's port is listening;
- **config-only** (warning): configured, but nothing listens there;
- **running but unconfigured** (info): a well-known modem port listens that no channel covers.

With `report_detected = true`, every heartbeat carries `detected: [{modem, confirmed}]` for the
configured modems that were checked (`confirmed: true` only when that channel's own port is
listening). Detection never changes your listing and never writes anything.

Optional: build with `cargo build --release --features procs` and set `[detect] processes = true`
to also log which modem programs are running (best-effort process names; log only, never changes
`confirmed`). Release archives are built without it.

## Config

Copy `beacon.example.toml` to `beacon.toml` in the config dir and edit it. The beacon looks for
`--config <file>`, then `OPENRMS_BEACON_CONFIG`, then:

| | Config and key |
|---|---|
| Linux user | `~/.config/openrms-beacon/` (`$XDG_CONFIG_HOME` honoured) |
| Linux service | `/etc/openrms-beacon/` |
| macOS | `~/Library/Application Support/openrms-beacon/` |
| Windows | `%APPDATA%\openrms-beacon\`, then `%ProgramData%\openrms-beacon\` |

`key_file` is relative to the config file's directory. Leave `id` empty and the beacon finds the
gateway by callsign (exact, including SSID) among the gateways your key manages, including claimed
Winlink listings (they take heartbeats; their channels stay read-only). If two listings share the
callsign, set `id` to choose. One `[[node]]` per config in v0.1.

## Run

```
openrms-beacon login   # sign in with openRMS Accounts and save a new key
openrms-beacon check   # config, key, rigctld, Atlas and the gateway id; sends no heartbeat
openrms-beacon run     # foreground; logs to stderr; renews the key when due
```

`run` honours Atlas `429 Retry-After` (nothing is sent before it passes), waits longer after
errors (doubling, up to 30 min), and keeps the last good frequency for 5 minutes if rigctld stops
answering, then sends heartbeats without it.

## Control a running beacon

`run` listens on a local control socket: `/run/openrms-beacon/ctl.sock` for the systemd service
(members of the `openrms-beacon` group may use it), else `$XDG_RUNTIME_DIR/openrms-beacon/ctl.sock`;
`OPENRMS_BEACON_SOCKET` overrides. Windows: loopback TCP with a random token, whose port and token
are in `%ProgramData%\openrms-beacon\ctl` (the service; local users may read it) or
`%LOCALAPPDATA%\openrms-beacon\ctl` (`run`); `OPENRMS_BEACON_CTL` overrides (any OS).

```
openrms-beacon status                 # last heartbeat per node, key expiry, rigctld, detection
openrms-beacon status --json          # the same, as JSON
openrms-beacon logs -n 100            # recent log lines
openrms-beacon reload                 # re-read beacon.toml and the key file
openrms-beacon config get
openrms-beacon config set beacon.report_frequency true   # validated, saved atomically, reloaded
openrms-beacon status down --note "PA replacement" --until 3d   # declared on Atlas
openrms-beacon status offline         # off the air
openrms-beacon status ok              # back on the air (clears the declared state)
openrms-beacon channels list|add|edit|remove   # channels without editing the file
openrms-beacon channels pull|push [--yes]      # with Atlas; shows the change first
```

Channels and sync with Atlas (`[beacon] sync_channels = "off" | "pull" | "push"`), including the
conflict rule: [`docs/channels.md`](docs/channels.md).

`config set` keeps the old file as `beacon.toml.bak` and does not keep comments. It refuses
`atlas.url`, `atlas.issuer` and `atlas.key_file`: where the key is sent can only be changed by
editing the file. A reload keeps each node's heartbeat history, so it never causes extra
heartbeats. `status down` (maintenance) / `status offline` / `status ok` set and clear Atlas's
declared state (needs `gateways:write`; a key without it: run `login` again). An openRMS listing
leaves the Winlink-compatible feed (Pat's list) while marked; a claimed Winlink listing leaves it
only if your callsign is verified, otherwise the mark shows on the openRMS site only. It ends by
itself at `--until`: a date (`2026-12-12`, the end of that local day), a local date-time
(`2026-12-12T18:00`), one with `Z` or an offset, or `6h` / `3d`; it is sent as UTC, must be in the
future and at most 30 days ahead (default 72 hours; send it again to renew). The note is one line,
200 characters at most. At most 30 changes per hour per key. `status` shows how Atlas lists each
node and whether it is marked down; heartbeats while marked log "still marked down". With no
beacon running, `status down|offline|ok` works directly with the key. The other commands print how to start the beacon and exit with code 3. No answer on
the socket ever contains the key.

### Terminal view

`openrms-beacon tui` is a full-screen, keyboard-driven view of the running beacon over the same
socket (it works over SSH and never reads the key). Screens, switched with Tab or 1-5:

- **Status**: per node, the last heartbeat (age, result, Atlas warnings), the rate limiter, key
  expiry, Atlas's listing status and any declared state.
- **Channels**: the channels (config and, with sync pull, Atlas's) with where each comes from,
  the live dial frequency (when `report_frequency` is on), the matching channel highlighted,
  detection, and a hint when Atlas says `frequency_unlisted`; `a` add, Enter edit, `d` delete,
  `p`/`u` pull/push preview, `y` apply.
- **Log**: follows the log; Up/Down/PgUp/PgDn scroll, End follows again.
- **Declare state**: down/offline/ok, note and until (same forms as `--until`, checked as you
  type); `s` submits, `c` clears.
- **Config**: the main settings, edited in place through `config set` (errors shown); `e` opens
  `$VISUAL`/`$EDITOR` on the whole file and saves it through the beacon.

It refreshes every 2 seconds (Atlas itself is asked once a minute, or on `r`), keeps retrying
when the beacon is not running, and prints `status` instead when stdout is not a terminal. It is
in the default build; `cargo build --no-default-features` leaves it out.

Running in the background:

- Linux: `packaging/systemd/openrms-beacon.service` (install steps in the file; logs in journald)
- macOS: `packaging/launchd/dev.openrms.beacon.plist` (logs in `~/Library/Logs/openrms-beacon/`)
- Windows: the Windows service (`service install`, or `install.ps1`; VARA and rigctld may run in
  your desktop session, it only needs TCP to 127.0.0.1), or Task Scheduler at log on; see
  `packaging/windows/README.md`.
