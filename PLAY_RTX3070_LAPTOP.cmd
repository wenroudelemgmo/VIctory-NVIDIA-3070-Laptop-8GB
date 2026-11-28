@echo off
rem One-click RTX 3070 Laptop 8 GB launcher for VIctory V9-RELEASE (ASCII only).
rem   PLAY_RTX3070_LAPTOP.cmd                                   interactive profile menu
rem   PLAY_RTX3070_LAPTOP.cmd RTX3070 "D:\Dump\game_scarlett_master.exe"
rem   PLAY_RTX3070_LAPTOP.cmd RTX3070_3X
rem   PLAY_RTX3070_LAPTOP.cmd NativeNoFG
rem   PLAY_RTX3070_LAPTOP.cmd Performance
setlocal
set "PS1=%~dp0scripts\play-rtx3070-laptop.ps1"
set "PSH=powershell"
where pwsh >nul 2>nul && set "PSH=pwsh"
if not exist "%PS1%" (
  echo Not found: %PS1%
  pause
  exit /b 1
)

set "PROFILE=%~1"
set "EXE_PATH=%~2"
if not "%PROFILE%"=="" goto :check_exe

echo ========================================================================
echo   VIctory-NVIDIA-3070-Laptop ^(V9-RELEASE^) - RTX 3070 Laptop 8 GB
echo   Zero-P0 Verified Build + Blue Chapter I Water + 8 GB Safe VRAM Ceilings
echo ========================================================================
echo   1. RTX3070      - Series S, DLSS Balanced + DLSS-G 2X ^(Recommended^)
echo   2. RTX3070_3X   - Series S, DLSS Balanced + DLSS-G 3X
echo   3. NativeNoFG   - Series S, DLSS Balanced, FrameGen OFF ^(Pure Native^)
echo   4. Performance  - Series S, DLSS Performance + DLSS-G 2X
echo   Q. Quit
echo.
choice /c 1234Q /n /m "Choose 1-4 or Q: "
if errorlevel 5 goto :end
if errorlevel 4 (set "PROFILE=Performance") else if errorlevel 3 (set "PROFILE=NativeNoFG") else if errorlevel 2 (set "PROFILE=RTX3070_3X") else (set "PROFILE=RTX3070")

:check_exe
if not "%EXE_PATH%"=="" goto :launch
if defined VICTORY_GAME_DIR if exist "%VICTORY_GAME_DIR%\game_scarlett_master.exe" goto :launch
if exist "%~dp0game_scarlett_master.exe" goto :launch
echo.
set /p "EXE_PATH=Path to your own game_scarlett_master.exe: "
set "EXE_PATH=%EXE_PATH:"=%"

:launch
echo.
if "%EXE_PATH%"=="" (
  "%PSH%" -NoProfile -ExecutionPolicy Bypass -File "%PS1%" -Profile %PROFILE%
) else (
  "%PSH%" -NoProfile -ExecutionPolicy Bypass -File "%PS1%" -Profile %PROFILE% -Exe "%EXE_PATH%"
)
if errorlevel 1 (
  echo.
  echo [ERROR] Launch failed with exit code %ERRORLEVEL%.
  pause
  exit /b %ERRORLEVEL%
)

:end
endlocal
