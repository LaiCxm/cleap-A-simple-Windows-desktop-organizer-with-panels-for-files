#define AppVersion ReadIni(SourcePath + "..\Cargo.toml", "package", "version")
#define AppGuid "74DDA243-BDB6-4A56-9BD8-C9F861BA7DE0"

[Setup]
AppId={{{#AppGuid}}
AppName=cleap
AppVersion={#AppVersion}
WizardStyle=modern light
WizardSizePercent=112,100
DefaultDirName={localappdata}\Programs\cleap
DisableWelcomePage=yes
DisableDirPage=no
DisableProgramGroupPage=yes
DisableReadyPage=yes
SetupIconFile=assets\cleap.ico
WizardSmallImageFile=assets\mark.png
UninstallDisplayName=cleap
UninstallDisplayIcon={app}\cleap.ico
PrivilegesRequired=lowest
MinVersion=10.0.22000
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
RestartApplications=no
OutputDir=..\target\installer
OutputBaseFilename=cleap-setup-{#AppVersion}-x64

[Languages]
Name: "zh"; MessagesFile: "ChineseSimplified.isl"

[Messages]
zh.SetupWindowTitle=安装 cleap
zh.ButtonWizardBrowse=浏览…
zh.FinishedHeadingLabel=cleap 已安装
zh.FinishedLabel=你可以从开始菜单打开 cleap。
zh.FinishedLabelNoIcons=你可以从开始菜单打开 cleap。

[CustomMessages]
zh.AutostartTask=登录 Windows 时启动 cleap
zh.DesktopIconTask=创建桌面快捷方式

[Tasks]
Name: "autostart"; Description: "{cm:AutostartTask}"
Name: "desktopicon"; Description: "{cm:DesktopIconTask}"; Flags: unchecked

[Files]
Source: "..\target\release\cleap.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "assets\cleap.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "assets\desktop-preview.png"; Flags: dontcopy

[Icons]
Name: "{userprograms}\cleap"; Filename: "{app}\cleap.exe"; WorkingDir: "{app}"; IconFilename: "{app}\cleap.ico"
Name: "{userdesktop}\cleap"; Filename: "{app}\cleap.exe"; WorkingDir: "{app}"; IconFilename: "{app}\cleap.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\cleap.exe"; WorkingDir: "{app}"; Description: "打开 cleap"; Flags: nowait postinstall skipifsilent

[Code]
const
  TaskTriggerLogon = 9;
  TaskActionExec = 0;
  TaskLogonInteractiveToken = 3;
  TaskEnumerateHidden = 1;
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{{#AppGuid}}_is1';

var
  BrandPanel: TPanel;
  AutostartChoice, DesktopIconChoice: TNewCheckBox;
  HeaderExtra: Integer;

procedure AddLabel(Parent: TWinControl; Text: String; Left, Top, Size: Integer;
  Color: TColor; Bold: Boolean);
var
  LabelControl: TNewStaticText;
begin
  LabelControl := TNewStaticText.Create(WizardForm);
  LabelControl.Parent := Parent;
  LabelControl.Left := ScaleX(Left);
  LabelControl.Top := ScaleY(Top);
  LabelControl.Caption := Text;
  LabelControl.Font.Size := Size;
  LabelControl.Font.Color := Color;
  if Bold then
    LabelControl.Font.Style := [fsBold];
  LabelControl.StyleElements := LabelControl.StyleElements - [seFont];
end;

function AddChoice(Text: String; Top: Integer): TNewCheckBox;
begin
  Result := TNewCheckBox.Create(WizardForm);
  Result.Parent := WizardForm.SelectDirPage;
  Result.SetBounds(0, ScaleY(Top), WizardForm.SelectDirPage.ClientWidth, ScaleY(23));
  Result.Caption := Text;
end;

function TaskSetting(TaskNames, Name: String; Default: Boolean): Boolean;
var
  Names: TStringList;
begin
  Names := TStringList.Create;
  try
    Names.CommaText := TaskNames;
    if (Names.IndexOf(Name) >= 0) or (Names.IndexOf('*' + Name) >= 0) then
      Result := True
    else if Names.IndexOf('!' + Name) >= 0 then
      Result := False
    else
      Result := Default;
  finally
    Names.Free;
  end;
end;

procedure LoadTaskChoices;
var
  Selected, Deselected, Argument, TaskNames: String;
  Index: Integer;
begin
  RegQueryStringValue(HKCU, UninstallKey, 'Inno Setup: Selected Tasks', Selected);
  RegQueryStringValue(HKCU, UninstallKey, 'Inno Setup: Deselected Tasks', Deselected);
  AutostartChoice.Checked := TaskSetting(Selected, 'autostart',
    not TaskSetting(Deselected, 'autostart', False));
  DesktopIconChoice.Checked := TaskSetting(Selected, 'desktopicon', False);
  for Index := 1 to ParamCount do
  begin
    Argument := ParamStr(Index);
    if CompareText(Copy(Argument, 1, 7), '/TASKS=') = 0 then
    begin
      AutostartChoice.Checked := False;
      DesktopIconChoice.Checked := False;
      TaskNames := Copy(Argument, 8, Length(Argument));
    end
    else if CompareText(Copy(Argument, 1, 12), '/MERGETASKS=') = 0 then
      TaskNames := Copy(Argument, 13, Length(Argument))
    else
      Continue;
    AutostartChoice.Checked := TaskSetting(TaskNames, 'autostart', AutostartChoice.Checked);
    DesktopIconChoice.Checked := TaskSetting(TaskNames, 'desktopicon', DesktopIconChoice.Checked);
  end;
end;

procedure InitializeWizard;
var
  Preview: TBitmapImage;
  Divider: TPanel;
begin
  if WizardSilent then
    Exit;

  HeaderExtra := ScaleY(86) - WizardForm.MainPanel.Height;
  BrandPanel := TPanel.Create(WizardForm);
  BrandPanel.Parent := WizardForm.MainPanel;
  BrandPanel.SetBounds(0, 0, WizardForm.MainPanel.ClientWidth, ScaleY(86));
  BrandPanel.BevelOuter := bvNone;
  BrandPanel.ParentBackground := False;
  BrandPanel.StyleElements := BrandPanel.StyleElements - [seClient];
  BrandPanel.Color := StrToColor('#142031');
  BrandPanel.Visible := False;

  ExtractTemporaryFile('desktop-preview.png');
  Preview := TBitmapImage.Create(WizardForm);
  Preview.Parent := BrandPanel;
  Preview.SetBounds(BrandPanel.Width - ScaleX(208), 0, ScaleX(208), BrandPanel.Height);
  Preview.Stretch := True;
  Preview.PngImage.LoadFromFile(ExpandConstant('{tmp}\desktop-preview.png'));

  AddLabel(BrandPanel, 'cleap', 22, 13, 24, StrToColor('#FAFBFC'), True);
  AddLabel(BrandPanel, '简洁的 Windows 桌面管理', 24, 53, 10,
    StrToColor('#B8CDE2'), False);

  WizardForm.SelectDirBitmapImage.Visible := False;
  WizardForm.SelectDirLabel.Visible := False;
  WizardForm.SelectDirBrowseLabel.Visible := False;
  WizardForm.DiskSpaceLabel.Visible := False;
  AddLabel(WizardForm.SelectDirPage, '安装位置', 0, 0, 11, clWindowText, True);
  WizardForm.DirBrowseButton.Top := ScaleY(25);
  WizardForm.DirEdit.Top := WizardForm.DirBrowseButton.Top +
    (WizardForm.DirBrowseButton.Height - WizardForm.DirEdit.Height) div 2;

  Divider := TPanel.Create(WizardForm);
  Divider.Parent := WizardForm.SelectDirPage;
  Divider.SetBounds(0, ScaleY(64), WizardForm.SelectDirPage.ClientWidth, 1);
  Divider.BevelOuter := bvNone;
  Divider.ParentBackground := False;
  Divider.StyleElements := Divider.StyleElements - [seClient];
  Divider.Color := StrToColor('#E0E7EE');

  AddLabel(WizardForm.SelectDirPage, '启动选项', 0, 79, 11, clWindowText, True);
  AutostartChoice := AddChoice(CustomMessage('AutostartTask'), 101);
  DesktopIconChoice := AddChoice(CustomMessage('DesktopIconTask'), 125);
  LoadTaskChoices;
end;

function TaskSelection(Name: String; Checked: Boolean): String;
begin
  Result := Name;
  if not Checked then
    Result := '!' + Name;
end;

function ShouldSkipPage(PageID: Integer): Boolean;
begin
  Result := PageID = wpSelectTasks;
  if Result and (BrandPanel <> nil) and (WizardForm.TasksList.Items.Count > 0) then
    WizardSelectTasks(TaskSelection('autostart', AutostartChoice.Checked) + ',' +
      TaskSelection('desktopicon', DesktopIconChoice.Checked));
end;

procedure CurPageChanged(PageID: Integer);
var
  ShowBrand: Boolean;
  Shift: Integer;
begin
  if BrandPanel = nil then
    Exit;

  ShowBrand := PageID = wpSelectDir;
  if ShowBrand <> BrandPanel.Visible then
  begin
    Shift := HeaderExtra;
    if not ShowBrand then
      Shift := -Shift;
    WizardForm.MainPanel.Height := WizardForm.MainPanel.Height + Shift;
    WizardForm.InnerNotebook.SetBounds(WizardForm.InnerNotebook.Left,
      WizardForm.InnerNotebook.Top + Shift, WizardForm.InnerNotebook.Width,
      WizardForm.InnerNotebook.Height - Shift);
    BrandPanel.Visible := ShowBrand;
    WizardForm.PageNameLabel.Visible := not ShowBrand;
    WizardForm.PageDescriptionLabel.Visible := not ShowBrand;
    WizardForm.WizardSmallBitmapImage.Visible := not ShowBrand;
  end;
  if ShowBrand then
  begin
    WizardForm.NextButton.Caption := '安装';
    WizardForm.ActiveControl := WizardForm.NextButton;
  end;
end;

procedure CancelButtonClick(PageID: Integer; var Cancel, Confirm: Boolean);
begin
  if PageID = wpSelectDir then
    Confirm := False;
end;

procedure ConfigureAutostart(Selected: Boolean);
var
  Scheduler, Root, Existing, ExistingTask, Definition, Registration, Principal,
    Settings, Triggers, Trigger, Actions, Action, XmlStream: Variant;
  Domain, Username, Account, TaskName, XmlPath: String;
  Index, ExitCode: Integer;
  Enabled: Boolean;
begin
  Scheduler := CreateOleObject('Schedule.Service');
  Scheduler.Connect;
  Root := Scheduler.GetFolder('\');
  Domain := Scheduler.ConnectedDomain;
  Username := Scheduler.ConnectedUser;
  Account := Domain + '\' + Username;
  TaskName := 'cleap (' + Username + '@' + Domain + ')';

  Enabled := True;
  Existing := Root.GetTasks(TaskEnumerateHidden);
  for Index := 1 to Existing.Count do
  begin
    ExistingTask := Existing.Item(Index);
    if CompareText(ExistingTask.Name, TaskName) = 0 then
    begin
      if not Selected then
      begin
        Root.DeleteTask(TaskName, 0);
        Log('Removed login task ' + TaskName);
        Exit;
      end;
      Enabled := ExistingTask.Enabled;
      Break;
    end;
  end;

  if not Selected then
    Exit;

  Log('Defining the cleap login task');
  Definition := Scheduler.NewTask(0);
  Registration := Definition.RegistrationInfo;
  Registration.Description := 'Start cleap at Windows sign-in.';
  Principal := Definition.Principal;
  Principal.UserId := Account;
  Principal.LogonType := TaskLogonInteractiveToken;
  Settings := Definition.Settings;
  Settings.Enabled := Enabled;
  Settings.ExecutionTimeLimit := 'PT0S';
  Settings.DisallowStartIfOnBatteries := False;
  Settings.StopIfGoingOnBatteries := False;

  Triggers := Definition.Triggers;
  Trigger := Triggers.Create(TaskTriggerLogon);
  Trigger.UserId := Account;
  Actions := Definition.Actions;
  Action := Actions.Create(TaskActionExec);
  Action.Path := ExpandConstant('{app}\cleap.exe');
  Action.Arguments := '--logon';
  Action.WorkingDirectory := ExpandConstant('{app}');

  Log('Submitting the cleap login task to Task Scheduler');
  XmlPath := ExpandConstant('{tmp}\cleap-task.xml');
  XmlStream := CreateOleObject('ADODB.Stream');
  XmlStream.Charset := 'unicode';
  XmlStream.Open;
  XmlStream.WriteText(Definition.XmlText);
  XmlStream.SaveToFile(XmlPath, 2);
  XmlStream.Close;

  if not ExecAndLogOutput(ExpandConstant('{sys}\schtasks.exe'),
    '/Create /TN "' + TaskName + '" /XML "' + XmlPath + '" /F',
    '', SW_HIDE, ewWaitUntilTerminated, ExitCode, nil) then
    RaiseException('Could not run Task Scheduler (error ' + IntToStr(ExitCode) + ').');
  if ExitCode <> 0 then
    RaiseException('Task Scheduler returned exit code ' + IntToStr(ExitCode) + '.');
  Log('Registered login task ' + TaskName);
end;

procedure RemoveLegacyShortcut;
var
  ShortcutPath, TargetName: String;
  Shell, Shortcut: Variant;
begin
  ShortcutPath := ExpandConstant('{userstartup}\桌面收纳.lnk');
  if not FileExists(ShortcutPath) then
    Exit;

  Shell := CreateOleObject('WScript.Shell');
  Shortcut := Shell.CreateShortcut(ShortcutPath);
  TargetName := ExtractFileName(Shortcut.TargetPath);
  if (CompareText(TargetName, 'desktop-organizer.exe') = 0) or
     (CompareText(TargetName, 'cleap.exe') = 0) then
    if not DeleteFile(ShortcutPath) then
      RaiseException('Could not remove the previous cleap startup shortcut.');
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    try
      ConfigureAutostart(WizardIsTaskSelected('autostart'));
      RemoveLegacyShortcut;
    except
      Log(GetExceptionMessage);
      SuppressibleMsgBox('未能更新 cleap 的登录自启设置。' + #13#10 +
        GetExceptionMessage, mbError, MB_OK, IDOK);
    end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    try
      ConfigureAutostart(False);
    except
      Log(GetExceptionMessage);
      SuppressibleMsgBox('未能删除 cleap 的登录任务。' + #13#10 +
        GetExceptionMessage, mbError, MB_OK, IDOK);
    end;
end;
