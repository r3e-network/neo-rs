@echo off
REM Neo N3 node metrics benchmark (Windows).
REM
REM Samples the metrics listener of a running neo-node for BENCHMARK_DURATION
REM seconds and prints a summary. Override the defaults through the
REM environment:
REM   set BENCHMARK_DURATION=3600
REM   set SAMPLE_INTERVAL=10
REM   set METRICS_URL=http://127.0.0.1:9090
REM
REM The node itself must already be running with an enabled
REM [telemetry.metrics] section (or --health-port). Python 3.8+ is required;
REM the scripts use the standard library only.

setlocal
cd /d "%~dp0..\.."

if "%BENCHMARK_DURATION%"=="" set BENCHMARK_DURATION=86400
if "%SAMPLE_INTERVAL%"=="" set SAMPLE_INTERVAL=10
if "%METRICS_URL%"=="" set METRICS_URL=http://127.0.0.1:9090

echo ========================================
echo Neo N3 node metrics benchmark
echo ========================================
echo Listener:        %METRICS_URL%
echo Duration:        %BENCHMARK_DURATION% seconds (%BENCHMARK_DURATION%/3600 hours)
echo Sample interval: %SAMPLE_INTERVAL% seconds
echo.

where python >nul 2>&1
if errorlevel 1 (
    echo [ERROR] Python not found in PATH; install Python 3.8 or later
    exit /b 1
)

echo Collecting samples. Press Ctrl+C to stop early; the samples taken so far are kept.
python scripts\benchmark\collect_metrics.py --url "%METRICS_URL%" --duration %BENCHMARK_DURATION% --interval %SAMPLE_INTERVAL%
if errorlevel 1 (
    echo [ERROR] Metrics collection failed
    exit /b 1
)

echo.
python scripts\benchmark\analyze_results.py
if errorlevel 1 (
    echo [ERROR] Analysis failed
    exit /b 1
)

echo.
echo Results:
echo   logs\benchmark\metrics_history.json   raw samples
echo   logs\benchmark\benchmark_summary.json summary
exit /b 0
