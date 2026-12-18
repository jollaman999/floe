@echo off
rem Runs once at the end of the unattended install (dockur/windows /oem).
rem The VM is a throwaway recording rig: no firewall, and the agent that
rem plays the demo's input starts at every logon.
netsh advfirewall set allprofiles state off
set STARTUP=%ProgramData%\Microsoft\Windows\Start Menu\Programs\StartUp
> "%STARTUP%\floe-agent.cmd" echo @echo off
>> "%STARTUP%\floe-agent.cmd" echo powershell -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File \\host.lan\Data\agent.ps1
