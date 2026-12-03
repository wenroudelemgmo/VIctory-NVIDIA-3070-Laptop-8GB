@echo off
setlocal
chcp 65001 >nul
title GTA VI - VIctory V17 FINAL (Native 1080p, DLSS OFF, FG OFF, VRS OFF)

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
echo   GTA VI ^(VIctory V17 FINAL^) - Native 1080p ^(No-DLSS / No-FG / VRS OFF^)
echo   Core 492520ec7 ^(v17-rtx3070-release^) ^| Anti-Flicker + Despike + 512MB
echo ========================================================================
"%PWSH%" -NoProfile -ExecutionPolicy Bypass -File "%~dp0Play-GTA6-V17.ps1" -Profile Native1080p %*
if errorlevel 1 (
    echo.
    echo [ERROR] Launch failed with exit code %ERRORLEVEL%.
    pause
    exit /b %ERRORLEVEL%
)
endlocal
