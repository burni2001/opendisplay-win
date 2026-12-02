@echo off
rem Exports the Windows display configuration database before installing the
rem virtual display. Restore it with "Restore display config.cmd" if the main
rem screen goes black. The backup is kept outside OneDrive.
setlocal
set "DIR=%LOCALAPPDATA%\OpenDisplayBackup\%DATE:~-4%%DATE:~3,2%%DATE:~0,2%-%TIME:~0,2%%TIME:~3,2%"
set "DIR=%DIR: =0%"
mkdir "%DIR%" >nul 2>&1
set "K=HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers"
reg export "%K%\Configuration" "%DIR%\Configuration.reg" /y >nul
reg export "%K%\Connectivity" "%DIR%\Connectivity.reg" /y >nul
reg export "%K%\ScaleFactors" "%DIR%\ScaleFactors.reg" /y >nul
echo Backup saved to:
echo   %DIR%
echo.
echo Tip: also create a Windows restore point (Start ^> "Create a restore point").
echo If the screen ever goes black: press Win+P, then Up, Up, Enter ("PC screen only"),
echo or run "Restore display config.cmd" as administrator and reboot.
echo.
pause
