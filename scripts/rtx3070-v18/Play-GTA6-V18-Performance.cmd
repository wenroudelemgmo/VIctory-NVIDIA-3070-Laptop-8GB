@echo off
setlocal
chcp 65001 >nul
title GTA VI - VIctory V18 FINAL (DLSS Performance 952x536 + RTX 30 FG 2X)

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
echo   GTA VI ^(VIctory V18 FINAL^) - DLSS Perf ^(952x536 Cloud-Fixed^) + FG 2X
echo   Core 3cb5248e2 ^(v18-rtx3070-release^) ^| FFX_RENDER_ALIGN=8 ^| FGRes 450MB
echo ========================================================================
"%PWSH%" -NoProfile -ExecutionPolicy Bypass -File "%~dp0Play-GTA6-V18.ps1" -Profile Performance %*
if errorlevel 1 (
    echo.
    echo [ERROR] Launch failed with exit code %ERRORLEVEL%.
    pause
    exit /b %ERRORLEVEL%
)
endlocal
