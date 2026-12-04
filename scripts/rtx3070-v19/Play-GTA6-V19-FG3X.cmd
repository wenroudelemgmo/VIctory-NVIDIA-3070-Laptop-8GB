@echo off
setlocal
chcp 65001 >nul
title GTA VI - VIctory V19 FINAL (DLSS Balanced + RTX 30 DLSS-G 3X)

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
echo   GTA VI ^(VIctory V19 FINAL PGO^) - DLSS Balanced ^(1096x616^) + SM86 FG 3X
echo   Core 39c3ff0ee ^(v19-rtx3070-release^) ^| FGReserve 512MB ^| PRESENT_SENT=1
echo ========================================================================
"%PWSH%" -NoProfile -ExecutionPolicy Bypass -File "%~dp0Play-GTA6-V19.ps1" -Profile FG3X %*
if errorlevel 1 (
    echo.
    echo [ERROR] Launch failed with exit code %ERRORLEVEL%.
    pause
    exit /b %ERRORLEVEL%
)
endlocal
