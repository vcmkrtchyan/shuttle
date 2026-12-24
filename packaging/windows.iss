; Installs for the current user, so no administrator rights are needed.
#ifndef Version
  #define Version "0.0.0"
#endif

[Setup]
AppId={{6E0C7B0B-3C0E-4C52-9A53-2F6F0E3B7D41}
AppName=Shuttle
AppVersion={#Version}
AppPublisher=vcmkrtchyan
AppPublisherURL=https://github.com/vcmkrtchyan/shuttle
DefaultDirName={autopf}\Shuttle
PrivilegesRequired=lowest
DisableProgramGroupPage=yes
DisableDirPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
SetupIconFile=..\assets\logo\app.ico
UninstallDisplayIcon={app}\shuttle.exe
OutputDir=..\dist
OutputBaseFilename=Shuttle-{#Version}-windows-x64-setup
WizardStyle=modern
Compression=lzma2
SolidCompression=yes

[Tasks]
Name: desktopicon; Description: "{cm:CreateDesktopIcon}"

[Files]
Source: "..\target\release\shuttle.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Shuttle"; Filename: "{app}\shuttle.exe"
Name: "{autodesktop}\Shuttle"; Filename: "{app}\shuttle.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\shuttle.exe"; Description: "{cm:LaunchProgram,Shuttle}"; Flags: nowait postinstall skipifsilent
