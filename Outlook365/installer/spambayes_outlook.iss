; SpamBayes Outlook Add-in Installer
; InnoSetup 6 script
; Builds a Windows installer that:
;   - Installs the 64-bit and 32-bit DLLs
;   - Detects the installed Outlook bitness and registers only the matching
;     DLL (both are installed/registered if the bitness cannot be detected)
;   - Registers the COM add-in via regsvr32
;   - Provides clean uninstall

#define MyAppName "SpamBayes Outlook Add-in"
#define MyAppVersion "0.3.0a15"
; Canonical SemVer string that matches the DLL's compiled-in CARGO_PKG_VERSION
; (env!("SPAMBAYES_VERSION")). Must be kept in sync with the workspace
; Cargo.toml `version` field. Used to stamp install_target_version into the
; user's INI so the add-in can detect a pending update that did not load.
#define MyAppSemVer "0.3.0-alpha.15"
#define MyAppPublisher "SpamBayes Project"
#define MyAppURL "https://github.com/cyberblob/SpamBayes_Rust"
#define MyAppCopyright "Copyright (C) 2026 Douglas Farrell. Licensed under the GNU Affero General Public License v3.0 (AGPL-3.0)."

[Setup]
AppId={{E7F3A2B1-9C4D-4E8F-A1B2-567890ABCDEF}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppCopyright={#MyAppCopyright}
; Show the AGPL-3.0 license agreement page during setup. Path is relative to
; this .iss file: installer/ -> Outlook365/ -> workspace root.
LicenseFile=..\..\LICENSE
DefaultDirName={autopf}\SpamBayes
DefaultGroupName={#MyAppName}
OutputDir=..\installer\output
OutputBaseFilename=SpamBayes_Outlook_Setup_{#MyAppVersion}
Compression=lzma2
SolidCompression=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
CloseApplications=yes
CloseApplicationsFilter=OUTLOOK.EXE
UninstallDisplayIcon={app}\spambayes.ico
SetupIconFile=..\assets\spambayes.ico
WizardStyle=modern
SetupLogging=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Files]
; 64-bit DLL
; restartreplace + uninsrestartdelete: if Outlook still has the DLL loaded
; (file locked), schedule the replacement on next reboot instead of silently
; leaving the old DLL in place — otherwise the add-in keeps reporting the old
; version after a manual install.
Source: "..\target\x86_64-pc-windows-msvc\release\spambayes_addin.dll"; \
    DestDir: "{app}"; DestName: "spambayes_addin.dll"; \
    Flags: ignoreversion regserver 64bit restartreplace uninsrestartdelete; Check: InstallX64Addin
; 32-bit DLL (for 32-bit Outlook). Registered in the WOW64 registry view.
; Placed beside the 64-bit DLL so it finds the shared 64-bit Manager/Clues exes.
Source: "..\target\i686-pc-windows-msvc\release\spambayes_addin.dll"; \
    DestDir: "{app}"; DestName: "spambayes_addin_x86.dll"; \
    Flags: ignoreversion regserver 32bit restartreplace uninsrestartdelete; Check: InstallX86Addin
; 64-bit Manager GUI (shared by both DLLs)
Source: "..\target\x86_64-pc-windows-msvc\release\spambayes_manager.exe"; \
    DestDir: "{app}"; DestName: "spambayes_manager.exe"; \
    Flags: ignoreversion
; 64-bit Clues Viewer
Source: "..\target\x86_64-pc-windows-msvc\release\spambayes_clues.exe"; \
    DestDir: "{app}"; DestName: "spambayes_clues.exe"; \
    Flags: ignoreversion
; Python -> Rust migration / rollback tool (console)
Source: "..\target\x86_64-pc-windows-msvc\release\spambayes_migrate.exe"; \
    DestDir: "{app}"; DestName: "spambayes_migrate.exe"; \
    Flags: ignoreversion
; GTK4 bundle (flat — DLLs next to the add-in DLL for load-time linking)
Source: "..\gtk4-bundle\x64\*.dll"; \
    DestDir: "{app}"; \
    Flags: ignoreversion
; GTK4 data files (schemas, pixbuf loaders)
Source: "..\gtk4-bundle\x64\share\*"; \
    DestDir: "{app}\share"; \
    Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist
Source: "..\gtk4-bundle\x64\lib\*"; \
    DestDir: "{app}\lib"; \
    Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist
; Application icons: .ico for shortcuts/uninstaller, hicolor theme for GTK4 windows
Source: "..\assets\spambayes.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\assets\icons\hicolor\*"; DestDir: "{app}\share\icons\hicolor"; Flags: ignoreversion recursesubdirs createallsubdirs
; Legacy CommandBar toolbar button images (toolbar.rs still loads these BMPs)
Source: "..\..\Outlook2000\images\delete_as_spam.bmp"; DestDir: "{app}\images"; Flags: ignoreversion
Source: "..\..\Outlook2000\images\recover_ham.bmp"; DestDir: "{app}\images"; Flags: ignoreversion
; Ribbon button images (alpha PNGs at 32/48/64 px, chosen by system DPI)
Source: "..\assets\ribbon\*.png"; DestDir: "{app}\images"; Flags: ignoreversion

[Icons]
Name: "{group}\SpamBayes Manager"; Filename: "{app}\spambayes_manager.exe"; IconFilename: "{app}\spambayes.ico"
Name: "{group}\Roll back to Python SpamBayes"; Filename: "{app}\spambayes_migrate.exe"; \
    Parameters: "rollback --pause"; Check: ShowRollbackShortcut
Name: "{group}\Uninstall SpamBayes"; Filename: "{uninstallexe}"

[INI]
; Stamp the version this installer is placing on disk into the user's profile
; INI. On next Outlook startup the add-in compares this against the version
; actually running (CURRENT_VERSION). If they differ, the new DLL did not load
; (e.g. it was locked by a running Outlook) and the add-in reports that a
; restart/reboot is needed to finish the update.
;
; Note: {localappdata} resolves to the *installing* user's profile. For a
; per-machine (admin) install used by a different user, that user's add-in will
; simply re-stamp installed_version on its own first startup, which still keeps
; the mirror correct — it just won't have the target-version pending check.
Filename: "{localappdata}\SpamBayes\default.ini"; Section: "Update"; \
    Key: "install_target_version"; String: "{#MyAppSemVer}"; \
    Flags: uninsdeleteentry

[Code]
// --- Outlook bitness detection --------------------------------------------
//
// 32-bit Outlook only loads the 32-bit DLL (WOW64 registry view); 64-bit
// Outlook only loads the 64-bit DLL. We read the "Bitness" value Office
// writes under HKLM\SOFTWARE\Microsoft\Office\<ver>\Outlook (in whichever
// registry view it lives) and fall back to the Click-to-Run "Platform"
// value. If nothing is found we install and register BOTH DLLs, which is
// harmless: each Outlook only loads the one matching its own registry view.
var
  OutlookBitnessChecked: Boolean;
  OutlookHas32: Boolean;
  OutlookHas64: Boolean;

procedure NoteBitness(Value: String);
begin
  Value := Lowercase(Value);
  if Value = 'x86' then
    OutlookHas32 := True
  else if Value = 'x64' then
    OutlookHas64 := True;
end;

procedure DetectOutlookBitness();
var
  Versions: array[0..2] of String;
  I: Integer;
  Val: String;
begin
  if OutlookBitnessChecked then
    Exit;
  OutlookBitnessChecked := True;
  Versions[0] := '16.0';
  Versions[1] := '15.0';
  Versions[2] := '14.0';
  for I := 0 to 2 do
  begin
    if RegQueryStringValue(HKLM64, 'SOFTWARE\Microsoft\Office\' + Versions[I] +
      '\Outlook', 'Bitness', Val) then
      NoteBitness(Val);
    if RegQueryStringValue(HKLM32, 'SOFTWARE\Microsoft\Office\' + Versions[I] +
      '\Outlook', 'Bitness', Val) then
      NoteBitness(Val);
  end;
  if not (OutlookHas32 or OutlookHas64) then
  begin
    if RegQueryStringValue(HKLM64,
      'SOFTWARE\Microsoft\Office\ClickToRun\Configuration', 'Platform', Val) then
      NoteBitness(Val);
  end;
  Log('Outlook bitness detection: 32-bit=' + IntToStr(Ord(OutlookHas32)) +
    ' 64-bit=' + IntToStr(Ord(OutlookHas64)));
end;

function InstallX64Addin(): Boolean;
begin
  DetectOutlookBitness();
  Result := OutlookHas64 or not OutlookHas32;
end;

function InstallX86Addin(): Boolean;
begin
  DetectOutlookBitness();
  Result := OutlookHas32 or not OutlookHas64;
end;
// --- Outlook running-state detection -------------------------------------
//
// The add-in DLL is memory-mapped by OUTLOOK.EXE while it is running, so
// Windows refuses to overwrite it. If we let the install proceed with Outlook
// open, the new DLL is NOT copied and the add-in keeps loading (and reporting)
// the OLD version.
//
// We detect "Outlook is running" using TWO independent signals:
//
//   1. CheckForMutexes('_Outlook_Mutex_') — fast, but only reflects the main
//      Outlook session. Outlook frequently lingers as a background OUTLOOK.EXE
//      process (shutdown, MAPI/sync, "still running" tray state) AFTER the
//      mutex is released, while the process still holds the DLL file lock.
//
//   2. A process-table check for OUTLOOK.EXE via `tasklist`. This closes the
//      gap above: it proves the process is actually gone, not just the window.
//
// Only when BOTH signals are clear do we allow files to be replaced.

// Returns True if an OUTLOOK.EXE process is currently present in the process
// table. Shells out to tasklist with a CSV image-name filter and inspects the
// output file. Any failure to run/read tasklist is treated as "not detected"
// so a broken tasklist never hard-blocks the install (the mutex check and
// restartreplace flag remain as backstops).
function IsOutlookProcessRunning(): Boolean;
var
  ResultCode: Integer;
  TmpFile: String;
  Output: AnsiString;
  Cmd: String;
begin
  Result := False;
  TmpFile := ExpandConstant('{tmp}\sb_outlook_tasklist.txt');
  // /FI "IMAGENAME eq OUTLOOK.EXE" + /NH keeps the output to matching rows
  // only; /FO CSV makes the row easy to scan. Redirect through cmd so we can
  // capture stdout to a file (Exec cannot capture output directly).
  Cmd := '/C tasklist /FI "IMAGENAME eq OUTLOOK.EXE" /NH /FO CSV > "' +
    TmpFile + '"';
  if Exec(ExpandConstant('{cmd}'), Cmd, '', SW_HIDE, ewWaitUntilTerminated,
    ResultCode) then
  begin
    if LoadStringFromFile(TmpFile, Output) then
    begin
      // When no process matches, tasklist prints an INFO line instead of a
      // CSV row (e.g. "INFO: No tasks are running which match..."). So the
      // presence of the image name in a quoted CSV field is our signal.
      if Pos('"OUTLOOK.EXE"', Uppercase(String(Output))) > 0 then
        Result := True;
    end;
  end;
  // Best-effort cleanup of the temp capture file.
  DeleteFile(TmpFile);
end;

// True if EITHER signal indicates Outlook is still up.
function IsOutlookRunning(): Boolean;
begin
  Result := CheckForMutexes('_Outlook_Mutex_') or IsOutlookProcessRunning();
end;

// Check if Outlook is running before install, and block until it is actually
// gone from the process table (not just the mutex). CloseApplications=yes will
// also attempt to close it automatically, and restartreplace handles the edge
// case where a handle lingers past our checks.
function InitializeSetup(): Boolean;
begin
  Result := True;
  if not IsOutlookRunning() then
    Exit;

  // Retry loop: prompt, let the user close Outlook, then RE-VERIFY both the
  // mutex and the live process before proceeding. We never fall through with
  // Outlook still detected.
  while IsOutlookRunning() do
  begin
    if MsgBox('Microsoft Outlook is currently running.' + #13#10 +
      'SpamBayes cannot update its add-in while Outlook has it open, and ' +
      'the update will not take effect until Outlook is closed.' + #13#10#13#10 +
      'Please close Outlook completely (check the system tray and Task ' +
      'Manager for OUTLOOK.EXE), then click Retry.' + #13#10 +
      'Click Cancel to abort the installation.',
      mbError, MB_RETRYCANCEL) = IDCANCEL then
    begin
      Result := False;
      Exit;
    end;
    // Loop condition re-evaluates IsOutlookRunning(): if the process is still
    // present we prompt again; once it is truly gone we fall out and proceed.
  end;
end;

// Final gate immediately before the [Files] step. InitializeSetup runs early
// (before the wizard pages), so the user could reopen Outlook while clicking
// through the wizard. PrepareToInstall fires just before any file is written,
// giving us a last-moment re-verification that OUTLOOK.EXE is gone. Returning
// a non-empty string aborts the install with that message, so we never replace
// the locked DLL and silently leave the old version in place.
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if IsOutlookRunning() then
    Result :=
      'Microsoft Outlook started running again before installation could ' +
      'complete.' + #13#10 +
      'Close Outlook completely (check the system tray and Task Manager for ' +
      'OUTLOOK.EXE), then run the installer again.';
end;

// --- Migration from the Python SpamBayes add-in --------------------------
//
// The Python add-in keeps its settings (<profile>.ini) and classifier
// (default_bayes_database.*) in %APPDATA%\SpamBayes, or in its install folder
// (C:\spambayes) when that lookup failed. If either is found, or the Python
// COM add-in is still registered, a wizard page offers to run
// spambayes_migrate.exe after the files are installed. The tool copies the data
// into %LOCALAPPDATA%\SpamBayes, unregisters the Python add-in, and saves a
// backup so "Roll back to Python SpamBayes" can undo it.
const
  PyClsidKey = 'CLSID\{3556EDEE-FC91-4cf2-A0E4-7489747BAB10}';

var
  MigratePage: TInputOptionWizardPage;
  PythonFound: Boolean;
  MigrationDone: Boolean;

function DirHasPythonData(Dir: String): Boolean;
begin
  Result := FileExists(Dir + '\default_bayes_database.db.dir') or
            FileExists(Dir + '\default_bayes_database.db') or
            FileExists(Dir + '\default_bayes_database.pck') or
            FileExists(Dir + '\Outlook.ini');
end;

function PythonAddinRegistered(): Boolean;
begin
  Result := RegKeyExists(HKLM64, 'SOFTWARE\Classes\' + PyClsidKey) or
            RegKeyExists(HKLM32, 'SOFTWARE\Classes\' + PyClsidKey) or
            RegKeyExists(HKCU64, 'SOFTWARE\Classes\' + PyClsidKey) or
            RegKeyExists(HKCU32, 'SOFTWARE\Classes\' + PyClsidKey);
end;

// [Icons] are created before ssPostInstall, so this is decided from the
// wizard choice (or an earlier migration's backup), not from the run itself.
function ShowRollbackShortcut(): Boolean;
begin
  Result := DirExists(ExpandConstant('{localappdata}\SpamBayes\migration_backup'));
  if PythonFound and (MigratePage <> nil) then
    Result := Result or MigratePage.Values[0];
end;

procedure InitializeWizard();
var
  RustDataExists: Boolean;
  Note: String;
begin
  PythonFound := DirHasPythonData(ExpandConstant('{userappdata}\SpamBayes')) or
                 DirHasPythonData('C:\spambayes') or
                 PythonAddinRegistered();
  Log('Python SpamBayes detected: ' + IntToStr(Ord(PythonFound)));
  if not PythonFound then
    Exit;

  RustDataExists := FileExists(ExpandConstant('{localappdata}\SpamBayes\spambayes.db'));
  Note := 'Settings and training data are copied; the Python files are not changed. ' +
    'The Python COM add-in is unregistered so only one SpamBayes filters your mail. ' +
    'A backup is kept, and "Roll back to Python SpamBayes" in the Start menu undoes this.';
  if RustDataExists then
    Note := Note + #13#10#13#10 +
      'You already have Rust SpamBayes settings and training data. Migrating replaces them ' +
      '(they are backed up first).';

  MigratePage := CreateInputOptionPage(wpSelectTasks,
    'Move from Python SpamBayes',
    'An existing Python SpamBayes add-in was found.',
    Note, False, False);
  MigratePage.Add('Import Python SpamBayes settings and training data, and unregister the Python add-in');
  // Don't overwrite existing Rust training by default.
  MigratePage.Values[0] := not RustDataExists;
end;

function MigrationSources(): String;
begin
  Result := '--source "' + ExpandConstant('{userappdata}\SpamBayes') + '"';
  if DirExists('C:\spambayes') then
    Result := Result + ' --source "C:\spambayes"';
end;

procedure RunMigration();
var
  ResultCode: Integer;
  Params: String;
begin
  Params := 'migrate ' + MigrationSources() +
    ' --data-dir "' + ExpandConstant('{localappdata}\SpamBayes') + '"';
  Log('Running spambayes_migrate ' + Params);
  WizardForm.StatusLabel.Caption := 'Moving settings from Python SpamBayes...';
  if not Exec(ExpandConstant('{app}\spambayes_migrate.exe'), Params, '',
              SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    ResultCode := -1;
  Log('spambayes_migrate exit code: ' + IntToStr(ResultCode));
  case ResultCode of
    0: MigrationDone := True;
    1: Log('Nothing to migrate.');
  else
    begin
      MigrationDone := True;
      SuppressibleMsgBox(
        'Moving from Python SpamBayes did not fully complete (code ' + IntToStr(ResultCode) + ').' + #13#10 +
        'Anything that was changed was backed up. See the setup log for details, or run' + #13#10 +
        '"' + ExpandConstant('{app}\spambayes_migrate.exe') + '" detect' + #13#10 +
        'from a command prompt. Use "Roll back to Python SpamBayes" to undo.',
        mbError, MB_OK, IDOK);
    end;
  end;
end;

// One-time change for 0.3.0a14 only: the update check default moved from
// Monthly to Weekly. Switch users who still have Monthly in their profile INI.
// Remove this procedure and its call in the release after a14.
procedure SwitchUpdateCheckToWeekly();
var
  IniPath: String;
begin
  IniPath := ExpandConstant('{localappdata}\SpamBayes\default.ini');
  if FileExists(IniPath) and
     (CompareText(Trim(GetIniString('Update', 'check_interval', '', IniPath)), 'Monthly') = 0) then
    SetIniString('Update', 'check_interval', 'Weekly', IniPath);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    SwitchUpdateCheckToWeekly();
  // Migration runs after the Rust DLL is registered, so the shared ProgID
  // already points at the Rust add-in and only the Python CLSID is removed.
  if (CurStep = ssPostInstall) and PythonFound and (MigratePage <> nil) and
     MigratePage.Values[0] then
    RunMigration();
  // No PATH changes needed — the DLL has no GTK4 dependencies.
  // The Manager EXE finds GTK4 DLLs in its own directory.
end;

[UninstallRun]
; Unregister 64-bit DLL
Filename: "{sys}\regsvr32.exe"; Parameters: "/s /u ""{app}\spambayes_addin.dll"""; \
    Flags: 64bit; RunOnceId: "unreg64"
; Unregister 32-bit DLL
Filename: "{syswow64}\regsvr32.exe"; Parameters: "/s /u ""{app}\spambayes_addin_x86.dll"""; \
    Flags: 32bit; RunOnceId: "unreg32"

[UninstallDelete]
Type: filesandordirs; Name: "{app}"
