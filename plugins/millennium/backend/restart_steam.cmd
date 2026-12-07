@echo off
rem Daisy's "Restart Steam" (after a self-update): asks Steam to shut down, waits for it to exit (up to 90 s), then
rem starts it again. backend\main.lua's RestartSteam runs it detached (hidden), so it outlives Steam.
rem
rem The Steam path is quoted everywhere, echo included: a folder name may hold an ampersand or a caret.
rem
rem   restart_steam.cmd [steam.exe]     default: HKCU\Software\Valve\Steam SteamExe, else Program Files (x86)\Steam
setlocal EnableExtensions DisableDelayedExpansion

set "STEAMEXE=%~1"
if defined STEAMEXE goto have_exe
for /f "tokens=2,*" %%a in ('reg query "HKCU\Software\Valve\Steam" /v SteamExe 2^>nul ^| findstr /i /c:"SteamExe"') do set "STEAMEXE=%%b"
if not defined STEAMEXE set "STEAMEXE=%ProgramFiles(x86)%\Steam\steam.exe"
:have_exe
set "STEAMEXE=%STEAMEXE:/=\%"
if not exist "%STEAMEXE%" goto not_found
for %%f in ("%STEAMEXE%") do set "IMAGE=%%~nxf"

echo shutting down "%STEAMEXE%"
start "" "%STEAMEXE%" -shutdown

set /a WAITED=0
:wait
rem ~1 s (timeout.exe needs a console input, which a hidden detached cmd doesn't have)
ping -n 2 127.0.0.1 >nul
tasklist /FI "IMAGENAME eq %IMAGE%" /NH 2>nul | findstr /i /b /c:"%IMAGE%" >nul || goto start_again
set /a WAITED+=1
if %WAITED% lss 90 goto wait
echo "%IMAGE%" is still running after 90 s; not starting a second one
exit /b 2

:start_again
echo starting "%STEAMEXE%" (waited %WAITED% s)
start "" "%STEAMEXE%"
exit /b 0

:not_found
echo steam.exe not found: "%STEAMEXE%"
exit /b 1
