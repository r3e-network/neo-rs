@echo off
REM Neo N3 node synchronisation runner (Windows).
REM
REM Starts neo-node with a profile and prints its progress until the node
REM stops. The implementation is tools\sync-monitor\sync.ps1; this launcher
REM only forwards the arguments.
REM
REM   sync-launcher.cmd [--config <toml>] [--node <exe>] [--interval <seconds>]
REM   sync-launcher.cmd help

setlocal
set "LAUNCHER=%~dp0sync-monitor\sync.bat"

if /i "%~1"=="help" goto show_help
if /i "%~1"=="--help" goto show_help
if /i "%~1"=="-h" goto show_help
if not exist "%LAUNCHER%" (
    echo [ERROR] %LAUNCHER% is missing
    exit /b 1
)

call "%LAUNCHER%" %*
exit /b %ERRORLEVEL%

:show_help
echo Usage: sync-launcher.cmd [options]
echo.
echo Options:
echo   --config ^<toml^>       Node profile (default: config\testnet-production.toml
echo                         if present, otherwise built-in TestNet)
echo   --node ^<exe^>          neo-node executable (default: target\release\neo-node.exe)
echo   --interval ^<seconds^>  Seconds between progress lines (default: 5)
echo   help                 Show this help
echo.
echo The node resumes from whatever the configured storage already holds.
echo Press Ctrl+C to stop the node. Output: logs\neo-sync-*.log,
echo reports\final-sync-report-*.md. Details: tools\sync-monitor\README.md
exit /b 0
