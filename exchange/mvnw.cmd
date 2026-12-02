@echo off
setlocal
set "MAVEN_VERSION=3.9.11"
set "BASE_DIR=%~dp0"
set "MAVEN_HOME=%BASE_DIR%.mvn\apache-maven-%MAVEN_VERSION%"
set "MAVEN_CMD=%MAVEN_HOME%\bin\mvn.cmd"

if not exist "%MAVEN_CMD%" (
  echo Maven %MAVEN_VERSION% not found; downloading the local wrapper distribution...
  powershell -NoProfile -ExecutionPolicy Bypass -Command ^
    "$ErrorActionPreference='Stop';" ^
    "$root='%BASE_DIR%.mvn';" ^
    "$zip=Join-Path $root 'apache-maven-%MAVEN_VERSION%-bin.zip';" ^
    "New-Item -ItemType Directory -Force -Path $root | Out-Null;" ^
    "Invoke-WebRequest -Uri 'https://archive.apache.org/dist/maven/maven-3/3.9.11/binaries/apache-maven-3.9.11-bin.zip' -OutFile $zip;" ^
    "Expand-Archive -LiteralPath $zip -DestinationPath $root -Force;" ^
    "Remove-Item -LiteralPath $zip"
  if errorlevel 1 exit /b 1
)

call "%MAVEN_CMD%" %*
exit /b %ERRORLEVEL%
