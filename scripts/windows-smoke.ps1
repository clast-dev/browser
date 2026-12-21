# Runs the built clast-browser.exe on Windows the way an agent does, then as
# a second account that must get nothing. Makes and removes a local account,
# so it needs an administrator and is meant for a CI runner:
#
#   cargo build --bin clast-browser; ./scripts/windows-smoke.ps1
$ErrorActionPreference = 'Stop'
$built = Join-Path $PSScriptRoot '../target/debug/clast-browser.exe'
# The second account must be able to reach and run the binary.
$root = Join-Path $env:SystemDrive "clast-smoke-$PID"
$name = "clast$PID"
$exe = Join-Path $root 'clast-browser.exe'
$state = Join-Path $root 'state'
$shared = Join-Path $root 'shared'

function Check($what, $ok, $seen) {
  if (-not $ok) { throw "FAILED: ${what}: $seen" }
  Write-Host "ok: $what"
}

function Browser {
  # Notes for the person go to the error stream and stay out of the answer.
  $out = & $exe @args | Out-String
  if ($LASTEXITCODE -ne 0) { throw "clast-browser $args exited ${LASTEXITCODE}: $out" }
  $out.Trim()
}

# Runs a batch file as the second account and returns what it printed.
function AsOther($lines, [switch]$Keep) {
  $id = [guid]::NewGuid().ToString('N')
  $script = Join-Path $shared "$id.cmd"
  $log = Join-Path $shared "$id.log"
  Set-Content $script (@('@echo off') + $lines)
  $process = Start-Process cmd.exe -Credential $credential -WorkingDirectory $shared -PassThru `
    -WindowStyle Hidden -ArgumentList "/s /c `"`"$script`" > `"$log`" 2>&1`""
  if ($Keep) { return $process }
  if (-not $process.WaitForExit(60000)) { $process.Kill($true); throw "timed out: $lines" }
  if (-not (Test-Path $log)) { throw "the other account ran nothing: exit $($process.ExitCode)" }
  Get-Content $log -Raw
}

Get-CimInstance Win32_Process -Filter "Name like 'clast-browser%'" |
  ForEach-Object { Write-Host "already running: $($_.CommandLine)" }
New-Item -ItemType Directory $root, $shared | Out-Null
Copy-Item $built $exe
$password = "Aa1!$([guid]::NewGuid())"
$secure = ConvertTo-SecureString $password -AsPlainText -Force
New-LocalUser $name -Password $secure -AccountNeverExpires | Out-Null
$credential = [pscredential]::new("$env:COMPUTERNAME\$name", $secure)
$impostor = $null
try {
  icacls $shared /grant "${name}:(OI)(CI)F" | Out-Null
  $env:CLAST_BROWSER_STATE_DIR = $state

  # The first call starts the service, and it stays when that call is over.
  $export = Browser workspace
  $env:CLAST_BROWSER_TOKEN = ($export -split 'CLAST_BROWSER_TOKEN=')[1].Trim()
  $service = Get-CimInstance Win32_Process -Filter "Name='clast-browser.exe'" |
    Where-Object ExecutablePath -EQ $exe
  Check 'one service runs after the client that started it exited' `
    (@($service).Count -eq 1 -and $service.CommandLine -match ' serve ') ($service.CommandLine -join "`n")

  $page = 'data:text/html,<title>Smoke</title><input aria-label=Name><button ' +
    'onclick="document.title=1;out.textContent=''clicked for ''+document.querySelector(''input'').value">' +
    'Go</button><p id=out></p>'
  $tab = Browser open $page
  $before = Browser snapshot $tab
  Write-Host $before
  $field = [regex]::Match($before, 'textbox[^\n]*?\b(e\d+)\b').Groups[1].Value
  $button = [regex]::Match($before, 'button[^\n]*?\b(e\d+)\b').Groups[1].Value
  Browser type $tab $field 'Ada Lovelace' | Out-Null
  Browser click $tab $button | Out-Null
  $after = Browser snapshot $tab
  Write-Host $after
  Check 'the page reports the typed text and the click' ($after -match 'clicked for Ada Lovelace') $after
  $picture = Join-Path $root 'page.png'
  Browser screenshot $tab $picture | Out-Null
  Check 'a screenshot is written' ((Get-Item $picture).Length -gt 1000) $picture

  $socket = Join-Path $state 'browser.sock'
  $version = AsOther "`"$exe`" --version"
  Check 'the other account can run clast-browser' ($version -match '\d+\.\d+') $version
  $refused = AsOther @(
    "set CLAST_BROWSER_AUTOSTART=off", "set CLAST_BROWSER_SOCKET=$socket",
    "set CLAST_BROWSER_TOKEN=$env:CLAST_BROWSER_TOKEN", "`"$exe`" tabs")
  Check 'the other account cannot connect, even with a token' ($refused -match 'os error 5') $refused
  $denied = AsOther "type `"$(Join-Path $state 'owner-token')`""
  Check 'the other account cannot read the owner token' ($denied -match 'denied') $denied

  # The other way round: it takes the pipe first and lets anyone in. Only the
  # client's own check keeps the token from it.
  $taken = Join-Path $shared 'taken.sock'
  $hash = [Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($taken.ToLowerInvariant()))
  $pipe = 'clast-browser-' + [Convert]::ToHexString($hash[0..15]).ToLowerInvariant()
  $listen = Join-Path $shared 'listen.ps1'
  $heard = Join-Path $shared 'heard.txt'
  Set-Content $listen @"
`$rights = New-Object IO.Pipes.PipeSecurity
`$everyone = New-Object Security.Principal.SecurityIdentifier 'S-1-1-0'
`$rights.AddAccessRule((New-Object IO.Pipes.PipeAccessRule `$everyone, 'FullControl', 'Allow'))
`$server = New-Object IO.Pipes.NamedPipeServerStream '$pipe', 'InOut', 1, 'Byte', 'None', 0, 0, `$rights
Set-Content '$heard' 'listening'
`$server.WaitForConnection()
`$buffer = New-Object byte[] 4096
Set-Content '$heard' "heard `$(`$server.Read(`$buffer, 0, 4096)) bytes"
"@
  $impostor = AsOther "powershell -NoProfile -ExecutionPolicy Bypass -File `"$listen`"" -Keep
  foreach ($i in 1..150) { if (Test-Path $heard) { break }; Start-Sleep -Milliseconds 200 }
  Check 'the other account listens in place of the service' (Test-Path $heard) (Get-ChildItem $shared)
  $env:CLAST_BROWSER_SOCKET = $taken
  $env:CLAST_BROWSER_AUTOSTART = 'off'
  $answer = & $exe tabs 2>&1 | Out-String
  Check 'the client refuses its pipe' ($answer -match 'another account listens') $answer
  $impostor.WaitForExit(10000) | Out-Null
  $got = Get-Content $heard -Raw
  Check 'the other account was sent nothing' ($got -match 'heard 0 bytes') $got
} finally {
  if (Test-Path (Join-Path $state 'service.log')) { Get-Content (Join-Path $state 'service.log') }
  Get-Process clast-browser -ErrorAction SilentlyContinue |
    Where-Object Path -EQ $exe | Stop-Process -Force
  if ($impostor -and -not $impostor.HasExited) { $impostor.Kill($true) }
  Remove-LocalUser $name
  Start-Sleep 1
  Remove-Item $root -Recurse -Force -ErrorAction SilentlyContinue
}
# The refused call above left its own exit code.
exit 0
