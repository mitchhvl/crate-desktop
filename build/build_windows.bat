@echo off
setlocal

set ROOT=%~dp0..
cd /d "%ROOT%"

set VENV=.venv
if not exist "%VENV%" (
    echo No virtualenv found at %VENV% - run install.sh / pip install first.
    exit /b 1
)

set PY=%VENV%\Scripts\python.exe
set PIP=%VENV%\Scripts\pip.exe

%PY% -c "import PyInstaller" 2>NUL
if errorlevel 1 (
    echo Installing PyInstaller...
    "%PIP%" install pyinstaller
)

"%PY%" -c "from app.__main__ import ensure_icon; ensure_icon()"

if exist build\build rmdir /s /q build\build
if exist dist rmdir /s /q dist

"%VENV%\Scripts\pyinstaller.exe" build\crate.spec --clean --distpath dist --workpath build\build
if errorlevel 1 exit /b 1

echo.
echo Build complete: dist\Crate\Crate.exe
endlocal
