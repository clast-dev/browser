param($tag)
$list = New-WinUserLanguageList en-US
$list.Add($tag)
Set-WinUserLanguageList $list -Force
Start-Process ctfmon.exe
Start-Sleep 3
Get-WinUserLanguageList | Format-List LanguageTag, InputMethodTips
Get-ChildItem 'HKLM:\SOFTWARE\Microsoft\CTF\TIP' | ForEach-Object { $_.PSChildName }
Get-ChildItem C:\Windows\System32\IME -ErrorAction SilentlyContinue | ForEach-Object Name
