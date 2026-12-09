@echo off
rem Runs openrms-beacon from Task Scheduler, logging to %APPDATA%\openrms-beacon\beacon.log.
rem The log is rolled to beacon.log.1 at start when it is over 1 MB.
setlocal
set "DIR=%APPDATA%\openrms-beacon"
if not exist "%DIR%" mkdir "%DIR%"
if exist "%DIR%\beacon.log" for %%F in ("%DIR%\beacon.log") do if %%~zF GTR 1048576 move /y "%DIR%\beacon.log" "%DIR%\beacon.log.1" >nul
"%~dp0openrms-beacon.exe" --config "%DIR%\beacon.toml" run >> "%DIR%\beacon.log" 2>&1
exit /b %ERRORLEVEL%
