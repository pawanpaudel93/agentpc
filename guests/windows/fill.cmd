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
