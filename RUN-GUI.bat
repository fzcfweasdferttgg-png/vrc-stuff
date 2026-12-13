@echo off
setlocal
cd /d "%~dp0"

where cargo >nul 2>&1
if errorlevel 1 (
    echo Cargo was not found. Install Rust and make sure cargo.exe is in PATH.
    pause
    exit /b 1
)

rem Optional vad.cpp helper: build when missing and stage its CPU/Vulkan
rem modules into the debug profile's native/vad layout. If the C++ toolchain
rem is unavailable, the GUI still runs and default transcribe.cpp Silero works.
set "VAD_HELPER=native\vad_helper\build\hex-vrc-vad-helper.exe"
if not exist "%VAD_HELPER%" (
    echo Building the optional vad.cpp helper...
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-vad-helper.ps1 -StageDir "target\debug\native\vad"
    if errorlevel 1 (
        echo Warning: the optional vad.cpp helper could not be built. FireRed VAD will be unavailable; Silero VAD is unaffected.
    )
) else if not exist "target\debug\native\vad\ggml-vulkan.dll" (
    echo Staging the optional vad.cpp helper and its ggml modules...
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-vad-helper.ps1 -StageDir "target\debug\native\vad"
)
if exist "%VAD_HELPER%" (
    if not exist "target\debug\native\vad\licenses" mkdir "target\debug\native\vad\licenses"
    copy /y "%VAD_HELPER%" "target\debug\native\vad\hex-vrc-vad-helper.exe" >nul
    copy /y "native\vad_helper\build\ggml*.dll" "target\debug\native\vad\" >nul
    copy /y "native\vad_helper\licenses\*" "target\debug\native\vad\licenses\" >nul
)

cargo run --locked --features gui --bin hex-vrc-gui
set "EXIT_CODE=%ERRORLEVEL%"

if not "%EXIT_CODE%"=="0" (
    echo.
    echo Hex VRC GUI exited with code %EXIT_CODE%.
    pause
)

exit /b %EXIT_CODE%
