# Install

`openrms-beacon` runs on Linux (x86_64, aarch64, and best effort armv7, armv6, riscv64) and
Windows (x86_64, aarch64). macOS is not a target.

## Which download

Each release has two kinds of archive:

- **Headless** (`openrms-beacon-<version>-linux-<arch>.tar.gz`, `-windows-<arch>.zip`): the
  beacon, the command line and the terminal view. Static on Linux, so it runs anywhere,
  Raspberry Pi included. Pick it for servers, Pis and machines you reach over SSH.
- **Desktop** (`openrms-beacon-gui-<version>-linux-x86_64.tar.gz`, `-windows-x86_64.zip`): the
  same plus the tray icon and the window. Linux needs glibc 2.35 or newer and GTK 3
  (`libgtk-3-0`, and `libayatana-appindicator3-1` for the tray icon). x86_64 only for now.

Check the download against the release's `sha256sums.txt`. The binaries are not signed yet: on
Windows, SmartScreen may say "Windows protected your PC": choose **More info**, then **Run
anyway**.

## Linux: one command

`install.sh` downloads the headless build for this machine, checks it, installs
`/usr/local/bin/openrms-beacon` and sets up the service. It never prompts, so it works over SSH
and from Ansible:

```
sudo sh install.sh --version X.Y.Z --callsign N0CALL-10 --key-from-env ORMK_KEY
sudo sh install.sh --from-file ./openrms-beacon --callsign N0CALL-10   # a binary you copied
sh install.sh --user --version X.Y.Z --callsign N0CALL-10              # no root: a user service
```

Without `--version` it installs the latest release, or the newest pre-release while there is
no full release yet.

The same installer is built into the binary:

```
sudo openrms-beacon service install --yes --callsign N0CALL-10 --key-from-env ORMK_KEY
     [--user] [--config beacon.toml] [--atlas-url URL] [--rigctld host:port] [--key-file FILE]
     [--no-start] [--enable | --no-enable] [--no-gui-autostart] [--dry-run] [--json]
sudo openrms-beacon service uninstall --yes [--purge]
openrms-beacon service start|stop|restart|enable|disable|status [--user]
```

It creates the `openrms-beacon` system user, `/etc/openrms-beacon/beacon.toml` (all reports
off), the key in `/var/lib/openrms-beacon/key`, the systemd unit, and a polkit rule so members of
the `openrms-beacon` group can start, stop and restart the service and use its control socket:

```
sudo usermod -aG openrms-beacon $USER     # then log out and in again
```

Running it again with the same flags changes nothing; changed flags rewrite only what changed
(the old config is kept as `.bak`). `--dry-run` shows every step without doing it. Exit codes:
0 done, 1 failed, 2 refused (no `--yes`, not root, a missing flag), 3 installed but not running
(no key yet, or it failed to start: see `journalctl -u openrms-beacon`).

With the desktop build, `service install` also starts the tray at desktop login for every user
(`--user`: for you only); `--no-gui-autostart` skips that.

## Windows

The beacon installs as a Windows service. From PowerShell (it asks UAC for an administrator
unless it already is one):

```
powershell -ExecutionPolicy Bypass -File install.ps1 -Callsign N0CALL-10 -KeyFile .\key.txt
powershell -ExecutionPolicy Bypass -File install.ps1 -FromFile .\openrms-beacon.exe -Callsign N0CALL-10   # offline
```

`install.ps1` downloads the zip for this machine (`-Gui` for the desktop build, `-Version` to pin; the default
is the latest release, or the newest pre-release while there is no full release),
checks it against `sha256sums.txt`, adds `%ProgramFiles%\openrms-beacon` to the machine PATH and
runs `openrms-beacon service install --yes` with your options: `-Callsign`, `-AtlasUrl`, `-Rigctld`,
`-Config`, `-KeyFile`, `-KeyFromEnv`, `-NoStart`, `-NoEnable`, `-NoGuiAutostart`, `-DryRun`, `-Json`.
`-KeyFromEnv` works only from a PowerShell that is already elevated (the UAC copy can't see your
variables, and the key never goes on a command line). Without the script, from an elevated
terminal, `openrms-beacon service install --yes --callsign N0CALL-10 ...` takes the same flags as
on Linux (not `--user`). Not an administrator: it refuses with exit code 2.

What it sets up:

| What | Where |
|---|---|
| program | `%ProgramFiles%\openrms-beacon\openrms-beacon.exe` |
| config, log, control file | `%ProgramData%\openrms-beacon\` (`beacon.toml`, `logs\beacon.log`, `ctl`) |
| key | `%ProgramData%\openrms-beacon\private\key` |
| service | `openrms-beacon`, runs as LocalService, starts at boot (`--no-enable`: on demand), restarts after a crash |

Folder permissions: SYSTEM and Administrators full control, LocalService modify, local Users read
(the config folder) or nothing (`private`, the key). If `%ProgramData%\openrms-beacon` already
exists and Administrators don't own it, the install refuses: any user can create folders there, so
check and remove it first. An existing `beacon.toml` is kept and trusted (it says where the key is
sent).

**Who can control it.** Local users may start, stop and query the service (its security
descriptor, `sc sdshow openrms-beacon`, grants interactive users start, stop and pause; changing
the service stays with administrators), and may read the `ctl` file, so the tray, `status`,
`logs`, `config set`, `channels` and `status down` work without UAC. The trade-off: any local
user can change the beacon's settings (not `atlas.url` or the key file) and declare the gateway's
state. The key itself is never reachable through the control channel. Changing "start at boot"
(`service enable|disable`) needs an administrator.

With the desktop build, the tray starts at login for every user (`--no-gui-autostart` skips
that); each user can turn it off for themselves in the tray.

`service start|stop|restart|enable|disable|status` and `service uninstall [--purge]` work as on
Linux. `--purge` also removes config, key, logs, the program and its PATH entry.

**VARA, Winlink Express, Trimode and rigctld can keep running in your desktop session.** The
service only connects to them over TCP on 127.0.0.1, which works across sessions.

Signing in for the service: in an elevated terminal, `openrms-beacon --config
"%ProgramData%\openrms-beacon\beacon.toml" login`. The window's sign-in page can do it only when
the window runs as an administrator, since only administrators can write the key's folder.

Not a service: `openrms-beacon run` in your own session works too, with the config in
`%APPDATA%\openrms-beacon\beacon.toml` (start from `beacon.example.toml` in the zip). To start it
at log on, from a Command Prompt run as administrator:

```
schtasks /Create /TN "openrms-beacon" /SC ONLOGON /RU "%USERNAME%" /IT /RL LIMITED /TR "\"C:\Program Files\openrms-beacon\openrms-beacon.exe\" run"
```

Its control file is `%LOCALAPPDATA%\openrms-beacon\ctl`. The zip's `packaging\windows\README.md`
has more (restart on failure, a log file, hiding the console window).

On a new Windows machine, SmartScreen may warn about the unsigned program (**More info, Run
anyway**), and Defender may scan it on first run.

## The key

The beacon needs an openRMS Atlas API key. The easy way, once `beacon.toml` exists:

```
openrms-beacon login
# for the service:
sudo -u openrms-beacon openrms-beacon --config /etc/openrms-beacon/beacon.toml login
```

It prints a web address and a code. Open the address on any device, sign in to openRMS and enter
the code. The beacon then makes its own key (90 days, renews itself 30 days before it expires)
and saves it as `key_file` next to the config, readable only by its owner. Neither the sign-in
nor the key is ever printed or logged. The window has a **Sign in** screen that does the same.

Or make one by hand at https://auth.openrms.dev/keys for the **Atlas** audience with the scopes
`heartbeat`, `gateways:read` and `gateways:write` (needed for channel push and declaring the
gateway down), save it as the file `key` next to `beacon.toml` (`chmod 600 key`), or put it in
the `ORMK_KEY` environment variable. Keys made by hand don't renew themselves: the beacon warns
14 and 3 days before one expires.

## Check it

```
openrms-beacon check     # config, key, rigctld and Atlas, and which gateway it found; sends nothing
openrms-beacon run       # in the foreground, logging to the terminal (the service does this for you)
openrms-beacon status    # what the running beacon is doing
```

Next: [turn on the reports you want](configuration.md#beacon-what-is-sent) and [set up your
channels](channels.md).

## Build it yourself

Download a release's source archive (**Source code (tar.gz)** on its release page) and unpack
it. You need Rust 1.85 or newer (Debian 13's packaged `rustc` works) and a C compiler. In the
unpacked folder:

```
cargo build --release --locked                     # headless
cargo build --release --locked --features gui      # desktop (Debian: apt install pkg-config libgtk-3-dev)
cargo build --release --locked --no-default-features   # smallest: no terminal view
```
