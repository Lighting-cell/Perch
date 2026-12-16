; Perch Inno Setup 6 script (per-user, no UAC)

#define MyAppName "Perch"
#ifndef MyAppVersion
  #define MyAppVersion "1.3.6"
#endif
#define MyAppExeName "perch.exe"

[Setup]
AppId={{D502A4F1-E319-4AC0-936B-B23A523286EE}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher=Perch
DefaultDirName={autopf}\Perch
DefaultGroupName=Perch
DisableProgramGroupPage=yes
DisableWelcomePage=no
PrivilegesRequired=lowest
OutputDir=..\target\dist
OutputBaseFilename=Perch-Setup-{#MyAppVersion}-x64
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.22000
UninstallDisplayIcon={app}\assets\perch.ico
SetupIconFile=..\assets\perch.ico
VersionInfoVersion={#MyAppVersion}
LicenseFile=..\LICENSE
CloseApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "contextmenu"; Description: "在文件夹右键菜单中添加“在 Perch 中打开”"; GroupDescription: "Windows Explorer integration:"; Flags: checkedonce

[Files]
Source: "..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\perch-open.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\perch-window.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\vendor\conpty\conpty.dll"; DestDir: "{app}\conpty"; Flags: ignoreversion
Source: "..\vendor\conpty\x64\OpenConsole.exe"; DestDir: "{app}\conpty\x64"; Flags: ignoreversion
Source: "..\vendor\conpty\LICENSE"; DestDir: "{app}\conpty"; Flags: ignoreversion
Source: "..\assets\perch.ico"; DestDir: "{app}\assets"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\scripts\claude-perch-statusline.ps1"; DestDir: "{app}\scripts"; Flags: ignoreversion
Source: "..\examples\agent-status.sample.json"; DestDir: "{app}\examples"; Flags: ignoreversion
Source: "..\examples\quota-providers.sample.toml"; DestDir: "{app}\examples"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Perch (Win32)"; Filename: "{app}\perch-window.exe"; WorkingDir: "{%USERPROFILE}"; IconFilename: "{app}\assets\perch.ico"
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{%USERPROFILE}"; IconFilename: "{app}\assets\perch.ico"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{%USERPROFILE}"; IconFilename: "{app}\assets\perch.ico"

[Registry]
Root: HKCU; Subkey: "Software\Classes\Directory\shell\Perch"; ValueType: string; ValueName: ""; ValueData: "在 Perch 中打开"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKCU; Subkey: "Software\Classes\Directory\shell\Perch"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\assets\perch.ico"; Tasks: contextmenu
Root: HKCU; Subkey: "Software\Classes\Directory\shell\Perch"; ValueType: string; ValueName: "Position"; ValueData: "Top"; Tasks: contextmenu
Root: HKCU; Subkey: "Software\Classes\Directory\shell\Perch\command"; ValueType: string; ValueName: ""; ValueData: """{app}\perch-open.exe"" --cwd ""%1"""; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\Perch"; ValueType: string; ValueName: ""; ValueData: "在 Perch 中打开"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\Perch"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\assets\perch.ico"; Tasks: contextmenu
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\Perch"; ValueType: string; ValueName: "Position"; ValueData: "Top"; Tasks: contextmenu
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\Perch\command"; ValueType: string; ValueName: ""; ValueData: """{app}\perch-open.exe"" --cwd ""%V"""; Flags: uninsdeletekey; Tasks: contextmenu

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "Launch {#MyAppName}"; Flags: nowait postinstall skipifsilent
Filename: "{sys}\ie4uinit.exe"; Parameters: "-show"; Flags: runhidden; StatusMsg: "刷新图标缓存..."

[UninstallDelete]
Type: files; Name: "{app}\*.log"

[Code]
procedure RemoveContextMenuKeys;
begin
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Directory\shell\Perch');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Directory\Background\shell\Perch');
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Shell, Shortcut: Variant;
  ShortcutPath: String;
begin
  if CurStep = ssInstall then
  begin
    RemoveContextMenuKeys;
  end;
  if CurStep = ssPostInstall then
  begin
    ShortcutPath := ExpandConstant('{userdesktop}\Perch.lnk');
    if FileExists(ShortcutPath) then
    begin
      try
        Shell := CreateOleObject('WScript.Shell');
        Shortcut := Shell.CreateShortcut(ShortcutPath);
        Shortcut.TargetPath := ExpandConstant('{app}\perch.exe');
        Shortcut.WorkingDirectory := ExpandConstant('{%USERPROFILE}');
        Shortcut.IconLocation := ExpandConstant('{app}\assets\perch.ico,0');
        Shortcut.Save;
      except
      end;
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    RemoveContextMenuKeys;
  end;
end;
