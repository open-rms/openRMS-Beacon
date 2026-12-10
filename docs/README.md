# openRMS Beacon user guide

`openrms-beacon` is a small program for RMS gateway sysops. It tells openRMS Atlas that your
gateway is up and, if you choose, which modem and frequency it is on right now (read from Hamlib
`rigctld`, read-only: the radio is never keyed). Everything it could share about your station is
off until you turn it on.

1. [Install](install.md): downloads, the Linux service, Windows, the API key.
2. [Configuration reference](configuration.md): every setting in `beacon.toml`.
3. [Channels and sync with Atlas](channels.md): add channels without editing the file, pull them
   from Atlas or push them to it, and how conflicts are settled.
4. [Declaring the gateway down](declared-state.md): maintenance and offline marks on Atlas.
5. [Tray, terminal view and window](tray-tui-gui.md).
6. [Troubleshooting](troubleshooting.md).

## What it sends

A heartbeat every 120 seconds (and one soon after the dial frequency changes) containing only:

- the software name and version;
- the current modem, from your channels;
- the dial frequency, **only with `report_frequency = true`**;
- which configured modems are running, **only with `report_detected = true`** and detection on.

No hostnames, addresses or other details about your machine. The live frequency is public on
Atlas, which is why it is off by default.

These pages are written to be published as they are (plain Markdown, relative links).
