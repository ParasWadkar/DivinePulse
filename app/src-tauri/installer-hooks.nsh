; Native messaging registration, run as part of install and uninstall.
;
; Without this the app installs fine and the extension does nothing: a
; browser will not launch a native messaging host that is not registered
; under its own key in HKCU, so every download would fall back to the
; browser's own downloader with no visible error anywhere. Registration is
; therefore part of installing, not a thing to tell people to run afterwards.
;
; The work itself is `idm.exe --install-host`, which is the same path the
; developer build uses. The installer only supplies the arguments, so there
; is one implementation of the registry layout rather than two that drift.

; The extension id, pinned by the keypair in extension/keys/ and embedded in
; the built manifest. A Chromium browser checks it before it will start the
; host at all, which is why it is passed rather than left open.
;
; make-installer.ps1 fails the build if this disagrees with
; extension/keys/chromium.pub.txt, so regenerating the key cannot silently
; ship an installer that registers an id no browser will ever present.
!define IDM_EXTENSION_ID "epjaomgmiimpmbipmfbnloinhaehdaie"

; A browser with the extension keeps idm-host.exe running for as long as it is
; open, and Windows will not write over a program that is running. It will
; rename one, so the old copy is moved out of the way and the browser goes on
; using it until it next starts. Without this an update stops halfway to ask
; about a file nobody has heard of. idm.exe the same, for anybody with it open
; in a terminal.
!macro IDM_SET_ASIDE NAME
  Delete "$INSTDIR\${NAME}.old"
  Rename "$INSTDIR\${NAME}" "$INSTDIR\${NAME}.old"
!macroend

; Magnet links. A browser asks Windows which program they belong to and offers
; to open that one, so this covers every browser at once, with or without the
; extension.
;
; Said in two places. The first makes DivinePulse one of the programs a person
; can choose in Windows' settings, and is always right to say. The second is what
; Windows goes by when nobody has chosen, and is only taken when it is free or
; already ours: somebody whose magnet links open in another program did not
; install this one to change that.
!define IDM_CAPABILITIES "Software\Divine\DivinePulse\Capabilities"
!define IDM_MAGNET_COMMAND '"$INSTDIR\divinepulse.exe" "%1"'

!macro IDM_LINK_CLASS KEY
  WriteRegStr HKCU "Software\Classes\${KEY}" "" "URL:Magnet link"
  WriteRegStr HKCU "Software\Classes\${KEY}" "URL Protocol" ""
  WriteRegStr HKCU "Software\Classes\${KEY}\DefaultIcon" "" '"$INSTDIR\divinepulse.exe",0'
  WriteRegStr HKCU "Software\Classes\${KEY}\shell\open\command" "" '${IDM_MAGNET_COMMAND}'
!macroend

; Links are remembered by the shell until it is told that they changed.
!macro IDM_LINKS_CHANGED
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro IDM_SET_ASIDE "idm-host.exe"
  !insertmacro IDM_SET_ASIDE "idm.exe"
  ClearErrors
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; Whatever is still running stays until the next install clears it.
  Delete "$INSTDIR\idm-host.exe.old"
  Delete "$INSTDIR\idm.exe.old"
  ClearErrors

  !insertmacro IDM_LINK_CLASS "DivinePulse.Magnet"
  WriteRegStr HKCU "${IDM_CAPABILITIES}" "ApplicationName" "DivinePulse"
  WriteRegStr HKCU "${IDM_CAPABILITIES}" "ApplicationDescription" "A fast, resumable download manager."
  WriteRegStr HKCU "${IDM_CAPABILITIES}\URLAssociations" "magnet" "DivinePulse.Magnet"
  WriteRegStr HKCU "Software\RegisteredApplications" "DivinePulse" "${IDM_CAPABILITIES}"
  ; HKCR is this user's and the machine's together, which is what a link opens by.
  ReadRegStr $0 HKCR "magnet\shell\open\command" ""
  ${If} $0 == ""
  ${OrIf} $0 == '${IDM_MAGNET_COMMAND}'
    !insertmacro IDM_LINK_CLASS "magnet"
  ${EndIf}
  !insertmacro IDM_LINKS_CHANGED
  ClearErrors

  DetailPrint "Registering the browser connector..."

  ; --all-browsers writes the key for every browser in the table, not only
  ; the ones installed now. The alternative leaves someone who installs
  ; Firefox next month with an extension that silently does nothing and no
  ; way to fix it short of a command line, and the cost of the other
  ; direction is an unused registry key. Uninstall removes them all.
  nsExec::ExecToLog '"$INSTDIR\idm.exe" --install-host --all-browsers --extension-id ${IDM_EXTENSION_ID}'
  Pop $0

  ; Not fatal. A failed registration means the extension cannot reach the
  ; app, which is worth saying plainly, but the app itself is installed and
  ; works on its own, so rolling the install back would be the worse answer.
  ${If} $0 != 0
    DetailPrint "Could not register the browser connector (code $0)."
    DetailPrint "Run this afterwards to retry:"
    DetailPrint "  $INSTDIR\idm.exe --install-host --all-browsers --extension-id ${IDM_EXTENSION_ID}"
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ReadRegStr $0 HKCU "Software\Classes\magnet\shell\open\command" ""
  ${If} $0 == '${IDM_MAGNET_COMMAND}'
    DeleteRegKey HKCU "Software\Classes\magnet"
  ${EndIf}
  DeleteRegKey HKCU "Software\Classes\DivinePulse.Magnet"
  DeleteRegValue HKCU "Software\RegisteredApplications" "DivinePulse"
  DeleteRegKey HKCU "${IDM_CAPABILITIES}"
  !insertmacro IDM_LINKS_CHANGED
  ClearErrors

  ; Before the files go, because this needs idm.exe to still be there.
  ; Leaving the keys behind would point every browser at a path that no
  ; longer exists, and a browser that tries to start a missing host reports
  ; nothing the user can act on.
  DetailPrint "Removing the browser connector..."
  nsExec::ExecToLog '"$INSTDIR\idm.exe" --uninstall-host'
  Pop $0
  Delete "$INSTDIR\idm-host.exe.old"
  Delete "$INSTDIR\idm.exe.old"
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
!macroend
