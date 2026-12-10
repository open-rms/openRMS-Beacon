# Troubleshooting

Start with:

```
openrms-beacon check            # config, key, rigctld, Atlas and the gateway; sends nothing
openrms-beacon status           # what the running beacon is doing
openrms-beacon logs -n 100      # its recent log
journalctl -u openrms-beacon    # the service's log (Linux)
```

**"no running beacon answered"** (exit code 3): the beacon isn't running, or you can't reach its
socket. Start it (`sudo systemctl start openrms-beacon`, or `openrms-beacon run`). For the system
service your user must be in the `openrms-beacon` group (`sudo usermod -aG openrms-beacon $USER`,
then log out and in). `OPENRMS_BEACON_SOCKET` points the commands at another socket.

**Installed but not running (exit code 3 from `service install`)**: usually no key yet. Run
`sudo -u openrms-beacon openrms-beacon --config /etc/openrms-beacon/beacon.toml login`.

**"the config must not contain an API key"**: an `ormk_...` key is in `beacon.toml`. Move it to
the key file (see [Install](install.md#the-key)).

**"key file ... is readable by others"**: `chmod 600` the key file.

**Atlas 401**: the key expired or was revoked. Run `openrms-beacon login`.

**Atlas 403 on `status down` or `channels push`**: the key lacks `gateways:write`. Run
`openrms-beacon login` for a new key.

**"no gateway with callsign ..." / "gateway not found"**: the callsign in `[[node]]` (with SSID) isn't
among the gateways your key manages. Check it on Atlas, or set `node.id`.

**rigctld errors**: only matter with `report_frequency = true`. Check `rig.rigctld` and that
`rigctld` runs (`rigctld -m <model> -r <port>`). The beacon keeps the last good frequency for 5
minutes, then sends heartbeats without it.

**Atlas warns `frequency_unlisted`**: the dial is more than 3 kHz from every channel Atlas lists.
Add the channel (`channels add ...`) and push it (`channels push --yes`), or retune. A `local only`
channel isn't on Atlas yet. See [Channels](channels.md#frequency_unlisted).

**Atlas warns `modem_unlisted`**: the reported modem isn't on any of Atlas's channels for the
gateway; same fix.

**`channels push` refused, "claimed Winlink listing"**: its channels come from Winlink; change them
there. Pull still works.

**"the channels changed since you loaded them"** / **"Atlas's channels changed since that
preview"**: someone (or the automatic sync) changed the list while you were looking. Look again
and redo the change.

**"channel sync stopped until the next reload"**: Atlas refused an automatic sync (the reason
follows). Fix it, then `openrms-beacon reload`.

**Tray icon missing (Linux)**: your desktop has no tray host; see [Tray](tray-tui-gui.md#tray-openrms-beacon-tray-desktop-build).
`openrms-beacon gui` opens the window directly.

**"429" / too many requests**: the beacon waits as long as Atlas asks before sending anything.
Per key per hour: 120 heartbeats, 600 reads, 600 writes, 30 declared-state changes.

**My comments in `beacon.toml` disappeared**: `config set`, `channels ...` and the editors rewrite
the file without comments. The previous file is in `beacon.toml.bak`.
