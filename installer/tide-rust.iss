; Inno Setup script for Tide. It removes the Electron Tide (the program only: settings,
; history and sign-ins in %APPDATA% stay) and installs clean, under its own AppId and folder.
; Build: cargo build --release, then
;   iscc installer\tide-rust.iss
; Output: installer\Output\tide-rust-setup-<version>.exe, the name the app's updater looks
; for in Tide's releases (src/update.rs).
; ARM64: cargo build --release --target aarch64-pc-windows-msvc, then
;   iscc /DArm64 installer\tide-rust.iss  ->  tide-rust-setup-<version>-arm64.exe

#define AppName "Tide"
#ifndef AppVersion
  #define AppVersion "5.0.0"
#endif
#define AppExe "tide-rust.exe"
#ifdef Arm64
  #define Arch "arm64"
  #define Suffix "-arm64"
  #define BinDir "..\target\aarch64-pc-windows-msvc\release"
#else
  #define Arch "x64compatible"
  #define Suffix ""
  #define BinDir "..\target\release"
#endif

[Setup]
; Not the Electron app's: that one is removed by its own uninstaller, below.
AppId={{ABA6B82A-38BC-4687-B4AA-13D13F193924}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher=martinesq
AppPublisherURL=https://github.com/martinesq/Tide-player
AppSupportURL=https://github.com/martinesq/Tide-player/issues
AppComments=Fork of Orchard (SFG545), built on ytm-rs (grapedjuice)
DefaultDirName={autopf}\Tide Rust
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
; Per-user install by default (no UAC prompt); the user can pick all-users instead.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed={#Arch}
ArchitecturesInstallIn64BitMode={#Arch}
MinVersion=10.0
OutputBaseFilename=tide-rust-setup-{#AppVersion}{#Suffix}
Compression=lzma2/ultra
SolidCompression=yes
WizardStyle=modern
SetupIconFile=..\assets\icon\icon.ico
UninstallDisplayIcon={app}\{#AppExe}
CloseApplications=yes

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#BinDir}\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-AGPL"; DestDir: "{app}"; Flags: ignoreversion
; The models of smart crossfade (analysis/models.rs looks for them beside the program).
Source: "..\assets\models\*.onnx"; DestDir: "{app}\models"; Flags: ignoreversion

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{group}\Uninstall {#AppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Registry]
; tide-rust:// links. HKA is HKCU for per-user installs, HKLM for all-users.
; The installed app also re-registers itself under HKCU on launch.
Root: HKA; Subkey: "Software\Classes\tide-rust"; ValueType: string; ValueName: ""; ValueData: "URL:Tide Protocol"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\tide-rust"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKA; Subkey: "Software\Classes\tide-rust\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"",0"
Root: HKA; Subkey: "Software\Classes\tide-rust\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"" ""%1"""
; Settings > General > Open when you sign in writes this value; it goes with the app.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "Tide-Rust"; Flags: uninsdeletevalue dontcreatekey

[UninstallDelete]
; Installers downloaded by the in-app updater. Settings and sign-ins stay.
Type: filesandordirs; Name: "{userappdata}\Tide-Rust\data\updates"
; The app's own Start menu shortcut on an all-users install, for a custom app icon.
Type: files; Name: "{userprograms}\{#AppName}\{#AppName}.lnk"
Type: dirifempty; Name: "{userprograms}\{#AppName}"

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent

[Code]
{ The Electron Tide: electron-builder's uninstall key for dev.martinesq.tide. }
const
  OldKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\4da757bd-0087-57d8-b752-14c7d4073afa';

{ Runs its own uninstaller, silently, and waits. "_?=" keeps it from handing over to a copy
  of itself and returning at once; it has to be last and unquoted. Its app data stays. }
function RemoveOldTide(Root: Integer; Scope, Verb: String): Boolean;
var
  Command, Uninstaller, Dir, Params: String;
  Quote, Code: Integer;
begin
  Result := True;
  if not RegQueryStringValue(Root, OldKey, 'UninstallString', Command) then
    exit;
  if Copy(Command, 1, 1) <> '"' then
    exit;
  Delete(Command, 1, 1);
  Quote := Pos('"', Command);
  if Quote = 0 then
    exit;
  Uninstaller := Copy(Command, 1, Quote - 1);
  Dir := ExtractFileDir(Uninstaller);
  { Only a folder that really holds it. }
  if not (FileExists(Uninstaller) and FileExists(Dir + '\resources\app.asar')) then
    exit;
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /T /IM Tide.exe', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Params := Scope + ' /S _?=' + Dir;
  { The uninstaller can't delete itself while it runs: cmd does, and the folder if empty.
    Not for a folder whose name cmd would read as commands: it runs as administrator. }
  if (Pos('&', Dir) = 0) and (Pos('^', Dir) = 0) and (Pos('%', Dir) = 0) then
    ShellExec(Verb, ExpandConstant('{cmd}'), '/S /C ""' + Uninstaller + '" ' + Params + '& del /q "' + Uninstaller + '"& rmdir "' + Dir + '""', '', SW_HIDE, ewWaitUntilTerminated, Code)
  else
    ShellExec(Verb, Uninstaller, Params, '', SW_HIDE, ewWaitUntilTerminated, Code);
  Result := not FileExists(Dir + '\Tide.exe');
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Dir: String;
begin
  Result := '';
  { Installed for everyone, removing it asks for an administrator. }
  if not (RemoveOldTide(HKLM, '/allusers', 'runas') and RemoveOldTide(HKCU, '/currentuser', '')) then
  begin
    Result := 'The previous Tide could not be removed. Close it, or uninstall it from Windows Settings, then run this installer again.';
    exit;
  end;
  RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'electron.app.Tide');
  Dir := ExpandConstant('{app}');
  if FileExists(Dir + '\resources\app.asar') then
    Result := 'This folder has another program in it. Choose another folder for Tide.';
end;
