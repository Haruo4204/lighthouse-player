; How the installer and the uninstaller look. Tauri's own script does the work:
; it includes this file as its `installerHooks`, before it places its pages.
; The page macros below take the place of the standard ones, so every page is
; one picture (see art.mjs) with a few controls on it. What is installed, silent
; and passive installs, updates and the uninstall steps stay Tauri's.
;
; Sizes are for a screen at 100 % and are scaled to the real one.

!define LOOK "${TAURIDIR}\..\packaging\windows\installer"
!define LOOK_WIDTH 760
!define LOOK_HEIGHT 460
!define LOOK_ROOM 101012   ; the flat part of the picture
!define LOOK_ROOM_BGR 0x121010

!define MUI_CUSTOMFUNCTION_GUIINIT LookStart
!define MUI_CUSTOMFUNCTION_UNGUIINIT un.LookStart
AutoCloseWindow true
ShowInstDetails nevershow
ShowUninstDetails nevershow

Var LookDpi
Var LookWidth
Var LookHeight
Var LookText       ; fonts
Var LookStrong
Var LookPage       ; the page's dialog
Var LookPicture
Var LookFolder
Var LookChoice     ; the page's check box
Var LookUpdate     ; $UpdateMode and $PassiveMode while the reinstall page is passed by
Var LookPassive

!macro LookScale value out
  IntOp ${out} ${value} * $LookDpi
  IntOp ${out} ${out} / 96
!macroend

!macro LookPlace control x y width height
  !insertmacro LookScale ${x} $1
  !insertmacro LookScale ${y} $2
  !insertmacro LookScale ${width} $3
  !insertmacro LookScale ${height} $4
  System::Call 'user32::MoveWindow(p ${control}, i r1, i r2, i r3, i r4, i 1)'
!macroend

; A new page. A control goes behind the ones made before it, so the picture is
; made last, by LookShow. Its words are read out from `text`.
!macro LookCreate un name
  nsDialogs::Create 1018
  Pop $LookPage
  SetCtlColors $LookPage "" ${LOOK_ROOM}
  Push ${name}
  Call ${un}LookDraw
!macroend

!macro LookShow text
  ${NSD_CreateBitmap} 0 0 $LookWidth $LookHeight "${text}"
  Pop $0
  SendMessage $0 0x172 0 $LookPicture ; STM_SETIMAGE
  ; Enter goes on from the start; the first Tab goes to the page.
  GetDlgItem $0 $HWNDPARENT 1
  ${NSD_SetFocus} $0
  nsDialogs::Show
!macroend

; When the work is done, NSIS leaves the window without a way to close it.
!macro LookClosable
  GetDlgItem $0 $HWNDPARENT 2
  EnableWindow $0 1
  System::Call 'user32::GetSystemMenu(p $HWNDPARENT, i 0)p.r0'
  System::Call 'user32::EnableMenuItem(p r0, i 0xF060, i 0)'
!macroend

; The words of a button whose shape is part of the picture. The whole shape can
; be clicked, and the words are a control of their own for the Tab key.
!macro LookButton x width text color back action
  ${NSD_CreateLink} 0 0 10 10 "${text}"
  Pop $0
  SetCtlColors $0 ${color} ${back}
  SendMessage $0 ${WM_SETFONT} $LookStrong 0
  ${NSD_OnClick} $0 ${action}
  !insertmacro LookPlace $0 ${x} 302 ${width} 50
  ; How much room the words need
  System::Call 'user32::GetDC(p r0)p.r7'
  System::Call 'gdi32::SelectObject(p r7, p $LookStrong)'
  System::Call '*(i, i)p.r9'
  StrLen $6 "${text}"
  System::Call 'gdi32::GetTextExtentPoint32W(p r7, w "${text}", i r6, p r9)'
  System::Call 'user32::ReleaseDC(p r0, p r7)'
  System::Call '*$9(i.r5, i.r6)'
  System::Free $9
  IntOp $7 $3 - $5
  IntOp $7 $7 / 2
  IntOp $7 $7 + $1
  IntOp $8 $4 - $6
  IntOp $8 $8 / 2
  IntOp $8 $8 + $2
  System::Call 'user32::MoveWindow(p r0, i r7, i r8, i r5, i r6, i 1)'

  ${NSD_CreateLabel} 0 0 10 10 ""
  Pop $0
  SetCtlColors $0 "" ${back}
  ${NSD_AddStyle} $0 ${SS_NOTIFY}
  ${NSD_OnClick} $0 ${action}
  !insertmacro LookPlace $0 ${x} 302 ${width} 50
  IntOp $5 $3 - 1
  IntOp $6 $4 - 1
  System::Call 'gdi32::CreateRoundRectRgn(i 2, i 2, i r5, i r6, i r4, i r4)p.r7'
  System::Call 'user32::SetWindowRgn(p r0, p r7, i 1)'
!macroend

; A path that may be too long for its place
!macro LookPath
  System::Call 'shlwapi::PathCompactPathExW(w.r0, w "$INSTDIR", i 46, i 0)'
!macroend

!macro LookLine kind x y width text color
  ${NSD_Create${kind}} 0 0 10 10 "${text}"
  Pop $0
  SetCtlColors $0 ${color} ${LOOK_ROOM}
  SendMessage $0 ${WM_SETFONT} $LookText 0
  !insertmacro LookPlace $0 ${x} ${y} ${width} 20
!macroend

; Only the box is Windows' own, in its dark form; its text could not be colored.
!macro LookCheckBox un text checked
  ${NSD_CreateCheckBox} 0 0 10 10 "${text}"
  Pop $LookChoice
  System::Call 'uxtheme::SetWindowTheme(p $LookChoice, w "DarkMode_Explorer", p 0)'
  SetCtlColors $LookChoice "" ${LOOK_ROOM}
  !insertmacro LookPlace $LookChoice 57 385 15 18
  ${NSD_SetState} $LookChoice ${checked}
  !insertmacro LookLine Label 80 384 300 "${text}" C6CAD4
  ${NSD_AddStyle} $0 ${SS_NOTIFY}
  ${NSD_OnClick} $0 ${un}LookToggle
!macroend

!macro LookFunctions un
Function ${un}LookStart
  InitPluginsDir
  SetOutPath $PLUGINSDIR
  File "${LOOK}\night.png"
  File "${LOOK}\geist-medium.ttf"
  File "${LOOK}\geist-strong.ttf"
  !if "${un}" == ""
    File "${LOOK}\welcome.png"
    File "${LOOK}\installing.png"
    File "${LOOK}\ready.png"
  !else
    File "${LOOK}\remove.png"
    File "${LOOK}\removing.png"
    File "${LOOK}\removed.png"
  !endif
  System::Store "S"
  System::Call 'gdi32::AddFontResourceExW(w "$PLUGINSDIR\geist-medium.ttf", i 0x10, p 0)'
  System::Call 'gdi32::AddFontResourceExW(w "$PLUGINSDIR\geist-strong.ttf", i 0x10, p 0)'
  System::Call '*(i 1, p 0, i 0, i 0)p.r0'
  System::Call 'gdiplus::GdiplusStartup(*p .r1, p r0, p 0)'
  System::Free $0

  System::Call 'user32::GetDpiForWindow(p $HWNDPARENT)i.s'
  Pop $LookDpi
  ${If} $LookDpi = 0
  ${OrIf} $LookDpi == "error"
    StrCpy $LookDpi 96
  ${EndIf}
  !insertmacro LookScale ${LOOK_WIDTH} $LookWidth
  !insertmacro LookScale ${LOOK_HEIGHT} $LookHeight
  !insertmacro LookScale -14 $0
  System::Call 'gdi32::CreateFontW(i r0, i 0, i 0, i 0, i 400, i 0, i 0, i 0, i 1, i 0, i 0, i 5, i 0, w "Lighthouse Geist")p.s'
  Pop $LookText
  !insertmacro LookScale -16 $0
  System::Call 'gdi32::CreateFontW(i r0, i 0, i 0, i 0, i 400, i 0, i 0, i 0, i 1, i 0, i 0, i 5, i 0, w "Lighthouse Geist Strong")p.s'
  Pop $LookStrong

  ; A title bar in the color of the page, without its text and icon.
  SetCtlColors $HWNDPARENT "" ${LOOK_ROOM}
  System::Call 'dwmapi::DwmSetWindowAttribute(p $HWNDPARENT, i 20, *i 1, i 4)'
  System::Call 'dwmapi::DwmSetWindowAttribute(p $HWNDPARENT, i 35, *i ${LOOK_ROOM_BGR}, i 4)'
  System::Call '*(i 3, i 3)p.r0'
  System::Call 'uxtheme::SetWindowThemeAttribute(p $HWNDPARENT, i 1, p r0, i 8)'
  System::Free $0

  ; The standard controls go out of sight. Next and Cancel still answer Enter
  ; and Escape from there.
  System::Call 'user32::GetWindow(p $HWNDPARENT, i 5)p.r0' ; first child
  ${DoWhile} $0 P<> 0
    System::Call 'user32::GetDlgCtrlID(p r0)i.r1'
    ${If} $1 <> 1018
      System::Call 'user32::SetWindowPos(p r0, p 0, i -4000, i -4000, i 0, i 0, i 0x15)'
      ${NSD_RemoveStyle} $0 ${WS_TABSTOP}
    ${EndIf}
    System::Call 'user32::GetWindow(p r0, i 2)p.r0'
  ${Loop}

  System::Call '*(i, i, i, i)p.r9'
  System::Call 'user32::GetWindowRect(p $HWNDPARENT, p r9)'
  System::Call '*$9(i.r1, i.r2, i.r3, i.r4)'
  System::Call 'user32::GetClientRect(p $HWNDPARENT, p r9)'
  System::Call '*$9(i, i, i.r5, i.r6)'
  IntOp $3 $3 - $1
  IntOp $3 $3 - $5
  IntOp $3 $3 + $LookWidth
  IntOp $4 $4 - $2
  IntOp $4 $4 - $6
  IntOp $4 $4 + $LookHeight
  System::Call 'user32::SystemParametersInfoW(i 48, i 0, p r9, i 0)' ; the screen without the taskbar
  !ifdef LOOK_PREVIEW
    System::Call '*$9(i ${LOOK_PREVIEW})'
  !endif
  System::Call '*$9(i.r1, i.r2, i.r5, i.r6)'
  !ifdef LOOK_PREVIEW
    IntOp $5 $1 + 1900
  !endif
  System::Free $9
  IntOp $1 $1 + $5
  IntOp $1 $1 - $3
  IntOp $1 $1 / 2
  IntOp $2 $2 + $6
  IntOp $2 $2 - $4
  IntOp $2 $2 / 2
  System::Call 'user32::SetWindowPos(p $HWNDPARENT, p 0, i r1, i r2, i r3, i r4, i 0x34)'
  GetDlgItem $0 $HWNDPARENT 1018
  System::Call 'user32::MoveWindow(p r0, i 0, i 0, i $LookWidth, i $LookHeight, i 0)'
  System::Store "L"
FunctionEnd

; Puts the night and the words of a page into one bitmap of the right size.
Function ${un}LookDraw
  Exch $0
  System::Store "S"
  StrCpy $5 $0
  System::Call 'gdiplus::GdipCreateBitmapFromScan0(i $LookWidth, i $LookHeight, i 0, i 0x26200A, p 0, *p .r1)'
  System::Call 'gdiplus::GdipGetImageGraphicsContext(p r1, *p .r2)'
  System::Call 'gdiplus::GdipGraphicsClear(p r2, i 0xFF101012)'
  System::Call 'gdiplus::GdipSetInterpolationMode(p r2, i 7)'
  System::Call 'gdiplus::GdipSetPixelOffsetMode(p r2, i 4)'
  ${ForEach} $6 1 2 + 1
    ${If} $6 = 1
      StrCpy $7 "$PLUGINSDIR\night.png"
    ${Else}
      StrCpy $7 "$PLUGINSDIR\$5.png"
    ${EndIf}
    System::Call 'gdiplus::GdipCreateBitmapFromFile(w r7, *p .r3)'
    System::Call 'gdiplus::GdipDrawImageRectI(p r2, p r3, i 0, i 0, i $LookWidth, i $LookHeight)'
    System::Call 'gdiplus::GdipDisposeImage(p r3)'
  ${Next}
  System::Call 'gdiplus::GdipCreateHBITMAPFromBitmap(p r1, *p .s, i 0xFF101012)'
  Pop $LookPicture
  System::Call 'gdiplus::GdipDeleteGraphics(p r2)'
  System::Call 'gdiplus::GdipDisposeImage(p r1)'
  System::Store "L"
  Pop $0
FunctionEnd

Function ${un}LookNext
  Pop $0
  SendMessage $HWNDPARENT 0x408 1 0
FunctionEnd

Function ${un}LookToggle
  Pop $0
  ${NSD_GetState} $LookChoice $0
  ${If} $0 = ${BST_CHECKED}
    ${NSD_SetState} $LookChoice ${BST_UNCHECKED}
  ${Else}
    ${NSD_SetState} $LookChoice ${BST_CHECKED}
  ${EndIf}
FunctionEnd

; The page with the progress bar is Windows' own dialog.
Function ${un}LookWorking
  System::Store "S"
  FindWindow $8 "#32770" "" $HWNDPARENT
  SetCtlColors $8 "" ${LOOK_ROOM}
  System::Call 'user32::MoveWindow(p r8, i 0, i 0, i $LookWidth, i $LookHeight, i 0)'
  !if "${un}" == ""
    Push installing
  !else
    Push removing
  !endif
  Call ${un}LookDraw
  System::Call 'user32::CreateWindowExW(i 0, w "STATIC", w "", i 0x5400000E, i 0, i 0, i $LookWidth, i $LookHeight, p r8, p 0, p 0, p 0)p.r0'
  SendMessage $0 0x172 0 $LookPicture
  System::Call 'user32::SetWindowPos(p r0, p 1, i 0, i 0, i 0, i 0, i 0x13)'
  GetDlgItem $0 $8 1016 ; the list of details and its button
  ShowWindow $0 0
  GetDlgItem $0 $8 1027
  ShowWindow $0 0

  GetDlgItem $0 $8 1004
  System::Call 'uxtheme::SetWindowTheme(p r0, w " ", w " ")'
  System::Call 'user32::SetWindowLongW(p r0, i -20, i 0)'
  System::Call 'user32::GetWindowLongW(p r0, i -16)i.r1'
  IntOp $1 $1 | 1           ; smooth
  IntOp $1 $1 & 0xFF7FFFFF  ; without a border
  System::Call 'user32::SetWindowLongW(p r0, i -16, i r1)'
  SendMessage $0 0x409 0 0x77C8FF
  SendMessage $0 0x2001 0 0x302D2B
  !insertmacro LookPlace $0 57 306 300 5
  System::Call 'user32::SetWindowPos(p r0, p 0, i 0, i 0, i 0, i 0, i 0x37)'

  GetDlgItem $0 $8 1006
  SetCtlColors $0 8C909B ${LOOK_ROOM}
  SendMessage $0 ${WM_SETFONT} $LookText 0
  !insertmacro LookPlace $0 57 326 310 40
  System::Store "L"
FunctionEnd
!macroend

; ---------------------------------------------------------------- installer

!macroundef MUI_PAGE_WELCOME
!macro MUI_PAGE_WELCOME
  !undef MUI_PAGE_CUSTOMFUNCTION_PRE
  !insertmacro MUI_PAGE_INIT
  !insertmacro LookFunctions ""

  Function LookWelcome
    ${IfThen} $PassiveMode = 1 ${|} Abort ${|}
    !insertmacro LookCreate "" welcome
    !insertmacro LookButton 56 148 "Install" 101012 FFFFFF LookNext
    ; An installed copy is replaced where it is.
    Call GetPreviousInstallLocation
    ${If} $PreviousInstallDir == ""
      !insertmacro LookLine Link 57 378 110 "Change folder" E6E8EE
      ${NSD_OnClick} $0 LookChooseFolder
    ${Else}
      !insertmacro LookLine Label 57 378 300 "Your library and settings stay as they are." C6CAD4
    ${EndIf}
    !insertmacro LookPath
    !insertmacro LookLine Label 57 400 340 "$0" 8C909B
    StrCpy $LookFolder $0
    !insertmacro LookShow "Welcome. Lighthouse brings movies, shows and anime together in one place."
  FunctionEnd

  Function LookChooseFolder
    Pop $0
    nsDialogs::SelectFolderDialog "Where should Lighthouse go?" "$LOCALAPPDATA"
    Pop $0
    ${If} $0 != error
    ${AndIf} $0 != ""
      ; Always a folder of its own.
      ${GetFileName} $0 $1
      ${If} $1 != "${PRODUCTNAME}"
        StrCpy $1 $0 1 -1
        ${If} $1 == "\"
          StrCpy $0 $0 -1
        ${EndIf}
        StrCpy $0 "$0\${PRODUCTNAME}"
      ${EndIf}
      StrCpy $INSTDIR $0
      !insertmacro LookPath
      ${NSD_SetText} $LookFolder $0
    ${EndIf}
  FunctionEnd

  ; Next comes Tauri's page that asks what to do with an installed copy. An
  ; update answers it with "replace it", and shows nothing.
  Function LookWelcomeLeave
    StrCpy $LookUpdate "0$UpdateMode"
    StrCpy $LookPassive "0$PassiveMode"
    StrCpy $UpdateMode 1
    StrCpy $PassiveMode 1
  FunctionEnd

  Page custom LookWelcome LookWelcomeLeave
!macroend

!macroundef MUI_PAGE_DIRECTORY
!macro MUI_PAGE_DIRECTORY
  !undef MUI_PAGE_CUSTOMFUNCTION_PRE
  Function LookAfterReinstall
    ${If} $LookUpdate != ""
      IntOp $UpdateMode $LookUpdate + 0
      IntOp $PassiveMode $LookPassive + 0
    ${EndIf}
    Abort
  FunctionEnd
  Page custom LookAfterReinstall
!macroend

!macroundef MUI_PAGE_INSTFILES
!macro MUI_PAGE_INSTFILES
  Page instfiles "" LookWorking ""
!macroend

!macroundef MUI_PAGE_FINISH
!macro MUI_PAGE_FINISH
  !undef MUI_PAGE_CUSTOMFUNCTION_PRE
  Function LookReady
    ${IfThen} $PassiveMode = 1 ${|} Abort ${|}
    !insertmacro LookClosable
    !insertmacro LookCreate "" ready
    !insertmacro LookButton 56 196 "Open Lighthouse" 101012 FFFFFF LookNext
    !insertmacro LookCheckBox "" "Add a shortcut to the desktop" ${BST_CHECKED}
    !insertmacro LookShow "All set. Lighthouse is installed."
  FunctionEnd
  Function LookReadyLeave
    ${NSD_GetState} $LookChoice $0
    ${If} $0 = ${BST_CHECKED}
      Call CreateOrUpdateDesktopShortcut
    ${EndIf}
    Call RunMainBinary
  FunctionEnd
  Page custom LookReady LookReadyLeave
!macroend

; -------------------------------------------------------------- uninstaller

!macroundef MUI_UNPAGE_CONFIRM
!macro MUI_UNPAGE_CONFIRM
  !undef MUI_PAGE_CUSTOMFUNCTION_PRE
  !undef MUI_PAGE_CUSTOMFUNCTION_SHOW
  !undef MUI_PAGE_CUSTOMFUNCTION_LEAVE
  !insertmacro MUI_UNPAGE_INIT
  !insertmacro LookFunctions "un."

  Function un.LookRemove
    ${IfThen} $PassiveMode = 1 ${|} Abort ${|}
    !insertmacro LookCreate "un." remove
    !insertmacro LookButton 56 148 "Remove" 101012 FFFFFF un.LookNext
    !insertmacro LookButton 216 120 "Keep it" F4F6FA 1D1E23 un.LookKeep
    !insertmacro LookCheckBox "un." "Also delete my library and settings" $DeleteAppDataCheckboxState
    !insertmacro LookShow "Leaving? This removes Lighthouse from your computer."
  FunctionEnd
  Function un.LookRemoveLeave
    StrCpy $DeleteAppDataCheckbox $LookChoice
    Call un.ConfirmLeave
  FunctionEnd
  Function un.LookKeep
    Pop $0
    SendMessage $HWNDPARENT ${WM_CLOSE} 0 0
  FunctionEnd
  UninstPage custom un.LookRemove un.LookRemoveLeave
!macroend

!macroundef MUI_UNPAGE_INSTFILES
!macro MUI_UNPAGE_INSTFILES
  UninstPage instfiles "" un.LookWorking ""

  Function un.LookRemoved
    ${If} $PassiveMode = 1
    ${OrIf} $UpdateMode = 1
      Abort
    ${EndIf}
    !insertmacro LookClosable
    !insertmacro LookCreate "un." removed
    !insertmacro LookButton 56 128 "Close" 101012 FFFFFF un.LookNext
    !insertmacro LookShow "Goodbye. Lighthouse was removed."
  FunctionEnd
  UninstPage custom un.LookRemoved
!macroend

; The library is not where Tauri expects an app's data.
!macro NSIS_HOOK_POSTUNINSTALL
  !ifdef LIGHTHOUSE_UPSTREAM_ENGINE
    ${If} $UpdateMode <> 1
      Delete "$INSTDIR\libmpv-2.dll"
      RMDir "$INSTDIR"
    ${EndIf}
  !endif
  SetAutoClose true
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    SetShellVarContext current
    RMDir /r "$APPDATA\ChezHaruoCinema"
  ${EndIf}
!macroend
