; AWC Desktop — Inno Setup 6 Windows Installer
; Bundles awc-gui.exe, awc.ico, awc_mf_vcam.dll, install-vcam.ps1, README.md, and LICENSE.
; Compiles on GitHub Actions windows-latest via:
;   ISCC.exe /DAppVersion=0.1.0 desktop\installer\awc-setup.iss

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif

#ifndef DistDir
  #define DistDir "..\..\dist\awc-windows-x64"
#endif

#define AppName "AWC Desktop"
#define AppPublisher "Android-cam"
#define AppURL "https://github.com/criticalstrike18/Android-cam"
#define AppExeName "awc-gui.exe"

[Setup]
AppId={{8D6B2A41-4C9E-4F2A-9B3C-1E7D5A0F3B89}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} v{#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
AppUpdatesURL={#AppURL}/releases
DefaultDirName={autopf}\AWC
DefaultGroupName={#AppName}
AllowNoIcons=yes
LicenseFile=..\..\LICENSE
OutputDir=..\..\dist
OutputBaseFilename=AWC-Setup-v{#AppVersion}-windows-x64
SetupIconFile=..\assets\awc.ico
UninstallDisplayIcon={app}\{#AppExeName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
CloseApplications=yes
DisableProgramGroupPage=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "registervcam"; Description: "Register universal 'AWC Camera' (Windows 11 Media Foundation — recommended)"; GroupDescription: "Virtual Camera:"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#DistDir}\awc-gui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#DistDir}\awc.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#DistDir}\awc_mf_vcam.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#DistDir}\install-vcam.ps1"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#DistDir}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#DistDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"; IconFilename: "{app}\awc.ico"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; IconFilename: "{app}\awc.ico"; Tasks: desktopicon

[Run]
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -File ""{app}\install-vcam.ps1"""; StatusMsg: "Registering AWC Camera virtual webcam..."; Flags: runhidden waituntilterminated; Tasks: registervcam
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -File ""{app}\install-vcam.ps1"" -Uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "UnregisterAWCCamera"

[UninstallDelete]
Type: filesandordirs; Name: "{app}\vcam"
