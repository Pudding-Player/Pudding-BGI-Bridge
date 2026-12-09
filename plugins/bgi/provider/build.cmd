@echo off
setlocal

rem Pudding bgi provider build script.
rem
rem Builds the provider crate as its own Cargo workspace and copies only the
rem resulting pudding-bgi-provider.exe into the bridge output directory.
rem Sources, user configuration and every other file stay where they are.
rem
rem Called from bgi-bridge\build.cmd, which has already initialised MSVC and
rem resolved the output directory into PUDDING_BUILD_OUTPUT.
rem
rem NOTE: keep this file ASCII-only. cmd.exe reads .cmd in the OEM codepage and
rem non-ASCII text corrupts command parsing on non-UTF8 locales.

rem <bridge root>/plugins/bgi/provider -> <bridge root>
for %%I in ("%~dp0..\..\..") do set "BRIDGE_ROOT=%%~fI"
set "MANIFEST=%~dp0Cargo.toml"
set "LOCKFILE=%~dp0Cargo.lock"
set "PROVIDER_TARGET=%BRIDGE_ROOT%\target\provider"
set "PROVIDER_EXE=%PROVIDER_TARGET%\release\pudding-bgi-provider.exe"

set "DIST=%BRIDGE_ROOT%\target\bridge"
if defined PUDDING_BUILD_OUTPUT set "DIST=%PUDDING_BUILD_OUTPUT%"
if "%DIST:~-1%"=="\" set "DIST=%DIST:~0,-1%"

set "TEMP=%BRIDGE_ROOT%\target\tmp"
if defined PUDDING_BUILD_TMP set "TEMP=%PUDDING_BUILD_TMP%"
if "%TEMP:~-1%"=="\" set "TEMP=%TEMP:~0,-1%"
set "TMP=%TEMP%"
set "TMPDIR=%TEMP%"

if not exist "%MANIFEST%" (
  echo    provider Cargo.toml not found: %MANIFEST%
  exit /b 1
)
if not exist "%LOCKFILE%" (
  echo    provider Cargo.lock not found: %LOCKFILE%
  exit /b 1
)

if not exist "%TEMP%" mkdir "%TEMP%"
if errorlevel 1 (
  echo    cannot create temp directory: %TEMP%
  exit /b 1
)

echo    target: %PROVIDER_TARGET%
cargo build --release --locked --manifest-path "%MANIFEST%" --target-dir "%PROVIDER_TARGET%"
set "RC=%errorlevel%"
if not "%RC%"=="0" (
  echo    provider cargo build failed.
  exit /b 1
)

if not exist "%PROVIDER_EXE%" (
  echo    provider build reported success but the executable is missing: %PROVIDER_EXE%
  exit /b 1
)

if not exist "%DIST%" mkdir "%DIST%"
if errorlevel 1 (
  echo    cannot create output directory: %DIST%
  exit /b 1
)

copy /y "%PROVIDER_EXE%" "%DIST%\" >nul
if errorlevel 1 (
  echo    cannot copy provider executable to: %DIST%
  exit /b 1
)
if not exist "%DIST%\pudding-bgi-provider.exe" (
  echo    provider executable missing after copy: %DIST%\pudding-bgi-provider.exe
  exit /b 1
)

endlocal
exit /b 0
