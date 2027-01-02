!define LIGHTHOUSE_UPSTREAM_ENGINE
!include "${TAURIDIR}\..\packaging\windows\installer\look.nsh"

!macro NSIS_HOOK_PREINSTALL
  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  File /oname=Get-UpstreamLibmpv.ps1 "${LOOK}\Get-UpstreamLibmpv.ps1"
  File /oname=libmpv-provenance.json "${LOOK}\..\libmpv-provenance.json"
  nsExec::ExecToStack /TIMEOUT=240000 '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\Get-UpstreamLibmpv.ps1" -InstalledDll "$INSTDIR\libmpv-2.dll" -Stage "$PLUGINSDIR"'
  Pop $0
  Pop $1
  ${If} $0 != "0"
    FileOpen $2 "$TEMP\Lighthouse-libmpv-install.log" w
    FileWrite $2 "Playback library setup failed ($0): $1$\r$\n"
    FileClose $2
    MessageBox MB_ICONSTOP|MB_OK "Lighthouse could not download or verify the playback library. Check your connection and try again." /SD IDOK
    SetErrorLevel 1
    Abort
  ${EndIf}
  SetOutPath "$INSTDIR"
!macroend

!macro NSIS_HOOK_POSTINSTALL
  nsExec::ExecToStack /TIMEOUT=240000 '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\Get-UpstreamLibmpv.ps1" -InstalledDll "$INSTDIR\libmpv-2.dll" -Stage "$PLUGINSDIR" -Install'
  Pop $0
  Pop $1
  ${If} $0 != "0"
    FileOpen $2 "$TEMP\Lighthouse-libmpv-install.log" w
    FileWrite $2 "Playback library install failed ($0): $1$\r$\n"
    FileClose $2
    MessageBox MB_ICONSTOP|MB_OK "Lighthouse could not install or verify the playback library. Try running the installer again." /SD IDOK
    SetErrorLevel 1
    Abort
  ${EndIf}
!macroend
