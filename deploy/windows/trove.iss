; The install wizard. Build it with: iscc /DVersion=1.2.3 /DPrograms=C:\...\target\release deploy\windows\trove.iss
; It installs for one user and never asks for an administrator, so it works on managed and shared computers.
#ifndef Version
  #error Give the version with /DVersion=
#endif
#ifndef Programs
  #define Programs "..\..\target\release"
#endif

[Setup]
AppId={{6B0E4E0C-3C0B-4F57-9E0C-6B7D3F0C8A51}
AppName=Trove
AppVersion={#Version}
AppVerName=Trove {#Version}
AppPublisher=Trove
VersionInfoVersion={#Version}
PrivilegesRequired=lowest
DefaultDirName={localappdata}\Programs\Trove
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableWelcomePage=no
DisableReadyPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
WizardStyle=modern
SetupIconFile=..\..\crates\app\icons\trove.ico
WizardImageFile=wizard.bmp
WizardSmallImageFile=wizard-small.bmp
UninstallDisplayIcon={app}\Trove.exe
UninstallDisplayName=Trove
OutputBaseFilename=Trove-Setup-{#Version}
OutputDir=..\..\dist
Compression=lzma2/max
SolidCompression=yes
; Trove stops its own programs, see below.
CloseApplications=no
RestartApplications=no

[Messages]
WelcomeLabel1=Welcome to Trove
WelcomeLabel2=This installs Trove {#Version} for you on this computer. It keeps your folders the same as on your Trove server.%n%nAfterwards, Trove asks for the address of your server and lets you choose what to sync. It then runs in the background and starts by itself whenever you sign in.
FinishedHeadingLabel=Trove is installed
FinishedLabelNoIcons=You find Trove next to the clock and in the Start menu.
FinishedLabel=You find Trove next to the clock and in the Start menu.
ClickFinish=

[Tasks]
Name: desktop; Description: "Put an icon on the desktop"; Flags: unchecked

[Files]
Source: "{#Programs}\Trove.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Programs}\trove-engine.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Programs}\trove-away.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Programs}\trove-menu.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Programs}\trove-menu.msix"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\icon.png"; DestDir: "{app}"; DestName: "trove.png"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\..\THIRD-PARTY-LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Trove"; Filename: "{app}\Trove.exe"
Name: "{autodesktop}\Trove"; Filename: "{app}\Trove.exe"; Tasks: desktop

[UninstallDelete]
Type: files; Name: "{app}\*.old"

[Registry]
; Links that start with trove: open the window with the link filled in.
Root: HKCU; Subkey: "Software\Classes\trove"; ValueType: string; ValueData: "Trove link"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\trove"; ValueName: "URL Protocol"; ValueType: string; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\trove\shell\open\command"; ValueType: string; ValueData: """{app}\Trove.exe"" ""%1"""
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueName: "Trove"; ValueType: string; ValueData: """{app}\Trove.exe"" --background"; Flags: uninsdeletevalue
; The name and picture on Trove's notifications.
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\Trove.App"; ValueName: "DisplayName"; ValueType: string; ValueData: "Trove"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\Trove.App"; ValueName: "IconUri"; ValueType: string; ValueData: "{app}\trove.png"

[Run]
Filename: "{app}\trove-engine.exe"; Parameters: "autostart on"; Flags: runhidden; StatusMsg: "Setting Trove up to start by itself..."
Filename: "{app}\Trove.exe"; Description: "Open Trove and connect to your server"; Flags: postinstall nowait skipifsilent
Filename: "{app}\Trove.exe"; Parameters: "--background"; Flags: nowait skipifnotsilent

[Code]
const
  WebViewKey = 'Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';

var
  Download: TDownloadWizardPage;
  Stopped, Installed, AppAside, EngineAside, AwayAside, MenuAside: Boolean;
  { Where Trove is, known from the first step that needs it. }
  Dir: String;

function HasWebView: Boolean;
var
  V: String;
begin
  Result := (RegQueryStringValue(HKLM32, 'SOFTWARE\' + WebViewKey, 'pv', V)
    or RegQueryStringValue(HKCU, 'Software\' + WebViewKey, 'pv', V)) and (V <> '') and (V <> '0.0.0.0');
end;

procedure InitializeWizard;
begin
  Download := CreateDownloadPage('One more part', 'Trove needs Microsoft''s WebView2 to show its window.', nil);
end;

procedure Hidden(Exe, Parameters: String);
var
  Code: Integer;
begin
  Exec(Exe, Parameters, '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

{ Stops the programs of this user only. The scheduled task goes first, because it would start them again. }
procedure StopTrove;
var
  Mine: String;
begin
  if not FileExists(Dir + '\trove-engine.exe') then
    exit;
  Mine := ' /FI "USERNAME eq ' + GetUserNameString + '"';
  Hidden(Dir + '\trove-engine.exe', 'autostart off');
  Hidden(ExpandConstant('{sys}\taskkill.exe'), '/F /IM Trove.exe' + Mine);
  Hidden(Dir + '\trove-engine.exe', 'quit');
  Sleep(1500);
  Hidden(ExpandConstant('{sys}\taskkill.exe'), '/F /IM trove-engine.exe' + Mine);
  Hidden(ExpandConstant('{sys}\taskkill.exe'), '/F /IM trove-away.exe' + Mine);
  Sleep(300);
end;

function InApp(Name: String): String;
begin
  Result := Dir + '\' + Name;
end;

{ Windows does not replace a program that somebody has open, such as a virus scanner, but it renames it. }
function Aside(Name: String): Boolean;
begin
  DeleteFile(InApp(Name + '.old'));
  Result := FileExists(InApp(Name)) and RenameFile(InApp(Name), InApp(Name + '.old'));
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Result := '';
  if not HasWebView then begin
    Download.Clear;
    Download.Add('https://go.microsoft.com/fwlink/p/?LinkId=2124703', 'webview2.exe', '');
    Download.Show;
    try
      try
        Download.Download;
        Exec(ExpandConstant('{tmp}\webview2.exe'), '/silent /install', '', SW_HIDE, ewWaitUntilTerminated, Code);
      except
        Log('WebView2: ' + GetExceptionMessage);
      end;
    finally
      Download.Hide;
    end;
    if not HasWebView then
      SuppressibleMsgBox('Microsoft''s WebView2 could not be installed. Trove will sync, but its window needs WebView2. '
        + 'Run this wizard again when the computer is online.', mbInformation, MB_OK, IDOK);
  end;
  Dir := WizardDirValue;
  Stopped := True;
  StopTrove;
  AppAside := Aside('Trove.exe');
  EngineAside := Aside('trove-engine.exe');
  AwayAside := Aside('trove-away.exe');
  MenuAside := Aside('trove-menu.dll');
end;

procedure CurStepChanged(Step: TSetupStep);
begin
  if Step = ssPostInstall then begin
    Installed := True;
    { What is still open somewhere stays until the next time. }
    DeleteFile(InApp('Trove.exe.old'));
    DeleteFile(InApp('trove-engine.exe.old'));
    DeleteFile(InApp('trove-away.exe.old'));
    DeleteFile(InApp('trove-menu.dll.old'));
  end;
end;

{ All programs or none: a new one next to an old one would think that everything is up to date. }
procedure PutBack(Name: String);
begin
  if DeleteFile(InApp(Name)) or not FileExists(InApp(Name)) then
    RenameFile(InApp(Name + '.old'), InApp(Name));
end;

{ An update that did not work leaves the old programs, which have to go on. }
procedure DeinitializeSetup;
var
  Code: Integer;
begin
  if not Installed then begin
    if AppAside then
      PutBack('Trove.exe');
    if EngineAside then
      PutBack('trove-engine.exe');
    if AwayAside then
      PutBack('trove-away.exe');
    if MenuAside then
      PutBack('trove-menu.dll');
  end;
  if Stopped and not Installed and FileExists(Dir + '\trove-engine.exe') then begin
    Hidden(Dir + '\trove-engine.exe', 'autostart on');
    Exec(Dir + '\Trove.exe', '--background', '', SW_SHOWNORMAL, ewNoWait, Code);
  end;
end;

procedure CurUninstallStepChanged(Step: TUninstallStep);
begin
  if Step = usUninstall then begin
    Dir := ExpandConstant('{app}');
    if SuppressibleMsgBox('Should Trove also forget your server and which folders it synced? Your files stay in any case. Files that are online only stay on your server.',
      mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES then begin
      Hidden(ExpandConstant('{app}\trove-engine.exe'), 'disconnect');
      StopTrove;
      Hidden(ExpandConstant('{app}\trove-engine.exe'), 'detach');
      DelTree(ExpandConstant('{localappdata}\Trove'), True, True, True);
    end else begin
      StopTrove;
      Hidden(ExpandConstant('{app}\trove-engine.exe'), 'detach');
    end;
  end;
end;
