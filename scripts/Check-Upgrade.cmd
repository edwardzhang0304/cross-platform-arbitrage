@echo off
setlocal
chcp 65001 >nul
powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "%~dp0Check-Upgrade.ps1"
set "checkResult=%errorlevel%"
echo.
pause
exit /b %checkResult%
