//! Startup update check against the GitHub Releases feed.
//!
//! Feed contract (`<release-base>/version.json`):
//! `{"version":"1.4.1","url":"<Setup.exe URL>","sha256":"<hex>"}`
//! The feed also carries a `notes` text for older clients; this client ignores it, and the
//! update offer links to the release page instead.
//! The base URL is overridable for staging tests through `SSDOWNLOAD_UPDATE_FEED`.
//!
//! NO-DELETE POLICY: this module never deletes a file. Every artifact that a
//! normal flow would clean up (failed/partial downloads, the Setup after a
//! successful install, superseded artifacts) is MOVED into a timestamped
//! quarantine folder `<data-dir>\update-quarantine\YYYYMMDD-HHMMSS\` and the
//! folder path is surfaced to the user. The NSIS `/S` install overwriting
//! binaries in place is an overwrite, not a deletion, and is allowed.

use crate::{model::Settings, network::NetworkGovernor, paths::AppPaths, tools::USER_AGENT};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    process::Child,
    sync::{Mutex, MutexGuard},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_SHARING_VIOLATION, FILETIME, HANDLE, WAIT_TIMEOUT},
    System::{
        SystemInformation::GetSystemTimeAsFileTime,
        Threading::{
            GetCurrentProcess, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE,
        },
    },
    UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN},
};

/// Release feed base for the published product: the assets of the newest
/// GitHub release of the project repository. Installed copies keep reading the base they
/// were built with: moving it strands them unless the old base keeps serving a public,
/// signed feed that points to a build with the new base.
const DEFAULT_FEED_BASE: &str = "https://github.com/isolmaz/SSDownload/releases/latest/download";
/// HTTP(S) response byte ceiling for the version feed document.
const FEED_LIMIT: usize = 64 * 1024;
/// Setup download ceiling. A complete product Setup is far below this; the cap
/// prevents a runaway response from filling the disk.
const SETUP_LIMIT: u64 = 1024 * 1024 * 1024;
/// Smallest plausible product Setup; a truncated or substituted response fails
/// this before the installer is launched.
const MIN_SETUP_BYTES: u64 = 128 * 1024;
/// Version feed document name, relative to the feed base.
const FEED_FILE: &str = "version.json";
/// Ed25519 public keys (raw 32 bytes, base64) for `version.json.sig`; a signature of either one
/// counts. `scripts/prepare-release.ps1` signs the feed document with the first one's private key,
/// the only one that versions up to 1.12.1 know. The second one is the backup for its loss. No
/// private key enters the repository.
const FEED_PUBLIC_KEYS: [&str; 2] = [
    "WmDz4IJ2QgikLIsKy6TXelUYYpne70FkIBOrNKnIYJQ=",
    "5vId6wGwEfJS8P8Yy3BwCbzWCYbq63S+IigElno57rQ=",
];
/// Signature document ceiling (base64 of a 64-byte signature).
const SIGNATURE_LIMIT: usize = 4096;

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateManifest {
    pub version: String,
    pub url: String,
    pub sha256: String,
}

/// Live state of the running update attempt. The attempt runs on its own
/// thread without a window, so the main window polls this instead of receiving
/// notifications from a hierarchy that does not exist here.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateProgress {
    pub version: String,
    /// Turkish phase text ("Güncelleme indiriliyor", ...).
    pub message: String,
    pub downloaded: u64,
    pub total: Option<u64>,
}

impl UpdateProgress {
    /// Whole-percent progress when the response carried its length.
    pub fn percent(&self) -> Option<u32> {
        let total = self.total.filter(|value| *value > 0)?;
        Some(((self.downloaded.min(total) * 100) / total) as u32)
    }
}

/// A downloaded and verified Setup in `update-staging`, with the signed values it was verified
/// against. The file can wait there for days, so it is verified again before it is used.
#[derive(Debug, Clone)]
pub(crate) struct StagedUpdate {
    pub(crate) manifest: UpdateManifest,
    pub(crate) setup: PathBuf,
}

/// Where the update of this process stands.
///
/// | From | Event | To |
/// |---|---|---|
/// | `Idle` | the user picks Install | `Working` |
/// | `Working` | the Setup is verified | `Waiting` |
/// | `Working` | an error, the dry run | `Idle` |
/// | `Waiting` | Restart now | `Restarting` |
/// | `Restarting` | the Setup is verified again and the helper starts | `Started`, the app quits |
/// | `Restarting` | the Setup or the helper fails | `Idle` |
/// | `Waiting`, `Restarting` | the user exits the app | `Leaving` |
/// | `Leaving` | the app is down, the Setup is verified again and the helper starts | `Started` |
/// | `Restarting`, `Leaving`, `Started` | an exit that must not install (`withdraw`) | `Waiting` |
///
/// Whatever ends the process in another stage installs nothing, a crash included: the helper
/// starts only on the way to `Started`. A Setup left behind is moved away by the next start,
/// and the next automatic check offers the update again.
#[derive(Default)]
enum Stage {
    #[default]
    Idle,
    /// The Setup is being downloaded or verified.
    Working(UpdateProgress),
    /// The verified Setup waits for the user to restart or exit the app.
    Waiting(StagedUpdate),
    /// The user picked Restart now.
    Restarting(StagedUpdate),
    /// The user exits the app, whose window is hidden or not.
    Leaving(StagedUpdate, bool),
    /// The helper waits for this process to end.
    Started(StagedUpdate, Child),
}

#[derive(Default)]
struct Slot {
    stage: Stage,
    /// The process ends in a way that must not install anything any more.
    withdrawn: bool,
}

/// The update of one running app: one attempt at a time, from its download to the install helper.
#[derive(Default)]
pub(crate) struct UpdateState {
    slot: Mutex<Slot>,
    /// Held while the helper is started, so the process does not end between the start and the
    /// check that the helper is still wanted.
    starting: Mutex<()>,
}

/// What the update window and the status line show.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum UpdateView {
    /// The Setup is downloaded or verified.
    Download(UpdateProgress),
    /// The verified Setup of this version waits for the user.
    Ready(String),
    /// The app is about to close for the installation.
    Restart(UpdateProgress),
}

impl UpdateState {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// `None` while there is no update to show, or while the app exits with one.
    pub(crate) fn view(&self) -> Option<UpdateView> {
        let phase = |staged: &StagedUpdate, message: &str| {
            Some(UpdateView::Restart(UpdateProgress {
                version: staged.manifest.version.clone(),
                message: message.into(),
                downloaded: 0,
                total: None,
            }))
        };
        match &self.slot().stage {
            Stage::Idle | Stage::Leaving(..) => None,
            Stage::Working(progress) => Some(UpdateView::Download(progress.clone())),
            Stage::Waiting(staged) => Some(UpdateView::Ready(staged.manifest.version.clone())),
            Stage::Restarting(staged) => phase(
                staged,
                crate::i18n::ui("Güncelleme doğrulanıyor", "Verifying the update"),
            ),
            Stage::Started(staged, _) => phase(
                staged,
                crate::i18n::ui("Kurulum başlatılıyor", "Starting the installation"),
            ),
        }
    }

    /// The version whose verified Setup is there, until the process ends.
    fn waiting(&self) -> Option<String> {
        match &self.slot().stage {
            Stage::Waiting(staged)
            | Stage::Restarting(staged)
            | Stage::Leaving(staged, _)
            | Stage::Started(staged, _) => Some(staged.manifest.version.clone()),
            Stage::Idle | Stage::Working(_) => None,
        }
    }

    pub(crate) fn work(&self, progress: UpdateProgress) {
        self.slot().stage = Stage::Working(progress);
    }

    /// Ends the download: the Setup it verified waits, or there is none.
    pub(crate) fn end_work(&self, staged: Option<StagedUpdate>) {
        self.slot().stage = staged.map_or(Stage::Idle, Stage::Waiting);
    }

    /// Takes the waiting Setup for a restart, unless nothing waits or this process may not install
    /// any more.
    fn begin_restart(&self) -> Option<StagedUpdate> {
        let mut slot = self.slot();
        let Stage::Waiting(staged) = &slot.stage else {
            return None;
        };
        if slot.withdrawn {
            return None;
        }
        let staged = staged.clone();
        slot.stage = Stage::Restarting(staged.clone());
        Some(staged)
    }

    /// The restart did not happen: its Setup is gone, or `keep` lets it wait again. An exit that
    /// has taken the Setup over meanwhile keeps it.
    fn end_restart(&self, keep: bool) {
        let mut slot = self.slot();
        if let Stage::Restarting(staged) = &slot.stage {
            slot.stage = if keep {
                Stage::Waiting(staged.clone())
            } else {
                Stage::Idle
            };
        }
    }

    /// The user exits the app, whose window is `hidden` or not: a waiting Setup is installed once
    /// the app is down (`install_on_exit`).
    pub(crate) fn user_exits(&self, hidden: bool) {
        let mut slot = self.slot();
        if slot.withdrawn {
            return;
        }
        if let Stage::Waiting(staged) | Stage::Restarting(staged) = &slot.stage {
            slot.stage = Stage::Leaving(staged.clone(), hidden);
        }
    }

    /// The process ends in a way that must not install: Windows ends the session, or another
    /// program (a Setup, winget, an uninstall) asks the app to quit. A helper that has started
    /// already only waits for this process, so ending it leaves nothing half done.
    pub(crate) fn withdraw(&self) {
        let mut slot = self.slot();
        slot.withdrawn = true;
        slot.stage = match std::mem::take(&mut slot.stage) {
            Stage::Started(staged, mut helper) => {
                end_helper(&mut helper);
                Stage::Waiting(staged)
            }
            Stage::Restarting(staged) | Stage::Leaving(staged, _) => Stage::Waiting(staged),
            stage => stage,
        };
    }

    /// The Setup the user's exit installs and whether the window was hidden then, once the app is
    /// down. Any other exit gets `None`, and no restart starts a helper after that.
    fn leaving(&self) -> Option<(StagedUpdate, bool)> {
        let _starting = self
            .starting
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.end_restart(true);
        match &self.slot().stage {
            Stage::Leaving(staged, hidden) => Some((staged.clone(), *hidden)),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn installs_on_exit(&self) -> bool {
        self.leaving().is_some()
    }

    /// Starts the helper with `launch` when the stage is still the one `wanted` names. False when
    /// it is not: another exit has begun meanwhile, and no helper is left running.
    fn start_helper(
        &self,
        wanted: fn(&Stage) -> bool,
        launch: impl FnOnce() -> Result<Child>,
    ) -> Result<bool> {
        let _starting = self
            .starting
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // `withdraw` leaves neither of the stages that start a helper, and none comes back.
        if !wanted(&self.slot().stage) {
            return Ok(false);
        }
        let mut helper = launch()?;
        let mut slot = self.slot();
        if !wanted(&slot.stage) {
            end_helper(&mut helper);
            return Ok(false);
        }
        slot.stage = match std::mem::take(&mut slot.stage) {
            Stage::Restarting(staged) | Stage::Leaving(staged, _) => Stage::Started(staged, helper),
            stage => stage,
        };
        Ok(true)
    }
}

fn end_helper(helper: &mut Child) {
    if let Err(error) = helper.kill() {
        crate::logging::record(
            crate::logging::Event::warn("update.helper_withdrawn")
                .detail(format!("The install helper could not be ended: {error}")),
        );
    }
}

/// Result of a completed update flow, rendered into dialogs or tray messages.
#[derive(Debug, Default)]
pub(crate) struct UpdateOutcome {
    pub(crate) success: bool,
    /// User-facing text in the interface language. Includes the quarantine path when applicable.
    pub(crate) message: String,
    pub(crate) quarantine: Option<PathBuf>,
    /// The verified Setup that waits for the restart. `None` after an error, in dry-run mode and
    /// for a portable copy, which is pointed to the release page.
    pub(crate) staged: Option<StagedUpdate>,
}

impl UpdateOutcome {
    /// The text of the result dialog: the message, followed by the quarantine folder unless the
    /// message already names it.
    pub(crate) fn dialog_text(&self) -> String {
        let mut text = self.message.clone();
        if let Some(folder) = &self.quarantine {
            let folder = folder.display().to_string();
            if !text.contains(&folder) {
                text.push_str(&format!(
                    "\n\n{}: {folder}",
                    crate::i18n::ui("Karantina klasörü", "Quarantine folder")
                ));
            }
        }
        text
    }
}

/// Release-version comparison for the update feed. Both sides must be a stable
/// `major.minor.patch` release: a prerelease or build suffix, a missing component or a
/// non-numeric part is not a release this product ships, so it never counts as newer and
/// the feed cannot offer one. Returns true only when `candidate` is strictly newer.
pub fn is_newer(current: &str, candidate: &str) -> bool {
    let (Some(current), Some(candidate)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    candidate > current
}

fn parse_semver(value: &str) -> Option<(u64, u64, u64)> {
    // The version names the staged file and the skipped-version preference verbatim.
    if value.trim() != value {
        return None;
    }
    let mut parts = value.split('.');
    let major = numeric_component(parts.next()?)?;
    let minor = numeric_component(parts.next()?)?;
    let patch = numeric_component(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn numeric_component(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// Feed base resolution: `SSDOWNLOAD_UPDATE_FEED` overrides the default
/// (staging hook, mirrors the `SSDOWNLOAD_NATIVE_CASE` pattern). A bare
/// `version.json` URL is also accepted.
pub fn feed_url() -> String {
    let base = std::env::var("SSDOWNLOAD_UPDATE_FEED")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_FEED_BASE.to_string());
    with_feed_file(base.trim_end_matches('/'))
}

/// Names the feed document once under `base`, which must not end in a slash.
fn with_feed_file(base: &str) -> String {
    if base.ends_with(FEED_FILE) {
        base.to_string()
    } else {
        format!("{base}/{FEED_FILE}")
    }
}

/// Fetches one feed document with the governed transfer stack.
///
/// `staging` selects the unsigned local test transport: the document is then read from
/// the loopback origin itself and never through a redirect, so nothing outside this
/// machine can answer for a staging feed. The signed production feed keeps its redirect
/// chain (the release host redirects to its asset store) and stays on HTTPS.
fn fetch_document(
    network: &NetworkGovernor,
    url: &str,
    limit: usize,
    staging: bool,
) -> Result<Vec<u8>> {
    let mut easy = network.wildcard_easy(url, &Default::default())?;
    restrict_transport(&mut easy, staging)?;
    easy.url(url)?;
    easy.useragent(USER_AGENT)?;
    if staging {
        easy.follow_location(false)?;
    } else {
        easy.follow_location(true)?;
        easy.max_redirections(10)?;
    }
    easy.fail_on_error(false)?;
    easy.connect_timeout(Duration::from_secs(15))?;
    easy.timeout(Duration::from_secs(30))?;
    easy.ssl_verify_peer(true)?;
    easy.ssl_verify_host(true)?;
    let mut data = Vec::new();
    let mut too_large = false;
    let performed = {
        let mut transfer = easy.transfer();
        transfer.write_function(|chunk| {
            if data.len().saturating_add(chunk.len()) > limit {
                too_large = true;
                return Ok(0);
            }
            data.extend_from_slice(chunk);
            Ok(chunk.len())
        })?;
        transfer.perform()
    };
    // The refused write makes the transfer itself fail, so the size verdict has to come
    // first or an oversized document is reported as an unreachable feed.
    if too_large {
        crate::bail_code!(crate::error_codes::UPD_001);
    }
    performed.map_err(|error| {
        anyhow!(
            "{}",
            crate::i18n::ui_format!(
                "Güncelleme akışına erişilemedi: {error}",
                "The update feed could not be reached: {error}",
                error = crate::transfer::shown_error(&anyhow::Error::new(error))
            )
        )
    })?;
    let status = easy.response_code()?;
    if status == 404 {
        crate::bail_code!(crate::error_codes::UPD_001);
    }
    if !(200..300).contains(&status) {
        crate::bail_code!(
            crate::error_codes::UPD_001,
            "{}",
            crate::i18n::ui_format!(
                "Güncelleme akışı HTTP {status} döndürdü",
                "The update feed returned HTTP {status}",
                status = status
            )
        );
    }
    Ok(data)
}

/// The staging override, when it names a loopback HTTP base.
///
/// Staging exists so isolated tests need no signing key, which means an unsigned document
/// is trusted there: the base is therefore required to address this machine. A lookalike
/// host (`127.0.0.1.example.com`, `localhost.example.com`) or a URL carrying credentials
/// is not loopback and keeps the signed production path.
fn staging_base() -> Option<url::Url> {
    // Release builds never waive the signature: the unsigned loopback feed exists for
    // isolated tests of debug builds only.
    if !cfg!(debug_assertions) {
        return None;
    }
    let value = std::env::var("SSDOWNLOAD_UPDATE_FEED").ok()?;
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let url = url::Url::parse(value).ok()?;
    is_loopback_http_url(&url).then_some(url)
}

/// True while `SSDOWNLOAD_UPDATE_FEED` points at a loopback staging server; the
/// signature requirement is waived there so isolated tests need no key.
fn staging_feed() -> bool {
    staging_base().is_some()
}

/// The staging feed document as it is actually fetched: the override re-serialized from its
/// own parse, so the waiver decision and the request cannot disagree about the host. A raw
/// spelling that the two parsers read differently must not be fetched: `url` reads a
/// backslash inside the authority as a path separator, libcurl as userinfo, so the raw form
/// could be accepted as loopback and still be answered by another host.
fn staging_feed_url() -> Option<String> {
    let base = staging_base()?;
    Some(with_feed_file(base.as_str().trim_end_matches('/')))
}

/// True for `http://` URLs that address this machine, carrying no credentials.
/// `localhost` is accepted because Windows resolves it internally to the loopback address.
fn is_loopback_http_url(url: &url::Url) -> bool {
    if url.scheme() != "http" || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Restricts the handle to the transport the current feed mode may use.
///
/// The signed production feed is HTTPS only, including every redirect, so a signed
/// document can never be fetched over plaintext; an HTTP(S) proxy from the environment
/// stays usable there, as a corporate network expects, because the signature is the
/// integrity contract. An unsigned staging feed is the exact opposite: loopback HTTP
/// only, it does not follow redirects at all, and it never uses a proxy. A proxy named
/// in the environment would otherwise answer a `http://127.0.0.1...` request itself
/// (libcurl sends it the absolute URL), so an origin outside this machine could speak
/// for an unsigned feed.
fn restrict_transport(easy: &mut crate::network::GovernedEasy, staging: bool) -> Result<()> {
    let protocol = if staging {
        curl_sys::CURLPROTO_HTTP
    } else {
        curl_sys::CURLPROTO_HTTPS
    } as std::os::raw::c_long;
    for option in [
        curl_sys::CURLOPT_PROTOCOLS,
        curl_sys::CURLOPT_REDIR_PROTOCOLS,
    ] {
        let code = unsafe { curl_sys::curl_easy_setopt(easy.raw(), option, protocol) };
        if code != curl_sys::CURLE_OK {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Güncelleme aktarım protokol sınırı uygulanamadı",
                    "The update transfer protocol limit could not be applied",
                )
            );
        }
    }
    if staging {
        // An explicit empty proxy already means "no proxy"; the bypass list covers a
        // proxy libcurl could still select from the environment.
        easy.proxy("")?;
        easy.noproxy("*")?;
    }
    Ok(())
}

/// Verifies `document` against a base64 Ed25519 signature from the release feed.
fn verify_feed_signature(document: &[u8], signature: &[u8]) -> Result<()> {
    let encoded = std::str::from_utf8(signature).context(crate::i18n::ui(
        "İmza belgesi UTF-8 değil",
        "The signature document is not UTF-8",
    ))?;
    let raw = STANDARD.decode(encoded.trim()).context(crate::i18n::ui(
        "İmza belgesi base64 değil",
        "The signature document is not base64",
    ))?;
    let signature = ed25519_dalek::Signature::from_slice(&raw).context(crate::i18n::ui(
        "İmza 64 baytlık bir Ed25519 imzası değil",
        "The signature is not a 64-byte Ed25519 signature",
    ))?;
    for key in FEED_PUBLIC_KEYS {
        let key = STANDARD.decode(key).context(crate::i18n::ui(
            "Gömülü açık anahtar geçersiz",
            "The embedded public key is invalid",
        ))?;
        let key: [u8; 32] = key.try_into().map_err(|_| {
            anyhow!(
                "{}",
                crate::i18n::ui(
                    "Gömülü açık anahtar 32 bayt değil",
                    "The embedded public key is not 32 bytes"
                )
            )
        })?;
        let verifying = ed25519_dalek::VerifyingKey::from_bytes(&key).context(crate::i18n::ui(
            "Gömülü açık anahtar bir Ed25519 anahtarı değil",
            "The embedded public key is not an Ed25519 key",
        ))?;
        if verifying.verify_strict(document, &signature).is_ok() {
            return Ok(());
        }
    }
    Err(crate::error_codes::coded(
        crate::error_codes::UPD_002,
        crate::i18n::ui(
            "Güncelleme akışının imzası doğrulanamadı; güncelleme reddedildi",
            "The update feed signature could not be verified; the update was rejected",
        ),
    ))
}

fn fetch_feed(network: &NetworkGovernor) -> Result<UpdateManifest> {
    // The waiver decision and the request come from one parse: in staging mode the fetched
    // URL is the re-serialized form, so a raw spelling that the URL parser and libcurl read
    // differently cannot be validated as loopback and answered from somewhere else.
    let staging_url = staging_feed_url();
    let staging = staging_url.is_some();
    let url = staging_url.unwrap_or_else(feed_url);
    let data = fetch_document(network, &url, FEED_LIMIT, staging)?;
    if !staging {
        // Production feeds are signed and stay on HTTPS; staging is loopback and unsigned.
        let signature = fetch_document(network, &format!("{url}.sig"), SIGNATURE_LIMIT, false)?;
        verify_feed_signature(&data, &signature)?;
    }
    let mut manifest: UpdateManifest = serde_json::from_slice(&data).context(crate::i18n::ui(
        "Güncelleme akışı geçersiz JSON içeriyor",
        "The update feed does not contain valid JSON",
    ))?;
    if parse_semver(&manifest.version).is_none() {
        crate::bail_code!(crate::error_codes::UPD_001);
    }
    let Some(setup_url) = downloadable_url(&manifest.url, staging) else {
        crate::bail_code!(crate::error_codes::UPD_001);
    };
    manifest.url = setup_url;
    if manifest.sha256.len() != 64 || !manifest.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        crate::bail_code!(crate::error_codes::UPD_001);
    }
    Ok(manifest)
}

/// The URL libcurl must fetch for the Setup, re-serialized from its own parse so the URL
/// that was validated is exactly the URL that is fetched. `None` when the feed's URL is not
/// acceptable for the current feed mode: the production feed carries signed https:// URLs
/// only and they may redirect, because the signed document is the integrity contract, while
/// a staging feed is unsigned, so its Setup must be a loopback http:// URL - any local
/// address and port, never a remote origin.
fn downloadable_url(value: &str, staging: bool) -> Option<String> {
    let url = url::Url::parse(value).ok()?;
    let accepted = if staging {
        is_loopback_http_url(&url)
    } else {
        url.scheme() == "https" && url.host().is_some()
    };
    if accepted {
        Some(url.to_string())
    } else {
        None
    }
}

/// Creates `<data-dir>\update-quarantine\<YYYYMMDD-HHMMSS>` and returns it.
/// Every superseded or rejected artifact moves here; nothing is ever deleted.
pub(crate) fn create_quarantine_folder(paths: &AppPaths) -> Result<PathBuf> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let dir = paths
        .base_dir
        .join("update-quarantine")
        .join(stamp.to_string());
    fs::create_dir_all(&dir).with_context(|| {
        crate::i18n::ui_format!(
            "Karantina klasörü oluşturulamadı: {0}",
            "The quarantine folder could not be created: {0}",
            dir.display()
        )
    })?;
    Ok(dir)
}

/// NO-DELETE move: relocates `file` into a timestamped quarantine folder and
/// returns the folder. A cross-volume move falls back to copy. The original is
/// consumed by the move; nothing is ever deleted.
pub(crate) fn quarantine_file(paths: &AppPaths, file: &Path) -> Result<PathBuf> {
    let dir = create_quarantine_folder(paths)?;
    move_into_quarantine(&dir, file)?;
    Ok(dir)
}

/// Moves one artifact into an existing quarantine folder.
fn move_into_quarantine(folder: &Path, file: &Path) -> Result<()> {
    let destination = folder.join(file.file_name().ok_or_else(|| {
        anyhow!(
            "{}",
            crate::i18n::ui("Geçersiz dosya adı", "Invalid file name")
        )
    })?);
    if fs::rename(file, &destination).is_err() {
        fs::copy(file, &destination).with_context(|| {
            crate::i18n::ui_format!(
                "Karantinaya kopyalama başarısız: {0}",
                "Copying to quarantine failed: {0}",
                file.display()
            )
        })?;
        retire_copied_original(file);
    }
    Ok(())
}

/// The rename into quarantine failed and the copy succeeded: the original is renamed to
/// `<name>.moved` (never deleted) so the startup reconciliation, which only picks staged
/// `SSDownload-*-Setup.exe` files, does not copy it again at every start. When the original is
/// still locked the rename fails too and the next start retries, which is the intent.
fn retire_copied_original(file: &Path) {
    let mut retired = file.as_os_str().to_owned();
    retired.push(".moved");
    let _ = fs::rename(file, PathBuf::from(retired));
}

fn staged_setup_path(paths: &AppPaths, version: &str) -> PathBuf {
    paths
        .base_dir
        .join("update-staging")
        .join(format!("SSDownload-{version}-Setup.exe"))
}

/// The staged Setups of this product with the versions their names carry. Foreign files are
/// left out.
fn staged_setups(paths: &AppPaths) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(paths.base_dir.join("update-staging")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let name = entry.file_name();
            let version = name
                .to_str()?
                .strip_prefix("SSDownload-")?
                .strip_suffix("-Setup.exe")?;
            Some((version.to_owned(), entry.path()))
        })
        .collect()
}

/// Moves staged Setup downloads into a timestamped quarantine folder.
///
/// The installer helper must keep reading the staged Setup until the silent
/// install finishes, so the post-install move cannot happen in `run_update`.
/// This runs once at startup: any leftover the previous session could not move
/// (successful install, crashed helper) is relocated here and reported.
pub(crate) fn reconcile_update_staging(paths: &AppPaths) -> Result<Option<PathBuf>> {
    let leftovers = staged_setups(paths);
    // A helper that outlasts the wait of a start (`joins_install`) still uses its Setup.
    if leftovers.is_empty() || helper_runs(paths) {
        return Ok(None);
    }
    let folder = create_quarantine_folder(paths)?;
    for (_, file) in leftovers {
        if let Err(error) = move_into_quarantine(&folder, &file) {
            // A Setup that is still running by another process keeps its file
            // locked; the next start retries instead of failing startup.
            eprintln!("ssdownload update staging: {error:#}");
        }
    }
    Ok(Some(folder))
}

fn current_exe_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().context(crate::i18n::ui(
        "Çalıştırılabilir dosya yolu alınamadı",
        "The executable path could not be obtained",
    ))?;
    Ok(exe
        .parent()
        .ok_or_else(|| {
            anyhow!(
                "{}",
                crate::i18n::ui("Geçersiz çalıştırılabilir yolu", "Invalid executable path")
            )
        })?
        .to_path_buf())
}

/// Final sanity check on the staged Setup before it is launched: a viable
/// Windows executable image of plausible installer size. The feed's SHA-256
/// remains the integrity contract and the feed is the version authority.
fn staged_setup_is_plausible(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !(MIN_SETUP_BYTES..=SETUP_LIMIT).contains(&metadata.len()) {
        return false;
    }
    let mut header = [0u8; 64];
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    if file.read_exact(&mut header).is_err() || &header[..2] != b"MZ" {
        return false;
    }
    let offset =
        u32::from_le_bytes([header[0x3c], header[0x3d], header[0x3e], header[0x3f]]) as u64;
    if offset + 4 > metadata.len() {
        return false;
    }
    if file.seek(std::io::SeekFrom::Start(offset)).is_err() {
        return false;
    }
    let mut signature = [0u8; 4];
    file.read_exact(&mut signature).is_ok() && &signature == b"PE\0\0"
}

/// Checks the staged Setup against the signed feed: its SHA-256, its size and that it is a Windows
/// installer. A file that fails is moved into quarantine, and the outcome says so.
fn verify_staged(paths: &AppPaths, staged: &StagedUpdate) -> Result<(), Box<UpdateOutcome>> {
    let setup = &staged.setup;
    let refused = |message: String, quarantine: Option<PathBuf>| {
        Box::new(UpdateOutcome {
            message,
            quarantine,
            ..UpdateOutcome::default()
        })
    };
    let digest = (|| -> Result<String> {
        // One byte over the limit is enough to tell a file that is too large from the real one.
        let mut file = fs::File::open(setup)?.take(SETUP_LIMIT + 1);
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        Ok(hex::encode(hasher.finalize()))
    })();
    let actual = match digest {
        Ok(actual) => actual,
        Err(error) => {
            let folder = quarantine_file(paths, setup).ok();
            let moved = folder
                .as_ref()
                .map(|f| {
                    crate::i18n::ui_format!(
                        "\n\nDosya şu klasöre taşındı:\n{0}",
                        "\n\nThe file was moved to this folder:\n{0}",
                        f.display()
                    )
                })
                .unwrap_or_default();
            return Err(refused(
                crate::i18n::ui_format!(
                    "Güncelleme doğrulaması okunamadı: {error:#}{moved}",
                    "The update verification could not be read: {error:#}{moved}",
                    error = error,
                    moved = moved
                ),
                folder,
            ));
        }
    };
    let expected = &staged.manifest.sha256;
    if !actual.eq_ignore_ascii_case(expected) {
        let folder = quarantine_file(paths, setup).ok();
        return Err(refused(
            digest_mismatch_message(expected, &actual, folder.as_deref()),
            folder,
        ));
    }
    if !staged_setup_is_plausible(setup) {
        let folder = quarantine_file(paths, setup).ok();
        return Err(refused(
            crate::i18n::ui(
                "İndirilen kurulum dosyası geçerli bir Windows kurulum paketi değil.",
                "The downloaded installer is not a valid Windows installer package.",
            )
            .into(),
            folder,
        ));
    }
    Ok(())
}

fn download_setup(
    manifest: &UpdateManifest,
    destination: &Path,
    network: &NetworkGovernor,
    progress: &mut dyn FnMut(u64, Option<u64>),
    staging: bool,
) -> Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::File::create(destination).with_context(|| {
        crate::i18n::ui_format!(
            "İndirme dosyası oluşturulamadı: {0}",
            "The download file could not be created: {0}",
            destination.display()
        )
    })?;
    let mut easy = network.wildcard_easy(&manifest.url, &Default::default())?;
    restrict_transport(&mut easy, staging)?;
    easy.url(&manifest.url)?;
    easy.useragent(USER_AGENT)?;
    // A staging Setup is unsigned: it stays on the loopback origin and never redirects.
    // The production URL may redirect, and the signed SHA-256 remains its contract.
    if staging {
        easy.follow_location(false)?;
    } else {
        easy.follow_location(true)?;
        easy.max_redirections(10)?;
    }
    easy.fail_on_error(false)?;
    easy.connect_timeout(Duration::from_secs(30))?;
    crate::tools::give_up_when_stalled(&mut easy)?;
    easy.ssl_verify_peer(true)?;
    easy.ssl_verify_host(true)?;
    easy.progress(true)?;
    let hasher = std::cell::RefCell::new(Sha256::new());
    let seen = std::cell::Cell::new(0u64);
    let oversized = std::cell::Cell::new(false);
    let io_error = std::cell::RefCell::new(None);
    {
        let mut transfer = easy.transfer();
        transfer.write_function(|chunk| {
            if seen.get().saturating_add(chunk.len() as u64) > SETUP_LIMIT {
                oversized.set(true);
                return Ok(0);
            }
            if let Err(error) = file.write_all(chunk) {
                *io_error.borrow_mut() = Some(error);
                return Ok(0);
            }
            hasher.borrow_mut().update(chunk);
            seen.set(seen.get() + chunk.len() as u64);
            Ok(chunk.len())
        })?;
        transfer.progress_function(|total, downloaded, _, _| {
            progress(
                downloaded.max(0.0) as u64,
                if total.is_finite() && total > 0.0 {
                    Some(total as u64)
                } else {
                    None
                },
            );
            true
        })?;
        if let Err(error) = transfer.perform() {
            if oversized.get() {
                crate::bail_code!(crate::error_codes::UPD_003);
            }
            if let Some(io_error) = io_error.borrow_mut().take() {
                return Err(io_error).context(crate::i18n::ui(
                    "Güncelleme diske yazılamadı",
                    "The update could not be written to disk",
                ));
            }
            return Err(anyhow!(error)).context(crate::i18n::ui(
                "Güncelleme indirmesi başarısız",
                "The update download failed",
            ));
        }
    }
    if oversized.get() {
        crate::bail_code!(crate::error_codes::UPD_003);
    }
    let status = easy.response_code()?;
    if !(200..300).contains(&status) {
        crate::bail_code!(
            crate::error_codes::UPD_003,
            "{}",
            crate::i18n::ui_format!(
                "Güncelleme sunucusu HTTP {status} döndürdü",
                "The update server returned HTTP {status}",
                status = status
            )
        );
    }
    file.flush()?;
    file.sync_all()?;
    drop(file);
    let hasher = hasher.into_inner();
    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(&manifest.sha256) {
        return Err(anyhow::Error::new(DigestMismatch {
            expected: manifest.sha256.clone(),
            actual,
        })
        .context(crate::error_codes::CodedError::new(
            crate::error_codes::UPD_003,
            crate::i18n::ui(
                "SHA-256 doğrulaması başarısız",
                "SHA-256 verification failed",
            ),
        )));
    }
    Ok(())
}

/// The root of the error of a finished download whose bytes hash to something other than the
/// digest of the signed feed. `run_update` words it with `digest_mismatch_message` once it
/// knows whether the file could be moved to quarantine.
#[derive(Debug)]
struct DigestMismatch {
    expected: String,
    actual: String,
}

impl std::fmt::Display for DigestMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&crate::i18n::ui_format!(
            "beklenen {0}, alınan {1}",
            "expected {0}, received {1}",
            self.expected,
            self.actual
        ))
    }
}

impl std::error::Error for DigestMismatch {}

/// The dialog text for a staged Setup whose digest differs from the signed feed.
fn digest_mismatch_message(expected: &str, actual: &str, quarantine: Option<&Path>) -> String {
    let moved = quarantine
        .map(|folder| {
            crate::i18n::ui_format!("\n\nDosya şu klasöre taşındı (kendiniz inceleyip silebilirsiniz):\n{0}", "\n\nThe file was moved to this folder (you can inspect and delete it yourself):\n{0}", folder.display())
        })
        .unwrap_or_default();
    crate::error_codes::coded(
        crate::error_codes::UPD_003,
        crate::i18n::ui_format!("SHA-256 özeti eşleşmedi. İndirilen kurulum dosyası güvenli değil.\nBeklenen: {expected}\nAlınan: {actual}{moved}", "SHA-256 digest does not match. The downloaded installer is not safe.\nExpected: {expected}\nReceived: {actual}{moved}", actual = actual, expected = expected, moved = moved),
    )
    .to_string()
}

/// Name of the marker the install helper leaves in the profile when the silent Setup did not
/// complete; the next start reports it.
const INSTALL_FAILURE_MARKER: &str = "update-failure.json";

/// The copy of the program the helper makes next to the staged Setup before it runs it. The next
/// update replaces it.
const PREVIOUS_PROGRAM: &str = "ssdownload-previous.exe";

/// How long the helper watches the program it opened. It stays below the 30 seconds after which a
/// start gives up on a running instance that does not answer: that error is not the program's.
const START_WATCH: Duration = Duration::from_secs(15);

/// The variable of the environment that names the marker to the program the helper watches. No
/// other start has it.
const WATCHED_START: &str = "SSDOWNLOAD_UPDATE_MARKER";

/// The start of a program the install helper watches. It has to end with an error code when it
/// fails: while it waits in a window, the helper takes it for one that runs.
pub struct WatchedStart {
    marker: PathBuf,
}

impl WatchedStart {
    /// The age of the process up to which a failure is left to the helper. Its watch begins once
    /// the process is there, so this ends well before `START_WATCH`.
    const LIMIT: Duration = Duration::from_secs(10);

    /// `None` for every other start. The variable goes, so no program this one starts inherits it.
    pub fn take() -> Option<Self> {
        let marker = std::env::var_os(WATCHED_START)?;
        std::env::remove_var(WATCHED_START);
        Some(Self {
            marker: marker.into(),
        })
    }

    /// Writes `reason` into the marker, for the previous version to report. False when the helper
    /// may no longer watch a process of `age` (see `process_age`): the error has to be shown then.
    pub fn leave(&self, reason: &str, age: Option<Duration>) -> bool {
        if age.is_none_or(|age| age >= Self::LIMIT) {
            return false;
        }
        // A marker that is there tells why Setup failed, which came first. When there can be none,
        // the helper reports the error code.
        if let Ok(mut marker) = fs::File::create_new(&self.marker) {
            let failure = failure_text(env!("CARGO_PKG_VERSION"), reason);
            let _ = marker.write_all(failure.as_bytes());
        }
        true
    }
}

/// The time since this process was created, also that before `main`. `None` when Windows does not
/// tell it.
pub fn process_age() -> Option<Duration> {
    age_of(unsafe { GetCurrentProcess() })
}

fn age_of(process: HANDLE) -> Option<Duration> {
    let created = crate::bridge::process_started_at(process).ok()?;
    let mut now = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    unsafe { GetSystemTimeAsFileTime(&mut now) };
    let now = u64::from(now.dwLowDateTime) | (u64::from(now.dwHighDateTime) << 32);
    Some(time_between(created, now))
}

/// The time between two moments that count in steps of 100 ns. This clock moves in ticks, so a
/// process that has just been created can be ahead of it, and it can be set back.
fn time_between(created: u64, now: u64) -> Duration {
    Duration::from_micros(now.abs_diff(created) / 10)
}

/// Name of the record in the profile that tells a start of the app of the install helper: its
/// process ID and creation time in the first line, then a line for each start that left its wish.
/// It is empty once the helper has read it.
const HELPER_RECORD: &str = "update-helper.txt";

/// How long after its creation a helper keeps the app from starting. Setup takes well under a
/// minute; one that hangs must not lock the user out.
const INSTALL_LIMIT: Duration = Duration::from_secs(5 * 60);

/// Opens the helper's record for this process alone; `None` when there is none. The helper holds
/// it only while it reads it, so whoever still cannot open it after a second goes on without it.
fn open_helper_record(paths: &AppPaths) -> Option<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    let path = paths.base_dir.join(HELPER_RECORD);
    for _ in 0..20 {
        let opened = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&path);
        match opened {
            Ok(file) => return Some(file),
            Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
    None
}

/// Notes the helper that waits for this process to end.
fn record_helper(paths: &AppPaths, helper: &Child) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    let created = crate::bridge::process_started_at(helper.as_raw_handle())?;
    fs::write(
        paths.base_dir.join(HELPER_RECORD),
        format!("{} {created}\n", helper.id()),
    )?;
    Ok(())
}

/// The age of the helper that `record` names; `None` when it has ended, however it did.
fn helper_age(record: &str) -> Option<Duration> {
    let (pid, created) = record.lines().next()?.split_once(' ')?;
    let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
    let process = unsafe { OpenProcess(access, 0, pid.parse().ok()?) };
    if process.is_null() {
        return None;
    }
    // Windows gives the ID of a process that has ended to another one.
    let runs = crate::bridge::process_started_at(process).ok() == created.parse().ok()
        && unsafe { WaitForSingleObject(process, 0) } == WAIT_TIMEOUT;
    let age = runs.then(|| age_of(process)).flatten();
    unsafe { CloseHandle(process) };
    age
}

/// Whether an install helper waits or runs for this profile. Its staged Setup is in use then.
pub(crate) fn helper_runs(paths: &AppPaths) -> bool {
    let mut text = String::new();
    open_helper_record(paths).is_some_and(|mut record| {
        record.read_to_string(&mut text).is_ok() && helper_age(&text).is_some()
    })
}

/// Whether a start of the app leaves it to a running install helper to open the app, in the tray
/// for a start in the `background`. The start has to end then: Setup replaces its program, and
/// closes every app that runs. A helper that has ended, or that takes longer than an installation
/// can, does not hold the start.
pub fn joins_install(paths: &AppPaths, background: bool) -> bool {
    joins_install_within(paths, background, INSTALL_LIMIT)
}

fn joins_install_within(paths: &AppPaths, background: bool, limit: Duration) -> bool {
    let Some(mut record) = open_helper_record(paths) else {
        return false;
    };
    let mut text = String::new();
    if record.read_to_string(&mut text).is_err() {
        return false;
    }
    let Some(age) = helper_age(&text) else {
        return false;
    };
    // Also for a start that goes on: a Setup that still ends closes that app too.
    let wish: &[u8] = if background {
        b"background\n"
    } else {
        b"window\n"
    };
    record.write_all(wish).is_ok() && age < limit
}

/// What the install helper is told.
struct InstallJob<'a> {
    /// The process to wait for.
    pid: u32,
    setup: &'a Path,
    /// The program Setup replaces, and what opens it with its window.
    target: &'a Path,
    arguments: &'a str,
    /// Whether the app is opened in the tray.
    hidden: bool,
    sha256: &'a str,
    marker: &'a Path,
    record: &'a Path,
    version: &'a str,
    /// Whether the app is opened after a successful installation.
    reopen: bool,
}

/// The PowerShell the detached helper runs. It waits for this exact PID, keeps a copy of the
/// program, verifies and runs the staged Setup with `/S`, and in every outcome opens the
/// application again with `arguments`: a failed or timed-out installation leaves a marker file
/// instead of an application that closed and never came back. A new program that cannot be started
/// (an antivirus can remove it) or ends with an error within `START_WATCH` leaves the marker too,
/// and the copy takes its place. That second start is not watched, so a program that fails again,
/// also the new one when there is no copy, shows its error itself. A program that hands over to a
/// running instance ends early as well, with 0.
///
/// Without `reopen` (the user has exited the application) a successful installation leaves it
/// closed: the helper only asks the new program for its version, and a program that cannot answer
/// is handled as one that failed its start.
///
/// A start of the application meanwhile leaves its wish in `record` and ends (`joins_install`).
/// Once Setup has ended, the helper reads the wishes and empties the record in one step: a start
/// either gets its wish in before that, or finds no helper to leave it to.
fn install_helper_script(job: &InstallJob) -> String {
    // PowerShell also ends a single-quoted string at the typographic quotes U+2018-U+201B (a
    // user name such as "Ali’nin" has one); doubling any of them keeps it as text.
    let quoted = |value: &str| {
        let mut text = String::from("'");
        for character in value.chars() {
            if matches!(
                character,
                '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}'
            ) {
                text.push(character);
            }
            text.push(character);
        }
        text.push('\'');
        text
    };
    let flag = |value: bool| if value { "$true" } else { "$false" };
    // Keep the verified file open without write/delete sharing through installation.
    // A second path-based hash check alone would leave another replacement race.
    format!(
        "$ErrorActionPreference='Stop'; \
         $failure=$null; \
         $kept=$false; \
         $report={{ \
           try {{ [IO.File]::WriteAllText({marker},(ConvertTo-Json -Compress @{{version={version}; reason=$failure}}),(New-Object Text.UTF8Encoding $false)) }} catch {{ }} \
         }}; \
         $reopen={reopen}; \
         $hidden={hidden}; \
         $open={{ param($words) Start-Process -FilePath {target} -ArgumentList $words -PassThru }}; \
         try {{ \
           $running=Get-Process -Id {pid} -ErrorAction SilentlyContinue; \
           if ($running) {{ $running | Wait-Process -Timeout 300 -ErrorAction Stop }}; \
           try {{ [IO.File]::Copy({target},{previous},$true); $kept=$true }} catch {{ }}; \
           $file=[IO.File]::Open({setup},[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read); \
           try {{ \
             $hasher=[Security.Cryptography.SHA256]::Create(); \
             try {{ $hash=[BitConverter]::ToString($hasher.ComputeHash($file)).Replace('-','') }} \
             finally {{ $hasher.Dispose() }}; \
             if ($hash -ne {sha}) {{ throw 'Setup SHA-256 verification failed; installation was not started.' }}; \
             $installer=Start-Process -FilePath {setup} -ArgumentList '/S' -Wait -PassThru; \
             if ($installer.ExitCode -ne 0) {{ throw \"Setup exited with code $($installer.ExitCode)\" }} \
           }} finally {{ if ($file) {{ $file.Dispose() }} }} \
         }} catch {{ $failure=$_.Exception.Message }}; \
         if ($failure) {{ & $report }}; \
         $asked=''; \
         for ($attempt=1; $attempt -le 40 -and (Test-Path -LiteralPath {record}); $attempt++) {{ \
           try {{ \
             $log=[IO.File]::Open({record},[IO.FileMode]::Open,[IO.FileAccess]::ReadWrite,[IO.FileShare]::None); \
             try {{ $asked=(New-Object IO.StreamReader $log).ReadToEnd(); $log.SetLength(0) }} \
             finally {{ $log.Dispose() }}; \
             break \
           }} catch {{ $asked='window'; Start-Sleep -Milliseconds 50 }} \
         }}; \
         if ($asked -match 'window') {{ $reopen=$true; $hidden=$false }} \
         elseif (-not $reopen -and $asked -match 'background') {{ $reopen=$true; $hidden=$true }}; \
         $arguments={arguments}; \
         if ($hidden) {{ $arguments='--background '+$arguments }}; \
         try {{ \
           $env:{watched_start}={marker}; \
           $words='--version'; \
           if ($failure -or $reopen) {{ $words=$arguments }}; \
           $started=& $open $words; \
           if ($started.WaitForExit({watched}) -and $started.ExitCode -ne 0) {{ \
             throw \"The program ended with code $($started.ExitCode) right after its start\" \
           }} \
         }} catch {{ \
           if (-not $failure -and -not (Test-Path -LiteralPath {marker})) {{ $failure=$_.Exception.Message; & $report }}; \
           if ($kept) {{ \
             for ($attempt=1; $attempt -le 20; $attempt++) {{ \
               try {{ [IO.File]::Copy({previous},{target},$true); break }} \
               catch {{ Start-Sleep -Milliseconds 500 }} \
             }} \
           }}; \
           $env:{watched_start}=$null; \
           $null=& $open $arguments \
         }}",
        pid = job.pid,
        reopen = flag(job.reopen),
        hidden = flag(job.hidden),
        watched = START_WATCH.as_millis(),
        watched_start = WATCHED_START,
        setup = quoted(&job.setup.display().to_string()),
        target = quoted(&job.target.display().to_string()),
        previous = quoted(
            &job.setup
                .with_file_name(PREVIOUS_PROGRAM)
                .display()
                .to_string()
        ),
        arguments = quoted(job.arguments),
        sha = quoted(job.sha256),
        marker = quoted(&job.marker.display().to_string()),
        record = quoted(&job.record.display().to_string()),
        version = quoted(job.version),
    )
}

/// The hidden, windowless PowerShell invocation of `script`.
///
/// `std::process::Command` escapes embedded quotes the way the C runtime expects, which
/// `cmd.exe` reads literally. Passing the script through `-EncodedCommand` avoids command-line
/// quoting entirely, and PowerShell's `Wait-Process`/`Start-Process` need no console (the
/// earlier `cmd` chain used `timeout`, which fails under `DETACHED_PROCESS` and silently
/// stopped before the restart).
fn helper_command(script: &str) -> std::process::Command {
    let mut utf16 = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    let encoded = STANDARD.encode(utf16);
    let mut command = std::process::Command::new("powershell.exe");
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-WindowStyle",
        "Hidden",
        "-EncodedCommand",
        &encoded,
    ]);
    command
}

/// Launches the detached install helper. It waits for this process to exit and runs the
/// staged Setup with `/S`. With `reopen` it then opens the application again with the same
/// profile, in the tray when its window was `hidden`; without it, only after a failure or for a
/// start that came meanwhile. The installer cannot replace a running `ssdownload.exe`, and its own
/// `--quit` call plus a fixed sleep is not a reliable barrier, so the helper waits for this exact
/// PID.
fn launch_install_helper(
    paths: &AppPaths,
    staged: &StagedUpdate,
    hidden: bool,
    reopen: bool,
) -> Result<Child> {
    spawn_helper(
        paths,
        &InstallJob {
            pid: std::process::id(),
            setup: &staged.setup,
            target: &current_exe_dir()?.join("ssdownload.exe"),
            arguments: &crate::install::launch_arguments(paths, false),
            hidden,
            sha256: &staged.manifest.sha256,
            marker: &paths.base_dir.join(INSTALL_FAILURE_MARKER),
            record: &paths.base_dir.join(HELPER_RECORD),
            version: &staged.manifest.version,
            reopen,
        },
    )
}

/// Starts the helper and notes it for a start that comes before it is done.
fn spawn_helper(paths: &AppPaths, job: &InstallJob) -> Result<Child> {
    use std::os::windows::process::CommandExt;
    // The failure of an earlier update says nothing about this one.
    if job.marker.exists() {
        if let Err(error) = quarantine_file(paths, job.marker) {
            crate::logging::record(
                crate::logging::Event::warn("update.failure_marker").detail(format!("{error:#}")),
            );
        }
    }
    let failed = |error: String| {
        crate::error_codes::coded(
            crate::error_codes::UPD_004,
            crate::i18n::ui_format!(
                "Kurulum yardımcısı başlatılamadı: {error}",
                "The setup helper could not be started: {error}",
                error = error
            ),
        )
    };
    let mut helper = helper_command(&install_helper_script(job))
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .spawn()
        .map_err(|error| failed(error.to_string()))?;
    if let Err(error) = record_helper(paths, &helper) {
        end_helper(&mut helper);
        return Err(failed(format!("{error:#}")));
    }
    Ok(helper)
}

/// The marker of an installation of `version` that failed, as the helper writes it too.
fn failure_text(version: &str, reason: &str) -> String {
    serde_json::json!({ "version": version, "reason": reason }).to_string()
}

#[derive(Deserialize)]
struct InstallFailure {
    #[serde(default)]
    version: String,
    #[serde(default)]
    reason: String,
}

/// Text for a silent installation that did not complete, read from its marker.
/// The marker moves into a quarantine folder (NO-DELETE policy), so it is reported once.
fn take_install_failure(paths: &AppPaths) -> Option<String> {
    /// Whether this process has reported a marker that it could not move away.
    static TOLD: Mutex<bool> = Mutex::new(false);
    // One at a time: the window and a start that hands over can ask at once.
    let mut told = TOLD.lock().unwrap_or_else(|error| error.into_inner());
    let marker = paths.base_dir.join(INSTALL_FAILURE_MARKER);
    let bytes = fs::read(&marker).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start_matches('\u{feff}').trim();
    let failure = serde_json::from_str::<InstallFailure>(text).unwrap_or_else(|_| InstallFailure {
        version: String::new(),
        reason: text.chars().take(500).collect(),
    });
    if let Err(error) = quarantine_file(paths, &marker) {
        crate::logging::record(
            crate::logging::Event::warn("update.failure_marker").detail(format!("{error:#}")),
        );
        if std::mem::replace(&mut *told, true) {
            return None;
        }
    }
    // Someone has installed that version, or a newer one, after the failure.
    let running = parse_semver(env!("CARGO_PKG_VERSION"));
    if parse_semver(&failure.version).is_some_and(|version| Some(version) <= running) {
        return None;
    }
    let version = if failure.version.is_empty() {
        String::new()
    } else {
        format!(" {}", failure.version)
    };
    let reason = if failure.reason.is_empty() {
        crate::i18n::ui("bilinmeyen neden", "unknown reason").to_owned()
    } else {
        failure.reason
    };
    Some(crate::i18n::ui_format!("SSDownload{version} güncellemesi kurulamadı; mevcut sürüm kullanımda kalıyor.\n\nNeden: {reason}\n\nGüncellemeyi Yardım menüsünden yeniden deneyebilirsiniz.", "The SSDownload{version} update could not be installed; the current version stays in use.\n\nReason: {reason}\n\nYou can retry the update from the Help menu.", reason = reason, version = version))
}

/// Reports a failed installation, if the helper or the exit of the previous run left a marker. Asked
/// by the start of the window and whenever another start hands over to this app: that can be the
/// helper's, which opens the app to have it report.
pub(crate) fn report_install_failure(paths: &AppPaths) {
    let Some(message) = take_install_failure(paths) else {
        return;
    };
    crate::logging::record(
        crate::logging::Event::warn("update.install_failed").detail(message.replace('\n', " ")),
    );
    let spawned = std::thread::Builder::new()
        .name("update-failure-report".into())
        .spawn(move || {
            let outcome = UpdateOutcome {
                message,
                ..UpdateOutcome::default()
            };
            #[cfg(test)]
            tests::told(outcome.message);
            #[cfg(not(test))]
            crate::gui::report_update_outcome(&outcome);
        });
    if let Err(error) = spawned {
        crate::logging::record(
            crate::logging::Event::warn("update.check_spawn").detail(format!(
                "The install failure notice could not be started: {error}"
            )),
        );
    }
}

/// Registry key the installer writes; its `InstallLocation` is the installed copy's folder.
const INSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\SSDownload";
/// Page of the newest release: its notes and the portable ZIP.
pub(crate) const RELEASES_PAGE: &str = "https://github.com/isolmaz/SSDownload/releases/latest";

fn installed_location() -> Option<PathBuf> {
    let key = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(INSTALL_KEY)
        .ok()?;
    let value: String = key.get_value("InstallLocation").ok()?;
    let value = value.trim().trim_matches('"');
    (!value.is_empty()).then(|| PathBuf::from(value))
}

/// Comparable form of a directory: canonical when it exists, without the verbatim prefix and
/// the trailing separator, lower case (Windows paths are case-insensitive).
fn comparable_directory(path: &Path) -> String {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.to_string_lossy();
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    text.trim_end_matches(['\\', '/']).to_lowercase()
}

/// True when `exe_dir` is the folder the installer registered. A copy that is not (the
/// portable ZIP, a developer build) cannot be updated by running the Setup.
fn is_install_folder(exe_dir: &Path, installed: Option<&Path>) -> bool {
    installed
        .is_some_and(|installed| comparable_directory(exe_dir) == comparable_directory(installed))
}

/// True when the running executable lives in the folder the installer registered. A portable
/// copy (ZIP, developer build) is updated from the release page, never by the silent Setup.
pub fn is_installed_copy() -> bool {
    current_exe_dir()
        .map(|dir| is_install_folder(&dir, installed_location().as_deref()))
        .unwrap_or(false)
}

/// Opens `url` in the default browser; false when the shell refused.
pub(crate) fn open_in_browser(url: &str) -> bool {
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    result as isize > 32
}

/// Follows a message when the release page could not be opened: the address to paste into a browser.
pub(crate) fn page_not_opened_notice(page: &str) -> String {
    crate::i18n::ui_format!("\n\nSürüm sayfası açılamadı; bu adresi tarayıcıya yapıştırın:\n{RELEASES_PAGE}", "\n\nThe release page could not be opened; paste this address into your browser:\n{RELEASES_PAGE}", RELEASES_PAGE = page)
}

/// What a portable copy gets instead of the silent Setup: the release page, where the new
/// portable ZIP is.
fn portable_update_outcome(manifest: &UpdateManifest) -> UpdateOutcome {
    let opened = open_in_browser(RELEASES_PAGE);
    let mut message = crate::i18n::ui_format!("Bu kopya kurulu bir sürüm değil (taşınabilir). Taşınabilir kopya, yeni taşınabilir ZIP dosyası indirilerek güncellenir: SSDownload {0} paketini sürüm sayfasından indirip bu klasörün üzerine çıkarın.", "This copy is portable, not installed. A portable copy is updated by downloading the new portable ZIP: download the SSDownload {0} package from the release page and extract it over this folder.", manifest.version);
    message.push_str(&if opened {
        crate::i18n::ui_format!(
            "\n\nSürüm sayfası tarayıcıda açıldı:\n{RELEASES_PAGE}",
            "\n\nThe release page was opened in your browser:\n{RELEASES_PAGE}",
            RELEASES_PAGE = RELEASES_PAGE
        )
    } else {
        page_not_opened_notice(RELEASES_PAGE)
    });
    UpdateOutcome {
        success: true,
        message,
        ..UpdateOutcome::default()
    }
}

pub(crate) struct UpdateContext<'a> {
    pub(crate) paths: &'a AppPaths,
    pub(crate) network: &'a NetworkGovernor,
    pub(crate) state: &'a UpdateState,
    /// Whether this copy is the installed one (`is_installed_copy`).
    pub(crate) installed: bool,
    /// Dry-run: detection, dialog, download and verification run, but the
    /// installer helper is not launched. The staged Setup still lands in the
    /// quarantine folder per the NO-DELETE policy.
    pub(crate) dry_run: bool,
}

enum CheckOutcome {
    /// Feed unreachable or invalid; updater silently stands down.
    Silent,
    /// Feed version is not newer, or the user asked to skip it.
    NotNewer,
    Available(UpdateManifest),
}

fn check_with_feed(
    settings: &Settings,
    feed: Result<UpdateManifest, anyhow::Error>,
) -> CheckOutcome {
    let current = env!("CARGO_PKG_VERSION");
    let manifest = match feed {
        Ok(manifest) => manifest,
        Err(_) => return CheckOutcome::Silent,
    };
    if !is_newer(current, &manifest.version) {
        return CheckOutcome::NotNewer;
    }
    if settings.skipped_update_version.as_deref() == Some(manifest.version.as_str()) {
        return CheckOutcome::NotNewer;
    }
    CheckOutcome::Available(manifest)
}

/// Runs one full update attempt, up to the verified Setup that waits for the restart. On any
/// failure the partial artifact is moved into the quarantine folder and the error text includes
/// that folder path.
pub(crate) fn run_update(ctx: &UpdateContext, manifest: &UpdateManifest) -> UpdateOutcome {
    // The Setup installs into the registered folder: for a portable copy it would add a
    // second, installed copy and the old portable exe would be restarted forever.
    if !ctx.dry_run && !ctx.installed {
        return portable_update_outcome(manifest);
    }
    let staged = StagedUpdate {
        manifest: manifest.clone(),
        setup: staged_setup_path(ctx.paths, &manifest.version),
    };
    let destination = &staged.setup;
    let work = |message: &str, downloaded: u64, total: Option<u64>| {
        ctx.state.work(UpdateProgress {
            version: manifest.version.clone(),
            message: message.into(),
            downloaded,
            total,
        });
    };
    let downloading = crate::i18n::ui("Güncelleme indiriliyor", "Downloading the update");
    work(downloading, 0, None);
    if let Err(error) = download_setup(
        manifest,
        destination,
        ctx.network,
        &mut |downloaded, total| work(downloading, downloaded, total),
        staging_feed(),
    ) {
        let quarantine = if fs::metadata(destination).is_ok() {
            quarantine_file(ctx.paths, destination).ok()
        } else {
            None
        };
        let message = if let Some(mismatch) = error.downcast_ref::<DigestMismatch>() {
            digest_mismatch_message(&mismatch.expected, &mismatch.actual, quarantine.as_deref())
        } else {
            let mut text = crate::i18n::ui_format!(
                "Güncelleme indirilemedi: {error:#}",
                "The update could not be downloaded: {error:#}",
                error = crate::transfer::shown_error(&error)
            );
            if let Some(folder) = &quarantine {
                text.push_str(&crate::i18n::ui_format!("\n\nKısmi indirme bu klasöre taşındı (istek üzerine inceleyip silebilirsiniz):\n{0}", "\n\nThe partial download was moved to this folder (you can review and delete it if you wish):\n{0}", folder.display()));
            }
            text
        };
        return UpdateOutcome {
            message,
            quarantine,
            ..UpdateOutcome::default()
        };
    }
    // Independent verification pass over the persisted file.
    work(
        crate::i18n::ui("Güncelleme doğrulanıyor", "Verifying the update"),
        0,
        None,
    );
    if let Err(outcome) = verify_staged(ctx.paths, &staged) {
        return *outcome;
    }
    if ctx.dry_run {
        // Prove the NO-DELETE contract in staging: the verified Setup moves to
        // quarantine instead of launching, and the message surfaces the path.
        let folder = quarantine_file(ctx.paths, destination).ok();
        let message = match &folder {
            Some(f) => crate::i18n::ui_format!("Deneme modu: kurulum başlatılmadı. Doğrulanan Setup dosyası şu klasöre taşındı:\n{0}", "Dry run: the installation was not started. The verified Setup file was moved to this folder:\n{0}", f.display()),
            None => crate::i18n::ui("Deneme modu: kurulum başlatılmadı.", "Dry run: the installation was not started.").into(),
        };
        return UpdateOutcome {
            success: true,
            message,
            quarantine: folder,
            ..UpdateOutcome::default()
        };
    }
    UpdateOutcome {
        success: true,
        staged: Some(staged),
        ..UpdateOutcome::default()
    }
}

/// How long the exit waits for the last check of the Setup. It stays well below the 30 seconds a
/// new start and `--quit` give this process to end.
const EXIT_CHECK: Duration = Duration::from_secs(10);

/// Installs the waiting Setup now: checks it again on a thread of its own, starts the helper and
/// closes the app, which the helper opens again.
pub(crate) fn restart_now(app: crate::app::App) {
    let Some(staged) = app.updates().begin_restart() else {
        return;
    };
    let state = app.clone();
    let spawned = std::thread::Builder::new()
        .name("update-restart".into())
        .spawn(move || {
            restart_with(
                &app,
                &staged,
                |staged| {
                    let hidden = crate::gui::main_window_hidden();
                    launch_install_helper(app.paths(), staged, hidden, true)
                },
                crate::gui::report_update_outcome,
            );
        });
    if let Err(error) = spawned {
        state.updates().end_restart(true);
        crate::logging::record(
            crate::logging::Event::warn("update.check_spawn").detail(format!(
                "The restart for the update could not be started: {error}"
            )),
        );
    }
}

fn restart_with(
    app: &crate::app::App,
    staged: &StagedUpdate,
    launch: impl FnOnce(&StagedUpdate) -> Result<Child>,
    report: impl FnOnce(&UpdateOutcome),
) {
    let started = verify_staged(app.paths(), staged).and_then(|()| {
        if app.computer_shuts_down() {
            return Ok(false);
        }
        app.updates()
            .start_helper(
                |stage| matches!(stage, Stage::Restarting(_)),
                || launch(staged),
            )
            .map_err(|error| Box::new(helper_failure(app.paths(), staged, &error)))
    });
    match started {
        // The window observes the request on its refresh timer and exits through the normal
        // graceful path.
        Ok(true) => app.request_quit(),
        Ok(false) => app.updates().end_restart(true),
        Err(outcome) => {
            app.updates().end_restart(false);
            report(&outcome);
        }
    }
}

/// The outcome of a helper that could not be started. Its Setup moves into quarantine.
fn helper_failure(paths: &AppPaths, staged: &StagedUpdate, error: &anyhow::Error) -> UpdateOutcome {
    let folder = quarantine_file(paths, &staged.setup).ok();
    let moved = folder
        .as_ref()
        .map(|f| {
            crate::i18n::ui_format!(
                "\n\nKurulum dosyası şu klasöre taşındı:\n{0}",
                "\n\nThe installer file was moved to this folder:\n{0}",
                f.display()
            )
        })
        .unwrap_or_default();
    UpdateOutcome {
        message: crate::i18n::ui_format!(
            "Kurulum başlatılamadı: {error:#}{moved}",
            "The installation could not be started: {error:#}{moved}",
            error = error,
            moved = moved
        ),
        quarantine: folder,
        ..UpdateOutcome::default()
    }
}

/// The last step of the process, once its windows are gone and its downloads are saved: starts
/// the installation when the user has exited the app while a verified Setup waited.
pub fn install_on_exit(app: &crate::app::App) {
    install_on_exit_with(app, EXIT_CHECK, |staged, hidden| {
        launch_install_helper(app.paths(), staged, hidden, false)
    });
}

fn install_on_exit_with(
    app: &crate::app::App,
    limit: Duration,
    launch: impl FnOnce(&StagedUpdate, bool) -> Result<Child>,
) {
    let Some((staged, hidden)) = app.updates().leaving() else {
        return;
    };
    // A disk that does not answer must not keep the process: the Setup then stays for the next
    // start, which tells it.
    let (sender, checked) = std::sync::mpsc::channel();
    let (paths, setup) = (app.paths().clone(), staged.clone());
    let spawned = std::thread::Builder::new()
        .name("update-exit-check".into())
        .spawn(move || {
            let _ = sender.send(verify_staged(&paths, &setup));
        });
    let started = match spawned.map(|_| checked.recv_timeout(limit)) {
        Ok(Ok(Ok(()))) if app.computer_shuts_down() => Ok(false),
        Ok(Ok(Ok(()))) => app
            .updates()
            .start_helper(
                |stage| matches!(stage, Stage::Leaving(..)),
                || launch(&staged, hidden),
            )
            .map_err(|error| helper_failure(app.paths(), &staged, &error).dialog_text()),
        Ok(Ok(Err(outcome))) => Err(outcome.dialog_text()),
        Ok(Err(_)) => Err(crate::i18n::ui(
            "Kurulum dosyasının denetimi zamanında bitmedi",
            "The check of the installer did not finish in time",
        )
        .to_owned()),
        Err(error) => Err(crate::i18n::ui_format!(
            "Kurulum dosyasının denetimi başlatılamadı: {error}",
            "The check of the installer could not be started: {error}",
            error = error
        )),
    };
    let event = match started {
        Ok(true) => crate::logging::Event::info("update.exit_install")
            .detail(format!("Setup {} starts", staged.manifest.version)),
        Ok(false) => crate::logging::Event::info("update.exit_install")
            .detail("Not installed: another program or Windows ends the app"),
        Err(reason) => {
            // No window is left to tell it: the next start does.
            let failure = failure_text(&staged.manifest.version, &reason);
            let marker = app.paths().base_dir.join(INSTALL_FAILURE_MARKER);
            if let Err(error) = fs::write(marker, failure) {
                crate::logging::record(
                    crate::logging::Event::warn("update.failure_marker").detail(error.to_string()),
                );
            }
            crate::logging::Event::warn("update.exit_install").detail(reason.replace('\n', " "))
        }
    };
    crate::logging::record(event);
}

/// Whether Windows is ending the session.
pub(crate) fn session_ending() -> bool {
    unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
}

static CHECK_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// One update check at a time.
///
/// The startup check and the manual "Güncellemeleri denetle..." action both stage
/// `update-staging\SSDownload-<version>-Setup.exe`: run together they download over each
/// other and move one run's verified artifact into quarantine, leaving an empty
/// quarantine folder behind. The flag is released when the owning thread ends, and a
/// failed spawn releases it by dropping the closure.
struct CheckInFlight;

impl CheckInFlight {
    fn acquire() -> Option<Self> {
        // A failed acquisition must not construct a guard: the temporary would be dropped
        // immediately and its `Drop` would clear a flag the running check still owns.
        if CHECK_RUNNING.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return None;
        }
        Some(Self)
    }
}

impl Drop for CheckInFlight {
    fn drop(&mut self) {
        CHECK_RUNNING.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// The newest release a check has seen that is newer than this build, until it is
/// installed. The desktop shows it as a badge in the title and the Yardım menu.
static AVAILABLE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub fn available_version() -> Option<String> {
    AVAILABLE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn note_available(version: &str) {
    *AVAILABLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(version.to_owned());
}

/// True when the release host answered: a verified feed, or one whose signature failed (a
/// definitive verdict that retrying at once cannot change). Network and HTTP failures leave the
/// daily gate open so the next automatic check tries again.
fn feed_answered(feed: &Result<UpdateManifest, anyhow::Error>) -> bool {
    match feed {
        Ok(_) => true,
        Err(error) => crate::error_codes::code_of(error) == Some(crate::error_codes::UPD_002),
    }
}

/// Records the time of the last answered update check, which gates the next automatic one.
fn stamp_update_check(app: &crate::app::App) {
    let mut stamped = app.snapshot().settings;
    stamped.last_update_check = chrono::Local::now().timestamp();
    save_settings(app, stamped, "The update check time could not be saved");
}

fn save_settings(app: &crate::app::App, settings: Settings, failure: &str) {
    if let Err(error) = app.update_settings_quiet(settings) {
        crate::logging::record(
            crate::logging::Event::warn("update.settings_save")
                .detail(format!("{failure}: {error:#}")),
        );
    }
}

/// A stamp from the last day skips the automatic check. One in the future (written while the
/// clock was wrong) must not hold checks back until real time catches up with it.
fn checked_recently(last_check: i64, now: i64) -> bool {
    last_check > 0 && (0..24 * 3600).contains(&(now - last_check))
}

/// The version the title and the menus announce, and whether its Setup waits for a restart.
pub(crate) fn announced(app: &crate::app::App) -> Option<(String, bool)> {
    match app.updates().waiting() {
        Some(version) => Some((version, true)),
        None => available_version().map(|version| (version, false)),
    }
}

/// Ends an update attempt. A verified Setup waits, and the main window tells the user; any other
/// outcome goes to `report`.
fn finish_update(
    app: &crate::app::App,
    mut outcome: UpdateOutcome,
    report: impl FnOnce(&UpdateOutcome),
) {
    let staged = outcome.staged.take();
    let waits = staged.is_some();
    app.updates().end_work(staged);
    if !waits {
        report(&outcome);
    }
}

/// The user wants `version` after all: when it does not get installed, an automatic check may offer
/// it again.
fn forget_skip(app: &crate::app::App, version: &str) {
    let mut settings = app.snapshot().settings;
    if settings.skipped_update_version.as_deref() == Some(version) {
        settings.skipped_update_version = None;
        save_settings(app, settings, "The skipped version could not be reset");
    }
}

/// Offers the newer version of `manifest` and does what the user picks.
fn offer(app: &crate::app::App, network: &NetworkGovernor, manifest: UpdateManifest) {
    note_available(&manifest.version);
    match crate::gui::offer_update(&manifest) {
        Some(UpdateDecision::Install) => {
            forget_skip(app, &manifest.version);
            let ctx = UpdateContext {
                paths: app.paths(),
                network,
                state: app.updates(),
                installed: is_installed_copy(),
                dry_run: std::env::var_os("SSDOWNLOAD_UPDATE_DRY_RUN").is_some_and(|v| v == "1"),
            };
            let outcome = run_update(&ctx, &manifest);
            finish_update(app, outcome, crate::gui::report_update_outcome);
        }
        Some(UpdateDecision::Skip) => {
            let mut next = app.snapshot().settings;
            next.skipped_update_version = Some(manifest.version);
            save_settings(app, next, "The skipped version could not be saved");
        }
        Some(UpdateDecision::Later) | None => {}
    }
}

/// The right to check for an update: no check runs, and no Setup is on its way or waits. A Setup
/// that waits is installed first; a version published meanwhile is found after that.
fn acquire_check(app: &crate::app::App) -> Option<CheckInFlight> {
    // The state is read under the guard: a running attempt changes it before it lets go.
    CheckInFlight::acquire().filter(|_| app.updates().view().is_none())
}

/// The check the application makes by itself: on a background thread, once a day, with a native
/// dialog when a newer version is available.
pub(crate) fn automatic_check(app: crate::app::App) {
    let settings = app.snapshot().settings;
    if !settings.update_check_enabled {
        return;
    }
    if checked_recently(settings.last_update_check, chrono::Local::now().timestamp()) {
        return;
    }
    // A check already in flight covers this one; it reports its own outcome.
    let Some(guard) = acquire_check(&app) else {
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("update-check".into())
        .spawn(move || {
            let _guard = guard;
            let network = app.network_governor();
            let settings = app.snapshot().settings;
            let feed = fetch_feed(&network);
            // An unreachable feed (offline start, flaky network) must not use up the day.
            if feed_answered(&feed) {
                stamp_update_check(&app);
            }
            if let CheckOutcome::Available(manifest) = check_with_feed(&settings, feed) {
                offer(&app, &network, manifest);
            }
        });
    if let Err(error) = spawned {
        crate::logging::record(
            crate::logging::Event::warn("update.check_spawn").detail(format!(
                "The update check thread could not be started: {error}"
            )),
        );
    }
}

pub enum UpdateDecision {
    Install,
    Skip,
    Later,
}

/// "Güncellemeleri şimdi denetle" entry point: explicit, bypasses the daily
/// gate and the skip-version preference, and always reports its outcome. The window shows an
/// update that is on its way or waits instead of calling this.
pub fn check_now(app: crate::app::App) {
    let Some(guard) = acquire_check(&app) else {
        // The in-flight check owns the staged Setup and reports its own result.
        crate::gui::report_update_text(crate::i18n::ui(
            "Güncelleme denetimi zaten sürüyor.",
            "An update check is already running.",
        ));
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("update-check-now".into())
        .spawn(move || {
            let _guard = guard;
            let network = app.network_governor();
            let result = fetch_feed(&network);
            if feed_answered(&result) {
                stamp_update_check(&app);
            }
            match result {
                Ok(manifest) if is_newer(env!("CARGO_PKG_VERSION"), &manifest.version) => {
                    offer(&app, &network, manifest);
                }
                Ok(_) => crate::gui::report_update_text(&crate::i18n::ui_format!(
                    "SSDownload güncel: sürüm {0} kullanımda.",
                    "SSDownload is up to date; version {0} is in use.",
                    env!("CARGO_PKG_VERSION")
                )),
                Err(error) => crate::gui::report_update_text(&crate::i18n::ui_format!(
                    "Güncelleme denetimi başarısız: {error:#}",
                    "The update check failed: {error:#}",
                    error = error
                )),
            }
        });
    if let Err(error) = spawned {
        crate::logging::record(
            crate::logging::Event::warn("update.check_spawn").detail(format!(
                "The update check thread could not be started: {error}"
            )),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// `SSDOWNLOAD_UPDATE_FEED` is process-wide; tests that set it must not
    /// interleave or one observes the other's value.
    static FEED_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn semver_comparison() {
        assert!(is_newer("1.4.0", "1.4.1"));
        assert!(is_newer("1.4.0", "2.0.0"));
        assert!(is_newer("1.9.9", "1.10.0"));
        assert!(!is_newer("1.4.1", "1.4.1"));
        assert!(!is_newer("1.4.1", "1.4.0"));
        assert!(!is_newer("1.4.1", "garbage"));
        assert!(!is_newer("garbage", "1.4.2"));
        assert!(
            !is_newer("1.4.0", " 1.5.0 "),
            "a version with surrounding whitespace is not a release name"
        );
        assert!(!is_newer("1.4.0", "1.5.0\n"));
        // The feed publishes stable x.y.z releases only: a prerelease or build suffix is
        // not a release this product ships, so it is neither offered nor assumed newer.
        assert!(!is_newer("1.4.1", "1.4.1-beta"));
        assert!(!is_newer("1.4.0", "1.5.0-beta.2"));
        assert!(!is_newer("1.5.0-beta.1", "1.5.0"));
        assert!(!is_newer("1.4.0", "1.5.0+build.7"));
        assert!(
            !is_newer("1.4", "1.5.0"),
            "a missing component is not a version"
        );
        assert!(
            !is_newer("1.4.0", "1.5"),
            "a missing component is not a version"
        );
        assert!(
            !is_newer("1.3.9.9", "1.5.0"),
            "an extra component is not a version"
        );
        assert!(
            !is_newer("1.4.0", "1.5.0.1"),
            "an extra component is not a version"
        );
        assert!(
            !is_newer("1.4.0", "v1.5.0"),
            "a tag prefix is not a version"
        );
    }

    #[test]
    fn feed_url_override() {
        let _guard = FEED_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        std::env::set_var(
            "SSDOWNLOAD_UPDATE_FEED",
            "http://127.0.0.1:8123/version.json",
        );
        assert_eq!(feed_url(), "http://127.0.0.1:8123/version.json");
        std::env::set_var("SSDOWNLOAD_UPDATE_FEED", "http://127.0.0.1:8123");
        assert_eq!(feed_url(), "http://127.0.0.1:8123/version.json");
        std::env::remove_var("SSDOWNLOAD_UPDATE_FEED");
        assert!(feed_url().ends_with("/version.json"));
    }

    #[test]
    fn feed_signatures_are_verified_against_the_embedded_keys() {
        // Signatures made by `openssl pkeyutl -sign -rawin` with the release key and its backup.
        let document = br#"{"version":"1.4.2","url":"https://example.test/SSDownload-1.4.2-Setup.exe","sha256":"0000000000000000000000000000000000000000000000000000000000000000","notes":"test"}"#;
        let signature = b"MIXsSUMw5TW2yDA7gQhkc4d00pH0qE64Uuadq+T6FxgwalZkiYCvEWrKMY4cb78+AjkBM/hXt3gO0zHfUeZxAg==";
        let of_the_backup = b"CeXqVZ5SoZiskGDFbEs6Co0GR0z/ytwe6jUYnjM7Ar9PYqHvfrUlvghES59sdTiGlWT8dXSGnPEUnYjp3FfEDg==";
        verify_feed_signature(document, signature).expect("the release key's signature");
        verify_feed_signature(document, of_the_backup).expect("the backup key's signature");

        let mut tampered = document.to_vec();
        tampered[15] = b'9';
        for signature in [signature, of_the_backup] {
            assert!(
                verify_feed_signature(&tampered, signature).is_err(),
                "a modified document must not verify"
            );
        }
        assert!(
            verify_feed_signature(document, b"not base64").is_err(),
            "a malformed signature document must not verify"
        );
        let wrong = STANDARD.encode([0u8; 64]);
        assert!(
            verify_feed_signature(document, wrong.as_bytes()).is_err(),
            "an unrelated signature must not verify"
        );
    }

    #[test]
    fn staging_feeds_are_recognized_by_their_loopback_override() {
        let _guard = FEED_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        std::env::remove_var("SSDOWNLOAD_UPDATE_FEED");
        assert!(!staging_feed());
        std::env::set_var("SSDOWNLOAD_UPDATE_FEED", "http://127.0.0.1:8123");
        assert!(staging_feed());
        std::env::set_var("SSDOWNLOAD_UPDATE_FEED", "http://localhost:8123/feed");
        assert!(staging_feed());
        std::env::set_var("SSDOWNLOAD_UPDATE_FEED", "http://[::1]:8123");
        assert!(staging_feed());
        std::env::set_var(
            "SSDOWNLOAD_UPDATE_FEED",
            "https://github.com/isolmaz/SSDownload/releases/latest/download",
        );
        assert!(!staging_feed());
        // A host that merely starts with a loopback literal, or a URL that hides one in
        // its credentials, is not loopback: the signature waiver must not follow it.
        for lookalike in [
            "http://127.0.0.1.example.test:8123",
            "http://127.0.0.1@example.test:8123",
            "http://localhost.example.test:8123",
            "http://127.0.0.1.example.test:8123/version.json",
        ] {
            std::env::set_var("SSDOWNLOAD_UPDATE_FEED", lookalike);
            assert!(!staging_feed(), "{lookalike} must not waive the signature");
        }
        for remote in [
            "http://example.test:8123",
            "ftp://127.0.0.1:8123",
            "http://10.0.0.5:8123",
        ] {
            std::env::set_var("SSDOWNLOAD_UPDATE_FEED", remote);
            assert!(!staging_feed(), "{remote} is not a loopback staging base");
        }
        // The signed production path accepts https Setup URLs only; the unsigned staging
        // path accepts the loopback origin the override named, and nothing else.
        std::env::set_var("SSDOWNLOAD_UPDATE_FEED", "http://127.0.0.1:8123");
        assert!(downloadable_url("https://example.test/Setup.exe", false).is_some());
        assert!(downloadable_url("http://127.0.0.1:8123/Setup.exe", false).is_none());
        assert!(downloadable_url(
            "http://127.0.0.1:8123/SSDownload-1.4.19-Setup.exe",
            staging_feed()
        )
        .is_some());
        assert!(downloadable_url("http://127.0.0.1.example.test/Setup.exe", true).is_none());
        assert!(downloadable_url("https://example.test/Setup.exe", true).is_none());
        assert!(downloadable_url("file:///C:/Setup.exe", false).is_none());
        assert!(downloadable_url("https://", false).is_none());
        // The fetched URL is the re-serialized parse, so a spelling the two parsers read
        // differently cannot be validated here and then fetched elsewhere: libcurl reads
        // this backslash as part of the userinfo and would connect to evil.test, while
        // `url` reads it as a path separator and keeps the loopback host.
        assert_eq!(
            downloadable_url(r"http://127.0.0.1:8123\@evil.test/Setup.exe", true).as_deref(),
            Some("http://127.0.0.1:8123/@evil.test/Setup.exe")
        );
        assert_eq!(
            downloadable_url("http://127.0.0.1:8123/Setup.exe", true).as_deref(),
            Some("http://127.0.0.1:8123/Setup.exe")
        );
        // The staging feed document is the same re-serialized override.
        std::env::set_var(
            "SSDOWNLOAD_UPDATE_FEED",
            r"http://127.0.0.1:8123\@evil.test",
        );
        assert_eq!(
            staging_feed_url().as_deref(),
            Some("http://127.0.0.1:8123/@evil.test/version.json")
        );
        std::env::set_var("SSDOWNLOAD_UPDATE_FEED", "http://localhost:8123/feed");
        assert_eq!(
            staging_feed_url().as_deref(),
            Some("http://localhost:8123/feed/version.json")
        );
        std::env::remove_var("SSDOWNLOAD_UPDATE_FEED");
    }

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("ssdownload-update-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    const OPEN_ARGUMENTS: &str = r#"--data-dir "D:\My profile""#;
    const REOPEN_ARGUMENTS: &str = r#"--background --data-dir "D:\My profile""#;

    /// A batch line that adds `text` and the variable of a watched start to `file`.
    fn note_start(text: &str, file: &Path) -> String {
        format!(
            "echo {text}[%{WATCHED_START}%]>> \"{}\"\r\n",
            file.display()
        )
    }

    /// Runs the helper script to completion and waits for the application stand-in it opens
    /// (`ssdownload.cmd`, which writes its arguments to `reopened.txt` and its start to
    /// `previous.txt`). True once the stand-in got the arguments the application needs.
    fn run_helper_and_wait_for_reopen(
        root: &Path,
        setup: &Path,
        sha256: &str,
        marker: &Path,
    ) -> bool {
        run_helper(root, setup, sha256, marker, true);
        wait_for_reopen(root)
    }

    /// Runs the helper script to completion over the stand-in, with `reopen` for a restart and
    /// without it for an exit.
    fn run_helper(root: &Path, setup: &Path, sha256: &str, marker: &Path, reopen: bool) {
        let target = root.join("ssdownload.cmd");
        let reopened = root.join("reopened.txt");
        fs::write(
            &target,
            format!(
                "@echo off\r\n{}echo %*> \"{}\"\r\n",
                note_start("", &root.join("previous.txt")),
                reopened.display()
            ),
        )
        .unwrap();
        let script = install_helper_script(&InstallJob {
            pid: 2_000_000_000,
            setup,
            target: &target,
            arguments: OPEN_ARGUMENTS,
            hidden: true,
            sha256,
            marker,
            record: &root.join(HELPER_RECORD),
            version: "9.9.9",
            reopen,
        });
        let status = helper_command(&script).status().expect("powershell starts");
        assert!(status.success(), "the helper itself must finish cleanly");
    }

    fn wait_for_reopen(root: &Path) -> bool {
        let reopened = root.join("reopened.txt");
        // The helper has started the stand-in and gone; when the stand-in runs is up to the
        // machine, and only a hang reaches the end of the wait.
        let deadline = std::time::Instant::now() + Duration::from_secs(180);
        while std::time::Instant::now() < deadline {
            let written = fs::read_to_string(&reopened).unwrap_or_default();
            if written.ends_with('\n') {
                assert_eq!(written.trim_end(), REOPEN_ARGUMENTS);
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn a_new_program_that_cannot_be_started_gives_way_to_the_previous_one() {
        let root = temp_root("helper-previous");
        let marker = root.join(INSTALL_FAILURE_MARKER);
        // A Setup that succeeds while an antivirus takes the program it installed away.
        let setup = root.join("Setup.cmd");
        fs::write(
            &setup,
            format!(
                "@echo off\r\ndel \"{}\"\r\nexit 0\r\n",
                root.join("ssdownload.cmd").display()
            ),
        )
        .unwrap();
        let sha256 = hex::encode(Sha256::digest(fs::read(&setup).unwrap()));
        assert!(run_helper_and_wait_for_reopen(
            &root, &setup, &sha256, &marker
        ));
        assert!(marker.is_file(), "the reopened application reports it");
        fs::remove_dir_all(root).ok();
    }

    /// Runs the helper with a Setup that installs a program which notes its start in `new.txt`
    /// and its arguments in `reopened.txt`, and ends with `code` at once, after the batch lines
    /// `before_the_end`.
    fn update_to_a_program_that_ends_with(root: &Path, code: u8, before_the_end: &str) {
        let new = root.join("new.cmd");
        fs::write(
            &new,
            format!(
                "@echo off\r\n{}{}{before_the_end}exit {code}\r\n",
                note_start("started ", &root.join("new.txt")),
                if code == 0 {
                    format!("echo %*> \"{}\"\r\n", root.join("reopened.txt").display())
                } else {
                    String::new()
                }
            ),
        )
        .unwrap();
        let setup = root.join("Setup.cmd");
        fs::write(
            &setup,
            format!(
                "@echo off\r\ncopy /y \"{}\" \"{}\" >nul\r\nexit 0\r\n",
                new.display(),
                root.join("ssdownload.cmd").display()
            ),
        )
        .unwrap();
        let sha256 = hex::encode(Sha256::digest(fs::read(&setup).unwrap()));
        let marker = root.join(INSTALL_FAILURE_MARKER);
        assert!(run_helper_and_wait_for_reopen(
            root, &setup, &sha256, &marker
        ));
        let started = fs::read_to_string(root.join("new.txt")).unwrap();
        let watched = format!("started [{}]", marker.display());
        assert_eq!(started.trim_end(), watched, "it starts once, watched");
    }

    #[test]
    fn a_new_program_that_ends_with_an_error_at_once_gives_way_to_the_previous_one() {
        let root = temp_root("helper-crash");
        update_to_a_program_that_ends_with(&root, 3, "");
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join(INSTALL_FAILURE_MARKER)).unwrap()).unwrap();
        let reason = written["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("ended with code 3"), "{written}");
        assert_ne!(
            fs::read(root.join("ssdownload.cmd")).unwrap(),
            fs::read(root.join("new.cmd")).unwrap(),
            "the previous program is back"
        );
        let previous = fs::read_to_string(root.join("previous.txt")).unwrap();
        assert_eq!(previous.trim_end(), "[]", "it can show an error itself");
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn the_previous_version_gets_the_error_the_new_one_left() {
        let root = temp_root("helper-reason");
        let failure = r#"{"version":"9.9.9","reason":"no profile"}"#;
        let leaves = format!("echo {failure}> \"%{WATCHED_START}%\"\r\n");
        update_to_a_program_that_ends_with(&root, 1, &leaves);
        let written = fs::read_to_string(root.join(INSTALL_FAILURE_MARKER)).unwrap();
        assert_eq!(written.trim_end(), failure);
        fs::remove_dir_all(root).ok();
    }

    /// Without a copy of the previous program the new one starts again and shows its error.
    #[test]
    fn a_failed_start_without_a_previous_program_is_repeated_unwatched() {
        let root = temp_root("helper-no-copy");
        fs::create_dir(root.join(PREVIOUS_PROGRAM)).unwrap();
        let (started, reopened) = (root.join("new.txt"), root.join("reopened.txt"));
        let new = root.join("new.cmd");
        fs::write(
            &new,
            format!(
                "@echo off\r\n{}if defined {WATCHED_START} exit 1\r\necho %*> \"{}\"\r\n",
                note_start("", &started),
                reopened.display()
            ),
        )
        .unwrap();
        let setup = root.join("Setup.cmd");
        fs::write(
            &setup,
            format!(
                "@echo off\r\ncopy /y \"{}\" \"{}\" >nul\r\nexit 0\r\n",
                new.display(),
                root.join("ssdownload.cmd").display()
            ),
        )
        .unwrap();
        let sha256 = hex::encode(Sha256::digest(fs::read(&setup).unwrap()));
        let marker = root.join(INSTALL_FAILURE_MARKER);
        assert!(run_helper_and_wait_for_reopen(
            &root, &setup, &sha256, &marker
        ));
        assert_eq!(
            fs::read_to_string(&started).unwrap(),
            format!("[{}]\r\n[]\r\n", marker.display())
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_watched_start_leaves_its_error_in_the_marker_while_the_helper_watches() {
        let root = temp_root("watched-start");
        let marker = root.join(INSTALL_FAILURE_MARKER);
        std::env::set_var(WATCHED_START, &marker);
        let start = WatchedStart::take().expect("the helper's start");
        assert!(
            std::env::var_os(WATCHED_START).is_none(),
            "nobody inherits it"
        );
        assert!(WatchedStart::take().is_none(), "any other start");

        let young = Some(Duration::from_secs(9));
        assert!(start.leave("the profile is locked", young));
        assert!(start.leave("a later one", young), "the first reason stays");
        let left = fs::read_to_string(&marker).unwrap();
        let left: InstallFailure = serde_json::from_str(&left).unwrap();
        assert_eq!(left.reason, "the profile is locked");
        assert_eq!(left.version, env!("CARGO_PKG_VERSION"));
        fs::remove_file(&marker).unwrap();

        // Something held the process before it could count for itself, or its age is unknown.
        for age in [Some(Duration::from_secs(11)), None] {
            assert!(!start.leave("too late", age), "the helper may be gone");
            assert!(!marker.exists());
        }
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn the_age_of_a_process_counts_from_its_creation() {
        use std::os::windows::io::AsRawHandle;
        let before = std::time::Instant::now();
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/c", "exit"])
            .spawn()
            .unwrap();
        child.wait().unwrap();
        let after = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(500));
        let least = after.elapsed();
        let age = age_of(child.as_raw_handle()).unwrap();
        let most = before.elapsed();
        // The clock of Windows moves in steps of some 16 ms.
        let step = Duration::from_millis(50);
        assert!(age + step >= least, "{age:?} {least:?}");
        assert!(age <= most + step, "{age:?} {most:?}");
        assert!(process_age().is_some_and(|own| own + step >= age));
    }

    #[test]
    fn a_new_program_that_hands_over_to_a_running_one_stays() {
        let root = temp_root("helper-handover");
        update_to_a_program_that_ends_with(&root, 0, "");
        assert!(!root.join(INSTALL_FAILURE_MARKER).exists());
        assert_eq!(
            fs::read(root.join("ssdownload.cmd")).unwrap(),
            fs::read(root.join("new.cmd")).unwrap()
        );
        fs::remove_dir_all(root).ok();
    }

    /// The bytes of a file that passes for a Setup, and their digest.
    fn plausible_setup(len: usize) -> (Vec<u8>, String) {
        let mut image = vec![0u8; len];
        image[..2].copy_from_slice(b"MZ");
        image[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        image[0x40..0x44].copy_from_slice(b"PE\0\0");
        let sha256 = hex::encode(Sha256::digest(&image));
        (image, sha256)
    }

    /// An app over a profile of its own.
    struct TestApp {
        app: crate::app::App,
        root: PathBuf,
    }

    impl TestApp {
        fn open(name: &str) -> Self {
            let root = temp_root(name);
            let app = crate::app::App::open(AppPaths::new(root.clone()).unwrap()).unwrap();
            Self { app, root }
        }

        /// The app with the verified Setup of version 9.9.9 waiting.
        fn waiting(name: &str) -> Self {
            let test = Self::open(name);
            test.stage(MIN_SETUP_BYTES as usize);
            test
        }

        fn stage(&self, len: usize) {
            let (image, sha256) = plausible_setup(len);
            let setup = staged_setup_path(self.app.paths(), "9.9.9");
            fs::create_dir_all(setup.parent().unwrap()).unwrap();
            fs::write(&setup, image).unwrap();
            self.app.updates().end_work(Some(StagedUpdate {
                manifest: UpdateManifest {
                    version: "9.9.9".into(),
                    url: String::new(),
                    sha256,
                },
                setup,
            }));
        }

        fn setup(&self) -> PathBuf {
            staged_setup_path(self.app.paths(), "9.9.9")
        }

        fn waits(&self) -> bool {
            self.app.updates().view() == Some(UpdateView::Ready("9.9.9".into()))
        }

        /// Presses Restart now with `launch` for the helper; returns what the user is told.
        fn restart(&self, launch: impl FnOnce(&StagedUpdate) -> Result<Child>) -> Vec<String> {
            let mut told = Vec::new();
            if let Some(staged) = self.app.updates().begin_restart() {
                restart_with(&self.app, &staged, launch, |outcome| {
                    told.push(outcome.dialog_text())
                });
            }
            told
        }

        /// Ends the app as `main` does; returns whether a helper was started, and for a window
        /// that was hidden or not.
        fn end(&self) -> Option<bool> {
            self.app.shutdown();
            let mut started = None;
            install_on_exit_with(&self.app, Duration::from_secs(60), |staged, hidden| {
                assert_eq!(staged.setup, self.setup());
                started = Some(hidden);
                waiting_helper()
            });
            started
        }

        fn quarantined(&self) -> usize {
            fs::read_dir(self.root.join("update-quarantine"))
                .map(|folders| folders.count())
                .unwrap_or_default()
        }
    }

    impl Drop for TestApp {
        fn drop(&mut self) {
            // Ends a helper that still waits.
            self.app.updates().withdraw();
            self.app.shutdown();
            fs::remove_dir_all(&self.root).ok();
        }
    }

    /// What a failed installation would tell the user, from every test.
    static TOLD: Mutex<Vec<String>> = Mutex::new(Vec::new());

    pub(super) fn told(message: String) {
        TOLD.lock().unwrap().push(message);
    }

    /// How often a message with `reason` was told, once `expected` of them can have come.
    fn times_told(reason: &str, expected: usize) -> usize {
        let count = || {
            let told = TOLD.lock().unwrap();
            told.iter().filter(|text| text.contains(reason)).count()
        };
        wait_until(Duration::from_secs(10), || count() >= expected.max(1));
        count()
    }

    /// Whether `done` came true within `limit`.
    fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let end = std::time::Instant::now() + limit;
        while !done() {
            if std::time::Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// An installation by the real helper: a process that stands for the app that exits, and a
    /// Setup that stops before it closes the app and again before it ends. The programs before and
    /// after the update note their arguments in `opened.txt`.
    struct Install {
        root: PathBuf,
        paths: AppPaths,
        app: Child,
        helper: Child,
    }

    impl Install {
        fn begin(name: &str, hidden: bool, reopen: bool) -> Self {
            let root = temp_root(name);
            let paths = AppPaths::new(root.clone()).unwrap();
            let program = |name: &str, file: &str| {
                let opened = root.join("opened.txt");
                let text = format!("@echo off\r\necho {name} %*>> \"{}\"\r\n", opened.display());
                fs::write(root.join(file), text).unwrap();
            };
            program("old", "ssdownload.cmd");
            program("new", "new.cmd");
            let setup = root.join("Setup.cmd");
            let stop = |step: u8| {
                format!(
                    "echo.> \"%~dp0at-{step}\"\r\n:wait{step}\r\n\
                     if not exist \"%~dp0go-{step}\" (ping -n 1 127.0.0.1 >nul & goto wait{step})\r\n"
                )
            };
            fs::write(
                &setup,
                format!(
                    "@echo off\r\n{}copy /y \"%~dp0new.cmd\" \"%~dp0ssdownload.cmd\" >nul\r\n{}exit 0\r\n",
                    stop(1),
                    stop(2)
                ),
            )
            .unwrap();
            // What `reconcile_update_staging` would take away.
            let staged = staged_setup_path(&paths, "9.9.9");
            fs::create_dir_all(staged.parent().unwrap()).unwrap();
            fs::write(&staged, b"MZ").unwrap();
            fs::write(root.join(INSTALL_FAILURE_MARKER), "{}").unwrap();
            let app = waiting_helper().unwrap();
            let helper = spawn_helper(
                &paths,
                &InstallJob {
                    pid: app.id(),
                    setup: &setup,
                    target: &root.join("ssdownload.cmd"),
                    arguments: OPEN_ARGUMENTS,
                    hidden,
                    sha256: &hex::encode(Sha256::digest(fs::read(&setup).unwrap())),
                    marker: &root.join(INSTALL_FAILURE_MARKER),
                    record: &root.join(HELPER_RECORD),
                    version: "9.9.9",
                    reopen,
                },
            )
            .unwrap();
            Self {
                root,
                paths,
                app,
                helper,
            }
        }

        fn end_app(&mut self) {
            self.app.kill().unwrap();
            self.app.wait().unwrap();
        }

        fn wait_for_setup(&self, step: u8) {
            let at = self.root.join(format!("at-{step}"));
            assert!(
                wait_until(Duration::from_secs(60), || at.exists()),
                "Setup gets to step {step}"
            );
        }

        fn let_setup_go(&self, step: u8) {
            fs::write(self.root.join(format!("go-{step}")), "").unwrap();
        }

        /// A start of the app as `main` does it, up to the profile; whether it leaves the app to
        /// the helper.
        fn start(&self, background: bool) -> bool {
            let joins = joins_install(&self.paths, background);
            if !joins {
                reconcile_update_staging(&self.paths).unwrap();
            }
            joins
        }

        /// Lets everything run to its end; returns what was opened.
        fn finish(&mut self) -> String {
            self.app.kill().ok();
            self.let_setup_go(1);
            self.let_setup_go(2);
            let ended = wait_until(Duration::from_secs(60), || {
                self.helper.try_wait().unwrap().is_some()
            });
            assert!(ended, "the helper ends");
            let opened = self.root.join("opened.txt");
            let read = || fs::read_to_string(&opened).unwrap_or_default();
            wait_until(Duration::from_secs(60), || read().ends_with('\n'));
            read().replace("\r\n", "\n")
        }
    }

    impl Drop for Install {
        fn drop(&mut self) {
            for process in [&mut self.helper, &mut self.app] {
                process.kill().ok();
                process.wait().ok();
            }
            // Setup outlives its helper.
            self.let_setup_go(1);
            self.let_setup_go(2);
            fs::remove_dir_all(&self.root).ok();
        }
    }

    /// The user exits, which installs, and opens the app again at once: at `step` 0 before the
    /// helper opens Setup, at 1 before Setup closes the app, at 2 while it replaces the files.
    fn a_start_at(step: u8) {
        let mut install = Install::begin("start-again", false, false);
        if step > 0 {
            install.end_app();
            install.wait_for_setup(1);
        }
        if step > 1 {
            install.let_setup_go(1);
            install.wait_for_setup(2);
        }
        assert!(install.start(false), "the helper opens the app");
        assert!(
            staged_setup_path(&install.paths, "9.9.9").is_file(),
            "the start leaves the staged Setup alone"
        );
        assert_eq!(
            install.finish(),
            format!("new {OPEN_ARGUMENTS}\n"),
            "the updated app opens once, with its window"
        );
        assert!(
            take_install_failure(&install.paths).is_none(),
            "nothing failed, also not an earlier update"
        );
        assert!(!install.start(false), "the next start is a normal one");
    }

    #[test]
    fn a_start_before_the_helper_opens_setup_ends_with_the_updated_app() {
        a_start_at(0);
    }

    #[test]
    fn a_start_before_setup_closes_the_app_ends_with_the_updated_app() {
        a_start_at(1);
    }

    #[test]
    fn a_start_while_setup_replaces_the_files_ends_with_the_updated_app() {
        a_start_at(2);
    }

    #[test]
    fn a_start_decides_whether_the_updated_app_has_its_window() {
        // The app was in the tray, or it was exited; the start is for the window or the tray.
        for (hidden, reopen, starts, opened) in [
            (
                true,
                true,
                &[][..],
                format!("new --background {OPEN_ARGUMENTS}\n"),
            ),
            (true, true, &[false], format!("new {OPEN_ARGUMENTS}\n")),
            (false, true, &[true], format!("new {OPEN_ARGUMENTS}\n")),
            (
                false,
                false,
                &[true],
                format!("new --background {OPEN_ARGUMENTS}\n"),
            ),
            (
                false,
                false,
                &[true, false],
                format!("new {OPEN_ARGUMENTS}\n"),
            ),
            (false, false, &[], "new --version\n".to_owned()),
        ] {
            let mut install = Install::begin("start-kind", hidden, reopen);
            for &background in starts {
                assert!(install.start(background));
            }
            assert_eq!(install.finish(), opened, "{hidden} {reopen} {starts:?}");
        }
    }

    #[test]
    fn a_helper_counts_as_new_when_the_clock_is_behind_its_creation() {
        use std::os::windows::{io::AsRawHandle, process::CommandExt};
        let created = 134_000_000_000_000_000;
        assert!(time_between(created, created - 150_000) < Duration::from_millis(20));
        // A clock that was set back by hours does not let a hung helper hold every start.
        assert!(time_between(created, created - 2 * 3600 * 10_000_000) > INSTALL_LIMIT);

        for _ in 0..300 {
            let mut child = std::process::Command::new("cmd")
                .args(["/c", "exit"])
                .creation_flags(0x08000000)
                .spawn()
                .unwrap();
            let age = age_of(child.as_raw_handle());
            child.wait().unwrap();
            assert!(age.is_some_and(|age| age < Duration::from_secs(60)));
        }
    }

    #[test]
    fn a_helper_that_is_killed_or_hangs_never_keeps_the_app_from_starting() {
        let mut install = Install::begin("helper-killed", false, false);
        assert!(install.start(false));
        install.helper.kill().unwrap();
        install.helper.wait().unwrap();
        let began = std::time::Instant::now();
        assert!(!joins_install(&install.paths, false), "it was killed");
        assert!(!install.start(false));
        assert!(!staged_setup_path(&install.paths, "9.9.9").exists());

        // Another process has the ID of the helper now, or the record is damaged.
        let record = install.root.join(HELPER_RECORD);
        let own = crate::bridge::process_started_at(unsafe { GetCurrentProcess() }).unwrap();
        for (text, joins) in [
            (format!("{} {own}\n", std::process::id()), true),
            (format!("{} {}\n", std::process::id(), own + 1), false),
            (String::new(), false),
            ("nonsense\n".to_owned(), false),
        ] {
            fs::write(&record, &text).unwrap();
            let joined = joins_install_within(&install.paths, false, Duration::MAX);
            assert_eq!(joined, joins, "{text:?}");
        }
        assert!(began.elapsed() < Duration::from_secs(5));

        // Nobody lets the record go.
        let holder = open_helper_record(&install.paths).unwrap();
        let began = std::time::Instant::now();
        assert!(!joins_install(&install.paths, false));
        assert!(began.elapsed() < Duration::from_secs(5));
        drop(holder);
    }

    #[test]
    fn a_helper_that_takes_too_long_does_not_hold_the_start_and_still_opens_the_app() {
        let mut install = Install::begin("helper-slow", false, false);
        install.end_app();
        install.wait_for_setup(1);
        assert!(!joins_install_within(&install.paths, false, Duration::ZERO));
        assert_eq!(reconcile_update_staging(&install.paths).unwrap(), None);
        assert!(staged_setup_path(&install.paths, "9.9.9").is_file());
        // Setup closes the app that has started meanwhile.
        assert_eq!(install.finish(), format!("new {OPEN_ARGUMENTS}\n"));
    }

    #[test]
    fn a_failed_installation_is_told_when_a_start_hands_over_to_the_running_app() {
        use crate::model::Action;
        let test = TestApp::open("handed-over");
        crate::bridge::start(test.app.clone()).unwrap();
        for (action, reason) in [
            (Action::ShowWindow, "code 71 of a test"),
            (Action::Status, "code 72 of a test"),
        ] {
            let marker = test.root.join(INSTALL_FAILURE_MARKER);
            fs::write(&marker, failure_text("9.9.9", reason)).unwrap();
            for _ in 0..2 {
                assert!(crate::bridge::send(test.app.paths(), &action).unwrap().ok);
            }
            assert_eq!(times_told(reason, 1), 1, "{action:?}");
            assert!(!marker.exists());
        }
    }

    #[test]
    fn a_request_to_quit_over_the_pipe_takes_back_the_update_of_an_exit_that_has_begun() {
        use crate::model::Action;
        for (name, down) in [("downloads still stop", false), ("the app is down", true)] {
            let test = TestApp::waiting("exit-pipe");
            let paths = test.app.paths();
            crate::bridge::start(test.app.clone()).unwrap();
            assert!(crate::bridge::send(paths, &Action::Status).unwrap().ok);
            test.app.updates().user_exits(false);
            test.app.request_quit();
            if down {
                test.app.shutdown();
            }
            assert!(test.app.updates().installs_on_exit(), "{name}");
            // Another start gets no answer, so it waits for the end of this process. The clients
            // are more than the pipe has listeners.
            for _ in 0..8 {
                assert!(
                    crate::bridge::send(paths, &Action::ShowWindow).is_err(),
                    "{name}"
                );
            }
            let answer = crate::bridge::send(paths, &Action::Quit).unwrap();
            assert!(answer.ok, "{name}: {}", answer.message);
            assert_eq!(test.end(), None, "{name}");
        }
    }

    #[test]
    fn an_installation_that_fails_on_exit_is_told_by_the_next_start() {
        type Cause = fn(&TestApp);
        let causes: [(&str, Cause); 3] = [
            ("SHA-256", |test| {
                fs::write(test.setup(), b"MZ").unwrap();
                assert_eq!(test.end(), None);
            }),
            ("powershell is blocked", |test| {
                test.app.shutdown();
                install_on_exit_with(&test.app, Duration::from_secs(60), |_, _| {
                    bail!("powershell is blocked")
                });
            }),
            ("did not finish in time", |test| {
                test.stage(16 * 1024 * 1024);
                test.app.updates().user_exits(false);
                test.app.shutdown();
                install_on_exit_with(&test.app, Duration::ZERO, |_, _| {
                    panic!("no installation may start")
                });
            }),
        ];
        crate::i18n::with_language("en", || {
            for (reason, cause) in causes {
                let test = TestApp::waiting("exit-told");
                test.app.updates().user_exits(false);
                cause(&test);
                let message = take_install_failure(test.app.paths()).unwrap_or_default();
                assert!(
                    message.contains(reason) && message.contains("9.9.9"),
                    "{reason}: {message:?}"
                );
            }
            // Not to install is no failure when another program asks for the exit.
            let test = TestApp::waiting("exit-not-told");
            test.app.updates().user_exits(false);
            test.app.dispatch(crate::model::Action::Quit).unwrap();
            assert_eq!(test.end(), None);
            assert_eq!(take_install_failure(test.app.paths()), None);
        });
    }

    /// A process that only waits, as the helper does.
    fn waiting_helper() -> Result<Child> {
        use std::os::windows::process::CommandExt;
        Ok(std::process::Command::new("ping.exe")
            .args(["-n", "120", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .creation_flags(0x08000000)
            .spawn()?)
    }

    fn no_helper(_: &StagedUpdate) -> Result<Child> {
        panic!("no installation may start")
    }

    #[test]
    fn a_verified_setup_waits_instead_of_closing_the_app_and_anything_else_is_reported() {
        let test = TestApp::open("finish");
        let app = &test.app;
        let mut reported = Vec::new();
        for (success, message) in [(false, "failed"), (true, "portable")] {
            app.updates().work(UpdateProgress {
                version: "9.9.9".into(),
                message: String::new(),
                downloaded: 0,
                total: None,
            });
            let outcome = UpdateOutcome {
                success,
                message: message.into(),
                ..UpdateOutcome::default()
            };
            finish_update(app, outcome, |outcome| {
                reported.push(outcome.message.clone())
            });
            assert_eq!(app.updates().view(), None, "{message}");
        }
        assert_eq!(reported, ["failed", "portable"]);

        let _guard = FEED_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (body, sha256) = plausible_setup(MIN_SETUP_BYTES as usize);
        let (url, server) = serve_once(body);
        std::env::set_var("SSDOWNLOAD_UPDATE_FEED", "http://127.0.0.1:1");
        let outcome = run_update(
            &UpdateContext {
                paths: app.paths(),
                network: &NetworkGovernor::new(4),
                state: app.updates(),
                installed: true,
                dry_run: false,
            },
            &UpdateManifest {
                version: "9.9.9".into(),
                url,
                sha256,
            },
        );
        std::env::remove_var("SSDOWNLOAD_UPDATE_FEED");
        server.join().unwrap();
        assert!(
            matches!(app.updates().view(), Some(UpdateView::Download(_))),
            "it is shown while it is downloaded and verified"
        );
        finish_update(app, outcome, |outcome| {
            panic!("the window tells it: {}", outcome.message)
        });
        assert!(test.waits());
        assert!(test.setup().is_file());
        assert_eq!(announced(app), Some(("9.9.9".into(), true)));
        assert!(!app.quit_requested(), "the user decides when to restart");
    }

    #[test]
    fn restart_now_starts_the_helper_and_closes_the_app() {
        let test = TestApp::waiting("restart");
        let mut setup = None;
        let told = test.restart(|staged| {
            setup = Some(staged.setup.clone());
            assert!(
                !test.app.quit_requested(),
                "the app closes after the helper has started"
            );
            waiting_helper()
        });
        assert_eq!(setup, Some(test.setup()));
        assert!(told.is_empty(), "{told:?}");
        assert!(test.app.quit_requested());
        assert!(matches!(
            test.app.updates().view(),
            Some(UpdateView::Restart(_))
        ));
        test.app.updates().user_exits(false);
        assert_eq!(test.end(), None, "one helper is enough");
        assert!(test.setup().is_file(), "the helper reads it");
    }

    #[test]
    fn a_helper_that_cannot_be_started_is_told_and_leaves_the_app_open() {
        let test = TestApp::waiting("restart-no-helper");
        let told =
            crate::i18n::with_language("en", || test.restart(|_| bail!("powershell is blocked")));
        assert_eq!(told.len(), 1);
        assert!(told[0].contains("powershell is blocked"), "{told:?}");
        assert!(!test.app.quit_requested());
        assert_eq!(test.app.updates().view(), None);
        assert_eq!(test.quarantined(), 1);
    }

    #[test]
    fn a_setup_that_waits_is_installed_when_the_user_exits() {
        for hidden in [false, true] {
            let test = TestApp::waiting("exit");
            test.app.updates().user_exits(hidden);
            assert_eq!(test.end(), Some(hidden));
            assert!(test.setup().is_file(), "the helper reads it");
        }
        // The exit overtakes a restart that still checks the Setup.
        let test = TestApp::waiting("exit-restart");
        let staged = test.app.updates().begin_restart().unwrap();
        test.app.updates().user_exits(false);
        restart_with(&test.app, &staged, no_helper, |_| panic!("nothing to tell"));
        assert_eq!(test.end(), Some(false));
    }

    #[test]
    fn no_exit_but_the_user_s_installs() {
        use crate::model::Action;
        type Exit = fn(&TestApp);
        let exits: [(&str, Exit); 6] = [
            ("the process ends without an exit", |_| {}),
            ("another program asks for it", |test| {
                test.app.dispatch(Action::Quit).unwrap()
            }),
            ("Windows ends the session", |test| {
                test.app.updates().withdraw()
            }),
            ("another program asks before the user exits", |test| {
                test.app.dispatch(Action::Quit).unwrap();
                test.app.updates().user_exits(false);
            }),
            ("another program asks while the user exits", |test| {
                test.app.updates().user_exits(false);
                test.app.dispatch(Action::Quit).unwrap();
            }),
            (
                "another program asks once the app is shutting down",
                |test| {
                    test.app.updates().user_exits(false);
                    test.app.shutdown();
                    test.app.dispatch(Action::Quit).unwrap();
                },
            ),
        ];
        for (name, exit) in exits {
            let test = TestApp::waiting("exit-other");
            exit(&test);
            assert_eq!(test.end(), None, "{name}");
            assert!(test.setup().is_file(), "{name}: the next start finds it");
        }
    }

    #[test]
    fn a_helper_that_waits_is_ended_when_another_program_closes_the_app() {
        let test = TestApp::waiting("exit-helper");
        let mut helper = 0;
        test.restart(|_| {
            let child = waiting_helper()?;
            helper = child.id();
            Ok(child)
        });
        let running = |id: u32| {
            let list = std::process::Command::new("tasklist.exe")
                .args(["/nh", "/fi", &format!("PID eq {id}")])
                .output()
                .unwrap();
            String::from_utf8_lossy(&list.stdout).contains(&id.to_string())
        };
        assert!(running(helper));
        test.app.dispatch(crate::model::Action::Quit).unwrap();
        let limit = std::time::Instant::now() + Duration::from_secs(20);
        while running(helper) {
            assert!(std::time::Instant::now() < limit, "the helper is ended");
        }
    }

    #[test]
    fn a_shutdown_that_a_completion_action_asked_for_installs_nothing() {
        use crate::model::{Action, AddRequest, CompletionAction, DownloadKind};
        let server = crate::test_http::Server::start(crate::test_http::Config {
            size: 4096,
            ..Default::default()
        });
        for restart in [false, true] {
            let test = TestApp::waiting("exit-shutdown");
            let mut queue = test.app.snapshot().settings.queues.remove(0);
            queue.completion = CompletionAction::ShutdownComputer {
                countdown_seconds: 1,
            };
            test.app
                .dispatch(Action::UpdateQueuePolicy { queue })
                .unwrap();
            let request = AddRequest {
                url: server.url("/done.bin"),
                kind: DownloadKind::File,
                directory: Some(test.root.join("out")),
                ..Default::default()
            };
            test.app.dispatch(Action::Add { request }).unwrap();
            let limit = std::time::Instant::now() + Duration::from_secs(60);
            while !test.app.computer_shuts_down() {
                assert!(std::time::Instant::now() < limit, "Windows is asked");
                std::thread::sleep(Duration::from_millis(50));
            }
            if restart {
                assert!(test.restart(no_helper).is_empty());
                assert!(test.waits(), "the choice stays if Windows calls it off");
            } else {
                test.app.updates().user_exits(false);
                assert_eq!(test.end(), None);
            }
            assert!(test.setup().is_file());
        }
    }

    #[test]
    fn a_setup_that_changed_while_it_waited_is_moved_away_and_never_run() {
        type Change = fn(&Path);
        let changes: [(&str, Change, usize); 4] = [
            (
                "other bytes",
                |setup| {
                    let mut image = fs::read(setup).unwrap();
                    *image.last_mut().unwrap() ^= 1;
                    fs::write(setup, image).unwrap();
                },
                1,
            ),
            ("cut off", |setup| fs::write(setup, b"MZ").unwrap(), 1),
            (
                "longer",
                |setup| {
                    let mut image = fs::read(setup).unwrap();
                    image.push(0);
                    fs::write(setup, image).unwrap();
                },
                1,
            ),
            ("gone", |setup| fs::remove_file(setup).unwrap(), 0),
        ];
        for (name, change, moved) in changes {
            let test = TestApp::waiting("changed-restart");
            change(&test.setup());
            let told = test.restart(no_helper);
            assert_eq!(told.len(), 1, "{name}: the user is told");
            assert!(!test.app.quit_requested(), "{name}: the app stays open");
            assert_eq!(test.app.updates().view(), None, "{name}: nothing waits");
            assert!(!test.setup().exists(), "{name}");
            if moved == 1 {
                assert_eq!(test.quarantined(), 1, "{name}");
            }

            let test = TestApp::waiting("changed-exit");
            change(&test.setup());
            test.app.updates().user_exits(false);
            assert_eq!(test.end(), None, "{name}");
            assert!(!test.setup().exists(), "{name}");
            if moved == 1 {
                assert_eq!(test.quarantined(), 1, "{name}");
            }
        }
    }

    #[test]
    fn a_check_of_the_setup_that_does_not_end_does_not_hold_the_exit() {
        let test = TestApp::open("exit-slow");
        test.stage(16 * 1024 * 1024);
        test.app.updates().user_exits(false);
        test.app.shutdown();
        let mut started = false;
        install_on_exit_with(&test.app, Duration::ZERO, |_, _| {
            started = true;
            waiting_helper()
        });
        assert!(!started);
    }

    #[test]
    fn no_check_starts_while_an_update_is_on_its_way_or_waits() {
        // The guard is one for the process: another test may hold it for a moment.
        let acquired = |app: &crate::app::App| {
            (0..100).any(|_| {
                let free = acquire_check(app).is_some();
                if !free {
                    std::thread::sleep(Duration::from_millis(10));
                }
                free
            })
        };
        let test = TestApp::open("second-check");
        assert!(acquired(&test.app));
        test.app.updates().work(UpdateProgress {
            version: "9.9.9".into(),
            message: String::new(),
            downloaded: 0,
            total: None,
        });
        assert!(!acquired(&test.app), "it is downloaded");
        test.stage(MIN_SETUP_BYTES as usize);
        assert!(!acquired(&test.app), "it waits");
        assert!(test.waits(), "the check leaves it alone");
        test.app.updates().begin_restart().unwrap();
        assert!(!acquired(&test.app), "it is checked again");
        test.app.updates().end_restart(false);
        assert!(acquired(&test.app), "it is gone");
    }

    #[test]
    fn an_update_that_was_not_installed_waits_for_the_daily_check_to_be_offered_again() {
        let test = TestApp::waiting("offer-again");
        let now = chrono::Local::now().timestamp();
        let mut settings = test.app.snapshot().settings;
        settings.last_update_check = now;
        settings.skipped_update_version = Some("9.9.9".into());
        test.app.update_settings_quiet(settings).unwrap();
        forget_skip(&test.app, "9.9.8");
        let skipped = |app: &crate::app::App| app.snapshot().settings.skipped_update_version;
        assert_eq!(skipped(&test.app).as_deref(), Some("9.9.9"));
        forget_skip(&test.app, "9.9.9");
        assert_eq!(test.end(), None);

        let next = crate::app::App::open(AppPaths::new(test.root.clone()).unwrap()).unwrap();
        assert!(!test.setup().exists(), "the file moves into quarantine");
        assert_eq!(skipped(&next), None, "the check may offer it");
        assert_eq!(
            next.snapshot().settings.last_update_check,
            now,
            "the app still asks at most once a day"
        );
        next.shutdown();
    }

    /// A Setup that installs a program which notes its arguments in `asked.txt` and ends with
    /// `code`.
    fn setup_of_a_program_that_answers_with(root: &Path, code: u8) -> (PathBuf, String) {
        let new = root.join("new.cmd");
        fs::write(
            &new,
            format!(
                "@echo off\r\necho %*>> \"{}\"\r\nexit {code}\r\n",
                root.join("asked.txt").display()
            ),
        )
        .unwrap();
        let setup = root.join("Setup.cmd");
        fs::write(
            &setup,
            format!(
                "@echo off\r\ncopy /y \"{}\" \"{}\" >nul\r\nexit 0\r\n",
                new.display(),
                root.join("ssdownload.cmd").display()
            ),
        )
        .unwrap();
        let sha256 = hex::encode(Sha256::digest(fs::read(&setup).unwrap()));
        (setup, sha256)
    }

    #[test]
    fn an_update_installed_on_exit_leaves_the_app_closed() {
        let root = temp_root("helper-exit");
        let marker = root.join(INSTALL_FAILURE_MARKER);
        let (setup, sha256) = setup_of_a_program_that_answers_with(&root, 0);
        run_helper(&root, &setup, &sha256, &marker, false);
        assert_eq!(
            fs::read(root.join("ssdownload.cmd")).unwrap(),
            fs::read(root.join("new.cmd")).unwrap(),
            "the new program is there"
        );
        let asked = fs::read_to_string(root.join("asked.txt")).unwrap();
        assert_eq!(asked.trim_end(), "--version", "it is not opened");
        assert!(!root.join("reopened.txt").exists());
        assert!(!marker.exists());
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_failure_on_exit_opens_the_app_that_reports_it() {
        // A Setup that fails, and one whose program does not run.
        let failing = |root: &Path| {
            let setup = root.join("Setup.cmd");
            fs::write(&setup, "@echo off\r\nexit 5\r\n").unwrap();
            let sha256 = hex::encode(Sha256::digest(fs::read(&setup).unwrap()));
            (setup, sha256)
        };
        let broken = |root: &Path| setup_of_a_program_that_answers_with(root, 3);
        type Setup<'a> = &'a dyn Fn(&Path) -> (PathBuf, String);
        for (setup, reason) in [
            (&failing as Setup, "Setup exited with code 5"),
            (&broken, "ended with code 3"),
        ] {
            let root = temp_root("helper-exit-failure");
            let marker = root.join(INSTALL_FAILURE_MARKER);
            let (setup, sha256) = setup(&root);
            run_helper(&root, &setup, &sha256, &marker, false);
            assert!(wait_for_reopen(&root), "{reason}");
            let written = fs::read_to_string(&marker).unwrap();
            assert!(written.contains(reason), "{written}");
            fs::remove_dir_all(root).ok();
        }
    }

    #[test]
    fn a_setup_that_cannot_run_leaves_a_marker_and_the_app_is_reopened() {
        let root = temp_root("helper-missing");
        let marker = root.join(INSTALL_FAILURE_MARKER);
        let missing = root.join("SSDownload-9.9.9-Setup.exe");
        assert!(
            run_helper_and_wait_for_reopen(&root, &missing, &"0".repeat(64), &marker),
            "the existing application must be reopened after a failed installation"
        );
        let written: serde_json::Value =
            serde_json::from_slice(fs::read(&marker).expect("failure marker").as_slice()).unwrap();
        assert_eq!(written["version"], "9.9.9");
        assert!(
            written["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("SSDownload-9.9.9-Setup.exe"),
            "the reason must name the Setup that could not be opened: {written}"
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn helper_paths_with_typographic_quotes_reach_powershell_unchanged() {
        let root =
            PathBuf::from("C:\\Users\\Ali\u{2019}nin \u{2018}x\u{2019} \u{201A}y\u{201B} 'z'");
        let setup = root.join("SSDownload-9.9.9-Setup.exe");
        let script = install_helper_script(&InstallJob {
            pid: 1,
            setup: &setup,
            target: &root.join("ssdownload.exe"),
            arguments: OPEN_ARGUMENTS,
            hidden: false,
            sha256: &"0".repeat(64),
            marker: &root.join(INSTALL_FAILURE_MARKER),
            record: &root.join(HELPER_RECORD),
            version: "9.9.9",
            reopen: true,
        });
        let encode = |text: &str| {
            let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            STANDARD.encode(bytes)
        };
        // PowerShell's own parser decides: no syntax error, and the Setup path is one literal.
        let check = format!(
            "$text=[Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{script}')); \
             $expected=[Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{setup}')); \
             $tokens=$null; $errors=$null; \
             $ast=[System.Management.Automation.Language.Parser]::ParseInput($text,[ref]$tokens,[ref]$errors); \
             if ($errors.Count -gt 0) {{ exit 2 }}; \
             $values=$ast.FindAll({{ $args[0] -is [System.Management.Automation.Language.StringConstantExpressionAst] }}, $true) | ForEach-Object {{ $_.Value }}; \
             if ($values -cnotcontains $expected) {{ exit 3 }}; \
             exit 0",
            script = encode(&script),
            setup = encode(&setup.display().to_string()),
        );
        let status = helper_command(&check).status().expect("powershell starts");
        assert_eq!(status.code(), Some(0));
    }

    #[test]
    fn a_future_check_stamp_does_not_hold_back_the_daily_check() {
        let now = 1_800_000_000;
        assert!(checked_recently(now - 3600, now));
        assert!(!checked_recently(now - 25 * 3600, now));
        assert!(!checked_recently(0, now), "a profile that never checked");
        assert!(
            !checked_recently(now + 30 * 24 * 3600, now),
            "a stamp written by a clock that ran ahead"
        );
    }

    #[test]
    fn a_setup_that_exits_with_an_error_is_reported_with_its_exit_code() {
        let root = temp_root("helper-exit");
        let marker = root.join(INSTALL_FAILURE_MARKER);
        // `whoami /S` is an invalid invocation and exits non-zero, like a failed silent Setup.
        let setup = root.join("SSDownload-9.9.9-Setup.exe");
        let system = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        fs::copy(system.join(r"System32\whoami.exe"), &setup).unwrap();
        let sha256 = hex::encode(Sha256::digest(fs::read(&setup).unwrap()));
        assert!(run_helper_and_wait_for_reopen(
            &root, &setup, &sha256, &marker
        ));
        let written: serde_json::Value =
            serde_json::from_slice(fs::read(&marker).expect("failure marker").as_slice()).unwrap();
        let reason = written["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("Setup exited with code"), "{written}");
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_failed_install_of_a_version_that_runs_by_now_is_not_reported() {
        let root = temp_root("marker-installed");
        let paths = AppPaths::new(root.clone()).unwrap();
        let marker = root.join(INSTALL_FAILURE_MARKER);
        for version in [env!("CARGO_PKG_VERSION"), "0.0.1"] {
            fs::write(&marker, failure_text(version, "Setup exited with code 2")).unwrap();
            assert_eq!(take_install_failure(&paths), None, "{version}");
            assert!(!marker.exists(), "{version} is not asked about again");
        }
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_helper_marker_is_reported_once_and_moved_into_quarantine() {
        let root = temp_root("marker");
        let paths = AppPaths::new(root.clone()).unwrap();
        assert!(
            take_install_failure(&paths).is_none(),
            "no marker, no report"
        );
        let marker = root.join(INSTALL_FAILURE_MARKER);
        fs::write(
            &marker,
            "\u{feff}{\"version\":\"9.9.9\",\"reason\":\"Setup exited with code 2\"}",
        )
        .unwrap();
        let message = take_install_failure(&paths).expect("the marker is reported");
        assert!(
            message.contains("9.9.9") && message.contains("Setup exited with code 2"),
            "{message}"
        );
        assert!(!marker.exists(), "the marker moves out of the profile root");
        let quarantined = fs::read_dir(root.join("update-quarantine"))
            .unwrap()
            .flatten()
            .any(|folder| folder.path().join(INSTALL_FAILURE_MARKER).is_file());
        assert!(
            quarantined,
            "the marker is kept in quarantine, never deleted"
        );
        assert!(take_install_failure(&paths).is_none(), "reported only once");
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_failed_install_is_reported_without_claiming_that_the_app_was_restarted() {
        let root = temp_root("marker-text");
        let paths = AppPaths::new(root.clone()).unwrap();
        // What the helper writes when the application did not end in time: it was never closed.
        fs::write(
            root.join(INSTALL_FAILURE_MARKER),
            r#"{"version":"9.9.9","reason":"the process is not stopped in the specified time-out"}"#,
        )
        .unwrap();
        let message = crate::i18n::with_language("en", || take_install_failure(&paths)).unwrap();
        assert!(message.contains("time-out"), "{message}");
        assert!(!message.contains("restarted"), "{message}");
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn only_the_registered_install_folder_counts_as_the_installed_copy() {
        let installed = temp_root("installed");
        let portable = temp_root("portable");
        let respelled = PathBuf::from(format!("{}\\", installed.to_string_lossy().to_uppercase()));
        assert!(is_install_folder(&installed, Some(&installed)));
        assert!(
            is_install_folder(&installed, Some(&respelled)),
            "case and a trailing separator do not make a different folder"
        );
        assert!(!is_install_folder(&portable, Some(&installed)));
        assert!(
            !is_install_folder(&portable, None),
            "without an installer registration every copy is portable"
        );
        fs::remove_dir_all(installed).ok();
        fs::remove_dir_all(portable).ok();
    }

    #[test]
    fn a_copied_original_is_renamed_so_it_is_not_staged_again() {
        let root = temp_root("retire");
        let paths = AppPaths::new(root.clone()).unwrap();
        let staging = paths.base_dir.join("update-staging");
        fs::create_dir_all(&staging).unwrap();
        let setup = staging.join("SSDownload-9.9.9-Setup.exe");
        fs::write(&setup, b"staged installer").unwrap();
        retire_copied_original(&setup);
        assert!(
            !setup.exists(),
            "the original no longer carries a Setup name"
        );
        assert!(
            staging.join("SSDownload-9.9.9-Setup.exe.moved").is_file(),
            "the original is kept under a .moved name, not deleted"
        );
        assert!(
            reconcile_update_staging(&paths).unwrap().is_none(),
            "a .moved file is not a staged Setup, so nothing is copied again"
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn the_daily_gate_only_closes_when_the_feed_answered() {
        let manifest = UpdateManifest {
            version: "1.0.0".into(),
            url: "https://example.test/Setup.exe".into(),
            sha256: "0".repeat(64),
        };
        assert!(feed_answered(&Ok(manifest)));
        assert!(feed_answered(&Err(crate::error_codes::coded_default(
            crate::error_codes::UPD_002
        ))));
        assert!(
            !feed_answered(&Err(anyhow!("connection refused"))),
            "an unreachable feed must not use up the day"
        );
        assert!(!feed_answered(&Err(crate::error_codes::coded_default(
            crate::error_codes::UPD_001
        ))));
    }

    /// Serves `body` once to the first request on a loopback port and returns its base URL.
    fn serve_once(body: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut buffer = [0u8; 2048];
            let _ = stream.read(&mut buffer);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        });
        (format!("http://{address}/version.json"), server)
    }

    #[test]
    fn an_oversized_feed_document_is_reported_as_invalid_not_unreachable() {
        let (url, server) = serve_once(vec![b'x'; 4096]);
        let governor = NetworkGovernor::new(4);
        let error = fetch_document(&governor, &url, 1024, true)
            .expect_err("a document over the limit must be refused");
        let text = format!("{error:#}");
        assert!(
            text.contains(crate::error_codes::UPD_001.0),
            "an oversized feed must carry its registry code, got: {text}"
        );
        server.join().unwrap();
    }

    #[test]
    fn a_downloaded_setup_with_another_digest_is_refused_with_its_registry_code() {
        let (url, server) = serve_once(b"MZ this is not the signed installer".to_vec());
        let root = std::env::temp_dir().join(format!("ssdownload-digest-{}", uuid::Uuid::new_v4()));
        let manifest = UpdateManifest {
            version: "9.9.9".into(),
            url,
            sha256: "0".repeat(64),
        };
        let governor = NetworkGovernor::new(4);
        let error = download_setup(
            &manifest,
            &root.join("Setup.exe"),
            &governor,
            &mut |_, _| {},
            true,
        )
        .expect_err("a digest that differs from the signed feed is refused");
        assert_eq!(
            crate::error_codes::code_of(&error),
            Some(crate::error_codes::UPD_003),
            "{error:#}"
        );
        server.join().unwrap();
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_setup_download_that_stops_moving_is_given_up() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/Setup.exe", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 2048];
            let _ = stream.read(&mut buffer);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\nMZ");
            // Silent until the client gives up; the limit only ends a test that failed.
            let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
            let _ = stream.read(&mut buffer);
        });
        let root = temp_root("stalled");
        let error = download_setup(
            &UpdateManifest {
                version: "9.9.9".into(),
                url,
                sha256: "0".repeat(64),
            },
            &root.join("Setup.exe"),
            &NetworkGovernor::new(4),
            &mut |_, _| {},
            true,
        )
        .expect_err("the download never ends");
        server.join().unwrap();
        assert!(
            error
                .downcast_ref::<curl::Error>()
                .is_some_and(curl::Error::is_operation_timedout),
            "{error:#}"
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_secure_connection_the_update_cannot_make_is_shown_in_the_words_of_the_app() {
        let _guard = FEED_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        std::env::remove_var("SSDOWNLOAD_UPDATE_FEED");
        let governor = NetworkGovernor::new(4);
        let refused = crate::transfer::TlsFailure::Other.shown();

        let (url, server) = crate::test_http::tls_refuser();
        let error = fetch_document(&governor, &url, 1024, false)
            .expect_err("the handshake of the feed fails");
        server.join().unwrap();
        let text = format!("{error:#}");
        assert!(
            text.contains(&refused) && !text.to_lowercase().contains("schannel"),
            "the feed: {text}"
        );

        let (url, server) = crate::test_http::tls_refuser();
        let root = temp_root("tls-refused");
        let paths = AppPaths::new(root.clone()).unwrap();
        let outcome = run_update(
            &UpdateContext {
                paths: &paths,
                network: &governor,
                state: &UpdateState::default(),
                installed: true,
                dry_run: true,
            },
            &UpdateManifest {
                version: "9.9.9".into(),
                url,
                sha256: "0".repeat(64),
            },
        );
        server.join().unwrap();
        assert!(!outcome.success);
        assert!(
            outcome.message.contains(&refused)
                && !outcome.message.to_lowercase().contains("schannel"),
            "the download: {}",
            outcome.message
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn the_digest_mismatch_dialog_carries_the_registry_code_and_both_digests() {
        let expected = "a".repeat(64);
        let actual = "b".repeat(64);
        let folder = Path::new(r"C:\profile\update-quarantine\20260101-000000");
        let text = digest_mismatch_message(&expected, &actual, Some(folder));
        assert_eq!(
            crate::error_codes::from_text(&text),
            Some(crate::error_codes::UPD_003),
            "{text}"
        );
        assert!(text.contains(&expected) && text.contains(&actual), "{text}");
        assert!(text.contains(&folder.display().to_string()), "{text}");
        assert!(
            !digest_mismatch_message(&expected, &actual, None).contains("update-quarantine"),
            "a missing quarantine folder is not named"
        );
    }

    /// Runs a dry-run update whose Setup hashes to something other than the feed's digest and
    /// returns its outcome with the digest the file really has.
    fn refused_update(paths: &AppPaths) -> (UpdateOutcome, String) {
        let _guard = FEED_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let body = b"MZ this is not the signed installer".to_vec();
        let actual = hex::encode(Sha256::digest(&body));
        let (url, server) = serve_once(body);
        std::env::set_var("SSDOWNLOAD_UPDATE_FEED", "http://127.0.0.1:1");
        let manifest = UpdateManifest {
            version: "9.9.9".into(),
            url,
            sha256: "0".repeat(64),
        };
        let governor = NetworkGovernor::new(4);
        let outcome = run_update(
            &UpdateContext {
                paths,
                network: &governor,
                state: &UpdateState::default(),
                installed: true,
                dry_run: true,
            },
            &manifest,
        );
        std::env::remove_var("SSDOWNLOAD_UPDATE_FEED");
        server.join().unwrap();
        (outcome, actual)
    }

    #[test]
    fn a_refused_download_states_the_mismatch_and_names_the_quarantine_folder_once() {
        let root = temp_root("refused");
        let paths = AppPaths::new(root.clone()).unwrap();
        let (outcome, actual) = refused_update(&paths);

        assert!(!outcome.success);
        let folder = outcome.quarantine.clone().expect("the file was moved");
        assert!(folder.join("SSDownload-9.9.9-Setup.exe").is_file());
        let text = outcome.dialog_text();
        assert_eq!(
            crate::error_codes::from_text(&text),
            Some(crate::error_codes::UPD_003),
            "{text}"
        );
        assert_eq!(text.matches("SSD-UPD-003").count(), 1, "{text}");
        assert!(
            text.contains(&"0".repeat(64)) && text.contains(&actual),
            "{text}"
        );
        assert_eq!(
            text.matches(&folder.display().to_string()).count(),
            1,
            "the folder is named once: {text}"
        );
        // The file is complete and was moved only after the check, so neither a partial
        // download nor an announced move belongs in the statement.
        for stale in [
            "Kısmi",
            "partial",
            "indirilemedi",
            "could not be downloaded",
            "karantinaya taşındı",
            "moved to quarantine",
        ] {
            assert!(!text.contains(stale), "{stale:?} in: {text}");
        }
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_refused_download_that_could_not_be_moved_claims_no_folder() {
        let root = temp_root("refused-unmoved");
        let paths = AppPaths::new(root.clone()).unwrap();
        // A file where the quarantine root belongs makes every move fail.
        fs::write(root.join("update-quarantine"), b"not a folder").unwrap();
        let (outcome, actual) = refused_update(&paths);

        assert!(outcome.quarantine.is_none());
        let text = outcome.dialog_text();
        assert_eq!(
            crate::error_codes::from_text(&text),
            Some(crate::error_codes::UPD_003),
            "{text}"
        );
        assert!(
            text.contains(&"0".repeat(64)) && text.contains(&actual),
            "{text}"
        );
        for claim in [
            "taşındı",
            "moved",
            "update-quarantine",
            "Karantina klasörü",
            "Quarantine folder",
        ] {
            assert!(!text.contains(claim), "{claim:?} in: {text}");
        }
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_refused_update_check_does_not_release_the_running_one() {
        let owner = CheckInFlight::acquire().expect("the first check acquires the guard");
        // Two refused attempts: neither may construct a guard, because the temporary would be
        // dropped at once and clear the flag while `owner` is still running.
        assert!(
            CheckInFlight::acquire().is_none(),
            "a second check is refused"
        );
        assert!(
            CheckInFlight::acquire().is_none(),
            "a third check is refused"
        );
        drop(owner);
        assert!(
            CheckInFlight::acquire().is_some(),
            "the next check starts once the owner finishes"
        );
    }

    #[test]
    fn staged_setup_check_accepts_only_plausible_windows_images() {
        let root =
            std::env::temp_dir().join(format!("ssdownload-update-image-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let setup = root.join("SSDownload-1.4.2-Setup.exe");
        let mut image = vec![0u8; MIN_SETUP_BYTES as usize + 1024];
        image[..2].copy_from_slice(b"MZ");
        image[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        image[0x40..0x44].copy_from_slice(b"PE\0\0");
        fs::write(&setup, &image).unwrap();
        assert!(staged_setup_is_plausible(&setup));

        image[..2].copy_from_slice(b"<!");
        fs::write(&setup, &image).unwrap();
        assert!(
            !staged_setup_is_plausible(&setup),
            "PE imzası olmayan veri reddedilmeli"
        );

        fs::write(&setup, b"short").unwrap();
        assert!(
            !staged_setup_is_plausible(&setup),
            "aşırı küçük dosya reddedilmeli"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn staged_setups_move_into_one_quarantine_folder_and_foreign_files_stay() {
        let root = std::env::temp_dir().join(format!(
            "ssdownload-update-staging-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = AppPaths::new(root.clone()).unwrap();
        let staging = paths.base_dir.join("update-staging");
        fs::create_dir_all(&staging).unwrap();
        let setup = staging.join("SSDownload-1.4.2-Setup.exe");
        fs::write(&setup, b"staged installer").unwrap();
        let foreign = staging.join("notlar.txt");
        fs::write(&foreign, b"kullanici dosyasi").unwrap();

        let folder = reconcile_update_staging(&paths)
            .unwrap()
            .expect("karantina");
        assert_eq!(folder.file_name().unwrap().to_str().unwrap().len(), 15);
        assert!(folder.join("SSDownload-1.4.2-Setup.exe").is_file());
        assert!(!setup.exists());
        assert!(foreign.exists(), "yabancı dosya taşınmamalı");
        assert!(
            reconcile_update_staging(&paths).unwrap().is_none(),
            "ikinci açılışta taşınacak dosya kalmamalı"
        );

        fs::remove_dir_all(root).unwrap();
    }
}
