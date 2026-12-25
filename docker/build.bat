@echo off
setlocal
set "ROOT=%~dp0.."
set "TAG=%~1"
if "%TAG%"=="" set "TAG=latest"
docker build -f "%ROOT%\docker\Dockerfile" -t "rcode:%TAG%" "%ROOT%"
endlocal
