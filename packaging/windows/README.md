# openrms-beacon on Windows

VARA, RMS Trimode and rigctld usually run only while the sysop is logged in, so the default is a
**Task Scheduler** task that starts at log on. A WinSW service (`openrms-beacon.xml`) is the
alternative for stations that run headless from boot.

## Install

1. Unzip `openrms-beacon-<ver>-windows-x86_64.zip`. Copy the contents of its top folder
   `openrms-beacon-<ver>-windows-x86_64\` to `C:\Program Files\openrms-beacon\`, then copy
   `packaging\windows\run-beacon.cmd` from there up next to `openrms-beacon.exe` (the script
   runs the exe beside it).
   The binaries are unsigned: if SmartScreen says "Windows protected your PC", choose
   **More info → Run anyway** (or right-click the exe, Properties, tick **Unblock**).
2. Create `%APPDATA%\openrms-beacon\` and copy `beacon.example.toml` there as `beacon.toml`.
   Edit it (callsign, channels, opt-ins).
3. Get a key: `"C:\Program Files\openrms-beacon\openrms-beacon.exe" login` (open the address it
   prints, enter the code), which saves `%APPDATA%\openrms-beacon\key`; or save a key you minted
   (one line, `ormk_…`) there yourself. `%APPDATA%` is private to your account.
4. Check it, from a Command Prompt:

   ```
   "C:\Program Files\openrms-beacon\openrms-beacon.exe" check
   ```

## Task Scheduler (default)

From a Command Prompt run as administrator (creating a log-on task needs it); `/RU` keeps the
task under your own account and `/RL LIMITED` runs it without admin rights:

```
schtasks /Create /TN "openrms-beacon" /SC ONLOGON /RU "%USERNAME%" /IT /RL LIMITED /TR "\"C:\Program Files\openrms-beacon\run-beacon.cmd\""
```

Then open Task Scheduler, find **openrms-beacon**, Properties:

- **Settings**: tick "If the task fails, restart every" **1 minute**, "Attempt to restart up to"
  **999** times; untick "Stop the task if it runs longer than 3 days".
- **Conditions**: untick "Start the task only if the computer is on AC power".
- To hide the console window, choose "Run whether user is logged on or not" on the **General**
  tab (Windows asks for your password).

`run-beacon.cmd` writes the log to `%APPDATA%\openrms-beacon\beacon.log` and rolls it to
`beacon.log.1` at start when it is over 1 MB. Stop the beacon with
`schtasks /End /TN openrms-beacon`; remove it with `schtasks /Delete /TN openrms-beacon`.

## WinSW service (alternative)

See the comments at the top of `openrms-beacon.xml`. The service runs as LocalSystem and reads
`%ProgramData%\openrms-beacon\`, which other users can read by default: restrict that folder
with the `icacls` line given there (the folder, not just the key: login and renewal replace the
key file, and the new file takes the folder's permissions).
