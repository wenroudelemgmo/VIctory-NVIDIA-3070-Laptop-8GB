@echo off
setlocal
chcp 65001 >nul
title GTA VI - VIctory V19 FINAL Safe Rollback (release-v19 + cache-v19-final)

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
echo   GTA VI ^(Safe Rollback^) - VIctory V19 FINAL ^(release-v19 + cache-v19-final^)
echo   Core 39c3ff0ee ^(v19-rtx3070-release^) ^| Native 1080p No-DLSS / No-FG
echo ========================================================================
"%PWSH%" -NoProfile -ExecutionPolicy Bypass -File "%~dp0Play-GTA6-V20.ps1" -Profile SafeV19 %*
if errorlevel 1 (
    echo.
    echo [ERROR] Launch failed with exit code %ERRORLEVEL%.
    pause
    exit /b %ERRORLEVEL%
)
endlocal
