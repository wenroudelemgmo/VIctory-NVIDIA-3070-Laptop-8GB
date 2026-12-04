@echo off
setlocal
chcp 65001 >nul
title GTA VI - VIctory V18 FINAL (Native 1080p Fast, VRS Soft)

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
echo   GTA VI ^(VIctory V18 FINAL^) - Native 1080p Fast ^(No-DLSS / VRS Soft^)
echo   Core 3cb5248e2 ^(v18-rtx3070-release^) ^| RT_PRESET=nort ^| cache-v18-final
echo ========================================================================
"%PWSH%" -NoProfile -ExecutionPolicy Bypass -File "%~dp0Play-GTA6-V18.ps1" -Profile Native1080pFast %*
if errorlevel 1 (
    echo.
    echo [ERROR] Launch failed with exit code %ERRORLEVEL%.
    pause
    exit /b %ERRORLEVEL%
)
endlocal
