# Installs the .msi on a clean Windows machine and uses the app the way a
# person would (#146): open it, save data through the SDK, close it, reopen
# it, check the data is still there, uninstall. Saves screenshots to -Out.
#
#   pwsh .github/windows-smoke.ps1 -Msi PATH -Out DIR
param([Parameter(Mandatory)][string]$Msi, [Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
New-Item -ItemType Directory -Force $Out | Out-Null
$Msi = (Resolve-Path $Msi).Path
$Out = (Resolve-Path $Out).Path
$data = Join-Path $env:APPDATA 'dev.youdahedb.desktop'
$cred = Join-Path $data 'credential.json'
$env:PYTHONPATH = Join-Path $PSScriptRoot '../sdk/python'
Add-Type -AssemblyName System.Windows.Forms, System.Drawing

function Shot($name) {
  $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
  $bmp.Save((Join-Path $Out "$name.png"))
  $g.Dispose(); $bmp.Dispose()
}
function Until($what, $seconds, [scriptblock]$test) {
  $end = (Get-Date).AddSeconds($seconds)
  while ((Get-Date) -lt $end) {
    if (& $test) { return }
    Start-Sleep -Milliseconds 250
  }
  Shot 'failed'
  throw "timed out after ${seconds}s: $what"
}
function Port { try { (Get-Content -Raw $cred | ConvertFrom-Json).port } catch { $null } }
function Msiexec($verb, $log) {
  $p = Start-Process msiexec -Wait -PassThru -ArgumentList $verb, "`"$Msi`"", '/qn', '/norestart', '/l*v', "`"$Out\$log`""
  if ($p.ExitCode -ne 0) { throw "msiexec $verb failed: $($p.ExitCode)" }
}
function Open {
  $p = Start-Process $exe -PassThru
  Until 'the server to start and log in' 60 { Port }
  Until 'the window' 30 { $p.Refresh(); $p.MainWindowHandle -ne 0 }
  if ($p.MainWindowTitle -ne 'youdaheDB') { throw "window title: $($p.MainWindowTitle)" }
  $p
}
function Close($p) {
  if (-not $p.CloseMainWindow()) { throw 'the window did not take a close' }
  Until 'the app to exit' 20 { $p.HasExited }
  Until 'the server to stop' 10 { -not (Get-Process youdahedb-server -ErrorAction Ignore) }
  if (Port) { throw 'credential.json still names a port after quitting' }
}

if (Test-Path $data) { throw "$data already exists: this needs a clean profile" }
Msiexec '/i' 'install.log'
$exe = Get-ChildItem "$env:ProgramFiles\youdaheDB" -Filter 'youdahedb-app.exe' -Recurse | Select-Object -First 1 -ExpandProperty FullName
if (-not $exe) { throw 'the installer put no youdahedb-app.exe in Program Files' }
if (-not (Get-ChildItem "$env:ProgramData\Microsoft\Windows\Start Menu", "$env:APPDATA\Microsoft\Windows\Start Menu" -Recurse -Filter 'youdaheDB*.lnk')) { throw 'no Start menu shortcut' }
Write-Host "installed: $exe"

$p = Open
Start-Sleep 6; Shot '1-welcome'
# only this user may read the login and the users file
$me = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
foreach ($f in $cred, (Join-Path $data 'users')) {
  $sids = @((Get-Acl $f).GetAccessRules($true, $true, [System.Security.Principal.SecurityIdentifier]) | ForEach-Object { $_.IdentityReference.Value })
  if ($sids.Count -ne 1 -or $sids[0] -ne $me) { throw "${f}: access for $($sids -join ', ')" }
}
Write-Host 'login files are private'
python -c "from youdahedb import Client; db = Client.desktop(); db.insert('users', '42', {'name': 'Ada', 'city': 'London'}); print('saved', db.get_doc('users', '42'))"

$shell = New-Object -ComObject WScript.Shell
[void]$shell.AppActivate($p.Id); Start-Sleep 1
$shell.SendKeys('{ENTER}'); Start-Sleep 10; Shot '2-app'
$shell.SendKeys('^2'); Start-Sleep 3; Shot '3-data'
Close $p
Write-Host 'closed: app and server gone'

$p = Open
python -c "from youdahedb import Client; d = Client.desktop().get_doc('users', '42'); print('after a restart', d); assert d['name'] == 'Ada'"
Close $p

Msiexec '/x' 'uninstall.log'
if (Test-Path $exe) { throw 'uninstall left the app behind' }
if (-not (Test-Path (Join-Path $data 'data'))) { throw "uninstall deleted the person's data" }
Write-Host 'uninstalled; the data is still there'
