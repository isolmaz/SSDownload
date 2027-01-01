#![windows_subsystem = "windows"]

use anyhow::{bail, Context, Result};
use serde_json::Value;
use ssdownload::{
    app::App,
    bridge, extension, gui,
    i18n::{self, ui},
    install, logging,
    model::*,
    paths::AppPaths,
    update::{self, process_age, WatchedStart},
};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
        HANDLE,
    },
    Storage::FileSystem::{GetFileType, FILE_TYPE_UNKNOWN},
    System::{
        Console::{AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE},
        Threading::{CreateMutexW, OpenMutexW, MUTEX_MODIFY_STATE},
    },
    UI::WindowsAndMessaging::{
        FindWindowExW, GetWindowThreadProcessId, MessageBoxW, PostMessageW, MB_ICONERROR, MB_OK,
    },
};

const HELP_EN: &str = "SSDownload - native Windows file/video/audio manager\n\nssdownload.exe                         Open the desktop\n  --background                          Start in the system tray\n  --data-dir DIR                        Separate user data folder\n  --add URL                             Add to the queue; repeat it, or list bare addresses, for several\n    --kind auto|file|video|audio\n    --output DIR --name FILE\n    --connections 1..16 --sha256 HEX\n    --container mp4|mkv --max-height 1080\n    --request-id UNIQUE_ID\n    --format FORMAT_ID --audio-format best|mp3|m4a|opus|flac\n    --subtitle LANG --playlist --referer URL --start-at UNIX_OR_RFC3339\n    --wait                              Return when the downloads have ended\n  --request-json FILE                    Add from an AddRequest JSON file\n  --action-json FILE                     Run an action JSON file (e.g. a site crawl)\n  --inspect URL                          Print video/audio information as JSON\n  --status [--status-offset 0 --status-limit 100]   Paged status JSON\n  --diagnose [--diagnose-hours 24]      Event log summary JSON (site, code, outcome)\n  --pause ID | --resume ID | --remove ID [--delete-file]\n  --pause-all | --resume-all | --clear-completed\n  --get-settings                         Print the settings as JSON, without the passwords\n  --set-settings FILE                    Change the settings a JSON file names and keep the others\n  --install-tools [--update-tools]       Install the verified media tools\n  --setup-tools                          Install missing media tools without starting the app\n  --browser-setup                        Open the browser setup\n  --remove-extension-policies            Remove the legacy browser extension policy\n  --register-host | --unregister-host    Native Messaging registration\n  --enable-autostart | --disable-autostart   Start at sign-in\n  --quit                                 Close the running app\n  --debug                                Developer mode (skips the wizard and the automatic tool install)\n  --version | --help\n\nA FILE given as - is read from standard input.\nExit codes: 0 done, 1 failed, 2 refused by the app, 3 the app is not running,\n4 a download that --wait waited for did not complete.\n\nDRM is not supported. Network and session limits depend on the site.\n";
const HELP_TR: &str = "SSDownload - yerel Windows dosya/video/ses yöneticisi\n\nssdownload.exe                         Masaüstünü aç\n  --background                          Sistem tepsisinde başlat\n  --data-dir DIZIN                      Ayrı kullanıcı veri klasörü\n  --add URL                             Kuyruğa ekle; birkaç adres için yineleyin veya adresleri sıralayın\n    --kind auto|file|video|audio\n    --output DIZIN --name DOSYA\n    --connections 1..16 --sha256 HEX\n    --container mp4|mkv --max-height 1080\n    --request-id BENZERSIZ_KIMLIK\n    --format FORMAT_ID --audio-format best|mp3|m4a|opus|flac\n    --subtitle DIL --playlist --referer URL --start-at UNIX_VEYA_RFC3339\n    --wait                              İndirmeler bitince dön\n  --request-json DOSYA                   AddRequest JSON ile ekle\n  --action-json DOSYA                    Eylem JSON'u çalıştır (ör. site taraması)\n  --inspect URL                          Video/ses bilgilerini JSON yaz\n  --status [--status-offset 0 --status-limit 100]   Sayfalı durum JSON\n  --diagnose [--diagnose-hours 24]      Olay günlüğü özeti JSON (site, kod, sonuç)\n  --pause ID | --resume ID | --remove ID [--delete-file]\n  --pause-all | --resume-all | --clear-completed\n  --get-settings                         Ayarları parolasız JSON olarak yaz\n  --set-settings DOSYA                   JSON dosyasında adı geçen ayarları değiştir, ötekileri koru\n  --install-tools [--update-tools]       Doğrulanmış medya araçlarını kur\n  --setup-tools                          Eksik medya araçlarını uygulamayı başlatmadan kur\n  --browser-setup                        Tarayıcı kurulumunu aç\n  --remove-extension-policies            Eski tarayıcı eklenti politikasını kaldır\n  --register-host | --unregister-host    Native Messaging kaydı\n  --enable-autostart | --disable-autostart   Oturum açılışında başlatma\n  --quit                                 Etkin uygulamayı kapat\n  --debug                                Geliştirici modu (sihirbazı ve otomatik araç kurulumunu atlar)\n  --version | --help\n\n- olarak verilen DOSYA standart girdiden okunur.\nÇıkış kodları: 0 tamam, 1 başarısız, 2 uygulama reddetti, 3 uygulama çalışmıyor,\n4 --wait ile beklenen bir indirme tamamlanmadı.\n\nDRM desteklenmez. Ağ/oturum sınırları siteye bağlıdır.\n";

/// What the exit code tells a script, listed in `--help` and in the guide. 0 is success.
const EXIT_FAILED: i32 = 1;
const EXIT_REFUSED: i32 = 2;
const EXIT_NOT_RUNNING: i32 = 3;
const EXIT_NOT_COMPLETED: i32 = 4;
/// Pause between two looks at the downloads `--wait` waits for.
const WAIT_INTERVAL: Duration = Duration::from_secs(1);

/// How long a second launch keeps trying to hand its request to the instance that already
/// holds the single-instance mutex. That instance stays healthy while it loads its queue and
/// tools, inspects media, runs several jobs or sits behind a modal dialog, so a silent pipe
/// is not by itself a failure. Every attempt carries the pipe's own timeout, which is what
/// the wait really ends on, one attempt past this budget at the latest.
const INSTANCE_HANDOFF_TIMEOUT: Duration = Duration::from_secs(30);
/// Backoff between handoff attempts: they start at this wait and grow from there.
const INSTANCE_HANDOFF_MIN_SLEEP: Duration = Duration::from_millis(100);
/// Backoff cap, so a busy instance is polled at a steady pace instead of spinning.
const INSTANCE_HANDOFF_MAX_SLEEP: Duration = Duration::from_millis(500);

fn main() {
    let watched = WatchedStart::take();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The CLI and the native host never open the app, so they read the profile's language here,
    // before anything is printed. Arguments that name no usable profile address the default one;
    // a profile without settings follows the Windows language.
    i18n::apply_profile_language(profile_dir(&args).ok().flatten().as_deref());
    let native = bridge::is_native_invocation(&args);
    let printed = !native && (is_command_line(&args) || has(&args, "--debug")) && attach_console();
    if let Err(error) = run(&args) {
        if native {
            eprintln!("SSDownload native host: {error:#}");
        } else if fails_in_a_window(&args, printed) {
            let text = crate::i18n::ui_format!(
                "SSDownload başlatılamadı:\n\n{error:#}",
                "SSDownload could not start:\n\n{error:#}",
                error = error
            );
            report_failed_start(watched, process_age(), &text, show_error);
        } else {
            let response = BridgeResponse {
                result: None,
                ok: false,
                message: format!("{error:#}"),
                snapshot: None,
            };
            let _ = print_json(&response);
        }
        std::process::exit(if error.is::<NotRunning>() {
            EXIT_NOT_RUNNING
        } else {
            EXIT_FAILED
        });
    }
}
/// Leaves the error of a start the install helper watches to that helper, and shows any other.
fn report_failed_start(
    watched: Option<WatchedStart>,
    age: Option<Duration>,
    text: &str,
    show: impl FnOnce(&str),
) {
    if !watched.is_some_and(|start| start.leave(text, age)) {
        show(text);
    }
}
fn show_error(text: &str) {
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            wide(text).as_ptr(),
            wide("SSDownload").as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}
fn run(args: &[String]) -> Result<()> {
    // Developer mode travels as one environment value so every module (and the
    // persisted setting written by `App::open`) reads a single source.
    if has(args, "--debug") {
        std::env::set_var("SSDOWNLOAD_DEBUG", "1");
    }
    if has(args, "--help") || words(args).any(|word| word == "-h") {
        write_stdout(ui(HELP_TR, HELP_EN))?;
        return Ok(());
    }
    if has(args, "--version") {
        write_stdout(&format!(
            "SSDownload {} / Rust + Win32 / {}\n",
            env!("CARGO_PKG_VERSION"),
            curl::Version::get().version()
        ))?;
        return Ok(());
    }
    let paths = AppPaths::discover(profile_dir(args)?.as_deref())?;
    if bridge::is_native_invocation(args) {
        return bridge::native_host(&paths);
    }
    validate_arguments(args)?;
    if has(args, "--enable-autostart") || has(args, "--disable-autostart") {
        install::set_autostart(&paths, has(args, "--enable-autostart"))?;
        return Ok(());
    }
    if has(args, "--register-host") {
        install::register_current(&paths)?;
        print_response(BridgeResponse {
            result: None,
            ok: true,
            message: ui(
                "Native Messaging kaydı tamamlandı.",
                "Native Messaging registration completed.",
            )
            .into(),
            snapshot: None,
        })?;
        return Ok(());
    }
    if has(args, "--setup-tools") {
        ssdownload::tools::install_missing(&paths)?;
        return print_response(BridgeResponse {
            result: None,
            ok: true,
            message: ui(
                "Eksik bileşenler kuruldu.",
                "Missing components are installed.",
            )
            .into(),
            snapshot: None,
        });
    }
    if has(args, "--unregister-host") {
        let named = has(args, "--data-dir").then_some(paths.base_dir.as_path());
        install::unregister_current(named)?;
        print_response(BridgeResponse {
            result: None,
            ok: true,
            message: ui(
                "Native Messaging kaydı kaldırıldı.",
                "Native Messaging registration removed.",
            )
            .into(),
            snapshot: None,
        })?;
        return Ok(());
    }
    if has(args, "--remove-extension-policies") {
        let outcome = extension::remove_legacy_policies();
        print_response(BridgeResponse {
            result: None,
            ok: outcome != extension::LegacyCleanup::NeedsElevation,
            message: outcome.summary().into(),
            snapshot: None,
        })?;
        return Ok(());
    }
    if has(args, "--diagnose") {
        return diagnose_from_log(args);
    }
    let requests = add_requests(args)?;
    if !requests.is_empty() {
        return add_downloads(&paths, requests, has(args, "--wait"));
    }
    if let Some(file) = value(args, "--set-settings")? {
        let changes = read_json_file(file).context(ui(
            "Ayar JSON dosyası okunamadı",
            "The settings JSON file could not be read",
        ))?;
        bridge::ensure_desktop_ready(&paths)?;
        let settings = merged_settings(&running_settings(&paths)?, &changes)?;
        return print_response(bridge::send(&paths, &Action::SetSettings { settings })?);
    }
    if has(args, "--get-settings") {
        return print_json(&settings_without_passwords(&running_settings(&paths)?)?);
    }
    if let Some(action) = parse_action(args)? {
        if matches!(action, Action::Quit) {
            let response = send_to_running(&paths, &action)?;
            if response.ok {
                wait_for_instance_exit(&paths)?;
            }
            return print_response(response);
        }
        let wait_inspect = matches!(action, Action::Inspect { .. });
        let wait_tools = matches!(action, Action::InstallTools { .. });
        let mut response = if needs_running_app(&action) {
            send_to_running(&paths, &action)?
        } else {
            bridge::ensure_desktop_ready(&paths)?;
            bridge::send(&paths, &action)?
        };
        if !response.ok {
            return print_response(response);
        }
        let tools_id = response.snapshot.as_ref().and_then(|s| s.tools_id.clone());
        let inspect_id = response
            .snapshot
            .as_ref()
            .and_then(|s| s.inspect_id.clone());
        if wait_inspect || wait_tools {
            let deadline =
                Instant::now() + Duration::from_secs(if wait_tools { 1800 } else { 300 });
            loop {
                let busy = response.snapshot.as_ref().is_some_and(|s| {
                    if wait_inspect {
                        s.inspecting
                    } else {
                        s.installing_tools
                    }
                });
                if !busy {
                    break;
                }
                if Instant::now() > deadline {
                    bail!(
                        "{}",
                        ui(
                            "İşlem arka planda sürüyor; --status ile izleyebilirsiniz. CLI bekleme süresi doldu.",
                            "The operation is still running in the background; follow it with --status. The CLI wait time ran out."
                        )
                    );
                }
                std::thread::sleep(Duration::from_millis(300));
                let status_action = if wait_inspect {
                    Action::InspectStatus {
                        request_id: inspect_id.clone().context(ui(
                            "Kaynak istek kimliği eksik",
                            "The source request ID is missing",
                        ))?,
                    }
                } else {
                    Action::ToolsStatus {
                        request_id: tools_id.clone().context(ui(
                            "Araç işlem kimliği eksik",
                            "The tools operation ID is missing",
                        ))?,
                    }
                };
                response = bridge::send(&paths, &status_action)?;
                if !response.ok {
                    break;
                }
            }
            if let Some(snapshot) = &response.snapshot {
                if wait_tools {
                    if let Some(error) = &snapshot.tools_error {
                        response.ok = false;
                        response.message = error.clone();
                    }
                }
                if wait_inspect && snapshot.media.is_none() {
                    response.ok = false;
                    response.message = snapshot.inspect_error.clone().unwrap_or_else(|| {
                        ui("Medya çözümlenemedi.", "The media could not be analyzed.").into()
                    });
                }
            }
        }
        return print_response(response);
    }
    let mutex_name = instance_lock_name(&paths);
    let mut instance = claim_instance(&mutex_name)?;
    if instance.is_none() {
        // Another instance owns this profile: hand the launch to it. An accepted response
        // ends the launch at once. Waiting on the attempts alone would not be bounded - the
        // pipe client waits for the instance without a read timeout, so one attempt can
        // outlive the whole budget - therefore the handover runs on its own thread and this
        // one stops waiting on the deadline, whatever that attempt is doing. An instance that
        // is still exiting never answers; the wait ends in a normal start once its lock is free.
        let background = has(args, "--background");
        let action = if background {
            Action::Status
        } else {
            Action::ShowWindow
        };
        let (handover, outcome) = std::sync::mpsc::channel();
        let paths_for_handover = paths.clone();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::Builder::new()
            .name("ssdownload-handover".into())
            .spawn(move || {
                let deadline = Instant::now() + INSTANCE_HANDOFF_TIMEOUT;
                let mut attempts = 0u32;
                loop {
                    if stopped.load(Ordering::Relaxed) {
                        return;
                    }
                    attempts += 1;
                    let error = match bridge::send(&paths_for_handover, &action) {
                        Ok(response) if response.ok => {
                            let _ = handover.send(Handover::Accepted);
                            return;
                        }
                        Ok(response) => response.message,
                        Err(error) => format!("{error:#}"),
                    };
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        let _ = handover.send(Handover::Unanswered { attempts, error });
                        return;
                    }
                    std::thread::sleep(
                        handoff_sleep(
                            attempts - 1,
                            INSTANCE_HANDOFF_MIN_SLEEP,
                            INSTANCE_HANDOFF_MAX_SLEEP,
                        )
                        .min(remaining),
                    );
                }
            })
            .context(ui(
                "Çalışan örneğe devir iş parçacığı başlatılamadı",
                "The handover thread to the running instance could not be started",
            ))?;
        match await_handover(&outcome, &mutex_name, INSTANCE_HANDOFF_TIMEOUT)? {
            Waited::Accepted => return Ok(()),
            Waited::Vacant(guard) => {
                stop.store(true, Ordering::Relaxed);
                instance = Some(guard);
            }
            Waited::Unanswered(pipe) => {
                // Its main window proves the instance is up and merely busy, so the launch is
                // handed over instead of failed: raise it exactly as `Action::ShowWindow`
                // does. The `--background` variant asks for `Action::Status` and has no
                // window to raise.
                if !background && raise_instance_window(&paths) {
                    return Ok(());
                }
                let window = if background {
                    ui(
                        "arka plan isteği için pencere yükseltilmez",
                        "the window is not raised for a background request",
                    )
                } else {
                    ui(
                        "ana pencere de bulunamadı",
                        "the main window was not found either",
                    )
                };
                bail!(
                    "{}",
                    crate::i18n::ui_format!(
                        "SSDownload çalışıyor ancak yanıt vermiyor ({pipe}; {window}).",
                        "SSDownload is running but not responding ({pipe}; {window}).",
                        pipe = pipe,
                        window = window
                    )
                );
            }
        }
    }
    let _instance = instance;
    let background = has(args, "--background");
    unless_updating(paths, background, |paths| {
        log_panics(paths.base_dir.join("logs"));
        let app = App::open(paths)?;
        bridge::start_or_warn(&app);
        bridge::repair_registration(&app);
        let result = gui::run(app.clone(), background);
        app.shutdown();
        update::install_on_exit(&app);
        result
    })
}

/// Runs the app with `start`, unless an update is being installed: the install helper opens the
/// app then, once Setup has replaced its files.
fn unless_updating(
    paths: AppPaths,
    background: bool,
    start: impl FnOnce(AppPaths) -> Result<()>,
) -> Result<()> {
    if update::joins_install(&paths, background) {
        return Ok(());
    }
    start(paths)
}

/// The profile directory this invocation addresses: the native host uses the profile its
/// registration recorded, every other invocation `--data-dir`. Without it the commands of Setup
/// keep the registered profile too. `None` is the default profile.
fn profile_dir(args: &[String]) -> Result<Option<PathBuf>> {
    if bridge::is_native_invocation(args) {
        return bridge::registered_profile(&std::env::current_exe()?);
    }
    let named = value(args, "--data-dir")?.map(PathBuf::from);
    if named.is_none() && has(args, "--quit-registered") {
        return Ok(install::registered_profile());
    }
    let of_setup = [
        "--register-host",
        "--enable-autostart",
        "--disable-autostart",
    ];
    if named.is_none() && of_setup.iter().any(|command| has(args, command)) {
        return Ok(install::setup_profile());
    }
    Ok(named)
}
/// The addresses a call adds, in its order: the value of each `--add` and each bare address.
fn addresses(args: &[String]) -> Vec<&str> {
    let mut found = Vec::new();
    let mut words = args.iter().map(String::as_str);
    while let Some(word) = words.next() {
        if word == "--add" {
            found.extend(words.next());
        } else if VALUED.contains(&word) {
            words.next();
        } else if is_address(word) {
            found.push(word);
        }
    }
    found
}
/// Whether a word that is no option's value is an address; the app decides whether it can
/// download it.
fn is_address(word: &str) -> bool {
    !word.starts_with("--") && word.contains("://")
}
/// The downloads a call adds: one for each address, all with the options of the call, or the one
/// of `--request-json`.
fn add_requests(args: &[String]) -> Result<Vec<AddRequest>> {
    if let Some(file) = value(args, "--request-json")? {
        let request = serde_json::from_slice(&read_json_file(file).context(ui(
            "İstek JSON dosyası okunamadı",
            "The request JSON file could not be read",
        ))?)
        .context(ui("Geçersiz AddRequest JSON", "Invalid AddRequest JSON"))?;
        return Ok(vec![request]);
    }
    let addresses = addresses(args);
    if addresses.is_empty() {
        return Ok(Vec::new());
    }
    if addresses.len() > 1 {
        let single = ["--name", "--sha256", "--request-id"];
        if let Some(option) = single.into_iter().find(|option| has(args, option)) {
            bail!(
                "{}",
                crate::i18n::ui_format!(
                    "{option} tek bir indirme içindir; adresleri ayrı ayrı ekleyin.",
                    "{option} is for one download; add the addresses one at a time.",
                    option = option
                )
            );
        }
    }
    let kind = match value(args, "--kind")?.unwrap_or("auto") {
        "auto" => DownloadKind::Auto,
        "file" => DownloadKind::File,
        "video" => DownloadKind::Video,
        "audio" => DownloadKind::Audio,
        _ => bail!(
            "{}",
            ui(
                "Tür auto/file/video/audio olmalı.",
                "The kind must be auto/file/video/audio."
            )
        ),
    };
    let start_at = if let Some(value) = value(args, "--start-at")? {
        Some(
            value
                .parse::<i64>()
                .or_else(|_| {
                    chrono::DateTime::parse_from_rfc3339(value).map(|time| time.timestamp())
                })
                .context(ui(
                    "Başlangıç zamanı Unix saniyesi veya RFC3339 olmalı",
                    "The start time must be Unix seconds or RFC3339",
                ))?,
        )
    } else {
        None
    };
    let request = AddRequest {
        kind,
        filename: value(args, "--name")?.map(str::to_owned),
        directory: output_folder(args)?,
        referer: value(args, "--referer")?.map(str::to_owned),
        format_id: value(args, "--format")?.map(str::to_owned),
        audio_format: value(args, "--audio-format")?.map(str::to_owned),
        container: value(args, "--container")?.map(str::to_owned),
        max_height: value(args, "--max-height")?
            .map(str::parse)
            .transpose()
            .context(ui(
                "Çözünürlük sayı olmalı",
                "The resolution must be a number",
            ))?,
        request_id: value(args, "--request-id")?.map(str::to_owned),
        subtitle_languages: values(args, "--subtitle")?,
        playlist: has(args, "--playlist"),
        connections: value(args, "--connections")?
            .map(str::parse)
            .transpose()
            .context(ui(
                "Bağlantı sayısı sayı olmalı",
                "The connection count must be a number",
            ))?,
        checksum: value(args, "--sha256")?.map(str::to_owned),
        start_at,
        ..Default::default()
    };
    Ok(addresses
        .into_iter()
        .map(|url| AddRequest {
            url: url.into(),
            ..request.clone()
        })
        .collect())
}
/// The folder of `--output`; a relative one starts at the folder the call was made in.
fn output_folder(args: &[String]) -> Result<Option<PathBuf>> {
    value(args, "--output")?
        .map(std::path::absolute)
        .transpose()
        .context(ui(
            "İndirme klasörü bulunamadı",
            "Download directory not found",
        ))
}
/// The text of a JSON file, or of standard input for `-`, in UTF-8. Windows PowerShell starts such
/// a file with a byte order mark, or writes it in UTF-16.
fn read_json_file(file: &str) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if file == "-" {
        io::stdin().lock().read_to_end(&mut bytes)?;
    } else {
        bytes = std::fs::read(file)?;
    }
    let unit: fn([u8; 2]) -> u16 = match bytes.as_slice() {
        [0xEF, 0xBB, 0xBF, text @ ..] => return Ok(text.to_vec()),
        [0xFF, 0xFE, ..] => u16::from_le_bytes,
        [0xFE, 0xFF, ..] => u16::from_be_bytes,
        _ => return Ok(bytes),
    };
    let units: Vec<u16> = bytes[2..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| unit(*pair))
        .collect();
    Ok(String::from_utf16_lossy(&units).into_bytes())
}
fn parse_action(args: &[String]) -> Result<Option<Action>> {
    if let Some(file) = value(args, "--action-json")? {
        let action = serde_json::from_slice(&read_json_file(file).context(ui(
            "İşlem JSON dosyası okunamadı",
            "The action JSON file could not be read",
        ))?)
        .context(ui("Geçersiz işlem JSON'u", "Invalid action JSON"))?;
        return Ok(Some(action));
    }
    if let Some(url) = value(args, "--inspect")? {
        return Ok(Some(Action::Inspect {
            request: InspectRequest {
                url: url.into(),
                referer: value(args, "--referer")?.map(str::to_owned),
                playlist: has(args, "--playlist"),
                ..Default::default()
            },
        }));
    }
    for flag in ["--pause", "--resume", "--remove"] {
        if let Some(id) = value(args, flag)? {
            return Ok(Some(match flag {
                "--pause" => Action::Pause { id: id.into() },
                "--resume" => Action::Resume { id: id.into() },
                _ => Action::Remove {
                    id: id.into(),
                    delete_file: has(args, "--delete-file"),
                },
            }));
        }
    }
    let action = if has(args, "--status") {
        Some(Action::StatusPage {
            offset: value(args, "--status-offset")?.unwrap_or("0").parse()?,
            limit: value(args, "--status-limit")?.unwrap_or("100").parse()?,
            ids: Vec::new(),
        })
    } else if has(args, "--pause-all") {
        Some(Action::PauseAll)
    } else if has(args, "--resume-all") {
        Some(Action::ResumeAll)
    } else if has(args, "--clear-completed") {
        Some(Action::ClearCompleted)
    } else if has(args, "--install-tools") || has(args, "--update-tools") {
        Some(Action::InstallTools {
            request_id: Some(uuid::Uuid::new_v4().to_string()),
            force_update: has(args, "--update-tools"),
            automatic: false,
        })
    } else if has(args, "--browser-setup") {
        Some(Action::BrowserSetup)
    } else if has(args, "--quit") || has(args, "--quit-registered") {
        Some(Action::Quit)
    } else {
        None
    };
    Ok(action)
}
/// The command needs the app and nothing runs for the profile.
#[derive(Debug)]
struct NotRunning;

impl std::fmt::Display for NotRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(ui(
            "Çalışan SSDownload örneği bulunamadı",
            "No running SSDownload instance was found",
        ))
    }
}

impl std::error::Error for NotRunning {}

/// Whether an action only asks about or stops what a running app does, so that starting one for it
/// would achieve nothing or the opposite.
fn needs_running_app(action: &Action) -> bool {
    matches!(
        action,
        Action::Status
            | Action::StatusPage { .. }
            | Action::AddStatus { .. }
            | Action::InspectStatus { .. }
            | Action::ToolsStatus { .. }
            | Action::Capabilities
            | Action::Pause { .. }
            | Action::PauseJobs { .. }
            | Action::PauseAll
            | Action::CancelCompletionAction { .. }
            | Action::Quit
    )
}
/// Sends an action to the running app without ever starting one.
fn send_to_running(paths: &AppPaths, action: &Action) -> Result<BridgeResponse> {
    bridge::send(paths, action).map_err(|error| {
        if instance_running(paths) {
            error
        } else {
            NotRunning.into()
        }
    })
}
/// Adds the downloads one after the other and answers like a single add, with the ids of all of
/// them. The first one the app refuses ends the call.
fn add_downloads(paths: &AppPaths, requests: Vec<AddRequest>, wait: bool) -> Result<()> {
    bridge::ensure_desktop_ready(paths)?;
    let mut ids = Vec::new();
    let mut answer = None;
    for request in requests {
        let response = bridge::send(paths, &Action::Add { request })?;
        if let Some(result) = &response.result {
            ids.extend_from_slice(&result.job_ids);
        }
        let refused = !response.ok;
        answer = Some(response);
        if refused {
            break;
        }
    }
    let Some(mut answer) = answer else {
        return Ok(());
    };
    if !ids.is_empty() {
        let result = answer.result.get_or_insert_with(CommandResult::default);
        result.job_ids.clone_from(&ids);
    }
    if !wait || !answer.ok {
        return print_response(answer);
    }
    let mut status = ended_downloads(ids, WAIT_INTERVAL, |waiting| jobs_of(paths, waiting))?;
    status.result = answer.result;
    print_answer(&status, EXIT_NOT_COMPLETED)
}
/// Asks `look` for the jobs of `ids` until all of them have ended, and answers with them; `ok`
/// tells whether every one completed. A job has ended when only the user can take it further, and
/// one that `look` no longer finds was removed.
fn ended_downloads(
    ids: Vec<String>,
    interval: Duration,
    mut look: impl FnMut(&[String]) -> Result<(BridgeResponse, Vec<Job>)>,
) -> Result<BridgeResponse> {
    let count = ids.len();
    let mut waiting = ids;
    let mut ended: Vec<Job> = Vec::new();
    loop {
        let (mut status, jobs) = look(&waiting)?;
        let (over, going): (Vec<Job>, Vec<Job>) = jobs
            .into_iter()
            .partition(|job| job.state.is_terminal() || job.state == JobState::AwaitingSource);
        ended.extend(over);
        waiting = going.into_iter().map(|job| job.id).collect();
        if !waiting.is_empty() {
            std::thread::sleep(interval);
            continue;
        }
        let failed = ended.iter().find(|job| job.state != JobState::Completed);
        status.ok = failed.is_none() && ended.len() == count;
        status.message = match failed {
            Some(job) => {
                let reason = job.error.as_deref().unwrap_or(job.state.label());
                format!("{}: {reason}", job.name)
            }
            None if status.ok => JobState::Completed.label().into(),
            None => ui("İndirme bulunamadı", "Download not found").into(),
        };
        if let Some(snapshot) = &mut status.snapshot {
            snapshot.total_jobs = ended.len();
            snapshot.next_offset = None;
            snapshot.jobs = std::sync::Arc::new(ended);
        }
        return Ok(status);
    }
}
/// The jobs of `ids` that are still in the list, with the app's last answer about them.
fn jobs_of(paths: &AppPaths, ids: &[String]) -> Result<(BridgeResponse, Vec<Job>)> {
    let mut jobs = Vec::new();
    let mut offset = 0;
    loop {
        let page = Action::StatusPage {
            offset,
            limit: 500,
            ids: ids.to_vec(),
        };
        let answer = send_to_running(paths, &page)?;
        let Some(snapshot) = answer.snapshot.as_ref().filter(|_| answer.ok) else {
            bail!("{}", answer.message);
        };
        // A running app of an earlier version answers with the whole list.
        jobs.extend(
            snapshot
                .jobs
                .iter()
                .filter(|job| ids.contains(&job.id))
                .cloned(),
        );
        match snapshot.next_offset {
            Some(next) => offset = next,
            None => return Ok((answer, jobs)),
        }
    }
}
fn running_settings(paths: &AppPaths) -> Result<Settings> {
    let page = Action::StatusPage {
        offset: 0,
        limit: 1,
        ids: Vec::new(),
    };
    let answer = send_to_running(paths, &page)?;
    match answer.snapshot {
        Some(snapshot) if answer.ok => Ok(snapshot.settings),
        _ => bail!("{}", answer.message),
    }
}
/// The settings as `--get-settings` prints them. A password that a file leaves out stays as it is
/// saved, so the output can be edited and saved again.
fn settings_without_passwords(settings: &Settings) -> Result<Value> {
    let mut shown = serde_json::to_value(settings)?;
    if let Some(proxy) = shown["proxy"].as_object_mut() {
        proxy.remove("password");
    }
    for login in shown["site_logins"].as_array_mut().into_iter().flatten() {
        if let Some(login) = login.as_object_mut() {
            login.remove("password");
        }
    }
    Ok(shown)
}
/// The current settings with those of a JSON file in their place. A list in the file replaces the
/// whole list; a key that no setting has is refused.
fn merged_settings(current: &Settings, file: &[u8]) -> Result<Settings> {
    let invalid = || ui("Ayar şeması geçersiz", "Invalid settings schema");
    let changes: serde_json::Map<String, Value> =
        serde_json::from_slice(file).with_context(invalid)?;
    let mut merged = settings_without_passwords(current)?;
    // A file from before `color_mode` chooses the colours with `dark_mode` alone.
    if changes.contains_key("dark_mode") && !changes.contains_key("color_mode") {
        merged["color_mode"] = "".into();
    }
    let changes = Value::Object(changes);
    merge(&mut merged, &changes);
    let mut settings: Settings = serde_json::from_value(merged).with_context(invalid)?;
    settings.keep_passwords(current);
    if let Some(key) = unknown_key(&changes, &serde_json::to_value(&settings)?) {
        bail!(
            "{}",
            crate::i18n::ui_format!(
                "Bilinmeyen ayar: {key}",
                "Unknown setting: {key}",
                key = key
            )
        );
    }
    Ok(settings)
}
/// Puts `changes` in the place of `base`, objects field by field.
fn merge(base: &mut Value, changes: &Value) {
    match (base, changes) {
        (Value::Object(base), Value::Object(changes)) => {
            for (key, value) in changes {
                merge(base.entry(key.as_str()).or_insert(Value::Null), value);
            }
        }
        (base, changes) => *base = changes.clone(),
    }
}
/// The first key of `given` that is missing in `known`, the same settings as the app writes them.
fn unknown_key(given: &Value, known: &Value) -> Option<String> {
    match (given, known) {
        (Value::Object(given), Value::Object(known)) => {
            given.iter().find_map(|(key, value)| match known.get(key) {
                Some(known) => unknown_key(value, known),
                None => Some(key.clone()),
            })
        }
        (Value::Array(given), Value::Array(known)) => given
            .iter()
            .zip(known)
            .find_map(|(given, known)| unknown_key(given, known)),
        _ => None,
    }
}
/// The name of the lock that the one instance of a profile holds.
fn instance_lock_name(paths: &AppPaths) -> Vec<u16> {
    let pipe = paths.pipe_name();
    wide(&format!(
        "Local\\{}",
        pipe.rsplit('\\').next().unwrap_or("SSDownload")
    ))
}
/// Whether an instance holds the profile's lock, also one that this process may not open.
fn instance_running(paths: &AppPaths) -> bool {
    let name = instance_lock_name(paths);
    let handle = unsafe { OpenMutexW(MUTEX_MODIFY_STATE, 0, name.as_ptr()) };
    if handle.is_null() {
        return unsafe { GetLastError() } != ERROR_FILE_NOT_FOUND;
    }
    unsafe { CloseHandle(handle) };
    true
}
fn wait_for_instance_exit(paths: &AppPaths) -> Result<()> {
    let name = instance_lock_name(paths);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let handle = unsafe { OpenMutexW(MUTEX_MODIFY_STATE, 0, name.as_ptr()) };
        if handle.is_null() {
            if unsafe { GetLastError() } == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            return Err(std::io::Error::last_os_error()).context(ui(
                "Uygulamanın kapanışı izlenemedi",
                "The application's shutdown could not be monitored",
            ));
        }
        unsafe {
            CloseHandle(handle);
        }
        if Instant::now() >= deadline {
            bail!(
                "{}",
                ui(
                    "Uygulama kapanıyor; çalışan indirmelerin durması bekleniyor.",
                    "The application is closing; waiting for the running downloads to stop."
                )
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
/// What the handover thread has to report about a second launch.
enum Handover {
    /// The instance accepted the request; the launch is done.
    Accepted,
    /// The instance never accepted it inside the budget.
    Unanswered {
        attempts: u32,
        /// Last answer or pipe error, so the failure can name what was tried.
        error: String,
    },
}

/// How a second launch's wait for the running instance ended.
enum Waited {
    /// The instance accepted the request; the launch is done.
    Accepted,
    /// The instance exited meanwhile: this launch holds the profile's lock and starts normally.
    Vacant(InstanceGuard),
    /// The instance stayed silent for the whole budget; the text says what was tried.
    Unanswered(String),
}

/// Takes the single-instance lock of a profile; `None` means another instance holds it. The
/// lock is a named mutex, which lives until its last handle closes, so a launch that finds it
/// taken closes its own handle at once: a waiting launch must not keep the lock alive after
/// the instance that owns it has exited.
fn claim_instance(name: &[u16]) -> Result<Option<InstanceGuard>> {
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        // The lock exists, held by an instance whose objects this launch may not open.
        if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            bail!("{}", bridge::elevated_instance_text());
        }
        return Err(error).context(ui(
            "Tek örnek kilidi oluşturulamadı",
            "The single-instance lock could not be created",
        ));
    }
    let taken = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let guard = InstanceGuard(handle);
    Ok((!taken).then_some(guard))
}

/// Waits up to `budget` for the handover thread's verdict. Between its attempts the lock is
/// tried again: an instance that is still exiting has stopped answering on its pipe but not yet
/// released its lock, and once the lock is free nobody is left to hand the launch to.
fn await_handover(
    outcome: &Receiver<Handover>,
    mutex_name: &[u16],
    budget: Duration,
) -> Result<Waited> {
    let deadline = Instant::now() + budget;
    let silent = || {
        crate::i18n::ui_format!(
            "yerel iletişim kanalı {0} saniye boyunca yanıtsız kaldı",
            "the local channel did not answer for {0} seconds",
            budget.as_secs()
        )
    };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let verdict = match outcome.recv_timeout(remaining.min(INSTANCE_HANDOFF_MAX_SLEEP)) {
            Ok(Handover::Accepted) => return Ok(Waited::Accepted),
            Ok(Handover::Unanswered { attempts, error }) if error.is_empty() => {
                Some(crate::i18n::ui_format!(
                    "yerel iletişim kanalı {attempts} kez denendi",
                    "the local channel was tried {attempts} times",
                    attempts = attempts
                ))
            }
            Ok(Handover::Unanswered { attempts, error }) => Some(crate::i18n::ui_format!(
                "yerel iletişim kanalı {attempts} kez denendi, son yanıt: {error}",
                "the local channel was tried {attempts} times, last reply: {error}",
                attempts = attempts,
                error = error
            )),
            Err(RecvTimeoutError::Disconnected) => Some(silent()),
            Err(RecvTimeoutError::Timeout) => (Instant::now() >= deadline).then(silent),
        };
        if let Some(guard) = claim_instance(mutex_name)? {
            return Ok(Waited::Vacant(guard));
        }
        if let Some(pipe) = verdict {
            return Ok(Waited::Unanswered(pipe));
        }
    }
}

/// Wait before the next handoff attempt: it doubles from `min` and is clamped to `max`, so
/// the deadline, not a fixed attempt count, is what ends the wait. `checked_shl` keeps a
/// runaway attempt number from overflowing the multiplication.
fn handoff_sleep(attempt: u32, min: Duration, max: Duration) -> Duration {
    let factor = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
    min.saturating_mul(factor).min(max)
}

/// Raises the instance that owns this profile, exactly as `Action::ShowWindow` does.
///
/// The desktop's raise path belongs to the running instance, and the pipe that carries
/// `Action::ShowWindow` is what just stayed silent, so the launcher posts the raise message
/// to that instance's main window instead: a posted message needs no answer from the busy
/// pipe, survives this process exiting, and runs the same raise on the desktop's own thread.
/// Every profile registers the same window class, so the window is the one belonging to the
/// instance the launcher was handing over to, never merely the first of that class.
/// Returns whether that window was there to receive the message.
fn raise_instance_window(paths: &AppPaths) -> bool {
    let Some(pid) = bridge::instance_process_id(paths) else {
        return false;
    };
    let class = wide(bridge::MAIN_WINDOW_CLASS);
    let mut window = std::ptr::null_mut();
    loop {
        window = unsafe {
            FindWindowExW(
                std::ptr::null_mut(),
                window,
                class.as_ptr(),
                std::ptr::null(),
            )
        };
        if window.is_null() {
            return false;
        }
        let mut owner = 0u32;
        unsafe { GetWindowThreadProcessId(window, &mut owner) };
        if owner == pid {
            let posted = unsafe { PostMessageW(window, bridge::WM_RAISE_WINDOW, 0, 0) };
            return posted != 0;
        }
    }
}

fn print_response(response: BridgeResponse) -> Result<()> {
    print_answer(&response, EXIT_REFUSED)
}
/// Prints an answer of the app and ends with `failure` when it is not ok.
fn print_answer(response: &BridgeResponse, failure: i32) -> Result<()> {
    print_json(response)?;
    if !response.ok {
        std::process::exit(failure);
    }
    Ok(())
}
fn print_json(value: &impl serde::Serialize) -> Result<()> {
    write_stdout(&format!("{}\n", ascii_json(&serde_json::to_string(value)?)))
}
/// JSON with every character outside ASCII as `\uXXXX`: a program that reads the output in
/// another code page, as Windows PowerShell does, still gets the same text.
fn ascii_json(json: &str) -> String {
    let mut ascii = String::with_capacity(json.len());
    for character in json.chars() {
        if character.is_ascii() {
            ascii.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                ascii.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    ascii
}
fn write_stdout(text: &str) -> Result<()> {
    let mut output = io::stdout().lock();
    match output
        .write_all(text.as_bytes())
        .and_then(|_| output.flush())
    {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error).context(ui(
            "Komut satırı çıktısı yazılamadı",
            "The command-line output could not be written",
        )),
    }
}
fn has(args: &[String], flag: &str) -> bool {
    args.iter().any(|arg| arg == flag)
}
fn missing_value(flag: &str) -> String {
    crate::i18n::ui_format!(
        "{flag} için değer eksik",
        "Missing value for {flag}",
        flag = flag
    )
}
fn value<'a>(args: &'a [String], flag: &str) -> Result<Option<&'a str>> {
    if let Some(index) = args.iter().position(|arg| arg == flag) {
        let value = args.get(index + 1).with_context(|| missing_value(flag))?;
        if value.starts_with("--") {
            bail!("{}", missing_value(flag));
        }
        Ok(Some(value))
    } else {
        Ok(None)
    }
}
fn values(args: &[String], flag: &str) -> Result<Vec<String>> {
    let mut result = Vec::new();
    for (index, arg) in args.iter().enumerate() {
        if arg == flag {
            let value = args.get(index + 1).with_context(|| missing_value(flag))?;
            if value.starts_with("--") {
                bail!("{}", missing_value(flag));
            }
            result.push(value.clone());
        }
    }
    Ok(result)
}
/// The options without a value.
const FLAGS: &[&str] = &[
    "--enable-autostart",
    "--disable-autostart",
    "--background",
    "--status",
    "--get-settings",
    "--pause-all",
    "--resume-all",
    "--clear-completed",
    "--install-tools",
    "--update-tools",
    "--setup-tools",
    "--browser-setup",
    "--register-host",
    "--unregister-host",
    "--remove-extension-policies",
    "--quit",
    "--quit-registered",
    "--diagnose",
    "--debug",
    "--playlist",
    "--wait",
    "--delete-file",
];
/// The options that take the next word as their value.
const VALUED: &[&str] = &[
    "--status-offset",
    "--status-limit",
    "--container",
    "--max-height",
    "--request-id",
    "--data-dir",
    "--add",
    "--request-json",
    "--action-json",
    "--kind",
    "--output",
    "--name",
    "--connections",
    "--sha256",
    "--format",
    "--audio-format",
    "--subtitle",
    "--referer",
    "--start-at",
    "--inspect",
    "--pause",
    "--resume",
    "--remove",
    "--set-settings",
    "--diagnose-hours",
];
/// The options of which a call has at most one, besides the addresses it adds.
const COMMANDS: &[&str] = &[
    "--request-json",
    "--action-json",
    "--inspect",
    "--status",
    "--pause",
    "--resume",
    "--remove",
    "--pause-all",
    "--resume-all",
    "--clear-completed",
    "--set-settings",
    "--get-settings",
    "--install-tools",
    "--setup-tools",
    "--browser-setup",
    "--register-host",
    "--unregister-host",
    "--remove-extension-policies",
    "--quit",
    "--quit-registered",
    "--diagnose",
    "--enable-autostart",
    "--disable-autostart",
];
/// The options that open the desktop when no command is given.
const START_OPTIONS: &[&str] = &["--background", "--data-dir", "--debug"];

/// The words of a call that are no option's value.
fn words(args: &[String]) -> impl Iterator<Item = &str> {
    let mut words = args.iter().map(String::as_str);
    std::iter::from_fn(move || {
        let word = words.next()?;
        if VALUED.contains(&word) {
            words.next();
        }
        Some(word)
    })
}
/// Whether a call is answered on the console, a wrong one included: a script waits for the answer,
/// and nobody may be there to close a window. The others only open the desktop.
fn is_command_line(args: &[String]) -> bool {
    words(args).any(|word| !START_OPTIONS.contains(&word)) || validate_arguments(args).is_err()
}
/// Whether the failure of a call is shown in a window: that of the desktop, and one that could not
/// be `printed` anywhere, as for a file dropped on the program. A call with an option of a command
/// stays silent even then. Setup makes such calls and waits for their end, and Setup of a later
/// version can use an option that this one does not know.
fn fails_in_a_window(args: &[String], printed: bool) -> bool {
    let of_a_command = |word: &str| word.starts_with("--") && !START_OPTIONS.contains(&word);
    !is_command_line(args) || (!printed && !words(args).any(of_a_command))
}

fn validate_arguments(args: &[String]) -> Result<()> {
    let mut position = 0;
    let mut command_count = 0;
    let mut adds = has(args, "--request-json");
    let mut address_seen = false;
    let mut stray = None;
    while position < args.len() {
        let item = args[position].as_str();
        if item == "--add" || is_address(item) {
            address_seen = true;
        } else if COMMANDS.contains(&item) {
            command_count += 1;
        } else if !START_OPTIONS.contains(&item) {
            stray = stray.or(Some(item));
        }
        if FLAGS.contains(&item) || is_address(item) {
            position += 1;
        } else if VALUED.contains(&item) {
            value(&args[position..], item)?;
            position += 2;
        } else {
            bail!(
                "{}",
                crate::i18n::ui_format!(
                    "Bilinmeyen seçenek: {item}. --help kullanın.",
                    "Unknown option: {item}. Use --help.",
                    item = item
                )
            );
        }
    }
    if address_seen {
        command_count += 1;
        adds = true;
    }
    // `--update-tools` accompanies `--install-tools`; on its own it is the command.
    if has(args, "--update-tools") && !has(args, "--install-tools") {
        command_count += 1;
    }
    if command_count > 1 {
        bail!(
            "{}",
            ui(
                "Bir çağrıda yalnızca bir işlem seçin.",
                "Choose only one operation per call."
            )
        );
    }
    let homeless = if command_count == 0 {
        stray
    } else {
        Some("--wait").filter(|wait| has(args, wait) && !adds)
    };
    if let Some(option) = homeless {
        bail!(
            "{}",
            crate::i18n::ui_format!(
                "{option}, ait olduğu işlemle birlikte verilmeli; örneğin --add.",
                "{option} has to be given with the command it belongs to, for example --add.",
                option = option
            )
        );
    }
    Ok(())
}
/// Prints the event-log summary without starting the desktop application: the summary reads
/// the log files under the data directory, so it also works right after a crash.
fn diagnose_from_log(args: &[String]) -> Result<()> {
    let paths = AppPaths::discover(value(args, "--data-dir")?.map(std::path::Path::new))?;
    let hours: i64 = value(args, "--diagnose-hours")?
        .unwrap_or("24")
        .parse()
        .context(ui("Saat sayı olmalı", "Hours must be a number"))?;
    let summary = ssdownload::diagnose::summary(&paths, hours.clamp(1, 24 * 30))?;
    write_stdout(&format!(
        "{}\n",
        ascii_json(&serde_json::to_string_pretty(&summary)?)
    ))
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

/// Writes every panic to `panic.log` in the `logs` folder, unless logging is off. The thread that
/// panics writes it: a panic in a window procedure ends the process at once, before the log's own
/// thread gets to an event.
fn log_panics(logs: PathBuf) {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        if logging::level() != Some(logging::Level::Off) {
            let payload = panic.payload();
            let message = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or_default();
            let place = panic
                .location()
                .map(ToString::to_string)
                .unwrap_or_default();
            let thread = std::thread::current();
            let line = panic_line(thread.name().unwrap_or("unnamed"), &place, message);
            let _ = append_panic(&logs, &line);
        }
        default(panic);
    }));
}

/// A panic as one line. The message can hold what the program was working on, so it goes through
/// the redaction of the log and names no address at all.
fn panic_line(thread: &str, place: &str, message: &str) -> String {
    let message = logging::sanitize(message)
        .split(' ')
        .map(|word| {
            if word.contains("://") {
                "[address]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{} {} thread={thread} at={place} {message}\r\n",
        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%:z"),
        env!("CARGO_PKG_VERSION"),
    )
}

/// Adds `line` to the panic log, which starts anew at 1 MiB.
fn append_panic(logs: &std::path::Path, line: &str) -> io::Result<()> {
    std::fs::create_dir_all(logs)?;
    let file = logs.join("panic.log");
    let full = std::fs::metadata(&file).is_ok_and(|data| data.len() >= 1024 * 1024);
    let mut options = std::fs::OpenOptions::new();
    if full {
        options.write(true).truncate(true);
    } else {
        options.append(true).create(true);
    }
    options.open(file)?.write_all(line.as_bytes())
}
/// Lets the output of a call go to the console of its parent unless it is redirected. False when
/// there is neither.
fn attach_console() -> bool {
    unsafe { is_open(GetStdHandle(STD_OUTPUT_HANDLE)) || AttachConsole(ATTACH_PARENT_PROCESS) != 0 }
}
/// Whether `output` is a file, a pipe or a console. A program that Explorer starts can find the
/// number of a monitor in its place.
fn is_open(output: HANDLE) -> bool {
    unsafe { GetFileType(output) != FILE_TYPE_UNKNOWN }
}
struct InstanceGuard(HANDLE);
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn a_panic_is_in_the_log_folder_at_once_and_names_no_address() {
        let logs = std::env::temp_dir().join(format!("ssdownload-panic-{}", uuid::Uuid::new_v4()));
        log_panics(logs.clone());
        let address = "https://user:secret@files.example/a.zip?token=abc";
        let panicked = std::thread::Builder::new()
            .name("painter".into())
            .spawn(move || panic!("no row for {address}\nin the list"))
            .unwrap()
            .join();
        drop(std::panic::take_hook());
        assert!(panicked.is_err());
        let log = std::fs::read_to_string(logs.join("panic.log")).unwrap();
        let line = log
            .lines()
            .find(|line| line.contains("thread=painter"))
            .unwrap_or_else(|| panic!("the panic is written: {log}"));
        assert!(line.contains("main.rs:"), "where it happened: {line}");
        assert!(line.ends_with("no row for [address] in the list"), "{line}");
        for secret in ["secret", "token", "files.example"] {
            assert!(!log.contains(secret), "{secret} is in {log}");
        }
        std::fs::remove_dir_all(logs).unwrap();
    }

    #[test]
    fn update_tools_is_a_command_unless_it_modifies_install_tools() {
        assert!(validate_arguments(&argv(&["--install-tools", "--update-tools"])).is_ok());
        assert!(validate_arguments(&argv(&["--update-tools"])).is_ok());
        assert!(
            validate_arguments(&argv(&["--update-tools", "--quit"])).is_err(),
            "two commands must not run one and silently drop the other"
        );
        assert!(validate_arguments(&argv(&["--status", "--update-tools"])).is_err());
    }

    #[test]
    fn a_settings_file_sets_the_colour_mode_and_an_older_one_its_dark_flag() {
        let folder = std::env::temp_dir().join(format!("ssdownload-cli-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        for (json, expected) in [
            (r#"{"color_mode":"system"}"#, ColorMode::System),
            (
                r#"{"color_mode":"light","dark_mode":true}"#,
                ColorMode::Light,
            ),
            (r#"{"dark_mode":true}"#, ColorMode::Dark),
            (r#"{"dark_mode":false}"#, ColorMode::Light),
        ] {
            let file = folder.join("settings.json");
            std::fs::write(&file, json).unwrap();
            let changes = read_json_file(file.to_str().unwrap()).unwrap();
            for before in [ColorMode::Light, ColorMode::Dark, ColorMode::System] {
                let mut current = Settings::default();
                current.set_color_mode(before);
                let settings = merged_settings(&current, &changes).unwrap();
                assert_eq!(settings.color_mode(), expected, "{json} over {before:?}");
            }
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn autostart_is_a_command_that_cannot_swallow_another() {
        assert!(validate_arguments(&argv(&["--enable-autostart"])).is_ok());
        assert!(validate_arguments(&argv(&["--disable-autostart"])).is_ok());
        assert!(validate_arguments(&argv(&["--enable-autostart", "--pause-all"])).is_err());
        assert!(validate_arguments(&argv(&["--disable-autostart", "--quit"])).is_err());
        assert!(validate_arguments(&argv(&["--quit", "--quit-registered"])).is_err());
    }

    /// The handoff policy is a pure function, so the schedule a second launch walks through
    /// is checked here without waiting on anything.
    #[test]
    fn handoff_backoff_is_bounded_and_spends_the_whole_budget() {
        let (min, max, timeout) = (
            INSTANCE_HANDOFF_MIN_SLEEP,
            INSTANCE_HANDOFF_MAX_SLEEP,
            INSTANCE_HANDOFF_TIMEOUT,
        );
        assert!(min < max && max < timeout, "{min:?} {max:?} {timeout:?}");
        assert_eq!(handoff_sleep(0, min, max), min);
        assert!(handoff_sleep(1, min, max) > handoff_sleep(0, min, max));
        // No attempt waits longer than the cap or less than the attempt before it.
        let mut previous = Duration::ZERO;
        for attempt in 0..8 {
            let sleep = handoff_sleep(attempt, min, max);
            assert!(
                sleep >= previous && sleep <= max,
                "attempt {attempt}: {sleep:?}"
            );
            previous = sleep;
        }
        assert_eq!(handoff_sleep(u32::MAX, min, max), max);

        // Attempts that fit the deadline: the first is immediate, the rest pay the backoff,
        // and the deadline is spent by the time the loop gives up - by at most one wait.
        let mut attempts = 1u32;
        let mut waited = Duration::ZERO;
        while waited < timeout {
            waited += handoff_sleep(attempts - 1, min, max);
            attempts += 1;
        }
        assert!(waited >= timeout && waited <= timeout + max, "{waited:?}");
        assert!(
            attempts > 60 && attempts < 1000,
            "a {timeout:?} budget must be many tries, not a handful: {attempts}"
        );
    }

    fn scratch_lock() -> Vec<u16> {
        wide(&format!("Local\\SSDownload-test-{}", uuid::Uuid::new_v4()))
    }

    /// Owns a lock on another thread, the way a running instance does, until released.
    struct Holder {
        release: std::sync::mpsc::Sender<()>,
        thread: std::thread::JoinHandle<()>,
    }

    impl Holder {
        fn hold(name: &[u16]) -> Self {
            let name = name.to_vec();
            let (release, released) = std::sync::mpsc::channel();
            let (ready, held) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                let owner = claim_instance(&name).unwrap().expect("the lock is free");
                ready.send(()).unwrap();
                let _ = released.recv();
                drop(owner);
            });
            held.recv().unwrap();
            Self { release, thread }
        }

        fn release(self) {
            self.release.send(()).unwrap();
            self.thread.join().unwrap();
        }
    }

    #[test]
    fn a_launch_that_finds_the_lock_taken_does_not_keep_it_alive() {
        let name = scratch_lock();
        let owner = claim_instance(&name)
            .unwrap()
            .expect("a free lock is taken");
        assert!(claim_instance(&name).unwrap().is_none());
        assert!(claim_instance(&name).unwrap().is_none());
        drop(owner);
        assert!(
            claim_instance(&name).unwrap().is_some(),
            "the failed claims left no handle behind, so the lock is free once its owner is gone"
        );
    }

    #[test]
    fn a_launch_waiting_for_an_exiting_instance_starts_once_its_lock_is_free() {
        let name = scratch_lock();
        let instance = Holder::hold(&name);
        // The exiting instance has closed its pipe, so the handover thread never succeeds. Its
        // lock goes after the wait found it taken at least once.
        let (_handover, outcome) = std::sync::mpsc::channel();
        let exiting = std::thread::spawn(move || {
            std::thread::sleep(INSTANCE_HANDOFF_MAX_SLEEP + Duration::from_millis(300));
            instance.release();
        });
        let started = Instant::now();
        let waited = await_handover(&outcome, &name, Duration::from_secs(5)).unwrap();
        assert!(
            matches!(waited, Waited::Vacant(_)),
            "the launch takes the free lock instead of reporting a silent instance"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        exiting.join().unwrap();
    }

    #[test]
    fn a_free_lock_wins_over_a_late_unanswered_verdict() {
        let name = scratch_lock();
        let (handover, outcome) = std::sync::mpsc::channel();
        handover
            .send(Handover::Unanswered {
                attempts: 3,
                error: String::new(),
            })
            .unwrap();
        assert!(matches!(
            await_handover(&outcome, &name, Duration::from_secs(3)).unwrap(),
            Waited::Vacant(_)
        ));
    }

    #[test]
    fn a_launch_gives_up_when_the_instance_keeps_its_lock_and_stays_silent() {
        let name = scratch_lock();
        let instance = Holder::hold(&name);
        let (_handover, outcome) = std::sync::mpsc::channel();
        let started = Instant::now();
        let waited = await_handover(&outcome, &name, Duration::from_millis(700)).unwrap();
        match waited {
            Waited::Unanswered(text) => assert!(!text.is_empty()),
            _ => panic!("a silent instance that still holds its lock is reported"),
        }
        assert!(started.elapsed() >= Duration::from_millis(700));
        assert!(started.elapsed() < Duration::from_secs(5));
        instance.release();
    }

    #[test]
    fn an_accepted_handover_and_a_vanished_handover_thread_end_the_wait_at_once() {
        let name = scratch_lock();
        let instance = Holder::hold(&name);
        let (handover, outcome) = std::sync::mpsc::channel();
        handover.send(Handover::Accepted).unwrap();
        assert!(matches!(
            await_handover(&outcome, &name, Duration::from_secs(20)).unwrap(),
            Waited::Accepted
        ));

        let (handover, outcome) = std::sync::mpsc::channel::<Handover>();
        drop(handover);
        let started = Instant::now();
        assert!(matches!(
            await_handover(&outcome, &name, Duration::from_secs(20)).unwrap(),
            Waited::Unanswered(_)
        ));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "a thread that is gone cannot answer, so the wait does not run to the deadline"
        );
        instance.release();
    }

    fn scratch_folder() -> PathBuf {
        let folder = std::env::temp_dir().join(format!("ssdownload-cli-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// The one download a command line adds.
    fn added(args: &[&str]) -> AddRequest {
        let mut requests = add_requests(&argv(args)).unwrap();
        assert_eq!(requests.len(), 1, "{args:?}");
        requests.remove(0)
    }

    #[test]
    fn the_container_and_format_of_a_call_reach_the_download_as_they_are_named() {
        let call = ["--add", "https://video.example/watch", "--format", "313"];
        let mp4 = added(&[call.as_slice(), &["--container", "mp4"]].concat());
        assert_eq!(mp4.container.as_deref(), Some("mp4"));
        assert_eq!(mp4.format_id.as_deref(), Some("313"));
        assert_eq!(added(&call).container, None);
    }

    #[test]
    fn several_addresses_share_the_options_of_the_call() {
        let requests = add_requests(&argv(&[
            "--add",
            "https://files.example/a.zip",
            "--kind",
            "file",
            "https://files.example/b.zip",
            "--add",
            "ftp://files.example/c.zip",
        ]))
        .unwrap();
        let asked: Vec<_> = requests
            .iter()
            .map(|request| (request.url.as_str(), request.kind))
            .collect();
        assert_eq!(
            asked,
            [
                ("https://files.example/a.zip", DownloadKind::File),
                ("https://files.example/b.zip", DownloadKind::File),
                ("ftp://files.example/c.zip", DownloadKind::File),
            ]
        );
        for single in ["--name", "--sha256", "--request-id"] {
            let call = argv(&[
                "https://files.example/a.zip",
                "https://files.example/b.zip",
                single,
                "value",
            ]);
            let refused = add_requests(&call).unwrap_err();
            assert!(refused.to_string().contains(single), "{refused}");
        }
    }

    /// Windows PowerShell 5.1 starts a UTF-8 file with a byte order mark and writes UTF-16 with
    /// `>`.
    #[test]
    fn a_json_file_is_read_in_the_encodings_windows_powershell_writes() {
        let folder = scratch_folder();
        let json = r#"{"url":"https://files.example/a.zip","filename":"İndirme.zip"}"#;
        let utf16 = |bytes: fn(u16) -> [u8; 2]| -> Vec<u8> {
            std::iter::once(0xFEFF)
                .chain(json.encode_utf16())
                .flat_map(bytes)
                .collect()
        };
        for (encoding, bytes) in [
            ("UTF-8", json.as_bytes().to_vec()),
            (
                "UTF-8 with a mark",
                [&b"\xEF\xBB\xBF"[..], json.as_bytes()].concat(),
            ),
            ("UTF-16 LE", utf16(u16::to_le_bytes)),
            ("UTF-16 BE", utf16(u16::to_be_bytes)),
        ] {
            let file = folder.join("request.json");
            std::fs::write(&file, bytes).unwrap();
            let request = added(&["--request-json", file.to_str().unwrap()]);
            assert_eq!(
                request.filename.as_deref(),
                Some("İndirme.zip"),
                "{encoding}"
            );
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_relative_output_folder_is_the_one_below_the_callers_folder() {
        let here = std::env::current_dir().unwrap();
        for (given, expected) in [
            (r"downloads\new", here.join(r"downloads\new")),
            (r".\downloads", here.join("downloads")),
            (r"C:\Files", PathBuf::from(r"C:\Files")),
        ] {
            let request = added(&["--add", "https://files.example/a.zip", "--output", given]);
            assert_eq!(request.directory, Some(expected), "{given}");
        }
    }

    #[test]
    fn an_option_without_its_command_is_refused_instead_of_opening_the_desktop() {
        for stray in [
            &["--output", r"C:\Files"][..],
            &["--playlist"][..],
            &["--data-dir", r"D:\SSD", "--status-limit", "5"][..],
        ] {
            assert!(validate_arguments(&argv(stray)).is_err(), "{stray:?}");
        }
        assert!(validate_arguments(&[]).is_ok());
        for start in [
            &["--background"][..],
            &["--data-dir", r"D:\SSD", "--background"][..],
            &["--debug"][..],
        ] {
            assert!(validate_arguments(&argv(start)).is_ok(), "{start:?}");
        }
        // Only an added download can be waited for.
        assert!(validate_arguments(&argv(&["--request-json", "add.json", "--wait"])).is_ok());
        assert!(validate_arguments(&argv(&["https://files.example/a", "--wait"])).is_ok());
        assert!(validate_arguments(&argv(&["--pause-all", "--wait"])).is_err());
        assert!(validate_arguments(&argv(&["--wait"])).is_err());
    }

    #[test]
    fn only_a_call_that_opens_the_desktop_reports_its_failure_in_a_window() {
        for call in [
            &["-h"][..],
            &["status"][..],
            &["/?"][..],
            &["--status"][..],
            &["--stauts"][..],
            &["https://files.example/a.zip"][..],
            &["--background", "status"][..],
            &["--data-dir", r"D:\SSD", "status"][..],
            &["--data-dir"][..],
            &["--data-dir", "--background"][..],
            &["--data-dir", "X", "--data-dir"][..],
        ] {
            assert!(is_command_line(&argv(call)), "{call:?}");
            assert!(!fails_in_a_window(&argv(call), true), "{call:?}");
        }
        for start in [
            &[][..],
            &["--background"][..],
            &["--debug"][..],
            &["--data-dir", "X"][..],
            &["--background", "--data-dir", r"D:\My profile"][..],
        ] {
            assert!(!is_command_line(&argv(start)), "{start:?}");
            assert!(fails_in_a_window(&argv(start), true), "{start:?}");
        }
    }

    #[test]
    fn a_wrong_call_whose_answer_nobody_can_read_is_shown_in_a_window() {
        for call in [
            &[r"C:\Files\film.mp4"][..],
            &["status"][..],
            &["/?"][..],
            &["--background", "status"][..],
            &["--data-dir"][..],
            &["--data-dir", "X", "--data-dir"][..],
        ] {
            assert!(fails_in_a_window(&argv(call), false), "{call:?}");
        }
        // Setup waits for the end of its calls, also when it is newer than the program.
        for call in [
            &["--quit"][..],
            &["--quit-registered"][..],
            &["--register-host"][..],
            &["--an-option-of-a-later-version"][..],
            &["--data-dir", "X", "--status", "status"][..],
        ] {
            assert!(!fails_in_a_window(&argv(call), false), "{call:?}");
        }
    }

    #[test]
    fn only_a_file_a_pipe_or_a_console_takes_the_output() {
        use std::os::windows::io::AsRawHandle;
        let nowhere = std::fs::OpenOptions::new().write(true).open("NUL").unwrap();
        assert!(is_open(nowhere.as_raw_handle()));
        let (_reader, writer) = io::pipe().unwrap();
        assert!(is_open(writer.as_raw_handle()));
        let monitor = 0x10001 as HANDLE;
        for absent in [std::ptr::null_mut(), INVALID_HANDLE_VALUE, monitor] {
            assert!(!is_open(absent), "{absent:?}");
        }
    }

    #[test]
    fn a_start_that_the_update_helper_watches_fails_without_a_window() {
        let marker = std::env::temp_dir().join(format!("ssd-start-{}.json", uuid::Uuid::new_v4()));
        let (young, old) = (Duration::from_secs(1), Duration::from_secs(11));
        std::env::set_var("SSDOWNLOAD_UPDATE_MARKER", &marker);
        report_failed_start(WatchedStart::take(), Some(young), "no profile", |_| {
            panic!("the helper waits for the end of the program")
        });
        let left = std::fs::read_to_string(&marker).unwrap();
        assert!(left.contains("no profile"), "{left}");
        std::fs::remove_file(&marker).unwrap();

        // Any other start, and one the helper no longer watches.
        let mut shown = Vec::new();
        report_failed_start(WatchedStart::take(), Some(young), "other", |text| {
            shown.push(text.to_owned())
        });
        std::env::set_var("SSDOWNLOAD_UPDATE_MARKER", &marker);
        report_failed_start(WatchedStart::take(), Some(old), "late", |text| {
            shown.push(text.to_owned())
        });
        assert_eq!(shown, ["other", "late"]);
        assert!(!marker.exists());
    }

    #[test]
    fn several_addresses_are_one_add_and_a_second_command_is_still_refused() {
        let (first, second) = ("https://files.example/a.zip", "https://files.example/b.zip");
        for add in [
            &[first][..],
            &["--add", first, "--add", second][..],
            &["--add", first, second, "--output", r"C:\Files"][..],
        ] {
            assert!(validate_arguments(&argv(add)).is_ok(), "{add:?}");
        }
        for refused in [
            &["--add", first, "--status"][..],
            &[first, "--pause-all"][..],
            &["--add", first, "--request-json", "add.json"][..],
            &["a-word"][..],
        ] {
            assert!(validate_arguments(&argv(refused)).is_err(), "{refused:?}");
        }
    }

    /// An instance with administrator rights holds a lock that a launch without them may not
    /// open.
    #[test]
    fn a_lock_that_may_not_be_opened_is_explained() {
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                SECURITY_ATTRIBUTES,
            },
        };
        let name = scratch_lock();
        let deny_everyone = wide("D:(D;;GA;;;WD)");
        let mut descriptor = std::ptr::null_mut();
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                deny_everyone.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(converted, 0);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let lock = unsafe { CreateMutexW(&attributes, 0, name.as_ptr()) };
        unsafe { LocalFree(descriptor) };
        assert!(!lock.is_null());
        let owner = InstanceGuard(lock);

        let refused = claim_instance(&name)
            .err()
            .expect("the lock cannot be opened");
        // Unit tests run in Turkish.
        assert!(format!("{refused:#}").contains("yönetici"), "{refused:#}");
        drop(owner);
    }

    #[test]
    fn the_output_is_the_same_text_in_every_code_page() {
        let response = BridgeResponse {
            result: None,
            ok: true,
            message: "D:\\İndirme\\şarkı 😀.mp3".into(),
            snapshot: None,
        };
        let line = ascii_json(&serde_json::to_string(&response).unwrap());
        assert!(line.is_ascii(), "{line}");
        let read: BridgeResponse = serde_json::from_str(&line).unwrap();
        assert_eq!(read.message, response.message);
    }

    fn settings_with_passwords() -> Settings {
        let mut settings = Settings {
            download_dir: r"D:\Files".into(),
            max_active: 2,
            ui_language: "de".into(),
            site_logins: vec![SiteLogin {
                host: "files.example".into(),
                username: "me".into(),
                password: "sealed-login".into(),
                allow_http: false,
            }],
            ..Default::default()
        };
        settings.proxy.url = "http://proxy.example:8080".into();
        settings.proxy.username = "me".into();
        settings.proxy.password = "sealed-proxy".into();
        settings
    }

    /// An app of an earlier version answers with the passwords and saves what it is sent.
    #[test]
    fn a_password_never_follows_to_another_proxy_or_account() {
        let current = settings_with_passwords();
        for (file, proxy, login) in [
            (r#"{"max_active":5}"#, "sealed-proxy", "sealed-login"),
            (
                r#"{"proxy":{"mode":"none","password":""}}"#,
                "sealed-proxy",
                "sealed-login",
            ),
            (
                r#"{"proxy":{"url":"http://other.example:8080"}}"#,
                "",
                "sealed-login",
            ),
            (r#"{"proxy":{"username":"another"}}"#, "", "sealed-login"),
            (
                r#"{"site_logins":[{"host":"FILES.example","username":"me","password":""}]}"#,
                "sealed-proxy",
                "sealed-login",
            ),
            (
                r#"{"site_logins":[{"host":"files.example","username":"another"}]}"#,
                "sealed-proxy",
                "",
            ),
            (
                r#"{"proxy":{"url":"http://other.example:8080","password":"dpapi-v1:new"}}"#,
                "dpapi-v1:new",
                "sealed-login",
            ),
        ] {
            let settings = merged_settings(&current, file.as_bytes()).unwrap();
            assert_eq!(settings.proxy.password, proxy, "{file}");
            assert_eq!(settings.site_logins[0].password, login, "{file}");
        }
    }

    #[test]
    fn a_settings_file_changes_what_it_names_and_nothing_else() {
        let current = settings_with_passwords();
        let changes = br#"{"max_active":5,"proxy":{"mode":"none"}}"#;
        let settings = merged_settings(&current, changes).unwrap();
        let mut expected = serde_json::to_value(&current).unwrap();
        expected["max_active"] = 5.into();
        expected["proxy"]["mode"] = "none".into();
        assert_eq!(serde_json::to_value(&settings).unwrap(), expected);

        for (file, key) in [
            (r#"{"max_activ":5}"#, "max_activ"),
            (r#"{"proxy":{"adress":"http://proxy.example"}}"#, "adress"),
            (r#"{"queues":[{"id":"default","windwos":[]}]}"#, "windwos"),
        ] {
            let refused = merged_settings(&current, file.as_bytes()).unwrap_err();
            assert!(refused.to_string().contains(key), "{refused}");
        }
        for invalid in ["[]", r#"{"max_active":"five"}"#, "max_active=5"] {
            assert!(
                merged_settings(&current, invalid.as_bytes()).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn printed_settings_name_no_password_and_saving_them_keeps_every_one() {
        let current = settings_with_passwords();
        let mut shown = settings_without_passwords(&current).unwrap();
        assert!(!shown.to_string().contains("sealed"), "{shown}");
        shown["site_logins"][0]["allow_http"] = true.into();
        let settings = merged_settings(&current, shown.to_string().as_bytes()).unwrap();
        assert!(settings.site_logins[0].allow_http);
        assert_eq!(settings.site_logins[0].password, "sealed-login");
        assert_eq!(settings.proxy.password, "sealed-proxy");
    }

    #[test]
    fn commands_that_ask_or_stop_do_not_start_the_app_and_the_others_do() {
        for (call, needs) in [
            (&["--status"][..], true),
            (&["--pause", "id"][..], true),
            (&["--pause-all"][..], true),
            (&["--quit"][..], true),
            (&["--quit-registered"][..], true),
            (&["--resume", "id"][..], false),
            (&["--resume-all"][..], false),
            (&["--remove", "id"][..], false),
            (&["--clear-completed"][..], false),
            (&["--inspect", "https://files.example/"][..], false),
            (&["--install-tools"][..], false),
            (&["--browser-setup"][..], false),
        ] {
            let action = parse_action(&argv(call)).unwrap().unwrap();
            assert_eq!(needs_running_app(&action), needs, "{call:?}");
        }
    }

    #[test]
    fn a_start_leaves_the_app_to_an_install_helper_that_runs() {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let mut times = [FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        }; 4];
        let [created, ended, kernel, user] = &mut times;
        assert_ne!(
            unsafe { GetProcessTimes(GetCurrentProcess(), created, ended, kernel, user) },
            0
        );
        let created = u64::from(created.dwLowDateTime) | (u64::from(created.dwHighDateTime) << 32);
        let folder = scratch_folder();
        // This process stands for the helper; the other record is that of one that has ended.
        for (created, starts) in [(created, false), (created + 1, true)] {
            let record = format!("{} {created}\n", std::process::id());
            std::fs::write(folder.join("update-helper.txt"), record).unwrap();
            let mut started = false;
            unless_updating(AppPaths::new(folder.clone()).unwrap(), false, |_| {
                started = true;
                Ok(())
            })
            .unwrap();
            assert_eq!(started, starts);
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_profile_without_an_instance_is_told_from_one_that_does_not_answer() {
        let folder = scratch_folder();
        let paths = AppPaths::new(folder.clone()).unwrap();
        let absent = send_to_running(&paths, &Action::Status).unwrap_err();
        assert!(absent.is::<NotRunning>(), "{absent:#}");

        let instance = Holder::hold(&instance_lock_name(&paths));
        let silent = send_to_running(&paths, &Action::Status).unwrap_err();
        assert!(!silent.is::<NotRunning>(), "{silent:#}");
        instance.release();
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// Runs `--wait` for the jobs `a` and `b` against an app that answers with one of `rounds`
    /// each time it is asked: the id, the state and the error of the jobs it has.
    fn waited(rounds: &[&[(&str, &str, Option<&str>)]]) -> BridgeResponse {
        let mut rounds = rounds.iter();
        ended_downloads(vec!["a".into(), "b".into()], Duration::ZERO, |waiting| {
            let round = rounds.next().expect("every job has ended");
            let jobs = round
                .iter()
                .map(|(id, state, error)| {
                    assert!(waiting.iter().any(|one| one == id), "{id} has ended");
                    serde_json::from_value(serde_json::json!({
                        "id": id,
                        "request": {"url": "https://files.example/file.bin"},
                        "name": format!("{id}.bin"),
                        "state": state,
                        "path": r"D:\Files\file.bin",
                        "downloaded": 0,
                        "speed": 0,
                        "error": error,
                        "phase": "",
                        "created_at": 1,
                        "updated_at": 1,
                        "attempts": 1,
                    }))
                    .unwrap()
                })
                .collect();
            let status = serde_json::from_value(serde_json::json!({
                "ok": true,
                "message": "",
                "snapshot": {
                    "jobs": [],
                    "settings": {},
                    "inspecting": false,
                    "tools": [],
                    "installing_tools": false,
                    "messages": [],
                    "show_window_seq": 0,
                    "quit_requested": false,
                },
            }))
            .unwrap();
            Ok((status, jobs))
        })
        .unwrap()
    }

    #[test]
    fn waiting_ends_with_the_last_download_and_tells_whether_all_completed() {
        let completed = waited(&[
            &[("a", "downloading", None), ("b", "queued", None)],
            &[("a", "completed", None), ("b", "paused", None)],
            &[("b", "completed", None)],
        ]);
        assert!(completed.ok, "{}", completed.message);
        let jobs = completed.snapshot.unwrap().jobs;
        let ended: Vec<_> = jobs.iter().map(|job| job.id.as_str()).collect();
        assert_eq!(ended, ["a", "b"], "the answer holds the jobs waited for");

        let failed = waited(&[
            &[
                ("a", "failed", Some("SSD-NET-005 Not found")),
                ("b", "downloading", None),
            ],
            &[("b", "completed", None)],
        ]);
        assert!(!failed.ok);
        assert_eq!(failed.message, "a.bin: SSD-NET-005 Not found");

        for incomplete in [
            waited(&[&[("a", "completed", None), ("b", "cancelled", None)]]),
            waited(&[&[("a", "completed", None), ("b", "awaiting_source", None)]]),
            // Removed from the list while the call waited.
            waited(&[&[("a", "completed", None)]]),
        ] {
            assert!(!incomplete.ok, "{}", incomplete.message);
        }
    }
}
