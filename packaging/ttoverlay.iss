; Setup .exe (Inno Setup 6). Built by packaging/build-installers.ps1:
;   ISCC /DAppVersion=1.2.3 /DFileLabel=123-abc1234 /DSourceDir=<folder with ttoverlay.exe> /DOutputDir=<dir> ttoverlay.iss
; Per-user install by default (no admin prompt); the user can choose all users instead.
; Installing over an earlier version removes it first and keeps its folder. Recordings and
; settings live in %LOCALAPPDATA%\TTOverlay; uninstall asks whether to delete them (default: keep).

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
; An upgrade keeps the earlier install's folder and per-user/all-users choice.
UsePreviousAppDir=yes
UsePreviousPrivileges=yes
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

[Code]
const
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#SetupSetting("AppId")}_is1';

{ The earlier install's uninstaller, in the install mode (per-user / all users) this setup uses. }
function PreviousUninstaller(): String;
begin
  Result := '';
  if RegQueryStringValue(HKA, UninstallKey, 'UninstallString', Result) then
    Result := RemoveQuotes(Result);
end;

{ True when the installed ttoverlay.exe can't be opened for writing (TTOverlay is running). }
function AppIsRunning(const Exe: String): Boolean;
var
  Stream: TFileStream;
begin
  Result := False;
  if not FileExists(Exe) then Exit;
  try
    Stream := TFileStream.Create(Exe, fmOpenReadWrite or fmShareExclusive);
    Stream.Free;
  except
    Result := True;
  end;
end;

{ After Install is clicked: remove the earlier version first (silently, keeping its data), so
  nothing from it is left behind. The folder was already read from it (UsePreviousAppDir). }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Uninstaller: String;
  Code, Waited: Integer;
begin
  Result := '';
  Uninstaller := PreviousUninstaller();
  if (Uninstaller = '') or not FileExists(Uninstaller) then Exit;

  if AppIsRunning(ExtractFilePath(Uninstaller) + 'ttoverlay.exe') then begin
    Result := 'TTOverlay is running. Choose Exit from its tray menu, then click Back and Next to continue.';
    Exit;
  end;

  if not Exec(Uninstaller, '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /TTOVERLAYUPGRADE=1', '',
              SW_HIDE, ewWaitUntilTerminated, Code) then begin
    Result := 'Could not remove the earlier version: ' + SysErrorMessage(Code);
    Exit;
  end;
  if Code <> 0 then begin
    Result := 'Could not remove the earlier version (exit code ' + IntToStr(Code) + ').';
    Exit;
  end;
  { The uninstaller returns just before its helper deletes the old uninstaller .exe; wait for
    that so it can't delete the new one. }
  Waited := 0;
  while FileExists(Uninstaller) and (Waited < 100) do begin
    Sleep(100);
    Waited := Waited + 1;
  end;
  if FileExists(Uninstaller) then
    Result := 'The earlier version is still being removed. Click Back and Next to try again.';
end;

{ Uninstall: ask whether to also delete recordings and settings (default: keep). Never on an
  upgrade or a silent uninstall. }
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Data: String;
begin
  if CurUninstallStep <> usPostUninstall then Exit;
  if UninstallSilent or (ExpandConstant('{param:TTOVERLAYUPGRADE|0}') = '1') then Exit;
  Data := ExpandConstant('{localappdata}\TTOverlay');
  if not DirExists(Data) then Exit;
  if MsgBox('Also delete your TTOverlay recordings and settings?' + #13#10#13#10 + Data + #13#10#13#10 +
            'Choose No to keep them for a later install. Deleting can''t be undone.',
            mbConfirmation, MB_YESNO or MB_DEFBUTTON2) <> IDYES then Exit;
  if not DelTree(Data, True, True, True) then
    MsgBox('Some files couldn''t be deleted. Choose Exit from TTOverlay''s tray menu if it''s running, ' +
           'then delete this folder yourself:' + #13#10#13#10 + Data, mbError, MB_OK);
end;
