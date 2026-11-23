; Setup .exe (Inno Setup 6). Built by packaging/build-installers.ps1:
;   ISCC /DAppVersion=1.2.3 /DFileLabel=123-abc1234 /DSourceDir=<folder with ttoverlay.exe> /DOutputDir=<dir> ttoverlay.iss
; Per-user install by default (no admin prompt); the user can choose all users instead.
; Recordings and settings live in %LOCALAPPDATA%\TTOverlay and are kept on uninstall.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef FileLabel
  #define FileLabel AppVersion
#endif
#ifndef SourceDir
  #define SourceDir "..\target\package\TTOverlay"
#endif
#ifndef OutputDir
  #define OutputDir "..\target\installers"
#endif

[Setup]
; AppId must never change: it is how newer versions find and replace older ones.
AppId={{C933FDEF-8F7C-4A21-B280-4A592C600A48}
AppName=TTOverlay
AppVersion={#AppVersion}
AppVerName=TTOverlay {#AppVersion}
AppPublisher=TTOverlay
DefaultDirName={autopf}\TTOverlay
DefaultGroupName=TTOverlay
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=TTOverlay-{#FileLabel}-setup
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\ttoverlay.exe
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#SourceDir}\ttoverlay.exe"; DestDir: "{app}"; Flags: ignoreversion

[InstallDelete]
; Older versions shipped DuckDB as a separate DLL; it's now inside ttoverlay.exe.
Type: files; Name: "{app}\duckdb.dll"

[Icons]
Name: "{autoprograms}\TTOverlay"; Filename: "{app}\ttoverlay.exe"
Name: "{autodesktop}\TTOverlay"; Filename: "{app}\ttoverlay.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\ttoverlay.exe"; Description: "{cm:LaunchProgram,TTOverlay}"; Flags: nowait postinstall skipifsilent
