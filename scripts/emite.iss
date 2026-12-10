; Instalador de Emite para Windows (Inno Setup 6). Lo compila scripts/package.ps1:
;   ISCC /DVersion=X.Y.Z /DSource=dist\windows\Emite /Odist scripts\emite.iss
; Instala sin pedir permisos de administrador (en el perfil del usuario), salvo
; que se elija «para todos los usuarios».
; Adaptado del port a Windows de jonathanmanchego
; (https://github.com/jonathanmanchego/midulive, scripts/midulive.iss).

#ifndef Version
  #define Version "0.0.0"
#endif
#ifndef Source
  #define Source "..\dist\windows\Emite"
#endif

[Setup]
; No cambiar nunca: identifica la app para actualizarla y desinstalarla.
AppId={{6F1C2B7E-3D8A-4E5B-9C41-2A7D0E9F8B13}
AppName=Emite
AppVersion={#Version}
AppPublisher=JoanDevandTech
AppPublisherURL=https://github.com/JoanDevandTech/emite
DefaultDirName={autopf}\Emite
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Windows 10 2004: el sonido del sistema usa el loopback por proceso de WASAPI.
MinVersion=10.0.19041
OutputBaseFilename=Emite-{#Version}-windows-x64-setup
SetupIconFile=..\resources\windows\AppIcon.ico
UninstallDisplayIcon={app}\Emite.exe
UninstallDisplayName=Emite
LicenseFile=..\LICENSE
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; Cierra Emite si está abierto al actualizar.
CloseApplications=yes

[Languages]
Name: "es"; MessagesFile: "compiler:Languages\Spanish.isl"
Name: "en"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#Source}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs

[Icons]
Name: "{autoprograms}\Emite"; Filename: "{app}\Emite.exe"
Name: "{autodesktop}\Emite"; Filename: "{app}\Emite.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\Emite.exe"; Description: "{cm:LaunchProgram,Emite}"; Flags: nowait postinstall skipifsilent
