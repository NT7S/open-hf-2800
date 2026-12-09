@echo off
REM Fallback only: ohf-gui can start rigctld for you (Setup > 3. CAT & PTT >
REM "Start rigctld for me", preset "FlexRadio SmartSDR CAT (TCP)").
REM
REM Lives in the hamlib folder next to rigctld.exe. This starts Hamlib rigctld for a FlexRadio on SmartSDR CAT TCP port 60000
REM and listens on 127.0.0.1:4532. Leave this window open while operating.
REM If your SmartSDR CAT port is not 60000, change it below.
REM Close WSJT-X first, or give it its own CAT port, so the two do not share 60000.
title rigctld - FlexRadio SmartSDR CAT (127.0.0.1:60000 to port 4532)
cd /d "%~dp0"
"%~dp0rigctld.exe" -m 2036 -r 127.0.0.1:60000 -t 4532 -T 127.0.0.1 -vv
echo.
echo rigctld stopped (exit code %ERRORLEVEL%).
pause
