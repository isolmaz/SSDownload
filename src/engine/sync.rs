//! Periodic file synchronization and final file verification.

use super::*;

pub(crate) fn verify_file_result(path: &Path, checksum: Option<&str>) -> Result<u64> {
    let metadata = fs::metadata(path).context(crate::i18n::ui(
        "Aktarım dosyası okunamadı",
        "The transfer file could not be read",
    ))?;
    if !metadata.is_file() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Aktarım sonucu normal bir dosya değil",
                "The transfer result is not a regular file"
            )
        );
    }
    let bytes = metadata.len();
    if let Some(expected) = checksum {
        let expected = checksum_hex(expected)?;
        let actual = digest_file(path)?;
        if !actual.eq_ignore_ascii_case(expected) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarımı SHA-256 doğrulaması başarısız",
                    "Browser transfer SHA-256 verification failed"
                )
            );
        }
    }
    Ok(bytes)
}

pub(super) fn digest_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| {
        crate::i18n::ui_format!(
            "Dosya okunamadı: {0}",
            "The file could not be read: {0}",
            path.display()
        )
    })?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(hex::encode(digest.finalize()))
}

pub(super) fn same_sync_source(a: &SyncPolicy, b: &SyncPolicy) -> bool {
    a.id == b.id && a.url == b.url && a.destination == b.destination
}

#[derive(Default)]
pub(super) struct SyncHeaders {
    pub(super) etag: Option<String>,
    pub(super) last_modified: Option<String>,
}

/// The name of the partial file of a run: this, 32 hexadecimal digits and `.tmp`.
const PARTIAL_PREFIX: &str = ".ssdownload-sync-";
/// A partial file this old belongs to no run: the app ended during the one that wrote it.
const PARTIAL_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// Removes the partial files that runs which were killed left in `folder`.
fn remove_abandoned_partials(folder: &Path) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_partial = name
            .to_str()
            .and_then(|name| name.strip_prefix(PARTIAL_PREFIX)?.strip_suffix(".tmp"))
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let abandoned = || {
            let written = entry.metadata().ok()?.modified().ok()?;
            Some(written.elapsed().ok()? >= PARTIAL_LIFETIME)
        };
        if is_partial && abandoned() == Some(true) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub(super) struct TemporarySyncFile(pub(super) Option<PathBuf>);
impl TemporarySyncFile {
    pub(super) fn path(&self) -> &Path {
        self.0.as_deref().expect("temporary synchronization path")
    }
    pub(super) fn published(&mut self) {
        self.0 = None;
    }
}
impl Drop for TemporarySyncFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

pub(super) fn synchronized_version_path(destination: &Path, sha256: &str) -> Result<PathBuf> {
    let stem = destination
        .file_stem()
        .and_then(|value| value.to_str())
        .context(crate::i18n::ui(
            "Senkronizasyon hedef dosya adı geçersiz",
            "The synchronization target file name is invalid",
        ))?;
    let ending = match destination.extension().and_then(|value| value.to_str()) {
        Some(extension) => format!(".{sha256}.{extension}"),
        None => format!(".{sha256}"),
    };
    // Windows allows a file name 255 units; the digest and the extension tell versions apart.
    let stem = cut_to_units(stem, 255usize.saturating_sub(utf16_len(&ending)));
    Ok(destination.with_file_name(format!("{stem}{ending}")))
}

#[derive(PartialEq, Eq)]
enum Publication {
    Published,
    AlreadyPresent,
}

fn publish_if_absent(temporary: &mut TemporarySyncFile, target: &Path) -> Result<Publication> {
    let _lock = crate::output::OutputLock::acquire(target)?;
    match move_file(temporary.path(), target, false) {
        Ok(()) => {
            temporary.published();
            Ok(Publication::Published)
        }
        Err(_) if target.exists() => Ok(Publication::AlreadyPresent),
        Err(error) => Err(error).context(crate::i18n::ui(
            "Senkronizasyon sürümü güvenle yayımlanamadı",
            "The synchronization version could not be published safely",
        )),
    }
}

/// The protocols that a redirect of `source` may lead to: never ftp(s), which libcurl's default
/// would also follow, and from HTTPS only HTTPS.
pub(super) fn redirect_protocols(source: &Url) -> std::os::raw::c_long {
    let protocols = if source.scheme() == "https" {
        curl_sys::CURLPROTO_HTTPS
    } else {
        curl_sys::CURLPROTO_HTTP | curl_sys::CURLPROTO_HTTPS
    };
    protocols as std::os::raw::c_long
}

/// The address that the header `line` of an answer from `current` leads to.
pub(super) fn redirect_target(current: &Url, line: &[u8]) -> Option<Url> {
    let line = transfer::header_text(line);
    let (name, value) = line.split_once(':')?;
    if !name.eq_ignore_ascii_case("location") {
        return None;
    }
    current.join(value.trim()).ok()
}

pub(super) fn perform_synchronization(
    policy: &SyncPolicy,
    network: &NetworkGovernor,
    control: &TransferControl,
) -> Result<SyncOutcome> {
    crate::validation::validate_url(&policy.url, true)?;
    let destination = &policy.destination;
    let parent = destination.parent().context(crate::i18n::ui(
        "Senkronizasyon hedef klasörü eksik",
        "The synchronization target folder is missing",
    ))?;
    fs::create_dir_all(parent)?;
    if destination.exists() && destination.is_dir() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Senkronizasyon hedefi bir dosya olmalıdır",
                "The synchronization target must be a file"
            )
        );
    }
    remove_abandoned_partials(parent);
    let temp_path = parent.join(format!("{PARTIAL_PREFIX}{}.tmp", Uuid::new_v4().simple()));
    let mut temporary = TemporarySyncFile(Some(temp_path));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary.path())
        .context(crate::i18n::ui(
            "Senkronizasyon geçici dosyası oluşturulamadı",
            "The synchronization temporary file could not be created",
        ))?;
    let mut easy = network.wildcard_easy(&policy.url, control)?;
    easy.url(&policy.url)?;
    easy.progress(true)?;
    easy.follow_location(true)?;
    easy.max_redirections(10)?;
    let source = Url::parse(&policy.url)?;
    // CURLOPT_REDIR_PROTOCOLS is not wrapped by the curl crate.
    if unsafe {
        curl_sys::curl_easy_setopt(
            easy.raw(),
            curl_sys::CURLOPT_REDIR_PROTOCOLS,
            redirect_protocols(&source),
        )
    } != curl_sys::CURLE_OK
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "libcurl yönlendirme protokolleri kısıtlanamadı",
                "The libcurl redirect protocols could not be restricted"
            )
        );
    }
    easy.fail_on_error(false)?;
    easy.connect_timeout(Duration::from_secs(30))?;
    easy.low_speed_limit(1)?;
    easy.low_speed_time(Duration::from_secs(60))?;
    easy.ssl_verify_peer(true)?;
    easy.ssl_verify_host(true)?;
    easy.useragent(concat!(
        "SSDownload/",
        env!("CARGO_PKG_VERSION"),
        " synchronization"
    ))?;
    // A missing destination needs the whole body again, whatever the validators say.
    let destination_present = destination.exists();
    let mut conditional = List::new();
    if destination_present {
        if let Some(etag) = policy.etag.as_deref() {
            conditional.append(&format!("If-None-Match: {etag}"))?;
        }
        if let Some(last_modified) = policy.last_modified.as_deref() {
            conditional.append(&format!("If-Modified-Since: {last_modified}"))?;
        }
    }
    easy.http_headers(conditional)?;

    let headers = RefCell::new(SyncHeaders::default());
    let current = RefCell::new(source);
    let downgraded = std::cell::Cell::new(false);
    let mut digest = Sha256::new();
    let mut written = 0u64;
    let mut write_error = None;
    let perform = {
        let mut transfer = easy.transfer();
        transfer.header_function(|line| {
            if line.starts_with(b"HTTP/") {
                *headers.borrow_mut() = SyncHeaders::default();
                return true;
            }
            let mut current = current.borrow_mut();
            if let Some(next) = redirect_target(&current, line) {
                if current.scheme() == "https" && next.scheme() != "https" {
                    downgraded.set(true);
                    return false;
                }
                *current = next;
            }
            if let Ok(line) = std::str::from_utf8(line) {
                if let Some((name, value)) = line.split_once(':') {
                    let value = value.trim().to_owned();
                    let mut headers = headers.borrow_mut();
                    if name.eq_ignore_ascii_case("etag") {
                        headers.etag = Some(value);
                    } else if name.eq_ignore_ascii_case("last-modified") {
                        headers.last_modified = Some(value);
                    }
                }
            }
            true
        })?;
        transfer.write_function(|chunk| {
            if let Err(error) = file.write_all(chunk) {
                write_error = Some(error);
                return Ok(0);
            }
            digest.update(chunk);
            written = written.saturating_add(chunk.len() as u64);
            Ok(chunk.len())
        })?;
        transfer.progress_function(|_, _, _, _| !control.stop_requested())?;
        transfer.perform()
    };
    if downgraded.get() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Senkronizasyon kaynağı HTTPS bağlantısını şifresiz bir adrese yönlendirdi; reddedildi",
                "The synchronization source redirected an HTTPS connection to an insecure address; refused"
            )
        );
    }
    if let Some(error) = write_error {
        return Err(error).context(crate::i18n::ui(
            "Senkronizasyon verisi diske yazılamadı",
            "The synchronization data could not be written to disk",
        ));
    }
    if let Err(error) = perform {
        if let Some(network_error) = easy.network_error() {
            bail!(
                "{}: {network_error}",
                crate::i18n::ui(
                    "Senkronizasyon ağ bağlantısı açılamadı",
                    "Could not open the synchronization network connection"
                )
            );
        }
        return Err(error).context(crate::i18n::ui(
            "Senkronizasyon aktarımı tamamlanamadı",
            "The synchronization transfer could not be completed",
        ));
    }
    file.flush()?;
    file.sync_all()?;
    drop(file);
    let status = easy.response_code()?;
    let headers = headers.into_inner();
    if status == 304 {
        return Ok(SyncOutcome {
            etag: headers.etag,
            last_modified: headers.last_modified,
            content_sha256: policy.content_sha256.clone(),
            changed: false,
            file: None,
            warning: None,
        });
    }
    if matches!(status, 404 | 410) {
        bail!(
            "{}",
            crate::i18n::ui_format!(
                "Senkronizasyon kaynağı silinmiş (HTTP {status}); önceki çıktı korundu",
                "The synchronization source is gone (HTTP {status}); the previous output was kept",
                status = status
            )
        );
    }
    if !(200..300).contains(&status) {
        bail!(
            "{}",
            crate::i18n::ui_format!(
                "Senkronizasyon sunucusu HTTP {status} döndürdü; önceki çıktı korundu",
                "The synchronization server returned HTTP {status}; the previous output was kept",
                status = status
            )
        );
    }
    if fs::metadata(temporary.path())?.len() != written {
        bail!(
            "{}",
            crate::i18n::ui(
                "Senkronizasyon geçici dosya boyutu doğrulanamadı",
                "The synchronization temporary file size could not be verified"
            )
        );
    }
    let sha256 = hex::encode(digest.finalize());
    if written == 0 && fs::metadata(destination).is_ok_and(|metadata| metadata.len() > 0) {
        bail!(
            "{}",
            crate::i18n::ui(
                "Senkronizasyon sunucusu boş içerik döndürdü; önceki çıktı korundu",
                "The synchronization server returned an empty body; the previous output was kept"
            )
        );
    }
    let changed = !destination_present || policy.content_sha256.as_deref() != Some(sha256.as_str());
    if !changed {
        return Ok(SyncOutcome {
            etag: headers.etag,
            last_modified: headers.last_modified,
            content_sha256: Some(sha256),
            changed: false,
            file: None,
            warning: None,
        });
    }

    // The mark moves with the file, so the file never stands at its place without it.
    let warning = finalize_file(temporary.path(), &policy.url, crate::logging::record);
    let mut file = Some(destination.clone());
    if policy.overwrite {
        let _lock = crate::output::OutputLock::acquire(destination)?;
        move_file(temporary.path(), destination, true).context(crate::i18n::ui(
            "Senkronizasyon dosyası atomik yayımlanamadı",
            "The synchronization file could not be published atomically",
        ))?;
        temporary.published();
    } else if publish_if_absent(&mut temporary, destination)? == Publication::AlreadyPresent {
        let version = synchronized_version_path(destination, &sha256)?;
        let present = publish_if_absent(&mut temporary, &version)? == Publication::AlreadyPresent;
        if present && (!version.is_file() || digest_file(&version)? != sha256) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Deterministik senkronizasyon sürüm hedefi başka içerik taşıyor; dosyalar korundu",
                    "The deterministic synchronization version target carries different content; files were kept"
                )
            );
        }
        file = (!present).then_some(version);
    }
    Ok(SyncOutcome {
        etag: headers.etag,
        last_modified: headers.last_modified,
        content_sha256: Some(sha256),
        changed: true,
        file,
        warning,
    })
}
