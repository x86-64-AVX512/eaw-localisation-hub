@echo off
setlocal
if exist "%~dp0eaw-hub.exe" goto :native
if exist "%~dp0rust\target\release\eaw-hub.exe" goto :release
if exist "%~dp0node.exe" (
    "%~dp0node.exe" "%~dp0apps\agent\src\cli.mjs" %*
) else (
    node "%~dp0apps\agent\src\cli.mjs" %*
)
exit /b %ERRORLEVEL%

:native
"%~dp0eaw-hub.exe" %*
exit /b %ERRORLEVEL%

:release
"%~dp0rust\target\release\eaw-hub.exe" %*
exit /b %ERRORLEVEL%
