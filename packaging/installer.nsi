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
; Setup unpacks into STAGED and moves the files it replaces to RETIRED. RETIRED holds files to put
; back only while SWAP_MARK exists.
!define STAGED "$INSTDIR\ssdownload.new"
!define RETIRED "$INSTDIR\ssdownload.old"
!define SWAP_MARK "${RETIRED}\swapping"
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
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE LeaveDirectoryPage
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_COMPONENTS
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
!insertmacro MUI_LANGUAGE "Polish"
!insertmacro MUI_LANGUAGE "Ukrainian"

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
LangString BRANDING_TEXT ${LANG_POLISH} "SSDownload ${VERSION} - instalacja dla bieżącego użytkownika"
LangString BRANDING_TEXT ${LANG_UKRAINIAN} "SSDownload ${VERSION} - встановлення для поточного користувача"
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
LangString FINISH_RUN_TEXT ${LANG_POLISH} "Uruchom SSDownload"
LangString FINISH_RUN_TEXT ${LANG_UKRAINIAN} "Запустити SSDownload"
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
LangString SEC_CORE_NAME ${LANG_POLISH} "SSDownload (wymagane)"
LangString SEC_CORE_NAME ${LANG_UKRAINIAN} "SSDownload (обов’язково)"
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
LangString SEC_AUTOSTART_NAME ${LANG_POLISH} "Uruchamiaj z systemem Windows"
LangString SEC_AUTOSTART_NAME ${LANG_UKRAINIAN} "Запускати разом із Windows"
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
LangString ERR_INSTALL_DIR ${LANG_POLISH} "Wybierz pusty folder lub istniejący folder instalacji SSDownload. Inne pliki nie zostaną nadpisane."
LangString ERR_INSTALL_DIR ${LANG_UKRAINIAN} "Виберіть порожню папку або папку, у якій уже встановлено SSDownload. Інші файли не буде перезаписано."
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
LangString ERR_WINDOWS_64 ${LANG_POLISH} "SSDownload wymaga 64-bitowego systemu Windows 10 lub 11."
LangString ERR_WINDOWS_64 ${LANG_UKRAINIAN} "Для SSDownload потрібна 64-розрядна версія Windows 10 або 11."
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
LangString ERR_REGISTER_HOST ${LANG_POLISH} "Nie udało się utworzyć rejestracji Native Messaging przeglądarki (kod wyjścia $0). Nie można ukończyć instalacji."
LangString ERR_REGISTER_HOST ${LANG_UKRAINIAN} "Не вдалося створити реєстрацію Native Messaging для браузера (код завершення $0). Не вдалося завершити встановлення."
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
LangString ERR_FILE_IN_USE ${LANG_POLISH} "Instalator nie mógł zastąpić pliku $R0, ponieważ nadal używa go jakiś program. Zamknij SSDownload i przeglądarkę, a następnie uruchom instalator ponownie."
LangString ERR_FILE_IN_USE ${LANG_UKRAINIAN} "Не вдалося замінити файл $R0, оскільки його досі використовує якась програма. Закрийте SSDownload і браузер, а потім запустіть встановлення знову."
LangString ERR_FILE_IN_USE_REMOVE ${LANG_ENGLISH} "SSDownload could not be removed because a program is still using $R0. Close SSDownload and your web browser, then uninstall it again."
LangString ERR_FILE_IN_USE_REMOVE ${LANG_TURKISH} "SSDownload kaldırılamadı; bir program hâlâ $R0 dosyasını kullanıyor. SSDownload'u ve tarayıcıyı kapatıp yeniden kaldırın."
LangString ERR_FILE_IN_USE_REMOVE ${LANG_ARABIC} "تعذّرت إزالة SSDownload لأن برنامجًا لا يزال يستخدم $R0. أغلق SSDownload والمتصفح ثم أعد إلغاء التثبيت."
LangString ERR_FILE_IN_USE_REMOVE ${LANG_SPANISH} "No se ha podido desinstalar SSDownload porque un programa todavía está usando $R0. Cierre SSDownload y el navegador, y vuelva a desinstalarlo."
LangString ERR_FILE_IN_USE_REMOVE ${LANG_PORTUGUESEBR} "Não foi possível desinstalar o SSDownload porque um programa ainda está usando $R0. Feche o SSDownload e o navegador e desinstale novamente."
LangString ERR_FILE_IN_USE_REMOVE ${LANG_FRENCH} "SSDownload n'a pas pu être désinstallé car un programme utilise encore $R0. Fermez SSDownload et le navigateur, puis relancez la désinstallation."
LangString ERR_FILE_IN_USE_REMOVE ${LANG_GERMAN} "SSDownload konnte nicht deinstalliert werden, weil ein Programm $R0 noch verwendet. Beenden Sie SSDownload und den Browser und starten Sie die Deinstallation erneut."
LangString ERR_FILE_IN_USE_REMOVE ${LANG_SIMPCHINESE} "无法卸载 SSDownload，因为仍有程序在使用 $R0。请关闭 SSDownload 和网页浏览器，然后再次卸载。"
LangString ERR_FILE_IN_USE_REMOVE ${LANG_INDONESIAN} "SSDownload tidak dapat dihapus karena masih ada program yang menggunakan $R0. Tutup SSDownload dan browser web Anda, lalu hapus lagi."
LangString ERR_FILE_IN_USE_REMOVE ${LANG_ROMANIAN} "SSDownload nu a putut fi dezinstalat deoarece un program folosește încă $R0. Închideți SSDownload și browserul web, apoi dezinstalați din nou."
LangString ERR_FILE_IN_USE_REMOVE ${LANG_POLISH} "Nie udało się odinstalować SSDownload, ponieważ jakiś program nadal używa pliku $R0. Zamknij SSDownload i przeglądarkę, a następnie odinstaluj ponownie."
LangString ERR_FILE_IN_USE_REMOVE ${LANG_UKRAINIAN} "Не вдалося видалити SSDownload, оскільки якась програма досі використовує файл $R0. Закрийте SSDownload і браузер, а потім запустіть видалення знову."
LangString SEC_TOOLS_NAME ${LANG_ENGLISH} "Delete the media components"
LangString SEC_TOOLS_NAME ${LANG_TURKISH} "Medya bileşenlerini sil"
LangString SEC_TOOLS_NAME ${LANG_ARABIC} "حذف مكونات الوسائط"
LangString SEC_TOOLS_NAME ${LANG_SPANISH} "Eliminar los componentes multimedia"
LangString SEC_TOOLS_NAME ${LANG_PORTUGUESEBR} "Excluir os componentes de mídia"
LangString SEC_TOOLS_NAME ${LANG_FRENCH} "Supprimer les composants multimédias"
LangString SEC_TOOLS_NAME ${LANG_GERMAN} "Medienkomponenten löschen"
LangString SEC_TOOLS_NAME ${LANG_SIMPCHINESE} "删除媒体组件"
LangString SEC_TOOLS_NAME ${LANG_INDONESIAN} "Hapus komponen media"
LangString SEC_TOOLS_NAME ${LANG_ROMANIAN} "Ștergeți componentele media"
LangString SEC_TOOLS_NAME ${LANG_POLISH} "Usuń składniki multimedialne"
LangString SEC_TOOLS_NAME ${LANG_UKRAINIAN} "Видалити медіакомпоненти"
LangString DESC_SEC_TOOLS ${LANG_ENGLISH} "Deletes the programs SSDownload downloaded for video and audio. Your settings, the download list and your files stay."
LangString DESC_SEC_TOOLS ${LANG_TURKISH} "SSDownload'un video ve ses için indirdiği programları siler. Ayarlarınız, indirme listesi ve dosyalarınız kalır."
LangString DESC_SEC_TOOLS ${LANG_ARABIC} "يحذف البرامج التي نزّلها SSDownload للفيديو والصوت. تبقى إعداداتك وقائمة التنزيلات وملفاتك."
LangString DESC_SEC_TOOLS ${LANG_SPANISH} "Elimina los programas que SSDownload descargó para vídeo y audio. La configuración, la lista de descargas y sus archivos se conservan."
LangString DESC_SEC_TOOLS ${LANG_PORTUGUESEBR} "Exclui os programas que o SSDownload baixou para vídeo e áudio. As configurações, a lista de downloads e os seus arquivos permanecem."
LangString DESC_SEC_TOOLS ${LANG_FRENCH} "Supprime les programmes que SSDownload a téléchargés pour la vidéo et l'audio. Vos réglages, la liste des téléchargements et vos fichiers restent."
LangString DESC_SEC_TOOLS ${LANG_GERMAN} "Löscht die Programme, die SSDownload für Video und Audio heruntergeladen hat. Einstellungen, Downloadliste und Ihre Dateien bleiben erhalten."
LangString DESC_SEC_TOOLS ${LANG_SIMPCHINESE} "删除 SSDownload 为视频和音频下载的程序。您的设置、下载列表和文件会保留。"
LangString DESC_SEC_TOOLS ${LANG_INDONESIAN} "Menghapus program yang diunduh SSDownload untuk video dan audio. Pengaturan, daftar unduhan, dan file Anda tetap ada."
LangString DESC_SEC_TOOLS ${LANG_ROMANIAN} "Șterge programele descărcate de SSDownload pentru video și audio. Setările, lista de descărcări și fișierele dumneavoastră rămân."
LangString DESC_SEC_TOOLS ${LANG_POLISH} "Usuwa programy pobrane przez SSDownload do obsługi wideo i dźwięku. Ustawienia, lista pobierania i Twoje pliki pozostają."
LangString DESC_SEC_TOOLS ${LANG_UKRAINIAN} "Видаляє програми, які SSDownload завантажив для відео й аудіо. Ваші налаштування, список завантажень і файли залишаться."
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
LangString DETAIL_FILE_IN_USE ${LANG_POLISH} "Oczekiwanie na zwolnienie pliku $R0…"
LangString DETAIL_FILE_IN_USE ${LANG_UKRAINIAN} "Очікування звільнення файлу $R0…"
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
LangString SHORTCUT_UNINSTALL ${LANG_POLISH} "Odinstaluj SSDownload"
LangString SHORTCUT_UNINSTALL ${LANG_UKRAINIAN} "Видалити SSDownload"

; Puts 1 on the stack when Setup may write to $INSTDIR, which is a folder that is missing, empty or
; holds an SSDownload installation, also one whose first Setup was interrupted, else 0.
Function InstallDirectoryIsUsable
  IfFileExists "$INSTDIR\ssdownload.install" valid_directory
  IfFileExists "${STAGED}\*.*" valid_directory
  IfFileExists "${RETIRED}\*.*" valid_directory
  FindFirst $0 $1 "$INSTDIR\*"
  directory_entry:
    StrCmp $1 "" empty_directory
    StrCmp $1 "." next_directory_entry
    StrCmp $1 ".." next_directory_entry
    FindClose $0
    Push 0
    Return
  next_directory_entry:
    FindNext $0 $1
    Goto directory_entry
  empty_directory:
    FindClose $0
  valid_directory:
    Push 1
FunctionEnd

; The user stays on the page until the folder can be used. A check while the path is being typed
; would judge its first letters.
Function LeaveDirectoryPage
  Call InstallDirectoryIsUsable
  Pop $0
  ${If} $0 = 0
    MessageBox MB_ICONSTOP "$(ERR_INSTALL_DIR)"
    Abort
  ${EndIf}
FunctionEnd

; A program that has a file open can keep it from being replaced or deleted. The Native Messaging
; host is ssdownload.exe itself, started by a browser for as long as one request lasts, and a virus
; scanner reads a new file for a moment. Setup and the uninstaller wait a bounded time for all files
; together. They never terminate a program.
!define FILE_WAIT_ATTEMPTS 60
!define FILE_WAIT_STEP_MS 500
Var WaitsLeft

!macro FILE_WAIT PREFIX ERROR
; Waits a moment for the file or folder $R0. Setup or the uninstaller stops with exit code 2 and the
; text ERROR once no wait is left.
Function ${PREFIX}WaitForRelease
  ${If} $WaitsLeft = 0
    !if "${PREFIX}" == ""
      StrCpy $WaitsLeft ${FILE_WAIT_ATTEMPTS}
      Call RestoreOldVersion
    !endif
    DetailPrint "$(${ERROR})"
    ${IfNot} ${Silent}
      MessageBox MB_ICONSTOP "$(${ERROR})"
    ${EndIf}
    SetErrorLevel 2
    Abort
  ${EndIf}
  ${If} $WaitsLeft = ${FILE_WAIT_ATTEMPTS}
    DetailPrint "$(DETAIL_FILE_IN_USE)"
  ${EndIf}
  IntOp $WaitsLeft $WaitsLeft - 1
  Sleep ${FILE_WAIT_STEP_MS}
FunctionEnd

; Takes the path of a program on the stack. One that runs can be renamed, but not opened for writing.
Function ${PREFIX}WaitUntilWritable
  Exch $R0
  Push $R1
  ${While} ${FileExists} "$R0"
    ClearErrors
    FileOpen $R1 "$R0" a
    ${IfNot} ${Errors}
      FileClose $R1
      ${Break}
    ${EndIf}
    Call ${PREFIX}WaitForRelease
  ${EndWhile}
  Pop $R1
  Pop $R0
FunctionEnd
!macroend

; What Setup installs, in the order it is replaced. The extension folders are parts of their own
; because Windows does not rename a folder while a folder inside it is open, as one of them is in an
; Explorer window after "Load unpacked".
!macro FOR_EACH_PART FUNCTION PROGRAM_FUNCTION
  !insertmacro CALL_WITH ${FUNCTION} "LICENSE.txt"
  !insertmacro CALL_WITH ${FUNCTION} "THIRD-PARTY-NOTICES.txt"
  !insertmacro CALL_WITH ${FUNCTION} "README.md"
  !insertmacro CALL_WITH ${FUNCTION} "PRIVACY.md"
  !insertmacro CALL_WITH ${FUNCTION} "sbom.cdx.json"
  !insertmacro CALL_WITH ${FUNCTION} "app.ico"
  !insertmacro CALL_WITH ${FUNCTION} "browser\chromium"
  !insertmacro CALL_WITH ${FUNCTION} "browser\firefox"
  !insertmacro CALL_WITH ${FUNCTION} "Uninstall.exe"
  !insertmacro CALL_WITH ${PROGRAM_FUNCTION} "ssdownload-cli.exe"
  !insertmacro CALL_WITH ${PROGRAM_FUNCTION} "ssdownload.exe"
  !insertmacro CALL_WITH ${FUNCTION} "ssdownload.install"
!macroend
!macro CALL_WITH FUNCTION PART
  Push "${PART}"
  Call ${FUNCTION}
!macroend

; Takes the name of a part on the stack and puts its new copy in place of the installed one, which
; is missing only between two renames, however long the wait for one of them lasts.
Function SwapPart
  Exch $R1
  Push $R0
  StrCpy $R0 "$INSTDIR\$R1"
  ${Do}
    ClearErrors
    ${If} ${FileExists} "$R0"
      Rename "$R0" "${RETIRED}\$R1"
    ${EndIf}
    ${IfNot} ${Errors}
      Rename "${STAGED}\$R1" "$R0"
      ${IfNot} ${Errors}
        ${Break}
      ${EndIf}
      Rename "${RETIRED}\$R1" "$R0"
    ${EndIf}
    Call WaitForRelease
  ${Loop}
  Pop $R0
  Pop $R1
FunctionEnd

Function SwapProgram
  Exch $R1
  Push "$INSTDIR\$R1"
  Call WaitUntilWritable
  Push $R1
  Call SwapPart
  Pop $R1
FunctionEnd

; Takes the name of a part on the stack and undoes its swap, however far that got. $R2 is 1
; afterwards when a program did not let go of the part in time.
Function RestorePart
  Exch $R1
  ${Do}
    ${IfNot} ${FileExists} "${STAGED}\$R1"
      Rename "$INSTDIR\$R1" "${STAGED}\$R1"
    ${EndIf}
    ${If} ${FileExists} "${RETIRED}\$R1"
      Rename "${RETIRED}\$R1" "$INSTDIR\$R1"
    ${EndIf}
    ${IfNot} ${FileExists} "${RETIRED}\$R1"
      ${If} ${FileExists} "${STAGED}\$R1"
      ${OrIfNot} ${FileExists} "$INSTDIR\$R1"
        ${Break}
      ${EndIf}
    ${EndIf}
    ${If} $WaitsLeft = 0
      StrCpy $R2 1
      ${Break}
    ${EndIf}
    IntOp $WaitsLeft $WaitsLeft - 1
    Sleep ${FILE_WAIT_STEP_MS}
  ${Loop}
  Pop $R1
FunctionEnd

; Puts the old version back when this Setup, or an earlier one that was killed, stopped between the
; first swap and the last, and removes the folders of the swap. What a program still holds after the
; wait stays with the mark for the next Setup.
Function RestoreOldVersion
  Push $R2
  ${If} ${FileExists} "${SWAP_MARK}"
    StrCpy $R2 0
    !insertmacro FOR_EACH_PART RestorePart RestorePart
    ${If} $R2 = 0
      Delete "${SWAP_MARK}"
    ${EndIf}
  ${EndIf}
  Call RemoveSwapFolders
  RMDir "$INSTDIR\browser"
  Pop $R2
FunctionEnd

Function RemoveSwapFolders
  SetOutPath "$INSTDIR"
  ${IfNot} ${FileExists} "${SWAP_MARK}"
    RMDir /r "${STAGED}"
    RMDir /r "${RETIRED}"
  ${EndIf}
FunctionEnd

Function StopOnError
  ${If} ${Errors}
    SetErrorLevel 2
    Abort
  ${EndIf}
FunctionEnd

; Setup also ends here when a file cannot be unpacked, as on a full disk. It has no waits yet when
; it refused the folder, which is not its own then.
Function .onInstFailed
  ${If} $WaitsLeft != ""
    Call RestoreOldVersion
  ${EndIf}
FunctionEnd

!insertmacro FILE_WAIT "" ERR_FILE_IN_USE
!insertmacro FILE_WAIT "un." ERR_FILE_IN_USE_REMOVE

Section "$(SEC_CORE_NAME)" SEC_CORE
  SectionIn RO
  SetShellVarContext current
  Call InstallDirectoryIsUsable
  Pop $0
  ${If} $0 = 0
    MessageBox MB_ICONSTOP "$(ERR_INSTALL_DIR)" /SD IDOK
    SetErrorLevel 2
    Abort
  ${EndIf}

  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "$(ERR_WINDOWS_64)"
    Abort
  ${EndIf}

  ; Ask an existing copy to stop through its normal IPC path, on the default profile and on the
  ; one it is registered for. Never terminate it forcibly.
  ${If} ${FileExists} "$INSTDIR\ssdownload.exe"
    ExecWait '$\"$INSTDIR\ssdownload.exe$\" --quit' $0
    ExecWait '$\"$INSTDIR\ssdownload.exe$\" --quit-registered' $0
    Sleep 1200
  ${EndIf}

  StrCpy $WaitsLeft ${FILE_WAIT_ATTEMPTS}
  StrCpy $R0 "${RETIRED}"
  Call RestoreOldVersion
  ${While} ${FileExists} "${RETIRED}\*.*"
    Call WaitForRelease
    Call RestoreOldVersion
  ${EndWhile}
  Push "$INSTDIR\ssdownload.exe"
  Call WaitUntilWritable
  Push "$INSTDIR\ssdownload-cli.exe"
  Call WaitUntilWritable

  ; Everything new is unpacked next to the installed files, which stay as they are if that fails.
  ClearErrors
  SetOutPath "${STAGED}"
  File "${STAGE_DIR}\LICENSE.txt"
  File "${STAGE_DIR}\THIRD-PARTY-NOTICES.txt"
  File "${STAGE_DIR}\README.md"
  File "${STAGE_DIR}\PRIVACY.md"
  File "${STAGE_DIR}\sbom.cdx.json"
  File "${STAGE_DIR}\app.ico"
  File "${STAGE_DIR}\ssdownload-cli.exe"
  File "${STAGE_DIR}\ssdownload.exe"
  SetOutPath "${STAGED}\browser"
  File /r "${STAGE_DIR}\browser\*.*"
  SetOutPath "$INSTDIR"
  WriteUninstaller "${STAGED}\Uninstall.exe"
  FileOpen $0 "${STAGED}\ssdownload.install" w
  FileWrite $0 "SSDownload ${VERSION}$\r$\n"
  FileClose $0
  Call StopOnError

  ; From the mark on, a Setup that stops anywhere puts the old version back, itself or at its next
  ; run. That takes a complete new version in STAGED.
  CreateDirectory "${RETIRED}\browser"
  CreateDirectory "$INSTDIR\browser"
  FileOpen $0 "${SWAP_MARK}" w
  FileClose $0
  Call StopOnError
  !insertmacro FOR_EACH_PART SwapPart SwapProgram

  ; Registration is a required installer operation, not a copy-only approximation.
  ExecWait '$\"$INSTDIR\ssdownload.exe$\" --register-host' $0
  ${If} $0 != 0
    StrCpy $WaitsLeft ${FILE_WAIT_ATTEMPTS}
    Call RestoreOldVersion
    MessageBox MB_ICONSTOP "$(ERR_REGISTER_HOST)" /SD IDOK
    SetErrorLevel 2
    Abort
  ${EndIf}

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

  ; The new version is complete.
  Delete "${SWAP_MARK}"
  Call RemoveSwapFolders
  ; Remove only application-owned documents that earlier versions installed.
  RMDir /r "$INSTDIR\licenses"
  Delete "$INSTDIR\CHANGELOG.md"
  Delete "$INSTDIR\RECOVERY.md"
  Delete "$INSTDIR\RELEASING.md"
  Delete "$INSTDIR\IMPLEMENTATION_PLAN.md"
  Delete "$INSTDIR\plan.md"
  Delete "$INSTDIR\TESTING.md"
  RMDir /r "$INSTDIR\verification"
  ; The app fetches the media components itself when it starts, where it can show the progress.
SectionEnd

Section /o "$(SEC_AUTOSTART_NAME)" SEC_AUTOSTART
  SetShellVarContext current
  ExecWait '$\"$INSTDIR\ssdownload.exe$\" --enable-autostart' $0
SectionEnd

LangString DESC_SEC_CORE ${LANG_TURKISH} "Uygulama, tarayıcı eklentileri, Başlat menüsü kısayolları ve Native Messaging kaydı."
LangString DESC_SEC_CORE ${LANG_ENGLISH} "Application, browser extensions, Start Menu shortcuts and Native Messaging registration."
LangString DESC_SEC_CORE ${LANG_ARABIC} "التطبيق، وإضافات المتصفح، واختصارات قائمة ابدأ، وتسجيل Native Messaging."
LangString DESC_SEC_CORE ${LANG_SPANISH} "Aplicación, extensiones del navegador, accesos directos del menú Inicio y registro de mensajería nativa."
LangString DESC_SEC_CORE ${LANG_PORTUGUESEBR} "Aplicativo, extensões do navegador, atalhos do Menu Iniciar e registro do Native Messaging."
LangString DESC_SEC_CORE ${LANG_FRENCH} "Application, extensions de navigateur, raccourcis du menu Démarrer et enregistrement Native Messaging."
LangString DESC_SEC_CORE ${LANG_GERMAN} "Anwendung, Browsererweiterungen, Startmenü-Verknüpfungen und Native-Messaging-Registrierung."
LangString DESC_SEC_CORE ${LANG_SIMPCHINESE} "应用程序、浏览器扩展、开始菜单快捷方式和 Native Messaging 注册。"
LangString DESC_SEC_CORE ${LANG_INDONESIAN} "Aplikasi, ekstensi browser, pintasan Menu Mulai, dan pendaftaran Native Messaging."
LangString DESC_SEC_CORE ${LANG_ROMANIAN} "Aplicația, extensiile de browser, comenzile rapide din meniul Start și înregistrarea Native Messaging."
LangString DESC_SEC_CORE ${LANG_POLISH} "Aplikacja, rozszerzenia przeglądarki, skróty w menu Start i rejestracja Native Messaging."
LangString DESC_SEC_CORE ${LANG_UKRAINIAN} "Застосунок, розширення для браузерів, ярлики в меню «Пуск» і реєстрація Native Messaging."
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
LangString DESC_SEC_AUTOSTART ${LANG_POLISH} "Uruchamia SSDownload w tle po zalogowaniu."
LangString DESC_SEC_AUTOSTART ${LANG_UKRAINIAN} "Запускає SSDownload у фоновому режимі, коли ви входите в систему."
!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_CORE} $(DESC_SEC_CORE)
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_AUTOSTART} $(DESC_SEC_AUTOSTART)
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "un.$(SEC_CORE_NAME)" SEC_UN_CORE
  SectionIn RO
  SetShellVarContext current

  ; Ask the app to stop, on the default profile and on the one it is registered for, then wait for
  ; every program that still runs one of the files. Nothing is removed before that, so an uninstall
  ; that stops here can simply be started again.
  ${If} ${FileExists} "$INSTDIR\ssdownload.exe"
    ExecWait '$\"$INSTDIR\ssdownload.exe$\" --quit' $0
    ExecWait '$\"$INSTDIR\ssdownload.exe$\" --quit-registered' $0
    Sleep 1200
  ${EndIf}
  StrCpy $WaitsLeft ${FILE_WAIT_ATTEMPTS}
  Push "$INSTDIR\ssdownload.exe"
  Call un.WaitUntilWritable
  Push "$INSTDIR\ssdownload-cli.exe"
  Call un.WaitUntilWritable

  ; The app removes its own registrations. Another portable or installed copy may own the browser
  ; keys now, so the uninstaller never deletes them blindly. The start entry comes first: the
  ; browser registration tells which profile it is for.
  ${If} ${FileExists} "$INSTDIR\ssdownload.exe"
    ExecWait '$\"$INSTDIR\ssdownload.exe$\" --disable-autostart' $0
    ExecWait '$\"$INSTDIR\ssdownload.exe$\" --unregister-host' $0
  ${EndIf}

  ; A browser can have started a host until the registration was gone.
  StrCpy $WaitsLeft ${FILE_WAIT_ATTEMPTS}
  Push "$INSTDIR\ssdownload.exe"
  Call un.WaitUntilWritable
  Push "$INSTDIR\ssdownload-cli.exe"
  Call un.WaitUntilWritable
  Delete "$INSTDIR\ssdownload.exe"
  Delete "$INSTDIR\ssdownload-cli.exe"
  ${If} ${FileExists} "$INSTDIR\ssdownload.exe"
    SetErrorLevel 2
    Abort
  ${EndIf}

  ; The uninstall shortcut carries the installer's language in its name, which need not be the
  ; uninstaller's. The folder holds only SSDownload's own shortcuts.
  Delete "$SMPROGRAMS\SSDownload\*.lnk"
  RMDir "$SMPROGRAMS\SSDownload"

  Delete "$INSTDIR\LICENSE.txt"
  Delete "$INSTDIR\THIRD-PARTY-NOTICES.txt"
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
  RMDir /r "${STAGED}"
  RMDir /r "${RETIRED}"
  Delete "$INSTDIR\ssdownload.install"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  ; The entry in the list of installed apps goes last: until here it can start the uninstall again.
  DeleteRegKey HKCU "${PRODUCT_KEY}"

  ; Intentionally preserve $LOCALAPPDATA\SSDownload and every downloaded file.
SectionEnd

; Never part of a silent uninstall, which runs the sections that are selected at first.
Section /o "un.$(SEC_TOOLS_NAME)" SEC_UN_TOOLS
  SetShellVarContext current
  RMDir /r "$LOCALAPPDATA\SSDownload\tools"
SectionEnd

!insertmacro MUI_UNFUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_UN_TOOLS} $(DESC_SEC_TOOLS)
!insertmacro MUI_UNFUNCTION_DESCRIPTION_END
