# Builds the x64 installer with ISCC from Inno Setup 6.
param(
  [Parameter(Mandatory)] [ValidatePattern('^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$')] [string] $Label,
  [Parameter(Mandatory)] [string] $OutputDirectory,
  [Parameter(Mandatory)] [string] $Notices,
  [switch] $DebugBuild,
  [switch] $Smoke
)
$ErrorActionPreference = 'Stop'
$out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
$noticesFile = (Resolve-Path -LiteralPath $Notices).Path
if ((Get-Item -LiteralPath $noticesFile).Length -eq 0) { throw 'Third-party notices are empty.' }

$compiler = Get-Command ISCC.exe -CommandType Application -ErrorAction SilentlyContinue
if ($compiler) { $iscc = $compiler.Source } else {
  $iscc = @([Environment]::GetEnvironmentVariable('ProgramFiles(x86)'), $env:ProgramFiles) |
    ForEach-Object { Join-Path $_ 'Inno Setup 6\ISCC.exe' } |
    Where-Object { Test-Path -LiteralPath $_ } |
    Select-Object -First 1
}
if (-not $iscc) { throw 'Install Inno Setup 6 to build the Windows installer.' }
if ([System.Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture -ne 'X64') {
  throw 'Build the Windows installer in x64 PowerShell.'
}

$originalBuild = $env:CLAST_BROWSER_BUILD
$originalTarget = $env:CARGO_TARGET_DIR
Push-Location (Split-Path $PSScriptRoot)
try {
  if (-not $DebugBuild -and (git status --porcelain)) { throw 'Release builds require a clean checkout.' }
  $commit = git rev-parse --short HEAD
  if ($LASTEXITCODE) { throw 'Could not read the Git commit.' }
  $build = if ($Label.EndsWith(".$commit")) { $Label } else { "$Label+$commit" }
  $env:CLAST_BROWSER_BUILD = $build
  $env:CARGO_TARGET_DIR = Join-Path $PWD 'target'
  $buildProfile = if ($DebugBuild) { 'debug' } else { 'release' }
  $cargoArgs = @('build', '--locked', '-p', 'clast-browser-cli', '-p', 'clast-browser-shell',
    '--bin', 'clast-browser', '--bin', 'clast-browser-shell')
  if (-not $DebugBuild) { $cargoArgs += '--release' }
  & cargo @cargoArgs
  if ($LASTEXITCODE) { throw 'Could not build the Windows binaries.' }

  $bin = Join-Path $env:CARGO_TARGET_DIR $buildProfile
  $defines = @("/DReleaseLabel=$Label", "/DOutputDirectory=$out", "/DBuildDirectory=$bin", "/DNotices=$noticesFile")
  & $iscc @defines (Join-Path $PSScriptRoot 'windows-installer.iss')
  if ($LASTEXITCODE) { throw 'Could not build the Windows installer.' }
  $setup = Join-Path $out "Clast-Browser-$Label-windows-x64-setup.exe"
  Write-Host "wrote $setup"
  if ($Smoke) {
    & (Join-Path $PSScriptRoot 'windows-installer-smoke.ps1') $setup $build $bin $noticesFile
  }
} finally {
  Pop-Location
  $env:CLAST_BROWSER_BUILD = $originalBuild
  $env:CARGO_TARGET_DIR = $originalTarget
}
