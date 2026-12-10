# Configuration reference

The beacon reads one TOML file, `beacon.toml`. It looks for `--config <file>`, then the
`OPENRMS_BEACON_CONFIG` environment variable, then:

| Where | Config and key |
|---|---|
| Linux, your user | `~/.config/openrms-beacon/` (`$XDG_CONFIG_HOME` is honoured) |
| Linux, the service | `/etc/openrms-beacon/` |
| Windows | `%APPDATA%\openrms-beacon\`, then `%ProgramData%\openrms-beacon\` |

Start from `beacon.example.toml` (in every release archive), or let `service install` write one.
You rarely need to edit the file by hand: `openrms-beacon config set <key> <value>` changes one
value, `openrms-beacon channels ...` manages channels (see [Channels](channels.md)), and the
terminal and desktop views edit both. Every change made that way is checked first, saved
atomically, and the old file is kept as `beacon.toml.bak`. Comments in the file are **not** kept
by those edits; hand edits keep them, of course.

**The API key never goes in this file.** A config that contains one (`ormk_...`) is refused. The
key lives in `key_file` or the `ORMK_KEY` environment variable (see [Install](install.md#the-key)).

Every key the beacon reads is listed below; anything else in the file is ignored.

## `[atlas]`: where the beacon reports

These three can't be changed over the control socket (`config set`, the TUI, the window): only by
editing the file as its owner, so nobody who can reach the socket can send the key elsewhere.

| Key | Default | Meaning |
|---|---|---|
| `atlas.url` | `"https://atlas.openrms.dev"` | The Atlas server. |
| `atlas.key_file` | `"key"` | The API key file, relative to the config file's folder. Must be readable only by its owner (0600) on Linux. |
| `atlas.issuer` | `"https://auth.openrms.dev"` | openRMS Accounts, used by `login` and key renewal. |

## `[rig]`: reading the dial frequency

| Key | Default | Meaning |
|---|---|---|
| `rig.rigctld` | `"127.0.0.1:4532"` | Hamlib `rigctld` address. Only read when `beacon.report_frequency` is on. The beacon only ever sends the read-frequency command; the radio is never keyed. |
| `rig.poll_s` | `5` | Seconds between frequency reads, 1 to 60. |

## `[beacon]`: what is sent

The live frequency and busy state are **public** on Atlas, so every report is off until you turn
it on.

| Key | Default | Meaning |
|---|---|---|
| `beacon.heartbeat_s` | `120` | Seconds between heartbeats, at least 60. A frequency change sends one sooner (at least 20 s apart, at most 60 an hour). |
| `beacon.report_frequency` | `false` | Send the dial frequency (from rigctld) and the matching channel's modem. |
| `beacon.report_busy` | `false` | Accepted, not sent yet: the beacon can't observe busy yet. |
| `beacon.report_detected` | `false` | Send which configured modems are running (needs `detect.enabled`). |
| `beacon.sync_channels` | `"off"` | `"off"`, `"pull"` or `"push"`: keep the channel list in step with Atlas. See [Channels and sync](channels.md#sync-with-atlas). |
| `beacon.sync_every_h` | `6` | Hours between syncs when `sync_channels` is `pull` or `push`, 1 to 168. A sync also runs at start and after every reload. |

## `[detect]`: which modems are running

| Key | Default | Meaning |
|---|---|---|
| `detect.enabled` | `false` | Check which local TCP ports are listening (it never connects to them). Linux and Windows. |
| `detect.interval_s` | `60` | Seconds between checks, 10 to 3600. |
| `detect.processes` | `false` | Also log modem program names. Needs a build with `--features procs`; log only. |

## `[[node]]`: the gateway

Exactly one `[[node]]` per config.

| Key | Default | Meaning |
|---|---|---|
| `node.callsign` | (required) | The gateway's callsign with SSID, e.g. `N0CALL-10`. |
| `node.id` | `""` | The Atlas gateway id (a UUID). Empty: found by callsign among the gateways your key manages. Set it if two listings share the callsign. |

## `[[node.channel]]`: the gateway's channels

One table per channel. A channel is identified by its frequency, modem and variant, exactly as on
Atlas. See [Channels and sync](channels.md) for what they are used for.

| Key | Default | Meaning |
|---|---|---|
| `node.channel.modem` | (required) | Atlas modem id: `packet`, `robust-packet`, `pactor`, `ardop`, `vara-hf`, `vara-fm`, `mercury`, `xara`, `data2g`, `aether-hf`, `whale`, `vardefm`, `modem73`, `ion-hf`, `freedata`, `other`. |
| `node.channel.variant` | none | The modem's variant, from Atlas's list for that modem (table below). Modems without a list take any text up to 32 characters. `channels add` and the add forms fill in Atlas's default when you leave it out. A row without one still matches its Atlas channel when Atlas has exactly one on that frequency and modem (see [Channels](channels.md#the-conflict-rule)). |
| `node.channel.frequency_hz` | none | Dial frequency in Hz, 100 kHz to 1.3 GHz. A channel without one only names the modem: it is never matched by frequency and never pushed to Atlas. |
| `node.channel.service_code` | `PUBLIC` | Atlas service code: 1 to 16 capital letters or digits. The service code names the modem: `MERCURY`, `XARA`, `DATA2G`, `AETHER`, `MODEM73`, `IONHF` and `VARDEFM` mean those modems and can't be used for others. (Atlas publishes channels of all seven of those modems under their own code even if you choose `PUBLIC`.) |
| `node.channel.host` | the modem's usual port | Where detection looks for the modem, `host:port` on this machine. Stays local: never sent to Atlas. |

Variants Atlas accepts:

| Modem | Variants |
|---|---|
| packet | 1200, 2400, 4800, 9600, 19200, 38400 |
| pactor | 1 · 1,2 · 1,2,3 · 2 · 2,3 · 3 · 1,2,3,4 · 2,3,4 · 3,4 · 4 |
| ardop | 200, 500, 1000, 2000, 2000 FM |
| vara-hf, mercury | 500, 2300, 2750 |
| vara-fm, vardefm | NARROW, WIDE |
| xara | 500, 2300, 2750, FM NARROW, FM WIDE |
| data2g | 500, 1200, 2400 |
| aether-hf | 500, 2300 |
| modem73 | 2400 |
| others | any text |

Defaults used when adding a channel without a variant (Atlas's): packet 1200, pactor 1,2,3,4,
ardop 2000, vara-hf / mercury / xara / aether-hf 2300, vara-fm / vardefm NARROW, data2g /
modem73 2400.

Values the beacon wrote before it knew these rules still load; `channels add`/`edit`, the
editors and `channels push` check new and changed rows strictly.

## Example

```toml
[atlas]
url = "https://atlas.openrms.dev"
key_file = "key"

[beacon]
report_frequency = true
sync_channels = "pull"

[[node]]
callsign = "N0CALL-10"

[[node.channel]]
modem = "vara-hf"
variant = "2300"
frequency_hz = 14105000
host = "127.0.0.1:8300"
```
