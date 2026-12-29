; GG远程 Windows 安装包（Inno Setup 6）。
;
; 一般用 scripts\build-installer.ps1 生成，它会先编译、收集文件，再调用：
;   ISCC.exe /DAppVersion=0.1.0 /DStageDir=..\target\ggyc-stage installer\ggyc.iss
;
; 要点：
; - 装到 Program Files\GGYC，需要管理员权限：要给程序加防火墙放行规则，以后的系统服务也要装在这里。
; - AppId 固定不变，新版本直接覆盖安装；安装前会先关掉正在运行的 GG远程。
;   如果关之前程序开着，装完会自动以托盘方式重新启动它（不用点“完成”）：远程连着做升级时，
;   连接会随程序关闭断开，装完系统服务和程序都会自己起来，主控端重新连上即可。
; - 程序内“立即更新”以 /SILENT /LaunchApp=1 运行本安装包（见 app/src/update.rs）：程序启动安装包后
;   自己退出，装完按 /LaunchApp=1 打开程序窗口；安装前的停止步骤失败时也把程序重新打开，不让它就此消失。
; - 用户数据（设备身份、配对记录、设置、日志）在 %LOCALAPPDATA%\GGYC，安装和升级都不碰；
;   卸载时可以勾选一并删除，默认保留。
; - 系统服务“GG远程 服务”（开机未登录、锁屏、UAC 确认框时也能被控，见 app/src/service.rs）：
;   安装时注册并启动，卸载时删除。它的数据（被控身份、允许连进来的设备）在 %ProgramData%\GGYC，
;   和用户数据一起按勾选决定删不删。

#ifndef AppVersion
  #error 需要用 /DAppVersion=x.y.z 指定版本号
#endif
#ifndef StageDir
  #define StageDir "..\target\ggyc-stage"
#endif

#define AppName "GG远程"
#define AppExe "ggyc.exe"
#define CliExe "ggyc-cli.exe"
#define FirewallRule "GG远程"

[Setup]
; 这个 GUID 是安装包的身份，永远不要改，否则新版本会被当成另一个软件，装出两份
AppId={{0A7466EB-1E94-4085-BC58-A6552A55E78E}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=GGYC
VersionInfoVersion={#AppVersion}
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} 安装程序
DefaultDirName={autopf}\GGYC
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir=..\target\installer
OutputBaseFilename=GGYC-Setup-{#AppVersion}
SetupIconFile=..\assets\logo\icon.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
WizardStyle=modern
Compression=lzma2/ultra64
SolidCompression=yes
; 程序关闭窗口时会缩到托盘，系统的“自动关闭程序”关不掉它，所以自己在 [Code] 里结束进程
CloseApplications=no

[Languages]
; Inno Setup 自带的语言里没有简体中文，用社区维护的译文（取自 jrsoftware/issrc 的 Files/Languages/Unofficial，对应 6.5+）
Name: "zh"; MessagesFile: "ChineseSimplified.isl"

[CustomMessages]
zh.DesktopIcon=在桌面上创建快捷方式
zh.LaunchApp=启动 GG远程
zh.UninstallTitle=卸载 GG远程
zh.UninstallPrompt=即将从这台电脑上卸载 GG远程。
zh.DeleteData=同时删除本机的设备身份、配对记录和设置（包括系统服务的）
zh.DeleteDataHint=删除后，这台电脑再装上 GG远程就是一台新设备，需要和其他设备重新配对。不勾选则保留，以后重装可以直接接着用。
zh.DeleteMachineData=仅删除 GG远程 系统服务的设备身份与配对记录
zh.KeepOtherUserHint=当前提权账户与桌面用户不同或无法核对。将保留所有用户的设置和开机自启项。
zh.StopFailed=无法确认 GG远程 已正常停止，请稍后重试。为保护服务和正在运行的程序，已取消本次操作。
zh.InstallingService=正在安装系统服务…
zh.ServiceFailed=系统服务没有装上：开机未登录、锁屏时远程连不进来。请重启电脑后重新运行安装包。
zh.UninstallButton=卸载
zh.CancelButton=取消

[Tasks]
Name: "desktopicon"; Description: "{cm:DesktopIcon}"; Flags: unchecked

[Files]
Source: "{#StageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
; 防火墙：按程序放行（打洞时端口是临时分配的，按端口放行不全），先删旧规则免得重复
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""{#FirewallRule}"""; Flags: runhidden; StatusMsg: "正在设置防火墙…"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""{#FirewallRule}"" dir=in action=allow program=""{app}\{#AppExe}"" enable=yes profile=any"; Flags: runhidden
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""{#FirewallRule}"" dir=in action=allow program=""{app}\{#CliExe}"" enable=yes profile=any"; Flags: runhidden
; 登记“以管理员权限启动”的计划任务：程序普通权限启动时经它换成管理员进程（不弹 UAC），
; 否则远程时任务管理器这类管理员窗口收不到键鼠
Filename: "{app}\{#AppExe}"; Parameters: "elevation-task install"; Flags: runhidden; StatusMsg: "正在设置启动方式…"
; 用当前登录用户的身份启动，不要继承安装程序的管理员权限（程序自己会经计划任务换成管理员进程）
; 升级前程序开着的话装完已经自动重启了（见 CurStepChanged），就不再给这个勾选项
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchApp}"; Flags: nowait postinstall skipifsilent unchecked runasoriginaluser; Check: OfferLaunchApp

[UninstallRun]
Filename: "{app}\{#AppExe}"; Parameters: "service uninstall"; Flags: runhidden; RunOnceId: "DelService"
Filename: "{app}\{#AppExe}"; Parameters: "elevation-task remove"; Flags: runhidden; RunOnceId: "DelElevatedTask"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""{#FirewallRule}"""; Flags: runhidden; RunOnceId: "DelFirewall"

[Code]
type
  TServiceStatus = record
    ServiceType, State, ControlsAccepted, Win32ExitCode, ServiceExitCode, CheckPoint, WaitHint: LongWord;
  end;

function OpenSCManager(Machine, Database, Access: LongWord): THandle;
  external 'OpenSCManagerW@advapi32.dll stdcall';
function OpenService(Manager: THandle; Name: String; Access: LongWord): THandle;
  external 'OpenServiceW@advapi32.dll stdcall';
function QueryServiceStatus(Service: THandle; var Status: TServiceStatus): Boolean;
  external 'QueryServiceStatus@advapi32.dll stdcall';
function ControlService(Service: THandle; Control: LongWord; var Status: TServiceStatus): Boolean;
  external 'ControlService@advapi32.dll stdcall';
function CloseServiceHandle(Handle: THandle): Boolean;
  external 'CloseServiceHandle@advapi32.dll stdcall';
function StartService(Service: THandle; ArgCount, Args: LongWord): Boolean;
  external 'StartServiceW@advapi32.dll stdcall';
function GetShellWindow: HWND;
  external 'GetShellWindow@user32.dll stdcall';
function GetWindowThreadProcessId(Window: HWND; var Pid: LongWord): LongWord;
  external 'GetWindowThreadProcessId@user32.dll stdcall';
function GetCurrentProcessId: LongWord;
  external 'GetCurrentProcessId@kernel32.dll stdcall';

var
  DeleteUserData, SameUser, AppWasRunning: Boolean;
  { 服务是安装或卸载程序停下的：中途中止时要重新启动，否则重启电脑前远程连不进来 }
  ServiceStopped: Boolean;

{ 直接检查 SCM 数字状态，不依赖系统语言。停止超时或权限不足时中止，
  绝不强杀服务，避免 SCM 在升级途中自动重启它。 }
function StopServiceAndWait: Boolean;
var
  Manager, Service: THandle;
  Status: TServiceStatus;
  I: Integer;
  Sent: Boolean;
begin
  Result := False;
  Manager := OpenSCManager(0, 0, 1); { SC_MANAGER_CONNECT }
  if Manager = 0 then exit;
  try
    Service := OpenService(Manager, 'GGYC', $24); { QUERY_STATUS | STOP }
    if Service = 0 then
    begin
      Result := DLLGetLastError = 1060; { ERROR_SERVICE_DOES_NOT_EXIST }
      exit;
    end;
    try
      Sent := False;
      for I := 0 to 120 do
      begin
        if not QueryServiceStatus(Service, Status) then exit;
        if Status.State = 1 then  { SERVICE_STOPPED }
        begin
          Result := True;
          exit;
        end;
        if not Sent and (Status.State <> 2) and (Status.State <> 3) then
        begin
          if not ControlService(Service, 1, Status) then
            if DLLGetLastError <> 1062 then exit;
          Sent := True;
          ServiceStopped := True;
        end;
        Sleep(250);
      end;
    finally
      CloseServiceHandle(Service);
    end;
  finally
    CloseServiceHandle(Manager);
  end;
end;

{ 服务已经删掉、或者已经在运行时什么都不会发生 }
procedure RestartStoppedService;
var
  Manager, Service: THandle;
begin
  if not ServiceStopped then exit;
  Manager := OpenSCManager(0, 0, 1); { SC_MANAGER_CONNECT }
  if Manager = 0 then exit;
  try
    Service := OpenService(Manager, 'GGYC', $10); { SERVICE_START }
    if Service = 0 then exit;
    try
      if not StartService(Service, 0, 0) then Log('service start: ' + SysErrorMessage(DLLGetLastError));
    finally
      CloseServiceHandle(Service);
    end;
  finally
    CloseServiceHandle(Manager);
  end;
end;

function WmiService: Variant;
var
  Locator: Variant;
begin
  Locator := CreateOleObject('WbemScripting.SWbemLocator');
  Result := Locator.ConnectServer('.', 'root\cimv2');
end;

function OwnerSid(Wmi: Variant; Pid: LongWord): String;
var
  Process, Owner: Variant;
begin
  Result := '';
  Process := Wmi.Get('Win32_Process.Handle="' + IntToStr(Pid) + '"');
  Owner := Process.ExecMethod_('GetOwnerSid');
  if Owner.ReturnValue = 0 then Result := Owner.Sid;
end;

{ 从其他用户账户提权后 HKCU 和 LocalAppData 指向管理员。仅在桌面 Shell 和
  卸载进程的所有者 SID 一致时才操作用户数据。无 Shell 的静默卸载也保留。 }
function IsDesktopUser: Boolean;
var
  ShellPid: LongWord;
  Wmi: Variant;
  Sid: String;
begin
  Result := False;
  try
    ShellPid := 0;
    GetWindowThreadProcessId(GetShellWindow, ShellPid);
    if ShellPid = 0 then exit;
    Wmi := WmiService;
    Sid := OwnerSid(Wmi, ShellPid);
    Result := (Sid <> '') and (Sid = OwnerSid(Wmi, GetCurrentProcessId));
  except
    Log('Cannot verify the desktop user. Keeping per-user data. ' + GetExceptionMessage);
  end;
end;

{ 仅关闭当前安装目录下的进程，不碰开发目录的同名程序。 }
function StopRunningApp: Boolean;
var
  Wmi, Processes, Process: Variant;
  I, Attempt: Integer;
  Path, Gui, Cli: String;
  Found: Boolean;
begin
  Result := False;
  if not StopServiceAndWait then exit;
  Gui := ExpandConstant('{app}\{#AppExe}');
  Cli := ExpandConstant('{app}\{#CliExe}');
  if not FileExists(Gui) and not FileExists(Cli) then
  begin
    Result := True;
    exit;
  end;
  try
    Wmi := WmiService;
    for Attempt := 0 to 20 do
    begin
      Found := False;
      Processes := Wmi.ExecQuery('SELECT * FROM Win32_Process WHERE Name="{#AppExe}" OR Name="{#CliExe}"');
      for I := 0 to Processes.Count - 1 do
      begin
        Process := Processes.ItemIndex(I);
        if not VarIsNull(Process.ExecutablePath) then
        begin
          Path := Process.ExecutablePath;
          if (CompareText(Path, Gui) = 0) or (CompareText(Path, Cli) = 0) then
          begin
            Found := True;
            if CompareText(Path, Gui) = 0 then AppWasRunning := True;
            if Attempt = 0 then Process.Terminate(0);
          end;
        end;
      end;
      if not Found then
      begin
        Result := True;
        exit;
      end;
      Sleep(250);
    end;
  except
    Log('Cannot close GGYC. ' + GetExceptionMessage);
  end;
end;

{ 程序内自动更新传了 /LaunchApp=1：装完打开程序窗口（不是只放托盘） }
function LaunchRequested: Boolean;
begin
  Result := ExpandConstant('{param:LaunchApp|0}') = '1';
end;

procedure LaunchApp(Params: String);
var
  ResultCode: Integer;
begin
  if ExecAsOriginalUser(ExpandConstant('{app}\{#AppExe}'), Params, '', SW_SHOWNORMAL, ewNoWait, ResultCode) then
    Log('launched {#AppExe} ' + Params)
  else
    Log('failed to launch {#AppExe}: ' + SysErrorMessage(ResultCode));
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if not StopRunningApp then
  begin
    Result := CustomMessage('StopFailed');
    RestartStoppedService;
    { 自动更新时程序已经自己退出了：装不了就把旧版本重新打开 }
    if LaunchRequested and FileExists(ExpandConstant('{app}\{#AppExe}')) then LaunchApp('');
  end;
end;

{ 完成页上“启动 GG远程”的勾选项：升级前程序开着的话已经自动拉起了，不再给 }
function OfferLaunchApp: Boolean;
begin
  Result := not AppWasRunning and not LaunchRequested;
end;

{ 注册并启动系统服务（已经装过就更新）。不放在 [Run] 里：那里拿不到退出码，失败了也显示安装成功 }
procedure InstallService;
var
  ResultCode: Integer;
begin
  WizardForm.StatusLabel.Caption := CustomMessage('InstallingService');
  if not Exec(ExpandConstant('{app}\{#AppExe}'), 'service install', '', SW_HIDE, ewWaitUntilTerminated, ResultCode)
    or (ResultCode <> 0) then
  begin
    Log('service install failed: ' + IntToStr(ResultCode));
    SuppressibleMsgBox(CustomMessage('ServiceFailed'), mbError, MB_OK, IDOK);
  end;
end;

{ 文件、防火墙、计划任务弄好以后（[Run] 里非 postinstall 的项已经跑完），装系统服务，
  再把升级前开着的程序重新拉起来。静默安装也照做；用当前登录用户的身份启动，--tray 只放托盘图标不弹窗口。
  程序内自动更新（/LaunchApp=1）时程序已经自己退出了，装完直接打开窗口。 }
procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep <> ssPostInstall then exit;
  InstallService;
  if LaunchRequested then LaunchApp('')
  else if AppWasRunning then LaunchApp('--tray');
end;

{ 安装结束时（包括出错、取消）都会调用 }
procedure DeinitializeSetup;
begin
  RestartStoppedService;
end;

{ 卸载结束时（包括取消）都会调用 }
procedure DeinitializeUninstall;
begin
  RestartStoppedService;
end;

{ 卸载前弹一个确认框，带“删除本机数据”的勾选项（默认不勾） }
function InitializeUninstall: Boolean;
var
  Form: TSetupForm;
  Prompt, Hint: TNewStaticText;
  Check: TNewCheckBox;
  OkButton, CancelButton: TNewButton;
begin
  DeleteUserData := False;
  SameUser := IsDesktopUser;
  if UninstallSilent then
  begin
    Result := StopRunningApp;
    if not Result then
    begin
      Log(CustomMessage('StopFailed'));
      RestartStoppedService;
    end;
    exit;
  end;

  Form := CreateCustomForm(ScaleX(440), ScaleY(190), False, True);
  try
    Form.Caption := CustomMessage('UninstallTitle');

    Prompt := TNewStaticText.Create(Form);
    Prompt.Parent := Form;
    Prompt.Left := ScaleX(20);
    Prompt.Top := ScaleY(18);
    Prompt.Width := Form.ClientWidth - ScaleX(40);
    Prompt.Caption := CustomMessage('UninstallPrompt');

    Check := TNewCheckBox.Create(Form);
    Check.Parent := Form;
    Check.Left := ScaleX(20);
    Check.Top := ScaleY(50);
    Check.Width := Form.ClientWidth - ScaleX(40);
    Check.Height := ScaleY(20);
    if SameUser then Check.Caption := CustomMessage('DeleteData')
    else Check.Caption := CustomMessage('DeleteMachineData');
    Check.Checked := False;

    Hint := TNewStaticText.Create(Form);
    Hint.Parent := Form;
    Hint.Left := ScaleX(38);
    Hint.Top := ScaleY(74);
    Hint.Width := Form.ClientWidth - ScaleX(58);
    Hint.AutoSize := False;
    Hint.WordWrap := True;
    Hint.Height := ScaleY(48);
    if SameUser then Hint.Caption := CustomMessage('DeleteDataHint')
    else Hint.Caption := CustomMessage('KeepOtherUserHint');

    OkButton := TNewButton.Create(Form);
    OkButton.Parent := Form;
    OkButton.Caption := CustomMessage('UninstallButton');
    OkButton.Width := ScaleX(88);
    OkButton.Height := ScaleY(26);
    OkButton.Left := Form.ClientWidth - ScaleX(20) - OkButton.Width * 2 - ScaleX(10);
    OkButton.Top := Form.ClientHeight - ScaleY(40);
    OkButton.ModalResult := mrOk;
    OkButton.Default := True;

    CancelButton := TNewButton.Create(Form);
    CancelButton.Parent := Form;
    CancelButton.Caption := CustomMessage('CancelButton');
    CancelButton.Width := ScaleX(88);
    CancelButton.Height := ScaleY(26);
    CancelButton.Left := Form.ClientWidth - ScaleX(20) - CancelButton.Width;
    CancelButton.Top := OkButton.Top;
    CancelButton.ModalResult := mrCancel;
    CancelButton.Cancel := True;

    Result := Form.ShowModal = mrOk;
    DeleteUserData := Check.Checked;
  finally
    Form.Free;
  end;

  if Result then
  begin
    Result := StopRunningApp;
    if not Result then
    begin
      RestartStoppedService;
      MsgBox(CustomMessage('StopFailed'), mbError, MB_OK);
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
  begin
    if SameUser and IsDesktopUser then
    begin
      RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'GGYC');
      if DeleteUserData then
        DelTree(ExpandConstant('{localappdata}\GGYC'), True, True, True);
    end;
    if DeleteUserData then
      DelTree(ExpandConstant('{commonappdata}\GGYC'), True, True, True);
  end;
end;
