@echo off
setlocal
set "MATINIER_RUNTIME=%~dp0desktop\runtime"
if not exist "%MATINIER_RUNTIME%\matinier-desktop.exe" goto missing
if not exist "%MATINIER_RUNTIME%\sidecar\python.exe" goto missing
start "Matinier" /D "%MATINIER_RUNTIME%" "%MATINIER_RUNTIME%\matinier-desktop.exe"
exit /b %errorlevel%

:missing
echo Matinier desktop runtime is missing or incomplete.
echo Expected runtime: "%MATINIER_RUNTIME%"
pause
exit /b 1
