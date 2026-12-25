//! Durable publication journal and per-job output ownership.
use crate::{
    model::{Job, TransferResult},
    paths::AppPaths,
    secure,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::LazyLock,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
    Storage::FileSystem::*,
    System::SystemServices::FILE_SUPPORTS_OPEN_BY_FILE_ID,
};

/// The size and the time of the last write (in the 100 ns steps of a `FILETIME`) of a file. They
/// tell a file that was moved from another one on a volume that gives it a new index then.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Stamp {
    size: u64,
    written: u64,
    /// `written` as local time by the time zone and daylight saving of the moment it was read; 0
    /// in a journal that has none.
    #[serde(default)]
    local: u64,
}
impl Stamp {
    /// FAT keeps local time in steps of two seconds: with another time zone or daylight saving
    /// it reports another `written`, but the same `local`. Other volumes keep `written`.
    fn matches(self, other: Self) -> bool {
        const STEP: u64 = 2 * 10_000_000;
        let near = |left: u64, right: u64| left.abs_diff(right) <= STEP;
        self.size == other.size
            && (near(self.written, other.written) || near(self.local, other.local))
    }
}
/// A file or folder as its volume reports it now.
struct Found {
    /// The serial number of the volume and the file index.
    identity: [u32; 3],
    stamp: Stamp,
    /// Whether the index belongs to the file for as long as it exists. FAT and exFAT derive it
    /// from the place of the folder entry, so a move changes it.
    lasting: bool,
}
#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    relative: PathBuf,
    identity: [u32; 3],
    #[serde(default)]
    stamp: Option<Stamp>,
}
impl Entry {
    /// Whether the file at `path` is the one the journal names.
    fn is_at(&self, path: &Path) -> Result<bool> {
        let found = look(path)?;
        Ok(match self.stamp {
            Some(stamp) if !found.lasting => {
                found.identity[0] == self.identity[0] && stamp.matches(found.stamp)
            }
            _ => found.identity == self.identity,
        })
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    owner: String,
    source: PathBuf,
    target: PathBuf,
    identity: [u32; 3],
    /// A journal of version 1.12.1 has none.
    #[serde(default)]
    stamp: Option<Stamp>,
    bytes: u64,
    directory: bool,
    files: Vec<Entry>,
    /// The note of the download, for a file that is found published or is moved later.
    #[serde(default)]
    warning: Option<String>,
}
impl Receipt {
    /// Whether the file or folder at `path` is the one the journal names.
    fn is_at(&self, path: &Path) -> Result<bool> {
        let found = look(path)?;
        if found.lasting {
            return Ok(found.identity == self.identity);
        }
        let alike = if self.directory {
            // Its files are compared one by one.
            self.files
                .iter()
                .any(|entry| path.join(&entry.relative).exists())
        } else {
            match self.stamp {
                Some(stamp) => stamp.matches(found.stamp),
                None => found.stamp.size == self.bytes,
            }
        };
        Ok(alike && found.identity[0] == self.identity[0])
    }

    /// Whether the file or folder at `path`, for which `is_at` holds, may be deleted: a file that
    /// only its size names can be another. So can one in a folder where an index does not last,
    /// unless all its files are there and have their size together.
    fn is_proven_at(&self, path: &Path) -> Result<bool> {
        if self.stamp.is_some() {
            return Ok(true);
        }
        let found = look(path)?;
        if !self.directory {
            return Ok(found.identity == self.identity);
        }
        let size = |entry: &Entry| Some(fs::metadata(path.join(&entry.relative)).ok()?.len());
        Ok(found.lasting || self.files.iter().map(size).sum::<Option<u64>>() == Some(self.bytes))
    }
}
fn wide(path: &Path) -> Vec<u16> {
    crate::winpath::wide_long(path)
}
fn receipt_path(paths: &AppPaths, id: &str) -> Result<PathBuf> {
    uuid::Uuid::parse_str(id).context(crate::i18n::ui(
        "İş kimliği geçersiz",
        "The job id is invalid",
    ))?;
    Ok(paths
        .base_dir
        .join("completions")
        .join(format!("{id}.json")))
}
fn look(path: &Path) -> Result<Found> {
    reject_link(path)?;
    unsafe {
        let handle = CreateFileW(
            wide(path).as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        let ok = GetFileInformationByHandle(handle, &mut info);
        let error = std::io::Error::last_os_error();
        let mut flags = 0u32;
        let described = GetVolumeInformationByHandleW(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        );
        CloseHandle(handle);
        if ok == 0 {
            return Err(error.into());
        }
        let joined = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
        let written = info.ftLastWriteTime;
        // A time that has no local one stays as it is.
        let mut local = written;
        FileTimeToLocalFileTime(&written, &mut local);
        let found = Found {
            identity: [
                info.dwVolumeSerialNumber,
                info.nFileIndexHigh,
                info.nFileIndexLow,
            ],
            stamp: Stamp {
                size: joined(info.nFileSizeHigh, info.nFileSizeLow),
                written: joined(written.dwHighDateTime, written.dwLowDateTime),
                local: joined(local.dwHighDateTime, local.dwLowDateTime),
            },
            lasting: described != 0 && flags & FILE_SUPPORTS_OPEN_BY_FILE_ID != 0,
        };
        #[cfg(test)]
        let found = tests::as_on_fat(path, tests::as_in_a_share(path, found));
        Ok(found)
    }
}
/// Makes a new file in `folder` that is gone when its handle closes.
fn probe(folder: &Path, name: &str) -> std::io::Result<fs::File> {
    #[cfg(test)]
    if tests::is_write_protected(folder) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .access_mode(DELETE)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(folder.join(name))
}
fn probe_name() -> String {
    format!(".ssdownload-{}.tmp", uuid::Uuid::new_v4())
}
/// Whether two folders are really two: a new file in one of them is not in the other. Neither
/// paths nor identities tell, because a server can show a folder in several shares, each with a
/// serial number of its own. One of the folders may be write-protected, also when they are the same
/// one: a share can refuse what another share of its folder allows.
pub(crate) fn are_apart(left: &Path, right: &Path) -> std::io::Result<bool> {
    let name = probe_name();
    let (_probe, other) = match probe(left, &name) {
        Ok(probe) => (probe, right),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(error),
        Err(_) => (probe(right, &name)?, left),
    };
    match probe(other, &name) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(_) => match fs::symlink_metadata(other.join(&name)) {
            Ok(_) => Ok(false),
            // Any other error, a folder that is not there included, tells nothing about the file.
            Err(error)
                if error.raw_os_error()
                    == Some(windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND as i32) =>
            {
                Ok(true)
            }
            Err(error) => Err(error),
        },
    }
}
fn reject_link(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        bail!(
            "{}",
            crate::i18n::ui_format!(
                "Dosya yolu yönlendirme içeriyor: {0}",
                "The file path contains a redirection: {0}",
                path.display()
            )
        );
    }
    Ok(())
}
/// `reject_link` for a folder that may be removed meanwhile: `cleanup_work` of another job takes
/// the folders it leaves empty, so a path that vanishes between a look and the check is absent.
fn reject_link_if_present(path: &Path) -> Result<()> {
    match reject_link(path) {
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(())
        }
        other => other,
    }
}
/// Creates `temp` and fills it; a failed fill removes the partial file.
fn write_temp(temp: &Path, fill: impl FnOnce(&mut fs::File) -> std::io::Result<()>) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(temp)?;
    let filled = fill(&mut file);
    drop(file);
    if let Err(error) = filled {
        let _ = fs::remove_file(temp);
        return Err(error.into());
    }
    Ok(())
}
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context(crate::i18n::ui(
        "Kayıt klasörü eksik",
        "The record folder is missing",
    ))?;
    fs::create_dir_all(parent)?;
    // Rust filesystem calls support long paths, but raw Win32 calls require
    // the extended-length prefix for both sides of the atomic replacement.
    let parent = crate::winpath::resolved(parent)?;
    let path = parent.join(path.file_name().context(crate::i18n::ui(
        "Kayıt dosya adı eksik",
        "Record filename is missing",
    ))?);
    let temp = parent.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    write_temp(&temp, |file| {
        file.write_all(bytes)?;
        file.sync_all()
    })?;
    move_patiently(
        &temp,
        &path,
        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
    )
    .map_err(|error| {
        let _ = fs::remove_file(&temp);
        error.into()
    })
}
/// `MoveFileExW` that waits for a scanner or indexer to let go.
fn move_patiently(from: &Path, to: &Path, flags: MOVE_FILE_FLAGS) -> std::io::Result<()> {
    let mut attempt = 0u32;
    loop {
        if unsafe { MoveFileExW(wide(from).as_ptr(), wide(to).as_ptr(), flags) } != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if attempt >= crate::output::LOCK_RETRIES || !crate::output::is_transient_lock(&error) {
            return Err(error);
        }
        attempt += 1;
        std::thread::sleep(crate::output::LOCK_RETRY_STEP * attempt);
    }
}
fn read_receipt(paths: &AppPaths, id: &str) -> Result<Option<Receipt>> {
    let path = receipt_path(paths, id)?;
    if !path.exists() {
        return Ok(None);
    }
    let value: Receipt = serde_json::from_str(&secure::unseal(&fs::read_to_string(path)?)?)?;
    if value.owner != id {
        bail!(
            "{}",
            crate::i18n::ui(
                "Tamamlama kaydının sahibi eşleşmiyor",
                "The completion record owner does not match"
            )
        );
    }
    Ok(Some(value))
}
pub(crate) fn recovered(paths: &AppPaths, id: &str) -> Result<Option<TransferResult>> {
    let Some(value) = read_receipt(paths, id)? else {
        return Ok(None);
    };
    if value.target.exists() && value.is_at(&value.target)? {
        for entry in &value.files {
            if !entry.is_at(&value.target.join(&entry.relative))? {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Tamamlanan playlist dosyası değişmiş",
                        "The completed playlist file has changed"
                    )
                );
            }
        }
        return Ok(Some(TransferResult {
            path: value.target,
            bytes: value.bytes,
            warning: value.warning,
        }));
    }
    if value.source.exists() && !value.target.exists() && value.is_at(&value.source)? {
        let _lock = crate::output::OutputLock::acquire(&value.target)?;
        move_patiently(&value.source, &value.target, MOVEFILE_WRITE_THROUGH)?;
        return recovered(paths, id);
    }
    if !value.source.exists() {
        bail!("{}", crate::i18n::ui("Tamamlama kaydındaki dosya kayıp/değişmiş; otomatik yeniden indirme durduruldu", "The file in the completion record is missing or changed; automatic re-download was stopped"));
    }
    Ok(None)
}
/// Holds the random id of a profile, in its folder.
const PROFILE_ID_FILE: &str = "profile-id";

/// The profile whose job made a claim. It stands, sealed, in a stream of its own beside the
/// content of the marker, which is the job's id alone. A claim without it (from version 1.12.1,
/// or on a volume without streams) belongs to a profile that may still be there.
#[derive(Serialize, Deserialize)]
struct Claimant {
    computer: String,
    /// The serial number of the volume that holds `profile`.
    volume: u32,
    profile: PathBuf,
    id: String,
}
impl Claimant {
    fn of(profile: &Path) -> Option<Self> {
        let path = profile.join(PROFILE_ID_FILE);
        let id = match fs::read_to_string(&path) {
            Ok(id) => id,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let id = uuid::Uuid::new_v4().to_string();
                write_temp(&path, |file| {
                    file.write_all(id.as_bytes())?;
                    file.sync_all()
                })
                .ok()?;
                id
            }
            Err(_) => return None,
        };
        Some(Self {
            computer: computer_name()?,
            volume: look(profile).ok()?.identity[0],
            profile: profile.to_owned(),
            id,
        })
    }
    /// The profile of this process. A test build names none: its tests share one process and
    /// delete the profiles they make.
    fn own() -> Option<&'static Self> {
        static OWN: LazyLock<Option<Claimant>> =
            LazyLock::new(|| Claimant::of(crate::paths::active_base()?));
        if cfg!(test) {
            return None;
        }
        OWN.as_ref()
    }
    fn read(marker: &Path) -> Option<Self> {
        let sealed = fs::read_to_string(Self::stream(marker)).ok()?;
        serde_json::from_str(&secure::unseal(&sealed).ok()?).ok()
    }
    fn write(&self, marker: &Path) -> Result<()> {
        let sealed = secure::seal(serde_json::to_string(self)?)?;
        Ok(fs::write(Self::stream(marker), sealed)?)
    }
    fn stream(marker: &Path) -> PathBuf {
        let mut name = marker.as_os_str().to_os_string();
        name.push(":profile");
        PathBuf::from(name)
    }
    /// Whether the profile that made the claim `marker` was deleted: its volume is here, in this
    /// computer, and at its place is no profile, or another one that was made after the claim. A
    /// drive that is not connected, a folder this user may not read and any other doubt leave
    /// the claim standing.
    fn is_gone(&self, marker: &Path, own: Option<&Self>) -> bool {
        let here = computer_name().as_ref() == Some(&self.computer)
            && match self.profile.ancestors().last().map(look) {
                Some(Ok(root)) => root.identity[0] == self.volume,
                _ => false,
            };
        if !here || own.is_some_and(|own| own.id == self.id) {
            return false;
        }
        let missing = |error: std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
        let queue = fs::symlink_metadata(self.profile.join(crate::paths::DATABASE_FILE))
            .and_then(|queue| queue.created());
        match fs::read_to_string(self.profile.join(PROFILE_ID_FILE)) {
            Ok(id) if id == self.id => false,
            Ok(_) => {
                // An id that was lost is made anew, but then the queue is older than the claim.
                let claimed = fs::symlink_metadata(marker).and_then(|marker| marker.modified());
                queue.is_ok_and(|queue| claimed.is_ok_and(|claimed| queue > claimed))
            }
            Err(error) => missing(error) && queue.is_err_and(missing),
        }
    }
}
fn computer_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}
/// Whether the claim `marker` is left from a profile that was deleted.
fn is_stale(marker: &Path, own: Option<&Claimant>) -> bool {
    Claimant::read(marker).is_some_and(|claimant| claimant.is_gone(marker, own))
}
/// Whether a job holds the output name `path`.
pub(crate) fn is_claimed(path: &Path) -> bool {
    let marker = claim_path(path);
    marker.exists() && !is_stale(&marker, Claimant::own())
}
/// Reserves the output name `path` for the job `id`. Only the claim of a profile that was deleted
/// gives way.
pub(crate) fn claim(path: &Path, id: &str) -> Result<()> {
    claim_for(path, id, Claimant::own())
}
fn claim_for(path: &Path, id: &str, own: Option<&Claimant>) -> Result<()> {
    let marker = claim_path(path);
    let made = write_temp(&marker, |file| {
        file.write_all(id.as_bytes())?;
        file.sync_all()
    });
    if let Err(error) = made {
        if !is_taken(&error) {
            return Err(error.context(crate::i18n::ui(
                "Hedef adı ayrılamadı; klasör erişimini kontrol edin",
                "The target name could not be reserved; check folder access",
            )));
        }
        if take_over(&marker, id, own) {
            return Ok(());
        }
        return Err(error.context(crate::i18n::ui(
            "Bu çıktı adı başka bir iş için ayrılmış",
            "This output name is reserved for another job",
        )));
    }
    if let Some(own) = own {
        // Without it the claim is one of version 1.12.1: nobody takes it over.
        let _ = own.write(&marker);
    }
    unsafe {
        SetFileAttributesW(wide(&marker).as_ptr(), FILE_ATTRIBUTE_HIDDEN);
    }
    Ok(())
}
/// Whether `claim` failed because the name is taken.
pub(crate) fn is_taken(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists)
}
/// Makes the claim of a deleted profile the claim of the job `id`. Nobody else can open the
/// marker meanwhile, so of two jobs that want it one gets it.
fn take_over(marker: &Path, id: &str, own: Option<&Claimant>) -> bool {
    let held = OpenOptions::new().write(true).share_mode(0).open(marker);
    let Ok(mut file) = held else {
        return false;
    };
    if !is_stale(marker, own) {
        return false;
    }
    let named = match own {
        Some(own) => own.write(marker).is_ok(),
        None => fs::remove_file(Claimant::stream(marker)).is_ok(),
    };
    named
        && file
            .write_all(id.as_bytes())
            .and_then(|()| file.set_len(id.len() as u64))
            .and_then(|()| file.sync_all())
            .is_ok()
}
pub(crate) fn claim_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".ssdownload.claim");
    PathBuf::from(name)
}
pub(crate) fn release(path: &Path, id: &str) -> Result<()> {
    let marker = claim_path(path);
    if !marker.exists() {
        return Ok(());
    }
    if fs::read_to_string(&marker)? != id {
        bail!(
            "{}",
            crate::i18n::ui(
                "Çıktı rezervasyonu başka bir işe ait",
                "The output reservation belongs to another job"
            )
        )
    }
    fs::remove_file(marker)?;
    Ok(())
}
fn folder_of(output: &Path) -> &Path {
    output.parent().unwrap_or_else(|| Path::new("."))
}
/// Whether two outputs have the same claim. Two that cannot be told apart count as one.
fn share_a_claim(left: &Path, right: &Path) -> bool {
    left == right
        || (left.file_name() == right.file_name()
            && !are_apart(folder_of(left), folder_of(right)).unwrap_or(false))
}
pub(crate) fn work_dir(output: &Path, id: &str) -> PathBuf {
    folder_of(output)
        .join(".ssdownload-work")
        .join("jobs")
        .join(id)
}
/// `fs::create_dir_all` for a folder below `.ssdownload-work`. `cleanup_work` of another job in
/// the folder removes the folders it leaves empty, so a level that vanishes while the path is
/// being created is created again.
pub(crate) fn create_work_dirs(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path).or_else(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            fs::create_dir_all(path)
        } else {
            Err(error)
        }
    })
}
pub(crate) fn prepare_work(job: &Job) -> Result<PathBuf> {
    let path = job.work_dir.as_ref().context(crate::i18n::ui(
        "İş çalışma klasörü eksik",
        "The job work folder is missing",
    ))?;
    for ancestor in path.ancestors().take(3) {
        reject_link_if_present(ancestor)?;
    }
    let marker = path.join(".job");
    if path.exists() {
        reject_link(path)?;
        match fs::read_to_string(&marker) {
            Ok(owner) if owner == job.id => {}
            Ok(_) => bail!(
                "{}",
                crate::i18n::ui(
                    "Çalışma dosyaları başka bir işe ait",
                    "The work files belong to another job"
                )
            ),
            // A crash between creating the folder and writing its marker leaves an empty
            // folder; nothing in it can belong to another job, so it is adopted. A folder
            // with content but no marker stays untouched.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if fs::read_dir(path)?.next().is_some() {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Çalışma klasörünün sahipliği kanıtlanamadı; dosyalar korundu",
                            "Ownership of the work folder could not be proven; files were kept"
                        )
                    )
                }
                atomic_write(&marker, job.id.as_bytes())?;
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        create_work_dirs(path)?;
        atomic_write(&marker, job.id.as_bytes())?;
    }
    hide_work_root(path)?;
    Ok(path.join(job.path.file_name().context(crate::i18n::ui(
        "Dosya adı eksik",
        "The file name is missing",
    ))?))
}
/// Hides the `.ssdownload-work` folder that holds the work folder `work`.
fn hide_work_root(work: &Path) -> Result<()> {
    if let Some(root) = work.ancestors().nth(2) {
        let attributes = fs::symlink_metadata(root)?.file_attributes();
        unsafe {
            SetFileAttributesW(wide(root).as_ptr(), attributes | FILE_ATTRIBUTE_HIDDEN);
        }
    }
    Ok(())
}
fn inventory(root: &Path, path: &Path, entries: &mut Vec<Entry>) -> Result<()> {
    reject_link(path)?;
    if path.is_dir() {
        for child in fs::read_dir(path)? {
            inventory(root, &child?.path(), entries)?;
        }
    } else {
        let found = look(path)?;
        entries.push(Entry {
            relative: path.strip_prefix(root)?.to_owned(),
            identity: found.identity,
            stamp: Some(found.stamp),
        });
    }
    Ok(())
}
pub(crate) fn publish(
    paths: &AppPaths,
    job: &Job,
    result: TransferResult,
) -> Result<TransferResult> {
    let folder = job.path.parent().context(crate::i18n::ui(
        "Hedef klasör eksik",
        "The target folder is missing",
    ))?;
    publish_in(paths, job, folder, result)
}
/// Publishes the finished `result` of `job` in `folder`, which is on the drive of the result.
pub(crate) fn publish_in(
    paths: &AppPaths,
    job: &Job,
    folder: &Path,
    result: TransferResult,
) -> Result<TransferResult> {
    let mut entries = Vec::new();
    let directory = result.path.is_dir();
    if directory {
        inventory(&result.path, &result.path, &mut entries)?;
    }
    let desired = folder.join(result.path.file_name().context(crate::i18n::ui(
        "Çıktı adı eksik",
        "The output name is missing",
    ))?);
    let found = look(&result.path)?;
    for index in 0..10000 {
        let target = if index == 0 {
            desired.clone()
        } else {
            crate::output::numbered(&desired, index)
        };
        if target.exists() {
            continue;
        }
        let marker = claim_path(&target);
        let ours = fs::read_to_string(&marker)
            .map(|s| s == job.id)
            .unwrap_or(false);
        if !ours {
            match claim(&target, &job.id) {
                Ok(()) => {}
                Err(error) if is_taken(&error) => continue,
                // No other name helps in a folder that takes no file.
                Err(error) => return Err(error),
            }
        }
        let receipt = Receipt {
            owner: job.id.clone(),
            source: result.path.clone(),
            target: target.clone(),
            identity: found.identity,
            stamp: Some(found.stamp),
            bytes: result.bytes,
            directory,
            files: entries.clone(),
            warning: result.warning.clone(),
        };
        // The target of an earlier try that failed to move the file. The journal below replaces
        // it, so nothing would release its claim.
        let earlier = read_receipt(paths, &job.id)
            .ok()
            .flatten()
            .map(|earlier| earlier.target)
            .filter(|earlier| !share_a_claim(earlier, &target));
        atomic_write(
            &receipt_path(paths, &job.id)?,
            secure::seal(serde_json::to_string(&receipt)?)?.as_bytes(),
        )?;
        if let Some(earlier) = earlier {
            let _ = release(&earlier, &job.id);
        }
        let Err(error) = move_patiently(&result.path, &target, MOVEFILE_WRITE_THROUGH) else {
            return Ok(TransferResult {
                path: target,
                bytes: result.bytes,
                warning: result.warning,
            });
        };
        if !target.exists() {
            // The journal names this target; the claim keeps the name for the retry in `recovered`.
            return Err(error).context(crate::i18n::ui(
                "Son dosya taşınamadı",
                "The final file could not be moved",
            ));
        }
        release(&target, &job.id)?;
    }
    bail!(
        "{}",
        crate::i18n::ui("Boş çıktı adı bulunamadı", "No free output name was found")
    )
}
/// Names in a work folder that are not a download's result: the owner marker, temporaries of
/// `atomic_write`, the media workspace, the transfer's part, state and segment files, the
/// output a browser transfer stages while it remuxes. The `browser-transfer` folder and its
/// `browser-transfer-previous-<uuid>` archives are none of them: they keep
/// `finished_result` from finding one.
fn is_work_artifact(name: &str) -> bool {
    name == ".job"
        || name == ".ssdownload-work"
        || (name.starts_with('.') && name.ends_with(".tmp"))
        || name.contains(".ssdownload.")
        || name.starts_with(".browser-mux-")
}

/// `name` in lower case without the number that `output::numbered` adds: `Movie (2)` is `movie`.
fn without_number(name: &str) -> String {
    let name = name.to_lowercase();
    match name
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
    {
        Some((base, number))
            if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) =>
        {
            base.to_owned()
        }
        _ => name,
    }
}

/// The name of a file without its extension and without its number: `Movie (2).mkv` and
/// `movie.mp4` have the same stem.
fn result_stem(name: &str) -> String {
    let path = crate::output::without_real_extension(Path::new(name));
    without_number(&path.to_string_lossy())
}

/// Whether the downloader of `job` can leave a file called `name` as its result. When the
/// request fixes the file's name, that is the job's name, numbered, or with the extension of
/// the media container; otherwise the server names the file.
fn is_possible_result(job: &Job, name: &str) -> bool {
    job.request.filename.is_none()
        || job.path.file_name().is_some_and(|own| {
            let own = own.to_string_lossy();
            let stem = result_stem(name);
            // The last dot of a title without an extension ("Talk v2.0") reads as an extension, but
            // the container's extension is added to the whole name ("Talk v2.0.mp4"), and a folder
            // has none.
            stem == result_stem(&own)
                || stem == without_number(&own)
                || without_number(name) == result_stem(&own)
        })
}

/// The finished result of a download that stopped before `publish` wrote its journal entry, for the
/// caller to publish. A download first moves its result out of its part files into the work folder
/// (`output::publish`) and `publish` journals and moves it on; between the two nothing names the
/// result, `recovered` finds nothing and the download would start over. The result is the one
/// regular file of the work folder that the job's downloader can have left (`is_possible_result`)
/// and that is not an artifact of the transfer. There is none when the folder holds anything else,
/// a folder included, except the folder of a live recording that is saved in several files: that
/// one cannot be downloaded again. The `browser-transfer` folder is no result: its receiver puts
/// the file in the work folder first and verifies it after, so a file beside the folder may have
/// failed that verification. So is a `browser-transfer-previous-<uuid>` archive: a restart archives the folder
/// before it moves the earlier output into it, so a file beside an archive can be the output the
/// restart discards. The caller has checked the folder with `prepare_work`.
pub(crate) fn finished_result(job: &Job) -> Result<Option<TransferResult>> {
    let Some(work) = &job.work_dir else {
        return Ok(None);
    };
    let mut finished = None;
    for entry in fs::read_dir(work)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_work_artifact(&name) {
            continue;
        }
        let kind = entry.file_type()?;
        let recording = job.live && kind.is_dir() && !name.starts_with("browser-transfer");
        if !(kind.is_file() || recording)
            || !is_possible_result(job, &name)
            || finished.replace(entry.path()).is_some()
        {
            return Ok(None);
        }
    }
    let Some(path) = finished else {
        return Ok(None);
    };
    reject_link(&path)?;
    let mut bytes = fs::metadata(&path)?.len();
    if path.is_dir() {
        let mut files = Vec::new();
        inventory(&path, &path, &mut files)?;
        let sizes = files
            .iter()
            .map(|file| fs::metadata(path.join(&file.relative)));
        bytes = sizes.map(|file| file.map_or(0, |file| file.len())).sum();
    }
    Ok(Some(TransferResult {
        path,
        bytes,
        warning: None,
    }))
}

pub(crate) fn cleanup_work(job: &Job) -> Result<()> {
    match &job.work_dir {
        Some(path) => clean_work_dir(path, &job.id, true),
        None => Ok(()),
    }
}
/// Removes the work folder `path` of the job `id`, and the folders around it that this empties.
/// One that holds all files of the job, and what a source renewal archived beside it, go only when
/// they are `spare`.
fn clean_work_dir(path: &Path, id: &str, spare: bool) -> Result<()> {
    if path.exists() {
        reject_link(path)?;
        // A crash before the marker was written leaves an empty folder, which is nobody else's.
        let owned = match fs::read_to_string(path.join(".job")) {
            Ok(owner) if owner == id && !spare => bail!("{}", away_text()),
            Ok(owner) => owner.strip_prefix(ARRIVING).unwrap_or(&owner) == id,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::read_dir(path)?.next().is_none()
            }
            Err(error) => return Err(error.into()),
        };
        if !owned {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Çalışma klasörü sahipliği doğrulanamadı",
                    "Work folder ownership could not be verified"
                )
            )
        }
        let mut entries = Vec::new();
        inventory(path, path, &mut entries)?;
        fs::remove_dir_all(path)?;
    }
    let root = path.ancestors().nth(2).filter(|root| {
        root.file_name()
            .is_some_and(|name| name == ".ssdownload-work")
    });
    // A source renewal that restarted the download moved the previous parts here
    // (see `archive_refresh_artifacts`); nothing else ever deletes them.
    if let Some(archives) = path
        .ancestors()
        .nth(2)
        .map(|root| root.join("refresh-archives").join(id))
        .filter(|archives| spare && archives.exists())
    {
        reject_link(&archives)?;
        fs::remove_dir_all(archives)?;
    }
    // The folders of the other jobs and the media workspaces keep theirs: removing a folder that
    // is not empty fails and is left as it is.
    if let Some(root) = root {
        for folder in [
            root.join("refresh-archives"),
            root.join("jobs"),
            root.to_path_buf(),
        ] {
            let _ = fs::remove_dir(folder);
        }
    }
    Ok(())
}
pub(crate) fn remove(paths: &AppPaths, job: &Job, delete_final: bool) -> Result<()> {
    if delete_final {
        if let Some(receipt) = read_receipt(paths, &job.id)? {
            if receipt.target.exists() {
                if !receipt.is_at(&receipt.target)? {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Son dosya değişmiş; silinmedi",
                            "The final file has changed; it was not deleted"
                        )
                    )
                }
                if !receipt.is_proven_at(&receipt.target)? {
                    bail!(unproven_text());
                }
                if receipt.directory {
                    for entry in &receipt.files {
                        let file = receipt.target.join(&entry.relative);
                        if !file.exists() {
                            continue;
                        }
                        if !entry.is_at(&file)? {
                            bail!(
                                "{}",
                                crate::i18n::ui(
                                    "Playlist dosyası değişmiş; silinmedi",
                                    "The playlist file has changed; it was not deleted"
                                )
                            )
                        }
                        fs::remove_file(file)?;
                    }
                    fs::remove_dir(&receipt.target).context(crate::i18n::ui(
                        "Klasörde başka dosyalar var; klasör korundu",
                        "The folder contains other files; it was kept",
                    ))?;
                } else {
                    fs::remove_file(&receipt.target)?;
                }
            }
        } else if job.path.exists()
            && (job.state == crate::model::JobState::Completed || job.legacy_completed)
        {
            reject_link(&job.path)?;
            if job.path.is_dir() {
                bail!("{}", crate::i18n::ui("Eski playlist'in sahiplik kaydı yok; klasörden elle silin", "The old playlist has no ownership record; delete it from the folder manually"))
            }
            fs::remove_file(&job.path)?;
        }
    }
    cleanup_work(job)?;
    release_names(paths, job)?;
    end_move(paths, &job.id, None)?;
    // Without the job nothing comes back to what is on a drive that is away.
    match fs::remove_file(move_path(paths, &job.id)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}
/// Said of a file that has the place and the size of the finished one and nothing that proves it:
/// a record of version 1.12.1 has only the index, which a move on FAT and exFAT changes.
fn unproven_text() -> &'static str {
    crate::i18n::ui(
        "Bu dosyanın uygulamanın indirdiği dosya olduğu kanıtlanamıyor; silinmedi. Dosyayı kendiniz silebilirsiniz",
        "The app cannot prove that this is the file it downloaded, so it was not deleted; you can delete it yourself",
    )
}
pub(crate) fn acknowledge(paths: &AppPaths, job: &Job) -> Result<()> {
    release_names(paths, job)?;
    cleanup_work(job)?;
    end_move(paths, &job.id, None)
}

/// Frees every name that a job has reserved.
fn release_names(paths: &AppPaths, job: &Job) -> Result<()> {
    if let Some(path) = &job.claim {
        release_own(path, &job.id)?;
    }
    release_own(&job.path, &job.id)?;
    if let Some(receipt) = read_receipt(paths, &job.id)? {
        release_own(&receipt.target, &job.id)?;
    }
    Ok(())
}

/// Frees a name unless another job holds it: a file published under another name frees the
/// reserved one, which the next job can take.
fn release_own(path: &Path, id: &str) -> Result<()> {
    match fs::read_to_string(claim_path(path)) {
        Ok(owner) if owner != id => Ok(()),
        _ => release(path, id),
    }
}

/// The files the job `id` has published at `path`: the one there, or each file of a playlist.
pub(crate) fn published_files(paths: &AppPaths, id: &str, path: &Path) -> Vec<PathBuf> {
    if path.is_file() {
        return vec![path.to_path_buf()];
    }
    let Ok(Some(receipt)) = read_receipt(paths, id) else {
        return Vec::new();
    };
    let mut files = receipt
        .files
        .iter()
        .map(|entry| path.join(&entry.relative))
        .collect::<Vec<_>>();
    files.sort();
    files
}

/// A change of the folder of a job that goes on elsewhere. The record stands from before the work
/// folder moves until the job is saved in the place that holds it.
#[derive(Serialize, Deserialize)]
struct FolderMove {
    owner: String,
    /// The output of the job before the change and after it.
    from: PathBuf,
    to: PathBuf,
    /// The name of the media workspace in the work folder, which comes from the place of the
    /// work folder.
    workspace: Option<String>,
    /// Whether the user chose the folder, and not a folder rule.
    chosen: bool,
    /// Whether the job goes on at `from`, and only what is at `to` is left to remove.
    #[serde(default)]
    stays: bool,
}
/// Stands before the job id in the marker of a work folder whose files are still arriving from
/// another drive.
const ARRIVING: &str = "arriving ";

fn moves_folder(paths: &AppPaths) -> PathBuf {
    paths.base_dir.join("moves")
}
fn move_path(paths: &AppPaths, id: &str) -> PathBuf {
    moves_folder(paths).join(format!("{id}.json"))
}
fn read_move(paths: &AppPaths, id: &str) -> Result<Option<FolderMove>> {
    let sealed = match fs::read_to_string(move_path(paths, id)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let moved: FolderMove = serde_json::from_str(&secure::unseal(&sealed)?)?;
    if moved.owner != id {
        bail!(
            "{}",
            crate::i18n::ui(
                "Çalışma dosyaları başka bir işe ait",
                "The work files belong to another job"
            )
        );
    }
    Ok(Some(moved))
}
/// Whether the file `marker` names the job `id`: the marker of a work folder that holds all files of
/// the job, or its claim on an output name. Anything but a missing file that keeps it from being
/// read is an error.
fn is_marked(marker: &Path, id: &str) -> Result<bool> {
    match fs::read_to_string(marker) {
        Ok(owner) => Ok(owner == id),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}
fn not_moved_text() -> &'static str {
    crate::i18n::ui(
        "Çalışma dosyaları yeni klasöre taşınamadı",
        "The work files could not be moved to the new folder",
    )
}
fn away_text() -> &'static str {
    crate::i18n::ui(
        "İndirmenin klasörüne şu anda ulaşılamıyor; dosyaları olduğu yerde kalır",
        "The folder of the download cannot be reached now; its files stay where they are",
    )
}
/// Removes the work folder that the job `id` has for the output `other`, when it goes on at the
/// output `kept`. False when both are in the same folder. All files of the job go only when the
/// folders are proven to be two and the other one holds them too.
fn clean_other_work_dir(other: &Path, kept: &Path, id: &str) -> Result<bool> {
    let apart = are_apart(folder_of(other), folder_of(kept));
    if matches!(apart, Ok(false)) {
        return Ok(false);
    }
    let spare = apart.is_ok() && is_marked(&work_dir(kept, id).join(".job"), id).unwrap_or(false);
    clean_work_dir(&work_dir(other, id), id, spare)?;
    Ok(true)
}
/// The jobs whose change of folder has not ended.
pub(crate) fn begun_moves(paths: &AppPaths) -> BTreeSet<String> {
    fs::read_dir(moves_folder(paths))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            Some(name.to_str()?.strip_suffix(".json")?.to_owned())
        })
        .collect()
}
/// Takes back a publication that could not move its file, so that `finished_result` finds the file
/// in the work folder. False when the job has a publication that this cannot be done for.
pub(crate) fn withdraw(paths: &AppPaths, job: &Job) -> Result<bool> {
    let Some(receipt) = read_receipt(paths, &job.id)? else {
        return Ok(true);
    };
    if receipt.directory || !receipt.source.exists() || receipt.target.exists() {
        return Ok(false);
    }
    forget_publication(paths, job, &receipt)?;
    Ok(true)
}
fn forget_publication(paths: &AppPaths, job: &Job, receipt: &Receipt) -> Result<()> {
    forget(paths, &job.id)?;
    if !share_a_claim(&receipt.target, &job.path) {
        let _ = release_own(&receipt.target, &job.id);
    }
    Ok(())
}
/// Lets `job` go on in the place it has, which is whole, after its files arrived in another one
/// and could not be published there. The publication is forgotten first: its source is in the place
/// that is removed from now on.
pub(crate) fn stay(paths: &AppPaths, job: &Job) -> Result<()> {
    if let Some(receipt) = read_receipt(paths, &job.id)? {
        forget_publication(paths, job, &receipt)?;
    }
    if let Some(mut moved) = read_move(paths, &job.id)?.filter(|moved| moved.from == job.path) {
        moved.stays = true;
        write_move(paths, &moved)?;
    }
    Ok(())
}
/// Records that `job` goes on to the output `to`, whose name it has claimed.
pub(crate) fn record_move(paths: &AppPaths, job: &Job, to: &Path, chosen: bool) -> Result<()> {
    let workspace = match (&job.work_dir, job.path.file_name()) {
        (Some(work), Some(name)) if work.exists() => {
            Some(crate::output::identity(&work.join(name))?)
        }
        _ => None,
    };
    let record = FolderMove {
        owner: job.id.clone(),
        from: job.path.clone(),
        to: to.to_path_buf(),
        workspace,
        chosen,
        stays: false,
    };
    write_move(paths, &record)
}
fn write_move(paths: &AppPaths, record: &FolderMove) -> Result<()> {
    atomic_write(
        &move_path(paths, &record.owner),
        secure::seal(serde_json::to_string(record)?)?.as_bytes(),
    )
}
/// Takes the work folder of `job` to the place that belongs to the output `to`. Until all of it is
/// there, the one in the old place stays whole. `stopped` ends a copy to another drive early.
pub(crate) fn relocate(job: &Job, to: &Path, stopped: &dyn Fn() -> bool) -> Result<()> {
    let from = job.work_dir.as_ref().context(crate::i18n::ui(
        "İş çalışma klasörü eksik",
        "The job work folder is missing",
    ))?;
    let target = work_dir(to, &job.id);
    for ancestor in target.ancestors().take(3) {
        reject_link_if_present(ancestor)?;
    }
    // A drive that is away reports its files as not found, and another one can have its letter:
    // only the claim of the job shows that there are no files to take along.
    let claim = claim_path(job.claim.as_ref().unwrap_or(&job.path));
    let present = from.try_exists()?;
    if !present && !is_marked(&claim, &job.id)? {
        bail!("{}", away_text());
    }
    if !clean_other_work_dir(to, &job.path, &job.id)? {
        bail!("{}", not_moved_text());
    }
    if present {
        prepare_work(job)?;
        create_work_dirs(target.parent().unwrap_or(&target))?;
        match rename_folder(from, &target) {
            // A write-protected place refuses the move with the error of a file that is in use.
            Err(error)
                if !crate::output::is_transient_lock(&error)
                    || probe(from, &probe_name()).is_err() =>
            {
                copy_work(job, from, &target, stopped)?
            }
            moved => moved.context(not_moved_text())?,
        }
    } else {
        create_work_dirs(&target)?;
        atomic_write(&target.join(".job"), job.id.as_bytes())?;
    }
    hide_work_root(&target)
}
fn rename_folder(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if tests::is_on_another_drive() {
        return Err(std::io::ErrorKind::CrossesDevices.into());
    }
    rename_patiently(from, to)
}
/// `fs::rename` that waits for a scanner or indexer to let go.
pub(crate) fn rename_patiently(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0u32;
    loop {
        match fs::rename(from, to) {
            Err(error)
                if attempt < crate::output::LOCK_RETRIES
                    && crate::output::is_transient_lock(&error) =>
            {
                attempt += 1;
                std::thread::sleep(crate::output::LOCK_RETRY_STEP * attempt);
            }
            done => return done,
        }
    }
}
/// Copies the work folder `from` of `job` to `to` on another drive.
fn copy_work(job: &Job, from: &Path, to: &Path, stopped: &dyn Fn() -> bool) -> Result<()> {
    let mut files = Vec::new();
    inventory(from, from, &mut files)?;
    let bytes = files
        .iter()
        .filter_map(|file| file.stamp)
        .fold(0u64, |sum, stamp| sum.saturating_add(stamp.size));
    crate::output::require_space(to, bytes)?;
    fs::create_dir(to)?;
    let marker = to.join(".job");
    atomic_write(&marker, format!("{ARRIVING}{}", job.id).as_bytes())?;
    for file in files {
        if file.relative == Path::new(".job") {
            continue;
        }
        let target = to.join(&file.relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        copy_file(&from.join(&file.relative), &target, stopped)?;
    }
    atomic_write(&marker, job.id.as_bytes())
}
fn copy_file(from: &Path, to: &Path, stopped: &dyn Fn() -> bool) -> Result<()> {
    const STEP: usize = 1024 * 1024;
    let mut source = fs::File::open(from)?;
    let found = source.metadata()?;
    let mut target = OpenOptions::new().write(true).create_new(true).open(to)?;
    let sparse = found.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE != 0;
    if sparse {
        crate::transfer::mark_sparse(&target);
        target.set_len(found.len())?;
    }
    let mut buffer = vec![0u8; STEP];
    loop {
        if stopped() {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Klasör değişikliği durduruldu; dosyalar yerinde kaldı",
                    "The change of folder was stopped; the files stayed in place"
                )
            );
        }
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        // The parts of a sparse file that nothing was written to read as zeros.
        if sparse && buffer[..count].iter().all(|byte| *byte == 0) {
            target.seek(SeekFrom::Current(count as i64))?;
        } else {
            target.write_all(&buffer[..count])?;
        }
    }
    target.set_modified(found.modified()?)?;
    target.sync_all()?;
    Ok(())
}
/// Points `job` at the place that holds its work files. False when no change of its folder was
/// begun, and an error while nothing shows where the files are. The caller saves the job and then
/// calls `end_move`.
pub(crate) fn settle_move(paths: &AppPaths, job: &mut Job) -> Result<bool> {
    let Some(mut moved) = read_move(paths, &job.id)? else {
        return Ok(false);
    };
    if moved.stays {
        return Ok(true);
    }
    let from = work_dir(&moved.from, &job.id);
    let work = work_dir(&moved.to, &job.id);
    let arrived = match is_marked(&work.join(".job"), &job.id) {
        Ok(true) => {
            !is_marked(&from.join(".job"), &job.id).unwrap_or(false)
                || are_apart(folder_of(&moved.from), folder_of(&moved.to))?
        }
        // A copy leaves the old place whole. The job changes the files there from now on, so a
        // copy that turns out to be complete later is out of date.
        _ if is_marked(&from.join(".job"), &job.id).unwrap_or(false) => {
            if job.path == moved.from {
                moved.stays = true;
                write_move(paths, &moved)?;
            }
            false
        }
        // The claim shows that the new place is there, and so that no files are in it.
        Ok(false) if is_marked(&claim_path(&moved.to), &job.id)? => false,
        Ok(false) => bail!("{}", away_text()),
        Err(error) => return Err(error),
    };
    if arrived {
        rename_work_files(&work, &moved)?;
        if moved.chosen {
            job.request.directory = moved.to.parent().map(Path::to_path_buf);
        }
        if let (None, Some(name)) = (&job.request.publish_as, moved.to.file_name()) {
            job.name = name.to_string_lossy().into_owned();
        }
        job.work_dir = Some(work);
        job.claim = Some(moved.to.clone());
        job.path = moved.to;
    }
    Ok(true)
}
/// Names the files in the work folder `work`, which has arrived, after its new place.
fn rename_work_files(work: &Path, moved: &FolderMove) -> Result<()> {
    let name = |path: &Path| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    let (old, new) = (name(&moved.from), name(&moved.to));
    let workspaces = work.join(".ssdownload-work");
    if let Some(workspace) = moved
        .workspace
        .as_ref()
        .map(|owner| workspaces.join(owner))
        .filter(|workspace| workspace.exists())
    {
        let owner = crate::output::identity(&work.join(&new))?;
        atomic_write(&workspace.join(".owner"), owner.as_bytes())?;
        rename_patiently(&workspace, &workspaces.join(owner))?;
    }
    if old != new {
        let prefix = format!("{old}.ssdownload.");
        for entry in fs::read_dir(work)? {
            let entry = entry?;
            if let Some(part) = entry.file_name().to_string_lossy().strip_prefix(&prefix) {
                rename_patiently(
                    &entry.path(),
                    &work.join(format!("{new}.ssdownload.{part}")),
                )?;
            }
        }
    }
    Ok(())
}
/// Removes what the job `id` left in the places of a change of its folder that it is not in, and
/// then the record, which stands while the drive of a place is away. `kept` is the output of a job
/// that goes on.
pub(crate) fn end_move(paths: &AppPaths, id: &str, kept: Option<&Path>) -> Result<()> {
    let Some(moved) = read_move(paths, id)? else {
        return Ok(());
    };
    let mut away = false;
    for output in [&moved.from, &moved.to] {
        if kept == Some(output.as_path()) {
            continue;
        }
        if output.ancestors().last().is_some_and(|root| !root.exists()) {
            away = true;
            continue;
        }
        let marker = claim_path(output);
        let claimed = match kept {
            Some(kept) => {
                clean_other_work_dir(output, kept, id)?;
                is_marked(&marker, id)?
            }
            None => {
                clean_work_dir(&work_dir(output, id), id, true)?;
                is_marked(&marker, id).unwrap_or(false)
            }
        };
        if claimed {
            fs::remove_file(marker)?;
        }
    }
    if !away {
        fs::remove_file(move_path(paths, id))?;
    } else if kept.is_some() {
        bail!("{}", away_text());
    }
    Ok(())
}

/// Points a publication journal at the renamed final file of its job.
pub(crate) fn retarget(paths: &AppPaths, id: &str, target: &Path) -> Result<()> {
    let Some(mut receipt) = read_receipt(paths, id)? else {
        return Ok(());
    };
    receipt.target = target.to_path_buf();
    atomic_write(
        &receipt_path(paths, id)?,
        secure::seal(serde_json::to_string(&receipt)?)?.as_bytes(),
    )
}

pub(crate) fn forget(paths: &AppPaths, id: &str) -> Result<()> {
    if read_receipt(paths, id)?.is_some() {
        fs::remove_file(receipt_path(paths, id)?)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::{AddRequest, JobState};
    use std::{
        cell::{Cell, RefCell},
        hash::{DefaultHasher, Hash, Hasher},
        time::{Duration, SystemTime},
    };

    thread_local! {
        /// How far daylight saving has moved the times that the volume reports.
        static ON_FAT: Cell<Option<Duration>> = const { Cell::new(None) };
    }

    /// Makes this thread see every volume as FAT is while it lives.
    pub(crate) struct OnFat;
    impl OnFat {
        pub(crate) fn new() -> Self {
            ON_FAT.set(Some(Duration::ZERO));
            Self
        }
        fn begin_daylight_saving(&self) {
            ON_FAT.set(Some(Duration::from_secs(60 * 60)));
        }
    }
    impl Drop for OnFat {
        fn drop(&mut self) {
            ON_FAT.set(None);
        }
    }

    thread_local! {
        static ON_ANOTHER_DRIVE: Cell<bool> = const { Cell::new(false) };
    }

    /// Makes this thread see a folder that a job moves to as one on another drive while it lives.
    pub(crate) struct AnotherDrive;
    impl AnotherDrive {
        pub(crate) fn new() -> Self {
            ON_ANOTHER_DRIVE.set(true);
            Self
        }
    }
    impl Drop for AnotherDrive {
        fn drop(&mut self) {
            ON_ANOTHER_DRIVE.set(false);
        }
    }
    pub(crate) fn is_on_another_drive() -> bool {
        ON_ANOTHER_DRIVE.get()
    }

    thread_local! {
        static SHARE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    }

    /// Makes this thread see what is below a folder on a volume of its own while it lives, as a
    /// server shows it that gives each of its shares another serial number.
    pub(crate) struct Share;
    impl Share {
        pub(crate) fn new(folder: &Path) -> Self {
            SHARE.set(Some(folder.to_owned()));
            Self
        }
    }
    impl Drop for Share {
        fn drop(&mut self) {
            SHARE.set(None);
        }
    }
    pub(super) fn as_in_a_share(path: &Path, mut found: Found) -> Found {
        let inside = |share: &PathBuf| path.starts_with(share);
        if SHARE.with_borrow(|share| share.as_ref().is_some_and(inside)) {
            found.identity[0] = !found.identity[0];
        }
        found
    }

    thread_local! {
        static WRITE_PROTECTED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    }

    /// Makes folders take no new file from this thread under these names while it lives, as a share
    /// does that is for reading only.
    pub(crate) struct WriteProtected;
    impl WriteProtected {
        pub(crate) fn new(folders: &[&Path]) -> Self {
            WRITE_PROTECTED.set(folders.iter().map(|folder| folder.to_path_buf()).collect());
            Self
        }
    }
    impl Drop for WriteProtected {
        fn drop(&mut self) {
            WRITE_PROTECTED.take();
        }
    }
    pub(super) fn is_write_protected(folder: &Path) -> bool {
        WRITE_PROTECTED.with_borrow(|names| names.iter().any(|name| folder.starts_with(name)))
    }

    /// What `run_job` does with a result that an earlier run left.
    fn adopt_finished(paths: &AppPaths, job: &Job) -> Result<Option<TransferResult>> {
        finished_result(job)?
            .map(|result| publish(paths, job, result))
            .transpose()
    }

    /// On FAT the index comes from the folder of a file and its entry there, and a time has steps
    /// of two seconds.
    pub(super) fn as_on_fat(path: &Path, found: Found) -> Found {
        let Some(moved) = ON_FAT.get() else {
            return found;
        };
        let in_steps = |time: u64| time.next_multiple_of(20_000_000);
        let mut place = DefaultHasher::new();
        path.parent().and_then(Path::file_name).hash(&mut place);
        path.file_name().hash(&mut place);
        let place = place.finish();
        Found {
            identity: [found.identity[0], (place >> 32) as u32, place as u32],
            stamp: Stamp {
                size: found.stamp.size,
                written: in_steps(found.stamp.written) + moved.as_nanos() as u64 / 100,
                local: in_steps(found.stamp.local),
            },
            lasting: false,
        }
    }

    fn fixture() -> (AppPaths, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("ssdownload-recovery-test-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::new(root.clone()).unwrap();
        fs::create_dir_all(root.join("out")).unwrap();
        (paths, root)
    }

    fn job(root: &Path, id: String, filename: &str) -> Job {
        let path = root.join("out").join(filename);
        Job {
            id: id.clone(),
            request: AddRequest {
                url: "https://example.test/file".into(),
                ..Default::default()
            },
            name: filename.into(),
            state: JobState::Downloading,
            path: path.clone(),
            downloaded: 0,
            total: None,
            speed: 0,
            eta: None,
            error: None,
            phase: "İndiriliyor".into(),
            created_at: 1,
            updated_at: 1,
            attempts: 1,
            work_dir: Some(work_dir(&path, &id)),
            remove_requested: None,
            claim: Some(path),
            legacy_completed: false,
            browser_transfer_authorized: false,
            priority: 0,
            force_start: false,
            open_when_done: false,
            live: false,
            sequence: 0,
            ranges: None,
            resumable: None,
        }
    }

    #[test]
    fn claims_prevent_overwrite_and_only_owner_can_release() {
        let (_, root) = fixture();
        let output = root.join("out").join("file.bin");
        let owner = uuid::Uuid::new_v4().to_string();
        let other = uuid::Uuid::new_v4().to_string();
        claim(&output, &owner).unwrap();
        assert!(claim(&output, &other).is_err());
        assert!(release(&output, &other).is_err());
        release(&output, &owner).unwrap();
        assert!(!claim_path(&output).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_name_that_another_job_has_reserved_since_is_left_to_it() {
        let (paths, root) = fixture();
        let job = job(&root, uuid::Uuid::new_v4().to_string(), "get.php");
        prepare_work(&job).unwrap();
        claim(&job.path, "another job").unwrap();

        acknowledge(&paths, &job).unwrap();
        assert!(!job.work_dir.as_ref().unwrap().exists());
        remove(&paths, &job, true).unwrap();
        let owner = fs::read_to_string(claim_path(&job.path)).unwrap();
        assert_eq!(owner, "another job");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn publication_receipt_recovers_final_file_then_acknowledges_ownership() {
        let (paths, root) = fixture();
        let id = uuid::Uuid::new_v4().to_string();
        let job = job(&root, id.clone(), "movie.mp4");
        claim(&job.path, &id).unwrap();
        let scratch = prepare_work(&job).unwrap();
        fs::write(&scratch, b"movie bytes").unwrap();

        let published = publish(
            &paths,
            &job,
            TransferResult {
                path: scratch,
                bytes: 11,
                warning: None,
            },
        )
        .unwrap();
        assert_eq!(published.path, job.path);
        assert_eq!(fs::read(&published.path).unwrap(), b"movie bytes");
        let recovered_value = recovered(&paths, &id).unwrap().unwrap();
        assert_eq!(recovered_value.path, published.path);
        assert_eq!(recovered_value.bytes, 11);

        acknowledge(&paths, &job).unwrap();
        assert!(!claim_path(&job.path).exists());
        assert!(!job.work_dir.as_ref().unwrap().exists());
        assert!(published.path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    fn names_in(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_finished_job_leaves_no_work_folder_in_the_download_folder_once_no_job_uses_it() {
        let (paths, root) = fixture();
        let out = root.join("out");
        let started = |filename: &str| {
            let job = job(&root, uuid::Uuid::new_v4().to_string(), filename);
            claim(&job.path, &job.id).unwrap();
            let scratch = prepare_work(&job).unwrap();
            fs::write(&scratch, b"bytes").unwrap();
            (job, scratch)
        };
        let finish = |(job, scratch): &(Job, PathBuf)| {
            let result = TransferResult {
                path: scratch.clone(),
                bytes: 5,
                warning: None,
            };
            publish(&paths, job, result).unwrap();
            acknowledge(&paths, job).unwrap();
        };
        let first = started("one.mp4");
        let second = started("two.mp4");

        finish(&first);
        assert_eq!(
            names_in(&out),
            [".ssdownload-work", "one.mp4", "two.mp4.ssdownload.claim"]
        );
        assert!(second.0.work_dir.as_ref().unwrap().exists());

        finish(&second);
        assert_eq!(names_in(&out), ["one.mp4", "two.mp4"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn removing_a_job_releases_its_name_and_leaves_no_work_folder() {
        let (paths, root) = fixture();
        let job = job(&root, uuid::Uuid::new_v4().to_string(), "movie.mp4");
        claim(&job.path, &job.id).unwrap();
        let scratch = prepare_work(&job).unwrap();
        fs::write(append_state(&scratch), b"{}").unwrap();
        let out = root.join("out");
        // A failed job keeps its name and its work folder for the retry.
        assert_eq!(
            names_in(&out),
            [".ssdownload-work", "movie.mp4.ssdownload.claim"]
        );

        remove(&paths, &job, false).unwrap();
        assert_eq!(names_in(&out), Vec::<String>::new());
        fs::remove_dir_all(root).unwrap();
    }

    /// A directory junction `link` to `target`, which needs no privilege.
    pub(crate) fn junction(link: &Path, target: &Path) {
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    #[test]
    fn a_work_folder_another_job_removed_meanwhile_is_absent_and_a_redirection_is_refused() {
        let (_, root) = fixture();
        let missing = root.join("out").join(".ssdownload-work").join("jobs");
        reject_link_if_present(&missing).unwrap();
        reject_link_if_present(&root.join("out")).unwrap();

        let target = root.join("target");
        fs::create_dir_all(&target).unwrap();
        let link = root.join("out").join("link");
        junction(&link, &target);
        let refused = reject_link_if_present(&link).unwrap_err();
        assert!(
            format!("{refused:#}").contains(&link.display().to_string()),
            "{refused:#}"
        );
        // A redirection whose target is gone is still a redirection.
        fs::remove_dir(&target).unwrap();
        assert!(reject_link_if_present(&link).is_err());

        let id = uuid::Uuid::new_v4().to_string();
        let job = job(&root, id, "movie.mp4");
        let redirected = root.join("out").join(".ssdownload-work");
        junction(&redirected, &root);
        assert!(
            prepare_work(&job).is_err(),
            "a work folder behind a redirection is refused"
        );
        fs::remove_dir(&redirected).unwrap();
        prepare_work(&job).unwrap();
        fs::remove_dir(&link).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    /// A job whose download stopped after moving its result into the work folder and before
    /// `publish` wrote the journal: the result sits at `path`, nothing names it.
    fn stopped_before_the_journal(root: &Path, filename: &str, bytes: &[u8]) -> (Job, PathBuf) {
        let id = uuid::Uuid::new_v4().to_string();
        let job = job(root, id.clone(), filename);
        claim(&job.path, &id).unwrap();
        let result = prepare_work(&job).unwrap();
        fs::write(&result, bytes).unwrap();
        (job, result)
    }

    #[test]
    fn a_finished_file_the_work_folder_kept_without_a_journal_is_published() {
        let (paths, root) = fixture();
        let (job, result) = stopped_before_the_journal(&root, "movie.mp4", b"movie bytes");
        // The transfer's own state file outlives its part file when it stops after the rename.
        fs::write(append_state(&result), b"{}").unwrap();
        assert!(recovered(&paths, &job.id).unwrap().is_none());

        let adopted = adopt_finished(&paths, &job).unwrap().unwrap();
        assert_eq!(
            (adopted.path.as_path(), adopted.bytes),
            (job.path.as_path(), 11)
        );
        assert_eq!(fs::read(&job.path).unwrap(), b"movie bytes");
        assert!(!result.exists());
        // From here on the journal names the file, as after any other publication.
        assert_eq!(recovered(&paths, &job.id).unwrap().unwrap().path, job.path);

        acknowledge(&paths, &job).unwrap();
        assert!(!job.work_dir.as_ref().unwrap().exists());
        assert!(!claim_path(&job.path).exists());
        assert_eq!(fs::read(&job.path).unwrap(), b"movie bytes");
        fs::remove_dir_all(root).unwrap();
    }

    fn append_state(result: &Path) -> PathBuf {
        let mut name = result.as_os_str().to_os_string();
        name.push(".ssdownload.state");
        PathBuf::from(name)
    }

    #[test]
    fn a_folder_of_the_work_folder_is_never_published_as_the_result() {
        let (paths, root) = fixture();
        let (job, result) = stopped_before_the_journal(&root, "playlist", b"unused");
        let work = job.work_dir.clone().unwrap();
        fs::remove_file(&result).unwrap();
        // A finished playlist folder is not recognised; the job downloads it again.
        fs::create_dir_all(result.join("part")).unwrap();
        fs::write(result.join("001 - one.mp4"), b"one").unwrap();
        assert!(adopt_finished(&paths, &job).unwrap().is_none());
        assert!(result.join("001 - one.mp4").exists() && !job.path.exists());
        fs::remove_dir_all(&result).unwrap();

        // What a restart of a browser transfer leaves when the app stops between renaming the
        // transfer's folder to an archive and creating it again.
        let archive = work.join(format!(
            "browser-transfer-previous-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(archive.join("streams")).unwrap();
        fs::write(archive.join("streams").join("1.bin"), b"bytes").unwrap();
        assert!(adopt_finished(&paths, &job).unwrap().is_none());
        assert!(archive.join("streams").join("1.bin").exists() && !job.path.exists());
        assert!(recovered(&paths, &job.id).unwrap().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_file_beside_the_live_folder_of_a_browser_transfer_is_left_to_its_receiver() {
        let (paths, root) = fixture();
        let (mut job, result) = stopped_before_the_journal(&root, "movie.mp4", b"unverified");
        let work = job.work_dir.clone().unwrap();
        // The receiver places the file in the work folder and verifies it after; a file that
        // failed the check stays there beside the receiver's folder.
        let live = work.join("browser-transfer");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("stream-00000000.bin"), b"unverified").unwrap();

        for filename in [None, Some("movie.mp4".to_owned())] {
            job.request.filename = filename;
            assert!(adopt_finished(&paths, &job).unwrap().is_none());
            assert!(result.exists() && !job.path.exists());
            assert!(recovered(&paths, &job.id).unwrap().is_none());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_output_a_restart_of_a_browser_transfer_discards_is_not_published() {
        let (paths, root) = fixture();
        let (mut job, result) = stopped_before_the_journal(&root, "movie.mp4", b"old output");
        let work = job.work_dir.clone().unwrap();
        // A restart renames the transfer's folder to an archive, creates the folder again and
        // only then moves the earlier output into the archive; a stop between the first two
        // steps leaves the output beside the archive.
        let archive = work.join(format!(
            "browser-transfer-previous-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&archive).unwrap();
        fs::write(archive.join("stream-00000000.bin"), b"old output").unwrap();

        for filename in [None, Some("movie.mp4".to_owned())] {
            job.request.filename = filename;
            assert!(adopt_finished(&paths, &job).unwrap().is_none());
            assert!(result.exists() && !job.path.exists());
            assert!(recovered(&paths, &job.id).unwrap().is_none());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_output_a_stopped_remux_staged_is_never_published() {
        let (paths, root) = fixture();
        let (job, result) = stopped_before_the_journal(&root, "movie.mp4", b"unused");
        let work = job.work_dir.clone().unwrap();
        fs::remove_file(&result).unwrap();
        // `place_browser_file` writes the remuxed copy under this name before it renames it to the
        // job's name; the request leaves the file's name to the server, so any name is possible.
        let staged = work.join(format!(".browser-mux-{}.mp4", uuid::Uuid::new_v4()));
        fs::write(&staged, b"half a file").unwrap();

        assert!(job.request.filename.is_none());
        assert!(adopt_finished(&paths, &job).unwrap().is_none());
        assert!(staged.exists() && !job.path.exists());
        assert!(recovered(&paths, &job.id).unwrap().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_a_name_the_downloader_can_give_is_published_when_the_request_fixes_the_name() {
        let (paths, root) = fixture();
        // Each name gets a job of its own: `stem` is the stem of the job's name.
        let adopt = |index: usize, found: &dyn Fn(&str) -> String| {
            let stem = format!("clip{index}");
            let (mut job, result) =
                stopped_before_the_journal(&root, &format!("{stem}.mp4"), b"bytes");
            job.request.filename = Some(format!("{stem}.mp4"));
            fs::rename(&result, result.with_file_name(found(&stem))).unwrap();
            adopt_finished(&paths, &job).unwrap()
        };
        let rejected: [&dyn Fn(&str) -> String; 5] = [
            &|_| "other.bin".to_owned(),
            &|stem| format!("{stem}2.mp4"),
            &|stem| format!("my {stem}.mp4"),
            &|stem| format!("{stem} (x).mp4"),
            &|stem| format!("{stem} (1) (2).mp4"),
        ];
        for (index, found) in rejected.into_iter().enumerate() {
            assert!(adopt(index, found).is_none(), "rejected name {index}");
        }
        // The name, numbered, or with the extension of another container.
        let accepted: [&dyn Fn(&str) -> String; 4] = [
            &|stem| format!("{stem}.mp4"),
            &|stem| format!("{} (1).mp4", stem.to_uppercase()),
            &|stem| format!("{stem}.mkv"),
            &|stem| format!("{stem} (12).webm"),
        ];
        for (index, found) in accepted.into_iter().enumerate() {
            let adopted = adopt(10 + index, found).unwrap_or_else(|| panic!("name {index}"));
            assert_eq!(adopted.bytes, 5);
            assert!(adopted.path.exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_numbered_tar_archive_is_a_name_the_downloader_can_give() {
        let (paths, root) = fixture();
        let adopt = |index: usize, found: &dyn Fn(&str) -> String| {
            let stem = format!("bundle{index}");
            let name = format!("{stem}.tar.gz");
            let (mut job, result) = stopped_before_the_journal(&root, &name, b"bytes");
            job.request.filename = Some(name);
            fs::rename(&result, result.with_file_name(found(&stem))).unwrap();
            adopt_finished(&paths, &job).unwrap()
        };
        assert!(
            adopt(0, &|stem| format!("{stem}2.tar.gz")).is_none(),
            "another name"
        );
        let adopted = adopt(1, &|stem| format!("{stem} (1).tar.gz")).expect("numbered archive");
        assert_eq!(adopted.bytes, 5);
        assert!(adopted.path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_title_with_a_dot_and_no_extension_is_published_under_its_container() {
        let (paths, root) = fixture();
        // The title's last dot reads as the extension `.0`; the container's extension follows it.
        let adopt = |index: usize, found: &dyn Fn(&str) -> String| {
            let title = format!("Talk v{index}.0");
            let (mut job, result) = stopped_before_the_journal(&root, &title, b"bytes");
            job.request.filename = Some(title.clone());
            fs::rename(&result, result.with_file_name(found(&title))).unwrap();
            adopt_finished(&paths, &job).unwrap()
        };
        let rejected: [&dyn Fn(&str) -> String; 3] = [
            &|title| format!("my {title}.mp4"),
            &|title| format!("{title}1.mp4"),
            &|title| format!("{title} (x).mp4"),
        ];
        for (index, found) in rejected.into_iter().enumerate() {
            assert!(adopt(index, found).is_none(), "rejected name {index}");
        }
        let accepted: [&dyn Fn(&str) -> String; 4] = [
            &|title| format!("{title}.mp4"),
            &|title| format!("{} (2).mkv", title.to_uppercase()),
            &|title| title.to_owned(),
            &|title| format!("{}.mp4", title.trim_end_matches(".0")),
        ];
        for (index, found) in accepted.into_iter().enumerate() {
            let adopted = adopt(10 + index, found).unwrap_or_else(|| panic!("name {index}"));
            assert_eq!(adopted.bytes, 5);
            assert!(adopted.path.exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn any_name_is_published_when_the_server_may_choose_it() {
        let (paths, root) = fixture();
        let (job, result) = stopped_before_the_journal(&root, "download.php", b"report bytes");
        fs::rename(&result, result.with_file_name("report.pdf")).unwrap();
        let adopted = adopt_finished(&paths, &job).unwrap().unwrap();
        assert_eq!(adopted.path.file_name().unwrap(), "report.pdf");
        assert_eq!(fs::read(&adopted.path).unwrap(), b"report bytes");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_media_workspace_a_stop_left_beside_the_result_does_not_hide_it() {
        let (paths, root) = fixture();
        let (job, result) = stopped_before_the_journal(&root, "movie.mp4", b"movie bytes");
        // The workspace is removed after the result is published and may outlive a stop.
        let workspace = result
            .parent()
            .unwrap()
            .join(".ssdownload-work")
            .join("owner");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("media.mp4"), b"movie bytes").unwrap();

        let adopted = adopt_finished(&paths, &job).unwrap().unwrap();
        assert_eq!(adopted.path, job.path);
        acknowledge(&paths, &job).unwrap();
        assert!(!workspace.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_finished_folder_of_a_recording_is_published_without_a_journal() {
        for name in ["channel", "News 24.12.2026"] {
            let (paths, root) = fixture();
            let file = format!("{name}.mp4");
            let (mut job, result) = stopped_before_the_journal(&root, &file, b"");
            job.live = true;
            job.request.filename = Some(file);
            fs::remove_file(&result).unwrap();
            let folder = result.with_file_name(name);
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("part 1.mp4"), b"first").unwrap();
            fs::write(folder.join("part 2.ts"), b"second").unwrap();

            let published = adopt_finished(&paths, &job).unwrap();

            let published = published.unwrap_or_else(|| panic!("{name} is not found"));
            assert_eq!(published.path, job.path.with_file_name(name));
            assert_eq!(published.bytes, 11);
            assert!(published.path.join("part 2.ts").exists());
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn work_that_is_not_one_finished_result_is_left_alone() {
        let (paths, root) = fixture();
        let (job, result) = stopped_before_the_journal(&root, "movie.mp4", b"movie bytes");
        let work = job.work_dir.clone().unwrap();
        fs::remove_file(&result).unwrap();
        // Replaces everything but the owner marker with `entries` (name, is a folder).
        let left_alone = |entries: &[(&str, bool)]| {
            for entry in fs::read_dir(&work).unwrap() {
                let path = entry.unwrap().path();
                if path.file_name().unwrap() == ".job" {
                    continue;
                }
                if path.is_dir() {
                    fs::remove_dir_all(&path).unwrap();
                } else {
                    fs::remove_file(&path).unwrap();
                }
            }
            for (name, folder) in entries {
                if *folder {
                    fs::create_dir_all(work.join(name)).unwrap();
                } else {
                    fs::write(work.join(name), b"bytes").unwrap();
                }
            }
            assert!(
                adopt_finished(&paths, &job).unwrap().is_none(),
                "{entries:?}"
            );
            assert!(!job.path.exists(), "published from {entries:?}");
            for (name, _) in entries {
                assert!(work.join(name).exists(), "{name} was lost");
            }
        };

        left_alone(&[]);
        left_alone(&[(".0b3f9c1e.tmp", false)]);
        left_alone(&[("movie.mp4.ssdownload.part", false)]);
        left_alone(&[("movie.mp4.ssdownload.state", false)]);
        left_alone(&[("movie.mp4.ssdownload.part.000", false)]);
        left_alone(&[(".ssdownload-work", true)]);
        left_alone(&[("browser-transfer", true)]);
        left_alone(&[("browser-transfer-previous-0b3f9c1e", true)]);
        // Two results cannot be told apart.
        left_alone(&[("movie.mp4", false), ("movie (1).mp4", false)]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_publication_does_not_take_a_name_another_job_claimed() {
        let (paths, root) = fixture();
        let (job, result) = stopped_before_the_journal(&root, "movie.mp4", b"movie bytes");
        // Another job holds the free name `movie (2).mp4` and the first two exist or are ours.
        fs::write(root.join("out").join("movie (1).mp4"), b"user file").unwrap();
        let other = uuid::Uuid::new_v4().to_string();
        claim(&root.join("out").join("movie (2).mp4"), &other).unwrap();
        // The job's own claim on `movie.mp4` is released, and another job took that name too.
        release(&job.path, &job.id).unwrap();
        claim(&job.path, &other).unwrap();

        let published = publish(
            &paths,
            &job,
            TransferResult {
                path: result,
                bytes: 11,
                warning: None,
            },
        )
        .unwrap();
        assert_eq!(published.path.file_name().unwrap(), "movie (3).mp4");
        for name in ["movie.mp4", "movie (2).mp4"] {
            let marker = claim_path(&root.join("out").join(name));
            assert_eq!(fs::read_to_string(marker).unwrap(), other, "{name}");
            assert!(!root.join("out").join(name).exists(), "{name}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_publication_into_a_folder_that_takes_no_file_says_why() {
        let (paths, root) = fixture();
        let mut job = job(&root, uuid::Uuid::new_v4().to_string(), "movie.mp4");
        let scratch = prepare_work(&job).unwrap();
        fs::write(&scratch, b"movie bytes").unwrap();
        job.path = root.join("gone").join("movie.mp4");

        let error = publish(
            &paths,
            &job,
            TransferResult {
                path: scratch.clone(),
                bytes: 11,
                warning: None,
            },
        )
        .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(|error| error.kind()),
            Some(std::io::ErrorKind::NotFound),
            "{error:#}"
        );
        assert_eq!(fs::read(&scratch).unwrap(), b"movie bytes");
        fs::remove_dir_all(root).unwrap();
    }

    /// Keeps `path` from being moved, as a scanner does, and lets go of it after a moment.
    pub(crate) fn hold_for_a_moment(path: &Path) -> std::thread::JoinHandle<()> {
        let held = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        })
    }

    #[test]
    fn a_result_that_a_scanner_holds_for_a_moment_is_published_and_recovered() {
        let (paths, root) = fixture();
        let (job, result) = stopped_before_the_journal(&root, "movie.mp4", b"movie bytes");
        let scanner = hold_for_a_moment(&result);
        let published = adopt_finished(&paths, &job).unwrap().unwrap();
        assert_eq!(published.path, job.path);
        scanner.join().unwrap();

        // The app ended between the journal and the move.
        fs::rename(&job.path, &result).unwrap();
        let scanner = hold_for_a_moment(&result);
        assert_eq!(recovered(&paths, &job.id).unwrap().unwrap().path, job.path);
        scanner.join().unwrap();
        assert_eq!(fs::read(&job.path).unwrap(), b"movie bytes");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_folder_that_takes_no_file_is_told_from_another_one_and_known_by_its_other_name() {
        let (_, root) = fixture();
        let [out, other, link, gone] =
            ["out", "other", "link", "gone"].map(|folder| root.join(folder));
        fs::create_dir_all(&other).unwrap();
        junction(&link, &out);
        for protected in [&out, &link] {
            let _protected = WriteProtected::new(&[protected]);
            assert!(!are_apart(&out, &link).unwrap(), "{}", protected.display());
            assert!(!are_apart(&link, &out).unwrap(), "{}", protected.display());
        }
        for protected in [&out, &other] {
            let _protected = WriteProtected::new(&[protected]);
            assert!(are_apart(&out, &other).unwrap(), "{}", protected.display());
            assert!(are_apart(&other, &out).unwrap(), "{}", protected.display());
        }
        // Without a file in one of the two nothing tells, nor does a folder that is away.
        let protected = WriteProtected::new(&[&out, &other]);
        are_apart(&out, &other).unwrap_err();
        drop(protected);
        let _protected = WriteProtected::new(&[&gone]);
        are_apart(&out, &gone).unwrap_err();
        are_apart(&gone, &out).unwrap_err();
        fs::remove_dir(&link).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_publication_whose_move_failed_keeps_its_claim_until_the_retry_moves_the_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let (paths, root) = fixture();
        let (job, result) = stopped_before_the_journal(&root, "movie.mp4", b"movie bytes");
        fs::write(&job.path, b"user file").unwrap();
        let target = root.join("out").join("movie (1).mp4");
        let other = uuid::Uuid::new_v4().to_string();
        // A program that shares the file for reading only blocks the rename.
        let scanner = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&result)
            .unwrap();
        assert!(adopt_finished(&paths, &job).is_err());
        assert!(!target.exists());
        // The journal names the target; no other job can reserve it in the meantime.
        assert_eq!(fs::read_to_string(claim_path(&target)).unwrap(), job.id);
        assert!(claim(&target, &other).is_err());

        drop(scanner);
        let done = recovered(&paths, &job.id).unwrap().unwrap();
        assert_eq!(done.path, target);
        assert_eq!(fs::read(&target).unwrap(), b"movie bytes");
        assert_eq!(fs::read(&job.path).unwrap(), b"user file");
        assert_eq!(fs::read_to_string(claim_path(&target)).unwrap(), job.id);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_claim_kept_for_a_name_a_file_took_before_the_retry_is_released_with_the_journal() {
        use std::os::windows::fs::OpenOptionsExt;
        let (paths, root) = fixture();
        let (job, result) = stopped_before_the_journal(&root, "movie.mp4", b"movie bytes");
        let out = root.join("out");
        fs::write(&job.path, b"user file").unwrap();
        let first = out.join("movie (1).mp4");
        // A program that shares the file for reading only blocks the first try.
        let scanner = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&result)
            .unwrap();
        assert!(adopt_finished(&paths, &job).is_err());
        assert_eq!(fs::read_to_string(claim_path(&first)).unwrap(), job.id);
        drop(scanner);

        // A file takes the name that the journal names, and another job reserves the next one.
        fs::write(&first, b"another file").unwrap();
        let other = uuid::Uuid::new_v4().to_string();
        claim(&out.join("movie (2).mp4"), &other).unwrap();
        assert!(recovered(&paths, &job.id).unwrap().is_none());
        let published = adopt_finished(&paths, &job).unwrap().unwrap();
        assert_eq!(published.path, out.join("movie (3).mp4"));
        assert!(!claim_path(&first).exists());
        assert_eq!(
            fs::read_to_string(claim_path(&out.join("movie (2).mp4"))).unwrap(),
            other
        );

        acknowledge(&paths, &job).unwrap();
        let left: Vec<_> = fs::read_dir(&out)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".claim"))
            .collect();
        assert_eq!(left, ["movie (2).mp4.ssdownload.claim"]);
        assert_eq!(fs::read(&first).unwrap(), b"another file");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn acknowledging_a_job_also_removes_its_source_refresh_archives() {
        let (paths, root) = fixture();
        let id = uuid::Uuid::new_v4().to_string();
        let job = job(&root, id.clone(), "movie.mp4");
        prepare_work(&job).unwrap();
        let work = job.work_dir.as_ref().unwrap();
        let archive = work
            .ancestors()
            .nth(2)
            .unwrap()
            .join("refresh-archives")
            .join(&id)
            .join("1700000000000-abc");
        fs::create_dir_all(&archive).unwrap();
        fs::write(archive.join("movie.mp4.ssdownload.part"), b"old parts").unwrap();

        acknowledge(&paths, &job).unwrap();
        assert!(!work.exists());
        assert!(!work
            .ancestors()
            .nth(2)
            .unwrap()
            .join("refresh-archives")
            .join(&id)
            .exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn publication_preserves_existing_file_by_numbering_new_output() {
        let (paths, root) = fixture();
        let id = uuid::Uuid::new_v4().to_string();
        let job = job(&root, id.clone(), "movie.mp4");
        fs::write(&job.path, b"existing user file").unwrap();
        let scratch = prepare_work(&job).unwrap();
        fs::write(&scratch, b"new movie").unwrap();

        let published = publish(
            &paths,
            &job,
            TransferResult {
                path: scratch,
                bytes: 9,
                warning: None,
            },
        )
        .unwrap();
        assert_eq!(published.path.file_name().unwrap(), "movie (1).mp4");
        assert_eq!(fs::read(&job.path).unwrap(), b"existing user file");
        assert_eq!(fs::read(&published.path).unwrap(), b"new movie");
        acknowledge(&paths, &job).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_job_can_be_removed_when_a_crash_left_its_work_folder_without_a_marker() {
        let (paths, root) = fixture();
        let id = uuid::Uuid::new_v4().to_string();
        let job = job(&root, id, "movie.mp4");
        let work = job.work_dir.as_ref().unwrap();
        fs::create_dir_all(work).unwrap();

        remove(&paths, &job, false).unwrap();
        assert!(!work.exists());

        // Content without a marker cannot be proven to belong to this job.
        fs::create_dir_all(work).unwrap();
        fs::write(work.join("movie.mp4.ssdownload.part"), b"unknown").unwrap();
        assert!(remove(&paths, &job, false).is_err());
        assert!(work.join("movie.mp4.ssdownload.part").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_file_a_move_gave_a_new_index_is_still_the_published_one() {
        let fat = OnFat::new();
        let (paths, root) = fixture();
        let (job, _) = stopped_before_the_journal(&root, "movie.mp4", b"movie bytes");
        adopt_finished(&paths, &job).unwrap().unwrap();
        // The app ended before it saved the job as completed.
        assert_eq!(recovered(&paths, &job.id).unwrap().unwrap().path, job.path);

        let written = fs::metadata(&job.path).unwrap().modified().unwrap();
        let write_time = |time: SystemTime| {
            let file = OpenOptions::new().write(true).open(&job.path).unwrap();
            file.set_modified(time).unwrap();
        };
        for minutes in [5, 60, 90 * 24 * 60] {
            write_time(written + Duration::from_secs(minutes * 60));
            assert!(remove(&paths, &job, true).is_err(), "{minutes} minutes");
            assert!(job.path.exists());
        }
        write_time(written);
        fat.begin_daylight_saving();
        remove(&paths, &job, true).unwrap();
        assert!(!job.path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_journal_of_version_1_12_1_names_a_file_with_a_new_index_by_its_size() {
        let _fat = OnFat::new();
        let (paths, root) = fixture();
        let (job, _) = stopped_before_the_journal(&root, "movie.mp4", b"movie bytes");
        adopt_finished(&paths, &job).unwrap().unwrap();
        edit_journal(&paths, &job.id, |journal| {
            journal.as_object_mut().unwrap().remove("stamp").unwrap();
        });

        assert_eq!(recovered(&paths, &job.id).unwrap().unwrap().path, job.path);
        let refusal = || remove(&paths, &job, true).unwrap_err().to_string();
        // Another file can have the size as well, so the size deletes none.
        fs::write(&job.path, b"other bytes").unwrap();
        assert_eq!(refusal(), unproven_text());
        assert_eq!(fs::read(&job.path).unwrap(), b"other bytes");
        // One of another size is another file, whatever index it has.
        fs::write(&job.path, b"another movie").unwrap();
        assert_ne!(refusal(), unproven_text());
        let identity = look(&job.path).unwrap().identity;
        edit_journal(&paths, &job.id, |journal| {
            journal["identity"] = serde_json::json!(identity);
        });
        assert_ne!(refusal(), unproven_text());
        assert_eq!(fs::read(&job.path).unwrap(), b"another movie");
        // The index names the file on a server that keeps it through a move.
        fs::write(&job.path, b"movie bytes").unwrap();
        remove(&paths, &job, true).unwrap();
        assert!(!job.path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    fn edit_journal(paths: &AppPaths, id: &str, edit: impl FnOnce(&mut serde_json::Value)) {
        let path = receipt_path(paths, id).unwrap();
        let journal = secure::unseal(&fs::read_to_string(&path).unwrap()).unwrap();
        let mut journal = serde_json::from_str(&journal).unwrap();
        edit(&mut journal);
        fs::write(&path, secure::seal(journal.to_string()).unwrap()).unwrap();
    }

    #[test]
    fn a_journal_without_the_local_time_names_a_file_by_the_reported_one() {
        let _fat = OnFat::new();
        let (paths, root) = fixture();
        let (job, _) = stopped_before_the_journal(&root, "movie.mp4", b"movie bytes");
        adopt_finished(&paths, &job).unwrap().unwrap();
        edit_journal(&paths, &job.id, |journal| {
            let stamp = journal["stamp"].as_object_mut().unwrap();
            stamp.remove("local").unwrap();
        });
        assert_eq!(recovered(&paths, &job.id).unwrap().unwrap().path, job.path);

        let written = fs::metadata(&job.path).unwrap().modified().unwrap();
        let write_time = |time: SystemTime| {
            let file = OpenOptions::new().write(true).open(&job.path).unwrap();
            file.set_modified(time).unwrap();
        };
        write_time(written + Duration::from_secs(60 * 60));
        assert!(remove(&paths, &job, true).is_err());
        assert!(job.path.exists());
        write_time(written);
        remove(&paths, &job, true).unwrap();
        assert!(!job.path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_playlist_folder_a_move_gave_a_new_index_is_told_from_a_foreign_one() {
        let _fat = OnFat::new();
        let (paths, root) = fixture();
        let job = job(&root, uuid::Uuid::new_v4().to_string(), "Playlist");
        claim(&job.path, &job.id).unwrap();
        let scratch = prepare_work(&job).unwrap();
        fs::create_dir(&scratch).unwrap();
        fs::write(scratch.join("1.mp4"), b"first").unwrap();
        fs::write(scratch.join("2.mp4"), b"second").unwrap();
        let result = TransferResult {
            path: scratch,
            bytes: 11,
            warning: None,
        };
        publish(&paths, &job, result).unwrap();
        assert_eq!(recovered(&paths, &job.id).unwrap().unwrap().path, job.path);

        let aside = root.join("out").join("aside");
        fs::rename(&job.path, &aside).unwrap();
        fs::create_dir(&job.path).unwrap();
        fs::write(job.path.join("own.txt"), b"user file").unwrap();
        assert!(remove(&paths, &job, true).is_err());
        assert_eq!(fs::read(job.path.join("own.txt")).unwrap(), b"user file");

        fs::remove_dir_all(&job.path).unwrap();
        fs::rename(&aside, &job.path).unwrap();
        remove(&paths, &job, true).unwrap();
        assert!(!job.path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_playlist_of_version_1_12_1_on_fat_goes_only_while_its_files_have_their_size() {
        let _fat = OnFat::new();
        let (paths, root) = fixture();
        let job = job(&root, uuid::Uuid::new_v4().to_string(), "Playlist");
        claim(&job.path, &job.id).unwrap();
        let scratch = prepare_work(&job).unwrap();
        fs::create_dir(&scratch).unwrap();
        fs::write(scratch.join("1.mp4"), b"first").unwrap();
        fs::write(scratch.join("2.mp4"), b"second").unwrap();
        let result = TransferResult {
            path: scratch,
            bytes: 11,
            warning: None,
        };
        publish(&paths, &job, result).unwrap();
        edit_journal(&paths, &job.id, |journal| {
            journal.as_object_mut().unwrap().remove("stamp").unwrap();
            for file in journal["files"].as_array_mut().unwrap() {
                file.as_object_mut().unwrap().remove("stamp").unwrap();
            }
        });

        // Another file in the same place of the folder has the same index.
        let item = job.path.join("1.mp4");
        fs::write(&item, b"the user's own").unwrap();
        let refusal = remove(&paths, &job, true).unwrap_err().to_string();
        assert_eq!(refusal, unproven_text());
        assert_eq!(fs::read(&item).unwrap(), b"the user's own");
        assert!(job.path.join("2.mp4").exists());
        // Nor does one go that has the size of a missing file as well.
        fs::write(&item, b"eleven byte").unwrap();
        fs::rename(job.path.join("2.mp4"), root.join("2.mp4")).unwrap();
        let refusal = remove(&paths, &job, true).unwrap_err().to_string();
        assert_eq!(refusal, unproven_text());
        assert!(item.exists());

        fs::rename(root.join("2.mp4"), job.path.join("2.mp4")).unwrap();
        fs::write(&item, b"first").unwrap();
        remove(&paths, &job, true).unwrap();
        assert!(!job.path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    /// The profile in the folder `name` of `root`, with a queue.
    fn profile(root: &Path, name: &str) -> (PathBuf, Claimant) {
        let path = root.join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(crate::paths::DATABASE_FILE), b"queue").unwrap();
        let claimant = Claimant::of(&path).unwrap();
        (path, claimant)
    }

    #[test]
    fn the_claim_of_a_deleted_profile_gives_way_to_one_job() {
        let (_, root) = fixture();
        let output = root.join("out").join("file.bin");
        let (path, deleted) = profile(&root, "deleted");
        let (_, own) = profile(&root, "own");
        let (_, third) = profile(&root, "third");
        claim_for(&output, "a job of the deleted profile", Some(&deleted)).unwrap();
        assert!(claim_for(&output, "too early", Some(&own)).is_err());

        fs::remove_dir_all(path).unwrap();
        claim_for(&output, "first", Some(&own)).unwrap();
        assert!(claim_for(&output, "second", Some(&third)).is_err());
        assert_eq!(fs::read_to_string(claim_path(&output)).unwrap(), "first");
        release(&output, "first").unwrap();
        claim_for(&output, "second", Some(&third)).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_new_profile_in_the_folder_of_a_deleted_one_takes_over_its_claims() {
        use std::os::windows::fs::FileTimesExt;
        let (_, root) = fixture();
        let output = root.join("out").join("file.bin");
        let (path, deleted) = profile(&root, "profile");
        claim_for(&output, "old job", Some(&deleted)).unwrap();
        fs::remove_dir_all(&path).unwrap();

        let (path, own) = profile(&root, "profile");
        let queue = path.join(crate::paths::DATABASE_FILE);
        let queue = OpenOptions::new().write(true).open(queue).unwrap();
        let later = SystemTime::now() + Duration::from_secs(60);
        queue
            .set_times(fs::FileTimes::new().set_created(later))
            .unwrap();
        claim_for(&output, "new job", Some(&own)).unwrap();
        assert_eq!(fs::read_to_string(claim_path(&output)).unwrap(), "new job");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_download_gets_the_name_a_deleted_profile_reserved() {
        let (paths, root) = fixture();
        let out = root.join("out");
        let (path, deleted) = profile(&root, "deleted");
        let (_, live) = profile(&root, "live");
        claim_for(&out.join("free.bin"), "old job", Some(&deleted)).unwrap();
        claim_for(&out.join("taken.bin"), "old job", Some(&live)).unwrap();
        fs::remove_dir_all(path).unwrap();

        let engine = crate::engine::Engine::open(paths.clone()).unwrap();
        for name in ["free.bin", "taken.bin"] {
            let request = AddRequest {
                url: format!("https://files.example/{name}"),
                filename: Some(name.into()),
                directory: Some(out.clone()),
                start_at: Some(chrono::Utc::now().timestamp() + 3600),
                ..Default::default()
            };
            engine.add(request).unwrap();
        }
        engine.shutdown();
        let mut store = crate::store::Store::open(&paths.database).unwrap();
        let jobs = store.load_jobs().unwrap();
        drop(store);
        let given = |path: PathBuf| jobs.iter().any(|job| job.path == path);
        assert!(given(out.join("free.bin")));
        assert!(given(crate::output::numbered(&out.join("taken.bin"), 1)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_claim_stands_while_its_profile_may_still_be_there() {
        let (_, root) = fixture();
        let (_, own) = profile(&root, "own");
        let stands = |claimant: Option<&Claimant>, profile_id: Option<&str>| {
            let output = root.join("out").join("file.bin");
            claim_for(&output, "old job", claimant).unwrap();
            if let Some(claimant) = claimant {
                let path = claimant.profile.join(PROFILE_ID_FILE);
                match profile_id {
                    Some(id) => fs::write(path, id).unwrap(),
                    None => drop(fs::remove_file(path)),
                }
            }
            let refused = claim_for(&output, "new job", Some(&own)).is_err();
            release(&output, "old job").unwrap();
            refused
        };
        // Version 1.12.1 names no profile.
        assert!(stands(None, None));
        // The queue is there, but the id was lost, or made anew after that.
        let (path, live) = profile(&root, "live");
        assert!(stands(Some(&live), None));
        assert!(stands(Some(&live), Some("another id")));

        fs::remove_dir_all(path).unwrap();
        let elsewhere = |computer: &str, volume: u32, id: &str| Claimant {
            computer: computer.into(),
            volume,
            profile: live.profile.clone(),
            id: id.into(),
        };
        let another_computer = elsewhere("another computer", live.volume, &live.id);
        assert!(stands(Some(&another_computer), None));
        let absent_volume = elsewhere(&live.computer, !live.volume, &live.id);
        assert!(stands(Some(&absent_volume), None));
        // This profile was moved to another folder.
        let moved = elsewhere(&live.computer, live.volume, &own.id);
        assert!(stands(Some(&moved), None));
        // Without any of these doubts it gives way.
        claim_for(&root.join("out").join("last.bin"), "old job", Some(&live)).unwrap();
        claim_for(&root.join("out").join("last.bin"), "new job", Some(&own)).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_temporary_write_leaves_no_partial_file() {
        let (_, root) = fixture();
        let temp = root.join(".record.tmp");
        let failed = write_temp(&temp, |file| {
            file.write_all(b"partial")?;
            Err(std::io::Error::other("disk full"))
        });
        assert!(failed.is_err());
        assert!(!temp.exists());

        write_temp(&temp, |file| file.write_all(b"whole")).unwrap();
        assert_eq!(fs::read(&temp).unwrap(), b"whole");
        fs::remove_dir_all(root).unwrap();
    }
}
