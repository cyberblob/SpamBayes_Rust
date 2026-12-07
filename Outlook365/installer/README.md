# SpamBayes Outlook Add-in Installer

## Prerequisites

- MSYS2 with GTK4 installed: `pacman -S mingw-w64-ucrt-x86_64-gtk4`
- Rust toolchain with the `x86_64-pc-windows-msvc` and `i686-pc-windows-msvc` targets
- Outlook 2016 or later, 32-bit or 64-bit (Microsoft 365, 2019, 2021)
- Inno Setup 6 (only for the distributable installer)

## Quick Build + Install

```cmd
cd Outlook365

REM Build both DLLs, Manager, Clues and migrate tool; deploy to
REM C:\Program Files\SpamBayes; bundle GTK4 if missing; build the installer.
REM Run as administrator for the deploy step.
build_all.bat

REM Or install an already built tree by hand (right-click -> Run as administrator)
installer\install.bat
```

## Build Options

```cmd
build_all.bat              # build, deploy, bundle GTK4, build installer
build_all.bat --no-deploy  # build and build the installer; skip the deploy step
```

`build_all.bat` always builds the 64-bit DLL, the 32-bit DLL, and the 64-bit GUI tools. The Manager and Clues viewer are 64-bit only and shared by both DLLs, so no 32-bit GTK4 is needed. If `gtk4-bundle\x64\libgtk-4-1.dll` is missing, it runs `scripts\bundle_gtk4.ps1 -X64Only` first. If Inno Setup is not at `C:\Program Files (x86)\Inno Setup 6\ISCC.exe`, the installer step is skipped.

## Quick Uninstall

Right-click `uninstall.bat` → **Run as administrator** (also available at `C:\Program Files\SpamBayes\uninstall.bat`)

## InnoSetup Installer (for distribution)

For a proper Windows Setup wizard with Add/Remove Programs integration:

1. Install [Inno Setup 6](https://jrsoftware.org/isinfo.php)
2. Run `build_all.bat`, which builds everything, bundles GTK4 and compiles the installer. To compile by hand after building:
   ```
   "C:\Program Files (x86)\Inno Setup 6\ISCC.exe" installer\spambayes_outlook.iss
   ```
3. Output: `installer\output\SpamBayes_Outlook_Setup_0.3.0a13.exe`

The version lives in the workspace `Cargo.toml`, the `.iss` (`MyAppVersion` and `MyAppSemVer`) and `installer\version_manifest.json`. `scripts\bump_version.ps1` updates them together.

### What the InnoSetup installer does

- Shows the AGPL-3.0 license page
- Blocks until Outlook is closed. It checks the Outlook mutex and the `OUTLOOK.EXE` process at startup and again just before copying files
- Detects Outlook bitness from the Office `Bitness` registry value, falling back to the Click-to-Run `Platform` value. If neither is found, it installs and registers both DLLs
- Installs `spambayes_addin.dll` (64-bit) and/or `spambayes_addin_x86.dll` (32-bit, registered in the WOW64 view) to `C:\Program Files\SpamBayes\`. A DLL that is still locked is replaced on reboot
- Installs the 64-bit Manager, Clues viewer and `spambayes_migrate.exe`, the bundled GTK4 runtime, and the toolbar button images
- Writes `install_target_version` to `%LOCALAPPDATA%\SpamBayes\default.ini`, so the add-in can report an update that did not load
- Creates Start Menu shortcuts and an Add/Remove Programs entry
- Offers to move from Python SpamBayes (see below)
- Uninstall unregisters both DLLs and removes the install directory

## Moving from the Python SpamBayes add-in

If the installer finds Python SpamBayes data (`%APPDATA%\SpamBayes` or `C:\spambayes`)
or a registered Python COM add-in, it shows a **Move from Python SpamBayes** page.
When ticked, `spambayes_migrate.exe` runs after the files are installed and:

- copies the Python settings (`Outlook.ini` etc.) to `%LOCALAPPDATA%\SpamBayes\default.ini`
- converts the Python classifier (`default_bayes_database.db.dir/.dat` or `.pck`) to `spambayes.db`
- unregisters the Python add-in (CLSID `{3556EDEE-FC91-4cf2-A0E4-7489747BAB10}`), HKLM and HKCU, both registry views
- saves everything it replaces or removes under `%LOCALAPPDATA%\SpamBayes\migration_backup\<id>\`

The Python files are never changed. Per-message history is not imported.
The tick box is off by default when Rust training data already exists.

Undo with the Start-menu shortcut **Roll back to Python SpamBayes**, or from a prompt:

```cmd
spambayes_migrate detect              REM show what would be migrated
spambayes_migrate migrate --dry-run   REM preview
spambayes_migrate migrate [--source DIR]...
spambayes_migrate list                REM recorded migrations
spambayes_migrate rollback [--backup migration-<id>]
```

Rollback restores the previous Rust files, re-imports the Python registry keys
(asking for elevation when HKLM keys are involved) and points `SpamBayes.OutlookAddin`
back at the Python CLSID. Re-run the installer to switch to the Rust add-in again.

## Manual Registration

If you prefer to register/unregister the DLL manually:

```cmd
REM 64-bit Outlook (as admin): register, then unregister
regsvr32 "path\to\spambayes_addin.dll"
regsvr32 /u "path\to\spambayes_addin.dll"

REM 32-bit Outlook (as admin): register, then unregister
C:\Windows\SysWOW64\regsvr32.exe "path\to\spambayes_addin_x86.dll"
C:\Windows\SysWOW64\regsvr32.exe /u "path\to\spambayes_addin_x86.dll"
```

## Registry Entries Created

The add-in creates these registry entries when registered:

| Key | Purpose |
|-----|---------|
| `HKCR\CLSID\{A3B9E8D1-4F2C-4A6E-B8D7-1234567890AB}` | COM class registration |
| `HKCR\CLSID\{...}\InprocServer32` | DLL path + threading model |
| `HKCR\CLSID\{...}\ProgID` | SpamBayes.OutlookAddin |
| `HKCU\Software\Microsoft\Office\Outlook\Addins\SpamBayes.OutlookAddin` | Outlook add-in discovery |

## Troubleshooting

**Build fails because the i686 target is missing**
- Fix: `rustup target add i686-pc-windows-msvc`. Only the DLL is built for 32-bit, so no 32-bit GTK4 is needed

**Installer says Outlook is running**
- Close Outlook, check Task Manager for a lingering `OUTLOOK.EXE`, then click Retry. Installing over a loaded DLL would leave the old version in place

**GTK4 DLLs not found at runtime**
- Run `scripts\bundle_gtk4.ps1 -X64Only` to copy GTK4 DLLs into `gtk4-bundle\x64`
- The installer copies these alongside the add-in DLL

**Outlook doesn't show the add-in after install**
- Restart Outlook completely (check Task Manager for lingering processes)
- Verify COM registration: check for `SpamBayes.OutlookAddin` in registry (WOW64 view for 32-bit Outlook)
- Confirm the registered DLL matches Outlook's bitness (`spambayes_addin_x86.dll` for 32-bit Outlook)
- Check Outlook's disabled add-ins list: File → Options → Add-ins → Manage COM Add-ins
