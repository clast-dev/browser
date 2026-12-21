# Starts headless Chrome and the probe, then sends real OS input to the window.
$ErrorActionPreference = 'Stop'
$out = New-Item -ItemType Directory -Force "$PSScriptRoot/out"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type @'
using System; using System.Runtime.InteropServices;
public struct RECT { public int L, T, R, B; }
public static class U {
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref System.Drawing.Point p);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int w, int t, uint f);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, int x, int y, int d, IntPtr e);
  [DllImport("user32.dll")] public static extern void keybd_event(byte k, byte s, uint f, IntPtr e);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
}
'@ -ReferencedAssemblies System.Drawing.Primitives, System.Runtime.InteropServices
function Capture($name) {
  $s = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $b = New-Object System.Drawing.Bitmap $s.Width, $s.Height
  $g = [System.Drawing.Graphics]::FromImage($b)
  $g.CopyFromScreen(0, 0, 0, 0, $b.Size); $b.Save("$out/$name.png"); $g.Dispose(); $b.Dispose()
}
# The version the engine pins, as its Windows build.
$zip = 'https://storage.googleapis.com/chrome-for-testing-public/157.0.8103.78/win64/chrome-headless-shell-win64.zip'
Invoke-WebRequest $zip -OutFile "$env:RUNNER_TEMP\shell.zip"
Expand-Archive "$env:RUNNER_TEMP\shell.zip" "$env:RUNNER_TEMP\shell"
$chrome = "$env:RUNNER_TEMP\shell\chrome-headless-shell-win64\chrome-headless-shell.exe"
$page = ([Uri]"$PSScriptRoot/page.html").AbsoluteUri
$c = Start-Process $chrome -PassThru -ArgumentList '--remote-debugging-port=9333','--remote-allow-origins=*',"--user-data-dir=$env:RUNNER_TEMP\probe-profile",'--no-first-run',$page
$ws = $null
foreach ($i in 1..50) {
  try { $ws = (Invoke-RestMethod http://127.0.0.1:9333/json) | Where-Object type -eq 'page' | Select-Object -First 1 -Expand webSocketDebuggerUrl } catch {}
  if ($ws) { break }; Start-Sleep -Milliseconds 200
}
if (-not $ws) { throw 'Chrome gave no page' }
$p = Start-Process "$PSScriptRoot/target/release/windows-window-probe.exe" $ws -PassThru -RedirectStandardOutput "$out/log.jsonl" -RedirectStandardError "$out/stderr.txt"
foreach ($i in 1..100) { $p.Refresh(); if ($p.HasExited -or $p.MainWindowHandle -ne 0) { break }; Start-Sleep -Milliseconds 100 }
if ($p.HasExited) { Get-Content "$out/stderr.txt"; throw "probe exited $($p.ExitCode)" }
$h = $p.MainWindowHandle
Start-Sleep 3
"foreground set: $([U]::SetForegroundWindow($h)); is foreground: $([U]::GetForegroundWindow() -eq $h)"
Capture 'start'
$o = New-Object System.Drawing.Point 0, 0; [void][U]::ClientToScreen($h, [ref]$o)
[void][U]::SetCursorPos($o.X + 500, $o.Y + 400); Start-Sleep -Milliseconds 300
foreach ($i in 1..20) { [U]::mouse_event(2, 0, 0, 0, 0); [U]::mouse_event(4, 0, 0, 0, 0); Start-Sleep -Milliseconds 200 }
# Clicking the empty page blurred the field; click into it, then type.
[void][U]::SetCursorPos($o.X + 150, $o.Y + 42 + 138); Start-Sleep -Milliseconds 100
[U]::mouse_event(2, 0, 0, 0, 0); [U]::mouse_event(4, 0, 0, 0, 0); Start-Sleep -Milliseconds 400
foreach ($i in 1..60) { $k = [byte](65 + ($i % 26)); [U]::keybd_event($k, 0, 0, 0); [U]::keybd_event($k, 0, 2, 0); Start-Sleep -Milliseconds 130 }
Capture 'typed'
node "$PSScriptRoot/cdp.mjs" state 9333
# One notch down, then up again: the page's box follows its scroll position.
foreach ($i in 1..20) { [U]::mouse_event(0x800, 0, 0, $(if ($i % 2) { -120 } else { 120 }), 0); Start-Sleep -Milliseconds 400 }
Capture 'scrolled'
node "$PSScriptRoot/cdp.mjs" state 9333
foreach ($s in @(@(700,500),@(1000,700),@(800,560),@(960,640),@(720,520),@(900,600))) {
  [void][U]::SetWindowPos($h, 0, 20, 20, $s[0], $s[1], 4); Start-Sleep -Milliseconds 700
}
Capture 'resized'
$r = Start-Process $chrome -PassThru -ArgumentList '--remote-debugging-port=9334','--remote-allow-origins=*',"--user-data-dir=$env:RUNNER_TEMP\replay-profile",$page
node "$PSScriptRoot/cdp.mjs" replay 9334
Stop-Process -Id $r.Id -Force -ErrorAction SilentlyContinue
$p.Refresh(); "probe alive: $(-not $p.HasExited)"
Stop-Process -Id $p.Id, $c.Id -Force -ErrorAction SilentlyContinue; Start-Sleep -Milliseconds 500
$rows = Get-Content "$out/log.jsonl" | ConvertFrom-Json
$summary = foreach ($e in 'key','mouse','wheel','resize') {
  $v = @($rows | Where-Object event -eq $e | ForEach-Object { [double]$_.ms } | Sort-Object)
  if ($v.Count) { '{0,-7} n={1,-3} median={2:N0} ms  p95={3:N0} ms  max={4:N0} ms' -f $e, $v.Count, $v[[int][math]::Floor(($v.Count-1)*0.5)], $v[[int][math]::Ceiling(($v.Count-1)*0.95)], $v[-1] } else { "$e n=0" }
}
$summary; $rows | Where-Object event -in 'window','cdp-error','cdp-ended' | ConvertTo-Json -Compress
"typed text: $(-join ($rows | Where-Object event -eq 'text' | ForEach-Object text))"
$rows | Where-Object event -eq 'keydown' | Select-Object -First 2 | ConvertTo-Json -Compress
Get-Content "$out/stderr.txt" | Select-Object -Last 20
