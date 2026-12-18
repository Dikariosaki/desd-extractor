@echo off
rem Instala (o reinstala) el servicio DESD Extractor Agent con un doble clic.
rem Pide permisos de administrador solo, y despues solo hay que escribir la clave de Windows y la del usuario SQL.
setlocal
cd /d "%~dp0"

net session >nul 2>&1
if errorlevel 1 (
    echo Pidiendo permisos de administrador...
    powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
    exit /b
)

powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0instalar-agente.ps1" -Auto
if errorlevel 1 (
    echo.
    echo *** La instalacion fallo; revisa el mensaje de arriba. ***
) else (
    echo.
    echo Listo.
)
pause
