Unicode true
RequestExecutionLevel user
ManifestDPIAware true
SetCompressor /SOLID lzma
; A file that cannot be written must stop Setup. By default a silent Setup skips it and exits 0.
AllowSkipFiles off

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"

!ifndef VERSION
  !error "VERSION must be supplied by scripts/package.ps1"
!endif
!ifndef STAGE_DIR
  !error "STAGE_DIR must point at the prepared SSDownload package directory"
!endif
!ifndef OUTPUT_FILE
  !define OUTPUT_FILE "SSDownload-${VERSION}-Setup.exe"
!endif
!ifdef SIGN_SCRIPT
  !uninstfinalize 'powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "${SIGN_SCRIPT}" -Path "%1" ${SIGN_ARGS}' = 0
!endif

!define PRODUCT_NAME "SSDownload"
!define PRODUCT_PUBLISHER "SSDownload Project"
!define PRODUCT_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\SSDownload"
!define RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"

Name "${PRODUCT_NAME} ${VERSION}"
OutFile "${OUTPUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\SSDownload"
InstallDirRegKey HKCU "${PRODUCT_KEY}" "InstallLocation"
ShowInstDetails show
ShowUninstDetails show

VIProductVersion "${VERSION}.0"
VIAddVersionKey /LANG=1033 "ProductName" "SSDownload"
VIAddVersionKey /LANG=1033 "CompanyName" "SSDownload Project"
VIAddVersionKey /LANG=1033 "FileDescription" "SSDownload per-user installer"
VIAddVersionKey /LANG=1033 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "LegalCopyright" "Copyright (c) 2026 SSDownload contributors"
VIAddVersionKey /LANG=1055 "ProductName" "SSDownload"
VIAddVersionKey /LANG=1055 "CompanyName" "SSDownload Project"
VIAddVersionKey /LANG=1055 "FileDescription" "SSDownload kullanıcı başına yükleyici"
VIAddVersionKey /LANG=1055 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=1055 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=1055 "LegalCopyright" "Copyright (c) 2026 SSDownload contributors"

!define MUI_ABORTWARNING
!define MUI_ICON "${STAGE_DIR}\app.ico"
!define MUI_UNICON "${STAGE_DIR}\app.ico"
!define MUI_FINISHPAGE_RUN "$INSTDIR\ssdownload.exe"
!define MUI_FINISHPAGE_RUN_TEXT "$(FINISH_RUN_TEXT)"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "${STAGE_DIR}\LICENSE.txt"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_UNPAGE_FINISH

; The first language is the fallback for a Windows display language the installer does not
; have, so English comes first; a Windows in one of the other languages gets that language.
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Turkish"
!insertmacro MUI_LANGUAGE "Arabic"
!insertmacro MUI_LANGUAGE "Spanish"
!insertmacro MUI_LANGUAGE "PortugueseBR"
!insertmacro MUI_LANGUAGE "French"
!insertmacro MUI_LANGUAGE "German"
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "Indonesian"
!insertmacro MUI_LANGUAGE "Romanian"

LangString BRANDING_TEXT ${LANG_ENGLISH} "SSDownload ${VERSION} - per-user installation"
LangString BRANDING_TEXT ${LANG_TURKISH} "SSDownload ${VERSION} - kullanıcı başına kurulum"
LangString BRANDING_TEXT ${LANG_ARABIC} "SSDownload ${VERSION} - تثبيت لكل مستخدم"
LangString BRANDING_TEXT ${LANG_SPANISH} "SSDownload ${VERSION} - instalación por usuario"
LangString BRANDING_TEXT ${LANG_PORTUGUESEBR} "SSDownload ${VERSION} - instalação por usuário"
LangString BRANDING_TEXT ${LANG_FRENCH} "SSDownload ${VERSION} - installation pour l'utilisateur"
LangString BRANDING_TEXT ${LANG_GERMAN} "SSDownload ${VERSION} - Installation für den aktuellen Benutzer"
LangString BRANDING_TEXT ${LANG_SIMPCHINESE} "SSDownload ${VERSION} - 按用户安装"
LangString BRANDING_TEXT ${LANG_INDONESIAN} "SSDownload ${VERSION} - instalasi per pengguna"
LangString BRANDING_TEXT ${LANG_ROMANIAN} "SSDownload ${VERSION} - instalare pentru utilizator"
BrandingText "$(BRANDING_TEXT)"

LangString FINISH_RUN_TEXT ${LANG_ENGLISH} "Start SSDownload"
LangString FINISH_RUN_TEXT ${LANG_TURKISH} "SSDownload uygulamasını başlat"
LangString FINISH_RUN_TEXT ${LANG_ARABIC} "بدء تشغيل SSDownload"
LangString FINISH_RUN_TEXT ${LANG_SPANISH} "Iniciar SSDownload"
LangString FINISH_RUN_TEXT ${LANG_PORTUGUESEBR} "Iniciar o SSDownload"
LangString FINISH_RUN_TEXT ${LANG_FRENCH} "Démarrer SSDownload"
LangString FINISH_RUN_TEXT ${LANG_GERMAN} "SSDownload starten"
LangString FINISH_RUN_TEXT ${LANG_SIMPCHINESE} "启动 SSDownload"
LangString FINISH_RUN_TEXT ${LANG_INDONESIAN} "Jalankan SSDownload"
LangString FINISH_RUN_TEXT ${LANG_ROMANIAN} "Porniți SSDownload"
LangString SEC_CORE_NAME ${LANG_ENGLISH} "SSDownload (required)"
LangString SEC_CORE_NAME ${LANG_TURKISH} "SSDownload (gerekli)"
LangString SEC_CORE_NAME ${LANG_ARABIC} "SSDownload (مطلوب)"
LangString SEC_CORE_NAME ${LANG_SPANISH} "SSDownload (obligatorio)"
LangString SEC_CORE_NAME ${LANG_PORTUGUESEBR} "SSDownload (obrigatório)"
LangString SEC_CORE_NAME ${LANG_FRENCH} "SSDownload (requis)"
LangString SEC_CORE_NAME ${LANG_GERMAN} "SSDownload (erforderlich)"
LangString SEC_CORE_NAME ${LANG_SIMPCHINESE} "SSDownload（必需）"
LangString SEC_CORE_NAME ${LANG_INDONESIAN} "SSDownload (wajib)"
LangString SEC_CORE_NAME ${LANG_ROMANIAN} "SSDownload (obligatoriu)"
LangString SEC_AUTOSTART_NAME ${LANG_ENGLISH} "Start with Windows"
LangString SEC_AUTOSTART_NAME ${LANG_TURKISH} "Windows ile başlat"
LangString SEC_AUTOSTART_NAME ${LANG_ARABIC} "البدء مع Windows"
LangString SEC_AUTOSTART_NAME ${LANG_SPANISH} "Iniciar con Windows"
LangString SEC_AUTOSTART_NAME ${LANG_PORTUGUESEBR} "Iniciar com o Windows"
LangString SEC_AUTOSTART_NAME ${LANG_FRENCH} "Démarrer avec Windows"
LangString SEC_AUTOSTART_NAME ${LANG_GERMAN} "Mit Windows starten"
LangString SEC_AUTOSTART_NAME ${LANG_SIMPCHINESE} "随 Windows 启动"
LangString SEC_AUTOSTART_NAME ${LANG_INDONESIAN} "Mulai bersama Windows"
LangString SEC_AUTOSTART_NAME ${LANG_ROMANIAN} "Pornire odată cu Windows"
LangString ERR_INSTALL_DIR ${LANG_ENGLISH} "Choose an empty folder or an existing SSDownload installation folder. Other files will not be overwritten."
LangString ERR_INSTALL_DIR ${LANG_TURKISH} "Boş bir klasör veya mevcut SSDownload kurulum klasörünü seçin. Diğer dosyaların üzerine yazılmayacak."
LangString ERR_INSTALL_DIR ${LANG_ARABIC} "اختر مجلدًا فارغًا أو مجلد تثبيت SSDownload موجودًا. لن يتم الكتابة فوق الملفات الأخرى."
LangString ERR_INSTALL_DIR ${LANG_SPANISH} "Seleccione una carpeta vacía o una carpeta de instalación de SSDownload ya existente. No se sobrescribirán otros archivos."
LangString ERR_INSTALL_DIR ${LANG_PORTUGUESEBR} "Escolha uma pasta vazia ou a pasta de instalação existente do SSDownload. Outros arquivos não serão substituídos."
LangString ERR_INSTALL_DIR ${LANG_FRENCH} "Choisissez un dossier vide ou un dossier d'installation SSDownload existant. Les autres fichiers ne seront pas écrasés."
LangString ERR_INSTALL_DIR ${LANG_GERMAN} "Wählen Sie einen leeren Ordner oder einen vorhandenen SSDownload-Installationsordner. Andere Dateien werden nicht überschrieben."
LangString ERR_INSTALL_DIR ${LANG_SIMPCHINESE} "请选择一个空文件夹或现有的 SSDownload 安装文件夹。其他文件不会被覆盖。"
LangString ERR_INSTALL_DIR ${LANG_INDONESIAN} "Pilih folder kosong atau folder instalasi SSDownload yang sudah ada. File lain tidak akan ditimpa."
LangString ERR_INSTALL_DIR ${LANG_ROMANIAN} "Alegeți un dosar gol sau un dosar de instalare SSDownload existent. Celelalte fișiere nu vor fi suprascrise."
LangString ERR_WINDOWS_64 ${LANG_ENGLISH} "SSDownload requires 64-bit Windows 10 or 11."
LangString ERR_WINDOWS_64 ${LANG_TURKISH} "SSDownload, 64-bit Windows 10 veya 11 gerektirir."
LangString ERR_WINDOWS_64 ${LANG_ARABIC} "يتطلب SSDownload نظام Windows 10 أو 11 بمعمارية 64 بت."
LangString ERR_WINDOWS_64 ${LANG_SPANISH} "SSDownload requiere Windows 10 u 11 de 64 bits."
LangString ERR_WINDOWS_64 ${LANG_PORTUGUESEBR} "O SSDownload requer Windows 10 ou 11 de 64 bits."
LangString ERR_WINDOWS_64 ${LANG_FRENCH} "SSDownload nécessite Windows 10 ou 11 en 64 bits."
LangString ERR_WINDOWS_64 ${LANG_GERMAN} "SSDownload benötigt 64-Bit-Windows 10 oder 11."
LangString ERR_WINDOWS_64 ${LANG_SIMPCHINESE} "SSDownload 需要 64 位 Windows 10 或 11。"
LangString ERR_WINDOWS_64 ${LANG_INDONESIAN} "SSDownload memerlukan Windows 10 atau 11 64-bit."
LangString ERR_WINDOWS_64 ${LANG_ROMANIAN} "SSDownload necesită Windows 10 sau 11 pe 64 de biți."
LangString ERR_REGISTER_HOST ${LANG_ENGLISH} "The browser Native Messaging registration could not be created (exit code $0). Setup could not be completed."
LangString ERR_REGISTER_HOST ${LANG_TURKISH} "Tarayıcı Native Messaging kaydı oluşturulamadı (çıkış kodu $0). Kurulum tamamlanamadı."
LangString ERR_REGISTER_HOST ${LANG_ARABIC} "تعذّر إنشاء تسجيل Native Messaging الخاص بالمتصفح (رمز الخروج $0). تعذّر إكمال الإعداد."
LangString ERR_REGISTER_HOST ${LANG_SPANISH} "No se ha podido crear el registro de mensajería nativa del navegador (código de salida $0). No se ha podido completar la instalación."
LangString ERR_REGISTER_HOST ${LANG_PORTUGUESEBR} "Não foi possível criar o registro do Native Messaging no navegador (código de saída $0). A instalação não pôde ser concluída."
LangString ERR_REGISTER_HOST ${LANG_FRENCH} "L'enregistrement Native Messaging du navigateur n'a pas pu être créé (code de sortie $0). L'installation n'a pas pu être terminée."
LangString ERR_REGISTER_HOST ${LANG_GERMAN} "Die Native-Messaging-Registrierung für den Browser konnte nicht erstellt werden (Exitcode $0). Die Installation konnte nicht abgeschlossen werden."
LangString ERR_REGISTER_HOST ${LANG_SIMPCHINESE} "无法创建浏览器的 Native Messaging 注册（退出代码 $0）。安装程序无法完成。"
LangString ERR_REGISTER_HOST ${LANG_INDONESIAN} "Pendaftaran Native Messaging browser tidak dapat dibuat (kode keluar $0). Instalasi tidak dapat diselesaikan."
LangString ERR_REGISTER_HOST ${LANG_ROMANIAN} "Înregistrarea Native Messaging pentru browser nu a putut fi creată (cod de ieșire $0). Instalarea nu a putut fi finalizată."
LangString ERR_FILE_IN_USE ${LANG_ENGLISH} "Setup could not replace $R0 because a program is still using it. Close SSDownload and your web browser, then run Setup again."
LangString ERR_FILE_IN_USE ${LANG_TURKISH} "Kurulum, $R0 dosyasını değiştiremedi; bir program hâlâ kullanıyor. SSDownload'u ve tarayıcıyı kapatıp kurulumu yeniden çalıştırın."
LangString ERR_FILE_IN_USE ${LANG_ARABIC} "تعذّر على الإعداد استبدال $R0 لأن برنامجًا لا يزال يستخدمه. أغلق SSDownload والمتصفح ثم شغّل الإعداد مرة أخرى."
LangString ERR_FILE_IN_USE ${LANG_SPANISH} "La instalación no ha podido reemplazar $R0 porque un programa todavía lo está usando. Cierre SSDownload y el navegador, y vuelva a ejecutar la instalación."
LangString ERR_FILE_IN_USE ${LANG_PORTUGUESEBR} "A instalação não conseguiu substituir $R0 porque um programa ainda o está usando. Feche o SSDownload e o navegador e execute a instalação novamente."
LangString ERR_FILE_IN_USE ${LANG_FRENCH} "L'installation n'a pas pu remplacer $R0 car un programme l'utilise encore. Fermez SSDownload et le navigateur, puis relancez l'installation."
LangString ERR_FILE_IN_USE ${LANG_GERMAN} "Die Installation konnte $R0 nicht ersetzen, weil ein Programm die Datei noch verwendet. Beenden Sie SSDownload und den Browser und starten Sie die Installation erneut."
LangString ERR_FILE_IN_USE ${LANG_SIMPCHINESE} "安装程序无法替换 $R0，因为仍有程序在使用它。请关闭 SSDownload 和网页浏览器，然后再次运行安装程序。"
LangString ERR_FILE_IN_USE ${LANG_INDONESIAN} "Instalasi tidak dapat mengganti $R0 karena masih ada program yang menggunakannya. Tutup SSDownload dan browser web Anda, lalu jalankan instalasi lagi."
LangString ERR_FILE_IN_USE ${LANG_ROMANIAN} "Instalarea nu a putut înlocui $R0 deoarece un program îl folosește încă. Închideți SSDownload și browserul web, apoi rulați din nou instalarea."
LangString DETAIL_FILE_IN_USE ${LANG_ENGLISH} "Waiting for $R0 to be released…"
LangString DETAIL_FILE_IN_USE ${LANG_TURKISH} "$R0 dosyasının serbest kalması bekleniyor…"
LangString DETAIL_FILE_IN_USE ${LANG_ARABIC} "جارٍ انتظار تحرير $R0…"
LangString DETAIL_FILE_IN_USE ${LANG_SPANISH} "Esperando a que se libere $R0…"
LangString DETAIL_FILE_IN_USE ${LANG_PORTUGUESEBR} "Aguardando a liberação de $R0…"
LangString DETAIL_FILE_IN_USE ${LANG_FRENCH} "En attente de la libération de $R0…"
LangString DETAIL_FILE_IN_USE ${LANG_GERMAN} "Warten, bis $R0 freigegeben wird…"
LangString DETAIL_FILE_IN_USE ${LANG_SIMPCHINESE} "正在等待 $R0 释放..."
LangString DETAIL_FILE_IN_USE ${LANG_INDONESIAN} "Menunggu $R0 dilepaskan..."
LangString DETAIL_FILE_IN_USE ${LANG_ROMANIAN} "Se așteaptă eliberarea $R0..."
LangString DETAIL_COMPONENTS ${LANG_ENGLISH} "Downloading and installing missing components…"
LangString DETAIL_COMPONENTS ${LANG_TURKISH} "Eksik bileşenler indiriliyor ve kuruluyor…"
LangString DETAIL_COMPONENTS ${LANG_ARABIC} "جارٍ تنزيل المكونات المفقودة وتثبيتها…"
LangString DETAIL_COMPONENTS ${LANG_SPANISH} "Descargando e instalando los componentes que faltan…"
LangString DETAIL_COMPONENTS ${LANG_PORTUGUESEBR} "Baixando e instalando os componentes ausentes…"
LangString DETAIL_COMPONENTS ${LANG_FRENCH} "Téléchargement et installation des composants manquants…"
LangString DETAIL_COMPONENTS ${LANG_GERMAN} "Fehlende Komponenten werden heruntergeladen und installiert…"
LangString DETAIL_COMPONENTS ${LANG_SIMPCHINESE} "正在下载并安装缺失的组件..."
LangString DETAIL_COMPONENTS ${LANG_INDONESIAN} "Mengunduh dan memasang komponen yang belum ada..."
LangString DETAIL_COMPONENTS ${LANG_ROMANIAN} "Se descarcă și se instalează componentele lipsă..."
LangString WARN_COMPONENTS ${LANG_ENGLISH} "Missing components could not be downloaded. SSDownload will try again when it starts."
LangString WARN_COMPONENTS ${LANG_TURKISH} "Eksik bileşenler indirilemedi. SSDownload açıldığında yeniden deneyecek."
LangString WARN_COMPONENTS ${LANG_ARABIC} "تعذّر تنزيل المكونات المفقودة. سيحاول SSDownload مرة أخرى عند بدء التشغيل."
LangString WARN_COMPONENTS ${LANG_SPANISH} "No se han podido descargar los componentes que faltan. SSDownload volverá a intentarlo al iniciarse."
LangString WARN_COMPONENTS ${LANG_PORTUGUESEBR} "Não foi possível baixar os componentes ausentes. O SSDownload tentará novamente ao iniciar."
LangString WARN_COMPONENTS ${LANG_FRENCH} "Les composants manquants n'ont pas pu être téléchargés. SSDownload réessaiera au démarrage."
LangString WARN_COMPONENTS ${LANG_GERMAN} "Fehlende Komponenten konnten nicht heruntergeladen werden. SSDownload versucht es beim Start erneut."
LangString WARN_COMPONENTS ${LANG_SIMPCHINESE} "无法下载缺失的组件。SSDownload 将在启动时重试。"
LangString WARN_COMPONENTS ${LANG_INDONESIAN} "Komponen yang belum ada tidak dapat diunduh. SSDownload akan mencoba lagi saat dimulai."
LangString WARN_COMPONENTS ${LANG_ROMANIAN} "Componentele lipsă nu au putut fi descărcate. SSDownload va încerca din nou la pornire."
LangString SHORTCUT_UNINSTALL ${LANG_ENGLISH} "Uninstall SSDownload"
LangString SHORTCUT_UNINSTALL ${LANG_TURKISH} "SSDownload kaldır"
LangString SHORTCUT_UNINSTALL ${LANG_ARABIC} "إلغاء تثبيت SSDownload"
LangString SHORTCUT_UNINSTALL ${LANG_SPANISH} "Desinstalar SSDownload"
LangString SHORTCUT_UNINSTALL ${LANG_PORTUGUESEBR} "Desinstalar o SSDownload"
LangString SHORTCUT_UNINSTALL ${LANG_FRENCH} "Désinstaller SSDownload"
LangString SHORTCUT_UNINSTALL ${LANG_GERMAN} "SSDownload deinstallieren"
LangString SHORTCUT_UNINSTALL ${LANG_SIMPCHINESE} "卸载 SSDownload"
LangString SHORTCUT_UNINSTALL ${LANG_INDONESIAN} "Hapus SSDownload"
LangString SHORTCUT_UNINSTALL ${LANG_ROMANIAN} "Dezinstalați SSDownload"

Function ValidateInstallDirectory
  IfFileExists "$INSTDIR\ssdownload.install" valid_directory
  FindFirst $0 $1 "$INSTDIR\*"
  directory_entry:
    StrCmp $1 "" empty_directory
    StrCmp $1 "." next_directory_entry
    StrCmp $1 ".." next_directory_entry
    FindClose $0
    IfSilent unsafe_directory
    MessageBox MB_ICONSTOP "$(ERR_INSTALL_DIR)"
  unsafe_directory:
    SetErrorLevel 2
    Abort
  next_directory_entry:
    FindNext $0 $1
    Goto directory_entry
  empty_directory:
    FindClose $0
  valid_directory:
FunctionEnd

Function .onVerifyInstDir
  Call ValidateInstallDirectory
FunctionEnd

; A program that runs a file keeps it from being replaced. The Native Messaging host is
; ssdownload.exe itself, started by a browser for as long as one request lasts, so Setup waits
; a bounded time for such a program to end. It never terminates one.
!define FILE_WAIT_ATTEMPTS 60
!define FILE_WAIT_STEP_MS 500

; Takes the path of a file on the stack. Setup stops when the file still cannot be opened for
; writing after the wait.
Function WaitUntilWritable
  Exch $R0
  Push $R1
  Push $R2
  StrCpy $R2 0
  ${While} ${FileExists} "$R0"
    ClearErrors
    FileOpen $R1 "$R0" a
    ${IfNot} ${Errors}
      FileClose $R1
      ${Break}
    ${EndIf}
    ${If} $R2 = 0
      DetailPrint "$(DETAIL_FILE_IN_USE)"
    ${EndIf}
    ${If} $R2 >= ${FILE_WAIT_ATTEMPTS}
      DetailPrint "$(ERR_FILE_IN_USE)"
      ${IfNot} ${Silent}
        MessageBox MB_ICONSTOP "$(ERR_FILE_IN_USE)"
      ${EndIf}
      SetErrorLevel 2
      Abort
    ${EndIf}
    IntOp $R2 $R2 + 1
    Sleep ${FILE_WAIT_STEP_MS}
  ${EndWhile}
  Pop $R2
  Pop $R1
  Pop $R0
FunctionEnd

Section "$(SEC_CORE_NAME)" SEC_CORE
  SectionIn RO
  SetShellVarContext current
  Call ValidateInstallDirectory

  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "$(ERR_WINDOWS_64)"
    Abort
  ${EndIf}

  ; Ask an existing copy to stop through its normal IPC path. Never terminate it forcibly.
  IfFileExists "$INSTDIR\ssdownload.exe" 0 +3
    ExecWait '$\"$INSTDIR\ssdownload.exe$\" --quit' $0
    Sleep 1200

  Push "$INSTDIR\ssdownload.exe"
  Call WaitUntilWritable
  Push "$INSTDIR\ssdownload-cli.exe"
  Call WaitUntilWritable

  ; The documents and the icon come first and the programs last, just before the browser folder
  ; and the version record, so a Setup that stops on a locked file leaves the old program with
  ; the old record. A browser can start a host after the checks above, so both programs are
  ; checked again right before they are replaced.
  SetOutPath "$INSTDIR"
  ; Remove only application-owned documents that earlier versions installed.
  Delete "$INSTDIR\THIRD-PARTY-NOTICES.txt"
  RMDir /r "$INSTDIR\licenses"
  Delete "$INSTDIR\CHANGELOG.md"
  Delete "$INSTDIR\RECOVERY.md"
  Delete "$INSTDIR\RELEASING.md"
  Delete "$INSTDIR\IMPLEMENTATION_PLAN.md"
  Delete "$INSTDIR\plan.md"
  Delete "$INSTDIR\TESTING.md"
  RMDir /r "$INSTDIR\verification"
  File "${STAGE_DIR}\LICENSE.txt"
  File "${STAGE_DIR}\README.md"
  File "${STAGE_DIR}\PRIVACY.md"
  File "${STAGE_DIR}\sbom.cdx.json"
  File "${STAGE_DIR}\app.ico"
  Push "$INSTDIR\ssdownload-cli.exe"
  Call WaitUntilWritable
  Push "$INSTDIR\ssdownload.exe"
  Call WaitUntilWritable
  File "${STAGE_DIR}\ssdownload-cli.exe"
  File "${STAGE_DIR}\ssdownload.exe"

  RMDir /r "$INSTDIR\browser"
  SetOutPath "$INSTDIR\browser"
  File /r "${STAGE_DIR}\browser\*.*"
  SetOutPath "$INSTDIR"

  FileOpen $0 "$INSTDIR\ssdownload.install" w
  FileWrite $0 "SSDownload ${VERSION}$\r$\n"
  FileClose $0
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  CreateDirectory "$SMPROGRAMS\SSDownload"
  ; The uninstall shortcut is named in the installer's language, so an earlier install may have
  ; left it under another language's name. The folder holds only SSDownload's own shortcuts.
  Delete "$SMPROGRAMS\SSDownload\*.lnk"
  CreateShortcut "$SMPROGRAMS\SSDownload\SSDownload.lnk" "$INSTDIR\ssdownload.exe" "" "$INSTDIR\app.ico" 0 SW_SHOWNORMAL
  CreateShortcut "$SMPROGRAMS\SSDownload\$(SHORTCUT_UNINSTALL).lnk" "$INSTDIR\Uninstall.exe"

  WriteRegStr HKCU "${PRODUCT_KEY}" "DisplayName" "SSDownload"
  WriteRegStr HKCU "${PRODUCT_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${PRODUCT_KEY}" "Publisher" "${PRODUCT_PUBLISHER}"
  WriteRegStr HKCU "${PRODUCT_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${PRODUCT_KEY}" "DisplayIcon" "$INSTDIR\ssdownload.exe,0"
  WriteRegStr HKCU "${PRODUCT_KEY}" "UninstallString" '$\"$INSTDIR\Uninstall.exe$\"'
  WriteRegStr HKCU "${PRODUCT_KEY}" "QuietUninstallString" '$\"$INSTDIR\Uninstall.exe$\" /S'
  WriteRegDWORD HKCU "${PRODUCT_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${PRODUCT_KEY}" "NoRepair" 1

  ; Registration is a required installer operation, not a copy-only approximation.
  ExecWait '$\"$INSTDIR\ssdownload.exe$\" --register-host' $0
  ${If} $0 != 0
    MessageBox MB_ICONSTOP "$(ERR_REGISTER_HOST)" /SD IDOK
    Abort
  ${EndIf}

  ; Missing media components are fetched now; already installed ones return at once without a
  ; network request. A failure does not fail the installation: the app retries on its start.
  ; A silent install is the app's own update, which waits for Setup before it restarts the
  ; app; the app installs anything missing itself right after that restart.
  ; The generic text stays on screen while the command runs; its raw command line is not shown.
  ${IfNot} ${Silent}
    DetailPrint "$(DETAIL_COMPONENTS)"
    SetDetailsPrint none
    ExecWait '$\"$INSTDIR\ssdownload.exe$\" --setup-tools' $0
    SetDetailsPrint both
    ${If} $0 != 0
      DetailPrint "$(WARN_COMPONENTS)"
      MessageBox MB_ICONEXCLAMATION "$(WARN_COMPONENTS)"
    ${EndIf}
  ${EndIf}
SectionEnd

Section /o "$(SEC_AUTOSTART_NAME)" SEC_AUTOSTART
  SetShellVarContext current
  ExecWait '$\"$INSTDIR\ssdownload.exe$\" --enable-autostart' $0
SectionEnd

LangString DESC_SEC_CORE ${LANG_TURKISH} "Uygulama, tarayıcı eklentileri, Başlat menüsü kısayolları, Native Messaging kaydı ve eksik bileşenlerin indirilmesi."
LangString DESC_SEC_CORE ${LANG_ENGLISH} "Application, browser extensions, Start Menu shortcuts, Native Messaging registration, and downloading missing components."
LangString DESC_SEC_CORE ${LANG_ARABIC} "التطبيق، وإضافات المتصفح، واختصارات قائمة ابدأ، وتسجيل Native Messaging، وتنزيل المكونات المفقودة."
LangString DESC_SEC_CORE ${LANG_SPANISH} "Aplicación, extensiones del navegador, accesos directos del menú Inicio, registro de mensajería nativa y descarga de los componentes que faltan."
LangString DESC_SEC_CORE ${LANG_PORTUGUESEBR} "Aplicativo, extensões do navegador, atalhos do Menu Iniciar, registro do Native Messaging e download dos componentes ausentes."
LangString DESC_SEC_CORE ${LANG_FRENCH} "Application, extensions de navigateur, raccourcis du menu Démarrer, enregistrement Native Messaging et téléchargement des composants manquants."
LangString DESC_SEC_CORE ${LANG_GERMAN} "Anwendung, Browsererweiterungen, Startmenü-Verknüpfungen, Native-Messaging-Registrierung und Download fehlender Komponenten."
LangString DESC_SEC_CORE ${LANG_SIMPCHINESE} "应用程序、浏览器扩展、开始菜单快捷方式、Native Messaging 注册，以及下载缺失的组件。"
LangString DESC_SEC_CORE ${LANG_INDONESIAN} "Aplikasi, ekstensi browser, pintasan Menu Mulai, pendaftaran Native Messaging, dan pengunduhan komponen yang belum ada."
LangString DESC_SEC_CORE ${LANG_ROMANIAN} "Aplicația, extensiile de browser, comenzile rapide din meniul Start, înregistrarea Native Messaging și descărcarea componentelor lipsă."
LangString DESC_SEC_AUTOSTART ${LANG_TURKISH} "SSDownload uygulamasını oturum açıldığında arka planda başlatır."
LangString DESC_SEC_AUTOSTART ${LANG_ENGLISH} "Starts SSDownload in the background when you sign in."
LangString DESC_SEC_AUTOSTART ${LANG_ARABIC} "يبدأ SSDownload في الخلفية عند تسجيل الدخول."
LangString DESC_SEC_AUTOSTART ${LANG_SPANISH} "Inicia SSDownload en segundo plano al iniciar sesión."
LangString DESC_SEC_AUTOSTART ${LANG_PORTUGUESEBR} "Inicia o SSDownload em segundo plano quando você fizer login."
LangString DESC_SEC_AUTOSTART ${LANG_FRENCH} "Lance SSDownload en arrière-plan à l'ouverture de session."
LangString DESC_SEC_AUTOSTART ${LANG_GERMAN} "Startet SSDownload bei der Anmeldung im Hintergrund."
LangString DESC_SEC_AUTOSTART ${LANG_SIMPCHINESE} "登录时在后台启动 SSDownload。"
LangString DESC_SEC_AUTOSTART ${LANG_INDONESIAN} "Menjalankan SSDownload di latar belakang saat Anda masuk."
LangString DESC_SEC_AUTOSTART ${LANG_ROMANIAN} "Pornește SSDownload în fundal la autentificare."
!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_CORE} $(DESC_SEC_CORE)
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_AUTOSTART} $(DESC_SEC_AUTOSTART)
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  SetShellVarContext current

  ; Gracefully stop the app, then let its own implementation remove manifests and HKCU keys.
  IfFileExists "$INSTDIR\ssdownload.exe" 0 +4
    ExecWait '$\"$INSTDIR\ssdownload.exe$\" --quit' $0
    Sleep 1200
    ExecWait '$\"$INSTDIR\ssdownload.exe$\" --unregister-host' $0

  ; Only the owning executable may unregister its profile. Another portable or
  ; installed copy may currently own the browser keys; never delete them blindly.
  ExecWait '$\"$INSTDIR\ssdownload.exe$\" --disable-autostart' $0
  DeleteRegKey HKCU "${PRODUCT_KEY}"

  ; The uninstall shortcut carries the installer's language in its name, which need not be the
  ; uninstaller's. The folder holds only SSDownload's own shortcuts.
  Delete "$SMPROGRAMS\SSDownload\*.lnk"
  RMDir "$SMPROGRAMS\SSDownload"

  Delete /REBOOTOK "$INSTDIR\ssdownload.exe"
  Delete /REBOOTOK "$INSTDIR\ssdownload-cli.exe"
  Delete "$INSTDIR\LICENSE.txt"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\PRIVACY.md"
  Delete "$INSTDIR\plan.md"
  Delete "$INSTDIR\CHANGELOG.md"
  Delete "$INSTDIR\RECOVERY.md"
  Delete "$INSTDIR\RELEASING.md"
  Delete "$INSTDIR\IMPLEMENTATION_PLAN.md"
  Delete "$INSTDIR\TESTING.md"
  Delete "$INSTDIR\sbom.cdx.json"
  RMDir /r "$INSTDIR\verification"
  Delete "$INSTDIR\app.ico"
  RMDir /r "$INSTDIR\browser"
  Delete "$INSTDIR\ssdownload.install"
  Delete /REBOOTOK "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  ; Intentionally preserve $LOCALAPPDATA\SSDownload and every downloaded file.
SectionEnd
