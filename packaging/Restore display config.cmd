@echo off
rem Restores the newest display configuration backup made by
rem "Backup display config.cmd". Needs administrator rights; reboot afterwards.
setlocal
net session >nul 2>&1
if errorlevel 1 (
  echo Please right-click this file and choose "Run as administrator".
  pause
  exit /b 1
)
set "BASE=%LOCALAPPDATA%\OpenDisplayBackup"
set "LATEST="
for /f "delims=" %%D in ('dir /b /ad /o-n "%BASE%" 2^>nul') do if not defined LATEST set "LATEST=%%D"
if not defined LATEST (
  echo No backup found in %BASE%
  pause
  exit /b 1
)
echo Restoring from %BASE%\%LATEST%
"%~dp0opendisplay-win.exe" uninstall-driver
for %%F in (Configuration Connectivity ScaleFactors) do (
  reg delete "HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers\%%F" /f >nul 2>&1
  reg import "%BASE%\%LATEST%\%%F.reg"
)
echo.
echo Done. Reboot now to apply the restored display configuration.
pause
