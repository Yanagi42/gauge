@echo off
if exist "%~dp0gauge-cli.exe" goto :run_root
if exist "%~dp0rust\target\release\gauge-cli.exe" goto :run_dev
echo gauge-cli.exe not found. Build with `cargo build --release` inside rust\ and copy target\release\gauge-cli.exe to the Gauge directory. 1>&2
exit /b 1

:run_root
"%~dp0gauge-cli.exe" %*
exit /b %ERRORLEVEL%

:run_dev
"%~dp0rust\target\release\gauge-cli.exe" %*
exit /b %ERRORLEVEL%
