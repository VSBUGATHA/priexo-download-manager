; Priexo NSIS installer hooks (included by Tauri's NSIS template).
; Registers the browser native messaging host and the magnet: link handler for the
; current user, and removes them again on uninstall.

; The browser keeps the native messaging host running while the extension is connected, which
; locks priexo-native-host.exe. Stop it before files are replaced or removed; the extension
; reconnects on its own afterwards. Copies moved aside by an earlier update (see below) go too.
!macro PRIEXO_STOP_HOST
  DetailPrint "Stopping the browser helper..."
  nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM priexo-native-host.exe'
  Sleep 300
  Delete "$INSTDIR\priexo-native-host.old*.exe"
!macroend

; The extension starts the host again with its next message, often before the installer gets
; to the file, and writing it then fails ("Error opening file for writing"). Windows lets a
; running program be renamed, so a host that is still there is moved aside and the new one is
; written under its name. The moved copy is deleted by the next update or uninstall.
!macro PRIEXO_FREE_HOST_FILE
  ClearErrors
  Delete "$INSTDIR\priexo-native-host.exe"
  ${If} ${Errors}
    StrCpy $R9 0
    ${Do}
      IntOp $R9 $R9 + 1
    ${LoopWhile} ${FileExists} "$INSTDIR\priexo-native-host.old$R9.exe"
    DetailPrint "The browser helper is in use; moving it aside."
    Rename "$INSTDIR\priexo-native-host.exe" "$INSTDIR\priexo-native-host.old$R9.exe"
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREINSTALL
  DetailPrint "Stopping running Priexo Download Manager instances..."
  nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM priexo.exe'
  !insertmacro PRIEXO_STOP_HOST
  !insertmacro PRIEXO_FREE_HOST_FILE
!macroend

!macro NSIS_HOOK_POSTINSTALL
  DetailPrint "Registering browser integration..."
  CreateDirectory "$APPDATA\PRIEXO"
  ClearErrors
  FileOpen $0 "$APPDATA\PRIEXO\app-path" w
  ${IfNot} ${Errors}
    FileWrite $0 "$INSTDIR\priexo.exe"
    FileClose $0
  ${EndIf}
  nsExec::ExecToLog '"$INSTDIR\priexo-native-host.exe" register'
  ${If} ${FileExists} "$INSTDIR\extension\Setup-PRIEXO-Extension.ps1"
    DetailPrint "Registering Windows browser extension keys..."
    nsExec::ExecToLog '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -File "$INSTDIR\extension\Setup-PRIEXO-Extension.ps1" -RegisterOnly -AppPath "$INSTDIR\priexo.exe" -NoPause'
  ${EndIf}
  WriteRegStr HKCU "Software\Classes\magnet" "" "URL:Magnet link"
  WriteRegStr HKCU "Software\Classes\magnet" "URL Protocol" ""
  WriteRegStr HKCU "Software\Classes\magnet\DefaultIcon" "" "$INSTDIR\priexo.exe,0"
  WriteRegStr HKCU "Software\Classes\magnet\shell\open\command" "" '"$INSTDIR\priexo.exe" "%1"'
  Delete "$APPDATA\PRIEXO\skip-extension-prompt"
  ClearErrors
  FileOpen $0 "$APPDATA\PRIEXO\extension-prompt-pending" w
  ${IfNot} ${Errors}
    FileWrite $0 "1"
    FileClose $0
  ${EndIf}

  ${IfNot} ${Silent}
  ${AndIf} $PassiveMode <> 1
    MessageBox MB_YESNO|MB_ICONQUESTION \
      "Priexo Download Manager installation is complete.$\r$\n$\r$\nWould you like to add the Priexo Download Manager extension to your browser now?" \
      IDNO _priexo_skip_ext_prompt
    ${If} ${FileExists} "$INSTDIR\extension\Install-Offline-Extension.cmd"
      SetOutPath "$INSTDIR\extension"
      ExecShell "open" "$INSTDIR\extension\Install-Offline-Extension.cmd" '-AppPath "$INSTDIR\priexo.exe"'
      SetOutPath "$INSTDIR"
    ${EndIf}
    _priexo_skip_ext_prompt:
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  DetailPrint "Stopping running Priexo Download Manager instances..."
  nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM priexo.exe'
  DetailPrint "Removing browser integration..."
  ${If} ${FileExists} "$INSTDIR\extension\Setup-PRIEXO-Extension.ps1"
    nsExec::ExecToLog '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -File "$INSTDIR\extension\Setup-PRIEXO-Extension.ps1" -Unregister -NoPause'
  ${EndIf}
  nsExec::ExecToLog '"$INSTDIR\priexo-native-host.exe" unregister'
  !insertmacro PRIEXO_STOP_HOST
  ; Only remove the magnet handler if it still points at this installation.
  ReadRegStr $0 HKCU "Software\Classes\magnet\shell\open\command" ""
  StrCmp $0 '"$INSTDIR\priexo.exe" "%1"' 0 +2
    DeleteRegKey HKCU "Software\Classes\magnet"
!macroend
