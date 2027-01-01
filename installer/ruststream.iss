; RustStream — Inno Setup script (Windows, per-user install).
;
; Build locally (from the repository root, after `cargo build --release`):
;   "C:\Program Files (x86)\Inno Setup 6\ISCC.exe" installer\ruststream.iss
; Override the version (the release workflow does this from the git tag):
;   ISCC.exe /DAppVersion=1.0.0 installer\ruststream.iss
;
; The installer is per-user (no administrator rights): binaries land in
; %LOCALAPPDATA%\Programs\RustStream. User data (identity, settings,
; trusted devices, session exports) lives in %APPDATA%\RustStream and is
; deliberately NOT removed by the uninstaller — it contains the device
; identity other computers trust.

#ifndef AppVersion
  #define AppVersion "1.0.0-rc2"
#endif

#define AppName "RustStream"
#define AppPublisher "Dorian Giquel"
#define AppUrl "https://github.com/dorianskyfr/RustStream"
#define AppExeName "ruststream.exe"

[Setup]
AppId={{7C4D9A21-5E83-4B6F-A1C9-3D2E8F405B17}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppUrl}
AppSupportURL={#AppUrl}
AppUpdatesURL={#AppUrl}/releases
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
LicenseFile=..\LICENSE-MIT
OutputDir=..\target\installer
OutputBaseFilename=RustStream-Setup-{#AppVersion}-x64
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
UninstallDisplayName={#AppName}
UninstallDisplayIcon={app}\{#AppExeName}

[Languages]
Name: "french"; MessagesFile: "compiler:Languages\French.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\target\release\ruststream.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\ruststream-cli.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\ruststream-relay.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{group}\RustStream Relay"; Filename: "{app}\ruststream-relay.exe"; Comment: "Rendezvous relay (console)"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent
