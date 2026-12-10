# Tray, terminal view and window

All three are clients of the running beacon's control socket: they show what `status` shows
and change what `config set`, `channels` and `status down` change. None of them ever reads the
API key. On Windows the control channel is loopback TCP with a token in a file (see
[Install](install.md#windows)); it works the same way.

## Terminal view: `openrms-beacon tui`

A full-screen, keyboard-driven view. It works over SSH and is in every build except
`--no-default-features`. Switch screens with Tab or 1 to 5; `r` refreshes, `q` quits.

| Screen | What it shows | Keys |
|---|---|---|
| 1 Status | per gateway: last heartbeat (age, result, Atlas's warnings), the rate limiter, key expiry, how Atlas lists it, any declared state | |
| 2 Channels | dial frequency, detection, sync mode; the channels, where each comes from (`config`, `config + Atlas`, `local only`, `Atlas only`) and which one the dial is on | Up/Down, `a` add, Enter edit, `d` delete, `p` pull preview, `u` push preview, `y` apply |
| 3 Log | the beacon's log | Up/Down, PgUp/PgDn, Home, End follows |
| 4 Declare state | down / offline / ok, note, until (checked as you type) | Up/Down field, Enter edit, `s` send, `c` clear |
| 5 Config | the main settings, edited in place | Enter edit, `e` the whole file in `$VISUAL`/`$EDITOR` |

It refreshes every 2 seconds (Atlas itself once a minute, or on `r`), keeps trying when the beacon
isn't running, and prints `status` instead when its output isn't a terminal.

## Tray: `openrms-beacon tray` (desktop build)

The icon's colour **and shape** say how the beacon is doing:

| Icon | Meaning |
|---|---|
| green circle | heartbeats are going through |
| amber triangle | a warning: rigctld not answering, `frequency_unlisted`, the gateway is marked down |
| red crossed circle | an error: heartbeats failing, Atlas refusing the key |
| grey ring | the beacon isn't running |

The menu: **Open GUI** (its label says the state in words), **Open config**, **Start / Stop /
Restart service**, **Start on boot**, **Start tray at login**, **Exit tray** (only the tray; the
beacon keeps running). On Windows the tooltip says why; Linux tray icons have no tooltip, so the
window's header line does.

Linux needs a tray host: KDE and most panels (waybar and others) have one; on GNOME install the
"AppIndicator and KStatusNotifierItem Support" extension. Without one, `tray` opens the window
instead, except when started at login, where it waits up to 15 seconds for the panel and then
exits quietly.

## Window: `openrms-beacon gui` (desktop build)

The terminal view's screens with buttons and forms (Ctrl+1 to Ctrl+6 switch screens), plus
**Sign in**, which runs `login` and shows the address and code to enter. The Channels screen has
**Add channel**, **Edit** and **Delete** per row, and **Pull from Atlas...** / **Push to
Atlas...**, which show the change and wait for **Apply**. Refused changes stay in the form with
the reason under it. Every field has a label screen readers announce.
