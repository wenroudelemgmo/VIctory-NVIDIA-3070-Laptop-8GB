@echo off
setlocal
chcp 65001 >nul
title GTA VI - VIctory V19 FINAL (Native 1080p, DLSS OFF, FG OFF, VRS OFF)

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
echo   GTA VI ^(VIctory V19 FINAL PGO^) - Native 1080p ^(No-DLSS / No-FG / VRS OFF^)
echo   Core 39c3ff0ee ^(v19-rtx3070-release^) ^| LDS_BATCH=1 ^| UAV_FOLD=1 ^| SKIPRT=0
echo ========================================================================
"%PWSH%" -NoProfile -ExecutionPolicy Bypass -File "%~dp0Play-GTA6-V19.ps1" -Profile Native1080p %*
if errorlevel 1 (
    echo.
    echo [ERROR] Launch failed with exit code %ERRORLEVEL%.
    pause
    exit /b %ERRORLEVEL%
)
endlocal
