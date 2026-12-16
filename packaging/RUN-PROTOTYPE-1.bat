@echo off
setlocal
cd /d "%~dp0"

if not exist "%~dp0prototype-1.exe" (
    echo Error: prototype-1.exe was not found beside RUN-PROTOTYPE-1.bat.
    echo Copy or extract the complete prototype-1 portable package before running it.
    pause
    exit /b 1
)

"%~dp0prototype-1.exe" %*
set "EXIT_CODE=%ERRORLEVEL%"

if not "%EXIT_CODE%"=="0" (
    echo.
    echo prototype-1 exited with code %EXIT_CODE%.
    pause
)

exit /b %EXIT_CODE%
