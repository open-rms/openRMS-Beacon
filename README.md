# openRMS-Beacon

**Provides:** `openrms-beacon`, a small sysop-side agent that tells openRMS Atlas what an RMS
gateway is doing right now: that it is up, the modem in use and, if you opt in, the radio's
current frequency (read from Hamlib `rigctld`, read-only). No SDR needed.
**Consumes:** openRMS Atlas API (heartbeat, `/me/gateways`), an Accounts-minted `ormk_` key, and
optionally `rigctld`. **Status:** v0.1. **License:** MIT.

Runs on Linux, Windows and macOS (x86_64, aarch64, and best-effort armv7/armv6/riscv64).
Design and milestones: `docs/PLAN.md`.

## What it sends

A heartbeat (`POST /api/v1/gateways/{id}/heartbeat`) every 120 s, plus one when the dial
frequency changes (at least 20 s apart). Change beats get at most 60 an hour, so the periodic ones
always get through; the total stays within 90 an hour. Each heartbeat holds only:

- `software`: `openrms-beacon <version>`
- `currentModem`: from your configured channels (see `beacon.example.toml`)
- `currentFrequencyHz`: **only if `report_frequency = true`**

Nothing else: no hostnames, IPs or other machine details. Atlas `warnings` in the reply
(`frequency_unlisted`, `modem_unlisted`) are logged.

### Privacy: opt in to live frequency

The live frequency and busy state are **public** on Atlas. Both `report_frequency` and
`report_busy` are **off** by default. With `report_frequency` off, `run` never talks to
`report_busy` is accepted but **not yet sent**: v0.1 has no way to observe busy.
`report_busy` is accepted but v0.1 cannot observe busy, so it is never sent.

### The radio is never keyed

The rigctld client can only send `+f` (read frequency); every other command is refused in code
before it reaches the socket, and a unit test proves it. No serial port is ever opened.

## Install

Download the archive for your system from the GitHub release, check it against
`sha256sums.txt`, and unpack it. Binaries are unsigned in v0.1:

- **macOS**: not a supported target yet (no CI or release builds); it should build from source with `cargo build --release`.
- **Windows**: SmartScreen may say "Windows protected your PC": **More info → Run anyway**.
  See `packaging/windows/README.md`.

Or build it: `cargo build --release` (Rust stable plus a C compiler: rustls uses `ring`, which has
some C; the release builds use MSVC on Windows and `cargo zigbuild` for Linux).

## Key

Mint a key at **https://auth.openrms.dev/keys** for the **Atlas** audience with the scopes
`heartbeat`, `gateways:read` and `gateways:write` (v0.1 uses the first two; `gateways:write` is
for channel sync later). Save it, one line, as the file `key` next to `beacon.toml`, readable only
by you (`chmod 600 key`; the beacon refuses a key file others can read on Linux and macOS).
Or set the `ORMK_KEY` environment variable, which wins over the file. The key never goes in
`beacon.toml` (a config containing one is refused) and is never logged.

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
openrms-beacon check   # config, key, rigctld, Atlas and the gateway id; sends no heartbeat
openrms-beacon run     # foreground; logs to stderr
```

`run` honours Atlas `429 Retry-After` (nothing is sent before it passes), waits longer after
errors (doubling, up to 30 min), and keeps the last good frequency for 5 minutes if rigctld stops
answering, then sends heartbeats without it.

Running in the background:

- Linux: `packaging/systemd/openrms-beacon.service` (install steps in the file; logs in journald)
- macOS: `packaging/launchd/dev.openrms.beacon.plist` (logs in `~/Library/Logs/openrms-beacon/`)
- Windows: Task Scheduler at log on (default, since VARA and rigctld usually run only while you
  are logged in) or the WinSW service; see `packaging/windows/README.md`.
