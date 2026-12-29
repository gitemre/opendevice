; OpenDevice Windows Installer (Inno Setup 6)
; Built automatically by `cargo xtask package-win` or GitHub Actions (`iscc`).

#ifndef AppVersion
  #define AppVersion "0.1.1"
#endif

#ifndef StageDir
  #define StageDir "..\..\target\opendevice-windows"
#endif

#ifndef OutputDir
  #define OutputDir "..\..\target"
#endif

[Setup]
AppId={{8F6E6D2B-4B9E-4D95-9C64-482917305001}
AppName=OpenDevice
AppVersion={#AppVersion}
AppVerName=OpenDevice {#AppVersion}
AppPublisher=OpenDevice
AppPublisherURL=https://github.com/gitemre/opendevice
AppSupportURL=https://github.com/gitemre/opendevice/issues
DefaultDirName={autopf}\OpenDevice
DefaultGroupName=OpenDevice
AllowNoIcons=yes
LicenseFile=..\..\LICENSE
OutputDir={#OutputDir}
OutputBaseFilename=OpenDevice-Setup-x64
SetupIconFile=..\..\assets\icons\OpenDevice.ico
UninstallDisplayIcon={app}\OpenDevice.ico
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#StageDir}\farm.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\device-farm-agent.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\farm-cli.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\scrcpy-server.jar"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#StageDir}\OpenDevice.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\README.md"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#StageDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#StageDir}\OpenMono-OFL.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\OpenDevice"; Filename: "{app}\farm.exe"; IconFilename: "{app}\OpenDevice.ico"
Name: "{group}\Uninstall OpenDevice"; Filename: "{uninstallexe}"
Name: "{autodesktop}\OpenDevice"; Filename: "{app}\farm.exe"; IconFilename: "{app}\OpenDevice.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\farm.exe"; Description: "{cm:LaunchProgram,OpenDevice}"; Flags: nowait postinstall skipifsilent
