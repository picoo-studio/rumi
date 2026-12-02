@echo off
setlocal
set "SCRIPT_DIR=%~dp0"
set "ARCH=%PROCESSOR_ARCHITECTURE%"
if defined PROCESSOR_ARCHITEW6432 set "ARCH=%PROCESSOR_ARCHITEW6432%"

if /I "%ARCH%"=="ARM64" (
  set "TARGET=%SCRIPT_DIR%android-mcp-windows-arm64.exe"
) else if /I "%ARCH%"=="AMD64" (
  set "TARGET=%SCRIPT_DIR%android-mcp-windows-amd64.exe"
) else (
  echo android-mcp: unsupported Windows CPU architecture: %ARCH% 1>&2
  exit /b 1
)

if not exist "%TARGET%" (
  echo android-mcp: prebuilt binary not found: %TARGET% 1>&2
  exit /b 1
)

"%TARGET%" %*
exit /b %ERRORLEVEL%
