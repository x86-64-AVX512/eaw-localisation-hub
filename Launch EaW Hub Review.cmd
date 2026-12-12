@echo off
if exist "%~dp0eaw-agent.exe" (
    "%~dp0eaw-agent.exe" review %*
    if errorlevel 1 pause
    exit /b
)
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\start-hub.ps1" %*
if errorlevel 1 pause
