@echo off
setlocal
cd /d "%~dp0"
set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat" >nul
if errorlevel 1 exit /b 1
set "CARGO_TARGET_DIR=%TEMP%\fish-skydive-build"
for /f "usebackq tokens=1,* delims==" %%A in ("..\.env") do if /I "%%A"=="WORKBUDDY_API_KEY" set "WORKBUDDY_API_KEY=%%B"
cargo %*
exit /b %errorlevel%
