#define ProductId "ClastBrowser.clast-dev.browser"

[Setup]
AppId={#ProductId}
AppName=Clast Browser
AppVersion={#ReleaseLabel}
AppPublisher=Clast
AppPublisherURL=https://github.com/clast-dev/browser
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
DefaultDirName={localappdata}\Programs\Clast Browser
DisableDirPage=yes
DisableProgramGroupPage=yes
UninstallDisplayIcon={app}\clast-browser-shell.exe
SetupMutex={#ProductId}.Setup
CloseApplications=no
RestartApplications=no
WizardStyle=modern
OutputDir={#OutputDirectory}
OutputBaseFilename=Clast-Browser-{#ReleaseLabel}-windows-x64-setup

[Files]
Source: "{#BuildDirectory}\clast-browser.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BuildDirectory}\clast-browser-shell.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\NOTICE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Notices}"; DestDir: "{app}"; DestName: "THIRD-PARTY-NOTICES.md"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\Clast Browser"; Filename: "{app}\clast-browser-shell.exe"; WorkingDir: "{app}"

[Code]
const
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#ProductId}_is1';
  BusyMessage = 'Quit Clast Browser, including its tray icon, and stop any running clast-browser.exe in Task Manager. Then try again.';

function FileCanBeReplaced(const Path: String): Boolean;
var
  Stream: TFileStream;
begin
  Result := True;
  if FileExists(Path) then
  begin
    try
      Stream := TFileStream.Create(Path, fmOpenReadWrite or fmShareExclusive);
      Stream.Free;
    except
      Result := False;
    end;
  end;
end;

function BrowserFilesCanBeReplaced: Boolean;
begin
  Result := FileCanBeReplaced(ExpandConstant('{app}\clast-browser.exe')) and
    FileCanBeReplaced(ExpandConstant('{app}\clast-browser-shell.exe'));
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  PreviousDir: String;
begin
  Result := '';
  if RegQueryStringValue(HKCU64, UninstallKey, 'InstallLocation', PreviousDir) then
  begin
    if CompareText(AddBackslash(PreviousDir), ExpandConstant('{app}\')) <> 0 then
      Result := 'Install this upgrade in the existing Clast Browser folder.'
    else if not BrowserFilesCanBeReplaced then
      Result := BusyMessage;
  end
  else if FileExists(ExpandConstant('{app}\clast-browser.exe')) or
    FileExists(ExpandConstant('{app}\clast-browser-shell.exe')) or
    FileExists(ExpandConstant('{app}\LICENSE')) or
    FileExists(ExpandConstant('{app}\NOTICE')) or
    FileExists(ExpandConstant('{app}\THIRD-PARTY-NOTICES.md')) or
    FileExists(ExpandConstant('{userprograms}\Clast Browser.lnk')) then
    Result := 'Setup found existing Clast Browser files. Move them before installing.';
  if Result <> '' then
    Log(Result);
end;

function InitializeUninstall: Boolean;
begin
  Result := BrowserFilesCanBeReplaced;
  if not Result then
  begin
    Log(BusyMessage);
    SuppressibleMsgBox(BusyMessage, mbError, MB_OK, IDOK);
  end;
end;
