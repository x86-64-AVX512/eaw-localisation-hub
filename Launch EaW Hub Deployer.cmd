@echo off
if exist "%~dp0eaw-deployer.exe" (
    start "" "%~dp0eaw-deployer.exe" ui
    exit /b
)
if exist "%~dp0rust\target\release\eaw-deployer.exe" (
    start "" "%~dp0rust\target\release\eaw-deployer.exe" ui
    exit /b
)
if exist "%~dp0scripts\deploy-server-ui.ps1" (
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\deploy-server-ui.ps1"
    exit /b
)
echo eaw-deployer.exe was not found. Reinstall EaW Hub Deployer.
pause
