//! Opt-in browser transport. Data is bounded, counted by the transfer's record only after it is
//! on the disk, and never published without the engine's ordinary output verification.
use crate::{
    engine::Engine,
    model::{AddRequest, DownloadKind, TransferControl},
    paths::AppPaths,
};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::Duration,
};

pub const MAX_CHUNK_BYTES: usize = 512 * 1024;
const MAX_STREAMS: usize = 64;
const STATE_VERSION: u32 = 1;
/// The record is written again when the chunks after it reach this size, or with the first chunk
/// that comes this long after it. A transfer cut off by a crash goes on from its record.
const COMMIT_BYTES: u64 = 4 * 1024 * 1024;
const COMMIT_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Begin {
        id: String,
        total: Option<u64>,
        etag: Option<String>,
        #[serde(default)]
        restart: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender_pid: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender_started_at: Option<u64>,
    },
    OpenStream {
        id: String,
        token: String,
        stream_id: u32,
        role: String,
        format_id: Option<String>,
        language: Option<String>,
        total: Option<u64>,
        etag: Option<String>,
    },
    Chunk {
        id: String,
        token: String,
        stream_id: u32,
        sequence: u64,
        offset: u64,
        data: String,
        sha256: String,
        #[serde(default)]
        client_checkpoint: Option<serde_json::Value>,
    },
    SealStream {
        id: String,
        token: String,
        stream_id: u32,
        sha256: String,
    },
    Status {
        id: String,
        token: String,
    },
    BeginRequest {
        id: String,
        token: String,
        generation: u64,
        request_id: String,
    },
    EndRequest {
        id: String,
        token: String,
        generation: u64,
        request_id: String,
    },
    Finish {
        id: String,
        token: String,
        #[serde(default)]
        source_duration: Option<f64>,
    },
    Pause {
        id: String,
        token: String,
    },
    Release {
        id: String,
        generation: u64,
    },
    Cancel {
        id: String,
        token: String,
    },
}
impl Command {
    pub fn validate_frame(&self) -> Result<()> {
        if let Self::Finish {
            source_duration: Some(duration),
            ..
        } = self
        {
            if !duration.is_finite() || *duration <= 0.0 {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Tarayıcı manifest süresi geçersiz",
                        "The browser manifest duration is not valid"
                    )
                );
            }
        }
        if let Self::Chunk { data, sha256, .. } = self {
            if data.len() > MAX_CHUNK_BYTES.div_ceil(3) * 4 || sha256.len() != 64 {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Tarayıcı aktarım parçası sınırı aşıldı",
                        "The browser transfer chunk exceeds its size limit"
                    )
                );
            }
        }
        if let Self::BeginRequest {
            generation,
            request_id,
            ..
        }
        | Self::EndRequest {
            generation,
            request_id,
            ..
        } = self
        {
            if *generation == 0 || request_id.is_empty() || request_id.len() > 256 {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Tarayıcı bağlantı izni geçersiz",
                        "The browser connection permit is not valid"
                    )
                );
            }
        }
        Ok(())
    }
    fn id(&self) -> &str {
        match self {
            Self::Begin { id, .. }
            | Self::OpenStream { id, .. }
            | Self::Chunk { id, .. }
            | Self::SealStream { id, .. }
            | Self::Status { id, .. }
            | Self::BeginRequest { id, .. }
            | Self::EndRequest { id, .. }
            | Self::Finish { id, .. }
            | Self::Pause { id, .. }
            | Self::Release { id, .. }
            | Self::Cancel { id, .. } => id,
        }
    }
    fn token(&self) -> Option<&str> {
        match self {
            Self::Begin { .. } | Self::Release { .. } => None,
            Self::OpenStream { token, .. }
            | Self::Chunk { token, .. }
            | Self::SealStream { token, .. }
            | Self::Status { token, .. }
            | Self::BeginRequest { token, .. }
            | Self::EndRequest { token, .. }
            | Self::Finish { token, .. }
            | Self::Pause { token, .. }
            | Self::Cancel { token, .. } => Some(token),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamStatus {
    pub stream_id: u32,
    pub offset: u64,
    pub next_sequence: u64,
    pub sealed: bool,
    pub total: Option<u64>,
    pub etag: Option<String>,
    pub client_checkpoint: Option<serde_json::Value>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub job_id: String,
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_granted: Option<bool>,
    pub streams: Vec<StreamStatus>,
    pub max_chunk_bytes: usize,
    pub request: Option<Box<AddRequest>>,
    pub completed: bool,
}
#[derive(Debug, Clone)]
pub struct StreamFile {
    pub path: PathBuf,
    pub role: String,
    pub format_id: Option<String>,
    pub language: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct StreamState {
    role: String,
    format_id: Option<String>,
    language: Option<String>,
    total: Option<u64>,
    etag: Option<String>,
    offset: u64,
    sequence: u64,
    last_offset: u64,
    last_hash: String,
    sealed: bool,
    #[serde(default)]
    client_checkpoint: Option<serde_json::Value>,
}
#[derive(Clone, Serialize, Deserialize)]
struct State {
    version: u32,
    job_id: String,
    token: String,
    /// The engine's generation of the transfer whose begin issued `token`.
    #[serde(default)]
    generation: u64,
    /// `source_key` at the last begin, which version 1.12.1 compares.
    source: String,
    /// `selection_key` at the last begin. A record of version 1.12.1 has none.
    #[serde(default)]
    selection: Option<String>,
    /// Whether a finish began to put the received file in the work folder: a file found there
    /// is this transfer's.
    #[serde(default)]
    placing: bool,
    cancelled: bool,
    streams: BTreeMap<u32, StreamState>,
}
impl State {
    /// Whether the received bytes belong to the source and the selection of `request`.
    fn is_for(&self, request: &AddRequest) -> Result<bool> {
        Ok(match &self.selection {
            Some(selection) => *selection == selection_key(request)?,
            None => self.source == source_key(request)?,
        })
    }
}
fn source_key(request: &AddRequest) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(request)?)))
}
/// `source_key` without what the user can change on a job that has received bytes: its queue,
/// its start time and its speed limit.
fn selection_key(request: &AddRequest) -> Result<String> {
    source_key(&AddRequest {
        queue_id: None,
        start_at: None,
        speed_limit_kib: None,
        ..request.clone()
    })
}
fn committed_bytes(state: &State) -> Result<u64> {
    state
        .streams
        .values()
        .try_fold(0u64, |sum, s| sum.checked_add(s.offset))
        .context(crate::i18n::ui(
            "Toplam aktarım boyutu taştı",
            "The total transfer size overflowed",
        ))
}
fn checked_path(path: &Path) -> Result<()> {
    if path.exists() && fs::symlink_metadata(path)?.file_attributes() & 0x400 != 0 {
        bail!(
            "{}",
            crate::i18n::ui(
                "Tarayıcı çalışma alanı yönlendirme içeriyor",
                "The browser work folder contains a reparse point"
            )
        );
    }
    Ok(())
}
fn state_path(root: &Path) -> PathBuf {
    root.join("state.dpapi")
}
fn stream_path(root: &Path, id: u32) -> PathBuf {
    root.join(format!("stream-{id:08}.bin"))
}
/// The state of a transfer whose record does not count its last chunks yet.
struct Ahead {
    state: State,
    /// The streams those chunks belong to, and their size.
    streams: BTreeSet<u32>,
    bytes: u64,
}
/// By the folder of the transfer. The transfer's output lock is held for each access.
fn ahead() -> MutexGuard<'static, BTreeMap<PathBuf, Ahead>> {
    static AHEAD: Mutex<BTreeMap<PathBuf, Ahead>> = Mutex::new(BTreeMap::new());
    AHEAD.lock().unwrap_or_else(|e| e.into_inner())
}
/// Writes `state` as the record, after the bytes it counts are on the disk. When only the record
/// cannot be written, the transfer goes on from what it has received; when the bytes cannot be
/// flushed, they may be lost, and it goes on from its last record.
fn save(root: &Path, state: &State) -> Result<()> {
    let written = ahead().remove(root);
    for id in written.iter().flat_map(|ahead| &ahead.streams) {
        let file = OpenOptions::new()
            .write(true)
            .open(stream_path(root, *id))?;
        file.sync_all()?;
    }
    let sealed = crate::secure::seal(serde_json::to_string(state)?)?;
    let saved = crate::recovery::atomic_write(&state_path(root), sealed.as_bytes());
    if let (Err(_), Some(written)) = (&saved, written) {
        ahead().insert(root.to_owned(), written);
    }
    saved
}
/// Takes `state`, which counts `bytes` just written to the stream `id`, and writes the record
/// when it is due.
fn advance(root: &Path, state: &State, id: u32, bytes: u64) -> Result<()> {
    let recorded = fs::metadata(state_path(root))?.modified()?;
    let mut due = recorded.elapsed().is_ok_and(|age| age >= COMMIT_INTERVAL);
    {
        let mut ahead = ahead();
        let (mut streams, earlier) = ahead
            .remove(root)
            .map(|ahead| (ahead.streams, ahead.bytes))
            .unwrap_or_default();
        streams.insert(id);
        let bytes = earlier + bytes;
        due |= bytes >= COMMIT_BYTES;
        let next = Ahead {
            state: state.clone(),
            streams,
            bytes,
        };
        ahead.insert(root.to_owned(), next);
    }
    if due {
        save(root, state)?;
    }
    Ok(())
}
fn load(root: &Path) -> Result<State> {
    if let Some(ahead) = ahead().get(root) {
        return Ok(ahead.state.clone());
    }
    checked_path(&state_path(root))?;
    if fs::metadata(state_path(root))?.len() > 1024 * 1024 {
        bail!(
            "{}",
            crate::i18n::ui(
                "Tarayıcı aktarım kaydı çok büyük",
                "The browser transfer record is too large"
            )
        );
    }
    let state: State = serde_json::from_str(&crate::secure::unseal(&fs::read_to_string(
        state_path(root),
    )?)?)?;
    if state.version != STATE_VERSION || state.streams.len() > MAX_STREAMS {
        bail!(
            "{}",
            crate::i18n::ui(
                "Tarayıcı aktarım kayıt sürümü geçersiz",
                "The browser transfer record version is not valid"
            )
        );
    }
    Ok(state)
}
fn digest_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut buffer = [0u8; 64 * 1024];
    let mut hash = Sha256::new();
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(hex::encode(hash.finalize()))
}
/// The job's request as the extension receives it, with a transfer grant or a source-refresh
/// ticket. The relay reads the address, the page and frame identity, the quality and track
/// selection and the subtitle access; the cookies, the request headers, the page markup, the
/// destination folder and every user name and password in an address stay in the app, and of a
/// subtitle's headers all that a browser does not send itself.
pub(crate) fn relay_request(request: &AddRequest) -> AddRequest {
    let mut request = request.clone();
    request.session_cookies.clear();
    request.headers.clear();
    request.page_html = None;
    request.directory = None;
    remove_login(&mut request.url);
    for address in [
        &mut request.original_url,
        &mut request.referer,
        &mut request.page_url,
        &mut request.top_page_url,
    ] {
        address.iter_mut().for_each(remove_login);
    }
    if let Some(identity) = &mut request.source_identity {
        remove_login(&mut identity.page_url);
    }
    for subtitle in &mut request.external_subtitles {
        remove_login(&mut subtitle.url);
        subtitle.referer.iter_mut().for_each(remove_login);
        subtitle.headers.retain(|name, _| {
            crate::bridge::BROWSER_HEADERS.contains(&name.to_ascii_lowercase().as_str())
        });
    }
    request
}
/// Takes the user name and password out of an address; any other address stays as it is written.
fn remove_login(address: &mut String) {
    let Ok(mut url) = url::Url::parse(address) else {
        return;
    };
    if url.username().is_empty() && url.password().is_none() {
        return;
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    *address = url.into();
}
fn response(state: &State, request: Option<Box<AddRequest>>) -> Response {
    Response {
        job_id: state.job_id.clone(),
        token: request.as_ref().map(|_| state.token.clone()),
        sender_generation: None,
        request_granted: None,
        max_chunk_bytes: MAX_CHUNK_BYTES,
        request,
        completed: false,
        streams: state
            .streams
            .iter()
            .map(|(id, s)| StreamStatus {
                stream_id: *id,
                offset: s.offset,
                next_sequence: s.sequence,
                sealed: s.sealed,
                total: s.total,
                etag: s.etag.clone(),
                client_checkpoint: s.client_checkpoint.clone(),
            })
            .collect(),
    }
}
fn new_stream(
    role: String,
    format_id: Option<String>,
    language: Option<String>,
    total: Option<u64>,
    etag: Option<String>,
) -> Result<StreamState> {
    if !matches!(role.as_str(), "file" | "video" | "audio" | "subtitle")
        || format_id.as_ref().is_some_and(|v| v.len() > 200)
        || language.as_ref().is_some_and(|v| v.len() > 64)
        || etag
            .as_ref()
            .is_some_and(|v| v.len() > 8192 || v.contains(['\r', '\n']))
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Geçersiz tarayıcı akışı tanımı",
                "The browser stream definition is not valid"
            )
        );
    }
    Ok(StreamState {
        role,
        format_id,
        language,
        total,
        etag,
        offset: 0,
        sequence: 0,
        last_offset: 0,
        last_hash: String::new(),
        sealed: false,
        client_checkpoint: None,
    })
}

/// Makes the one file at `output` of the received `streams`.
fn place(
    paths: &AppPaths,
    request: &AddRequest,
    streams: &[StreamFile],
    output: &Path,
) -> Result<()> {
    let control = TransferControl::default();
    match streams {
        [file] if file.role == "file" => {
            crate::media::place_browser_file(paths, request, &file.path, output, &control)
        }
        _ if request.kind == DownloadKind::File => bail!(
            "{}",
            crate::i18n::ui(
                "Ham dosya isteği çoklu medya akışına çevrilemez",
                "A raw file request cannot be turned into a multi-stream media job"
            )
        ),
        _ => crate::media::mux_browser_streams(paths, request, streams, output, &control),
    }
}

pub fn dispatch(paths: &AppPaths, engine: &Engine, command: Command) -> Result<Response> {
    command.validate_frame()?;
    uuid::Uuid::parse_str(command.id()).context(crate::i18n::ui(
        "Tarayıcı iş kimliği geçersiz",
        "The browser job ID is not valid",
    ))?;
    if let Command::Release { id, generation } = &command {
        engine.release_browser_transfer(id, *generation)?;
        return Ok(Response {
            job_id: id.clone(),
            token: None,
            sender_generation: None,
            request_granted: None,
            streams: Vec::new(),
            max_chunk_bytes: MAX_CHUNK_BYTES,
            request: None,
            completed: false,
        });
    }
    let sender = match &command {
        Command::Begin {
            sender_pid: Some(pid),
            sender_started_at: Some(started_at),
            restart,
            ..
        } => Some((*pid, *started_at, *restart)),
        Command::Begin { .. } => bail!(
            "{}",
            crate::i18n::ui(
                "Tarayıcı aktarım gönderici kimliği eksik",
                "The browser transfer sender identity is missing"
            )
        ),
        _ => None,
    };
    let is_begin = sender.is_some();
    let (job, generation) = if let Some((sender_pid, sender_started_at, restart)) = sender {
        engine.begin_browser_transfer(command.id(), sender_pid, sender_started_at, restart)?
    } else {
        engine.browser_transfer_job(command.id())?
    };
    let mut authenticated = is_begin;
    let operation = (|| {
        let scratch = crate::recovery::prepare_work(&job)?;
        let parent = scratch.parent().context(crate::i18n::ui(
            "Çalışma alanı yok",
            "The work folder is missing",
        ))?;
        let root = parent.join("browser-transfer");
        checked_path(&root)?;
        fs::create_dir_all(&root)?;
        let _lock = crate::output::OutputLock::acquire(&root.join("receiver"))?;
        if let Command::Begin {
            total,
            etag,
            restart,
            ..
        } = &command
        {
            let mut state = if state_path(&root).exists() && !restart {
                let value = load(&root)?;
                if value.job_id != job.id || !value.is_for(&job.request)? {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Kaynak veya seçim değişti; eski aktarım korundu. Açık yeniden başlama gerekli.",
                            "The source or selection changed; the previous transfer was kept. An explicit restart is required.",
                        )
                    );
                }
                if value.cancelled {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "İptal edilen aktarım için açık yeniden başlama gerekli",
                            "An explicit restart is required for a cancelled transfer"
                        )
                    );
                }
                if let Some(stream) = value.streams.get(&0) {
                    if stream.offset > 0
                        && (stream.total != *total
                            || stream.etag != *etag
                            || etag.as_deref().is_none_or(|v| v.starts_with("W/")))
                    {
                        bail!(
                            "{}",
                            crate::i18n::ui(
                                "Sürdürme kimliği doğrulanamadı; eski veriler korundu",
                                "The resume identity could not be verified; the previous data was kept",
                            )
                        );
                    }
                }
                value
            } else {
                ahead().remove(&root);
                if *restart && (state_path(&root).exists() || scratch.exists()) {
                    checked_path(&scratch)?;
                    let archive = parent.join(format!(
                        "browser-transfer-previous-{}",
                        uuid::Uuid::new_v4()
                    ));
                    fs::rename(&root, &archive).context(crate::i18n::ui(
                        "Eski tarayıcı verileri korunamadı",
                        "The previous browser data could not be preserved",
                    ))?;
                    fs::create_dir_all(&root)?;
                    if scratch.exists() {
                        fs::rename(
                            &scratch,
                            archive.join(scratch.file_name().context(crate::i18n::ui(
                                "Doğrulama hedef adı yok",
                                "The verification target has no file name",
                            ))?),
                        )
                        .context(crate::i18n::ui(
                            "Önceki doğrulama çıktısı korunamadı",
                            "The previous verification output could not be preserved",
                        ))?;
                    }
                }
                let mut streams = BTreeMap::new();
                streams.insert(
                    0,
                    new_stream("file".into(), None, None, *total, etag.clone())?,
                );
                State {
                    version: STATE_VERSION,
                    job_id: job.id.clone(),
                    token: String::new(),
                    generation: 0,
                    source: String::new(),
                    selection: None,
                    placing: false,
                    cancelled: false,
                    streams,
                }
            };
            state.token = format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
            state.generation = generation;
            state.source = source_key(&job.request)?;
            state.selection = Some(selection_key(&job.request)?);
            save(&root, &state)?;
            engine.browser_transfer_prepared(&job.id, generation, committed_bytes(&state)?)?;
            let mut result = response(&state, Some(Box::new(relay_request(&job.request))));
            result.sender_generation = Some(generation);
            return Ok(result);
        }
        let mut state = load(&root)?;
        // The token of a transfer that ended stays here until the next begin replaces it; a
        // command that carries it belongs to that transfer, not to the one the engine runs now.
        if state.job_id != job.id
            || state.cancelled
            || command.token() != Some(state.token.as_str())
            || state.generation != generation
            || !state.is_for(&job.request)?
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarım yetkisi geçersiz veya iptal edilmiş",
                    "The browser transfer authorization is not valid or was cancelled"
                )
            );
        }
        authenticated = true;
        match &command {
            Command::BeginRequest {
                generation: request_generation,
                request_id,
                ..
            } => {
                if *request_generation != generation {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Tarayıcı bağlantı izni aktarım nesliyle eşleşmiyor",
                            "The browser connection permit does not match the transfer generation"
                        )
                    );
                }
                let mut result = response(&state, None);
                result.request_granted =
                    Some(engine.try_begin_browser_request(&job.id, generation, request_id)?);
                return Ok(result);
            }
            Command::EndRequest {
                generation: request_generation,
                request_id,
                ..
            } => {
                if *request_generation != generation {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Tarayıcı bağlantı izni aktarım nesliyle eşleşmiyor",
                            "The browser connection permit does not match the transfer generation"
                        )
                    );
                }
                engine.end_browser_request(&job.id, generation, request_id)?;
                return Ok(response(&state, None));
            }
            _ => {}
        }
        match command {
            Command::OpenStream {
                stream_id,
                role,
                format_id,
                language,
                total,
                etag,
                ..
            } => {
                if stream_id == 0
                    || (!state.streams.contains_key(&stream_id)
                        && state.streams.len() >= MAX_STREAMS)
                {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Akış kimliği veya sayısı sınırı aşıldı",
                            "The stream ID or stream count exceeds its limit"
                        )
                    );
                }
                if let Some(old) = state.streams.get(&stream_id) {
                    if old.role != role
                        || old.format_id != format_id
                        || old.language != language
                        || old.total != total
                        || old.etag != etag
                    {
                        bail!(
                            "{}",
                            crate::i18n::ui(
                                "Akış kimliği değişti; var olan parça korunuyor",
                                "The stream identity changed; the existing part is kept"
                            )
                        );
                    }
                    if let Some(total) = old.total {
                        crate::output::require_space(
                            &stream_path(&root, stream_id),
                            total.saturating_sub(old.offset),
                        )?;
                    }
                } else {
                    let stream = new_stream(role, format_id, language, total, etag)?;
                    if let Some(total) = stream.total {
                        crate::output::require_space(&stream_path(&root, stream_id), total)?;
                    }
                    state.streams.insert(stream_id, stream);
                    save(&root, &state)?;
                }
            }
            Command::Chunk {
                stream_id,
                sequence,
                offset,
                data,
                sha256,
                client_checkpoint,
                ..
            } => {
                if client_checkpoint
                    .as_ref()
                    .is_some_and(|v| v.to_string().len() > 4096)
                {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Tarayıcı sürdürme kontrol kaydı çok büyük",
                            "The browser resume checkpoint is too large"
                        )
                    );
                }
                let stream = state.streams.get_mut(&stream_id).context(crate::i18n::ui(
                    "Akış açılmadı",
                    "The stream was not opened",
                ))?;
                let bytes = STANDARD.decode(data).context(crate::i18n::ui(
                    "Geçersiz parça kodlaması",
                    "The chunk encoding is not valid",
                ))?;
                if bytes.is_empty()
                    || bytes.len() > MAX_CHUNK_BYTES
                    || hex::encode(Sha256::digest(&bytes)) != sha256
                {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Tarayıcı parça hash veya boyutu geçersiz",
                            "The browser chunk hash or size is not valid"
                        )
                    );
                }
                if sequence.checked_add(1) == Some(stream.sequence)
                    && offset == stream.last_offset
                    && sha256 == stream.last_hash
                {
                    return Ok(response(&state, None));
                }
                if stream.sealed || sequence != stream.sequence || offset != stream.offset {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Tarayıcı parçası sıra/ofset eşleşmiyor",
                            "The browser chunk sequence or offset does not match"
                        )
                    );
                }
                let end = offset
                    .checked_add(bytes.len() as u64)
                    .context(crate::i18n::ui(
                        "Parça ofseti taştı",
                        "The chunk offset overflowed",
                    ))?;
                if stream.total.is_some_and(|total| end > total) {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Tarayıcı verisi beklenen boyutu aşıyor",
                            "The browser data exceeds the expected size"
                        )
                    );
                }
                let path = stream_path(&root, stream_id);
                checked_path(&path)?;
                let mut file = OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(&path)?;
                if file.metadata()?.len() < offset {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Onaylanmış tarayıcı verisi eksik; sürdürme durduruldu",
                            "Acknowledged browser data is missing; resuming was stopped"
                        )
                    );
                }
                file.set_len(offset)?; // A tail the record did not count is received again.
                file.seek(SeekFrom::Start(offset))?;
                file.write_all(&bytes).map_err(|error| {
                    let message = crate::i18n::ui_format!(
                        "Tarayıcı verisi diske yazılamadı: {error}",
                        "The browser data could not be written to disk: {error}",
                        error = error
                    );
                    anyhow::Error::from(error).context(message)
                })?;
                stream.last_offset = offset;
                stream.offset = end;
                stream.sequence = sequence.checked_add(1).context(crate::i18n::ui(
                    "Parça sırası taştı",
                    "The chunk sequence overflowed",
                ))?;
                stream.last_hash = sha256;
                stream.client_checkpoint = client_checkpoint;
                advance(&root, &state, stream_id, bytes.len() as u64)?;
                let committed = committed_bytes(&state)?;
                let total = state
                    .streams
                    .values()
                    .filter(|s| s.offset > 0 || s.total.is_some())
                    .try_fold(0u64, |sum, s| sum.checked_add(s.total?));
                engine.browser_transfer_progress(&job.id, generation, committed, total)?;
            }
            Command::SealStream {
                stream_id, sha256, ..
            } => {
                let stream = state.streams.get_mut(&stream_id).context(crate::i18n::ui(
                    "Akış açılmadı",
                    "The stream was not opened",
                ))?;
                if stream.offset == 0 || stream.total.is_some_and(|total| total != stream.offset) {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Tarayıcı akışı eksik kaldı",
                            "The browser stream is incomplete"
                        )
                    );
                }
                let path = stream_path(&root, stream_id);
                checked_path(&path)?;
                if fs::metadata(&path)?.len() != stream.offset || digest_file(&path)? != sha256 {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Tarayıcı akışı SHA-256 doğrulaması başarısız",
                            "The browser stream failed SHA-256 verification"
                        )
                    );
                }
                stream.sealed = true;
                save(&root, &state)?;
            }
            Command::Status { .. } => {}
            Command::Pause { .. } | Command::Cancel { .. } => {
                state.cancelled = matches!(command, Command::Cancel { .. });
                state.token.clear();
                save(&root, &state)?;
                engine.pause_browser_transfer(&job.id, generation)?;
            }
            Command::Finish {
                source_duration, ..
            } => {
                let streams: Vec<_> = state
                    .streams
                    .iter()
                    .filter(|(id, s)| **id != 0 || s.offset > 0)
                    .collect();
                if streams.is_empty() || streams.iter().any(|(_, s)| s.offset == 0 || !s.sealed) {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Bütün akışlar hash ile doğrulanmadan tamamlanamaz",
                            "The transfer cannot finish before every stream is verified by hash"
                        )
                    );
                }
                // A finish that ended before the engine took the file over left it there: it moved
                // the only stream, or wrote the file from the streams after it recorded `placing`.
                let placed = scratch.exists();
                if placed
                    && !state.placing
                    && streams
                        .iter()
                        .any(|(id, _)| stream_path(&root, **id).exists())
                {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Doğrulama hedefi zaten var; eski dosya korundu",
                            "The verification target already exists; the old file was kept"
                        )
                    );
                }
                let files: Vec<_> = streams
                    .iter()
                    .map(|(id, s)| StreamFile {
                        path: stream_path(&root, **id),
                        role: s.role.clone(),
                        format_id: s.format_id.clone(),
                        language: s.language.clone(),
                    })
                    .collect();
                if !placed {
                    state.placing = true;
                    save(&root, &state)?;
                    place(paths, &job.request, &files, &scratch)?;
                }
                let bytes = fs::metadata(&scratch)?.len();
                let verified =
                    if matches!(job.request.kind, DownloadKind::Video | DownloadKind::Audio) {
                        crate::media::verify_external_result(
                            paths,
                            &job.request,
                            &scratch,
                            &files,
                            source_duration,
                            job.request.full_verification,
                        )?
                    } else {
                        crate::engine::verify_file_result(
                            &scratch,
                            job.request.checksum.as_deref(),
                        )?
                    };
                if verified != bytes {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Tarayıcı aktarımı doğrulama boyutuyla eşleşmiyor",
                            "The browser transfer does not match the verified size"
                        )
                    );
                }
                engine.finish_browser_transfer(&job.id, generation, scratch, bytes)?;
                let mut result = response(&state, None);
                result.completed = true;
                return Ok(result);
            }
            Command::Begin { .. }
            | Command::BeginRequest { .. }
            | Command::EndRequest { .. }
            | Command::Release { .. } => unreachable!(),
        }
        Ok(response(&state, None))
    })();
    if operation.is_err() && authenticated {
        let _ = engine.pause_browser_transfer(&job.id, generation);
    }
    operation
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        AudioSelection, ExternalSubtitle, ScopedCookie, SourceIdentity, SubtitleSelection,
    };
    use std::time::SystemTime;

    const MARKUP: &str = "<html><body>account page of the signed-in user</body></html>";

    /// Every field is spelled out, so a field added to the request has to be given a value
    /// here before the comparison below accepts or rejects it.
    fn job_request() -> AddRequest {
        AddRequest {
            url: "https://media.example/master.m3u8".into(),
            original_url: Some("https://site.example/get/1".into()),
            kind: DownloadKind::Video,
            filename: Some("film.mp4".into()),
            directory: Some(PathBuf::from(r"D:\private\downloads")),
            queue_id: Some("queue-1".into()),
            headers: [
                ("User-Agent", "agent"),
                ("Cookie", "sid=1"),
                ("authorization", "Bearer token"),
                ("X-Api-Key", "key"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .into(),
            session_cookies: vec![ScopedCookie {
                name: "sid".into(),
                value: "1".into(),
                domain: "media.example".into(),
                ..Default::default()
            }],
            referer: Some("https://site.example/".into()),
            page_url: Some("https://site.example/watch".into()),
            top_page_url: Some("https://site.example/".into()),
            page_html: Some(MARKUP.into()),
            source_identity: Some(SourceIdentity {
                video_id: "v1".into(),
                frame_id: 3,
                document_id: Some("doc".into()),
                page_url: "https://site.example/watch".into(),
            }),
            format_id: Some("fmt-1".into()),
            video_format_id: Some("hls-720".into()),
            container: Some("mkv".into()),
            max_height: Some(1080),
            exact_height: Some(720),
            audio_format_id: Some("audio-en".into()),
            audio_language: Some("en".into()),
            audio_tracks: vec![AudioSelection {
                id: "audio-de".into(),
                language: Some("de".into()),
            }],
            subtitle_mode: Some("manual".into()),
            external_subtitles: vec![ExternalSubtitle {
                url: "https://media.example/en.vtt".into(),
                language: "en".into(),
                label: "English".into(),
                kind: "subtitles".into(),
                is_default: true,
                headers: [("Origin".to_owned(), "https://site.example".to_owned())].into(),
                referer: Some("https://site.example/".into()),
            }],
            request_id: Some("request-1".into()),
            audio_format: Some("m4a".into()),
            expected_audio: Some(true),
            subtitle_languages: vec!["en".into()],
            subtitle_tracks: vec![SubtitleSelection {
                language: "tr".into(),
                automatic: true,
            }],
            playlist: true,
            connections: Some(4),
            checksum: Some("ab".repeat(32)),
            start_at: Some(1_900_000_000),
            speed_limit_kib: Some(512),
            playlist_items: Some("1-3".into()),
            publish_as: None,
            full_verification: true,
            live_from_start: true,
            embed_tags: Some(true),
        }
    }

    #[test]
    fn the_copy_for_the_extension_carries_no_page_markup() {
        let copy = relay_request(&job_request());
        assert!(copy.page_html.is_none());
        let wire = serde_json::to_string(&copy).unwrap();
        assert!(!wire.contains("page_html"), "{wire}");
        assert!(!wire.contains(MARKUP), "{wire}");
    }

    #[test]
    fn the_copy_for_the_extension_keeps_what_the_relay_reads_and_drops_the_rest() {
        let job = job_request();
        let mut expected = serde_json::to_value(&job).unwrap();
        let fields = expected.as_object_mut().unwrap();
        fields.insert("headers".into(), serde_json::json!({}));
        fields.insert("session_cookies".into(), serde_json::json!([]));
        fields.insert("directory".into(), serde_json::Value::Null);
        fields.remove("page_html");
        assert_eq!(serde_json::to_value(relay_request(&job)).unwrap(), expected);
    }

    #[test]
    fn the_copy_for_the_extension_carries_no_login_and_only_a_browsers_subtitle_headers() {
        let mut job = job_request();
        let plain = serde_json::to_value(relay_request(&job)).unwrap();
        let with_login =
            |address: &str| address.replacen("https://", "https://me:SECRET-PASSWORD@", 1);
        job.url = with_login(&job.url);
        for address in [
            &mut job.original_url,
            &mut job.referer,
            &mut job.page_url,
            &mut job.top_page_url,
        ] {
            *address = address.as_deref().map(with_login);
        }
        let identity = job.source_identity.as_mut().unwrap();
        identity.page_url = with_login(&identity.page_url);
        let subtitle = &mut job.external_subtitles[0];
        subtitle.url = with_login(&subtitle.url);
        subtitle.referer = subtitle.referer.as_deref().map(with_login);
        for name in ["Cookie", "authorization", "X-Api-Key"] {
            subtitle.headers.insert(name.into(), "SECRET-HEADER".into());
        }
        assert_eq!(serde_json::to_value(relay_request(&job)).unwrap(), plain);
    }

    fn this_process_started_at() -> u64 {
        use windows_sys::Win32::{
            Foundation::FILETIME,
            System::Threading::{GetCurrentProcess, GetProcessTimes},
        };
        let mut times = [FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        }; 4];
        let [created, exited, kernel, user] = &mut times;
        let read = unsafe { GetProcessTimes(GetCurrentProcess(), created, exited, kernel, user) };
        assert_ne!(read, 0);
        u64::from(times[0].dwLowDateTime) | (u64::from(times[0].dwHighDateTime) << 32)
    }

    /// A profile whose one job, the raw file `archive.bin`, is authorized for a browser transfer,
    /// and the extension's side of that transfer: one stream with the id 1.
    struct Transfer {
        root: PathBuf,
        paths: AppPaths,
        engine: Engine,
        id: String,
    }

    impl Transfer {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "ssdownload-browser-transfer-{}",
                uuid::Uuid::new_v4()
            ));
            let paths = AppPaths::new(root.clone()).unwrap();
            let engine = Engine::open(paths.clone()).unwrap();
            let mut settings = engine.snapshot().settings;
            settings.experimental_browser_transfer = true;
            engine.update_settings(settings).unwrap();
            let id = engine
                .add(AddRequest {
                    url: "https://files.example/archive.bin".into(),
                    kind: DownloadKind::File,
                    filename: Some("archive.bin".into()),
                    directory: Some(root.join("out")),
                    start_at: Some(chrono::Utc::now().timestamp() + 3600),
                    ..Default::default()
                })
                .unwrap()
                .remove(0);
            engine.shutdown();
            let mut store = crate::store::Store::open(&paths.database).unwrap();
            let mut job = store.load_jobs().unwrap().remove(0);
            job.request.start_at = None;
            job.state = crate::model::JobState::Paused;
            job.browser_transfer_authorized = true;
            store.save_job(&job).unwrap();
            drop(store);
            let engine = Engine::open(paths.clone()).unwrap();
            Self {
                root,
                paths,
                engine,
                id,
            }
        }

        fn send(&self, command: Command) -> Result<Response> {
            dispatch(&self.paths, &self.engine, command)
        }

        fn begin(&self) -> Result<Response> {
            self.send(Command::Begin {
                id: self.id.clone(),
                total: None,
                etag: None,
                restart: false,
                sender_pid: Some(std::process::id()),
                sender_started_at: Some(this_process_started_at()),
            })
        }

        /// Begins the transfer, opens its stream of `total` bytes and returns the token.
        fn started(&self, total: u64) -> String {
            let token = self.begin().unwrap().token.unwrap();
            self.send(Command::OpenStream {
                id: self.id.clone(),
                token: token.clone(),
                stream_id: 1,
                role: "file".into(),
                format_id: None,
                language: None,
                total: Some(total),
                etag: Some("\"archive\"".into()),
            })
            .unwrap();
            token
        }

        fn chunk(&self, token: &str, sequence: u64, offset: u64, bytes: &[u8]) -> Result<Response> {
            self.send(Command::Chunk {
                id: self.id.clone(),
                token: token.into(),
                stream_id: 1,
                sequence,
                offset,
                data: STANDARD.encode(bytes),
                sha256: hex::encode(Sha256::digest(bytes)),
                client_checkpoint: None,
            })
        }

        fn seal(&self, token: &str, bytes: &[u8]) {
            self.send(Command::SealStream {
                id: self.id.clone(),
                token: token.into(),
                stream_id: 1,
                sha256: hex::encode(Sha256::digest(bytes)),
            })
            .unwrap();
        }

        fn finish(&self, token: &str) -> Result<Response> {
            self.send(Command::Finish {
                id: self.id.clone(),
                token: token.into(),
                source_duration: None,
            })
        }

        fn pause(&self, token: &str) {
            self.send(Command::Pause {
                id: self.id.clone(),
                token: token.into(),
            })
            .unwrap();
        }

        fn work_dir(&self) -> PathBuf {
            let snapshot = self.engine.snapshot();
            snapshot.jobs[0].work_dir.clone().unwrap()
        }

        /// Sets the time of the last record.
        fn set_recorded(&self, time: SystemTime) {
            let record = state_path(&self.work_dir().join("browser-transfer"));
            let record = OpenOptions::new().write(true).open(record).unwrap();
            record.set_modified(time).unwrap();
        }

        /// Ends the app as a crash does, with what is on the disk left, and starts it again.
        fn crash(&mut self) {
            let root = self.work_dir().join("browser-transfer");
            self.engine.shutdown();
            ahead().remove(&root);
            self.engine = Engine::open(self.paths.clone()).unwrap();
        }

        /// How many bytes of the stream the receiver holds, as its answer tells the extension.
        fn held(response: &Response) -> u64 {
            let stream = response.streams.iter().find(|stream| stream.stream_id == 1);
            stream.unwrap().offset
        }
    }

    impl Drop for Transfer {
        fn drop(&mut self) {
            self.engine.shutdown();
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn a_speed_limit_set_during_a_transfer_does_not_end_it() {
        let transfer = Transfer::new();
        let token = transfer.started(8);
        transfer.chunk(&token, 0, 0, b"1234").unwrap();
        transfer
            .engine
            .set_speed_limit(vec![transfer.id.clone()], 512)
            .unwrap();
        transfer.chunk(&token, 1, 4, b"5678").unwrap();
        transfer.seal(&token, b"12345678");
        assert!(transfer.finish(&token).unwrap().completed);
    }

    #[test]
    fn a_paused_transfer_moved_to_another_queue_goes_on_from_its_bytes() {
        let transfer = Transfer::new();
        let token = transfer.started(8);
        transfer.chunk(&token, 0, 0, b"1234").unwrap();
        transfer.pause(&token);
        let queue = transfer.engine.create_queue("Second".into()).unwrap();
        transfer
            .engine
            .move_to_queue(vec![transfer.id.clone()], queue)
            .unwrap();
        assert_eq!(Transfer::held(&transfer.begin().unwrap()), 4);
    }

    /// Versions up to 1.12.1 identify the source by the hash of the whole request alone.
    #[test]
    fn a_transfer_paused_by_version_1_12_1_goes_on_and_its_record_stays_readable_there() {
        let transfer = Transfer::new();
        let token = transfer.started(8);
        let (job, _) = transfer.engine.browser_transfer_job(&transfer.id).unwrap();
        let fingerprint = hex::encode(Sha256::digest(serde_json::to_vec(&job.request).unwrap()));
        transfer.chunk(&token, 0, 0, b"1234").unwrap();
        transfer.pause(&token);

        let path = state_path(&job.work_dir.unwrap().join("browser-transfer"));
        let record = crate::secure::unseal(&fs::read_to_string(&path).unwrap()).unwrap();
        let mut record: serde_json::Value = serde_json::from_str(&record).unwrap();
        assert_eq!(record["source"], fingerprint.as_str());
        let known = [
            "version",
            "job_id",
            "token",
            "generation",
            "source",
            "cancelled",
            "streams",
        ];
        let fields = record.as_object_mut().unwrap();
        fields.retain(|name, _| known.contains(&name.as_str()));
        assert_eq!(fields.len(), known.len());
        fs::write(&path, crate::secure::seal(record.to_string()).unwrap()).unwrap();

        assert_eq!(Transfer::held(&transfer.begin().unwrap()), 4);
    }

    #[test]
    fn a_transfer_cut_off_by_a_crash_goes_on_from_its_last_record() {
        let hour = Duration::from_secs(60 * 60);
        let mut transfer = Transfer::new();
        let token = transfer.started(12);
        transfer.set_recorded(SystemTime::now() - hour);
        transfer.chunk(&token, 0, 0, b"1234").unwrap();
        // The next chunk comes right after the record.
        transfer.set_recorded(SystemTime::now() + hour);
        let answer = transfer.chunk(&token, 1, 4, b"lost").unwrap();
        assert_eq!(Transfer::held(&answer), 8);

        transfer.crash();
        let begun = transfer.begin().unwrap();
        assert_eq!(Transfer::held(&begun), 4);
        let token = begun.token.unwrap();
        transfer.chunk(&token, 1, 4, b"5678").unwrap();
        transfer.chunk(&token, 2, 8, b"9012").unwrap();
        transfer.seal(&token, b"123456789012");
        assert!(transfer.finish(&token).unwrap().completed);
        let saved = transfer.root.join("out").join("archive.bin");
        assert_eq!(fs::read(saved).unwrap(), b"123456789012");
    }

    #[test]
    fn a_record_that_cannot_be_written_loses_no_received_chunk() {
        use std::os::windows::fs::OpenOptionsExt;
        let hour = Duration::from_secs(60 * 60);
        let transfer = Transfer::new();
        let token = transfer.started(12);
        // The first chunk comes right after the record, and the record is due with the second.
        transfer.set_recorded(SystemTime::now() + hour);
        transfer.chunk(&token, 0, 0, b"1234").unwrap();
        transfer.set_recorded(SystemTime::now() - hour);
        // Another program has the record open and lets nobody replace it.
        let record = state_path(&transfer.work_dir().join("browser-transfer"));
        let held = OpenOptions::new()
            .read(true)
            .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
            .open(record)
            .unwrap();
        assert!(transfer.chunk(&token, 1, 4, b"5678").is_err());
        drop(held);

        let begun = transfer.begin().unwrap();
        assert_eq!(Transfer::held(&begun), 8);
        let token = begun.token.unwrap();
        transfer.chunk(&token, 2, 8, b"9012").unwrap();
        transfer.seal(&token, b"123456789012");
        assert!(transfer.finish(&token).unwrap().completed);
        let saved = transfer.root.join("out").join("archive.bin");
        assert_eq!(fs::read(saved).unwrap(), b"123456789012");
    }

    #[test]
    fn a_fast_transfer_is_recorded_every_four_mebibytes() {
        let mut transfer = Transfer::new();
        let chunk = vec![7u8; MAX_CHUNK_BYTES];
        let size = chunk.len() as u64;
        let token = transfer.started(10 * size);
        transfer.set_recorded(SystemTime::now() + Duration::from_secs(60 * 60));
        for index in 0..8 {
            transfer.chunk(&token, index, index * size, &chunk).unwrap();
        }
        transfer.crash();
        assert_eq!(Transfer::held(&transfer.begin().unwrap()), 8 * size);
    }

    #[test]
    fn a_finish_that_ended_after_it_placed_the_file_can_be_repeated() {
        let transfer = Transfer::new();
        let token = transfer.started(8);
        transfer.chunk(&token, 0, 0, b"12345678").unwrap();
        transfer.seal(&token, b"12345678");
        // The transfer ended while the placed file was verified.
        let work = transfer.work_dir();
        fs::rename(
            stream_path(&work.join("browser-transfer"), 1),
            work.join("archive.bin"),
        )
        .unwrap();
        transfer.pause(&token);

        let token = transfer.begin().unwrap().token.unwrap();
        assert!(transfer.finish(&token).unwrap().completed);
        let saved = transfer.root.join("out").join("archive.bin");
        assert_eq!(fs::read(saved).unwrap(), b"12345678");
    }

    #[test]
    fn a_finish_that_ended_after_it_wrote_the_file_from_the_streams_can_be_repeated() {
        let transfer = Transfer::new();
        let token = transfer.started(8);
        transfer.chunk(&token, 0, 0, b"12345678").unwrap();
        transfer.seal(&token, b"12345678");
        transfer.pause(&token);
        let work = transfer.work_dir();
        let root = work.join("browser-transfer");
        let mut state = load(&root).unwrap();
        state.placing = true;
        save(&root, &state).unwrap();
        fs::copy(stream_path(&root, 1), work.join("archive.bin")).unwrap();

        let token = transfer.begin().unwrap().token.unwrap();
        assert!(transfer.finish(&token).unwrap().completed);
        let saved = transfer.root.join("out").join("archive.bin");
        assert_eq!(fs::read(saved).unwrap(), b"12345678");
    }

    #[test]
    fn a_file_in_the_way_of_the_received_one_is_kept_and_not_taken_for_it() {
        let transfer = Transfer::new();
        let token = transfer.started(8);
        transfer.chunk(&token, 0, 0, b"12345678").unwrap();
        transfer.seal(&token, b"12345678");
        let other = transfer.work_dir().join("archive.bin");
        fs::write(&other, b"other").unwrap();
        assert!(transfer.finish(&token).is_err());
        assert_eq!(fs::read(&other).unwrap(), b"other");
        assert!(!transfer.root.join("out").join("archive.bin").exists());
    }
}
