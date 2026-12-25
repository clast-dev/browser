# Runs a lane with a time limit, and shows its log however it ends.
param($lane)
$out = New-Item -ItemType Directory -Force out
$run = Start-Process pwsh -PassThru -WindowStyle Hidden -ArgumentList '-NoProfile', '-File', 'spikes/ime/drive.ps1', $lane -RedirectStandardOutput "$out/log.txt" -RedirectStandardError "$out/errors.txt"
$null = $run.Handle
$ended = $run.WaitForExit(120000)
if (-not $ended) {
  Add-Type -AssemblyName System.Windows.Forms, System.Drawing
  $screen = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $picture = [System.Drawing.Bitmap]::new($screen.Width, $screen.Height)
  [System.Drawing.Graphics]::FromImage($picture).CopyFromScreen(0, 0, 0, 0, $picture.Size); $picture.Save("$out/hung.png")
  Get-Process | Where-Object MainWindowTitle | Format-Table Name, Id, MainWindowTitle | Out-String | Write-Host
  $run.Kill($true)
}
Get-Process clast-browser, clast-browser-shell -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep 1
Get-Content "$out/log.txt", "$out/errors.txt"
if (-not $ended) { 'FAILED: hung for 120 s'; exit 1 }
if (-not (Select-String -Quiet -SimpleMatch 'all checks passed' "$out/log.txt")) { 'FAILED: see above'; exit 1 }
exit 0
