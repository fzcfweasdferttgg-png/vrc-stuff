@echo off
setlocal
cd /d "%~dp0"

where cargo >nul 2>&1
if errorlevel 1 (
    echo Cargo was not found. Install Rust and make sure cargo.exe is in PATH.
    pause
    exit /b 1
)

cargo run --locked --bin prototype-1
set "EXIT_CODE=%ERRORLEVEL%"

if not "%EXIT_CODE%"=="0" (
    echo.
    echo prototype-1 exited with code %EXIT_CODE%.
    pause
)

exit /b %EXIT_CODE%
