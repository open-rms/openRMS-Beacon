<#
.SYNOPSIS
openrms-beacon installer for Windows: downloads the release for this machine, checks it against
the release's sha256sums.txt, then runs
  openrms-beacon service install --yes <your options>
which copies the program to %ProgramFiles%\openrms-beacon and installs the Windows service.
The program folder is added to the machine PATH. Never prompts, except for the UAC prompt when
it is not already running as an administrator.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File install.ps1 -Version X.Y.Z -Callsign N0CALL-10 -KeyFile .\key.txt

.EXAMPLE
powershell -ExecutionPolicy Bypass -File install.ps1 -FromFile .\openrms-beacon.exe -Callsign N0CALL-10

.NOTES
Exit codes: those of `service install` (0 ok, 1 failed, 2 refused, 3 installed but not running);
1 for download, checksum or install failures.
-KeyFromEnv needs an already elevated PowerShell: the UAC prompt starts a new process that
doesn't see this session's variables, and the key is never passed on a command line.
#>
[CmdletBinding()]
param(
    # Release to install (default: the latest, via the GitHub API; the newest pre-release while
    # there is no full release).
    [string]$Version = "",
    # Install this program instead of downloading (no checksum: you supplied it).
    [string]$FromFile = "",
    # Where releases live; the archive is fetched from <BaseUrl>/v<Version>/<asset>.
    [string]$BaseUrl = "https://github.com/open-rms/openRMS-Beacon/releases/download",
    # The desktop build (tray and window) instead of the headless one.
    [switch]$Gui,
    # Only install the program (to %ProgramFiles%\openrms-beacon and PATH), no service.
    [switch]$NoService,
    # Passed to `service install` (see `openrms-beacon service install --help`).
    [string]$Callsign = "",
    [string]$AtlasUrl = "",
    [string]$Rigctld = "",
    [string]$Config = "",
    [string]$KeyFile = "",
    [string]$KeyFromEnv = "",
    [switch]$NoStart,
    [switch]$NoEnable,
    [switch]$NoGuiAutostart,
    [switch]$DryRun,
    [switch]$Json,
    # Set when this script re-ran itself elevated: keep the window open at the end.
    [switch]$Elevated
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"  # Invoke-WebRequest is very slow with the progress bar
$repo = "open-rms/openRMS-Beacon"

function Exit-Install([string]$msg) {
    Write-Error "install.ps1: $msg" -ErrorAction Continue
    if ($Elevated) { Read-Host "Press Enter to close" | Out-Null }
    exit 1
}

# Paths the elevated copy must find: it starts in another folder.
foreach ($name in "FromFile", "Config", "KeyFile") {
    $v = Get-Variable -Name $name -ValueOnly
    if ($v) { Set-Variable -Name $name -Value (Resolve-Path -LiteralPath $v).Path }
}

$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
    ).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin -and -not $DryRun) {
    if ($KeyFromEnv) {
        Exit-Install "-KeyFromEnv needs an elevated PowerShell (Run as administrator): the elevated copy wouldn't see `$env:$KeyFromEnv. Or use -KeyFile."
    }
    $argv = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "`"$PSCommandPath`"", "-Elevated")
    foreach ($p in $PSBoundParameters.GetEnumerator()) {
        if ($p.Value -is [switch]) {
            if ($p.Value) { $argv += "-$($p.Key)" }
        } else {
            $argv += "-$($p.Key)", "`"$($p.Value)`""
        }
    }
    Write-Output "asking for an administrator (UAC) to install the service"
    try {
        $proc = Start-Process -FilePath "powershell.exe" -ArgumentList $argv -Verb RunAs -Wait -PassThru
    } catch {
        Exit-Install "not elevated: $($_.Exception.Message)"
    }
    exit $proc.ExitCode
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("openrms-beacon-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    if ($FromFile) {
        $exe = $FromFile
    } else {
        $arch = switch ($env:PROCESSOR_ARCHITECTURE) {
            "AMD64" { "x86_64" }
            "ARM64" { "x86_64" }  # Windows on ARM runs the x86_64 build (emulated)
            default { Exit-Install "no release build for $env:PROCESSOR_ARCHITECTURE; build from source (see README)" }
        }
        if (-not $Version) {
            # releases/latest skips pre-releases (404 while there are only those): then the newest
            # release of any kind. OPENRMS_BEACON_API: another API base (tests).
            $api = if ($env:OPENRMS_BEACON_API) { $env:OPENRMS_BEACON_API } else { "https://api.github.com/repos/$repo" }
            try {
                $Version = (Invoke-RestMethod "$api/releases/latest").tag_name
            } catch {
                try {
                    $Version = @(Invoke-RestMethod "$api/releases?per_page=1")[0].tag_name
                } catch {
                    Exit-Install "couldn't look up the latest release; pass -Version"
                }
            }
            if (-not $Version) { Exit-Install "couldn't read the latest version; pass -Version" }
        }
        $Version = $Version.TrimStart("v")
        $kind = if ($Gui) { "openrms-beacon-gui" } else { "openrms-beacon" }
        $name = "$kind-$Version-windows-$arch"
        $asset = "$name.zip"
        Write-Output "downloading $asset"
        try {
            Invoke-WebRequest -UseBasicParsing "$BaseUrl/v$Version/$asset" -OutFile (Join-Path $tmp $asset)
            Invoke-WebRequest -UseBasicParsing "$BaseUrl/v$Version/sha256sums.txt" -OutFile (Join-Path $tmp "sha256sums.txt")
        } catch {
            Exit-Install "download failed: $($_.Exception.Message)"
        }
        # The line for exactly this file ("<hash>  <name>" or "<hash> *<name>").
        $want = Get-Content (Join-Path $tmp "sha256sums.txt") | ForEach-Object {
            $f = $_ -split "\s+", 2
            if ($f.Count -eq 2 -and $f[1].TrimStart("*") -eq $asset) { $f[0].ToLower() }
        } | Select-Object -First 1
        if (-not $want) { Exit-Install "$asset is not listed in sha256sums.txt" }
        $got = (Get-FileHash -Algorithm SHA256 (Join-Path $tmp $asset)).Hash.ToLower()
        if ($got -ne $want) { Exit-Install "checksum mismatch for $asset (got $got, want $want); not installing" }
        Write-Output "checksum ok"
        Expand-Archive -LiteralPath (Join-Path $tmp $asset) -DestinationPath $tmp
        $exe = Join-Path $tmp "$name\openrms-beacon.exe"
        if (-not (Test-Path -LiteralPath $exe)) { Exit-Install "the archive has no openrms-beacon.exe" }
    }

    $binDir = Join-Path $env:ProgramFiles "openrms-beacon"
    if ($DryRun) {
        Write-Output "would add $binDir to the machine PATH"
    } else {
        # The machine PATH, unexpanded (it holds %SystemRoot%...), written back as REG_EXPAND_SZ.
        $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey(
            "SYSTEM\CurrentControlSet\Control\Session Manager\Environment", $true)
        $path = $key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if (-not (($path -split ";") | Where-Object { $_.TrimEnd("\") -eq $binDir })) {
            $key.SetValue("Path", ($path.TrimEnd(";") + ";" + $binDir), [Microsoft.Win32.RegistryValueKind]::ExpandString)
            Write-Output "added $binDir to the machine PATH (new terminals see it)"
        }
        $key.Close()
    }

    if ($NoService) {
        if (-not $DryRun) {
            New-Item -ItemType Directory -Force -Path $binDir | Out-Null
            Copy-Item -LiteralPath $exe -Destination (Join-Path $binDir "openrms-beacon.exe") -Force
        }
        Write-Output "installed $binDir\openrms-beacon.exe"
        $code = 0
    } else {
        # `service install` copies the program into place (stopping a running service first).
        $a = @("service", "install")
        if (-not $DryRun) { $a += "--yes" } else { $a += "--dry-run" }
        if ($Config) { $a = @("--config", $Config) + $a }
        if ($Callsign) { $a += "--callsign", $Callsign }
        if ($AtlasUrl) { $a += "--atlas-url", $AtlasUrl }
        if ($Rigctld) { $a += "--rigctld", $Rigctld }
        if ($KeyFile) { $a += "--key-file", $KeyFile }
        if ($KeyFromEnv) { $a += "--key-from-env", $KeyFromEnv }
        if ($NoStart) { $a += "--no-start" }
        if ($NoEnable) { $a += "--no-enable" }
        if ($NoGuiAutostart) { $a += "--no-gui-autostart" }
        if ($Json) { $a += "--json" }
        & $exe @a
        $code = $LASTEXITCODE
    }
} finally {
    Remove-Item -Recurse -Force -LiteralPath $tmp -ErrorAction SilentlyContinue
}
if ($Elevated) { Read-Host "Press Enter to close" | Out-Null }
exit $code
