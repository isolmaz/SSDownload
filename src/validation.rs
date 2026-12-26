use crate::model::{
    AddRequest, DownloadKind, FolderRule, PageLinks, QueuePolicy, Settings, SiteCrawlerPolicy,
    SyncPolicy, DEFAULT_QUEUE_ID,
};
use anyhow::{bail, Context, Result};
use chrono::Timelike;
pub(crate) const MAX_CONNECTIONS: u8 = 16;
pub(crate) const MAX_ACTIVE: u8 = 16;
pub(crate) const MAX_RETRIES: u8 = 20;
pub(crate) fn validate_url(value: &str, media_only: bool) -> Result<()> {
    let url = url::Url::parse(value.trim()).context(crate::i18n::ui(
        "Geçerli bir URL girin",
        "Enter a valid URL",
    ))?;
    let allowed = if media_only {
        matches!(url.scheme(), "http" | "https")
    } else {
        matches!(url.scheme(), "http" | "https" | "ftp")
    };
    if !allowed || url.host_str().is_none() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Bu bağlantı protokolü desteklenmiyor. HTTP/HTTPS bağlantısı kullanın.",
                "This URL protocol is not supported. Use an HTTP/HTTPS URL."
            )
        );
    }
    if value.len() > 32 * 1024 || value.contains(['\r', '\n', '\0']) {
        bail!(
            "{}",
            crate::i18n::ui(
                "Geçersiz veya aşırı uzun bağlantı",
                "Invalid or excessively long URL"
            )
        );
    }
    Ok(())
}
pub(crate) fn validate_headers(headers: &std::collections::BTreeMap<String, String>) -> Result<()> {
    if headers.len() > 64 {
        bail!(
            "{}",
            crate::i18n::ui("Çok fazla HTTP başlığı", "Too many HTTP headers")
        );
    }
    for (key, value) in headers {
        if key.is_empty()
            || key.len() > 256
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
            || value.len() > 16384
            || value.contains(['\r', '\n', '\0'])
        {
            bail!(
                "{}",
                crate::i18n::ui("Geçersiz HTTP başlığı", "Invalid HTTP header")
            );
        }
    }
    Ok(())
}
pub(crate) fn validate_new_job(settings: &Settings, request: &AddRequest) -> Result<()> {
    settings
        .usage_modes
        .validate()
        .map_err(anyhow::Error::msg)?;
    if !settings.usage_modes.allows(request.kind) {
        let kind = match request.kind {
            DownloadKind::Auto => crate::i18n::ui("otomatik dosya/video", "automatic file/video"),
            DownloadKind::File => crate::i18n::ui("dosya", "file"),
            DownloadKind::Video => crate::i18n::ui("video", "video"),
            DownloadKind::Audio => crate::i18n::ui("ses", "audio"),
        };
        bail!("{}", crate::i18n::ui_format!("{kind} indirmeleri kullanım amacınızda kapalı. Ayarlar > Kullanım amacı bölümünden etkinleştirin.", "{kind} downloads are disabled for your usage mode. Enable them in Settings > Usage mode.", kind = kind));
    }
    if request.audio_format_id.is_some() && !request.audio_tracks.is_empty() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Tek ses seçimi ile çoklu ses seçimi birlikte kullanılamaz.",
                "Single and multiple audio selections cannot be combined."
            )
        );
    }
    if (!request.subtitle_languages.is_empty() || request.subtitle_mode.is_some())
        && !request.subtitle_tracks.is_empty()
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Eski altyazı seçimi ile açık altyazı parçası seçimi birlikte kullanılamaz.",
                "Legacy subtitle selection and explicit subtitle tracks cannot be combined."
            )
        );
    }
    if request.format_id.is_some() && request.video_format_id.is_some() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Birden fazla video format kimliği aynı anda kullanılamaz.",
                "Multiple video format IDs cannot be used together."
            )
        );
    }
    if let Some(queue_id) = request.queue_id.as_deref() {
        if !valid_id(queue_id) || !settings.queues.iter().any(|queue| queue.id == queue_id) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Seçilen kuyruk bulunamadı.",
                    "The selected queue was not found."
                )
            );
        }
    }
    Ok(())
}

fn blank_or_control(character: char) -> bool {
    character.is_whitespace() || character.is_control()
}

/// Bounds every field of a relayed extension event so the log cannot be used as a channel for
/// URLs, credentials or unbounded text.
pub fn validate_relay_events(events: &[crate::model::RelayEvent]) -> Result<()> {
    if events.is_empty() || events.len() > 50 {
        bail!(
            "{}",
            crate::i18n::ui(
                "Olay günlüğü partisi 1–50 olay içermelidir",
                "An event batch must contain 1–50 events"
            )
        );
    }
    for event in events {
        // The event name is validated per event by the recorder: one malformed name is counted
        // as rejected instead of silencing a whole report. Every other field below is a bound
        // the batch must satisfy, because those fields carry the payload.
        if let Some(code) = &event.code {
            if crate::error_codes::from_text(code).is_none() {
                bail!(
                    "{}",
                    crate::i18n::ui("Bilinmeyen hata kodu", "Unknown error code")
                );
            }
        }
        if let Some(host) = &event.host {
            if host.is_empty()
                || host.len() > 190
                || host.contains(['/', '\\', ':', '@', '?', '#'])
                || host.contains(blank_or_control)
                || host.contains("..")
            {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Olay host alanı yalnız ana makine adı olabilir",
                        "The event host field must contain only a host name"
                    )
                );
            }
        }
        if let Some(job) = &event.job {
            if job.len() > 64 || job.contains(blank_or_control) {
                bail!(
                    "{}",
                    crate::i18n::ui("Geçersiz iş kimliği", "Invalid job ID")
                );
            }
        }
        if let Some(detail) = &event.detail {
            if detail.len() > 300 || detail.contains(['\r', '\n', '\0']) {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Olay ayrıntısı çok uzun veya çok satırlı",
                        "Event details are too long or contain multiple lines"
                    )
                );
            }
        }
        if let Some(outcome) = &event.outcome {
            if crate::logging::parse_outcome(outcome).is_none() {
                bail!(
                    "{}",
                    crate::i18n::ui("Geçersiz olay sonucu", "Invalid event outcome")
                );
            }
        }
    }
    Ok(())
}

/// Most links one page may hand over; the extension sends no more.
pub(crate) const MAX_PAGE_LINKS: usize = 2000;
/// Longest link text in bytes: the extension's 200 UTF-16 units take at most three each.
const MAX_LINK_LABEL: usize = 600;
pub(crate) fn validate_page_links(page: &PageLinks) -> Result<()> {
    validate_url(&page.page_url, true)?;
    if page.links.is_empty()
        || page.links.len() > MAX_PAGE_LINKS
        || page
            .links
            .iter()
            .any(|link| link.label.len() > MAX_LINK_LABEL)
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Sayfanın bağlantı listesi boş veya çok büyük.",
                "The page's list of links is empty or too large."
            )
        );
    }
    for link in &page.links {
        validate_url(&link.url, false)?;
        crate::transfer::validate_source_url(&link.url)?;
    }
    Ok(())
}

/// Most entries each list of the browser takeover may hold; the extension reads no more.
const MAX_TAKEOVER_ENTRIES: usize = 256;
fn validate_takeover_count(entries: &[String]) -> Result<()> {
    if entries.len() > MAX_TAKEOVER_ENTRIES {
        bail!(
            "{}",
            crate::i18n::ui(
                "Listede en fazla 256 öğe olabilir.",
                "A list can hold at most 256 entries."
            )
        );
    }
    Ok(())
}
/// The extension reads the last ending of a file name, so a type holds no dot.
pub(crate) fn validate_takeover_extensions(extensions: &[String]) -> Result<()> {
    validate_takeover_count(extensions)?;
    let valid = |extension: &String| {
        (1..=8).contains(&extension.len())
            && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
    };
    if extensions.is_empty() || !extensions.iter().all(valid) {
        bail!(
            "{}",
            crate::i18n::ui(
                "En az bir dosya türü girin; her tür noktasız 1–8 harf veya rakamdır (örn. zip).",
                "Enter at least one file type; each is 1–8 letters or digits without a dot (e.g. zip)."
            )
        );
    }
    Ok(())
}
pub(crate) fn validate_takeover_hosts(hosts: &[String]) -> Result<()> {
    validate_takeover_count(hosts)?;
    for host in hosts {
        if host.len() > 253
            || host.contains('*')
            || crate::network::canonical_host_name(host).is_none()
        {
            bail!(
                "{}",
                crate::i18n::ui_format!(
                    "\"{0}\" bir site adı değil. Yalnız sunucu adını girin (örn. example.com).",
                    "\"{0}\" is not a site name. Enter only the host name (e.g. example.com).",
                    host
                )
            );
        }
    }
    Ok(())
}

pub(crate) fn validate_settings(settings: &Settings) -> Result<()> {
    if !matches!(settings.last_video_container.as_str(), "mp4" | "mkv")
        || settings
            .last_video_height
            .is_some_and(|height| height == 0 || height > 16384)
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Geçersiz video biçimi veya çözünürlük tercihi",
                "Invalid video format or resolution preference"
            )
        );
    }
    if !(1..=MAX_ACTIVE).contains(&settings.max_active)
        || !(1..=MAX_CONNECTIONS).contains(&settings.connections)
        || !(1..=MAX_CONNECTIONS).contains(&settings.media_fragment_connections)
        || !(1..=MAX_ACTIVE).contains(&settings.per_host_limit)
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "İş ve bağlantı sınırları 1–16 arasında olmalı.",
                "Job and connection limits must be between 1 and 16."
            )
        );
    }
    if settings.retry_limit > MAX_RETRIES {
        bail!(
            "{}",
            crate::i18n::ui(
                "Yeniden deneme sınırı en fazla 20 olabilir.",
                "The retry limit cannot exceed 20."
            )
        );
    }
    if settings.speed_limit_kib > u64::MAX / 1024 {
        bail!(
            "{}",
            crate::i18n::ui("Hız sınırı çok büyük.", "The speed limit is too large.")
        );
    }
    if crate::logging::Level::parse(&settings.logging_level).is_none() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Günlük düzeyi off, error, normal veya detailed olmalı.",
                "The logging level must be off, error, normal or detailed."
            )
        );
    }
    if settings.download_dir.as_os_str().is_empty() || !settings.download_dir.is_absolute() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Mutlak bir indirme klasörü seçin.",
                "Choose an absolute download directory."
            )
        );
    }
    for time in [&settings.schedule_start, &settings.schedule_end] {
        chrono::NaiveTime::parse_from_str(time, "%H:%M").context(crate::i18n::ui(
            "Zamanlama saati SS:DD biçiminde olmalı (örn. 23:30)",
            "The schedule time must use HH:MM format (e.g. 23:30)",
        ))?;
    }
    settings
        .usage_modes
        .validate()
        .map_err(anyhow::Error::msg)?;
    if settings.queues.is_empty() || settings.queues.len() > 64 {
        bail!(
            "{}",
            crate::i18n::ui(
                "En az bir, en fazla 64 kuyruk tanımlanabilir.",
                "Define between 1 and 64 queues."
            )
        );
    }
    if settings
        .queues
        .iter()
        .filter(|queue| queue.id == DEFAULT_QUEUE_ID)
        .count()
        != 1
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Varsayılan kuyruk eksik veya yinelenmiş.",
                "The default queue is missing or duplicated."
            )
        );
    }
    let mut queue_ids = std::collections::BTreeSet::new();
    for queue in &settings.queues {
        validate_queue(queue)?;
        if !queue_ids.insert(&queue.id) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Kuyruk kimlikleri yinelenemez.",
                    "Queue IDs must be unique."
                )
            );
        }
    }
    validate_transfer_options(settings)?;
    validate_file_program(settings)?;
    validate_takeover_extensions(&settings.takeover_extensions)?;
    validate_takeover_hosts(&settings.takeover_excluded_hosts)?;
    if settings.folder_rules.len() > 256 {
        bail!(
            "{}",
            crate::i18n::ui(
                "En fazla 256 klasör kuralı tanımlanabilir.",
                "No more than 256 folder rules can be defined."
            )
        );
    }
    let mut rule_ids = std::collections::BTreeSet::new();
    for rule in &settings.folder_rules {
        validate_folder_rule(rule)?;
        if !rule_ids.insert(&rule.id) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Klasör kuralı kimlikleri yinelenemez.",
                    "Folder rule IDs must be unique."
                )
            );
        }
    }
    if settings.synchronization_policies.len() > 128 {
        bail!(
            "{}",
            crate::i18n::ui(
                "En fazla 128 senkronizasyon tanımlanabilir.",
                "No more than 128 synchronizations can be defined."
            )
        );
    }
    let mut sync_ids = std::collections::BTreeSet::new();
    for policy in &settings.synchronization_policies {
        validate_sync_policy(policy)?;
        if !sync_ids.insert(&policy.id) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Senkronizasyon kimlikleri yinelenemez.",
                    "Synchronization IDs must be unique."
                )
            );
        }
    }
    validate_crawler_policy(&settings.crawler_policy)?;
    Ok(())
}

pub(crate) fn validate_queue(queue: &QueuePolicy) -> Result<()> {
    if !valid_id(&queue.id) || queue.name.trim().is_empty() || queue.name.chars().count() > 80 {
        bail!(
            "{}",
            crate::i18n::ui(
                "Kuyruk kimliği veya adı geçersiz.",
                "Invalid queue ID or name."
            )
        );
    }
    if !(1..=MAX_ACTIVE).contains(&queue.concurrency) {
        bail!(
            "{}",
            crate::i18n::ui(
                "Kuyruk eşzamanlılığı 1–16 arasında olmalı.",
                "Queue concurrency must be between 1 and 16."
            )
        );
    }
    if queue.windows.len() > 16 {
        bail!(
            "{}",
            crate::i18n::ui(
                "Bir kuyrukta en fazla 16 zaman aralığı olabilir.",
                "A queue can have no more than 16 time windows."
            )
        );
    }
    let mut occupied_week_minutes = vec![false; 7 * 24 * 60];
    for window in &queue.windows {
        let start =
            chrono::NaiveTime::parse_from_str(&window.start, "%H:%M").context(crate::i18n::ui(
                "Kuyruk başlangıç saati SS:DD biçiminde olmalı",
                "The queue start time must use HH:MM format",
            ))?;
        let end =
            chrono::NaiveTime::parse_from_str(&window.end, "%H:%M").context(crate::i18n::ui(
                "Kuyruk bitiş saati SS:DD biçiminde olmalı",
                "The queue end time must use HH:MM format",
            ))?;
        if window.weekdays.iter().any(|day| *day > 6) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Haftanın günü 0–6 arasında olmalı.",
                    "The weekday must be between 0 and 6."
                )
            );
        }
        let unique = window
            .weekdays
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        if unique.len() != window.weekdays.len() {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Kuyruk günleri yinelenemez.",
                    "Queue weekdays must be unique."
                )
            );
        }
        let start_minute = start.num_seconds_from_midnight() as usize / 60;
        let end_minute = end.num_seconds_from_midnight() as usize / 60;
        let duration = if start_minute == end_minute {
            24 * 60
        } else {
            (end_minute + 24 * 60 - start_minute) % (24 * 60)
        };
        let days = if window.weekdays.is_empty() {
            (0u8..7).collect::<Vec<_>>()
        } else {
            window.weekdays.clone()
        };
        for day in days {
            let absolute_start = day as usize * 24 * 60 + start_minute;
            for offset in 0..duration {
                let minute = (absolute_start + offset) % occupied_week_minutes.len();
                if std::mem::replace(&mut occupied_week_minutes[minute], true) {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Kuyruk zaman aralıkları birbiriyle çakışamaz.",
                            "Queue time windows must not overlap."
                        )
                    );
                }
            }
        }
    }
    if let Some(quota) = &queue.quota {
        if quota.limit_bytes == 0 {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Kuyruk kotası sıfır olamaz.",
                    "The queue quota cannot be zero."
                )
            );
        }
        if quota.period_key.len() > 64 || quota.period_key.contains(['\r', '\n', '\0']) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Kuyruk kota dönemi geçersiz.",
                    "Invalid queue quota period."
                )
            );
        }
    }
    if let crate::model::CompletionAction::RunProgram {
        program,
        arguments,
        countdown_seconds,
    } = &queue.completion
    {
        if !program.is_absolute() || program.as_os_str().is_empty() || arguments.len() > 64 {
            bail!("{}", crate::i18n::ui("Bitiş programı mutlak bir yol olmalı ve en fazla 64 argüman alabilir.", "The completion program must use an absolute path and accept no more than 64 arguments."));
        }
        if arguments
            .iter()
            .any(|arg| arg.len() > 4096 || arg.contains('\0'))
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Bitiş programı argümanı geçersiz.",
                    "Invalid completion program argument."
                )
            );
        }
        if *countdown_seconds > 3600 {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Bitiş eylemi geri sayımı en fazla bir saat olabilir.",
                    "The completion action countdown cannot exceed one hour."
                )
            );
        }
    }
    if let crate::model::CompletionAction::ShutdownComputer { countdown_seconds } =
        &queue.completion
    {
        if *countdown_seconds > 3600 {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Kapatma geri sayımı en fazla bir saat olabilir.",
                    "The shutdown countdown cannot exceed one hour."
                )
            );
        }
    }
    Ok(())
}

/// The extensions in a list the user types: `zip, .7z; *.tar.gz` holds `zip`, `7z` and `tar.gz`.
pub(crate) fn file_extensions(text: &str) -> Vec<String> {
    let mut extensions = Vec::new();
    for part in text.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';')) {
        let extension = part.trim_start_matches(['*', '.']).to_lowercase();
        if !extension.is_empty() && !extensions.contains(&extension) {
            extensions.push(extension);
        }
    }
    extensions
}

/// The program that is started for each finished file runs without a shell, which a batch file
/// needs.
fn validate_file_program(settings: &Settings) -> Result<()> {
    let program = &settings.file_program;
    if !program.as_os_str().is_empty()
        && (!program.is_absolute()
            || program
                .extension()
                .is_none_or(|extension| !extension.eq_ignore_ascii_case("exe")))
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Biten dosyalar için tam yoluyla bir .exe programı seçin.",
                "Choose a .exe program with its full path for finished files."
            )
        );
    }
    let arguments = &settings.file_program_arguments;
    if arguments.len() > 4096 || arguments.contains('\0') {
        bail!(
            "{}",
            crate::i18n::ui(
                "Bitiş programı argümanı geçersiz.",
                "Invalid completion program argument."
            )
        );
    }
    Ok(())
}

fn validate_folder_rule(rule: &FolderRule) -> Result<()> {
    let any_host = rule.host.trim().is_empty();
    if !valid_id(&rule.id) || rule.host.len() > 253 {
        bail!(
            "{}",
            crate::i18n::ui(
                "Klasör kuralı kimliği veya host adı geçersiz.",
                "Invalid folder rule ID or host name."
            )
        );
    }
    if any_host && rule.extensions.is_empty() && rule.kinds.is_empty() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Klasör kuralı için bir host, dosya türü veya indirme türü girin.",
                "Enter a host, file types or a download type for the folder rule."
            )
        );
    }
    if rule.extensions.len() > 64
        || rule.extensions.iter().any(|extension| {
            extension.len() > 32
                || extension
                    .split('.')
                    .any(|part| part.is_empty() || !part.chars().all(char::is_alphanumeric))
        })
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Dosya türlerini zip, pdf, tar.gz gibi uzantılarla yazın (en fazla 64).",
                "Write the file types as extensions such as zip, pdf, tar.gz (at most 64)."
            )
        );
    }
    if !any_host && crate::network::canonical_host_name(&rule.host).is_none() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Klasör kuralı yalnız tam bir host adı içermeli.",
                "A folder rule must contain only a complete host name."
            )
        );
    }
    if rule
        .kinds
        .iter()
        .enumerate()
        .any(|(index, kind)| rule.kinds[..index].contains(kind))
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Klasör kuralı türleri yinelenemez.",
                "Folder rule types must be unique."
            )
        );
    }
    if !rule.destination.is_absolute()
        || rule
            .destination
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Klasör kuralı hedefi güvenli, mutlak bir yol olmalı.",
                "The folder rule destination must be a safe absolute path."
            )
        );
    }
    if rule.kinds.contains(&DownloadKind::Auto) {
        bail!(
            "{}",
            crate::i18n::ui(
                "Klasör kuralında otomatik tür yerine dosya, video veya ses seçin.",
                "Choose file, video or audio rather than automatic for a folder rule."
            )
        );
    }
    Ok(())
}

fn validate_sync_policy(policy: &SyncPolicy) -> Result<()> {
    if !valid_id(&policy.id) || !(1..=525_600).contains(&policy.interval_minutes) {
        bail!(
            "{}",
            crate::i18n::ui(
                "Senkronizasyon kimliği veya aralığı geçersiz.",
                "Invalid synchronization ID or interval."
            )
        );
    }
    validate_url(&policy.url, false)?;
    let parsed = url::Url::parse(&policy.url)?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Senkronizasyon yalnız kullanıcı bilgisi içermeyen HTTP/HTTPS adresi kullanabilir.",
                "Synchronization requires an HTTP/HTTPS URL without user credentials."
            )
        );
    }
    if !policy.destination.is_absolute()
        || policy.destination.file_name().is_none()
        || policy
            .destination
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        || policy.destination.exists() && policy.destination.is_dir()
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Senkronizasyon hedefi güvenli, mutlak bir dosya yolu olmalı.",
                "The synchronization destination must be a safe absolute file path."
            )
        );
    }
    if policy
        .content_sha256
        .as_ref()
        .is_some_and(|hash| hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Senkronizasyon içerik özeti geçersiz.",
                "Invalid synchronization content digest."
            )
        );
    }
    for (label, value) in [
        ("ETag", policy.etag.as_deref()),
        ("Last-Modified", policy.last_modified.as_deref()),
    ] {
        if value.is_some_and(|value| value.len() > 8192 || value.contains(['\r', '\n', '\0'])) {
            bail!(
                "{}",
                crate::i18n::ui_format!(
                    "Senkronizasyon {label} doğrulayıcısı geçersiz.",
                    "Invalid synchronization {label} validator.",
                    label = label
                )
            );
        }
    }
    if policy
        .last_error
        .as_ref()
        .is_some_and(|error| error.len() > 16 * 1024)
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Senkronizasyon hata kaydı çok uzun.",
                "The synchronization error record is too long."
            )
        );
    }
    Ok(())
}

pub(crate) fn validate_crawler_policy(policy: &SiteCrawlerPolicy) -> Result<()> {
    if policy.max_depth > 8
        || !(1..=1_000).contains(&policy.max_pages)
        || !(1..=10_000).contains(&policy.max_candidates)
        || !(1..=16 * 1024 * 1024).contains(&policy.max_response_bytes)
        || policy.max_total_bytes < policy.max_response_bytes
        || policy.max_total_bytes > 256 * 1024 * 1024
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Site tarayıcı sınırları geçersiz.",
                "Invalid site crawler limits."
            )
        );
    }
    if policy.allowed_kinds.is_empty() || policy.allowed_kinds.contains(&DownloadKind::Auto) {
        bail!(
            "{}",
            crate::i18n::ui(
                "Site tarayıcı en az bir açık dosya, video veya ses türü seçmeli.",
                "The site crawler must select at least one explicit file, video or audio type."
            )
        );
    }
    Ok(())
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Scheduled speed limit, proxy and site-login settings.
fn validate_transfer_options(settings: &Settings) -> Result<()> {
    for time in [&settings.speed_schedule_start, &settings.speed_schedule_end] {
        chrono::NaiveTime::parse_from_str(time, "%H:%M").context(crate::i18n::ui(
            "Hız sınırı saati SS:DD biçiminde olmalı (örn. 09:00)",
            "The speed limit time must use HH:MM format (e.g. 09:00)",
        ))?;
    }
    if settings.speed_schedule_kib > u64::MAX / 1024 {
        bail!(
            "{}",
            crate::i18n::ui("Hız sınırı çok büyük.", "The speed limit is too large.")
        );
    }
    validate_proxy(&settings.proxy)?;
    if settings.site_logins.len() > 64 {
        bail!(
            "{}",
            crate::i18n::ui(
                "En fazla 64 site girişi tanımlanabilir.",
                "No more than 64 site logins can be defined."
            )
        );
    }
    let mut hosts = std::collections::BTreeSet::new();
    for login in &settings.site_logins {
        let typed = login.host.trim();
        let Some(host) = crate::network::canonical_host_name(typed).filter(|_| {
            !typed.is_empty() && typed.len() <= 253 && !typed.contains(['/', ':', '@', ' '])
        }) else {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Site girişi için geçerli bir sunucu adı girin (örn. dosya.example.com).",
                    "Enter a valid host name for the site login (e.g. files.example.com)."
                )
            );
        };
        if login.username.is_empty()
            || login.username.len() > 256
            || login.username.contains([':', '\r', '\n'])
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Site girişi kullanıcı adı boş olamaz ve ':' içeremez.",
                    "The site login user name cannot be empty or contain ':'."
                )
            );
        }
        validate_sealed(&login.password)?;
        if !hosts.insert(host) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Aynı sunucu için birden fazla site girişi tanımlanamaz.",
                    "Only one site login can be defined per host."
                )
            );
        }
    }
    Ok(())
}

/// A stored secret is empty or a DPAPI envelope; plaintext never reaches the store.
fn validate_sealed(value: &str) -> Result<()> {
    if !value.is_empty() && !value.starts_with("dpapi-v1:") {
        bail!(
            "{}",
            crate::i18n::ui(
                "Parola korunmadan kaydedilemez.",
                "A password cannot be saved unprotected."
            )
        );
    }
    Ok(())
}

pub(crate) fn validate_proxy(proxy: &crate::model::ProxySettings) -> Result<()> {
    match proxy.mode.as_str() {
        "system" | "none" => {}
        "manual" => {
            let parsed = url::Url::parse(proxy.url.trim()).ok();
            let valid = parsed.as_ref().is_some_and(|url| {
                matches!(url.scheme(), "http" | "socks5" | "socks5h")
                    && url.host_str().is_some_and(|host| !host.is_empty())
                    && url.port_or_known_default().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && matches!(url.path(), "" | "/")
                    && url.query().is_none()
            });
            if !valid {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Proxy adresi http://sunucu:port veya socks5://sunucu:port biçiminde olmalı; kullanıcı adı ve parola ayrı alanlara girilir.",
                        "The proxy address must be http://host:port or socks5://host:port; enter the user name and password in their own fields."
                    )
                );
            }
        }
        _ => bail!(
            "{}",
            crate::i18n::ui("Geçersiz proxy kipi.", "Invalid proxy mode.")
        ),
    }
    if proxy.username.len() > 256 || proxy.username.contains([':', '\r', '\n']) {
        bail!(
            "{}",
            crate::i18n::ui(
                "Proxy kullanıcı adı ':' içeremez.",
                "The proxy user name cannot contain ':'."
            )
        );
    }
    validate_sealed(&proxy.password)
}

/// Upper bound of addresses one batch pattern may produce.
pub(crate) const MAX_BATCH_URLS: usize = 1000;
/// Upper bound of ranges in one batch address: each is one level of recursion.
const MAX_BATCH_RANGES: usize = 8;

/// Expands the first `[start-end]` range of a batch address, recursively, into the
/// addresses it names: numeric ranges keep the start's zero padding (`[001-120]`), letter
/// ranges run inside one case (`[a-z]`). `Ok(None)` means the text holds no range.
pub(crate) fn expand_batch_pattern(value: &str) -> Result<Option<Vec<String>>> {
    let Some((prefix, range, suffix)) = find_batch_range(value) else {
        return Ok(None);
    };
    let mut further = std::iter::successors(find_batch_range(suffix), |&(_, _, rest)| {
        find_batch_range(rest)
    });
    if further.nth(MAX_BATCH_RANGES - 1).is_some() {
        bail!(
            "{}",
            crate::i18n::ui_format!(
                "Bir toplu indirme deseni en fazla {limit} aralık içerebilir. Dosya adına ait köşeli parantezleri %5B ve %5D olarak yazın.",
                "A batch pattern can hold at most {limit} ranges. Write square brackets that belong to a file name as %5B and %5D.",
                limit = MAX_BATCH_RANGES
            )
        );
    }
    let (start, end) = range.split_once('-').expect("checked by find_batch_range");
    let items: Vec<String> =
        if let (Ok(first), Ok(last)) = (start.parse::<u64>(), end.parse::<u64>()) {
            if first > last || last - first >= MAX_BATCH_URLS as u64 {
                bail!("{}", batch_limit_message());
            }
            let width = if start.len() > 1 && start.starts_with('0') {
                start.len()
            } else {
                0
            };
            (first..=last).map(|n| format!("{n:0width$}")).collect()
        } else {
            let (first, last) = (
                start.chars().next().unwrap_or('a'),
                end.chars().next().unwrap_or('a'),
            );
            (first..=last).map(String::from).collect()
        };
    let mut out = Vec::new();
    for item in items {
        let expanded = format!("{prefix}{item}{suffix}");
        match expand_batch_pattern(&expanded)? {
            Some(nested) => out.extend(nested),
            None => out.push(expanded),
        }
        if out.len() > MAX_BATCH_URLS {
            bail!("{}", batch_limit_message());
        }
    }
    Ok(Some(out))
}

fn batch_limit_message() -> &'static str {
    crate::i18n::ui(
        "Toplu indirme deseni en fazla 1000 adres üretebilir ve aralık başı sonundan büyük olamaz.",
        "A batch pattern can produce at most 1000 addresses and a range cannot start after its end.",
    )
}

/// `(prefix, "a-b", suffix)` for the first bracket that holds a numeric range of
/// equal-or-shorter digits or a single-case letter range.
fn find_batch_range(value: &str) -> Option<(&str, &str, &str)> {
    let mut offset = 0;
    while let Some(open) = value[offset..].find('[') {
        let open = offset + open;
        let close = open + value[open..].find(']')?;
        let inner = &value[open + 1..close];
        if let Some((start, end)) = inner.split_once('-') {
            let numeric = !start.is_empty()
                && !end.is_empty()
                && start.len() <= 9
                && end.len() <= 9
                && start.bytes().all(|b| b.is_ascii_digit())
                && end.bytes().all(|b| b.is_ascii_digit());
            let letters = start.len() == 1
                && end.len() == 1
                && start.bytes().zip(end.bytes()).all(|(a, b)| {
                    (a.is_ascii_lowercase() && b.is_ascii_lowercase() && a <= b)
                        || (a.is_ascii_uppercase() && b.is_ascii_uppercase() && a <= b)
                });
            if numeric || letters {
                return Some((&value[..open], inner, &value[close + 1..]));
            }
        }
        offset = close + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RelayEvent;

    fn relay(event: &str) -> RelayEvent {
        RelayEvent {
            event: event.into(),
            level: None,
            outcome: None,
            code: None,
            host: None,
            job: None,
            detail: None,
        }
    }

    #[test]
    fn relay_event_batch_accepts_bounded_events() {
        let mut event = relay("relay.capture.observed");
        event.level = Some("warn".into());
        event.outcome = Some("partial".into());
        event.code = Some("SSD-EXT-010".into());
        event.host = Some("site.example".into());
        event.job = Some("relayjob0001".into());
        event.detail = Some("x".repeat(300));
        assert!(validate_relay_events(&[event]).is_ok());
    }

    #[test]
    fn relay_event_batch_enforces_the_one_to_fifty_bound() {
        assert!(validate_relay_events(&[]).is_err());
        let over_limit: Vec<RelayEvent> =
            (0..51).map(|_| relay("relay.capture.observed")).collect();
        assert!(validate_relay_events(&over_limit).is_err());
        let at_limit: Vec<RelayEvent> = (0..50).map(|_| relay("relay.capture.observed")).collect();
        assert!(validate_relay_events(&at_limit).is_ok());
    }

    #[test]
    fn relay_event_host_must_be_a_bare_host_name() {
        let padded = format!("{}a.example", " ".repeat(300));
        for host in [
            "https://site.example/x",
            "site.example:443",
            "a.example\nx",
            "a.example\t",
            "a\0b",
            padded.as_str(),
        ] {
            let mut event = relay("relay.capture.observed");
            event.host = Some(host.into());
            assert!(validate_relay_events(&[event]).is_err(), "{host:?}");
        }
        let mut bare = relay("relay.capture.observed");
        bare.host = Some("site.example".into());
        assert!(validate_relay_events(&[bare]).is_ok());
    }

    #[test]
    fn relay_event_job_is_one_printable_word() {
        for job in ["job\n1", "job\t1", "job\u{0}1", "1 | failed"] {
            let mut event = relay("relay.capture.observed");
            event.job = Some(job.into());
            assert!(validate_relay_events(&[event]).is_err(), "{job:?}");
        }
    }

    #[test]
    fn a_disabled_kind_is_named_in_the_language_of_the_message() {
        let mut settings = Settings::default();
        settings.usage_modes.video = false;
        let request = AddRequest {
            kind: DownloadKind::Video,
            ..AddRequest::default()
        };
        for (language, kind) in [
            ("de", "Video"),
            ("pl", "wideo"),
            ("zh", "视频"),
            ("en", "video"),
        ] {
            let error = crate::i18n::with_language(language, || {
                validate_new_job(&settings, &request)
                    .unwrap_err()
                    .to_string()
            });
            assert!(error.contains(kind), "{language}: {error}");
        }
    }

    #[test]
    fn relay_event_rejects_unknown_codes_and_malformed_names() {
        let mut unknown_code = relay("relay.capture.observed");
        unknown_code.code = Some("SSD-XXX-999".into());
        assert!(validate_relay_events(&[unknown_code]).is_err());

        // A malformed name is rejected per event by the recorder, so the batch itself passes.
        for name in ["Site.Event", &"a".repeat(65)] {
            assert!(validate_relay_events(&[relay(name)]).is_ok(), "{name}");
            assert!(!crate::logging::valid_event_name(name), "{name}");
        }
    }

    #[test]
    fn relay_event_rejects_unbounded_or_multiline_details() {
        let mut long_detail = relay("relay.capture.observed");
        long_detail.detail = Some("x".repeat(301));
        assert!(validate_relay_events(&[long_detail]).is_err());

        let mut multiline = relay("relay.capture.observed");
        multiline.detail = Some("first line\nsecond line".into());
        assert!(validate_relay_events(&[multiline]).is_err());
    }

    #[test]
    fn batch_patterns_expand_padded_numbers_letters_and_nested_ranges() {
        assert_eq!(
            expand_batch_pattern("https://a.example/x.zip").unwrap(),
            None
        );
        let numbers = expand_batch_pattern("https://a.example/img[008-011].jpg")
            .unwrap()
            .unwrap();
        assert_eq!(
            numbers,
            [
                "https://a.example/img008.jpg",
                "https://a.example/img009.jpg",
                "https://a.example/img010.jpg",
                "https://a.example/img011.jpg"
            ]
        );
        let nested = expand_batch_pattern("https://a.example/[a-b]/[1-2].bin")
            .unwrap()
            .unwrap();
        assert_eq!(nested.len(), 4);
        assert_eq!(nested[3], "https://a.example/b/2.bin");
        assert!(expand_batch_pattern("https://a.example/[1-5000].bin").is_err());
        assert!(expand_batch_pattern("https://a.example/[9-1].bin").is_err());
        assert_eq!(expand_batch_pattern("https://[::1]/x").unwrap(), None);
    }

    #[test]
    fn a_batch_address_holds_at_most_eight_ranges() {
        let address = |ranges: usize| format!("https://a.example/{}.bin", "[1-1]".repeat(ranges));
        assert_eq!(
            expand_batch_pattern(&address(8)).unwrap().unwrap(),
            ["https://a.example/11111111.bin"]
        );
        assert!(expand_batch_pattern(&address(9)).is_err());
    }

    #[test]
    fn a_folder_rule_takes_a_host_name_in_any_spelling_and_nothing_else() {
        let accepted = |host: &str| {
            validate_folder_rule(&FolderRule {
                id: "rule-1".into(),
                host: host.into(),
                destination: r"C:\Downloads".into(),
                ..Default::default()
            })
            .is_ok()
        };
        for host in [
            "files.example",
            " Files.Example. ",
            "bücher.example",
            "BÜCHER.example",
            "xn--bcher-kva.example",
            "192.168.1.10",
            "[::1]",
        ] {
            assert!(accepted(host), "{host}");
        }
        for host in [
            "",
            ".",
            "a b",
            "https://files.example",
            "files.example/a",
            "files.example:8080",
            "user@files.example",
            "files.example?a",
            "files.example#a",
        ] {
            assert!(!accepted(host), "{host}");
        }
    }

    #[test]
    fn a_folder_rule_without_a_host_needs_file_types_or_a_download_type() {
        let accepted = |kinds: &[DownloadKind], extensions: &[&str]| {
            validate_folder_rule(&FolderRule {
                id: "rule-1".into(),
                kinds: kinds.to_vec(),
                extensions: extensions.iter().map(|part| part.to_string()).collect(),
                destination: r"C:\Downloads".into(),
                ..Default::default()
            })
            .is_ok()
        };
        assert!(accepted(&[], &["zip", "7Z", "tar.gz"]));
        assert!(accepted(&[DownloadKind::Audio], &[]));
        assert!(!accepted(&[], &[]));
        for extension in ["", ".zip", "zip.", "*.zip", "a b", r"zip\..", "zip/a"] {
            assert!(!accepted(&[], &[extension]), "{extension}");
        }
    }

    #[test]
    fn typed_file_types_are_read_in_any_usual_spelling() {
        assert_eq!(
            file_extensions(" zip, .PDF;*.tar.gz\t7z zip ,"),
            ["zip", "pdf", "tar.gz", "7z"]
        );
        assert!(file_extensions(" , ").is_empty());
    }

    #[test]
    fn the_program_for_finished_files_is_an_exe_with_its_full_path_or_none() {
        let accepted = |program: &str, arguments: &str| {
            validate_file_program(&Settings {
                file_program: program.into(),
                file_program_arguments: arguments.into(),
                ..Settings::default()
            })
            .is_ok()
        };
        assert!(accepted("", "{file}"));
        assert!(accepted(r"C:\Tools\scan.EXE", "-quick {file}"));
        for program in [
            "scan.exe",
            r"C:\Tools\scan.bat",
            r"C:\Tools\scan.cmd",
            r"C:\Tools",
        ] {
            assert!(!accepted(program, "{file}"), "{program}");
        }
        assert!(!accepted(r"C:\Tools\scan.exe", "a\0b"));
        assert!(!accepted(r"C:\Tools\scan.exe", &"a".repeat(4097)));
    }

    #[test]
    fn a_folder_rule_places_the_downloads_of_its_host_in_any_spelling() {
        let root =
            std::env::temp_dir().join(format!("ssdownload-folder-rule-{}", uuid::Uuid::new_v4()));
        let paths = crate::paths::AppPaths::new(root.clone()).unwrap();
        let engine = crate::engine::Engine::open(paths.clone()).unwrap();
        let destination = root.join("books");
        let mut settings = engine.snapshot().settings;
        settings.folder_rules = vec![FolderRule {
            id: "rule-1".into(),
            host: "Bücher.example.".into(),
            include_subdomains: true,
            destination: destination.clone(),
            enabled: true,
            ..Default::default()
        }];
        engine.update_settings(settings).unwrap();
        for url in [
            "https://xn--bcher-kva.example/a.bin",
            "https://cdn.bücher.example/b.bin",
        ] {
            let request = AddRequest {
                url: url.into(),
                start_at: Some(chrono::Utc::now().timestamp() + 3600),
                ..Default::default()
            };
            engine.add(request).unwrap();
        }
        engine.shutdown();
        let mut store = crate::store::Store::open(&paths.database).unwrap();
        let jobs = store.load_jobs().unwrap();
        drop(store);
        assert_eq!(jobs.len(), 2);
        for job in &jobs {
            assert_eq!(job.path.parent(), Some(destination.as_path()));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    fn settings_with_logins(hosts: &[&str]) -> Settings {
        Settings {
            site_logins: hosts
                .iter()
                .map(|host| crate::model::SiteLogin {
                    host: (*host).into(),
                    username: "user".into(),
                    password: String::new(),
                    allow_http: false,
                })
                .collect(),
            ..Settings::default()
        }
    }

    #[test]
    fn the_takeover_lists_hold_plain_file_types_and_host_names() {
        let accepted = |types: &[&str], hosts: &[&str]| {
            let owned = |list: &[&str]| list.iter().map(|entry| (*entry).to_owned()).collect();
            validate_settings(&Settings {
                download_dir: std::env::temp_dir(),
                takeover_extensions: owned(types),
                takeover_excluded_hosts: owned(hosts),
                ..Settings::default()
            })
            .is_ok()
        };
        assert!(accepted(&["zip", "7z", "torrent"], &[]));
        assert!(accepted(
            &["zip"],
            &["bank.example", "b\u{fc}cher.example", "192.0.2.1", "[::1]"]
        ));
        assert!(!accepted(&[], &[]), "a takeover of nothing is switched off");
        for wrong in ["", ".zip", "tar.gz", "zip zip", "ninechars", "\u{fc}"] {
            assert!(!accepted(&["zip", wrong], &[]), "{wrong:?}");
        }
        for wrong in [
            "",
            "https://bank.example",
            "bank.example/a",
            "*.bank.example",
            "a b",
        ] {
            assert!(!accepted(&["zip"], &[wrong]), "{wrong:?}");
        }
        assert!(!accepted(&["zip"], &["bank.example"; 257]));
    }

    #[test]
    fn one_server_cannot_have_two_site_logins_in_different_spellings() {
        for spellings in [
            ["bücher.example", "xn--bcher-kva.example"],
            ["BÜCHER.example", "xn--bcher-kva.example"],
            ["files.example.com", "Files.Example.COM."],
        ] {
            let settings = settings_with_logins(&spellings);
            assert!(
                validate_transfer_options(&settings).is_err(),
                "{spellings:?}"
            );
        }
        let distinct = settings_with_logins(&["bücher.example", "files.example.com."]);
        assert!(validate_transfer_options(&distinct).is_ok());
    }
}
