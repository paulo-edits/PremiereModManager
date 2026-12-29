; Inno Setup 6 installer script for PremiereModManager (PremiereMods)
; Generates a real per-user Windows installer (no admin prompt required).

#define MyAppName "PremiereMods"
#define MyAppVersion "1.0.0"
#define MyAppPublisher "paulo-edits"
#define MyAppExeName "pmm.exe"

[Setup]
AppId={{8E3C6B42-4F51-4B2C-9A7D-2C51B8E6D419}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
AllowNoIcons=yes
PrivilegesRequired=lowest
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=PremiereMods-Setup-{#MyAppVersion}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
DisableProgramGroupPage=yes
CloseApplications=yes
UninstallDisplayIcon={app}\{#MyAppExeName}

[Languages]
Name: "portuguese"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "startup"; Description: "Iniciar automaticamente com o Windows (auto-attach silencioso)"; GroupDescription: "Inicialização:"

[Files]
Source: "..\target\release\pmm.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\pmm_runtime.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\pmm_config.ini"; DestDir: "{app}"; Flags: onlyifdoesntexist
Source: "..\target\release\mods\*"; DestDir: "{app}\mods"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "..\target\release\sdk\*"; DestDir: "{app}\sdk"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "PremiereModManager"; ValueData: """{app}\{#MyAppExeName}"" --watch"; Flags: uninsdeletevalue; Tasks: startup

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent
