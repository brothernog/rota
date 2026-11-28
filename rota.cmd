@echo off
rem Starts the ROTA launcher (launcher\rota.py). Needs Python 3.10+ with tkinter (python.org installer).
rem The py launcher first: the Microsoft Store stub named pythonw may come first on PATH.
cd /d "%~dp0"
where pyw >nul 2>nul && (start "" pyw -3 -I "%~dp0launcher\rota.py" %* & exit /b)
where pythonw >nul 2>nul && (start "" pythonw -I "%~dp0launcher\rota.py" %* & exit /b)
echo Python 3 was not found. Install it from https://www.python.org/downloads/ (tick "tcl/tk"), then run this again.
pause
