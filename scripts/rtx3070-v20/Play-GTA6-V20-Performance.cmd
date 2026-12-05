@echo off
setlocal
chcp 65001 >nul
title GTA VI - VIctory V20.1 FINAL (DLSS Performance + RTX 30 DLSS-G 2X)

set "PWSH=pwsh.exe"
where pwsh.exe >nul 2>&1
if errorlevel 1 (
    if exist "%LOCALAPPDATA%\Microsoft\WindowsApps\pwsh.exe" (
        set "PWSH=%LOCALAPPDATA%\Microsoft\WindowsApps\pwsh.exe"
    ) else (
        echo [ERROR] PowerShell 7 ^(pwsh.exe^) not found.
        pause
        exit /b 1
    )
)

echo ========================================================================
echo   GTA VI ^(VIctory V20.1 FINAL PGO^) - DLSS Performance ^(952x536^) + SM86 FrameGen 2X
echo   Core 6d71146fc ^(v20.1-rtx3070-release^) ^| FGReserve 450MB ^| PRESENT_SENT=1
echo ========================================================================
"%PWSH%" -NoProfile -ExecutionPolicy Bypass -File "%~dp0Play-GTA6-V20.ps1" -Profile Performance %*
if errorlevel 1 (
    echo.
    echo [ERROR] Launch failed with exit code %ERRORLEVEL%.
    pause
    exit /b %ERRORLEVEL%
)
endlocal
