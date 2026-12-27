#define MyAppName "Обновщик"
#define MyAppDirName "Obnovshik"
#define MyAppVersion "1.5.1"
#define MyAppPublisher "Obnovshik"
#define MyAppExeName "obnovshik.exe"

[Setup]
AppId={{8E4D9C2A-6F3B-4B71-9E12-5C8A1D7F30B2}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
VersionInfoVersion={#MyAppVersion}
VersionInfoProductVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppDirName}
UsePreviousAppDir=no
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist-installer
OutputBaseFilename=Obnovshik-Setup-{#MyAppVersion}
SetupIconFile=..\src-tauri\icons\icon.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
AppMutex=ObnovshikAppMutex
CloseApplications=yes
CloseApplicationsFilter={#MyAppExeName}

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"

[Tasks]
Name: "desktopicon"; Description: "Создать ярлык на рабочем столе"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "..\src-tauri\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\apps.json"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "Запустить {#MyAppName} после установки"; Flags: nowait postinstall skipifsilent shellexec

[Code]
const
  WEBVIEW2_CLIENT_KEY = 'Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WEBVIEW2_WOW64_KEY = 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WEBVIEW2_DOWNLOAD_URL = 'https://developer.microsoft.com/microsoft-edge/webview2/#download';

function HasValidWebView2Version(const RootKey: Integer; const SubKey: String): Boolean;
var
  Version: String;
begin
  Result := False;
  if RegQueryStringValue(RootKey, SubKey, 'pv', Version) then
  begin
    Version := Trim(Version);
    if (Version <> '') and (Version <> '0.0.0.0') then
      Result := True;
  end;
end;

function IsWebView2RuntimeInstalled(): Boolean;
begin
  Result := HasValidWebView2Version(HKEY_CURRENT_USER, WEBVIEW2_CLIENT_KEY);

  if not Result and IsWin64 then
    Result := HasValidWebView2Version(HKEY_LOCAL_MACHINE, WEBVIEW2_WOW64_KEY);

  if not Result then
    Result := HasValidWebView2Version(HKEY_LOCAL_MACHINE, WEBVIEW2_CLIENT_KEY);
end;

function InitializeSetup(): Boolean;
var
  Choice: Integer;
  ErrorCode: Integer;
begin
  Result := True;

  if not IsWebView2RuntimeInstalled() then
  begin
    Choice := MsgBox(
      'В системе не обнаружен компонент Microsoft Edge WebView2 Runtime, необходимый для работы программы «Обновщик».' + #13#10 + #13#10 +
      'Нажмите «Да», чтобы открыть официальную страницу загрузки WebView2 Runtime и завершить установку.' + #13#10 +
      'Нажмите «Нет», чтобы всё равно продолжить установку.' + #13#10 +
      'Нажмите «Отмена» для выхода.',
      mbConfirmation,
      MB_YESNOCANCEL
    );

    case Choice of
      IDYES:
        begin
          ShellExec('open', WEBVIEW2_DOWNLOAD_URL, '', '', SW_SHOWNORMAL, ewNoWait, ErrorCode);
          Result := False;
        end;
      IDNO:
        Result := True;
      IDCANCEL:
        Result := False;
    end;
  end;
end;

procedure CleanupLegacyInstallDir();
var
  OldDir: String;
  CurrentDir: String;
  Candidate: String;
begin
  OldDir := RemoveBackslashUnlessRoot(ExpandConstant('{autopf}\Обновщик'));
  CurrentDir := RemoveBackslashUnlessRoot(ExpandConstant('{app}'));

  if (CompareText(CurrentDir, OldDir) = 0) or (not DirExists(OldDir)) then
    Exit;

  Candidate := AddBackslash(OldDir) + 'obnovshik.exe';
  if FileExists(Candidate) then
    DeleteFile(Candidate);

  Candidate := AddBackslash(OldDir) + 'apps.json';
  if FileExists(Candidate) then
    DeleteFile(Candidate);

  Candidate := AddBackslash(OldDir) + 'unins000.exe';
  if FileExists(Candidate) then
    DeleteFile(Candidate);

  Candidate := AddBackslash(OldDir) + 'unins000.dat';
  if FileExists(Candidate) then
    DeleteFile(Candidate);

  RemoveDir(OldDir);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    CleanupLegacyInstallDir();
end;
