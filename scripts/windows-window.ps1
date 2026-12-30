# Drives the built Windows window with the system's own mouse and keyboard
# input while an agent uses the same tab. It takes over the desktop, so it is
# meant for a CI runner:
#
#   cargo build --bin clast-browser --bin clast-browser-shell; ./scripts/windows-window.ps1
#
# Captures and the measured times go to target/windows-window.
# `-Build release` drives an optimized build, whose times are the ones to judge.
param([ValidateSet('debug', 'release')] $Build = 'debug')
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot
$exe = Join-Path $repo "target/$Build/clast-browser.exe"
$shell = Join-Path $repo "target/$Build/clast-browser-shell.exe"
$out = New-Item -ItemType Directory -Force (Join-Path $repo 'target/windows-window')
$state = Join-Path $env:TEMP "clast-window-$PID"
$port = 8731
# A page with a file field and a file to save, on a port of their own.
$filesPort = 8732
# Short, so that the question about it has one line.
$note = "$([guid]::NewGuid().ToString('N').Substring(0, 8)).bin"
$files = Join-Path $env:TEMP "clast-files-$note"
$downloads = (New-Object -ComObject Shell.Application).NameSpace('shell:Downloads').Self.Path
$saved = Join-Path $downloads $note

Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -ReferencedAssemblies System.Drawing.Primitives, System.Drawing.Common, System.Runtime.InteropServices, System.Threading.Thread, System.Collections, System.Private.Windows.GdiPlus, System.Private.Windows.Core @'
using System; using System.Collections.Generic; using System.Diagnostics; using System.Drawing;
using System.Runtime.InteropServices; using System.Text; using System.Threading;
public struct IconId { public uint Size; public IntPtr Window; public uint Id; public Guid Guid; }
public struct Box { public int L, T, R, B; }
public static class Desk {
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref Point p);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out Box r);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int w, int t, uint f);
  [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr h);
  [DllImport("user32.dll")] static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] static extern int GetMenuItemCount(IntPtr m);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetMenuString(IntPtr m, uint i, StringBuilder t, int n, uint f);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr LoadKeyboardLayout(string id, uint f);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindow(string c, string t);
  [DllImport("shell32.dll")] public static extern int Shell_NotifyIconGetRect(ref IconId i, out Box r);
  [DllImport("user32.dll")] static extern IntPtr WindowFromPoint(Point p);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint p);
  [DllImport("user32.dll")] static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] static extern void mouse_event(uint f, int x, int y, int d, IntPtr e);
  [DllImport("user32.dll")] static extern void keybd_event(byte k, byte s, uint f, IntPtr e);
  [DllImport("user32.dll")] static extern IntPtr GetDC(IntPtr h);
  [DllImport("user32.dll")] static extern int ReleaseDC(IntPtr h, IntPtr d);
  [DllImport("user32.dll")] static extern uint MapVirtualKey(uint k, uint t);
  [DllImport("gdi32.dll")] static extern uint GetPixel(IntPtr d, int x, int y);
  public static void Move(int x, int y) { SetCursorPos(x, y); Thread.Sleep(60); }
  static void Button(int x, int y, uint down) { Move(x, y); mouse_event(down, 0, 0, 0, IntPtr.Zero); Thread.Sleep(30); mouse_event(down * 2, 0, 0, 0, IntPtr.Zero); Thread.Sleep(150); }
  public static void Click(int x, int y) { Button(x, y, 2); }
  public static void RightClick(int x, int y) { Button(x, y, 8); }
  public static void MiddleClick(int x, int y) { Button(x, y, 0x20); }
  // Clicks with the key held.
  public static void ClickWith(int key, int x, int y) {
    Key((byte)key, false); Thread.Sleep(30); Click(x, y); Key((byte)key, true); Thread.Sleep(60);
  }
  public static void Wheel(int notches) { mouse_event(0x800, 0, 0, notches * 120, IntPtr.Zero); }
  static void Key(byte key, bool up) {
    uint extended = key == 0xA5 ? 1u : 0u;
    keybd_event(key, (byte)MapVirtualKey(key, 0), extended | (up ? 2u : 0u), IntPtr.Zero);
  }
  // Holds all but the last key while that one is pressed.
  public static void Press(params int[] keys) {
    foreach (var k in keys) { Key((byte)k, false); Thread.Sleep(15); }
    for (var i = keys.Length - 1; i >= 0; i--) { Key((byte)keys[i], true); Thread.Sleep(15); }
    Thread.Sleep(60);
  }
  // The entries of the open popup menu, one on each line.
  public static string MenuText() {
    var open = FindWindow("#32768", null);
    if (open == IntPtr.Zero) return "";
    var menu = SendMessage(open, 0x1E1, IntPtr.Zero, IntPtr.Zero); var lines = new StringBuilder();
    for (var i = 0; i < GetMenuItemCount(menu); i++) {
      var line = new StringBuilder(256); GetMenuString(menu, (uint)i, line, 256, 0x400); lines.AppendLine(line.ToString());
    }
    return lines.ToString();
  }
  // The process whose window is on top at a point of the screen.
  public static uint ProcessAt(int x, int y) { GetWindowThreadProcessId(WindowFromPoint(new Point(x, y)), out var id); return id; }
  public static uint Pixel(int x, int y) { var d = GetDC(IntPtr.Zero); var c = GetPixel(d, x, y); ReleaseDC(IntPtr.Zero, d); return c; }
  // The milliseconds from each key press until the pixel changes.
  public static double[] Times(int key, int count, int x, int y) {
    var times = new List<double>();
    for (var i = 0; i < count; i++) {
      var before = Pixel(x, y); var watch = Stopwatch.StartNew(); var seen = false;
      Key((byte)key, false); Key((byte)key, true);
      while (!(seen = Pixel(x, y) != before) && watch.ElapsedMilliseconds < 2000) Thread.Sleep(1);
      if (seen) times.Add(watch.Elapsed.TotalMilliseconds);
      Thread.Sleep(120 + i * 7 % 30);
    }
    times.Sort(); return times.ToArray();
  }
}
'@

function Check($what, $ok, $seen) {
  if (-not $ok) { Capture 'failed'; throw "FAILED: ${what}: $seen" }
  Write-Host "ok: $what"
}

function Capture($name) {
  $screen = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $picture = [System.Drawing.Bitmap]::new($screen.Width, $screen.Height)
  $graphics = [System.Drawing.Graphics]::FromImage($picture)
  $graphics.CopyFromScreen(0, 0, 0, 0, $picture.Size)
  $picture.Save("$out/$name.png"); $graphics.Dispose(); $picture.Dispose()
}

function Browser {
  # Notes for the person go to the error stream and stay out of the answer.
  $answer = & $exe @args | Out-String
  if ($LASTEXITCODE -ne 0) { throw "clast-browser $args exited ${LASTEXITCODE}: $answer" }
  $answer.Trim()
}

function Field($page) { [regex]::Match($page, 'textbox[^\n]*?\b(e\d+)\b').Groups[1].Value }

# Repeats `$see` until it is true.
function Await($what, [scriptblock]$see, $seconds = 15) {
  $until = (Get-Date).AddSeconds($seconds)
  while (-not ($seen = & $see)) {
    if ((Get-Date) -gt $until) { Check $what $false 'timed out' }
    Start-Sleep -Milliseconds 100
  }
  Write-Host "ok: $what"
  $seen
}

function Origin { $at = [System.Drawing.Point]::new(0, 0); [void][Desk]::ClientToScreen($script:window, [ref]$at); $at }

function ClickAt($x, $y) { $at = Origin; [Desk]::Click($at.X + $x, $at.Y + $y) }

# Where the page is on the screen, from the fixture's marker: 48 by 48 CSS
# pixels, 20 from the top and 24 from the right.
function FindPage {
  $at = Origin; $size = [Box]::new(); [void][Desk]::GetClientRect($script:window, [ref]$size)
  $picture = [System.Drawing.Bitmap]::new($size.R, $size.B)
  $graphics = [System.Drawing.Graphics]::FromImage($picture)
  $graphics.CopyFromScreen($at.X, $at.Y, 0, 0, $picture.Size)
  $xs = @(); $ys = @()
  for ($y = 60; $y -lt $size.B; $y += 2) { for ($x = [int]($size.R / 2); $x -lt $size.R; $x += 2) {
      $c = $picture.GetPixel($x, $y)
      $red = $c.R -gt 200 -and $c.G -lt 90 -and $c.B -lt 90
      $blue = $c.B -gt 200 -and $c.R -lt 60 -and $c.G -lt 130
      if ($red -or $blue) { $xs += $x; $ys += $y }
    } }
  $graphics.Dispose(); $picture.Dispose()
  if ($xs.Count -lt 20) { return $null }
  $x = $xs | Measure-Object -Minimum -Maximum; $y = $ys | Measure-Object -Minimum -Maximum
  $scale = ($x.Maximum - $x.Minimum + 2) / 48
  @{ Scale = $scale; Right = $at.X + $x.Maximum + 1 + 24 * $scale; Top = $at.Y + $y.Minimum - 20 * $scale }
}

# The size of the window's own area.
function ClientSize { $size = [Box]::new(); [void][Desk]::GetClientRect($script:window, [ref]$size); $size }

# Gives the list of sessions the keys. On the start page the address has them,
# and Tab goes on to Home, "New tab" and the list while the person has no tab.
function GoToList { foreach ($step in 1..3) { [Desk]::Press(0x09) } }

# What `sessions list` says of this very session: its row starts with the id and
# the state.
function StateOf($session) {
  foreach ($row in (Browser sessions list) -split '\r?\n') {
    $cells = $row -split '\t'
    if ($cells[0] -ceq $session) { return $cells[1] }
  }
}

# Clicks the page's point: `$x` CSS pixels from its left, `$y` from its top.
function ClickPage($x, $y) {
  $page = FindPage
  [Desk]::Click([int]($page.Right - ($script:width - $x) * $page.Scale), [int]($page.Top + $y * $page.Scale))
}

# Types an address of the fixture's server on the German layout.
function TypeAddress($text) {
  foreach ($letter in $text.ToCharArray()) {
    switch ($letter) {
      ':' { [Desk]::Press(0x10, 0xBE) }
      '/' { [Desk]::Press(0x10, 0x37) }
      '.' { [Desk]::Press(0xBE) }
      '-' { [Desk]::Press(0xBD) }
      default { [Desk]::Press([int][char]::ToUpper($letter)) }
    }
  }
}

# Whether the fixture's marker has the blue that text in its field gives it.
function MarkerIsBlue {
  $page = FindPage
  if ($page) { ([Desk]::Pixel([int]($page.Right - 48 * $page.Scale), [int]($page.Top + 44 * $page.Scale)) -band 0xFF) -lt 100 }
}

# Whether the service keeps a visit of the fixture.
function Visited { [bool](Select-String -Quiet -SimpleMatch 'linux-watch.html' "$state/history.jsonl" -ErrorAction SilentlyContinue) }

function AppWindow { $script:app.Refresh(); $h = $script:app.MainWindowHandle; if ($h -ne 0) { $h } }

# The middle of the app's icon on the screen, or of the arrow that hides it.
function Icon {
  $owner = [Desk]::FindWindow('tray_icon_app', [NullString]::Value)
  foreach ($number in 1..4) {
    $id = [IconId]@{ Size = [System.Runtime.InteropServices.Marshal]::SizeOf([type][IconId]); Window = $owner; Id = $number }
    $box = [Box]::new()
    if ([Desk]::Shell_NotifyIconGetRect([ref]$id, [ref]$box) -eq 0) {
      return [System.Drawing.Point]::new(($box.L + $box.R) / 2, ($box.T + $box.B) / 2)
    }
  }
}

# Where the icon is once it stops moving, as the panel behind the arrow opens
# or closes.
function SettledIcon {
  $until = (Get-Date).AddSeconds(3)
  do {
    $at = Icon
    Start-Sleep -Milliseconds 250
    if ($at -and $at -eq (Icon)) { return $at }
  } while ((Get-Date) -lt $until)
  Icon
}

# The program whose window is on top at a point of the screen.
function ProgramAt($at) { (Get-Process -Id ([Desk]::ProcessAt($at.X, $at.Y)) -ErrorAction SilentlyContinue).ProcessName }

# Where the icon is once nothing covers it. The app's own notification can, and
# it stays as long as the pointer rests on it.
function FreeIcon {
  $at = SettledIcon
  $over = if ($at) { ProgramAt $at }
  if (-not $at -or $over -eq 'explorer') { return $at }
  Write-Host "in the way of the icon at ${at}: $over"
  [Desk]::Move(20, 20)
  $until = (Get-Date).AddSeconds(20)
  do {
    Start-Sleep -Milliseconds 250
    $at = SettledIcon
  } while ($at -and (ProgramAt $at) -ne 'explorer' -and (Get-Date) -lt $until)
  $at
}

# Opens the icon's menu and returns its entries. Windows keeps a new icon
# behind the arrow, in a panel that may be open still. Clicking the arrow
# opens a closed panel and closes an open one, so it is clicked only while
# the icon is behind it.
function Menu {
  foreach ($try in 1..3) {
    $at = FreeIcon
    if (-not $at) { $text = 'no icon'; Start-Sleep 1; continue }
    [Desk]::RightClick($at.X, $at.Y)
    Start-Sleep -Milliseconds 700
    $text = [Desk]::MenuText()
    if ($text -match 'Quit Clast Browser') { return $text }
    [Desk]::Press(0x1B)
    Start-Sleep -Milliseconds 300
    if ((SettledIcon) -eq $script:arrow) {
      [Desk]::Click($script:arrow.X, $script:arrow.Y)
      Start-Sleep 1
    }
  }
  Check 'the menu opens' $false "no Quit entry after 3 tries, at ${at}: $text"
}

function CloseWindow {
  [void][Desk]::PostMessage($script:window, 0x10, [IntPtr]::Zero, [IntPtr]::Zero)
  Await 'the window closes' { -not [Desk]::IsWindow($script:window) } | Out-Null
  Start-Sleep 2
  $app.Refresh()
  Check 'the app stays without a window' (-not $app.HasExited) ''
}

$server = $fileServer = $app = $null
$servers = @()
try {
  [void][Desk]::SetProcessDPIAware()
  $env:CLAST_BROWSER_STATE_DIR = $state
  $server = Start-Process python -PassThru -WindowStyle Hidden -ArgumentList '-m', 'http.server', $port, '--bind', '127.0.0.1', '--directory', "`"$(Join-Path $repo 'fixtures')`""
  New-Item -ItemType Directory $files | Out-Null
  Set-Content "$files/$note" 'apple'
  Set-Content "$files/pick.html" '<title>Pick a file</title><input type=file onchange="files[0].text().then(text => document.title = `Got ${text.trim()}`)">'
  $fileServer = Start-Process python -PassThru -WindowStyle Hidden -ArgumentList '-m', 'http.server', $filesPort, '--bind', '127.0.0.1', '--directory', "`"$files`""
  Await 'the files are served' { Test-Connection 127.0.0.1 -TcpPort $filesPort -Quiet } | Out-Null
  Await 'the fixture is served' { Test-Connection 127.0.0.1 -TcpPort $port -Quiet } | Out-Null
  $env:CLAST_BROWSER_TOKEN = (Browser workspace) -replace '.*='
  $tab = Browser open "http://127.0.0.1:$port/linux-watch.html"
  $page = Browser snapshot $tab
  $field = Field $page
  $script:width = [int][regex]::Match($page, 'Viewport (\d+)').Groups[1].Value
  Check 'an agent opened the page' ($field -and $script:width) $page
  Browser type $tab $field 'agent' | Out-Null
  $session = ((Browser sessions list) -split '\t')[0]
  Check 'the session has that tab' ((Browser sessions tabs $session) -cmatch "^$tab\t") $session

  $app = Start-Process $shell -PassThru -RedirectStandardError "$out/shell.log"
  $script:window = Await 'the window opens' { $app.Refresh(); if ($app.HasExited) { throw "it exited $($app.ExitCode): $(Get-Content "$out/shell.log" -Raw)" }; $h = $app.MainWindowHandle; if ($h -ne 0) { $h } }
  [void][Desk]::SetForegroundWindow($script:window)
  Start-Sleep 2
  Capture '1-sessions'
  GoToList
  [Desk]::Press(0x28); [Desk]::Press(0x0D)
  Await 'the chosen session shows its tab' { FindPage } | Out-Null
  Capture '2-agent-control'

  ClickAt ((ClientSize).R - 116) 21
  Start-Sleep 1
  $refused = & $exe type $tab $field 'x' 2>&1 | Out-String
  Check 'the agent is refused while the person drives' ($refused -match 'UnderHumanControl') $refused

  # The person's own visit, for the history below.
  [Desk]::Press(0x74)
  Await 'a reload under human control is in the history' { Visited } | Out-Null
  # What the agent typed made the marker blue, and a fresh page has a red one.
  Await 'the window shows the reloaded page' {
    $page = FindPage
    if ($page) { ([Desk]::Pixel([int]($page.Right - 48 * $page.Scale), [int]($page.Top + 44 * $page.Scale)) -band 0xFF) -gt 200 }
  } | Out-Null

  # The field, then all of it.
  ClickPage 220 78
  [Desk]::Press(0x11, 0x41)
  $german = [Desk]::LoadKeyboardLayout('00000407', 1)
  [void][Desk]::PostMessage($script:window, 0x50, [IntPtr]::Zero, $german)
  Start-Sleep -Milliseconds 500
  [Desk]::Press(0x48); [Desk]::Press(0x49); [Desk]::Press(0x20)   # hi and a space
  [Desk]::Press(0xA5, 0x51); [Desk]::Press(0xA5, 0x45)            # AltGr: @ and €
  [Desk]::Press(0xA5, 0x37); [Desk]::Press(0xA5, 0x30)            # AltGr: { and }
  [Desk]::Press(0xDE); [Desk]::Press(0xBA)                        # ä and ü
  [Desk]::Press(0xDD); [Desk]::Press(0x45)                        # dead acute, then e
  [Desk]::Press(0x45)                                             # e without the accent
  Start-Sleep -Milliseconds 500
  Capture '3-typed'
  # A moment later the page has it, however the button is reached.
  [Desk]::Press(0x09); [Desk]::Press(0x0D)
  Start-Sleep -Milliseconds 500
  Capture '4-saved'

  # The marker changes its color with each character. Its middle:
  $at = FindPage
  $x = [int]($at.Right - 48 * $at.Scale); $y = [int]($at.Top + 44 * $at.Scale)
  ClickPage 220 78
  $times = [Desk]::Times(0x4E, 40, $x, $y)
  $middle = $times[[int][math]::Floor(($times.Count - 1) * 0.5)]
  $slow = $times[[int][math]::Ceiling(($times.Count - 1) * 0.95)]
  $line = 'key press to visible change: n={0} median={1:N0} ms p95={2:N0} ms max={3:N0} ms' -f $times.Count, $middle, $slow, $times[-1]
  $line | Tee-Object "$out/times.txt" | Write-Host
  Check 'each key press shows' ($times.Count -ge 38) $line

  $before = (FindPage).Scale
  [void][Desk]::SetWindowPos($script:window, 0, 40, 40, 720, 520, 4)
  Await 'the page shrinks with the window' { $page = FindPage; $page -and $page.Scale -lt $before * 0.85 } | Out-Null
  [Desk]::Move([int]((Origin).X + 300), [int]((Origin).Y + 350))
  [Desk]::Wheel(-3)
  Start-Sleep 1
  Capture '5-resized-and-scrolled'

  # A narrow window has the button in a row under the address.
  ClickAt ((ClientSize).R - 116) 60
  Start-Sleep 1
  $page = Browser snapshot $tab
  Set-Content "$out/page.txt" $page
  Check 'the page has what was typed, AltGr and dead key included' ($page.Contains('Saved: hi @€{}äüée')) $page
  Check 'the wheel scrolled the page' ($page -match 'scroll [1-9]') $page
  Browser type $tab (Field $page) 'agent again' | Out-Null
  Check 'the agent edits the same tab after the hand back' ((Browser snapshot $tab) -match 'agent again') ''

  # Home, then Ctrl+H in the list, where the session stays chosen. Tab goes from
  # the search field to "Last hour".
  ClickAt 50 21
  Start-Sleep 1
  GoToList
  [Desk]::Press(0x11, 0x48)
  Await 'Ctrl+H opens the history' { $app.Refresh(); $app.MainWindowTitle -match 'History$' } | Out-Null
  Start-Sleep 1
  Capture 'history'
  [Desk]::Press(0x09); [Desk]::Press(0x0D)
  Await 'the keys clear the last hour of history' { -not (Visited) } | Out-Null
  Start-Sleep 1
  Capture 'history-cleared'
  [Desk]::Press(0x11, 0x48)
  Await 'Ctrl+H goes back to the start page' { $app.Refresh(); $app.MainWindowTitle -eq 'Clast Browser' } | Out-Null
  Capture 'history-closed'

  # The second reading, after 5 seconds, is the first with a CPU share.
  GoToList
  [Desk]::Press(0x11, 0x55)
  Await 'Ctrl+U opens the usage' { $app.Refresh(); $app.MainWindowTitle -match 'Usage$' } | Out-Null
  Start-Sleep 8
  Capture 'usage'
  [Desk]::Press(0x33)
  Await 'the gauge shows CPU and RAM from now on' { (Get-Content "$state/usage-indicator" -ErrorAction SilentlyContinue) -eq 'Both false' } | Out-Null
  Capture 'usage-both'
  [Desk]::Press(0x1B)
  Await 'Escape goes back to the start page' { $app.Refresh(); $app.MainWindowTitle -eq 'Clast Browser' } | Out-Null

  # Tab reaches the search, and "most" with Enter the loaded-tab limit.
  [Desk]::Press(0x11, 0xBC)
  Await 'Ctrl+, opens the settings' { $app.Refresh(); $app.MainWindowTitle -match 'Settings$' } | Out-Null
  Start-Sleep 1
  Capture 'settings'
  foreach ($key in 0x09, 0x4D, 0x4F, 0x53, 0x54, 0x0D) { [Desk]::Press($key) }
  Start-Sleep 1
  Capture 'settings-found'
  # The limit's field comes after the search, Close and three times. What it
  # had goes first.
  foreach ($stop in 1..6) { [Desk]::Press(0x09) }
  [Desk]::Press(0x11, 0x41)
  [Desk]::Press(0x37)
  [Desk]::Press(0x0D)
  Await 'Enter saves the loaded-tab limit' { (Get-Content "$state/settings.toml" -ErrorAction SilentlyContinue) -match '^max_loaded = 7$' } | Out-Null
  Capture 'settings-saved'
  [Desk]::Press(0x1B)
  Await 'Escape leaves the settings' { $app.Refresh(); $app.MainWindowTitle -eq 'Clast Browser' } | Out-Null

  # The session the person came from is still the chosen one.
  Start-Sleep 2
  GoToList
  [Desk]::Press(0x2E)
  Await 'Delete ends the chosen session' { (StateOf $session) -eq 'ending' } | Out-Null
  Capture 'session-ended'
  [Desk]::Press(0x11, 0x5A)
  Await 'Ctrl+Z takes the end back' { (StateOf $session) -eq 'active' } | Out-Null
  Check 'the session still has its tab' ((Browser sessions tabs $session) -cmatch "^$tab\t") $session

  # A tab of the person's own. The keys after Ctrl+T are for it, however long
  # its session takes to start.
  [Desk]::Press(0x11, 0x54)
  TypeAddress "127.0.0.1:$port/linux-watch.html"
  Capture 'own-address'
  [Desk]::Press(0x0D)
  Await 'an address opens in a tab of the person' { $app.Refresh(); $app.MainWindowTitle -match '^Watched tab fixture' -and (FindPage) } 40 | Out-Null
  Start-Sleep 1
  Check 'the page starts without text' (-not (MarkerIsBlue)) ''
  # Each character turns the marker into the other color.
  [Desk]::Press(0x09); [Desk]::Press(0x48)
  Await 'the page gets the first key' { MarkerIsBlue } | Out-Null
  [Desk]::Press(0x49)
  Await 'the page gets the second key' { (FindPage) -and -not (MarkerIsBlue) } | Out-Null
  # Space types in a field and presses a button. This one runs the marker
  # through other colors than the two of the field.
  [Desk]::Press(0x20)
  Await 'Space types in the field' { MarkerIsBlue } | Out-Null
  # A letter on the button is none of the field's.
  [Desk]::Press(0x09); [Desk]::Press(0x09); [Desk]::Press(0x4A)
  Start-Sleep 1
  Check 'a letter on a button types nowhere' (MarkerIsBlue) ''
  [Desk]::Press(0x20)
  Await 'Space presses the button' { -not (FindPage) } | Out-Null
  Capture 'own-page'
  $seen = Browser tabs
  Check 'the agent lists its own tab only' (([regex]::Matches($seen, 'linux-watch\.html')).Count -eq 1) $seen
  # The address of a file asks where to put it. Save is the card's last button.
  [Desk]::Press(0x11, 0x4C)
  TypeAddress "127.0.0.1:$filesPort/$note"
  [Desk]::Press(0x0D)
  Start-Sleep 3
  Capture 'own-download-asks'
  $size = [Box]::new(); [void][Desk]::GetClientRect($script:window, [ref]$size)
  ClickAt ($size.R - 38) 98
  Await 'Save puts the download in Downloads' { (Get-Content $saved -ErrorAction SilentlyContinue) -eq 'apple' } | Out-Null
  Start-Sleep 1
  Capture 'own-download-saved'
  # A file field opens the system's dialog, which takes a path as typed.
  [Desk]::Press(0x11, 0x4C)
  TypeAddress "127.0.0.1:$filesPort/pick.html"
  [Desk]::Press(0x0D)
  Await 'the page with a file field shows' { $app.Refresh(); $app.MainWindowTitle -match '^Pick a file' } | Out-Null
  Start-Sleep 1
  [Desk]::Press(0x09); [Desk]::Press(0x0D)
  # In front, since only then it takes keys.
  Await 'the file dialog opens' {
    $dialog = [Desk]::FindWindow('#32770', [NullString]::Value)
    $dialog -ne [IntPtr]::Zero -and [Desk]::GetForegroundWindow() -eq $dialog
  } 60 | Out-Null
  Start-Sleep 2
  Set-Clipboard (Resolve-Path "$files/$note").Path
  [Desk]::Press(0x11, 0x56)
  Start-Sleep 1
  Capture 'own-file-dialog'
  [Desk]::Press(0x0D)
  Await 'the page gets the chosen file' { $app.Refresh(); $app.MainWindowTitle -match '^Got apple' } | Out-Null
  Capture 'own-file-chosen'
  [Desk]::Press(0x11, 0x57)
  Await 'Ctrl+W closes the tab' { $app.Refresh(); $app.MainWindowTitle -eq 'Clast Browser' -and -not (FindPage) } | Out-Null
  Capture 'own-closed'
  # Letters of a Russian layout are key presses, in a field and on a button,
  # and a dead key with its letter on the button changes no field.
  Set-Content "$files/keys.html" '<title>Keys:</title><input autofocus><button>Go</button><script>onkeydown = e => { if (e.key.length === 1) document.title += e.key; else if (e.key === "Enter") document.title += `|${document.querySelector("input").value}` }</script>'
  [Desk]::Press(0x11, 0x54)
  Start-Sleep 1
  TypeAddress "127.0.0.1:$filesPort/keys.html"
  [Desk]::Press(0x0D)
  Await 'the page for keys opens' { $app.Refresh(); $app.MainWindowTitle -match '^Keys:' } | Out-Null
  $russian = [Desk]::LoadKeyboardLayout('00000419', 1)
  [void][Desk]::PostMessage($script:window, 0x50, [IntPtr]::Zero, $russian)
  Start-Sleep -Milliseconds 500
  [Desk]::Press(0x41); [Desk]::Press(0x51)                        # ф and й
  [Desk]::Press(0x09); [Desk]::Press(0x41)                        # ф on the button
  [void][Desk]::PostMessage($script:window, 0x50, [IntPtr]::Zero, $german)
  Start-Sleep -Milliseconds 500
  [Desk]::Press(0xDD); [Desk]::Press(0x45); [Desk]::Press(0x0D)   # é on the button
  Await 'the page hears each letter, and only its field has some' { $app.Refresh(); $app.MainWindowTitle -match '^Keys:фйфé\|фй( |$)' } | Out-Null
  Capture 'own-keys'
  [Desk]::Press(0x11, 0x57)
  Await 'Ctrl+W closes the page for keys' { $app.Refresh(); $app.MainWindowTitle -eq 'Clast Browser' -and -not (FindPage) } | Out-Null
  # A link over its whole page. The new tab waits behind the shown one for Ctrl
  # and the middle button, and shows at once for Shift.
  $dir = New-Item -ItemType Directory "$state-links"
  Set-Content "$dir/index.html" '<title>Links</title><a href="next.html" style="position:fixed;inset:0;font-size:40px">The next page</a>'
  Set-Content "$dir/next.html" '<title>Next</title><h1>The next page</h1>'
  $servers += Start-Process python -PassThru -WindowStyle Hidden -ArgumentList '-m', 'http.server', '18997', '--bind', '127.0.0.1', '--directory', "`"$dir`""
  Await 'the page with a link is served' { Test-Connection 127.0.0.1 -TcpPort 18997 -Quiet } | Out-Null
  [Desk]::Press(0x11, 0x54)
  TypeAddress '127.0.0.1:18997'
  [Desk]::Press(0x0D)
  Await 'the page with a link opens' { $app.Refresh(); $app.MainWindowTitle -match '^Links' } 40 | Out-Null
  Start-Sleep 1
  $size = [Box]::new(); [void][Desk]::GetClientRect($script:window, [ref]$size); $at = Origin
  $x = $at.X + [int]($size.R * 0.7); $y = $at.Y + [int]($size.B * 0.6)
  foreach ($way in 'Ctrl+click', 'the middle button') {
    if ($way -eq 'Ctrl+click') { [Desk]::ClickWith(0x11, $x, $y) } else { [Desk]::MiddleClick($x, $y) }
    Start-Sleep 3
    $app.Refresh()
    Check "$way leaves the shown tab" ($app.MainWindowTitle -match '^Links') $app.MainWindowTitle
    Capture "own-link-$($way -replace '\W', '-')"
    [Desk]::Press(0x11, 0x09)
    Await "$way opened the link behind it" { $app.Refresh(); $app.MainWindowTitle -match '^Next' } | Out-Null
    [Desk]::Press(0x11, 0x57)
    Await "the tab of $way closes" { $app.Refresh(); $app.MainWindowTitle -match '^Links' } | Out-Null
    Start-Sleep 1
  }
  [Desk]::ClickWith(0x10, $x, $y)
  Await 'Shift+click shows the tab of the link' { $app.Refresh(); $app.MainWindowTitle -match '^Next' } | Out-Null
  Capture 'own-link-shift'
  [Desk]::Press(0x11, 0x57)
  Await 'the tab of Shift+click closes' { $app.Refresh(); $app.MainWindowTitle -match '^Links' } | Out-Null
  [Desk]::Press(0x11, 0x57)
  Await 'the page with a link closes' { $app.Refresh(); $app.MainWindowTitle -eq 'Clast Browser' } | Out-Null
  # Two servers that no scan has seen, on the last ports of the range. A new tab
  # starts a scan, unless one that waits for closed ports still runs.
  $sites = @(@{ Ip = '127.0.0.1'; Port = 9998 }, @{ Ip = '::1'; Port = 9999 })
  foreach ($site in $sites) {
    $dir = New-Item -ItemType Directory "$state-site-$($site.Port)"
    Set-Content "$dir/index.html" "<title>Site $($site.Port)</title><h1>Site $($site.Port)</h1>"
    $servers += Start-Process python -PassThru -WindowStyle Hidden -ArgumentList '-m', 'http.server', $site.Port, '--bind', $site.Ip, '--directory', "`"$dir`""
    Await "site $($site.Port) is served" { Test-Connection $site.Ip -TcpPort $site.Port -Quiet } | Out-Null
    Check "nobody else has port $($site.Port)" (-not $servers[-1].HasExited) 'the server ended'
  }
  # Wide enough to show every server without scrolling.
  [void][Desk]::SetWindowPos($script:window, 0, 10, 10, 1000, 700, 4)
  foreach ($site in $sites) {
    [Desk]::Press(0x11, 0x54)
    # The longest a scan may take. The capture shows what is listed by then.
    Start-Sleep 2
    Capture "own-servers-$($site.Port)"
    # Down stops at the last server, whichever others this computer has.
    foreach ($step in 1..12) { [Desk]::Press(0x28) }
    if ($site.Port -eq 9998) { [Desk]::Press(0x26) }
    [Desk]::Press(0x0D)
    Await "the start page lists the server on $($site.Ip)" { $app.Refresh(); $app.MainWindowTitle -match "^Site $($site.Port)" } | Out-Null
    [Desk]::Press(0x11, 0x57)
    Await 'Ctrl+W closes its tab' { $app.Refresh(); $app.MainWindowTitle -eq 'Clast Browser' } | Out-Null
  }
  [void][Desk]::SetWindowPos($script:window, 0, 40, 40, 720, 520, 4)
  ClickAt 26 21
  Start-Sleep 1
  Capture 'own-left'

  # With its icon in the taskbar the app outlives the window.
  $script:arrow = Await 'the taskbar has the icon' { Icon }
  CloseWindow
  # A request that arrives while the menu is open shows once it closes. The
  # app reads the sessions every 5 seconds.
  Menu | Out-Null
  Browser request-human $tab login 'Sign in' | Out-Null
  Start-Sleep 7
  $menu = [Desk]::MenuText()
  Check 'an open menu stays as it is' ($menu -match 'Quit Clast Browser' -and $menu -notmatch 'needs you') $menu
  [Desk]::Press(0x1B)
  Start-Sleep 1
  $menu = Menu
  Check 'the menu lists the request' ($menu -match 'needs you') $menu
  Capture '6-menu-asks'
  Write-Host $menu
  Check 'the menu opens and quits too' ($menu -match 'Open Browser' -and $menu -match 'Quit Clast Browser') $menu
  # Down past the status, which the keys reach too, to the request.
  [Desk]::Press(0x28); [Desk]::Press(0x28); [Desk]::Press(0x0D)
  $script:window = Await 'the request opens the window' { AppWindow }
  Await 'the window shows the tab that asked' { FindPage } | Out-Null
  Capture '7-window-from-request'
  [Desk]::Press(0x5B, 0x4E)   # Windows and N: the notifications, for the eye
  Start-Sleep 2
  Capture '8-notifications'
  [Desk]::Press(0x1B)
  Start-Sleep 1

  CloseWindow
  $second = Start-Process $shell -PassThru -Wait
  Check 'a second start hands over' ($second.ExitCode -eq 0) $second.ExitCode
  $script:window = Await 'the running app opens its window again' { AppWindow }
  Start-Sleep 1
  Menu | Out-Null
  [Desk]::Press(0x26); [Desk]::Press(0x0D)   # up to the last entry: Quit
  Await 'Quit in the menu ends the app' { $app.Refresh(); $app.HasExited } | Out-Null
  Check 'the icon went with it' (-not (Icon)) (Icon)
} finally {
  if (Test-Path "$out/shell.log") { Get-Content "$out/shell.log" }
  foreach ($process in @($app, $server, $fileServer) + $servers) { if ($process -and -not $process.HasExited) { $process.Kill($true) } }
  # The service of this run, which the first call started.
  Get-CimInstance Win32_Process -Filter "Name='clast-browser.exe'" |
    Where-Object { $_.CommandLine -like "*$state*" } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force }
  Start-Sleep 1
  # Kept with the captures: it says why a service stopped.
  if (Test-Path "$state/service.log") {
    Copy-Item "$state/service.log" "$out/service.log"
    Get-Content "$state/service.log" -Tail 40
  }
  Remove-Item $files, $saved -Recurse -Force -ErrorAction SilentlyContinue
  Remove-Item $state, "$state-links", "$state-site-*" -Recurse -Force -ErrorAction SilentlyContinue
}
# The refused call above left its own exit code.
exit 0
