; The app itself writes and removes its Explorer menu (see src/explorer.rs).

!macro NSIS_HOOK_POSTINSTALL
  ExecWait '"$INSTDIR\${MAINBINARYNAME}.exe" --register'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ExecWait '"$INSTDIR\${MAINBINARYNAME}.exe" --unregister'
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; Forget the "menu off" choice only when the user also asks to delete the app data.
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    DeleteRegKey HKCU "Software\SkipIt\UltimateConvertor"
    DeleteRegKey /ifempty HKCU "Software\SkipIt"
  ${EndIf}
!macroend
