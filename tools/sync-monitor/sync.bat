@echo off
REM Windows entry point of the synchronisation runner. The implementation is
REM sync.ps1 next to this file; every argument is forwarded:
REM   tools\sync-monitor\sync.bat [--config <toml>] [--node <exe>] [--interval <seconds>]
setlocal
if not exist "%~dp0sync.ps1" (
    echo [ERROR] sync.ps1 is missing next to sync.bat
    exit /b 1
)
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0sync.ps1" %*
exit /b %ERRORLEVEL%
