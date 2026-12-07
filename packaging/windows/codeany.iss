; Inno Setup script for the Windows installer. Built in CI:
;   iscc /DVersion=<version> /DSource=<dir with codeany.exe> packaging\windows\codeany.iss
#ifndef Version
  #define Version "0.0.0"
#endif
#ifndef Source
  #define Source "..\..\target\release"
#endif

[Setup]
AppId={{6F4C2E8B-4D1A-4E8B-9C55-2B7A1D0C0DE1}
AppName=CodeAny
AppVersion={#Version}
AppPublisher=ThinkAny, LLC
AppPublisherURL=https://codeany.ai
DefaultDirName={autopf}\CodeAny
DefaultGroupName=CodeAny
DisableProgramGroupPage=yes
; Per-user by default, so installing needs no administrator.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\..\target\packages
OutputBaseFilename=CodeAny_{#Version}_x64_setup
SetupIconFile=..\..\target\packages\codeany.ico
UninstallDisplayIcon={app}\codeany.ico
Compression=lzma2
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
WizardStyle=modern

[Files]
Source: "{#Source}\codeany.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Source}\imc.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\packages\codeany.ico"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\CodeAny"; Filename: "{app}\codeany.exe"; IconFilename: "{app}\codeany.ico"
Name: "{autodesktop}\CodeAny"; Filename: "{app}\codeany.exe"; IconFilename: "{app}\codeany.ico"; Tasks: desktopicon

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Run]
Filename: "{app}\codeany.exe"; Description: "{cm:LaunchProgram,CodeAny}"; Flags: nowait postinstall skipifsilent
; The in-app updater runs Setup silently with /RELAUNCH=1: start the new version.
Filename: "{app}\codeany.exe"; Flags: nowait runasoriginaluser; Check: Relaunch

[UninstallRun]
; Only remove the logon task if it points at this installation.
Filename: "{app}\codeany.exe"; Parameters: "service prepare-update"; Flags: runhidden waituntilterminated
Filename: "{app}\codeany.exe"; Parameters: "service remove-owned"; Flags: runhidden waituntilterminated

[Code]
var
  RestartService: Boolean;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ProgramPath: String;
  Code: Integer;
begin
  Result := '';
  ProgramPath := ExpandConstant('{app}\codeany.exe');
  if FileExists(ProgramPath) then begin
    { Old releases interpret unknown CLI arguments as a request to show a window.
      Always use this installer's CLI to prepare the old installation. }
    ExtractTemporaryFile('codeany.exe');
    if ExecAsOriginalUser(ExpandConstant('{tmp}\codeany.exe'), 'service prepare-update "' + ProgramPath + '"', '', SW_HIDE, ewWaitUntilTerminated, Code) then begin
      if Code = 10 then RestartService := True;
      if Code = 1 then Result := 'CodeAny could not finish shutting down its background service.';
    end;
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
begin
  if (CurStep = ssPostInstall) and RestartService then
    ExecAsOriginalUser(ExpandConstant('{app}\codeany.exe'), 'serve', '', SW_HIDE, ewNoWait, Code);
end;

function Relaunch: Boolean;
begin
  Result := ExpandConstant('{param:relaunch|0}') = '1';
end;
