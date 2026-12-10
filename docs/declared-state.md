# Declaring the gateway down

When you take the gateway off the air on purpose (antenna work, a power cut, a holiday), tell
Atlas, so users don't try to connect and your listing doesn't look broken:

```
openrms-beacon status down --note "PA replacement" --until 3d    # maintenance
openrms-beacon status offline --until 2026-12-24                 # off the air
openrms-beacon status ok                                          # back on the air
openrms-beacon status                                             # what Atlas shows now
```

- `down` (maintenance) and `offline` mark the gateway on Atlas; `ok` clears the mark.
- `--until`: when the mark ends by itself. A date (`2026-12-12`: the end of that day, your local
  time), a local date and time (`2026-12-12T18:00`), one with `Z` or an offset
  (`2026-12-12T18:00:00Z`), or a duration (`6h`, `3d`). It must be in the future and at most 30
  days ahead; the default is 72 hours. A date's end can fall past the 30 days (the 30th day
  from now, say): then the mark ends exactly 30 days from now instead, and the command says so
  (`note  --until capped to ...`). A later date, or a time past the 30 days, is refused. Send it again to extend it.
- `--note`: one line shown on Atlas, at most 200 characters.
- `--node CALLSIGN`: which gateway, if your config has more than one (it can have only one today).

An openRMS listing leaves the Winlink-compatible feed (what Pat shows) while marked. A claimed
Winlink listing leaves that feed only if your callsign is verified; otherwise the mark shows on
the openRMS site only.

This needs a key with the `gateways:write` scope (`openrms-beacon login` makes one). Atlas allows
30 changes an hour per key. With the beacon running, the change goes through it; without it, the
command uses the key directly (if your user can read the key file).

While the gateway is marked, heartbeats keep going and the log says "still marked down" as a
reminder; the tray turns amber. The terminal view (`tui`, screen 4) and the window (**Declare
state**) do the same as these commands.
