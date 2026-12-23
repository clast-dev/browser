# Temporary proof for #595: samples TCP and UDP sockets every second.
param([string]$Out = "target/sockets/sockets.log")
New-Item -ItemType Directory -Force (Split-Path $Out) | Out-Null
"dynamic ports: $((netsh int ipv4 show dynamicport tcp) -join ' ')" | Out-File $Out
"tcp global: $((netsh int ipv4 show global) -join ' ')" | Out-File $Out -Append
while ($true) {
  $tcp = Get-NetTCPConnection -ErrorAction SilentlyContinue
  $states = ($tcp | Group-Object State | ForEach-Object { "$($_.Name)=$($_.Count)" }) -join ' '
  $udp = (Get-NetUDPEndpoint -ErrorAction SilentlyContinue | Measure-Object).Count
  $dyn = ($tcp | Where-Object { $_.LocalPort -ge 49152 } | Measure-Object).Count
  $owners = ($tcp | Group-Object OwningProcess | Sort-Object Count -Descending | Select-Object -First 3 | ForEach-Object {
      $name = (Get-Process -Id $_.Name -ErrorAction SilentlyContinue).ProcessName
      "$name($($_.Name))=$($_.Count)" }) -join ' '
  $tw = $tcp | Where-Object State -eq TimeWait
  $twLocal = ($tw | Where-Object { $_.LocalPort -ge 49152 } | Measure-Object).Count
  $chrome = (Get-Process chrome -ErrorAction SilentlyContinue | Measure-Object).Count
  "$(Get-Date -Format HH:mm:ss) tcp=$($tcp.Count) $states localDynamic=$dyn twLocalDynamic=$twLocal udp=$udp chrome=$chrome top: $owners" | Out-File $Out -Append
  Start-Sleep -Seconds 1
}
