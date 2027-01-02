# Use a disposable Windows account. The setup registers in HKCU and adds its Start menu shortcut.
param(
  [Parameter(Mandatory)] [string] $Setup,
  [Parameter(Mandatory)] [string] $Build,
  [Parameter(Mandatory)] [string] $Bin,
  [Parameter(Mandatory)] [string] $Notices
)
$ErrorActionPreference = 'Stop'
$appKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\ClastBrowser.clast-dev.browser_is1'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Clast Browser.lnk'
if ((Test-Path -LiteralPath $appKey) -or (Test-Path -LiteralPath $shortcut)) {
  throw 'Installer smoke needs a Windows account without Clast Browser installed.'
}

$root = Join-Path $env:TEMP "clast-installer-$([guid]::NewGuid())"
$app = Join-Path $root 'Clast Browser'
$shell = Join-Path $app 'clast-browser-shell.exe'
$exe = Join-Path $app 'clast-browser.exe'
$unowned = Join-Path $app 'keep.txt'
$oldState = $env:CLAST_BROWSER_STATE_DIR
$env:CLAST_BROWSER_STATE_DIR = Join-Path $root 'browser-state'
$stateFile = Join-Path $env:CLAST_BROWSER_STATE_DIR 'keep-profile.txt'
$options = '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART'
$install = '{0} /DIR="{1}"' -f $options, $app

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

function Test-Install {
  $version = & $exe --version
  if ($LASTEXITCODE -ne 0 -or $version -cne $Build) {
    throw "Installed clast-browser --version printed '$version', expected '$Build'."
  }
  $repo = Split-Path $PSScriptRoot
  $files = @{
    'clast-browser.exe' = Join-Path $Bin 'clast-browser.exe'
    'clast-browser-shell.exe' = Join-Path $Bin 'clast-browser-shell.exe'
    'LICENSE' = Join-Path $repo 'LICENSE'
    'NOTICE' = Join-Path $repo 'NOTICE'
    'THIRD-PARTY-NOTICES.md' = $Notices
  }
  foreach ($name in $files.Keys) {
    if ((Get-FileHash -LiteralPath (Join-Path $app $name)).Hash -ne
        (Get-FileHash -LiteralPath $files[$name]).Hash) { throw "Installed $name differs from its source." }
  }
  $link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut)
  if ($link.TargetPath -ne $shell -or -not (Test-Path -LiteralPath $appKey)) {
    throw 'The Start menu or Installed apps entry is missing.'
  }
  Write-Host "ok: clast-browser --version is $version, installed files and Start menu shortcut match"
}

try {
  New-Item -ItemType Directory -Path $app, $env:CLAST_BROWSER_STATE_DIR | Out-Null
  Set-Content -LiteralPath $stateFile -Value 'profile'
  # A first install must refuse to overwrite a file it does not own.
  Set-Content -LiteralPath $exe -Value 'existing command'
  Invoke-Installer $Setup $install 'unowned command' 'Setup found existing Clast Browser files.'
  if ((Get-Content -LiteralPath $exe) -ne 'existing command') { throw 'Setup replaced an unowned file.' }
  Remove-Item -LiteralPath $exe

  Invoke-Installer $Setup $install 'install'
  Test-Install
  $uninstaller = (Get-ChildItem -LiteralPath $app -Filter 'unins*.exe').FullName
  Set-Content -LiteralPath $unowned -Value 'unowned'
  $locked = [IO.File]::Open($shell, 'Open', 'Read', 'Read')
  try {
    $busy = 'Quit Clast Browser, including its tray icon'
    Invoke-Installer $Setup $install 'upgrade with locked shell' $busy
    Invoke-Installer $uninstaller $options 'uninstall with locked shell' $busy
  } finally {
    $locked.Dispose()
  }
  Test-Install

  Set-Content -LiteralPath $shell -Value 'old shell'
  Invoke-Installer $Setup $install 'upgrade'
  Test-Install
  Invoke-Installer $uninstaller $options 'uninstall'
  $remaining = Get-ChildItem -LiteralPath $app -Force | Where-Object FullName -NE $unowned
  if ($remaining -or ((Test-Path -LiteralPath $shortcut, $appKey) -contains $true)) {
    throw 'Uninstall left files or a Windows entry behind.'
  }
  if ((Get-Content -LiteralPath $unowned) -ne 'unowned' -or
      (Get-Content -LiteralPath $stateFile) -ne 'profile') {
    throw 'Uninstall changed an unowned file or browser state.'
  }
} finally {
  $env:CLAST_BROWSER_STATE_DIR = $oldState
  # Keep the setup logs on a CI failure. The runner is disposable.
  if (-not (Test-Path -LiteralPath $appKey)) {
    Remove-Item -LiteralPath $root -Recurse -Force
  }
}
