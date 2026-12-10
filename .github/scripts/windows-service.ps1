# The Windows service end to end on a CI runner (an administrator): install.ps1 -FromFile against
# a local mock Atlas, idempotent re-install, status over the control channel, restart, stop,
# start, uninstall --purge from the installed copy, and nothing left. Prints the service log and
# sc.exe's view whatever happens.
param([Parameter(Mandatory)][string]$Exe)
$ErrorActionPreference = "Stop"
$name = "openrms-beacon"
$data = Join-Path $env:ProgramData $name
$bin = Join-Path $env:ProgramFiles "$name\$name.exe"
$beats = Join-Path $env:RUNNER_TEMP "beats.txt"
$port = 18080
$fail = 0

function Check([bool]$ok, [string]$what) {
    if ($ok) { Write-Output "ok    $what" } else { Write-Output "FAIL  $what"; $script:fail = 1 }
}
function Wait-Until([scriptblock]$cond, [int]$secs) {
    $t = [DateTime]::Now.AddSeconds($secs)
    while ([DateTime]::Now -lt $t) { if (& $cond) { return $true }; Start-Sleep -Milliseconds 500 }
    return $false
}
function Beats { if (Test-Path $beats) { @(Get-Content $beats).Count } else { 0 } }

$mock = Start-Process python -ArgumentList "$PSScriptRoot\mock_atlas.py", $port, $beats -PassThru -NoNewWindow
try {
    # No -Version and only pre-releases: releases/latest 404s, the newest pre-release is used
    # (the download then fails: the mock has no zip).
    $up = Wait-Until { try { Invoke-RestMethod "http://127.0.0.1:$port/api/v1/me/gateways" | Out-Null; $true } catch { $false } } 20
    Check $up "mock Atlas up"
    $env:OPENRMS_BEACON_API = "http://127.0.0.1:$port/gh"
    $o = & "$PSScriptRoot\..\..\install.ps1" -NoService -BaseUrl "http://127.0.0.1:$port/dl" 2>&1 | Out-String
    Remove-Item Env:OPENRMS_BEACON_API
    Check ($o -match "downloading openrms-beacon-9\.9\.9-windows-x86_64\.zip") "install.ps1 falls back to the newest pre-release: $o"

    $env:CI_BEACON_KEY = "ormk_ci.not-a-real-key.sig"
    & "$PSScriptRoot\..\..\install.ps1" -FromFile $Exe -Callsign N0CALL-10 `
        -AtlasUrl "http://127.0.0.1:$port" -KeyFromEnv CI_BEACON_KEY -Json
    Check ($LASTEXITCODE -eq 0) "install.ps1 exit $LASTEXITCODE"
    Check (Test-Path $bin) "program in Program Files"
    $mpath = [Environment]::GetEnvironmentVariable("Path", "Machine")
    Check ($mpath -like "*$env:ProgramFiles\$name*") "program folder on the machine PATH"
    Check (Wait-Until { (Beats) -ge 1 } 30) "the service sent a heartbeat"

    $again = & $Exe service install --yes --callsign N0CALL-10 --atlas-url "http://127.0.0.1:$port" --json
    Write-Output $again
    $j = $again | ConvertFrom-Json
    Check ($LASTEXITCODE -eq 0 -and -not $j.changed) "second install changes nothing (exit $LASTEXITCODE)"
    Write-Output "probe: $($j.probe | ConvertTo-Json -Compress)"
    # The service must still read its key after a re-install (it lost it in round 1).
    $n = Beats
    & $Exe service restart; Check ($LASTEXITCODE -eq 0) "restart after the second install"
    Check (Wait-Until { (Beats) -gt $n } 30) "heartbeat after the second install (key still readable)"
    Write-Output "key ACL: $((Get-Acl (Join-Path $data 'private\key')).Sddl)"

    $st = & $bin service status --json | ConvertFrom-Json
    Check ($LASTEXITCODE -eq 0 -and $st.active -and $st.enabled) "service status: running, starts at boot"
    $s = & $bin status --json | ConvertFrom-Json
    Check ($LASTEXITCODE -eq 0 -and $s.nodes[0].id -eq "0b9b3c8e-1f0a-4d6e-9a43-5c1b2d3e4f50") "CLI status over the control channel"
    $acl = (Get-Acl (Join-Path $data "private")).Sddl
    Check ($acl -notmatch ";BU\)") "the key's folder has no Users entry: $acl"
    Check ((Get-Acl $data).Sddl -match ";BU\)") "the data folder lets Users read (ctl)"

    $n = Beats
    & $bin service restart; Check ($LASTEXITCODE -eq 0) "service restart"
    Check (Wait-Until { (Beats) -gt $n } 30) "heartbeat after restart"
    & $bin service disable; Check ($LASTEXITCODE -eq 0) "service disable"
    $st = & $bin service status --json | ConvertFrom-Json
    Check ($st.active -and $st.enabled -eq $false) "disable keeps it running, on demand"
    & $bin service enable; Check ($LASTEXITCODE -eq 0) "service enable"
    & $bin service stop; Check ($LASTEXITCODE -eq 0) "service stop"
    & $bin service status | Out-Null; Check ($LASTEXITCODE -eq 3) "status after stop: exit 3"
    Check (-not (Test-Path (Join-Path $data "ctl"))) "ctl removed on a clean stop"
    & $bin status | Out-Null; Check ($LASTEXITCODE -eq 3) "CLI status with no beacon: exit 3"
    & $bin service start; Check ($LASTEXITCODE -eq 0) "service start"
    & $bin service start; Check ($LASTEXITCODE -eq 0) "start again: no-op"
} catch {
    Write-Output "FAIL  $_"
    $fail = 1
} finally {
    Write-Output "---- sc.exe query / qc / sdshow"
    sc.exe query $name; sc.exe qc $name; sc.exe sdshow $name
    Write-Output "---- beacon.log"
    Get-Content (Join-Path $data "logs\beacon.log") -ErrorAction SilentlyContinue
}

try {
    # From the installed copy: the folder goes a few seconds after it exits.
    $out = & $bin service uninstall --yes --purge
    Write-Output $out
    Check ($LASTEXITCODE -eq 0) "uninstall --purge"
    Check (Wait-Until { -not (Test-Path (Split-Path $bin)) } 20) "Program Files folder gone"
    Check (-not (Test-Path $data)) "ProgramData folder gone"
    sc.exe query $name | Out-Null
    Check ($LASTEXITCODE -eq 1060) "service deleted (sc.exe 1060)"
    $mpath = [Environment]::GetEnvironmentVariable("Path", "Machine")
    Check ($mpath -notlike "*$env:ProgramFiles\$name*") "PATH entry removed"
    $run = Get-ItemProperty "HKLM:\Software\Microsoft\Windows\CurrentVersion\Run" -ErrorAction SilentlyContinue
    Check (-not $run."openrms-beacon-tray") "no tray autostart left"
} catch {
    Write-Output "FAIL  $_"
    $fail = 1
}
Stop-Process -Id $mock.Id -ErrorAction SilentlyContinue
exit $fail
