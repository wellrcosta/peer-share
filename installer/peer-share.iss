; Windows installer, built in CI with Inno Setup: iscc /DAppVersion=x.y.z installer\peer-share.iss
[Setup]
AppId={{0E3A5D6A-0C4F-47C1-BACE-D4752178EB85}
AppName=PeerShare
AppVersion={#AppVersion}
AppPublisher=wellrcosta
AppPublisherURL=https://github.com/wellrcosta/peer-share
DefaultDirName={autopf}\PeerShare
DisableProgramGroupPage=yes
OutputDir=..\dist
OutputBaseFilename=peer-share-setup-windows-x86_64
Compression=lzma2
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Admin rights let the installer add the firewall rule, so the app never has to ask.
PrivilegesRequired=admin
UninstallDisplayIcon={app}\peer-share.exe
WizardStyle=modern
SetupIconFile=..\assets\icon.ico

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "ptbr"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "..\target\release\peer-share.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\PeerShare"; Filename: "{app}\peer-share.exe"
Name: "{autodesktop}\PeerShare"; Filename: "{app}\peer-share.exe"; Tasks: desktopicon

[Run]
; Delete first so reinstalling does not pile up duplicate rules.
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PeerShare"" program=""{app}\peer-share.exe"""; Flags: runhidden
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""PeerShare"" dir=in action=allow program=""{app}\peer-share.exe"" enable=yes profile=any"; Flags: runhidden
Filename: "{app}\peer-share.exe"; Description: "{cm:LaunchProgram,PeerShare}"; Flags: nowait postinstall skipifsilent runasoriginaluser
; Silent runs come from the in-app updater, which quit to let us replace it: reopen it.
Filename: "{app}\peer-share.exe"; Flags: nowait runasoriginaluser; Check: WizardSilent

[UninstallRun]
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PeerShare"" program=""{app}\peer-share.exe"""; Flags: runhidden; RunOnceId: "RemoveFirewallRule"
