; Scripts\make-installer.ps1 builds the app and installer. See docs/releases.md.

#ifndef Version
  #error Run Scripts\make-installer.ps1 instead, which says what to put in here
#endif

; The app looks for the first of these, in System\Updates.cs, to learn how it was installed. So neither may change.
#define Id "com.dangeredwolf.starport"
#define Mutex "com.dangeredwolf.starport.running"
#define Capabilities "Software\Starport\Capabilities"
#define Link "Starport.Link"

[Setup]
AppId={#Id}
AppName=Starport
AppVersion={#Version}
AppVerName=Starport {#Version}
AppPublisher=dangeredwolf
AppPublisherURL=https://starport.dangeredwolf.com
VersionInfoVersion={#Version}
DefaultDirName={autopf}\Starport
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableFinishedPage=yes
OutputDir={#Output}
OutputBaseFilename=Starport-{#Version}-{#Platform}-setup
SetupIconFile=..\Starport\Assets\Starport.ico
UninstallDisplayIcon={app}\Starport.exe
UninstallDisplayName=Starport
WizardStyle=modern dynamic
Compression=lzma2/max
SolidCompression=yes
; What the app itself needs.
MinVersion=10.0.17763
#if Platform == "arm64"
ArchitecturesAllowed=arm64
ArchitecturesInstallIn64BitMode=arm64
#else
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
#endif

; Asks whether it is for everybody. Only then does it take an administrator. Later versions go where the first one
; went, without asking again.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog

; Files may still be on their way to a server, so it is up to the user to exit the app, and not to us.
AppMutex={#Mutex}
CloseApplications=no
ChangesAssociations=yes

[Tasks]
Name: desktopicon; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Files]
Source: "{#Source}\*"; DestDir: "{app}"; Excludes: "*.pdb"; Flags: ignoreversion recursesubdirs
Source: "..\..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Starport"; Filename: "{app}\Starport.exe"
Name: "{autodesktop}\Starport"; Filename: "{app}\Starport.exe"; Tasks: desktopicon

; HKA is the part of the registry for everybody or for one user, whichever it was installed for.
[Registry]
Root: HKA; Subkey: "Software\Classes\{#Link}"; ValueType: string; ValueData: "Link to a server"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\{#Link}"; ValueType: string; ValueName: "URL Protocol"
Root: HKA; Subkey: "Software\Classes\{#Link}\DefaultIcon"; ValueType: string; ValueData: "{app}\Starport.exe,0"
; Links can come from anywhere. After the dashes, nothing in them is taken for an option.
Root: HKA; Subkey: "Software\Classes\{#Link}\shell\open\command"; ValueType: string; ValueData: """{app}\Starport.exe"" -- ""%1"""

; Offers Starport for links, next to other apps that can open them. What only we can open is up to the code below.
Root: HKA; Subkey: "Software\Starport"; Flags: uninsdeletekeyifempty
Root: HKA; Subkey: "{#Capabilities}"; ValueType: string; ValueName: "ApplicationName"; ValueData: "Starport"; Flags: uninsdeletekey
Root: HKA; Subkey: "{#Capabilities}"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "Free client for SFTP, FTP, WebDAV and more"
Root: HKA; Subkey: "{#Capabilities}"; ValueType: string; ValueName: "ApplicationIcon"; ValueData: "{app}\Starport.exe,0"
; The same as in apps/mac/Config/Info.plist.
#dim Schemes[8] {"sftp", "ftp", "ftps", "s3", "smb", "nfs", "davs", "dav"}
#define SchemeList
#define I
#sub AddScheme
Root: HKA; Subkey: "{#Capabilities}\URLAssociations"; ValueType: string; ValueName: "{#Schemes[I]}"; ValueData: "{#Link}"
#expr SchemeList = SchemeList + Schemes[I] + " "
#endsub
#for {I = 0; I < DimOf(Schemes); I++} AddScheme
Root: HKA; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "Starport"; ValueData: "{#Capabilities}"; Flags: uninsdeletevalue

[Run]
; What Setup starts itself may not follow links that users have made, as it may not either (RedirectionGuard). Without
; an administrator, that goes for the app as well. Explorer passes it on to the one that runs already, which may.
Filename: "{win}\explorer.exe"; Parameters: """{app}\Starport.exe"""; Flags: nowait runasoriginaluser skipifsilent; Check: not IsUpdate
; The app was there before the update. It is never to run as an administrator.
Filename: "{win}\explorer.exe"; Parameters: """{app}\Starport.exe"""; Flags: nowait runasoriginaluser; Check: IsUpdate

[Code]
const
  SYNCHRONIZE = $00100000;
  BM_CLICK = $00F5;

function OpenProcess(Access: DWORD; Inherit: BOOL; Process: DWORD): THandle;
  external 'OpenProcess@kernel32.dll stdcall';
function WaitForSingleObject(Handle: THandle; Milliseconds: DWORD): DWORD;
  external 'WaitForSingleObject@kernel32.dll stdcall';
function CloseHandle(Handle: THandle): BOOL;
  external 'CloseHandle@kernel32.dll stdcall';

{ The app starts this with /UPDATE and its own process, as the last thing before it exits. }
function IsUpdate: Boolean;
begin
  Result := ExpandConstant('{param:UPDATE|}') <> '';
end;

{ Keep the desktop shortcut available through /TASKS without prompting for it. }
function ShouldSkipPage(PageID: Integer): Boolean;
begin
  Result := PageID = wpSelectTasks;
end;

{ Inno insists on showing Ready when all earlier wizard pages were skipped.
  Queue the click so the wizard finishes changing pages before installing. }
procedure CurPageChanged(PageID: Integer);
begin
  if (PageID = wpReady) and not WizardSilent then
    PostMessage(WizardForm.NextButton.Handle, BM_CLICK, 0, 0);
end;

function InitializeSetup: Boolean;
var
  App: THandle;
begin
  Result := True;
  App := OpenProcess(SYNCHRONIZE, False, StrToIntDef(ExpandConstant('{param:UPDATE|0}'), 0));
  if App = 0 then Exit;
  WaitForSingleObject(App, 30000);
  CloseHandle(App);
end;

function OpensWithUs(Scheme: String): Boolean;
var
  Command: String;
begin
  Result := RegQueryStringValue(HKA, 'Software\Classes\' + Scheme + '\shell\open\command', '', Command) and
    (Pos(Lowercase(ExpandConstant('"{app}\Starport.exe"')), Lowercase(Command)) = 1);
end;

{ Browsers do nothing about links that no app is the usual one for. So that is what we are for those that nobody
  else has asked for, and only for those. }
procedure CurStepChanged(Step: TSetupStep);
var
  Schemes: TArrayOfString;
  Key: String;
  I: Integer;
begin
  if Step <> ssPostInstall then Exit;
  Schemes := StringSplit(Trim('{#SchemeList}'), [' '], stExcludeEmpty);
  for I := 0 to GetArrayLength(Schemes) - 1 do begin
    if RegKeyExists(HKCR, Schemes[I]) and not OpensWithUs(Schemes[I]) then Continue;
    Key := 'Software\Classes\' + Schemes[I];
    RegWriteStringValue(HKA, Key, '', 'URL:' + Schemes[I]);
    RegWriteStringValue(HKA, Key, 'URL Protocol', '');
    RegWriteStringValue(HKA, Key + '\DefaultIcon', '', ExpandConstant('{app}\Starport.exe,0'));
    RegWriteStringValue(HKA, Key + '\shell\open\command', '', ExpandConstant('"{app}\Starport.exe" -- "%1"'));
  end;
end;

{ Servers and settings stay, and so does what is not uploaded yet. }
procedure CurUninstallStepChanged(Step: TUninstallStep);
var
  Schemes: TArrayOfString;
  Command: String;
  I: Integer;
begin
  if Step <> usUninstall then Exit;
  { Another app may have taken over since. }
  Schemes := StringSplit(Trim('{#SchemeList}'), [' '], stExcludeEmpty);
  for I := 0 to GetArrayLength(Schemes) - 1 do
    if OpensWithUs(Schemes[I]) then RegDeleteKeyIncludingSubkeys(HKA, 'Software\Classes\' + Schemes[I]);
  { The app adds this itself, if the user wants it to start when they sign in. }
  if not RegQueryStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Starport', Command) then Exit;
  { There may be another one, installed for everybody or only for this user. }
  if Pos(Lowercase(ExpandConstant('"{app}\Starport.exe"')), Lowercase(Command)) = 1 then
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Starport');
end;
