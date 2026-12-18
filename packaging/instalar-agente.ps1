<#
  Instala el agente DESD (servicio de Windows "DESDExtractorAgent").
  Ejecutar en PowerShell COMO ADMINISTRADOR, desde la carpeta donde estan los .exe.

  Ejemplos:
    .\instalar-agente.ps1 -Config "$env:LOCALAPPDATA\desd-extractor\config.toml" -Account "DOMINIO\svc-desd"
    .\instalar-agente.ps1 -Config .\config.toml -Account "DOMINIO\svc-desd" -Iniciar
    .\instalar-agente.ps1 -Desinstalar

  La cuenta de Windows debe poder entrar por SMB a los recursos del NAS (\\servidor\...).
  La clave del usuario SQL del agente se guarda en el Credential Manager DE ESA CUENTA; el script la pide
  en una ventana aparte y no la escribe en ningun archivo. Nunca pongas claves en config.toml.
#>
param(
    [string]$Config,
    [string]$Account,
    [switch]$Iniciar,
    [switch]$Desinstalar,
    # Modo "un clic" (lo usa instalar-servicio.bat): deduce config y cuenta, reinstala si ya existe e inicia el servicio.
    [switch]$Auto
)

$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$agent = Join-Path $here 'desd-agent.exe'

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isAdmin) { throw 'Ejecuta este script como administrador.' }
if (-not (Test-Path $agent)) { throw "No encuentro $agent. Ejecuta el script desde la carpeta del programa." }

if ($Desinstalar) {
    & $agent uninstall
    Write-Host 'Servicio eliminado. Los registros y la configuracion de %ProgramData%\desd-extractor se conservan.'
    return
}

if ($Auto) {
    # Configuracion: la de la interfaz de este usuario, o un config.toml junto al script.
    if (-not $Config) {
        foreach ($c in @((Join-Path $env:LOCALAPPDATA 'desd-extractor\config.toml'), (Join-Path $here 'config.toml'))) {
            if (Test-Path $c) { $Config = $c; break }
        }
    }
    if (-not $Config) {
        throw 'No encuentro config.toml. Abre antes desd-extractor.exe, guarda la configuracion (pestana Configuracion) y vuelve a ejecutar esto, o copia un config.toml junto a este script (hay un ejemplo: config.ejemplo.toml).'
    }
    # Cuenta: la del usuario que lo ejecuta (normalmente la que ya tiene acceso al NAS).
    if (-not $Account) { $Account = "$env:USERDOMAIN\$env:USERNAME" }
    $Iniciar = $true
    Write-Host "Configuracion : $Config"
    Write-Host "Cuenta        : $Account"
    # Si ya estaba instalado, se reemplaza (los registros y la configuracion se conservan).
    if (Get-Service -Name DESDExtractorAgent -ErrorAction SilentlyContinue) {
        Write-Host 'El servicio ya existe: se reinstala.'
        & $agent uninstall
        Start-Sleep -Seconds 2
    }
}

if (-not $Config -or -not (Test-Path $Config)) { throw 'Indica -Config con la ruta del config.toml (el de la interfaz sirve).' }
if (-not $Account) { throw 'Indica -Account "DOMINIO\usuario": la cuenta de Windows con acceso al NAS (LocalSystem normalmente no lo tiene).' }

# 1) Configuracion del agente en %ProgramData% (sin claves)
& $agent init --from $Config
if ($LASTEXITCODE -ne 0) { throw 'No se pudo preparar la configuracion del agente.' }

# 2) La cuenta del servicio necesita escribir en %ProgramData%\desd-extractor y modificar la carpeta del programa
#    (para que el agente pueda reemplazar su propio .exe al actualizarse).
$data = Join-Path $env:ProgramData 'desd-extractor'
icacls $data /grant "${Account}:(OI)(CI)M" | Out-Null
icacls $here /grant "${Account}:(OI)(CI)M" | Out-Null

# 2b) Carpeta donde la aplicacion deja las actualizaciones para el agente. Puede escribir cualquier usuario local:
#     el agente solo instala paquetes con firma valida (clave publica incrustada), asi que no es un riesgo.
$pending = Join-Path $data 'update\pending'
New-Item -ItemType Directory -Force -Path $pending | Out-Null
icacls (Join-Path $data 'update') /grant "*S-1-5-32-545:(OI)(CI)M" | Out-Null

# 3) Clave SQL del agente: se pide en una ventana aparte, ejecutada COMO la cuenta del servicio
Write-Host "Se abrira una ventana para escribir la clave del usuario SQL (la pedira dos veces la cuenta $Account)."
$cred = Get-Credential -UserName $Account -Message 'Clave de la cuenta de Windows del servicio'
Start-Process -FilePath $agent -ArgumentList 'set-credential' -Credential $cred -LoadUserProfile -Wait
Write-Host 'Si la ventana mostro "Clave guardada", continua.'

# 4) Registrar el servicio
& $agent install --account $Account
if ($LASTEXITCODE -ne 0) { throw 'No se pudo instalar el servicio.' }

# 5) Si el servicio termina con error (p. ej. para reiniciarse tras actualizarse), que Windows lo levante solo
sc.exe failure DESDExtractorAgent reset= 86400 actions= restart/5000/restart/5000/restart/30000 | Out-Null
sc.exe failureflag DESDExtractorAgent 1 | Out-Null

if ($Iniciar) {
    Start-Service DESDExtractorAgent
    Start-Sleep -Seconds 3
    & $agent status
} else {
    Write-Host 'Inicialo cuando quieras con: Start-Service DESDExtractorAgent'
}
Write-Host 'Si el servicio no arranca (error 1069), concede a la cuenta el derecho "Iniciar sesion como servicio" (secpol.msc).'
