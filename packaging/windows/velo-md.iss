; Velo-MD Windows x64 Native Installer (Inno Setup 6)
; Compiles cleanly on GitHub Actions `windows-latest` via ISCC.exe

#ifndef AppVersion
  #define AppVersion "1.1.2"
#endif
#ifndef SourceExe
  #define SourceExe "..\..\target\release\velo-md.exe"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist-windows"
#endif

[Setup]
AppId={{8F5E7F8A-4D2B-4E13-9C4E-6E3F0A82C9B1}
AppName=Velo-MD
AppVersion={#AppVersion}
AppVerName=Velo-MD {#AppVersion}
AppPublisher=yijinglab
AppPublisherURL=https://github.com/yijinglab/velo-md
AppSupportURL=https://github.com/yijinglab/velo-md/issues
AppUpdatesURL=https://github.com/yijinglab/velo-md/releases
DefaultDirName={autopf}\Velo-MD
DefaultGroupName=Velo-MD
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
DisableProgramGroupPage=yes
OutputDir={#OutputDir}
OutputBaseFilename=Velo-MD-Setup-x64
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ChangesAssociations=yes
UninstallDisplayIcon={app}\velo-md.exe
VersionInfoVersion={#AppVersion}.0
VersionInfoCompany=yijinglab
VersionInfoDescription=Velo-MD High-Performance Rust Markdown Studio

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a Desktop shortcut / 创建桌面快捷方式"; GroupDescription: "Additional shortcuts:"
Name: "associate_md"; Description: "Associate .md / .markdown files with Velo-MD / 关联 .md 文档"; GroupDescription: "File associations:"

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; DestName: "velo-md.exe"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Velo-MD"; Filename: "{app}\velo-md.exe"; IconFilename: "{app}\velo-md.exe"
Name: "{autodesktop}\Velo-MD"; Filename: "{app}\velo-md.exe"; IconFilename: "{app}\velo-md.exe"; Tasks: desktopicon

[Registry]
; Register .md / .markdown / .mdown / .mkd ProgID under HKA (works for both per-user and admin installs)
Root: HKA; Subkey: "Software\Classes\.md\OpenWithProgids"; ValueType: string; ValueName: "VeloMD.MarkdownFile"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_md
Root: HKA; Subkey: "Software\Classes\.markdown\OpenWithProgids"; ValueType: string; ValueName: "VeloMD.MarkdownFile"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_md
Root: HKA; Subkey: "Software\Classes\.mdown\OpenWithProgids"; ValueType: string; ValueName: "VeloMD.MarkdownFile"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_md
Root: HKA; Subkey: "Software\Classes\.mkd\OpenWithProgids"; ValueType: string; ValueName: "VeloMD.MarkdownFile"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_md
Root: HKA; Subkey: "Software\Classes\VeloMD.MarkdownFile"; ValueType: string; ValueName: ""; ValueData: "Markdown Document"; Flags: uninsdeletekey; Tasks: associate_md
Root: HKA; Subkey: "Software\Classes\VeloMD.MarkdownFile\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\velo-md.exe,0"; Tasks: associate_md
Root: HKA; Subkey: "Software\Classes\VeloMD.MarkdownFile\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\velo-md.exe"" ""%1"""; Tasks: associate_md

[Run]
Filename: "{app}\velo-md.exe"; Description: "Launch Velo-MD / 立即启动 Velo-MD"; Flags: nowait postinstall skipifsilent
