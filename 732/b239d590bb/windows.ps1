param($lane)
# Input methods and dead keys in the History search field, with real keys.
$ErrorActionPreference = 'Stop'
$repo = Split-Path (Split-Path $PSScriptRoot)
$out = New-Item -ItemType Directory -Force (Join-Path $repo 'out')
$state = Join-Path $env:TEMP "clast-ime-$PID"
$env:CLAST_BROWSER_STATE_DIR = $state
# The window script's input and capture helpers, as they are on `main`.
$script = Get-Content (Join-Path $repo 'scripts/windows-window.ps1') -Raw
$from = $script.IndexOf('Add-Type -AssemblyName'); $to = $script.IndexOf('function Check(')
Invoke-Expression $script.Substring($from, $to - $from)
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class Ime {
  [DllImport("user32.dll")] static extern IntPtr GetKeyboardLayout(uint t);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, IntPtr p);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  public static string Layout(IntPtr h) { return GetKeyboardLayout(GetWindowThreadProcessId(h, IntPtr.Zero)).ToString("X"); }
}
'@
$script:failed = @(); $script:number = 0
function Capture($name) {
  $script:number++
  $screen = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $picture = [System.Drawing.Bitmap]::new($screen.Width, $screen.Height)
  $graphics = [System.Drawing.Graphics]::FromImage($picture)
  $graphics.CopyFromScreen(0, 0, 0, 0, $picture.Size)
  $picture.Save(('{0}/{1:00}-{2}.png' -f $out, $script:number, $name)); $graphics.Dispose(); $picture.Dispose()
}
function Same($what, $got, $want) {
  if ($got -ceq $want) { Write-Host "ok   ${what}: '$got'" } else { Write-Host "FAIL ${what}: '$got' wanted '$want'"; $script:failed += $what }
}
function Guard { if ([Ime]::GetForegroundWindow() -ne $script:window) { Capture 'lost-front'; throw 'the window lost the front' } }
function Keys($text) { foreach ($c in $text.ToUpper().ToCharArray()) { Guard; [Desk]::Press([int]$c) } }
function Text {
  Guard; Set-Clipboard ' '; [Desk]::Press(0x11, 0x41); [Desk]::Press(0x11, 0x43); Start-Sleep -Milliseconds 400
  $got = Get-Clipboard -Raw; [Desk]::Press(0x23); if ($got -eq ' ') { '' } else { $got }
}
function Wipe { Guard; [Desk]::Press(0x11, 0x41); [Desk]::Press(8); Start-Sleep -Milliseconds 300 }
function Layout($id) {
  $layout = [Desk]::LoadKeyboardLayout($id, 1)
  [void][Desk]::PostMessage($script:window, 0x50, [IntPtr]::Zero, $layout); Start-Sleep 1
  Write-Host "layout: $([Ime]::Layout($script:window))"
}
function At($x, $y) { $at = [System.Drawing.Point]::new(0, 0); [void][Desk]::ClientToScreen($script:window, [ref]$at); [Desk]::Click($at.X + $x, $at.Y + $y); Start-Sleep -Milliseconds 300 }
function Title { $app.Refresh(); $app.MainWindowTitle }
$app = $null
try {
  [void][Desk]::SetProcessDPIAware()
  New-Item -ItemType Directory $state | Out-Null
  $now = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds(); $i = 0
  '日本語の本', '你好世界', 'café crème', 'Plain page' | ForEach-Object {
    [ordered]@{ id = "h$i"; url = "http://site$i.test/"; title = $_; at = $now - 60000 * $i; agent = $null } | ConvertTo-Json -Compress; $i++
  } | Set-Content "$state/history.jsonl"
  & bin/clast-browser.exe sessions list 2>&1 | Out-String | Write-Host; if ($LASTEXITCODE) { throw 'the service did not start' }
  $app = Start-Process bin/clast-browser-shell.exe -PassThru -RedirectStandardError "$out/shell.log"
  $until = (Get-Date).AddSeconds(20)
  while ($app.MainWindowHandle -eq 0 -and (Get-Date) -lt $until) { Start-Sleep -Milliseconds 100; $app.Refresh() }
  $script:window = $app.MainWindowHandle
  if (-not $script:window -or $script:window -eq 0) { Capture 'no-window'; throw "no window; exited: $($app.HasExited)" }
  # Over every other window, then a click into it: keys must never reach the runner's own console.
  [void][Desk]::SetWindowPos($script:window, [IntPtr]::new(-1), 0, 0, 1000, 650, 0x40); Start-Sleep 1
  foreach ($try in 1..5) {
    [void][Desk]::SetForegroundWindow($script:window); At 700 500; Start-Sleep -Milliseconds 500
    if ([Ime]::GetForegroundWindow() -eq $script:window) { break }
  }
  Capture 'in-front'
  if ([Ime]::GetForegroundWindow() -ne $script:window) { throw 'the window is not in front' }
  [Desk]::Press(0x11, 0x48); Start-Sleep 1; Capture 'history'

  if ($lane -eq 'dead') {
  Keys 'plain'; Start-Sleep -Milliseconds 600; Capture 'plain'; Same 'plain' (Text) 'plain'; Wipe
  Layout '00000407'
  Keys 'caf'; [Desk]::Press(0xDD); Start-Sleep -Milliseconds 300; Capture 'dead-held'; [Desk]::Press(0x45); Start-Sleep -Milliseconds 600; Capture 'dead-e'
  Same 'caf, dead acute, e' (Text) 'café'; Wipe
  [Desk]::Press(0xDD); [Desk]::Press(0x20); Start-Sleep -Milliseconds 300; Same 'dead acute, space' (Text) '´'; Wipe
  [Desk]::Press(0xDD); [Desk]::Press(0x58); Start-Sleep -Milliseconds 300; Same 'dead acute, x' (Text) '´x'; Wipe
  }
  if ($lane -eq 'ja') {
  Layout '00000411'
  # The input method starts in its own language or in letters, by its settings.
  foreach ($switch in 0, 0x16, 0xF2, 0x19, 0x10) {
    if ($switch) { [Desk]::Press($switch); Start-Sleep -Milliseconds 400 }
    Keys 'a'; Start-Sleep -Milliseconds 700; Capture "on-$switch"
    [Desk]::Press(0x20); Start-Sleep -Milliseconds 400; [Desk]::Press(0x0D); Start-Sleep -Milliseconds 400
    $first = Text; Wipe; Write-Host "after key ${switch}: '$first'"
    if ($first -match '[^\x00-\x7F]') { break }
  }
  Keys 'nihongo'; Start-Sleep 1; Capture 'kana'
  [Desk]::Press(0x20); Start-Sleep 1; Capture 'converted'; [Desk]::Press(0x20); Start-Sleep 1; Capture 'candidates'; [Desk]::Press(0x1B); Start-Sleep -Milliseconds 300; [Desk]::Press(0x20); Start-Sleep -Milliseconds 600
  [Desk]::Press(0x0D); Start-Sleep 1; Capture 'done'; Same 'nihongo, space, Enter' (Text) '日本語'
  Keys 'hon'; Start-Sleep -Milliseconds 300; 1..3 | ForEach-Object { [Desk]::Press(0x1B); Start-Sleep -Milliseconds 200 }; Capture 'escape'; Same 'Escape cancels' (Text) '日本語'
  Keys 'ka'; Start-Sleep -Milliseconds 300; [Desk]::Press(8); Start-Sleep -Milliseconds 400; Same 'Backspace edits the composition' (Text) '日本語'; Wipe
  Keys 'nihongo'; Start-Sleep -Milliseconds 500; At 500 400; Capture 'click-away'; At 300 21; Write-Host "composing, click elsewhere: '$(Text)'"; Wipe
  Keys 'nihongo'; Start-Sleep -Milliseconds 500; [Desk]::Press(9); Start-Sleep -Milliseconds 500; Capture 'tab'; [Desk]::Press(0x1B); [Desk]::Press(0x1B); [Desk]::Press(0x1B); At 300 21; Write-Host "composing, Tab, Escape: '$(Text)'"; Wipe
  Keys 'nihongo'; Start-Sleep -Milliseconds 500; [Desk]::Press(0x11, 0x48); Start-Sleep 1; Capture 'ctrl-h'; Write-Host "composing, Ctrl+H: $(Title)"
  [Desk]::Press(0x0D); Start-Sleep -Milliseconds 300
  if ((Title) -notmatch 'History$') { [Desk]::Press(0x11, 0x48); Start-Sleep 1 }
  Capture 'after-ctrl-h'; Write-Host "then: $(Title), '$(Text)'"; Wipe
  [Desk]::Press(0x1A); Start-Sleep -Milliseconds 300; Keys 'plain'; Start-Sleep -Milliseconds 400; Same 'typing with the input method off' (Text) 'plain'
  }
  if ($lane -eq 'zh') {
  Layout '00000804'
  # The input method starts in its own language or in letters, by its settings.
  foreach ($switch in 0, 0x16, 0xF2, 0x19, 0x10) {
    if ($switch) { [Desk]::Press($switch); Start-Sleep -Milliseconds 400 }
    Keys 'a'; Start-Sleep -Milliseconds 700; Capture "on-$switch"
    [Desk]::Press(0x20); Start-Sleep -Milliseconds 400; [Desk]::Press(0x0D); Start-Sleep -Milliseconds 400
    $first = Text; Wipe; Write-Host "after key ${switch}: '$first'"
    if ($first -match '[^\x00-\x7F]') { break }
  }
  Keys 'nihao'; Start-Sleep 1; Capture 'composing'; [Desk]::Press(0x20); Start-Sleep 1; Capture 'done'; Same 'nihao, space' (Text) '你好'
  Keys 'shijie'; Start-Sleep -Milliseconds 700; [Desk]::Press(0x20); Start-Sleep -Milliseconds 700; Same 'a second word' (Text) '你好世界'
  Keys 'ni'; Start-Sleep -Milliseconds 500; [Desk]::Press(0x1B); Start-Sleep -Milliseconds 400; Same 'Escape cancels' (Text) '你好世界'
  Keys 'ni'; Start-Sleep -Milliseconds 500; [Desk]::Press(8); [Desk]::Press(8); Start-Sleep -Milliseconds 400; Same 'Backspace edits the composition' (Text) '你好世界'
  [Desk]::Press(0x25); [Desk]::Press(0x25); Keys 'hao'; Start-Sleep -Milliseconds 700; Capture 'middle'; [Desk]::Press(0x20); Start-Sleep -Milliseconds 700; Same 'in the middle' (Text) '你好好世界'; Wipe
  Keys 'nihao'; Start-Sleep -Milliseconds 700; At 500 400; Capture 'click-away'; At 300 21; Write-Host "composing, click elsewhere: '$(Text)'"; Wipe
  Keys 'nihao'; Start-Sleep -Milliseconds 700; At 300 21; Capture 'click-field'; Write-Host "composing, click in the field: '$(Text)'"; Wipe
  }
  Same 'the window still runs' (-not $app.HasExited) $true
} finally {
  Capture 'end'
  if ($app -and -not $app.HasExited) { $app.Kill($true) }
  Get-Content "$out/shell.log" -ErrorAction SilentlyContinue
  Get-Process clast-browser -ErrorAction SilentlyContinue | Stop-Process -Force
}
if ($script:failed) { Write-Host "FAILED: $($script:failed -join ', ')"; exit 1 }
'all checks passed'; exit 0
