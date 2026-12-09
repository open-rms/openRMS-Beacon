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

## Milestones
- **v0.1**: config + pasted key, rigctld `f` poll, heartbeat (frequency, modem, busy, software),
  node id lookup, `check` subcommand (validates config, key, rigctld, Atlas reachability without
  sending a heartbeat), systemd/launchd/Task Scheduler/WinSW packaging, CI matrix, README.
- **v0.2**: TCP detection + warnings, `login` device flow, key renewal.
- **v0.3**: channel sync via `PUT .../channels` (explicit `sync` subcommand first).
- **v0.4**: optional rig `m` mode report.
