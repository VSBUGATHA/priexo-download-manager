# PRIEXO Offline Windows 11 Browser Extension & Native Messaging Setup
# Supports Chromium browsers (Chrome, Edge, Brave, Opera, Opera GX, Vivaldi, Helium, Chromium, Arc)
# and Gecko/Firefox browsers (Firefox, Firefox Dev/Nightly/ESR, Zen Browser, Waterfox, LibreWolf, Floorp).
[CmdletBinding()]
param(
  [string]$AppPath,
  [switch]$RegisterOnly,
  [switch]$Unregister,
  [switch]$NoPause
)

$ErrorActionPreference = 'Stop'
$BundleRoot = $PSScriptRoot
$ChromiumDir = Join-Path $BundleRoot 'chromium'
$FirefoxDir = Join-Path $BundleRoot 'firefox'
$FirefoxEsrDir = Join-Path $BundleRoot 'firefox-esr'
$BundledHost = Join-Path $BundleRoot 'native-host\priexo-native-host.exe'
$ParentHost = Join-Path (Split-Path -Parent $BundleRoot) 'priexo-native-host.exe'
if (-not (Test-Path $BundledHost) -and (Test-Path $ParentHost)) {
  $BundledHost = $ParentHost
}
$ChromeExtId = 'mmcdeiglkbfbicdjboocmhehodogilfl'
$GeckoExtId = 'priexo@priexodl.site'

$AppDataDir = Join-Path $env:APPDATA 'PRIEXO'
$BinDir = Join-Path $AppDataDir 'bin'
$HostExe = Join-Path $BinDir 'priexo-native-host.exe'
$NmDir = Join-Path $AppDataDir 'native-messaging'
$ChromiumManifest = Join-Path $NmDir 'dev.priexo.host.chromium.json'
$FirefoxManifest = Join-Path $NmDir 'dev.priexo.host.firefox.json'

function Find-PriexoExe {
  if ($AppPath -and (Test-Path $AppPath)) { return (Resolve-Path $AppPath).Path }
  $appPathFile = Join-Path $AppDataDir 'app-path'
  $candidates = @()
  if (Test-Path $appPathFile) {
    $saved = (Get-Content $appPathFile -Raw -ErrorAction SilentlyContinue)
    if ($saved) { $candidates += $saved.Trim() }
  }
  $candidates += @(
    (Join-Path (Split-Path -Parent $BundleRoot) 'priexo.exe'),
    (Join-Path $BundleRoot 'priexo.exe'),
    (Join-Path $env:LOCALAPPDATA 'PRIEXO\priexo.exe'),
    (Join-Path $env:LOCALAPPDATA 'Programs\PRIEXO\priexo.exe'),
    (Join-Path $env:ProgramFiles 'PRIEXO\priexo.exe')
  )
  foreach ($c in $candidates) {
    if ($c -and (Test-Path $c)) { return (Resolve-Path $c).Path }
  }
  return $null
}

function Ensure-VendorNativeMessagingKeys {
  $chromiumKeys = @(
    'HKCU:\Software\Google\Chrome\NativeMessagingHosts\dev.priexo.host',
    'HKCU:\Software\Chromium\NativeMessagingHosts\dev.priexo.host',
    'HKCU:\Software\Microsoft\Edge\NativeMessagingHosts\dev.priexo.host',
    'HKCU:\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\dev.priexo.host',
    'HKCU:\Software\Vivaldi\NativeMessagingHosts\dev.priexo.host',
    'HKCU:\Software\Opera Software\NativeMessagingHosts\dev.priexo.host',
    'HKCU:\Software\imput\Helium\NativeMessagingHosts\dev.priexo.host'
  )
  $firefoxKeys = @(
    'HKCU:\Software\Mozilla\NativeMessagingHosts\dev.priexo.host',
    'HKCU:\Software\Waterfox\NativeMessagingHosts\dev.priexo.host',
    'HKCU:\Software\LibreWolf\NativeMessagingHosts\dev.priexo.host'
  )
  foreach ($k in $chromiumKeys) {
    if (-not (Test-Path $k)) { New-Item -Path $k -Force | Out-Null }
    Set-Item -Path $k -Value $ChromiumManifest
  }
  foreach ($k in $firefoxKeys) {
    if (-not (Test-Path $k)) { New-Item -Path $k -Force | Out-Null }
    Set-Item -Path $k -Value $FirefoxManifest
  }
}

function Remove-VendorNativeMessagingKeys {
  $allKeys = @(
    'HKCU:\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\dev.priexo.host',
    'HKCU:\Software\Vivaldi\NativeMessagingHosts\dev.priexo.host',
    'HKCU:\Software\Opera Software\NativeMessagingHosts\dev.priexo.host',
    'HKCU:\Software\Waterfox\NativeMessagingHosts\dev.priexo.host',
    'HKCU:\Software\LibreWolf\NativeMessagingHosts\dev.priexo.host'
  )
  foreach ($k in $allKeys) {
    if (Test-Path $k) { Remove-Item -Path $k -Force -ErrorAction SilentlyContinue }
  }
}

function Find-InstalledBrowsers {
  $defs = @(
    @{ Id = 'chrome'; Name = 'Google Chrome'; Family = 'chromium'; Page = 'chrome://extensions'; Exes = @("$env:ProgramFiles\Google\Chrome\Application\chrome.exe", "${env:ProgramFiles(x86)}\Google\Chrome\Application\chrome.exe", "$env:LOCALAPPDATA\Google\Chrome\Application\chrome.exe") },
    @{ Id = 'edge'; Name = 'Microsoft Edge'; Family = 'chromium'; Page = 'edge://extensions'; Exes = @("${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe", "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe") },
    @{ Id = 'brave'; Name = 'Brave'; Family = 'chromium'; Page = 'brave://extensions'; Exes = @("$env:ProgramFiles\BraveSoftware\Brave-Browser\Application\brave.exe", "${env:ProgramFiles(x86)}\BraveSoftware\Brave-Browser\Application\brave.exe", "$env:LOCALAPPDATA\BraveSoftware\Brave-Browser\Application\brave.exe") },
    @{ Id = 'opera'; Name = 'Opera'; Family = 'chromium'; Page = 'opera://extensions'; Exes = @("$env:LOCALAPPDATA\Programs\Opera\opera.exe", "$env:ProgramFiles\Opera\opera.exe") },
    @{ Id = 'operagx'; Name = 'Opera GX'; Family = 'chromium'; Page = 'opera://extensions'; Exes = @("$env:LOCALAPPDATA\Programs\Opera GX\opera.exe", "$env:ProgramFiles\Opera GX\opera.exe") },
    @{ Id = 'vivaldi'; Name = 'Vivaldi'; Family = 'chromium'; Page = 'vivaldi://extensions'; Exes = @("$env:LOCALAPPDATA\Vivaldi\Application\vivaldi.exe", "$env:ProgramFiles\Vivaldi\Application\vivaldi.exe") },
    @{ Id = 'helium'; Name = 'Helium'; Family = 'chromium'; Page = 'chrome://extensions'; Exes = @("$env:LOCALAPPDATA\imput\Helium\Application\chrome.exe", "$env:ProgramFiles\imput\Helium\Application\chrome.exe") },
    @{ Id = 'chromium'; Name = 'Chromium / Ungoogled'; Family = 'chromium'; Page = 'chrome://extensions'; Exes = @("$env:LOCALAPPDATA\Chromium\Application\chrome.exe", "$env:ProgramFiles\Chromium\Application\chrome.exe") },
    @{ Id = 'firefox'; Name = 'Mozilla Firefox'; Family = 'firefox'; Page = 'about:debugging#/runtime/this-firefox'; Exes = @("$env:ProgramFiles\Mozilla Firefox\firefox.exe", "${env:ProgramFiles(x86)}\Mozilla Firefox\firefox.exe") },
    @{ Id = 'firefox-dev'; Name = 'Firefox Developer Edition'; Family = 'firefox-xpi'; Page = 'about:debugging#/runtime/this-firefox'; Exes = @("$env:ProgramFiles\Firefox Developer Edition\firefox.exe") },
    @{ Id = 'zen'; Name = 'Zen Browser'; Family = 'firefox-xpi'; Page = 'about:debugging#/runtime/this-firefox'; Exes = @("$env:ProgramFiles\Zen Browser\zen.exe", "$env:LOCALAPPDATA\Zen Browser\zen.exe") },
    @{ Id = 'waterfox'; Name = 'Waterfox (ESR engine)'; Family = 'firefox-esr'; Page = 'about:debugging#/runtime/this-firefox'; Exes = @("$env:ProgramFiles\Waterfox\waterfox.exe", "$env:LOCALAPPDATA\Waterfox\waterfox.exe") },
    @{ Id = 'librewolf'; Name = 'LibreWolf'; Family = 'firefox-esr'; Page = 'about:debugging#/runtime/this-firefox'; Exes = @("$env:ProgramFiles\LibreWolf\librewolf.exe", "$env:LOCALAPPDATA\Programs\LibreWolf\librewolf.exe") },
    @{ Id = 'floorp'; Name = 'Floorp'; Family = 'firefox-esr'; Page = 'about:debugging#/runtime/this-firefox'; Exes = @("$env:ProgramFiles\Ablaze Floorp\floorp.exe", "$env:LOCALAPPDATA\Ablaze Floorp\floorp.exe") }
  )
  $found = @()
  foreach ($d in $defs) {
    $hit = $d.Exes | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
    if ($hit) {
      $d.Exe = $hit
      $found += [pscustomobject]$d
    }
  }
  return $found
}

Write-Host ""
Write-Host "===========================================================" -ForegroundColor Cyan
Write-Host "  PRIEXO Download Manager - Offline Windows 11 Extension" -ForegroundColor Cyan
Write-Host "  Version 1.0.0 | Chrome ID: $ChromeExtId" -ForegroundColor DarkCyan
Write-Host "===========================================================" -ForegroundColor Cyan
Write-Host ""

if ($Unregister) {
  if (Test-Path $HostExe) { & $HostExe unregister | Out-Null }
  elseif (Test-Path $BundledHost) { & $BundledHost unregister | Out-Null }
  Remove-VendorNativeMessagingKeys
  Write-Host "[OK] Native messaging host unregistered for this Windows user." -ForegroundColor Yellow
  if (-not $NoPause) { Read-Host "Press Enter to exit" }
  exit 0
}

# 1. Stage priexo-native-host.exe into %APPDATA%\PRIEXO\bin and record app-path if missing/found.
New-Item -ItemType Directory -Force -Path $BinDir, $NmDir | Out-Null
try {
  Copy-Item -Path $BundledHost -Destination $HostExe -Force
} catch {
  if (-not (Test-Path $HostExe)) { throw }
  Write-Host "[INFO] Keeping running native host at $HostExe" -ForegroundColor DarkYellow
}

$foundApp = Find-PriexoExe
if ($foundApp) {
  Set-Content -Path (Join-Path $AppDataDir 'app-path') -Value $foundApp -NoNewline -Encoding UTF8
  Write-Host "[OK] Linked PRIEXO app: $foundApp" -ForegroundColor Green
} else {
  Write-Host "[WARN] priexo.exe was not auto-detected. Launch priexo.exe once or pass -AppPath <path>." -ForegroundColor Yellow
}

# 2. Register native messaging bridge for all browsers.
& $HostExe register --host-path $HostExe | Out-Null
if ($LASTEXITCODE -ne 0) { throw "Native host registration failed with exit code $LASTEXITCODE" }
Ensure-VendorNativeMessagingKeys
Write-Host "[OK] Registered native messaging bridge (Chrome, Edge, Brave, Opera/GX, Vivaldi, Helium, Chromium, Firefox, Zen, Waterfox, LibreWolf)." -ForegroundColor Green
Write-Host ""
Write-Host "Offline extension paths:" -ForegroundColor White
Write-Host "  Chromium (Chrome/Edge/Brave/Opera/Vivaldi/Helium/Arc): $ChromiumDir" -ForegroundColor Gray
Write-Host "  Firefox >=140 / Zen / Dev Edition:                     $FirefoxDir" -ForegroundColor Gray
Write-Host "  Firefox ESR / Waterfox / Floorp / LibreWolf:           $FirefoxEsrDir" -ForegroundColor Gray
Write-Host "  XPI/ZIP Packages:                                      $(Join-Path $BundleRoot 'packages')" -ForegroundColor Gray
Write-Host ""

$browsers = Find-InstalledBrowsers
if ($browsers.Count -gt 0) {
  Write-Host "Detected Windows 11 browsers:" -ForegroundColor White
  for ($i = 0; $i -lt $browsers.Count; $i++) {
    Write-Host ("  [{0}] {1,-26} -> {2}" -f ($i + 1), $browsers[$i].Name, $browsers[$i].Page)
  }
} else {
  Write-Host "No standard browser paths auto-detected; load the unpacked folder manually in your browser." -ForegroundColor Yellow
}

if ($RegisterOnly -or $browsers.Count -eq 0) {
  if (-not $NoPause) { Read-Host "Press Enter to exit" }
  exit 0
}

Write-Host ""
Write-Host "Enter a browser number to copy the extension folder & open that browser (or Q to finish):" -ForegroundColor Cyan
while ($true) {
  $choice = (Read-Host "Browser # (or Q)").Trim()
  if ($choice -match '^[qQ]$' -or [string]::IsNullOrWhiteSpace($choice)) { break }
  $idx = 0
  if (-not [int]::TryParse($choice, [ref]$idx) -or $idx -lt 1 -or $idx -gt $browsers.Count) {
    Write-Host "Invalid choice." -ForegroundColor Red
    continue
  }
  $b = $browsers[$idx - 1]
  $targetPath = switch ($b.Family) {
    'chromium' { $ChromiumDir }
    'firefox-esr' { Join-Path $FirefoxEsrDir 'manifest.json' }
    default { Join-Path $FirefoxDir 'manifest.json' }
  }
  Set-Clipboard -Value $b.Page
  Write-Host "Copied extensions page URL to clipboard: $($b.Page)" -ForegroundColor Green
  Write-Host "Folder/Manifest to load: $targetPath" -ForegroundColor Yellow
  Start-Process -FilePath $b.Exe
  $copyFolder = (Read-Host "Press Enter to copy folder/manifest path to clipboard for Load dialog (or S to skip)").Trim()
  if ($copyFolder -notmatch '^[sS]$') {
    Set-Clipboard -Value $targetPath
    Write-Host "Copied path to clipboard: $targetPath" -ForegroundColor Green
  }
}
