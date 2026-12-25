//! Creation of every dialog kind's controls.

use super::*;

const SS_NOTIFY_STYLE: isize = 0x0100;
const SS_ENDELLIPSIS_STYLE: isize = 0x4000;
const SS_LEFTNOWORDWRAP_STYLE: isize = 0x000C;
const SS_TYPE_MASK: isize = 0x001F;

/// The caption of the speed limit field: the overall limit when nothing is selected, else the
/// limit of the `selected` downloads.
pub(super) fn speed_limit_text(selected: usize) -> String {
    match selected {
        0 => crate::i18n::ui(
            "Genel hız sınırı (KiB/sn, 0 = sınırsız):",
            "Overall speed limit (KiB/s, 0 = unlimited):",
        )
        .to_owned(),
        1 => crate::i18n::ui(
            "Seçili indirme için hız sınırı (KiB/sn, 0 = genel sınır):",
            "Speed limit for the selected download (KiB/s, 0 = global limit):",
        )
        .to_owned(),
        count => crate::i18n::ui_format!(
            "Seçili {0} indirme için hız sınırı (KiB/sn, 0 = genel sınır):",
            "Speed limit for the {0} selected downloads (KiB/s, 0 = global limit):",
            count
        ),
    }
}

/// The window property holding the error line's tooltip on its dialog.
fn error_tip_prop() -> *const u16 {
    static NAME: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.ErrorTip"));
    NAME.as_ptr()
}

/// Keeps the tooltip of the error line in step with the line's text: the full
/// message plus the hint that a click copies it.
unsafe extern "system" fn error_line_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let result = call_previous(hwnd, msg, wparam, lparam);
    if msg == WM_SETTEXT {
        let tip = GetPropW(GetParent(hwnd), error_tip_prop()) as HWND;
        if !tip.is_null() {
            let message = text(hwnd);
            let mut full = if message.is_empty() {
                Vec::new()
            } else {
                wide(&crate::i18n::ui_format!(
                    "{message}\r\n\r\n(Panoya kopyalamak için tıklayın)",
                    "{message}\r\n\r\n(Click to copy)",
                    message = message
                ))
            };
            let mut info: TTTOOLINFOW = zeroed();
            info.cbSize = size_of::<TTTOOLINFOW>() as u32;
            info.hwnd = hwnd;
            info.uId = hwnd as usize;
            info.lpszText = if full.is_empty() {
                null_mut()
            } else {
                full.as_mut_ptr()
            };
            SendMessageW(tip, TTM_UPDATETIPTEXTW, 0, &info as *const _ as LPARAM);
        }
    }
    result
}

/// Turns the dialog's error line into a single line that ends in an ellipsis
/// when the message is longer than the row, with the whole message in a tooltip
/// and copied to the clipboard on a click (see `dialog_command`).
unsafe fn prepare_error_line(dlg: &DialogUi) {
    let old = GetPropW(dlg.hwnd, error_tip_prop()) as HWND;
    if !old.is_null() {
        DestroyWindow(old);
        RemovePropW(dlg.hwnd, error_tip_prop());
    }
    let style = GetWindowLongPtrW(dlg.error, GWL_STYLE);
    SetWindowLongPtrW(
        dlg.error,
        GWL_STYLE,
        (style & !SS_TYPE_MASK)
            | SS_LEFTNOWORDWRAP_STYLE
            | SS_NOTIFY_STYLE
            | SS_ENDELLIPSIS_STYLE
            | SS_NOPREFIX as isize,
    );
    let tip = CreateWindowExW(
        owned_layout(WS_EX_TOPMOST),
        wide("tooltips_class32").as_ptr(),
        null(),
        WS_POPUP | TTS_NOPREFIX | TTS_ALWAYSTIP,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        dlg.hwnd,
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    if tip.is_null() {
        return;
    }
    SendMessageW(tip, TTM_SETMAXTIPWIDTH, 0, scale(520, dlg.dpi) as LPARAM);
    subclass(dlg.error, error_line_proc);
    let mut info: TTTOOLINFOW = zeroed();
    info.cbSize = size_of::<TTTOOLINFOW>() as u32;
    info.uFlags = TTF_IDISHWND | TTF_SUBCLASS;
    info.hwnd = dlg.error;
    info.uId = dlg.error as usize;
    SendMessageW(tip, TTM_ADDTOOLW, 0, &info as *const _ as LPARAM);
    SetPropW(dlg.hwnd, error_tip_prop(), tip as HANDLE);
}

/// Names the fields that have no label on screen for screen readers. The others go by the label
/// just before them (`label_of`).
pub(super) unsafe fn name_unlabelled_fields(dlg: &DialogUi) {
    match &dlg.kind {
        DialogKind::Settings(_) => set_accessible_names(&[(
            GetDlgItem(dlg.hwnd, S_TABS),
            crate::i18n::ui("Ayarlar", "Settings"),
        )]),
        DialogKind::Media(f) => set_accessible_names(&[
            (f.external_kind, crate::i18n::ui("Tür", "Type")),
            (
                f.external_list,
                crate::i18n::ui("Harici altyazılar", "External subtitles"),
            ),
            (
                f.renew_job,
                crate::i18n::ui("Kaynağı yenile", "Refresh source"),
            ),
            (
                f.playlist_items,
                crate::i18n::ui("Playlist öğeleri", "Playlist items"),
            ),
        ]),
        DialogKind::Progress(f) => set_accessible_names(&[
            (f.list, crate::i18n::ui("İndirme işleri", "Downloads")),
            (f.status, crate::i18n::ui("Ayrıntılar", "Details")),
        ]),
        DialogKind::Crawler(f) => set_accessible_names(&[(
            f.list,
            crate::i18n::ui("Bulunan adaylar", "Found candidates"),
        )]),
        _ => {}
    }
}

/// The controls one kind of dialog is made of, plus the timer that keeps that
/// kind up to date. Created once when the window is created, and again when a
/// window changes kind in place (`rebuild_dialog_controls`).
pub(super) unsafe fn create_kind_controls(dlg: &mut DialogUi) {
    prepare_error_line(dlg);
    let dlg_ptr = dlg as *mut DialogUi;
    match &mut (*dlg_ptr).kind {
        DialogKind::Wizard(f) => {
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Nasıl kullanmak istediğinizi seçin. Bu seçimi daha sonra Ayarlar'dan değiştirebilirsiniz.",
                    "Choose how you want to use it. You can change this later in Settings.",
                ),
                0,
            );
            f.simple_card = dialog_card(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Basit - indirmeler ve temel ayarlar",
                    "Basic - essential downloads and settings",
                ),
                ID_WIZARD_SIMPLE,
            );
            f.advanced_card = dialog_card(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Gelişmiş - kuyruk, kurallar, gezgin, eşitleme, günlükler",
                    "Advanced - queues, rules, crawler, sync, logs",
                ),
                ID_WIZARD_ADVANCED,
            );
            dialog_label(dlg.hwnd, dlg.font, crate::i18n::ui("Tema:", "Theme:"), 0);
            f.classic_card = dialog_card(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Klasik - sade Windows görünümü",
                    "Classic - the plain Windows look",
                ),
                ID_WIZARD_CLASSIC,
            );
            f.modern_card = dialog_card(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Modern - Windows 11 görünümü",
                    "Modern - the Windows 11 look",
                ),
                ID_WIZARD_MODERN,
            );
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Kullanım amaçları (Gelişmiş modda geçerlidir):",
                    "Usage modes (applies in Advanced mode):",
                ),
                0,
            );
            f.video = dialog_card(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Video - kalite, ses parçası, altyazı",
                    "Video - quality, tracks, subtitles",
                ),
                ID_WIZARD_VIDEO,
            );
            f.file = dialog_card(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Dosya - normal dosya bağlantıları",
                    "File - regular file links",
                ),
                ID_WIZARD_FILE,
            );
            f.audio = dialog_card(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Ses - sayfalardan yalnız ses",
                    "Audio - audio only from pages and links",
                ),
                ID_WIZARD_AUDIO,
            );
            // The running windows keep their theme, so a wizard opened from
            // them says when its choice applies, as Settings does.
            if !GetWindow(dlg.hwnd, GW_OWNER).is_null() {
                f.note = dialog_label(
                    dlg.hwnd,
                    dlg.font,
                    crate::i18n::ui(
                        "Yeniden başlatınca geçerli olur",
                        "Takes effect after a restart",
                    ),
                    0,
                );
            }
            set_check(f.simple_card, f.simple);
            set_check(f.advanced_card, !f.simple);
            set_check(f.classic_card, !f.modern);
            set_check(f.modern_card, f.modern);
            set_check(f.video, f.modes.video);
            set_check(f.file, f.modes.file);
            set_check(f.audio, f.modes.audio);
            f.start = dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Başla", "Start"),
                ID_WIZARD_START,
                true,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("İptal", "Cancel"),
                D_CANCEL,
                false,
            );
            enable_control(f.start, wizard_start_enabled(f));
            SetFocus(f.simple_card);
            // A wizard that opens before the main window has no main window
            // timer to act on a quit request; it watches for one itself.
            if GetWindow(dlg.hwnd, GW_OWNER).is_null() {
                SetTimer(dlg.hwnd, TIMER_DIALOG, 300, None);
            }
        }
        DialogKind::Add(f) => {
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "URL bağlantıları (her satıra bir bağlantı):",
                    "URL links (one link per line):",
                ),
                0,
            );
            f.urls = dialog_edit(dlg.hwnd, dlg.font, D_URLS, true, false);
            set_text(f.urls, &f.initial);
            SendMessageW(f.urls, EM_SETLIMITTEXT, 1_048_576, 0);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Hedef klasör:", "Target folder:"),
                0,
            );
            f.dir = dialog_edit(dlg.hwnd, dlg.font, D_DIR, false, false);
            let folder = match &f.asked {
                Some(asked) => dlg.app.folder_for(asked),
                None => dlg.app.snapshot().settings.download_dir,
            };
            f.offered_dir = folder.to_string_lossy().trim().to_owned();
            set_text(f.dir, &f.offered_dir);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Gözat...", "Browse..."),
                D_BROWSE,
                false,
            );
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Dosya adı (isteğe bağlı, tek URL için):",
                    "File name (optional, for a single URL):",
                ),
                0,
            );
            f.filename = dialog_edit(dlg.hwnd, dlg.font, D_FILENAME, false, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("İndirme türü:", "Download type:"),
                0,
            );
            f.kind = dialog_combo(dlg.hwnd, dlg.font, D_KIND);
            if modern() {
                subclass(f.kind, combo_proc);
            }
            let modes = dlg.app.snapshot().settings.usage_modes;
            let asked_kind = f.asked.as_ref().map(|asked| asked.kind);
            let offered = |kind: DownloadKind| asked_kind.is_none_or(|asked| asked == kind);
            f.kind_values.clear();
            if modes.allows(DownloadKind::Auto) && offered(DownloadKind::Auto) {
                combo_add(
                    f.kind,
                    crate::i18n::ui("Otomatik algıla", "Detect automatically"),
                );
                f.kind_values.push(DownloadKind::Auto);
            }
            if modes.file && offered(DownloadKind::File) {
                combo_add(f.kind, crate::i18n::ui("Dosya", "File"));
                f.kind_values.push(DownloadKind::File);
            }
            if modes.video && offered(DownloadKind::Video) {
                combo_add(f.kind, crate::i18n::ui("Video", "Video"));
                f.kind_values.push(DownloadKind::Video);
            }
            if modes.audio && offered(DownloadKind::Audio) {
                combo_add(f.kind, crate::i18n::ui("Yalnız ses", "Audio only"));
                f.kind_values.push(DownloadKind::Audio);
            }
            combo_select(f.kind, 0);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Bağlantı sayısı (boş = tür ayarı):",
                    "Connection count (empty = type default):",
                ),
                0,
            );
            f.connections = dialog_edit(dlg.hwnd, dlg.font, D_CONNECTIONS, false, true);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "SHA-256 (isteğe bağlı, 64 onaltılık karakter):",
                    "SHA-256 (optional, 64 hexadecimal characters):",
                ),
                0,
            );
            f.checksum = dialog_edit(dlg.hwnd, dlg.font, D_CHECKSUM, false, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "En erken başlama (yerel saat, YYYY-AA-GG SS:DD):",
                    "Earliest start (local time, YYYY-MM-DD HH:MM):",
                ),
                0,
            );
            f.schedule = dialog_edit(dlg.hwnd, dlg.font, D_SCHEDULE, false, false);
            if let Some(asked) = &f.asked {
                // Settings can open beside this window, whose colours follow its colour mode.
                SetTimer(dlg.hwnd, TIMER_DIALOG, 300, None);
                SendMessageW(f.urls, EM_SETREADONLY, 1, 0);
                set_text(f.filename, asked.filename.as_deref().unwrap_or_default());
                set_text(f.checksum, asked.checksum.as_deref().unwrap_or_default());
                if let Some(connections) = asked.connections {
                    set_text(f.connections, &connections.to_string());
                }
            }
            // Modern: cue banners in the empty fields.
            if modern() {
                for (index, (tr, en)) in ADD_CUES.iter().enumerate() {
                    let cue = wide(crate::i18n::ui(tr, en));
                    let edit = [f.filename, f.schedule][index];
                    SendMessageW(edit, EM_SETCUEBANNER, 0, cue.as_ptr() as LPARAM);
                    subclass(edit, cue_proc);
                }
            }
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Gelişmiş seçenekler", "Advanced options"),
                D_ADVANCED,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                if modern() || f.asked.is_some() {
                    crate::i18n::ui("İndir", "Download")
                } else {
                    crate::i18n::ui("Devam / İndir", "Continue / Download")
                },
                D_ADD_OK,
                true,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("İptal", "Cancel"),
                D_CANCEL,
                false,
            );
            if modern() {
                set_text(GetDlgItem(dlg.hwnd, D_ADD_OK), add_ok_label(f));
            }
            if f.analyze_first && !f.initial.trim().is_empty() {
                PostMessageW(dlg.hwnd, WM_COMMAND, D_ADD_ANALYZE as usize, 0);
            }
        }
        DialogKind::Settings(f) => {
            let tabs = control(
                dlg.hwnd,
                "SysTabControl32",
                "",
                // The strip paints itself so the dialog keeps one surface in
                // both themes instead of a themed page inside a plain dialog.
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | TCS_OWNERDRAWFIXED,
                0,
                S_TABS,
            );
            apply_font(tabs, dlg.font);
            tab_item(tabs, 0, crate::i18n::ui("Genel", "General"));
            // The simpler surface has one page: an advanced tab that only holds
            // rows a first-time user did not ask for is not offered at all.
            let simple = UiMode::parse(&f.value.ui_mode).is_simple();
            if !simple {
                tab_item(tabs, 1, crate::i18n::ui("Gelişmiş", "Advanced"));
                tab_item(tabs, 2, crate::i18n::ui("Ağ", "Network"));
                tab_item(tabs, 3, crate::i18n::ui("Davranış", "Behaviour"));
            }
            subclass(tabs, tabs_proc);

            // Genel: everyday choices, created first so layout_dialog can index
            // the label statics per tab.
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Varsayılan indirme klasörü:", "Default download folder:"),
                0,
            );
            f.dir = dialog_edit(dlg.hwnd, dlg.font, S_DIR, false, false);
            set_text(f.dir, &f.value.download_dir.to_string_lossy());
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Gözat...", "Browse..."),
                S_BROWSE,
                false,
            );
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kullanım amacı:", "Usage mode:"),
                0,
            );
            f.mode_video = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Video", "Video"),
                ID_SETTINGS_MODE_VIDEO,
            );
            f.mode_file = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Dosya", "File"),
                ID_SETTINGS_MODE_FILE,
            );
            f.mode_audio = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Ses", "Audio"),
                ID_SETTINGS_MODE_AUDIO,
            );
            set_check(f.mode_video, f.value.usage_modes.video);
            set_check(f.mode_file, f.value.usage_modes.file);
            set_check(f.mode_audio, f.value.usage_modes.audio);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Sihirbazı yeniden aç...", "Reopen the wizard..."),
                ID_SETTINGS_REOPEN_WIZARD,
                false,
            );
            f.clipboard = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Panodaki yeni URL'leri algıla",
                    "Detect new URLs from the clipboard",
                ),
                S_CLIPBOARD,
            );
            set_check(f.clipboard, f.value.clipboard_watch);
            f.tray = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Pencere kapatıldığında bildirim alanına küçült",
                    "Minimize to the notification area when closing the window",
                ),
                S_TRAY,
            );
            set_check(f.tray, f.value.close_to_tray);
            f.startup = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Windows oturum açılışında başlat",
                    "Start at Windows sign-in",
                ),
                S_STARTUP,
            );
            set_check(f.startup, f.value.start_with_windows);
            f.notify = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "İndirme tamamlanınca bildirim göster",
                    "Show a notification when a download completes",
                ),
                S_NOTIFY,
            );
            set_check(f.notify, f.value.notify_completion);
            f.schedule = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Günlük çalışma saatlerini sınırla",
                    "Limit daily working hours",
                ),
                S_SCHEDULE,
            );
            set_check(f.schedule, f.value.schedule_enabled);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Başlangıç (SS:DD):", "Start (HH:MM):"),
                0,
            );
            f.start = dialog_edit(dlg.hwnd, dlg.font, S_START, false, false);
            set_text(f.start, &f.value.schedule_start);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Bitiş (SS:DD):", "End (HH:MM):"),
                0,
            );
            f.end = dialog_edit(dlg.hwnd, dlg.font, S_END, false, false);
            set_text(f.end, &f.value.schedule_end);
            f.update_check = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Başlangıçta güncellemeleri denetle (günde en fazla bir kez)",
                    "Check for updates at startup (at most once a day)",
                ),
                S_UPDATE_CHECK,
            );
            set_check(f.update_check, f.value.update_check_enabled);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Güncellemeleri şimdi denetle...",
                    "Check for updates now...",
                ),
                ID_SETTINGS_CHECK_UPDATES,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Eklentiyi tarayıcılara kur...",
                    "Install the extension in browsers...",
                ),
                ID_SETTINGS_INSTALL_EXTENSION,
                false,
            );

            // Gelişmiş: transfer knobs and logging.
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Aynı anda etkin iş (1–16):",
                    "Concurrent active jobs (1–16):",
                ),
                0,
            );
            f.max_active = dialog_edit(dlg.hwnd, dlg.font, S_MAX_ACTIVE, false, true);
            set_text(f.max_active, &f.value.max_active.to_string());
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Dosya aralığı bağlantısı (1–16):",
                    "Connections per file (1–16):",
                ),
                0,
            );
            f.connections = dialog_edit(dlg.hwnd, dlg.font, S_CONNECTIONS, false, true);
            set_text(f.connections, &f.value.connections.to_string());
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Medya parçası eşzamanlılığı (1–16):",
                    "Media fragment concurrency (1–16):",
                ),
                0,
            );
            f.media_fragments = dialog_edit(dlg.hwnd, dlg.font, S_MEDIA_FRAGMENTS, false, true);
            set_text(
                f.media_fragments,
                &f.value.media_fragment_connections.to_string(),
            );
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Sunucu başına iş ve bağlantı (1–16):",
                    "Per-server limit (1–16):",
                ),
                0,
            );
            f.per_host = dialog_edit(dlg.hwnd, dlg.font, S_PER_HOST, false, true);
            set_text(f.per_host, &f.value.per_host_limit.to_string());
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Genel hız sınırı (KiB/sn, 0 = sınırsız):",
                    "Speed limit (KiB/s, 0 = unlimited):",
                ),
                0,
            );
            f.speed = dialog_edit(dlg.hwnd, dlg.font, S_SPEED, false, true);
            set_text(f.speed, &f.value.speed_limit_kib.to_string());
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "İlerlemesiz art arda yeniden deneme:",
                    "Retries in a row without progress:",
                ),
                0,
            );
            f.retry = dialog_edit(dlg.hwnd, dlg.font, S_RETRY, false, true);
            set_text(f.retry, &f.value.retry_limit.to_string());
            f.embed_tags = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Başlık, kapak ve bölümleri medya dosyasına yaz",
                    "Write title, cover and chapters into media files",
                ),
                S_EMBED_TAGS,
            );
            set_check(f.embed_tags, f.value.embed_tags);
            f.browser_transfer = dialog_check_wrapped(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Deneysel tarayıcı aktarımını etkinleştir: büyük dosyalarda bellek ve bütünlük sınırları geçerlidir",
                    "Enable experimental browser transfer: memory and integrity limits apply to large files",
                ),
                ID_SETTINGS_BROWSER_TRANSFER,
            );
            set_check(f.browser_transfer, f.value.experimental_browser_transfer);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Olay günlüğü:", "Event log:"),
                0,
            );
            f.log_level = dialog_combo(dlg.hwnd, dlg.font, S_LOG_LEVEL);
            for label in [
                crate::i18n::ui("Kapalı", "Off"),
                crate::i18n::ui("Yalnız hatalar", "Errors only"),
                crate::i18n::ui("Normal", "Normal"),
                crate::i18n::ui("Ayrıntılı", "Detailed"),
            ] {
                combo_add(f.log_level, label);
            }
            let level = Level::parse(&f.value.logging_level).unwrap_or(Level::Detailed);
            combo_select(
                f.log_level,
                match level {
                    Level::Off => 0,
                    Level::Error => 1,
                    Level::Normal => 2,
                    Level::Detailed => 3,
                },
            );
            f.log_hosts = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Site adlarını günlüğe kaydet", "Log site names"),
                S_LOG_HOSTS,
            );
            set_check(f.log_hosts, f.value.logging_hosts);
            // Genel, continued: the surface depth of the whole application, and
            // whether a site's own download entries are offered in the browser.
            // Both stay on the everyday page, because both are everyday
            // choices; the mode selector is how the dialog gets back to the
            // simple rows after it grew.
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Arayüz düzeyi:", "Interface level:"),
                0,
            );
            f.ui_mode = dialog_combo(dlg.hwnd, dlg.font, S_UI_MODE);
            combo_add(f.ui_mode, crate::i18n::ui("Basit", "Basic"));
            combo_add(f.ui_mode, crate::i18n::ui("Gelişmiş", "Advanced"));
            combo_select(f.ui_mode, if simple { 0 } else { 1 });
            f.site_entries = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Site indirme girişlerini tarayıcıda göster",
                    "Show site download entries in the browser",
                ),
                S_SITE_ENTRIES,
            );
            set_check(f.site_entries, f.value.site_entries);
            // Arayüz dili: the switch itself. It rides the mode row because the
            // page has no row to spare.
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Arayüz dili:", "Interface language:"),
                0,
            );
            f.ui_language = dialog_combo(dlg.hwnd, dlg.font, S_UI_LANGUAGE);
            for info in &crate::i18n::LANGUAGES {
                combo_add(f.ui_language, info.name);
            }
            let stored = crate::i18n::code_of(&f.value.ui_language);
            combo_select(
                f.ui_language,
                crate::i18n::LANGUAGES
                    .iter()
                    .position(|info| info.code == stored)
                    .unwrap_or(0) as i32,
            );
            // Labels of the two transfer rows the simple page shows. They are
            // separate statics so the advanced page keeps its own wording for
            // the same two fields instead of one label serving two surfaces.
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Eşzamanlı indirme (1–16):", "Concurrent downloads (1–16):"),
                0,
            );
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Bağlantı sayısı (1–16):", "Connection count (1–16):"),
                0,
            );
            // Ağ: proxy, the scheduled speed limit and the behaviour switches of a
            // running download. Labels 15..=21 in creation order.
            dialog_label(dlg.hwnd, dlg.font, crate::i18n::ui("Proxy:", "Proxy:"), 0);
            f.proxy_mode = dialog_combo(dlg.hwnd, dlg.font, S_PROXY_MODE);
            combo_add(
                f.proxy_mode,
                crate::i18n::ui("Windows ayarı", "Windows setting"),
            );
            combo_add(f.proxy_mode, crate::i18n::ui("Proxy yok", "No proxy"));
            combo_add(f.proxy_mode, crate::i18n::ui("Elle", "Manual"));
            combo_select(
                f.proxy_mode,
                match f.value.proxy.mode.as_str() {
                    "none" => 1,
                    "manual" => 2,
                    _ => 0,
                },
            );
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Proxy adresi:", "Proxy address:"),
                0,
            );
            f.proxy_url = dialog_edit(dlg.hwnd, dlg.font, S_PROXY_URL, false, false);
            set_text(f.proxy_url, &f.value.proxy.url);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Proxy kullanıcı adı:", "Proxy user name:"),
                0,
            );
            f.proxy_user = dialog_edit(dlg.hwnd, dlg.font, S_PROXY_USER, false, false);
            set_text(f.proxy_user, &f.value.proxy.username);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Proxy parolası (boş = değiştirme):",
                    "Proxy password (empty = keep):",
                ),
                0,
            );
            f.proxy_pass = control(
                dlg.hwnd,
                "EDIT",
                "",
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | WS_BORDER
                    | ES_AUTOHSCROLL as u32
                    | ES_PASSWORD as u32,
                WS_EX_CLIENTEDGE,
                S_PROXY_PASS,
            );
            apply_font(f.proxy_pass, dlg.font);
            f.speed_schedule = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Saatli hız sınırı", "Scheduled speed limit"),
                S_SPEED_SCHEDULE,
            );
            set_check(f.speed_schedule, f.value.speed_schedule_enabled);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Başlangıç:", "Start:"),
                0,
            );
            f.speed_start = dialog_edit(dlg.hwnd, dlg.font, S_SPEED_START, false, false);
            set_text(f.speed_start, &f.value.speed_schedule_start);
            dialog_label(dlg.hwnd, dlg.font, crate::i18n::ui("Bitiş:", "End:"), 0);
            f.speed_end = dialog_edit(dlg.hwnd, dlg.font, S_SPEED_END, false, false);
            set_text(f.speed_end, &f.value.speed_schedule_end);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Saatli sınır (KiB/sn):", "Scheduled limit (KiB/s):"),
                0,
            );
            f.speed_kib = dialog_edit(dlg.hwnd, dlg.font, S_SPEED_KIB, false, true);
            set_text(f.speed_kib, &f.value.speed_schedule_kib.to_string());
            f.keep_awake = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "İndirme sürerken bilgisayarın uykuya geçmesini engelle",
                    "Keep the computer awake while downloads run",
                ),
                S_KEEP_AWAKE,
            );
            set_check(f.keep_awake, f.value.keep_awake);
            f.sound = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "İndirme tamamlanınca ses çal",
                    "Play a sound when a download completes",
                ),
                S_SOUND,
            );
            set_check(f.sound, f.value.completion_sound);
            f.takeover = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Tarayıcı indirmelerini devral (dosya türlerine göre)",
                    "Take over browser downloads (by file type)",
                ),
                S_TAKEOVER,
            );
            set_check(f.takeover, f.value.browser_takeover);
            f.ask = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Tarayıcıdan gelen indirmelerin klasörünü sor",
                    "Ask for the folder of downloads from the browser",
                ),
                S_ASK,
            );
            set_check(f.ask, f.value.ask_browser_downloads);
            // Davranış: labels 22 and 23 in creation order.
            f.completion_card = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "İndirme bitince sağ altta açma kartı göster",
                    "Show an open card at the bottom right when a download completes",
                ),
                S_CARD,
            );
            set_check(f.completion_card, f.value.completion_card);
            f.metered = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Ölçülü (tarifeli) bağlantıda indirmeleri beklet",
                    "Hold downloads on a metered connection",
                ),
                S_METERED,
            );
            set_check(f.metered, f.value.pause_on_metered);
            f.battery_saver = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Windows pil tasarrufu açıkken indirmeleri beklet",
                    "Hold downloads while Windows Battery saver is on",
                ),
                S_BATTERY_SAVER,
            );
            set_check(f.battery_saver, f.value.pause_on_battery_saver);
            f.hotkey = dialog_check(dlg.hwnd, dlg.font, hotkey_label(), S_HOTKEY);
            set_check(f.hotkey, f.value.global_hotkey);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Tamamlanana çift tıklama:",
                    "Double-click on a completed row:",
                ),
                0,
            );
            f.double_click = dialog_combo(dlg.hwnd, dlg.font, S_DOUBLE_CLICK);
            combo_add(
                f.double_click,
                crate::i18n::ui("Dosyayı aç", "Open the file"),
            );
            combo_add(
                f.double_click,
                crate::i18n::ui("Klasörde göster", "Show in folder"),
            );
            combo_select(
                f.double_click,
                if f.value.double_click == "folder" {
                    1
                } else {
                    0
                },
            );
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Tamamlananları listeden kaldır (gün, 0 = hiç):",
                    "Remove completed from the list (days, 0 = never):",
                ),
                0,
            );
            f.history = dialog_edit(dlg.hwnd, dlg.font, S_HISTORY, false, true);
            set_text(f.history, &f.value.history_days.to_string());
            f.file_program_label = dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Biten her dosya için program:",
                    "Program for each finished file:",
                ),
                0,
            );
            f.file_program = dialog_edit(dlg.hwnd, dlg.font, S_FILE_PROGRAM, false, false);
            set_text(f.file_program, &f.value.file_program.to_string_lossy());
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Gözat...", "Browse..."),
                S_FILE_PROGRAM_BROWSE,
                false,
            );
            f.file_arguments_label = dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Argümanları ({file} = dosya):",
                    "Its arguments ({file} = the file):",
                ),
                0,
            );
            f.file_arguments = dialog_edit(dlg.hwnd, dlg.font, S_FILE_ARGUMENTS, false, false);
            set_text(f.file_arguments, &f.value.file_program_arguments);
            // Genel: the theme row. Its statics are created last so the label
            // indexes above stay as they are.
            f.theme_label = dialog_label(dlg.hwnd, dlg.font, crate::i18n::ui("Tema:", "Theme:"), 0);
            f.theme = dialog_combo(dlg.hwnd, dlg.font, S_THEME);
            combo_add(f.theme, crate::i18n::ui("Klasik", "Classic"));
            combo_add(f.theme, crate::i18n::ui("Modern", "Modern"));
            combo_select(f.theme, f.value.modern_theme() as i32);
            f.theme_note = dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Yeniden başlatınca geçerli olur",
                    "Takes effect after a restart",
                ),
                0,
            );
            f.color_mode_label = dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Renk modu:", "Color mode:"),
                0,
            );
            f.color_mode = dialog_combo(dlg.hwnd, dlg.font, S_COLOR_MODE);
            combo_add(f.color_mode, crate::i18n::ui("Açık", "Light"));
            combo_add(f.color_mode, crate::i18n::ui("Koyu", "Dark"));
            combo_add(
                f.color_mode,
                crate::i18n::ui("Windows'u izle", "Follow Windows"),
            );
            let mode = f.value.color_mode();
            combo_select(
                f.color_mode,
                COLOR_MODES
                    .iter()
                    .position(|item| *item == mode)
                    .unwrap_or(0) as i32,
            );
            f.takeover_types_label = dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Devralınacak dosya türleri:", "File types to take over:"),
                0,
            );
            f.takeover_types = dialog_edit(dlg.hwnd, dlg.font, S_TAKEOVER_TYPES, false, false);
            set_text(f.takeover_types, &f.value.takeover_extensions.join(" "));
            let default_types = dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Varsayılan", "Default"),
                S_TAKEOVER_DEFAULT,
                false,
            );
            f.takeover_sites_label = dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Tarayıcıya bırakılacak siteler:",
                    "Sites left to the browser:",
                ),
                0,
            );
            f.takeover_sites = dialog_edit(dlg.hwnd, dlg.font, S_TAKEOVER_SITES, false, false);
            set_text(f.takeover_sites, &f.value.takeover_excluded_hosts.join(" "));
            // The takeover, its two lists and the folder question are the last rows of the
            // Behaviour page. A field's label stays in front of it: screen readers name the field by
            // it.
            tab_order(
                f.history,
                &[
                    f.takeover,
                    f.takeover_types_label,
                    f.takeover_types,
                    default_types,
                    f.takeover_sites_label,
                    f.takeover_sites,
                    f.ask,
                ],
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kaydet", "Save"),
                S_OK,
                true,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("İptal", "Cancel"),
                D_CANCEL,
                false,
            );
            // Modern: WinUI boxes and tabs.
            if modern() {
                for combo in settings_combos(f) {
                    subclass(combo, combo_proc);
                }
                size_selector_tabs(tabs, dlg.dpi);
            }
            // Tab order follows the order the controls were created in, and the
            // General page's first row (level, language) and its checkboxes
            // were created after the advanced rows. Put the General page's
            // controls first, in the order the layout shows them; the other
            // pages' controls and the buttons keep their creation order behind
            // them, and a control hidden by the current page is skipped anyway.
            let mut order = vec![
                f.ui_mode,
                f.ui_language,
                f.dir,
                GetDlgItem(dlg.hwnd, S_BROWSE),
                f.max_active,
                f.connections,
            ];
            if simple {
                order.extend([
                    f.site_entries,
                    f.startup,
                    f.tray,
                    f.notify,
                    f.color_mode,
                    f.theme,
                ]);
            } else {
                order.extend([
                    f.mode_video,
                    f.mode_file,
                    f.mode_audio,
                    f.clipboard,
                    f.startup,
                    f.tray,
                    f.notify,
                    f.color_mode,
                    f.theme,
                    f.site_entries,
                    f.schedule,
                    f.start,
                    f.end,
                ]);
            }
            order.extend([
                f.update_check,
                GetDlgItem(dlg.hwnd, ID_SETTINGS_CHECK_UPDATES),
                GetDlgItem(dlg.hwnd, ID_SETTINGS_INSTALL_EXTENSION),
                GetDlgItem(dlg.hwnd, ID_SETTINGS_REOPEN_WIZARD),
            ]);
            tab_order(tabs, &order);
            if modern() {
                // The surface of the pinned command bar and the error line: on
                // top of the page, so the page scrolls under it. It takes no
                // focus and no click.
                let bar = control(
                    dlg.hwnd,
                    "STATIC",
                    "",
                    WS_CHILD | WS_VISIBLE | SS_OWNERDRAW,
                    0,
                    S_BAR,
                );
                SetWindowPos(
                    bar,
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        DialogKind::Tools(f) => {
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Video/ses indirmeleri için medya bileşenlerinin durumu:",
                    "Status of the media components for video/audio downloads:",
                ),
                0,
            );
            f.status = control(
                dlg.hwnd,
                "EDIT",
                crate::i18n::ui("Durum okunuyor...", "Reading status..."),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | WS_BORDER
                    | ES_MULTILINE as u32
                    | ES_READONLY as u32
                    | ES_AUTOVSCROLL as u32
                    | WS_VSCROLL,
                WS_EX_CLIENTEDGE,
                T_STATUS,
            );
            apply_font(f.status, dlg.font);
            f.progress = control(
                dlg.hwnd,
                "msctls_progress32",
                "",
                WS_CHILD | WS_VISIBLE,
                0,
                T_PROGRESS,
            );
            SendMessageW(f.progress, PBM_SETRANGE32, 0, 100);
            if modern() {
                subclass(f.progress, modern_progress_proc);
            }
            f.install = dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Eksikleri kur", "Install missing"),
                T_INSTALL,
                false,
            );
            f.update = dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Tümünü güncelle", "Update all"),
                T_UPDATE,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Tarayıcı bağlantısı...", "Browser connection..."),
                T_BROWSER,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kapat", "Close"),
                D_CANCEL,
                false,
            );
            SetTimer(dlg.hwnd, TIMER_DIALOG, 300, None);
        }
        DialogKind::Queues(f) => {
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kuyruklar:", "Queues:"),
                0,
            );
            f.list = form_list(dlg.hwnd, dlg.font, Q_LIST, LBS_NOTIFY as u32);
            dialog_label(dlg.hwnd, dlg.font, crate::i18n::ui("Ad:", "Name:"), 0);
            f.name = dialog_edit(dlg.hwnd, dlg.font, Q_NAME, false, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Eşzamanlılık (1–16):", "Concurrency (1–16):"),
                0,
            );
            f.concurrency = dialog_edit(dlg.hwnd, dlg.font, Q_CONCURRENCY, false, true);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Bitiş eylemi:", "Completion action:"),
                0,
            );
            f.completion = dialog_combo(dlg.hwnd, dlg.font, Q_COMPLETION);
            for label in [
                crate::i18n::ui("Hiçbir şey", "Do nothing"),
                crate::i18n::ui("Bildirim", "Notification"),
                crate::i18n::ui("Bilgisayarı kapat", "Shut down the computer"),
                crate::i18n::ui("Seçili programı çalıştır", "Run the selected program"),
            ] {
                combo_add(f.completion, label);
            }
            f.enabled = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kuyruk etkin", "Queue enabled"),
                Q_ENABLED,
            );
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Zaman pencereleri: satır başına günler SS:DD-SS:DD · Pzt=0, Paz=6 · boş: her zaman",
                    "Time windows: days per line HH:MM-HH:MM · Mon=0, Sun=6 · empty: always",
                ),
                0,
            );
            f.windows = dialog_edit(dlg.hwnd, dlg.font, Q_WINDOWS, true, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Dönem kotası (bayt; 0: sınırsız):",
                    "Quota (bytes; 0: unlimited):",
                ),
                0,
            );
            f.quota = dialog_edit(dlg.hwnd, dlg.font, Q_QUOTA, false, true);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Programın tam yolu (yalnız program eylemi):",
                    "Full program path (program action only):",
                ),
                0,
            );
            f.program = dialog_edit(dlg.hwnd, dlg.font, Q_PROGRAM, false, false);
            // The caption column is 300 px wide; the long form used to wrap and clip
            // into the row below. The edit itself takes a JSON array.
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Program bağımsız değişkenleri (JSON)",
                    "Program arguments (JSON)",
                ),
                0,
            );
            f.arguments = dialog_edit(dlg.hwnd, dlg.font, Q_ARGUMENTS, true, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "İptal edilebilir geri sayım (saniye):",
                    "Cancellable countdown (seconds):",
                ),
                0,
            );
            f.delay = dialog_edit(dlg.hwnd, dlg.font, Q_DELAY, false, true);
            f.countdown = dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Etkin bitiş geri sayımı yok.",
                    "No active completion countdown.",
                ),
                Q_COUNTDOWN,
            );
            for (id, label) in [
                (Q_CREATE, crate::i18n::ui("Oluştur", "Create")),
                (Q_RENAME, crate::i18n::ui("Ad değiştir", "Rename")),
                (Q_DELETE, crate::i18n::ui("Sil", "Delete")),
                (
                    Q_UPDATE,
                    crate::i18n::ui("Politikayı kaydet", "Save policy"),
                ),
                (
                    Q_MOVE_JOB,
                    crate::i18n::ui("Seçili işi taşı", "Move selected job"),
                ),
                (
                    Q_CANCEL_COMPLETION,
                    crate::i18n::ui("Geri sayımı iptal", "Cancel countdown"),
                ),
            ] {
                dialog_button(dlg.hwnd, dlg.font, label, id, false);
            }
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kapat", "Close"),
                D_CANCEL,
                false,
            );
            if let Err(error) = refresh_queue_controls(dlg.hwnd, f, &dlg.app.snapshot()) {
                crate::logging::record(
                    crate::logging::Event::warn("gui.queue_controls")
                        .detail(format!("The queue controls could not be loaded: {error:#}")),
                );
            }
            if modern() {
                subclass(f.completion, combo_proc);
                // Tab follows the rows Modern lays the fields out in.
                let button = |id: i32| GetDlgItem(dlg.hwnd, id);
                tab_order(
                    f.list,
                    &[
                        f.name,
                        button(Q_CREATE),
                        button(Q_RENAME),
                        button(Q_DELETE),
                        f.concurrency,
                        f.quota,
                        f.delay,
                        f.enabled,
                        f.completion,
                        button(Q_UPDATE),
                        button(Q_MOVE_JOB),
                        button(Q_CANCEL_COMPLETION),
                        f.program,
                        f.arguments,
                        f.windows,
                    ],
                );
            }
            SetTimer(dlg.hwnd, TIMER_DIALOG, 300, None);
        }
        DialogKind::Rules(f) => {
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Kurallar (seçili satır düzenlenir; seçim yoksa yeni eklenir):",
                    "Rules (edit the selected row; with no selection a new rule is added):",
                ),
                0,
            );
            f.list = form_list(dlg.hwnd, dlg.font, R_LIST, LBS_NOTIFY as u32);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Tam host (boş = her host):",
                    "Exact host (empty = every host):",
                ),
                0,
            );
            f.host = dialog_edit(dlg.hwnd, dlg.font, R_HOST, false, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Dosya türleri (zip, pdf; boş = hepsi):",
                    "File types (zip, pdf; empty = all):",
                ),
                0,
            );
            f.extensions = dialog_edit(dlg.hwnd, dlg.font, R_EXTENSIONS, false, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Hedef klasör:", "Target folder:"),
                0,
            );
            f.dir = dialog_edit(dlg.hwnd, dlg.font, R_DIR, false, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Öncelik:", "Priority:"),
                0,
            );
            f.priority = dialog_edit(dlg.hwnd, dlg.font, R_PRIORITY, false, true);
            set_text(f.priority, "0");
            f.subdomains = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Alt hostları dahil et", "Include subdomains"),
                R_SUBDOMAINS,
            );
            f.file = dialog_check(dlg.hwnd, dlg.font, crate::i18n::ui("Dosya", "File"), R_FILE);
            f.video = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Video", "Video"),
                R_VIDEO,
            );
            f.audio = dialog_check(dlg.hwnd, dlg.font, crate::i18n::ui("Ses", "Audio"), R_AUDIO);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Yeni kural", "New rule"),
                R_NEW,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Ekle / güncelle", "Add / update"),
                R_SAVE,
                true,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Seçileni kaldır", "Remove selected"),
                R_REMOVE,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kapat", "Close"),
                D_CANCEL,
                false,
            );
            refresh_rule_list(f, &dlg.app.snapshot().settings.folder_rules);
        }
        DialogKind::Crawler(f) => {
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Başlangıç URL'si:", "Starting URL:"),
                0,
            );
            f.url = dialog_edit(dlg.hwnd, dlg.font, C_URL, false, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Derinlik:", "Depth:"),
                0,
            );
            f.depth = dialog_edit(dlg.hwnd, dlg.font, C_DEPTH, false, true);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("En fazla sayfa:", "Maximum pages:"),
                0,
            );
            f.pages = dialog_edit(dlg.hwnd, dlg.font, C_PAGES, false, true);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("En fazla aday:", "Maximum candidates:"),
                0,
            );
            f.candidates = dialog_edit(dlg.hwnd, dlg.font, C_CANDIDATES, false, true);
            let policy = dlg.app.snapshot().settings.crawler_policy.clone();
            set_text(f.depth, &policy.max_depth.to_string());
            set_text(f.pages, &policy.max_pages.to_string());
            set_text(f.candidates, &policy.max_candidates.to_string());
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Sınırlarla tara", "Scan within limits"),
                C_SCAN,
                true,
            );
            // Modern's card names the result list; Classic keeps its layout.
            if modern() {
                dialog_label(
                    dlg.hwnd,
                    dlg.font,
                    crate::i18n::ui("Bulunan adaylar", "Found candidates"),
                    0,
                );
            }
            f.list = form_list(dlg.hwnd, dlg.font, C_LIST, LBS_EXTENDEDSEL as u32);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Yalnız seçilen adayları ekle",
                    "Add only the selected candidates",
                ),
                C_ADD,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kapat", "Close"),
                D_CANCEL,
                false,
            );
        }
        DialogKind::PageLinks(f) => create_page_links(dlg, f),
        DialogKind::Synchronization(f) => {
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Eşitleme kayıtları:", "Sync policies:"),
                0,
            );
            f.list = form_list(dlg.hwnd, dlg.font, Y_LIST, LBS_NOTIFY as u32);
            dialog_label(dlg.hwnd, dlg.font, "URL:", 0);
            f.url = dialog_edit(dlg.hwnd, dlg.font, Y_URL, false, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Hedef dosya:", "Target file:"),
                0,
            );
            f.dir = dialog_edit(dlg.hwnd, dlg.font, Y_DIR, false, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kontrol aralığı (dakika):", "Check interval (minutes):"),
                0,
            );
            f.interval = dialog_edit(dlg.hwnd, dlg.font, Y_INTERVAL, false, true);
            set_text(f.interval, "60");
            f.enabled = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Periyodik kontrol etkin", "Periodic check enabled"),
                Y_ENABLED,
            );
            set_check(f.enabled, true);
            f.overwrite = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Eski dosyayı değiştir (varsayılan: sürüm koru)",
                    "Replace the old file (default: keep versions)",
                ),
                Y_OVERWRITE,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Yeni kayıt", "New record"),
                Y_NEW,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Ekle / güncelle", "Add / update"),
                Y_SAVE,
                true,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Seçileni kaldır", "Remove selected"),
                Y_REMOVE,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Şimdi kontrol et", "Check now"),
                Y_RUN,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kapat", "Close"),
                D_CANCEL,
                false,
            );
            refresh_sync_list(f, &dlg.app.snapshot().settings.synchronization_policies);
        }
        DialogKind::Events(f) => {
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Son olaylar (en yeni altta):",
                    "Latest events (newest at bottom):",
                ),
                0,
            );
            f.list = form_list(dlg.hwnd, dlg.font, E_LIST, 0);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Günlük klasörünü aç", "Open log folder"),
                E_OPEN,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Teşhis paketi oluştur", "Create a diagnostic package"),
                E_PACKAGE,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kapat", "Close"),
                E_CLOSE,
                false,
            );
            refresh_event_list(f);
            SetTimer(dlg.hwnd, TIMER_DIALOG, 300, None);
        }
        DialogKind::Speed(f) => {
            dialog_label(dlg.hwnd, dlg.font, &speed_limit_text(f.ids.len()), 0);
            f.edit = dialog_edit(dlg.hwnd, dlg.font, SP_EDIT, false, true);
            set_text(f.edit, &f.initial.to_string());
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Uygula", "Apply"),
                SP_OK,
                true,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("İptal", "Cancel"),
                D_CANCEL,
                false,
            );
            SetFocus(f.edit);
        }
        DialogKind::Rename(f) => {
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Yeni dosya adı:", "New file name:"),
                0,
            );
            f.edit = dialog_edit(dlg.hwnd, dlg.font, RN_EDIT, false, false);
            set_text(f.edit, &f.initial);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Yeniden adlandır", "Rename"),
                RN_OK,
                true,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("İptal", "Cancel"),
                D_CANCEL,
                false,
            );
            SetFocus(f.edit);
        }
        DialogKind::Logins(f) => {
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Dosya indirmelerinde yalnız bu sunuculara gönderilen HTTP Basic girişleri:",
                    "HTTP Basic logins sent to exactly these hosts for file downloads:",
                ),
                0,
            );
            f.list = form_list(dlg.hwnd, dlg.font, L_LIST, LBS_NOTIFY as u32);
            dialog_label(dlg.hwnd, dlg.font, crate::i18n::ui("Sunucu:", "Host:"), 0);
            f.host = dialog_edit(dlg.hwnd, dlg.font, L_HOST, false, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kullanıcı adı:", "User name:"),
                0,
            );
            f.user = dialog_edit(dlg.hwnd, dlg.font, L_USER, false, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Parola (boş = değiştirme):", "Password (empty = keep):"),
                0,
            );
            f.pass = control(
                dlg.hwnd,
                "EDIT",
                "",
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | WS_BORDER
                    | ES_AUTOHSCROLL as u32
                    | ES_PASSWORD as u32,
                WS_EX_CLIENTEDGE,
                L_PASS,
            );
            apply_font(f.pass, dlg.font);
            f.allow_http = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Şifresiz HTTP bağlantısında da gönder",
                    "Also send over unencrypted HTTP",
                ),
                L_ALLOW_HTTP,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Ekle / güncelle", "Add / update"),
                L_ADD,
                true,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kaldır", "Remove"),
                L_REMOVE,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kaydet", "Save"),
                L_SAVE,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kapat", "Close"),
                D_CANCEL,
                false,
            );
            refresh_login_list(f);
        }
        DialogKind::JobLog(f) => {
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Bu indirmenin kayıtları (en yeni altta):",
                    "Logs for this download (newest at bottom):",
                ),
                0,
            );
            f.list = form_list(dlg.hwnd, dlg.font, J_LIST, 0);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kopyala", "Copy"),
                J_COPY,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Günlük klasörünü aç", "Open log folder"),
                J_OPEN,
                false,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kapat", "Close"),
                J_CLOSE,
                false,
            );
            refresh_job_log(f);
            SetTimer(dlg.hwnd, TIMER_DIALOG, 300, None);
        }
        DialogKind::Media(f) => {
            f.summary = control(
                dlg.hwnd,
                "EDIT",
                crate::i18n::ui("Çözünürlükler hazırlanıyor...", "Preparing resolutions..."),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_BORDER
                    | ES_MULTILINE as u32
                    | ES_READONLY as u32
                    | ES_AUTOVSCROLL as u32,
                WS_EX_CLIENTEDGE,
                M_SUMMARY,
            );
            apply_font(f.summary, dlg.font);
            // The popup this replaces let the user edit the saved name, so the
            // picker keeps an editable field next to the source name.
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Dosya adı:", "File name:"),
                0,
            );
            f.name = dialog_edit(dlg.hwnd, dlg.font, M_NAME, false, false);
            dialog_label(dlg.hwnd, dlg.font, crate::i18n::ui("Çıktı:", "Output:"), 0);
            f.kind = dialog_combo(dlg.hwnd, dlg.font, M_KIND);
            let modes = dlg.app.snapshot().settings.usage_modes;
            if modes.video {
                combo_add(f.kind, crate::i18n::ui("MP4 video", "MP4 video"));
                f.kind_values
                    .push((DownloadKind::Video, Some("mp4".into())));
                combo_add(f.kind, crate::i18n::ui("MKV video", "MKV video"));
                f.kind_values
                    .push((DownloadKind::Video, Some("mkv".into())));
            }
            if modes.audio {
                combo_add(f.kind, crate::i18n::ui("Yalnız ses", "Audio only"));
                f.kind_values.push((DownloadKind::Audio, None));
            }
            let preferred = f
                .kind_values
                .iter()
                .position(|(kind, container)| {
                    (*kind == DownloadKind::Audio && f.base.kind == DownloadKind::Audio)
                        || (*kind == DownloadKind::Video
                            && f.base.kind != DownloadKind::Audio
                            && container.as_deref()
                                == Some(f.base.container.as_deref().unwrap_or("mp4")))
                })
                .unwrap_or(0);
            combo_select(f.kind, preferred as i32);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Kalite (tam biçim; codec/FPS/HDR ayrıntıları listelenir):",
                    "Quality (full format; codec/FPS/HDR details listed):",
                ),
                0,
            );
            f.format = dialog_combo(dlg.hwnd, dlg.font, M_FORMAT);
            combo_add(
                f.format,
                crate::i18n::ui("En iyi kalite (otomatik)", "Best quality (automatic)"),
            );
            combo_select(f.format, 0);
            f.size = dialog_label(dlg.hwnd, dlg.font, "", 0);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Ses dönüştürme biçimi:", "Audio conversion format:"),
                0,
            );
            f.audio = dialog_combo(dlg.hwnd, dlg.font, M_AUDIO);
            for a in [
                crate::i18n::ui("Özgün ses", "Original audio"),
                "mp3",
                "m4a",
                "opus",
                "flac",
            ] {
                combo_add(f.audio, a);
            }
            combo_select(f.audio, 0);
            f.embed_tags = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Başlık, kapak ve bölümleri medya dosyasına yaz",
                    "Write title, cover and chapters into media files",
                ),
                M_EMBED_TAGS,
            );
            set_check(f.embed_tags, f.base.embed_tags == Some(true));
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Ses parçaları (Ctrl/Shift; boş = özgün):",
                    "Audio tracks (Ctrl/Shift; empty = original):",
                ),
                0,
            );
            f.audio_tracks = if modern() {
                modern_list(
                    dlg.hwnd,
                    dlg.font,
                    ID_MEDIA_AUDIO_TRACKS,
                    (LBS_EXTENDEDSEL | LBS_NOTIFY) as u32,
                )
            } else {
                control(
                    dlg.hwnd,
                    "LISTBOX",
                    "",
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | WS_BORDER
                        | WS_VSCROLL
                        | LBS_EXTENDEDSEL as u32
                        | LBS_NOINTEGRALHEIGHT as u32
                        | LBS_NOTIFY as u32,
                    WS_EX_CLIENTEDGE,
                    ID_MEDIA_AUDIO_TRACKS,
                )
            };
            apply_font(f.audio_tracks, dlg.font);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Yerleşik altyazılar (Ctrl/Shift, çoklu):",
                    "Embedded subtitles (Ctrl/Shift, multiple):",
                ),
                0,
            );
            f.subtitles = if modern() {
                modern_list(
                    dlg.hwnd,
                    dlg.font,
                    ID_MEDIA_SUBTITLE_TRACKS,
                    LBS_EXTENDEDSEL as u32,
                )
            } else {
                control(
                    dlg.hwnd,
                    "LISTBOX",
                    "",
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | WS_BORDER
                        | WS_VSCROLL
                        | LBS_EXTENDEDSEL as u32
                        | LBS_NOINTEGRALHEIGHT as u32,
                    WS_EX_CLIENTEDGE,
                    ID_MEDIA_SUBTITLE_TRACKS,
                )
            };
            apply_font(f.subtitles, dlg.font);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Harici altyazı URL'si (VTT/SRT):",
                    "External subtitle URL (VTT/SRT):",
                ),
                0,
            );
            f.external_url = dialog_edit(dlg.hwnd, dlg.font, ID_MEDIA_EXTERNAL_URL, false, false);
            dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Dil kodu:", "Language code:"),
                0,
            );
            f.external_language =
                dialog_edit(dlg.hwnd, dlg.font, ID_MEDIA_EXTERNAL_LANGUAGE, false, false);
            dialog_label(dlg.hwnd, dlg.font, crate::i18n::ui("Etiket:", "Label:"), 0);
            f.external_label =
                dialog_edit(dlg.hwnd, dlg.font, ID_MEDIA_EXTERNAL_LABEL, false, false);
            f.external_kind = dialog_combo(dlg.hwnd, dlg.font, ID_MEDIA_EXTERNAL_KIND);
            combo_add(f.external_kind, "VTT");
            combo_add(f.external_kind, "SRT");
            combo_select(f.external_kind, 0);
            f.external_default = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Varsayılan", "Default"),
                ID_MEDIA_EXTERNAL_DEFAULT,
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Altyazıyı ekle", "Add subtitle"),
                ID_MEDIA_EXTERNAL_ADD,
                false,
            );
            f.external_list = if modern() {
                modern_list(dlg.hwnd, dlg.font, ID_MEDIA_EXTERNAL_LIST, 0)
            } else {
                control(
                    dlg.hwnd,
                    "LISTBOX",
                    "",
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | WS_BORDER
                        | WS_VSCROLL
                        | LBS_NOINTEGRALHEIGHT as u32,
                    WS_EX_CLIENTEDGE,
                    ID_MEDIA_EXTERNAL_LIST,
                )
            };
            apply_font(f.external_list, dlg.font);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Seçileni kaldır", "Remove selected"),
                ID_MEDIA_EXTERNAL_REMOVE,
                false,
            );
            f.full_verification = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "İndirme sonunda tam içerik doğrulaması yap",
                    "Verify full content after the download finishes",
                ),
                ID_MEDIA_FULL_VERIFICATION,
            );
            set_check(f.full_verification, f.base.full_verification);
            f.playlist = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Playlist'i indir", "Download the playlist"),
                M_PLAYLIST,
            );
            set_check(f.playlist, f.base.playlist);
            // Renewal binds an awaiting-source job to this exact handoff
            // (BeginSourceRefresh + CompleteSourceRefresh); it never queues a
            // second download for the same selection. The row is compact: the
            // combo names the pending jobs it can rebind.
            f.renew_job = dialog_combo(dlg.hwnd, dlg.font, M_RENEW_JOB);
            combo_add(
                f.renew_job,
                crate::i18n::ui("Bekleyen iş yok", "No pending job"),
            );
            f.renew_restart = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("İndirmeyi yeniden başlat", "Restart the download"),
                M_RENEW_RESTART,
            );
            set_check(f.renew_restart, true);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kaynağı yenile", "Refresh source"),
                M_RENEW,
                false,
            );
            enable_control(GetDlgItem(dlg.hwnd, M_RENEW), false);
            enable_control(f.renew_job, false);
            enable_control(f.renew_restart, false);
            refresh_external_subtitle_list(f);
            f.playlist_items = dialog_edit(dlg.hwnd, dlg.font, M_PLAYLIST_ITEMS, false, false);
            let cue = wide(crate::i18n::ui("öğeler: 1-10,15", "items: 1-10,15"));
            SendMessageW(f.playlist_items, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);
            if modern() {
                subclass(f.playlist_items, cue_proc);
            }
            if let Some(items) = &f.base.playlist_items {
                set_text(f.playlist_items, items);
            }
            f.remember = dialog_check(
                dlg.hwnd,
                dlg.font,
                &crate::i18n::ui_format!(
                    "{0} için bu seçimi hatırla ve bir daha sorma",
                    "Remember this choice for {0} and don't ask again",
                    if f.host.is_empty() {
                        crate::i18n::ui("Bu site", "this site")
                    } else {
                        f.host.as_str()
                    }
                ),
                M_REMEMBER,
            );
            set_check(f.remember, f.auto_queue);
            f.from_start = dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Yayının başından itibaren indir",
                    "Download from the stream's beginning",
                ),
                M_FROM_START,
            );
            show_control(f.from_start, false);
            f.thumbnail = control(
                dlg.hwnd,
                "STATIC",
                "",
                // SS_BITMAP | SS_CENTERIMAGE.
                WS_CHILD | 0x000E | 0x0200,
                0,
                M_THUMBNAIL,
            );
            // A control of a mirrored dialog draws mirrored; the picture keeps its own sides.
            SetWindowLongPtrW(
                f.thumbnail,
                GWL_EXSTYLE,
                GetWindowLongPtrW(f.thumbnail, GWL_EXSTYLE) & !(WS_EX_LAYOUTRTL as isize),
            );
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Gelişmiş seçenekler", "Advanced options"),
                D_ADVANCED,
                false,
            );
            // Only a failed analysis has anything to report, so the button is
            // created hidden and the picker's own timer shows it together with
            // the error line it belongs to.
            let report = dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Hata bildir", "Report problem"),
                M_REPORT,
                false,
            );
            show_control(report, false);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("İndir", "Download"),
                M_QUEUE,
                true,
            );
            f.video_formats.clear();
            enable_control(GetDlgItem(dlg.hwnd, M_QUEUE), false);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("MP3 olarak indir", "Download as MP3"),
                M_MP3,
                false,
            );
            enable_control(GetDlgItem(dlg.hwnd, M_MP3), false);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("İptal", "Cancel"),
                D_CANCEL,
                false,
            );
            if modern() {
                for combo in [f.kind, f.format, f.audio, f.external_kind, f.renew_job] {
                    subclass(combo, combo_proc);
                }
            }
            // Until the analysis loads, the picker shows what it is doing in
            // place of a form it cannot fill yet.
            f.prep_title = dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("İndirme hazırlanıyor...", "Preparing the download..."),
                0,
            );
            if f.title_font.is_null() {
                let (points, weight, faces) = card_font_spec(true, modern());
                f.title_font = make_face_font(dlg.dpi, points, weight, faces);
            }
            apply_font(f.prep_title, f.title_font);
            f.prep_detail = dialog_label(dlg.hwnd, dlg.font, "", 0);
            f.prep_bar = control(
                dlg.hwnd,
                "msctls_progress32",
                "",
                WS_CHILD | WS_VISIBLE | PBS_MARQUEE,
                0,
                0,
            );
            SendMessageW(f.prep_bar, PBM_SETMARQUEE, 1, SWEEP_FRAME_MS as isize);
            if modern() {
                subclass(f.prep_bar, modern_progress_proc);
            }
            if !f.populated && !f.advanced {
                hold_media_form(dlg.hwnd, dlg.error, f);
            }
            SetTimer(dlg.hwnd, TIMER_DIALOG, 300, None);
        }
        DialogKind::Progress(f) => {
            // Created in reading order, which is also the Tab order in Classic.
            f.summary = dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("İndirme hazırlanıyor...", "Preparing the download..."),
                P_SUMMARY,
            );
            if f.title_font.is_null() {
                let (points, weight, faces) = card_font_spec(true, modern());
                f.title_font = make_face_font(dlg.dpi, points, weight, faces);
            }
            apply_font(f.summary, f.title_font);
            dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Küçült", "Minimize"),
                P_MINI,
                false,
            );
            dialog_check(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Üstte tut", "Keep on top"),
                P_PIN,
            );
            f.source = dialog_label(dlg.hwnd, dlg.font, "", P_SOURCE);
            f.hint = dialog_label(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui(
                    "Kapatmak indirmeyi durdurmaz; iptal için İptal et.",
                    "Closing does not stop the download; use Cancel to abort it.",
                ),
                P_HINT,
            );
            // One row per job the handoff queued: a playlist is worked one item
            // at a time, and the detail below always describes the row that is
            // selected rather than an arbitrary first one. The rows report the
            // user's own selection back, which is why they carry LBS_NOTIFY.
            f.list = if modern() {
                modern_list(dlg.hwnd, dlg.font, P_LIST, LBS_NOTIFY as u32)
            } else {
                control(
                    dlg.hwnd,
                    "LISTBOX",
                    "",
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | WS_BORDER
                        | WS_VSCROLL
                        | LBS_NOTIFY as u32
                        | LBS_NOINTEGRALHEIGHT as u32,
                    WS_EX_CLIENTEDGE,
                    P_LIST,
                )
            };
            apply_font(f.list, dlg.font);
            for (index, (tr, en)) in JOB_FACTS.iter().enumerate() {
                dialog_label(dlg.hwnd, dlg.font, crate::i18n::ui(tr, en), 0);
                f.facts[index] = dialog_label(dlg.hwnd, dlg.font, "-", P_FACTS + index as i32);
            }
            f.progress = control(
                dlg.hwnd,
                "msctls_progress32",
                "",
                WS_CHILD | WS_VISIBLE,
                0,
                P_PROGRESS,
            );
            SendMessageW(f.progress, PBM_SETRANGE32, 0, 1000);
            f.segment_bar = control(
                dlg.hwnd,
                "STATIC",
                "",
                WS_CHILD | WS_VISIBLE | SS_OWNERDRAW,
                0,
                P_SEGMENTS,
            );
            f.details_button = dialog_button(
                dlg.hwnd,
                dlg.font,
                details_label(f.details),
                P_DETAILS,
                false,
            );
            // Only a failed job has anything to report: the button is created
            // hidden and the job view shows it with the failure itself.
            f.report = dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Hata bildir", "Report problem"),
                P_REPORT,
                false,
            );
            show_control(f.report, false);
            f.status = control(
                dlg.hwnd,
                "EDIT",
                "",
                WS_CHILD
                    | WS_TABSTOP
                    | WS_BORDER
                    | ES_MULTILINE as u32
                    | ES_READONLY as u32
                    | ES_AUTOVSCROLL as u32
                    | WS_VSCROLL
                    | if f.details { WS_VISIBLE } else { 0 },
                WS_EX_CLIENTEDGE,
                P_STATUS,
            );
            apply_font(f.status, dlg.font);
            // The actions that leave the window open first, then the commit group, as the
            // command row shows them.
            f.open_file = dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Dosyayı aç", "Open file"),
                P_OPEN_FILE,
                false,
            );
            f.open_folder = dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Klasörde göster", "Show in folder"),
                P_OPEN_FOLDER,
                false,
            );
            f.action = dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Duraklat", "Pause"),
                P_ACTION,
                false,
            );
            f.cancel = dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("İptal et", "Cancel"),
                P_CANCEL,
                false,
            );
            f.close = dialog_button(
                dlg.hwnd,
                dlg.font,
                crate::i18n::ui("Kapat", "Close"),
                P_CLOSE,
                false,
            );
            if modern() {
                subclass(f.progress, modern_progress_proc);
            }
            enable_control(f.open_file, false);
            enable_control(f.open_folder, false);
            SetTimer(dlg.hwnd, TIMER_DIALOG, 300, None);
        }
    }
}

/// The job view's facts, label and value, in the order they are listed.
pub(super) const JOB_FACTS: [(&str, &str); 7] = [
    ("Durum:", "Status:"),
    ("Dosya boyutu:", "File size:"),
    ("İndirilen:", "Downloaded:"),
    ("Aktarım hızı:", "Transfer rate:"),
    ("Kalan süre:", "Time left:"),
    ("Sürdürme desteği:", "Resume support:"),
    ("Bağlantılar:", "Connections:"),
];

/// The job view's details button: what pressing it does.
pub(super) fn details_label(shown: bool) -> &'static str {
    if shown {
        crate::i18n::ui("Ayrıntıları gizle", "Hide details")
    } else {
        crate::i18n::ui("Ayrıntıları göster", "Show details")
    }
}

/// What an empty file name and an empty start time mean, shown inside the
/// empty fields of the New download dialog.
const ADD_CUES: [(&str, &str); 2] = [
    ("Sunucudan gelen ad", "Name from the server"),
    ("Boş bırakılırsa hemen", "Right away when empty"),
];
