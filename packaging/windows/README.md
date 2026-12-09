# openrms-beacon on Windows

VARA, RMS Trimode and rigctld usually run only while the sysop is logged in, so the default is a
**Task Scheduler** task that starts at log on. A WinSW service (`openrms-beacon.xml`) is the
alternative for stations that run headless from boot.

## Install

1. Unzip `openrms-beacon-<ver>-windows-x86_64.zip` to `C:\Program Files\openrms-beacon\`.
   The binaries are unsigned: if SmartScreen says "Windows protected your PC", choose
   **More info → Run anyway** (or right-click the exe, Properties, tick **Unblock**).
2. Create `%APPDATA%\openrms-beacon\` and copy `beacon.example.toml` there as `beacon.toml`.
   Edit it (callsign, channels, opt-ins).
3. Save the key (one line, `ormk_…`) as `%APPDATA%\openrms-beacon\key`. `%APPDATA%` is private
   to your account.
4. Check it, from a Command Prompt:

   ```
   "C:\Program Files\openrms-beacon\openrms-beacon.exe" check
   ```

## Task Scheduler (default)

From a Command Prompt (not as administrator):

```
schtasks /Create /TN "openrms-beacon" /SC ONLOGON /RL LIMITED /TR "\"C:\Program Files\openrms-beacon\run-beacon.cmd\""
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
`%ProgramData%\openrms-beacon\`, which other users can read by default: restrict the key file
with the `icacls` line given there.
