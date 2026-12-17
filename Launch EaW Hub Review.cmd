@echo off
if exist "%~dp0eaw-agent.exe" (
    "%~dp0eaw-agent.exe" review %*
    if errorlevel 1 pause
    exit /b
)
if exist "%~dp0rust\target\release\eaw-agent.exe" (
    "%~dp0rust\target\release\eaw-agent.exe" review %*
    if errorlevel 1 pause
    exit /b
)
if exist "%~dp0scripts\start-hub.ps1" (
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\start-hub.ps1" %*
    if errorlevel 1 pause
    exit /b
)
echo eaw-agent.exe was not found. Reinstall EaW Localisation Hub.
pause
