@echo off
rem Runs in Windows Setup's Windows PE, before Setup does anything, where agentpc has copied Windows
rem to the disk already (src/wim.rs): do the rest of what Setup would, and start it.
rem If a step fails, the VM shuts down: agentpc then has Setup install Windows itself.
set "FROM=%~d0"
set "LOG=%FROM%\fill.log"
echo %TIME% start > "%LOG%"
rem The disk is new to diskpart: it may still be looking at it when it is asked to change it.
(
echo rescan
echo select disk 1
echo select partition 1
echo format quick fs=fat32 label=System
echo assign letter=S
echo select partition 3
echo assign letter=W
) > X:\disk.txt
rem Setup loads the drivers next to the answer file only later.
call :step drvload "%FROM%\$WinPEDriver$\vioscsi\vioscsi.inf" || goto failed
set TRIES=0
:partitions
call :step diskpart /s X:\disk.txt && goto start
set /a TRIES+=1
if %TRIES% geq 5 goto failed
ping -n 4 127.0.0.1 >nul
goto partitions

:start
rem Preparing each of these apps takes an emulated computer up to a minute, and Widgets 12: leave
rem them out. The Store still offers them. Windows prepares each app it has a folder of, listed or not.
set "SKIP=Clipchamp.Clipchamp Microsoft.BingNews Microsoft.BingSearch Microsoft.BingWeather"
set "SKIP=%SKIP% Microsoft.GamingApp Microsoft.GetHelp Microsoft.MicrosoftOfficeHub Microsoft.MicrosoftSolitaireCollection"
set "SKIP=%SKIP% Microsoft.MicrosoftStickyNotes Microsoft.OutlookForWindows Microsoft.PowerAutomateDesktop Microsoft.Todos"
set "SKIP=%SKIP% Microsoft.Windows.DevHome Microsoft.WindowsAlarms Microsoft.WindowsCamera Microsoft.WindowsFeedbackHub"
set "SKIP=%SKIP% Microsoft.WindowsSoundRecorder Microsoft.Xbox.TCUI Microsoft.XboxGamingOverlay Microsoft.XboxIdentityProvider"
set "SKIP=%SKIP% Microsoft.XboxSpeechToTextOverlay Microsoft.YourPhone Microsoft.ZuneMusic MicrosoftCorporationII.QuickAssist"
set "SKIP=%SKIP% MicrosoftWindows.Client.WebExperience MicrosoftWindows.CrossDevice MSTeams"
set "APPS=HKLM\NEW\Microsoft\Windows\CurrentVersion\Appx\AppxAllUserStore\Applications"
call :step reg load HKLM\NEW W:\Windows\System32\config\SOFTWARE || goto failed
rem A line is HKEY_LOCAL_MACHINE\NEW\...\Applications\<name>_<version>_...
for /f "delims=" %%K in ('reg query "%APPS%"') do for /f "tokens=11 delims=\_" %%N in ("%%K") do (
  for %%A in (%SKIP%) do if /i "%%A"=="%%N" call :step reg delete "%%K" /f
)
call :step reg unload HKLM\NEW || goto failed
for %%A in (%SKIP%) do for /d %%D in ("W:\Program Files\WindowsApps\%%A_*") do call :step rd /s /q "%%D"
rem What scans and indexes files all the time costs an emulated computer most of its processor.
rem Defender's own start types can only be changed from outside.
call :step reg load HKLM\NEW W:\Windows\System32\config\SYSTEM || goto failed
for %%S in (WinDefend WdFilter WdNisDrv WdNisSvc WdBoot MDCoreSvc SysMain WSearch DiagTrack) do (
  reg query HKLM\NEW\ControlSet001\Services\%%S >nul 2>&1 && call :step reg add HKLM\NEW\ControlSet001\Services\%%S /v Start /t REG_DWORD /d 4 /f
)
call :step reg unload HKLM\NEW || goto failed
rem A new user's first sign-in installs OneDrive, which prepare.ps1 turns off.
call :step reg load HKLM\NEW W:\Users\Default\NTUSER.DAT || goto failed
call :step reg delete HKLM\NEW\Software\Microsoft\Windows\CurrentVersion\Run /v OneDriveSetup /f
call :step reg unload HKLM\NEW || goto failed

call :step bcdboot W:\Windows /s S: /f UEFI || goto failed
call :step xcopy "%FROM%\$OEM$\$$" W:\Windows /s /e /h /y /q || goto failed
call :step xcopy "%FROM%\$OEM$\$1" W:\ /s /e /h /y /q || goto failed
call :step dism /image:W:\ /add-driver /driver:"%FROM%\$WinPEDriver$" /recurse || goto failed
call :step dism /image:W:\ /apply-unattend:"%FROM%\Autounattend.xml" || goto failed
if not exist W:\Windows\Panther md W:\Windows\Panther
call :step xcopy "%FROM%\Autounattend.xml" W:\Windows\Panther\ /y || goto failed
ren W:\Windows\Panther\Autounattend.xml unattend.xml
echo %TIME% done >> "%LOG%"
wpeutil reboot
goto wait

:failed
echo %TIME% failed >> "%LOG%"
wpeutil shutdown
:wait
ping -n 60 127.0.0.1 >nul
goto wait

:step
%* >> "%LOG%" 2>&1
set "CODE=%ERRORLEVEL%"
echo %TIME% exit %CODE%: %* >> "%LOG%"
exit /b %CODE%
