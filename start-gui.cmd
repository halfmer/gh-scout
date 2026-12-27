@echo off
setlocal
cd /d "%~dp0"
title gh-scout GUI launcher

rem ASCII only + CRLF. Do NOT add non-ASCII text or switch code page here:
rem cmd.exe mis-parses UTF-8 batch files after chcp 65001.

if not exist "%~dp0gh-scout.exe" (
  echo [gh-scout] gh-scout.exe not found in "%~dp0".
  echo [gh-scout] Build it first: cargo build --release --locked
  pause
  exit /b 1
)

rem If GITHUB_TOKEN is set in your environment it is used automatically.
echo [gh-scout] Starting local GUI at http://127.0.0.1:3789/ (default browser will open).
echo [gh-scout] Keep the "gh-scout GUI server" window open while using the page.
echo [gh-scout] Closing that window stops the local service; the page will then report that it cannot connect.
rem Start the local web UI (127.0.0.1 only) in its own titled console window.
start "gh-scout GUI server - keep this window open" "%~dp0gh-scout.exe" --gui

endlocal
exit /b 0
