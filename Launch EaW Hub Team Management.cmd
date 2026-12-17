@echo off
if exist "%~dp0eaw-agent.exe" (
    start "" "%~dp0eaw-agent.exe" panel --tab admin
    exit /b
)
if exist "%~dp0rust\target\release\eaw-agent.exe" (
    start "" "%~dp0rust\target\release\eaw-agent.exe" panel --tab admin
    exit /b
)
if exist "%~dp0scripts\server-admin-ui.ps1" (
    start "" powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "%~dp0scripts\server-admin-ui.ps1" -TeamManagement
    exit /b
)
echo eaw-agent.exe was not found. Reinstall EaW Localisation Hub.
pause
