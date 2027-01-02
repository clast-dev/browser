# Builds the x64 installer with ISCC from Inno Setup 6.
param(
  [Parameter(Mandatory)] [ValidatePattern('^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$')] [string] $Label,
  [Parameter(Mandatory)] [string] $OutputDirectory,
  [Parameter(Mandatory)] [string] $Notices,
  [switch] $DebugBuild,
  [switch] $Smoke,
  [ValidatePattern('^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$')] [string] $BaselineLabel
)
$ErrorActionPreference = 'Stop'
if ($BaselineLabel -and (-not $DebugBuild -or -not $Smoke -or $BaselineLabel -eq $Label)) {
  throw 'A distinct baseline label requires both -DebugBuild and -Smoke.'
}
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
  $env:CARGO_TARGET_DIR = Join-Path $PWD 'target'
  $buildProfile = if ($DebugBuild) { 'debug' } else { 'release' }
  $cargoArgs = @('build', '--locked', '-p', 'clast-browser-cli', '-p', 'clast-browser-shell',
    '--bin', 'clast-browser', '--bin', 'clast-browser-shell')
  if (-not $DebugBuild) { $cargoArgs += '--release' }
  $bin = Join-Path $env:CARGO_TARGET_DIR $buildProfile

  function Build-Setup($PackageLabel, $Directory) {
    $build = if ($PackageLabel.EndsWith(".$commit")) { $PackageLabel } else { "$PackageLabel+$commit" }
    $env:CLAST_BROWSER_BUILD = $build
    & cargo @cargoArgs | Out-Host
    if ($LASTEXITCODE) { throw 'Could not build the Windows binaries.' }

    $defines = @("/DReleaseLabel=$PackageLabel", "/DOutputDirectory=$Directory", "/DBuildDirectory=$bin", "/DNotices=$noticesFile")
    & $iscc @defines (Join-Path $PSScriptRoot 'windows-installer.iss') | Out-Host
    if ($LASTEXITCODE) { throw 'Could not build the Windows installer.' }
    $setup = Join-Path $Directory "Clast-Browser-$PackageLabel-windows-x64-setup.exe"
    Write-Host "wrote $setup"
    @{
      Path = $setup
      Label = $PackageLabel
      Build = $build
      CommandHash = (Get-FileHash -LiteralPath (Join-Path $bin 'clast-browser.exe')).Hash
      ShellHash = (Get-FileHash -LiteralPath (Join-Path $bin 'clast-browser-shell.exe')).Hash
    }
  }

  $baseline = if ($BaselineLabel) { Build-Setup $BaselineLabel (Join-Path $out 'baseline') }
  $setup = Build-Setup $Label $out
  if ($Smoke) {
    & (Join-Path $PSScriptRoot 'windows-installer-smoke.ps1') -Setup $setup -Notices $noticesFile -Baseline $baseline
  }
} finally {
  Pop-Location
  $env:CLAST_BROWSER_BUILD = $originalBuild
  $env:CARGO_TARGET_DIR = $originalTarget
}
