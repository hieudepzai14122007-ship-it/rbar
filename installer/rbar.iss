; rbar's Windows installer (Inno Setup 6.3 or later).
;
;   iscc /DAppVersion=0.1.0 installer\rbar.iss      -> dist\rbar-setup-0.1.0.exe
;
; Build target\release\rbar.exe first. GitHub Actions does both (.github/workflows/build.yml).
; Installs for the current user only, so it never asks for admin rights.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif

[Setup]
AppId={{29AF36C8-D67A-4C90-B3B7-29781204B3E6}
AppName=rbar
AppVersion={#AppVersion}
AppVerName=rbar {#AppVersion}
AppPublisher=rbar
AppPublisherURL=https://github.com/hieudepzai14122007-ship-it/rbar
AppSupportURL=https://github.com/hieudepzai14122007-ship-it/rbar/issues
AppUpdatesURL=https://github.com/hieudepzai14122007-ship-it/rbar/releases
VersionInfoVersion={#AppVersion}
PrivilegesRequired=lowest
DefaultDirName={autopf}\rbar
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Windows 11
MinVersion=10.0.22000
OutputDir=..\dist
OutputBaseFilename=rbar-setup-{#AppVersion}
SetupIconFile=..\assets\rbar.ico
UninstallDisplayIcon={app}\rbar.ico
UninstallDisplayName=rbar
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes

[Tasks]
Name: "startup"; Description: "Start rbar when I sign in"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\target\release\rbar.exe"; DestDir: "{app}"; Flags: ignoreversion
; the exe carries no icon resource, so the shortcuts and Installed apps use this one
Source: "..\assets\rbar.ico"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\rbar"; Filename: "{app}\rbar.exe"; IconFilename: "{app}\rbar.ico"
Name: "{autodesktop}\rbar"; Filename: "{app}\rbar.exe"; IconFilename: "{app}\rbar.ico"; Tasks: desktopicon

[Registry]
; the same value rbar's own "Start with Windows" switch reads and writes (prefs.rs)
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "rbar"; ValueData: """{app}\rbar.exe"""; Tasks: startup

[Run]
Filename: "{app}\rbar.exe"; Description: "{cm:LaunchProgram,rbar}"; Flags: nowait postinstall skipifsilent

[Code]
const
  WM_CLOSE = $0010;
  RUN_KEY = 'Software\Microsoft\Windows\CurrentVersion\Run';

{ Close the running bar with WM_CLOSE, like its own Quit, so it gives back the strip it reserves
  at the top of the screen. Then force-close whatever is left: a bar that didn't go in 5 s, or a
  short-lived `rbar --apps` / `rbar --pick` helper that would keep rbar.exe locked. }
procedure CloseRbar();
var
  Tries, ResultCode: Integer;
begin
  if FindWindowByClassName('rbar') <> 0 then begin
    PostMessage(FindWindowByClassName('rbar'), WM_CLOSE, 0, 0);
    Tries := 0;
    while (Tries < 50) and (FindWindowByClassName('rbar') <> 0) do begin
      Sleep(100);
      Tries := Tries + 1;
    end;
  end;
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM rbar.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  CloseRbar();
  Result := '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Value, Local: String;
begin
  if CurUninstallStep = usUninstall then begin
    CloseRbar();
    { rbar's "Start with Windows" switch may have written this even without the installer's task }
    if RegQueryStringValue(HKCU, RUN_KEY, 'rbar', Value) and
       (Pos(Lowercase(ExpandConstant('{app}\rbar.exe')), Lowercase(Value)) > 0) then
      RegDeleteValue(HKCU, RUN_KEY, 'rbar');
  end;
  if CurUninstallStep = usPostUninstall then begin
    Local := ExpandConstant('{localappdata}');
    DelTree(Local + '\rbar', True, True, True); { the Store apps cache }
    if not UninstallSilent() and
       (MsgBox('Also delete your rbar settings and recent searches?', mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES) then begin
      DelTree(ExpandConstant('{userappdata}\rbar'), True, True, True);
      DeleteFile(Local + '\rbar-recent.json');
      DeleteFile(Local + '\rbar-sysstats');
    end;
  end;
end;
