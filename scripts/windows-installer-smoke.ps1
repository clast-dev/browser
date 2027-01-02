# Use a disposable Windows account. The setup registers in HKCU and adds its Start menu shortcut.
param(
  [Parameter(Mandatory)] [hashtable] $Setup,
  [Parameter(Mandatory)] [string] $Notices,
  [hashtable] $Baseline
)
$ErrorActionPreference = 'Stop'
$appKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\ClastBrowser.clast-dev.browser_is1'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Clast Browser.lnk'
$localAppData = [Environment]::GetFolderPath('LocalApplicationData')
$defaultApp = Join-Path $localAppData 'Programs\Clast Browser'
$defaultState = Join-Path $localAppData 'clast-browser'
if ((Test-Path -LiteralPath $appKey, $shortcut, $defaultApp, $defaultState) -contains $true) {
  throw 'Installer smoke needs a disposable Windows account without Clast Browser files or registration.'
}
if ($Baseline -and ($Baseline.CommandHash -eq $Setup.CommandHash -or $Baseline.ShellHash -eq $Setup.ShellHash)) {
  throw 'Upgrade smoke needs two distinct builds of the command and shell.'
}
$root = Join-Path $env:TEMP "clast-installer-$([guid]::NewGuid())"
$app = if ($Baseline) { $defaultApp } else { Join-Path $root 'Clast Browser' }
$shell = Join-Path $app 'clast-browser-shell.exe'
$exe = Join-Path $app 'clast-browser.exe'
$unowned = Join-Path $app 'keep.txt'
$oldState = $env:CLAST_BROWSER_STATE_DIR
$state = Join-Path $root 'browser-state'
$stateFile = Join-Path $state 'keep-profile.txt'
$options = '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART'
$install = if ($Baseline) { $options } else { '{0} /DIR="{1}"' -f $options, $app }

function Invoke-Installer($Path, $Options, $Step, $ExpectedFailure) {
  $log = Join-Path $root "$Step.log"
  $arguments = '{0} /LOG="{1}"' -f $Options, $log
  $process = Start-Process -FilePath $Path -ArgumentList $arguments -Wait -PassThru
  $passed = if ($ExpectedFailure) {
    $process.ExitCode -ne 0 -and
      (Select-String -LiteralPath $log -Pattern $ExpectedFailure -SimpleMatch -Quiet)
  } else {
    $process.ExitCode -eq 0
  }
  if (-not $passed) {
    if (Test-Path -LiteralPath $log) { Get-Content -LiteralPath $log }
    throw "$Step exited $($process.ExitCode)."
  }
  Write-Host "ok: $Step exited $($process.ExitCode)"
}

function Test-Install($Package) {
  $version = & $exe --version
  if ($LASTEXITCODE -ne 0 -or $version -cne $Package.Build) {
    throw "Installed clast-browser --version printed '$version', expected '$($Package.Build)'."
  }
  $repo = Split-Path $PSScriptRoot
  $hashes = @{
    'clast-browser.exe' = $Package.CommandHash
    'clast-browser-shell.exe' = $Package.ShellHash
    'LICENSE' = (Get-FileHash -LiteralPath (Join-Path $repo 'LICENSE')).Hash
    'NOTICE' = (Get-FileHash -LiteralPath (Join-Path $repo 'NOTICE')).Hash
    'THIRD-PARTY-NOTICES.md' = (Get-FileHash -LiteralPath $Notices).Hash
  }
  foreach ($name in $hashes.Keys) {
    if ((Get-FileHash -LiteralPath (Join-Path $app $name)).Hash -ne $hashes[$name]) {
      throw "Installed $name differs from its source."
    }
  }
  $link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut)
  if ($link.TargetPath -ne $shell -or $link.WorkingDirectory -ne $app -or
      (Get-ItemPropertyValue -LiteralPath $appKey -Name DisplayVersion) -ne $Package.Label) {
    throw 'The Start menu shortcut or Installed apps version is incorrect.'
  }
  Write-Host "ok: clast-browser --version is $version, installed files and Start menu shortcut match"
}

function Test-ShortcutLaunch {
  $oldSocket = $env:CLAST_BROWSER_SOCKET
  $oldAutostart = $env:CLAST_BROWSER_AUTOSTART
  $env:CLAST_BROWSER_SOCKET = Join-Path $state 'browser.sock'
  $env:CLAST_BROWSER_AUTOSTART = 'off'
  $process = $null
  try {
    $process = Start-Process -FilePath $shortcut -PassThru
    if (-not $process) { throw 'The installed shortcut did not start a process.' }
    $deadline = (Get-Date).AddSeconds(30)
    do {
      $process.Refresh()
      if ($process.HasExited) { throw "The installed shortcut exited $($process.ExitCode)." }
      if ($process.MainWindowHandle -ne [IntPtr]::Zero) {
        if ($process.Path -ne $shell) { throw 'The shortcut opened a different executable.' }
        Write-Host 'ok: the installed Start menu shortcut opened the browser window'
        return
      }
      Start-Sleep -Milliseconds 250
    } while ((Get-Date) -lt $deadline)
    throw 'The installed Start menu shortcut did not open a window within 30 seconds.'
  } finally {
    $env:CLAST_BROWSER_SOCKET = $oldSocket
    $env:CLAST_BROWSER_AUTOSTART = $oldAutostart
    if ($process -and -not $process.HasExited -and $process.Path -eq $shell) {
      $process.Kill()
      if (-not $process.WaitForExit(5000)) { throw 'The installed shell did not exit.' }
    }
  }
}

$passed = $false
$createdApp = $false
$env:CLAST_BROWSER_STATE_DIR = $state
try {
  New-Item -ItemType Directory -Path $app | Out-Null
  $createdApp = $true
  New-Item -ItemType Directory -Path $state | Out-Null
  Set-Content -LiteralPath $stateFile -Value 'profile'
  # A first install must refuse to overwrite a file it does not own.
  Set-Content -LiteralPath $exe -Value 'existing command'
  Invoke-Installer $Setup.Path $install 'unowned command' 'Setup found existing Clast Browser files.'
  if ((Get-Content -LiteralPath $exe) -ne 'existing command') { throw 'Setup replaced an unowned file.' }
  Remove-Item -LiteralPath $exe

  $first = if ($Baseline) { $Baseline } else { $Setup }
  Invoke-Installer $first.Path $install 'install'
  Test-Install $first
  $uninstaller = (Get-ChildItem -LiteralPath $app -Filter 'unins*.exe').FullName
  Set-Content -LiteralPath $unowned -Value 'unowned'
  $locked = [IO.File]::Open($shell, 'Open', 'Read', 'Read')
  try {
    $busy = 'Quit Clast Browser, including its tray icon'
    Invoke-Installer $Setup.Path $install 'upgrade with locked shell' $busy
    Invoke-Installer $uninstaller $options 'uninstall with locked shell' $busy
  } finally {
    $locked.Dispose()
  }
  Test-Install $first

  if (-not $Baseline) { Set-Content -LiteralPath $shell -Value 'old shell' }
  Invoke-Installer $Setup.Path $install 'upgrade'
  Test-Install $Setup
  if ($Baseline) {
    Test-ShortcutLaunch
    Invoke-Installer $Baseline.Path $install 'rollback'
    Test-Install $Baseline
  }
  Invoke-Installer $uninstaller $options 'uninstall'
  $remaining = Get-ChildItem -LiteralPath $app -Force | Where-Object FullName -NE $unowned
  if ($remaining -or ((Test-Path -LiteralPath $shortcut, $appKey) -contains $true)) {
    throw 'Uninstall left files or a Windows entry behind.'
  }
  if ((Get-Content -LiteralPath $unowned) -ne 'unowned' -or
      (Get-Content -LiteralPath $stateFile) -ne 'profile') {
    throw 'Uninstall changed an unowned file or browser state.'
  }
  $passed = $true
} finally {
  $env:CLAST_BROWSER_STATE_DIR = $oldState
  if ($createdApp -and (Test-Path -LiteralPath $appKey) -and
      (Get-ItemPropertyValue -LiteralPath $appKey -Name InstallLocation).TrimEnd('\') -eq $app) {
    $uninstaller = (Get-ChildItem -LiteralPath $app -Filter 'unins*.exe').FullName
    Invoke-Installer $uninstaller $options 'cleanup uninstall'
  }
  if ($passed) {
    Remove-Item -LiteralPath $unowned
    [IO.Directory]::Delete($app)
    Remove-Item -LiteralPath $root -Recurse -Force
  } else {
    Write-Host "Installer smoke logs are in $root."
  }
}
