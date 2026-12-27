param(
    [switch]$Uninstall
)

$ErrorActionPreference = "Stop"
$clsid = "{7A8E2B41-9D3C-4E5F-B2A1-6C4D8E0F1A23}"
$destDir = "C:\Program Files\AWC\vcam"
$destDll = Join-Path $destDir "awc_mf_vcam.dll"

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    Write-Error "Please run install-vcam.ps1 as Administrator (required for HKLM FrameServer registration)."
    exit 1
}

if ($Uninstall) {
    if (Test-Path $destDll) {
        & regsvr32.exe /u /s $destDll
    }
    $regPath = "HKLM:\SOFTWARE\Classes\CLSID\$clsid"
    if (Test-Path $regPath) {
        Remove-Item -Path $regPath -Recurse -Force
    }
    if (Test-Path $destDll) {
        Remove-Item -Path $destDll -Force -ErrorAction SilentlyContinue
    }
    Write-Output "Unregistered AWC Camera ($clsid)."
    exit 0
}

$srcDll = Join-Path $PSScriptRoot "awc_mf_vcam.dll"
if (-not (Test-Path $srcDll)) {
    Write-Error "awc_mf_vcam.dll not found next to install-vcam.ps1 ($srcDll)."
    exit 1
}

New-Item -ItemType Directory -Force -Path $destDir | Out-Null
Unblock-File -Path $srcDll -ErrorAction SilentlyContinue
Copy-Item -Path $srcDll -Destination $destDll -Force
Unblock-File -Path $destDll -ErrorAction SilentlyContinue

# Ensure NT AUTHORITY\LOCAL SERVICE (FrameServer) can read & execute the DLL.
& icacls.exe $destDir /grant "*S-1-5-19:(OI)(CI)(RX)" /T | Out-Null

$proc = Start-Process -FilePath "regsvr32.exe" -ArgumentList "/s", "`"$destDll`"" -Wait -PassThru
if ($proc.ExitCode -ne 0) {
    Write-Error "regsvr32 failed with exit code $($proc.ExitCode)."
    exit $proc.ExitCode
}

$inproc = Get-ItemProperty -Path "HKLM:\SOFTWARE\Classes\CLSID\$clsid\InprocServer32" -ErrorAction SilentlyContinue
if (-not $inproc) {
    Write-Error "Verification failed: HKLM CLSID registration missing."
    exit 1
}
Write-Output "Registered AWC Camera successfully: $($inproc.'(default)')"
