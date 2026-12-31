@echo off
rem Runs in Windows Setup's Windows PE, before Setup does anything, where agentpc has copied Windows
rem to the disk already (src/wim.rs): do the rest of what Setup would, and start it.
rem If a step fails, Setup goes on and installs Windows itself.
set "FROM=%~d0"
set "LOG=%FROM%\fill.log"
echo %TIME% start > "%LOG%"
(
echo select disk 1
echo select partition 1
echo format quick fs=fat32 label=System
echo assign letter=S
echo select partition 3
echo assign letter=W
) > X:\disk.txt
rem Setup loads the drivers next to the answer file only later.
call :step drvload "%FROM%\$WinPEDriver$\vioscsi\vioscsi.inf" || exit /b 0
call :step diskpart /s X:\disk.txt || exit /b 0
call :step bcdboot W:\Windows /s S: /f UEFI || exit /b 0
call :step xcopy "%FROM%\$OEM$\$$" W:\Windows /s /e /h /y /q || exit /b 0
call :step xcopy "%FROM%\$OEM$\$1" W:\ /s /e /h /y /q || exit /b 0
call :step dism /image:W:\ /add-driver /driver:"%FROM%\$WinPEDriver$" /recurse || exit /b 0
call :step dism /image:W:\ /apply-unattend:"%FROM%\Autounattend.xml" || exit /b 0
if not exist W:\Windows\Panther md W:\Windows\Panther
call :step xcopy "%FROM%\Autounattend.xml" W:\Windows\Panther\ /y || exit /b 0
ren W:\Windows\Panther\Autounattend.xml unattend.xml
echo %TIME% done >> "%LOG%"
wpeutil reboot
:wait
ping -n 60 127.0.0.1 >nul
goto wait

:step
%* >> "%LOG%" 2>&1
set "CODE=%ERRORLEVEL%"
echo %TIME% exit %CODE%: %* >> "%LOG%"
exit /b %CODE%
