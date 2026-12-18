@echo off
rem Elimina el servicio DESD Extractor Agent (conserva registros y configuracion).
setlocal
cd /d "%~dp0"

net session >nul 2>&1
if errorlevel 1 (
    powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
    exit /b
)

powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0instalar-agente.ps1" -Desinstalar
pause
