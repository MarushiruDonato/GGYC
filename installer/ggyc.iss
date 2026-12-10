; GG远程 Windows 安装包（Inno Setup 6）。
;
; 一般用 scripts\build-installer.ps1 生成，它会先编译、收集文件，再调用：
;   ISCC.exe /DAppVersion=0.1.0 /DStageDir=..\target\ggyc-stage installer\ggyc.iss
;
; 要点：
; - 装到 Program Files\GGYC，需要管理员权限：要给程序加防火墙放行规则，以后的系统服务也要装在这里。
; - AppId 固定不变，新版本直接覆盖安装；安装前会先关掉正在运行的 GG远程。
; - 用户数据（设备身份、配对记录、设置、日志）在 %LOCALAPPDATA%\GGYC，安装和升级都不碰；
;   卸载时可以勾选一并删除，默认保留。

#ifndef AppVersion
  #error 需要用 /DAppVersion=x.y.z 指定版本号
#endif
#ifndef StageDir
  #define StageDir "..\target\ggyc-stage"
#endif

#define AppName "GG远程"
#define AppExe "ggyc.exe"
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
zh.DeleteData=同时删除本机的设备身份、配对记录和设置
zh.DeleteDataHint=删除后，这台电脑再装上 GG远程就是一台新设备，需要和其他设备重新配对。不勾选则保留，以后重装可以直接接着用。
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
; 登记“以管理员权限启动”的计划任务：程序普通权限启动时经它换成管理员进程（不弹 UAC），
; 否则远程时任务管理器这类管理员窗口收不到键鼠
Filename: "{app}\{#AppExe}"; Parameters: "elevation-task install"; Flags: runhidden; StatusMsg: "正在设置启动方式…"
; 用当前登录用户的身份启动，不要继承安装程序的管理员权限（程序自己会经计划任务换成管理员进程）
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchApp}"; Flags: nowait postinstall skipifsilent unchecked runasoriginaluser

[UninstallRun]
Filename: "{app}\{#AppExe}"; Parameters: "elevation-task remove"; Flags: runhidden; RunOnceId: "DelElevatedTask"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""{#FirewallRule}"""; Flags: runhidden; RunOnceId: "DelFirewall"

[Code]
var
  DeleteUserData: Boolean;

{ 结束正在运行的 GG远程（关窗口只会缩到托盘，所以直接结束进程） }
procedure StopRunningApp;
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM {#AppExe} /IM ggyc-cli.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(500);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningApp;
  Result := '';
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
  if UninstallSilent then
  begin
    Result := True;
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
    Check.Caption := CustomMessage('DeleteData');
    Check.Checked := False;

    Hint := TNewStaticText.Create(Form);
    Hint.Parent := Form;
    Hint.Left := ScaleX(38);
    Hint.Top := ScaleY(74);
    Hint.Width := Form.ClientWidth - ScaleX(58);
    Hint.AutoSize := False;
    Hint.WordWrap := True;
    Hint.Height := ScaleY(48);
    Hint.Caption := CustomMessage('DeleteDataHint');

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
    StopRunningApp;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
  begin
    { 程序自己写的开机自启项 }
    RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'GGYC');
    if DeleteUserData then
      DelTree(ExpandConstant('{localappdata}\GGYC'), True, True, True);
  end;
end;
