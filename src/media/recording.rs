//! What the runs of a live recording left, so that no run writes over an earlier one.
//!
//! A recording can be paused, cut short by a crash or broken off by its source, and the tool
//! starts every run on the same file name. What a run recorded is therefore set aside under the
//! run's number before the next one starts, and all of it is joined once the recording ends.

use super::*;
use std::collections::BTreeMap;

const SET_ASIDE_PREFIX: &str = "recording-";
/// The record of the run that writes the files that are not set aside.
const LIVE_RUN_FILE: &str = ".live";
/// Where the joined files are written, apart from what they are made of.
const JOINED_DIR: &str = "joined";
/// The ends of the one file a run is copied into before the runs are joined. The last second of a
/// run that was ended by force holds a frame that was never completed and is left out.
const CUT_SHORT: &str = ".cut.mkv";
const WHOLE: &str = ".whole.mkv";
/// A run that ended within its first bytes may hold no picture or sound yet. More than this
/// without a readable stream is damage and no such run.
const EMPTY_RUN_BYTES: u64 = 1 << 20;
/// A file that FFmpeg cannot open and that is no longer than this ended within its header.
const HEADER_BYTES: u64 = 64 << 10;
/// What the tool writes beside a recording: its state, chats and subtitles.
const UNRECORDED_ENDS: [&str; 9] = [
    "ytdl", "json", "vtt", "srt", "ass", "ttml", "srv1", "srv2", "srv3",
];
/// The waits before the source of an interrupted recording is asked again. They start over once a
/// run has recorded for `STEADY_RUN`; after the last one the recording ends with what it holds.
#[cfg(not(test))]
const RECONNECT_WAITS: [Duration; 5] = [
    Duration::ZERO,
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
];
#[cfg(test)]
const RECONNECT_WAITS: [Duration; 5] = [Duration::from_millis(10); 5];
const STEADY_RUN: Duration = Duration::from_secs(60);

/// A run that records a live stream.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct LiveRun {
    /// What the analysis said of the source, without its addresses.
    pub(super) info: MediaInfo,
    /// The run started at the beginning of the stream, as every other such run does.
    pub(super) from_start: bool,
    /// The playlist entries recorded live, by the number the names of their files start with; the
    /// empty text stands for the one stream of any other job.
    pub(super) entries: BTreeSet<String>,
    /// What identifies those playlist entries.
    #[serde(skip_serializing_if = "EntryIds::is_empty")]
    ids: EntryIds,
    /// What the source says for the finished file, sealed because it names addresses. Empty where
    /// nothing is to be written into it.
    #[serde(skip_serializing_if = "String::is_empty")]
    tags: String,
    /// The number its files are set aside under, once that has begun.
    #[serde(skip_serializing_if = "Option::is_none")]
    aside: Option<u32>,
    /// What identifies the broadcast, because an address can lead to another one each time. Empty
    /// for a playlist and where the source names none.
    #[serde(skip_serializing_if = "String::is_empty")]
    broadcast: String,
    /// The same of the runs that are set aside, by their numbers.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    broadcasts: BTreeMap<u32, String>,
}

impl LiveRun {
    pub(super) fn new(
        info: &MediaInfo,
        from_start: bool,
        inspection: &Value,
        playlist: bool,
    ) -> Self {
        let mut entries = BTreeSet::from([String::new()]);
        let mut ids = EntryIds::new();
        let mut broadcast = String::new();
        let mut from_start = from_start;
        if playlist {
            entries = playlist_entries(inspection)
                .filter(|(_, entry)| live_value(entry))
                .map(|(number, _)| number)
                .collect();
            ids = entry_ids(inspection);
            ids.retain(|number, _| entries.contains(number));
        } else {
            let mut items = std::iter::once(inspection)
                .chain(inspection["entries"].as_array().into_iter().flatten());
            let recorded = items.find(|item| item["formats"].is_array());
            broadcast = recorded.and_then(source_id).unwrap_or_default();
            from_start &= !recorded.is_some_and(beginning_is_gone);
        }
        Self {
            info: MediaInfo {
                webpage_url: String::new(),
                thumbnail: None,
                analysed_url: None,
                ..info.clone()
            },
            from_start,
            entries,
            ids,
            broadcast,
            ..Self::default()
        }
    }

    /// Records `tags` for a recording that ends when the source is no longer there to be asked.
    pub(super) fn keep_tags(&mut self, tags: &Tags) -> Result<()> {
        if !tags.is_empty() {
            self.tags = crate::secure::seal(serde_json::to_string(tags)?)?;
        }
        Ok(())
    }

    pub(super) fn kept_tags(&self) -> Result<Tags> {
        if self.tags.is_empty() {
            return Ok(Tags::new());
        }
        Ok(serde_json::from_str(&crate::secure::unseal(&self.tags)?)?)
    }

    fn read(workspace: &Path) -> Option<Self> {
        let record = fs::read(workspace.join(LIVE_RUN_FILE)).ok()?;
        let mut run: Self = serde_json::from_slice(&record).ok()?;
        // The files of an entry follow it to another number, and so does what is recorded of it.
        let now = recorded_ids(workspace);
        let place = |number: &String, id: &String| {
            let mut listed = now.iter().filter(|(_, entry)| *entry == id);
            match now.get(number) == Some(id) {
                true => number.clone(),
                false => listed.next().map_or(number, |(place, _)| place).clone(),
            }
        };
        let ids = run.ids.iter();
        let places = ids.map(|(number, id)| (number.clone(), place(number, id)));
        let places = places.collect::<BTreeMap<_, _>>();
        if places.iter().any(|(number, place)| number != place) {
            let place = |number: &String| places.get(number).unwrap_or(number).clone();
            run.entries = run.entries.iter().map(place).collect();
            let ids = run.ids.iter();
            run.ids = ids
                .map(|(number, id)| (place(number), id.clone()))
                .collect();
            // The texts are kept by number.
            run.tags = String::new();
        }
        Some(run)
    }

    /// Whether this version has recorded in the work folder.
    pub(super) fn is_recorded(workspace: &Path) -> bool {
        workspace.join(LIVE_RUN_FILE).exists()
    }

    /// The entries the last live run recorded.
    pub(super) fn recorded_entries(workspace: &Path) -> BTreeSet<String> {
        Self::read(workspace).map_or_else(BTreeSet::new, |run| run.entries)
    }

    /// Drops the record of a live run that left nothing: what comes into the work folder from now
    /// on is no recording.
    pub(super) fn forget(workspace: &Path) {
        let _ = fs::remove_file(workspace.join(LIVE_RUN_FILE));
    }

    /// The last run of a job that recorded a live stream with version 1.12.1 or an older one, which
    /// kept no record of it. Of a playlist only an MPEG-TS file that FFmpeg wrote is sure to be a
    /// recording.
    fn unrecorded(workspace: &Path, playlist: bool) -> Result<Option<Self>> {
        if workspace.join(MEDIA_SOURCE_FILE).exists() {
            return Ok(None);
        }
        let mut files = recorded_files(workspace, playlist)?;
        if playlist {
            let names = file_names(workspace)?;
            files.retain(|name| {
                name.strip_suffix(".part")
                    .is_some_and(|stream| !comes_in_fragments(&names, stream))
                    && is_mpeg_ts(&workspace.join(name))
            });
        }
        let entries = files.iter().map(|name| entry_of(name).to_owned());
        let run = Self {
            info: MediaInfo {
                is_live: true,
                ..MediaInfo::default()
            },
            from_start: !playlist && left_an_index(workspace),
            entries: entries.collect(),
            ..Self::default()
        };
        Ok((!run.entries.is_empty()).then_some(run))
    }

    /// Sets aside what `unrecorded` found, whose files can hold the same recording twice.
    pub(super) fn adopt(&self, workspace: &Path, playlist: bool) -> Result<()> {
        match Self::read(workspace) {
            Some(_) => Ok(()),
            None => self.clone().start(workspace, playlist),
        }
    }

    /// The last live run that left something in the work folder of `output` and the size of
    /// everything recorded there. `was_live` says that the job is known to have recorded a live
    /// stream when it last ran.
    pub(super) fn earlier(
        output: &Path,
        playlist: bool,
        was_live: bool,
    ) -> Result<Option<(Self, u64)>> {
        let owner = crate::output::identity(output)?;
        let workspace = workspace_path(output, &owner);
        if !workspace.exists() {
            return Ok(None);
        }
        verify_workspace(&workspace, &owner)?;
        if playlist {
            finish_moves(&workspace)?;
        }
        let bytes = recorded_bytes(&workspace, playlist);
        let run = match Self::read(&workspace) {
            None if was_live => Self::unrecorded(&workspace, playlist)?,
            run => run,
        };
        Ok(run.filter(|_| bytes > 0).map(|run| (run, bytes)))
    }

    /// Adds the playlist entries that earlier runs recorded and the source does not offer live any
    /// more, and returns them: their recordings are over, and a download of such an entry would
    /// write to the same names.
    pub(super) fn end_recordings(&mut self, workspace: &Path) -> Result<BTreeSet<String>> {
        let earlier = Self::read(workspace).unwrap_or_default();
        let mut recorded = recorded_files(workspace, true)?;
        recorded.retain(|name| earlier.entries.contains(entry_of(name)));
        let names = file_names(workspace)?;
        let aside = names.iter().filter_map(|name| set_aside_name(name));
        let ended = recorded
            .iter()
            .map(String::as_str)
            .chain(aside.map(|(_, _, original)| original))
            .map(|name| entry_of(name).to_owned())
            .filter(|entry| !self.entries.contains(entry))
            .collect::<BTreeSet<_>>();
        self.entries.extend(ended.iter().cloned());
        let ids = earlier.ids.into_iter();
        self.ids
            .extend(ids.filter(|(number, _)| ended.contains(number)));
        Ok(ended)
    }

    /// Prepares the work folder for this run: sets aside what the run before it recorded.
    pub(super) fn start(&mut self, workspace: &Path, playlist: bool) -> Result<()> {
        let earlier = Self::read(workspace).unwrap_or_else(|| Self {
            from_start: !playlist && left_an_index(workspace),
            broadcast: String::new(),
            ..self.clone()
        });
        let number = last_number(workspace)?;
        set_aside(workspace, playlist, &earlier)?;
        self.broadcasts = earlier.broadcasts;
        self.broadcasts.insert(number, earlier.broadcast);
        crate::recovery::atomic_write(&workspace.join(LIVE_RUN_FILE), &serde_json::to_vec(self)?)
    }
}

/// Whether the source no longer has the beginning of the live stream `item`: YouTube keeps the last
/// five days of one. A run starts at the oldest moment there is, which moves on, so it does not
/// stand for the runs before it.
fn beginning_is_gone(item: &Value) -> bool {
    const KEPT_SECONDS: i64 = 5 * 24 * 60 * 60;
    let began = item["release_timestamp"].as_i64();
    began.is_some_and(|began| chrono::Utc::now().timestamp() - began > KEPT_SECONDS)
}

pub(super) fn file_names(workspace: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(workspace)? {
        if let Ok(name) = entry?.file_name().into_string() {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Whether a run that kept no record was one from the beginning of the stream: only the tool's own
/// downloader makes such a run, and it leaves an index.
fn left_an_index(workspace: &Path) -> bool {
    file_names(workspace).is_ok_and(|names| names.iter().any(|name| name.ends_with(".ytdl")))
}

/// The number a playlist entry's files start with; empty for the files of any other job.
pub(super) fn entry_of(name: &str) -> &str {
    name.split_once(" - ").map_or("", |(number, _)| number)
}

pub(super) fn is_part(name: &str) -> bool {
    name.ends_with(".part")
}

/// Whether the file is the copy `copy_run` makes of a run.
pub(super) fn is_copy(name: &str) -> bool {
    name.ends_with(CUT_SHORT) || name.ends_with(WHOLE)
}

/// The files of the tool's last run that hold sound or picture: a `.part`, or the name it takes
/// once it is complete. Pieces of a download, files a post-processor has not finished, subtitles
/// and empty files are not among them.
pub(super) fn recorded_files(workspace: &Path, playlist: bool) -> Result<Vec<String>> {
    let recorded = |name: &String| {
        let of_the_tool = if playlist {
            !name.starts_with(SET_ASIDE_PREFIX) && !entry_of(name).is_empty()
        } else {
            name.starts_with("media.")
        };
        let media = name.strip_suffix(".part").unwrap_or(name);
        let piece = media.contains(if playlist { ".part-Frag" } else { ".part" });
        let mut ends = media.rsplit('.');
        of_the_tool
            && !piece
            && ends
                .next()
                .is_some_and(|end| !UNRECORDED_ENDS.contains(&end))
            && ends.next() != Some("temp")
            && fs::metadata(workspace.join(name))
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
    };
    let mut names = file_names(workspace)?;
    names.retain(recorded);
    Ok(names)
}

/// The run, whether it started at the beginning of the stream, and the tool's own name of a file
/// that is set aside.
pub(super) fn set_aside_name(name: &str) -> Option<(u32, bool, &str)> {
    let (number, rest) = name.strip_prefix(SET_ASIDE_PREFIX)?.split_once('-')?;
    let (start, original) = rest.split_once('-')?;
    let from_start = match start {
        "start" => true,
        "now" => false,
        _ => return None,
    };
    Some((number.parse().ok()?, from_start, original))
}

pub(super) fn is_set_aside(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| set_aside_name(name).is_some())
}

pub(super) fn name_set_aside(number: u32, from_start: bool, original: &str) -> String {
    let start = if from_start { "start" } else { "now" };
    format!("{SET_ASIDE_PREFIX}{number:03}-{start}-{original}")
}

/// The size of everything recorded so far, with what a publication that was cut off had moved.
pub(super) fn recorded_bytes(workspace: &Path, playlist: bool) -> u64 {
    let size = |name: &String| fs::metadata(workspace.join(name)).map_or(0, |file| file.len());
    let mut names = file_names(workspace).unwrap_or_default();
    names.retain(|name| set_aside_name(name).is_some());
    names.extend(recorded_files(workspace, playlist).unwrap_or_default());
    let ready = path_bytes(&workspace.join(READY_DIR)).unwrap_or(0);
    names.iter().map(size).sum::<u64>() + ready
}

/// Renames what `run` recorded, so that the next run cannot write over it. A finished playlist
/// entry stays, and the tool does not record it again.
fn set_aside(workspace: &Path, playlist: bool, run: &LiveRun) -> Result<()> {
    let _ = fs::remove_dir_all(workspace.join(JOINED_DIR));
    let mut files = recorded_files(workspace, playlist)?;
    files.retain(|name| run.entries.contains(entry_of(name)) && (!playlist || is_part(name)));
    if !playlist && files.iter().any(|name| is_part(name)) {
        // An earlier version joined the parts into these files and kept the parts beside them.
        let _ = fs::remove_file(workspace.join("joined.mkv"));
        let joined = |name: &String| !is_part(name) && name.matches('.').count() == 1;
        for name in files.iter().filter(|name| joined(name)) {
            fs::remove_file(workspace.join(name))?;
        }
        files.retain(|name| !joined(name));
    }
    if files.is_empty() {
        return Ok(());
    }
    let number = reserve_number(workspace, run)?;
    for name in files {
        fs::rename(
            workspace.join(&name),
            workspace.join(name_set_aside(number, run.from_start, &name)),
        )?;
    }
    Ok(())
}

fn next_number(workspace: &Path) -> Result<u32> {
    let names = file_names(workspace)?;
    let numbers = names.iter().filter_map(|name| set_aside_name(name));
    Ok(numbers.map(|(number, _, _)| number).max().unwrap_or(0) + 1)
}

/// The number of the run whose files are not set aside, or not all of them.
fn last_number(workspace: &Path) -> Result<u32> {
    match LiveRun::read(workspace).and_then(|run| run.aside) {
        Some(number) => Ok(number),
        None => next_number(workspace),
    }
}

/// Records the number of `run`, the last one, before the first of its files is renamed: a stop
/// between two of them must not make two runs of it.
fn reserve_number(workspace: &Path, run: &LiveRun) -> Result<u32> {
    let number = last_number(workspace)?;
    let record = LiveRun {
        aside: Some(number),
        ..run.clone()
    };
    crate::recovery::atomic_write(
        &workspace.join(LIVE_RUN_FILE),
        &serde_json::to_vec(&record)?,
    )?;
    Ok(number)
}

/// How the attempts at one live recording follow each other.
#[derive(Default)]
pub(super) struct Reconnects {
    /// The attempts in a row that recorded next to nothing.
    misses: usize,
    /// The source did not come back, and nothing said that the stream had ended.
    pub(super) given_up: bool,
    /// How many of the clients of [`clients_for`] the source answered with a 403.
    pub(super) refused_clients: usize,
    /// The fragments the source no longer had.
    pub(super) skipped: BTreeSet<u64>,
    /// A run has begun since the job was started.
    pub(super) recorded: bool,
    /// How often the tool found other entries in the playlist than the analysis.
    pub(super) relisted: u32,
    /// The stream ended while nothing recorded it.
    pub(super) ended_unseen: bool,
}

impl Reconnects {
    /// Counts an attempt that recorded for `recorded` and waits before the next one. The wait ends
    /// early when the job is stopped or the recording is finished.
    pub(super) fn wait(
        &mut self,
        recorded: Duration,
        control: &TransferControl,
        progress: &mut dyn FnMut(TransferProgress),
        bytes: u64,
    ) {
        if recorded >= STEADY_RUN {
            self.misses = 0;
        }
        let Some(wait) = RECONNECT_WAITS.get(self.misses) else {
            self.given_up = true;
            return;
        };
        self.misses += 1;
        if !wait.is_zero() {
            progress(TransferProgress {
                downloaded: bytes,
                phase_name: "reconnecting to the live source",
                phase: crate::i18n::ui_format!(
                    "Aktarım ilerlemedi; bağlantı yenileniyor ({0}).",
                    "The transfer stalled; reconnecting ({0}).",
                    self.misses
                ),
                ..TransferProgress::default()
            });
        }
        let until = Instant::now() + *wait;
        while Instant::now() < until && !control.stop_requested() && !control.finish_requested() {
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// What the user has to know of a recording these attempts made.
    pub(super) fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if !self.skipped.is_empty() {
            const NAMED: usize = 10;
            let mut numbers = self
                .skipped
                .iter()
                .take(NAMED)
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            if self.skipped.len() > NAMED {
                numbers.push_str(", …");
            }
            warnings.push(crate::i18n::ui_format!(
                "Kaynakta artık bulunmayan bölümler kayıtta eksik: {0}",
                "Segments the source no longer had are missing in the recording: {0}",
                numbers
            ));
        }
        if self.given_up {
            warnings.push(source_gone());
        }
        if self.ended_unseen {
            warnings.push(
                crate::i18n::ui(
                    "Yayın, kayıt yapılmadığı sırada bitti; dosya o ana kadar kaydedileni içeriyor",
                    "The stream ended while nothing was being recorded; the file holds what was recorded until then",
                )
                .into(),
            );
        }
        warnings
    }
}

/// What the user has to know of a recording whose source is gone without a word of its end.
pub(super) fn source_gone() -> String {
    crate::i18n::ui(
        "Canlı kaynak geri gelmedi; dosya o ana kadar kaydedileni içeriyor",
        "The live source did not come back; the file holds what was recorded until then",
    )
    .into()
}

/// Whether the analysis failed because the site says that the stream has ended. Any other failure
/// can pass.
pub(super) fn stream_is_over(error: &anyhow::Error) -> bool {
    const ENDS: [&str; 11] = [
        "not currently live",
        "not live",
        "offline",
        " ended",
        " finished",
        "is over",
        "no longer",
        "not broadcasting",
        "not streaming",
        "not on air",
        "recording is not available",
    ];
    let text = format!("{error:#}").to_ascii_lowercase();
    crate::error_codes::code_of(error) == Some(crate::error_codes::MED_006)
        && !network_media_failure(&text)
        && ENDS.iter().any(|end| text.contains(*end))
}

/// The request as it is downloaded from the stream's beginning. The picker chose its quality
/// from the live formats, whose ids the beginning's formats do not share, so only the height
/// carries over.
pub(super) fn live_from_start_request(request: &AddRequest) -> AddRequest {
    let mut resolved = request.clone();
    resolved.format_id = None;
    resolved.video_format_id = None;
    resolved.audio_format_id = None;
    resolved.audio_language = None;
    resolved.audio_tracks.clear();
    resolved
}

/// Whether yt-dlp answered with formats that begin at a live stream's start: it keeps only
/// those when asked for them and the site offers them.
pub(super) fn from_start_formats(inspection: &Value) -> bool {
    std::iter::once(inspection)
        .chain(inspection["entries"].as_array().into_iter().flatten())
        .filter_map(|item| item["formats"].as_array())
        .flatten()
        .any(|format| format["is_from_start"].as_bool() == Some(true))
}

/// What one run recorded of one stream.
struct Run {
    number: u32,
    from_start: bool,
    /// Empty where nothing identifies it.
    broadcast: String,
    /// The tool's own names of the files, and where they are.
    files: Vec<(String, PathBuf)>,
}

impl Run {
    /// The files that hold the run: its copy, or without one what the tool recorded.
    fn held_by(&self) -> impl Iterator<Item = &(String, PathBuf)> {
        let copied = self.files.iter().any(|(name, _)| is_copy(name));
        let files = self.files.iter();
        files.filter(move |(name, _)| !copied || is_copy(name))
    }

    fn bytes(&self) -> u64 {
        let sizes = self.held_by().map(|(_, path)| fs::metadata(path));
        sizes.map(|file| file.map_or(0, |file| file.len())).sum()
    }

    fn set_aside(&mut self, workspace: &Path) -> Result<()> {
        for (name, path) in &mut self.files {
            if !is_set_aside(path) {
                let aside = workspace.join(name_set_aside(self.number, self.from_start, name));
                fs::rename(&*path, &aside)?;
                *path = aside;
            }
        }
        Ok(())
    }

    /// Deletes what `copy` was made of. A file that another program holds goes with the work folder.
    fn delete_sources(&self, copy: &Path) {
        for (_, source) in self.files.iter().filter(|(_, source)| source != copy) {
            let _ = fs::remove_file(source);
        }
    }

    /// The files as they were recorded: `.f137.mp4` is the end of the name for
    /// `media.f137.mp4.part`. What is recorded of live HLS is MPEG-TS under another name.
    fn published_files(&self) -> Vec<NamedFile> {
        let stem = self.stem();
        let files = self.held_by().map(|(name, path)| {
            let name = name.strip_suffix(".part").unwrap_or(name);
            let end = name.strip_prefix(stem).unwrap_or(name);
            let end = match end.rsplit_once('.') {
                Some((_, _)) if is_copy(name) => ".mkv".to_owned(),
                Some((format, _)) if is_mpeg_ts(path) => format!("{format}.ts"),
                _ => end.to_owned(),
            };
            (path.clone(), end)
        });
        files.collect()
    }

    /// The one file the tool finished, when the run recorded nothing else.
    fn finished_file(&self) -> Option<&PathBuf> {
        match self.files.as_slice() {
            [(name, path)] if !is_part(name) && !is_copy(name) => Some(path),
            _ => None,
        }
    }

    /// The name the files share: `media.f137.mp4.part` and `media.f140.m4a.part` are of `media`.
    fn stem(&self) -> &str {
        let name = self
            .files
            .first()
            .map_or("media", |(name, _)| name.as_str());
        if let Some(stem) = name
            .strip_suffix(CUT_SHORT)
            .or_else(|| name.strip_suffix(WHOLE))
        {
            return stem;
        }
        let name = name.strip_suffix(".part").unwrap_or(name);
        let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        match stem.rsplit_once('.') {
            Some((stem, format)) if self.files.len() > 1 && format.starts_with('f') => stem,
            _ => stem,
        }
    }
}

/// What every run recorded, by playlist entry and in the order of the runs. The files that are
/// not set aside are of the last run, `last`.
fn recorded_runs(
    workspace: &Path,
    request: &AddRequest,
    last: &LiveRun,
) -> Result<BTreeMap<String, Vec<Run>>> {
    let mut files = Vec::new();
    for name in file_names(workspace)? {
        if let Some((number, from_start, original)) = set_aside_name(&name) {
            files.push((
                number,
                from_start,
                original.to_owned(),
                workspace.join(&name),
            ));
        }
    }
    let conversion = audio_conversion(request)?;
    let last_run = last_number(workspace)?;
    for name in recorded_files(workspace, request.playlist)? {
        let entry = entry_of(&name);
        if !last.entries.contains(entry) {
            // The tool leaves the sound of a live job as it came, so what is not in the chosen
            // format is still to be converted, an item that is not live too. That one is complete
            // by itself.
            let converted = conversion.is_some_and(|format| {
                let extension = Path::new(&name).extension();
                extension.is_some_and(|extension| extension == format)
            });
            if request.kind != DownloadKind::Audio || is_part(&name) || converted {
                continue;
            }
            files.retain(|(_, _, original, _)| entry_of(original) != entry);
        }
        let path = workspace.join(&name);
        files.push((last_run, last.from_start, name, path));
    }
    let mut entries = BTreeMap::<String, Vec<Run>>::new();
    files.sort();
    for (number, from_start, original, path) in files {
        let runs = entries.entry(entry_of(&original).to_owned()).or_default();
        match runs.last_mut().filter(|run| run.number == number) {
            Some(run) => run.files.push((original, path)),
            None => runs.push(Run {
                number,
                from_start,
                broadcast: match number == last_run {
                    true => last.broadcast.clone(),
                    false => last.broadcasts.get(&number).cloned().unwrap_or_default(),
                },
                files: vec![(original, path)],
            }),
        }
    }
    Ok(entries)
}

/// Gives the seconds a run recorded, or `None` where they cannot be told.
type Measure<'a> = &'a mut dyn FnMut(&Run) -> Result<Option<f64>>;

/// Applies `keep_longest_of_broadcast` to the runs of each broadcast. The broadcasts follow each
/// other in the order in which their first runs were made, also where the address led to another one
/// in between. A run whose broadcast is not known counts as one of the broadcast before it, or after
/// it where none comes before.
fn keep_longest_from_start(runs: &mut Vec<Run>, measure: Measure) -> Result<()> {
    let mut broadcasts = Vec::<(String, Vec<Run>)>::new();
    let mut current = 0;
    for run in runs.drain(..) {
        if !run.broadcast.is_empty() || broadcasts.is_empty() {
            let mut known = broadcasts.iter().map(|(known, _)| known);
            current = known
                .position(|known| known.is_empty() || *known == run.broadcast)
                .unwrap_or(broadcasts.len());
            if current == broadcasts.len() {
                broadcasts.push(Default::default());
            }
            broadcasts[current].0.clone_from(&run.broadcast);
        }
        broadcasts[current].1.push(run);
    }
    for (_, mut broadcast) in broadcasts {
        keep_longest_of_broadcast(&mut broadcast, measure)?;
        runs.append(&mut broadcast);
    }
    Ok(())
}

/// Runs that started at the beginning of the stream hold the same from there on: only the longest
/// of them is of use, and it comes before every run that started later. Where the tool ended it by
/// itself, it had reached the moment at which it ran, and so it holds the runs before it as well.
///
/// A source can keep only the last part of a stream. A run that ended by itself and is shorter than
/// what was recorded before it holds just that part: it stays behind the runs before it.
///
/// The sizes stand in for the seconds where those of a run cannot be told.
fn keep_longest_of_broadcast(runs: &mut Vec<Run>, measure: Measure) -> Result<()> {
    let whole = |run: &Run| {
        let file = run.finished_file().filter(|file| !is_half(file));
        run.from_start && file.is_some()
    };
    let from_start = runs.iter().filter(|run| run.from_start).count();
    if from_start < 2 && !runs.iter().skip(1).any(whole) {
        runs.sort_by_key(|run| !run.from_start);
        return Ok(());
    }
    let seconds = runs
        .iter()
        .map(measure)
        .collect::<Result<Option<Vec<_>>>>()?;
    let lengths = seconds.unwrap_or_else(|| runs.iter().map(|run| run.bytes() as f64).collect());
    let lengths = runs.iter().map(|run| run.number).zip(lengths);
    let lengths = lengths.collect::<BTreeMap<_, _>>();
    let candidates = runs.iter().filter(|run| run.from_start);
    let Some(longest) = candidates
        .max_by(|a, b| lengths[&a.number].total_cmp(&lengths[&b.number]))
        .map(|run| run.number)
    else {
        return Ok(());
    };
    runs.retain(|run| {
        !run.from_start || run.number == longest || run.number > longest && whole(run)
    });
    if !runs.iter().any(|run| run.number == longest && whole(run)) {
        runs.sort_by_key(|run| run.number != longest);
        return Ok(());
    }
    let before = runs.iter().filter(|run| run.number < longest);
    if lengths[&longest] >= before.map(|run| lengths[&run.number]).sum::<f64>() {
        runs.retain(|run| run.number >= longest);
    }
    Ok(())
}

/// Whether the files that are not set aside hold more of the stream than any earlier run. It goes by
/// their sizes: reading them takes minutes, in which the source moves on.
pub(super) fn outgrew_earlier_runs(workspace: &Path, request: &AddRequest, last: &LiveRun) -> bool {
    let current = last_number(workspace).unwrap_or(1);
    recorded_runs(workspace, request, last).is_ok_and(|entries| {
        entries.into_values().any(|mut runs| {
            let kept = keep_longest_from_start(&mut runs, &mut |_| Ok(None));
            kept.is_ok() && runs.iter().any(|run| run.number == current)
        })
    })
}

/// Whether the tool finished only one stream of two and has not put them together
/// (`<title>.f<format>.<type>`).
fn is_half(path: &Path) -> bool {
    let format = path
        .file_stem()
        .and_then(|stem| Path::new(stem).extension());
    let format = format.and_then(|format| format.to_str());
    format.is_some_and(|format| format.starts_with('f') && !format.contains(' '))
}

/// The playlist entries that the tool finished and that are not among the `recordings`. A lone
/// file is one whatever its name looks like.
pub(super) fn finished_entries(
    workspace: &Path,
    recordings: &BTreeSet<String>,
) -> Result<Vec<PathBuf>> {
    let names = recorded_files(workspace, true)?;
    let alone = |name: &str| {
        let same = names
            .iter()
            .filter(|other| entry_of(other) == entry_of(name));
        same.count() == 1
    };
    let finished = names.iter().filter(|name| {
        !is_part(name)
            && (!is_half(Path::new(name)) || alone(name))
            && !recordings.contains(entry_of(name))
    });
    Ok(finished.map(|name| workspace.join(name)).collect())
}

/// The files that `join_recording` made of the runs.
#[derive(Debug, Default)]
pub(super) struct Recording {
    /// The name every file of a recording is published under.
    pub(super) names: BTreeMap<PathBuf, String>,
    /// What the user has to know of the files.
    pub(super) warnings: Vec<String>,
}

/// Joins what all runs recorded, each playlist entry for itself, and puts the joined files among
/// the `completed` ones in place of what they are made of. A stream that one run recorded to its
/// end is the file the tool finished. What cannot be joined is published in several files, and what
/// FFmpeg cannot even copy as it was recorded: nothing brings a recording back.
pub(super) fn join_recording(
    job: &MediaJob,
    plan: &OutputPlan,
    run: &LiveRun,
    completed: &mut HashSet<PathBuf>,
    last: &mut Option<PathBuf>,
) -> Result<Recording> {
    // FFmpeg needs the extended form of the nested workspace path, which can exceed MAX_PATH.
    let workspace = crate::winpath::resolved(&plan.workspace)?;
    let joined = workspace.join(JOINED_DIR);
    let _ = fs::remove_dir_all(&joined);
    let mut entries = recorded_runs(&workspace, job.request, run)?;
    let mut to_join = 0;
    let mut recording = Recording::default();
    for runs in entries.values_mut() {
        keep_longest_from_start(runs, &mut |run| {
            recorded_seconds(job, run, copy_timeout(run.bytes()))
        })?;
        match runs.as_slice() {
            [run] if job.request.kind != DownloadKind::Audio && run.finished_file().is_some() => {
                let (name, path) = run.files[0].clone();
                let reported = completed
                    .iter()
                    .find(|reported| reported.file_name() == path.file_name());
                let path = reported.cloned().unwrap_or(path);
                completed.insert(path.clone());
                recording.names.insert(path.clone(), name);
                *last = Some(path);
                runs.clear();
            }
            _ => to_join += runs.iter().map(Run::bytes).sum::<u64>(),
        }
    }
    if to_join > 0 {
        fs::create_dir_all(&joined)?;
        if let Err(error) = require_space(&joined, to_join) {
            if left_to_the_next_attempt(job, &error) {
                return Err(error);
            }
        }
        for runs in entries.into_values().filter(|runs| !runs.is_empty()) {
            let stem = runs[0].stem().to_owned();
            let parts = join_runs(job, &workspace, &joined, runs, run, &mut recording.warnings)?;
            let several = parts.iter().map(Vec::len).sum::<usize>() > 1;
            if several {
                recording.warnings.push(crate::i18n::ui_format!(
                    "Kayıt tek dosyada birleştirilemedi; {0} dosya olarak kaydedildi",
                    "The recording could not be joined into one file; it was saved in {0} files",
                    parts.iter().map(Vec::len).sum::<usize>()
                ));
            }
            for (number, files) in (1..).zip(parts) {
                for (path, end) in files {
                    let name = match several {
                        true => format!("{stem} - part {number}{end}"),
                        false => format!("{stem}{end}"),
                    };
                    recording.names.insert(path.clone(), name);
                    completed.insert(path.clone());
                    *last = Some(path);
                }
            }
        }
        completed.retain(|path| path.is_file());
    }
    if completed.is_empty() && !plan.has_ready_files() {
        // The next start of the job finds a source and no recording.
        LiveRun::forget(&workspace);
        bail!(crate::i18n::ui(
            "Canlı kayıt bitirildi ama henüz kaydedilmiş bir bölüm yok",
            "The live recording was finished, but nothing had been recorded yet"
        ));
    }
    Ok(recording)
}

/// One run's recording in one file.
struct Piece {
    path: PathBuf,
    /// How long it is without what is left out at its end.
    seconds: f64,
    cut: bool,
    /// When its video and its audio end.
    ends: [f64; 2],
    /// What the streams are. Runs in which it differs do not play as one file.
    streams: Vec<String>,
}

impl Piece {
    fn new(path: PathBuf, streams: &[Value]) -> Self {
        let ends = stream_ends(streams);
        let forced = path.to_string_lossy().ends_with(CUT_SHORT);
        let seconds = if forced && shorter_stream(ends).is_none() && ends[0] * ends[1] > 0.0 {
            ends[0].min(ends[1])
        } else {
            ends[0].max(ends[1])
        };
        let kept = if forced {
            without_unfinished_end(seconds)
        } else {
            seconds
        };
        let streams = streams.iter().map(|stream| {
            let of_audio = ["codec_name", "profile", "sample_rate", "channels"];
            let fields = match stream["codec_type"] == "audio" {
                true => &of_audio[..],
                false => &of_audio[..1],
            };
            let fields = fields.iter().map(|field| stream[*field].to_string());
            fields.collect::<Vec<_>>().join(" ")
        });
        Self {
            path,
            seconds: kept,
            cut: kept < seconds,
            ends,
            streams: streams.collect(),
        }
    }
}

/// What becomes of runs that follow each other.
enum Section {
    /// One file, as long as FFmpeg can join them.
    Joined(Vec<Piece>),
    /// The files of a run that FFmpeg cannot copy.
    AsRecorded(Run),
}

/// A file with the end of the name it is published under.
type NamedFile = (PathBuf, String);

/// Puts the runs of one stream, of which `last` was the last one, into as few parts as can hold
/// them. A part is one file, or the files of a run that is left as it was recorded. There is none
/// when the runs hold no sound or picture.
fn join_runs(
    job: &MediaJob,
    workspace: &Path,
    joined: &Path,
    runs: Vec<Run>,
    last: &LiveRun,
    warnings: &mut Vec<String>,
) -> Result<Vec<Vec<NamedFile>>> {
    let stem = runs[0].stem().to_owned();
    let mut sections = Vec::<Section>::new();
    let mut unreadable = Vec::new();
    for mut run in runs {
        // Beside a copy that outlives a crash, a file without the number of its run would count as
        // a run of its own.
        if run.files.iter().any(|(_, path)| !is_set_aside(path)) {
            reserve_number(workspace, last)?;
            run.set_aside(workspace)?;
        }
        match copy_run(job, workspace, joined, &run) {
            Ok(None) => {}
            Ok(Some(piece)) => match sections.last_mut() {
                Some(Section::Joined(pieces)) if pieces[0].streams == piece.streams => {
                    pieces.push(piece);
                }
                _ => sections.push(Section::Joined(vec![piece])),
            },
            Err(error) if left_to_the_next_attempt(job, &error) => return Err(error),
            Err(error) => {
                log_unjoined(job, &error);
                if run.bytes() < EMPTY_RUN_BYTES && judges_the_content(&error) {
                    unreadable.push(run);
                } else {
                    sections.push(Section::AsRecorded(run));
                }
            }
        }
    }
    if sections.is_empty() {
        sections.extend(unreadable.drain(..).map(Section::AsRecorded));
    }
    if !unreadable.is_empty() {
        warnings.push(crate::i18n::ui_format!(
            "Kaydın okunamayan kısa parçaları dosyaya alınmadı: {0}",
            "Short pieces of the recording that could not be read were left out: {0}",
            unreadable.len()
        ));
    }
    let alone = sections.len() == 1;
    let mut parts = Vec::new();
    for (number, section) in (1..).zip(sections) {
        let pieces = match section {
            Section::Joined(pieces) => pieces,
            Section::AsRecorded(run) => {
                parts.push(run.published_files());
                continue;
            }
        };
        let name = match alone {
            true => stem.clone(),
            false => format!("{stem} - part {number}"),
        };
        match join_pieces(job, joined, &name, &pieces) {
            Ok((file, gaps)) => {
                if !gaps.is_empty() {
                    warnings.push(crate::i18n::ui_format!(
                        "Kayıt kesintiye uğradı; şu noktalarda yayının bir bölümü eksik veya yinelenmiş olabilir: {0}",
                        "The recording was interrupted; at these points a part of the stream can be missing or repeated: {0}",
                        gaps.join(", ")
                    ));
                }
                let end = file.extension().unwrap_or_default().to_string_lossy();
                let end = format!(".{end}");
                parts.push(vec![(file, end)]);
            }
            Err(error) if left_to_the_next_attempt(job, &error) => return Err(error),
            Err(error) => {
                log_unjoined(job, &error);
                let copies = pieces.into_iter().map(|piece| piece.path);
                parts.extend(copies.map(|copy| vec![(copy, ".mkv".to_owned())]));
            }
        }
    }
    Ok(parts)
}

/// Whether `error` leaves a recording as it is to the next attempt: the job was stopped, the disk is
/// full, or this computer kept a tool from its work. That last one can last for ever, so a recording
/// that the user finishes is saved in spite of it.
pub(super) fn left_to_the_next_attempt(job: &MediaJob, error: &anyhow::Error) -> bool {
    job.control.stop_requested()
        || disk_is_full(error)
        || !(judges_the_content(error) || job.control.finish_requested_by_user())
}

/// Leaves the reason why a recording is not one file in the log; the user sees that it is not.
fn log_unjoined(job: &MediaJob, error: &anyhow::Error) {
    crate::logging::record_job(
        job.id,
        crate::logging::Event::warn("download.live_unjoined").detail(format!("{error:#}")),
    );
}

/// Writes `pieces`, whose streams are the same, to one file called `name`. Returns it with the
/// times in it at which one piece follows another.
fn join_pieces(
    job: &MediaJob,
    joined: &Path,
    name: &str,
    pieces: &[Piece],
) -> Result<(PathBuf, Vec<String>)> {
    let bytes = pieces
        .iter()
        .map(|piece| path_bytes(&piece.path))
        .sum::<Result<u64>>()?;
    let mut gaps = Vec::new();
    let mut seconds = 0.0;
    let mut ends = [0.0; 2];
    for piece in pieces {
        if seconds > 0.0 {
            let at = seconds as u64;
            gaps.push(format!("{}:{:02}:{:02}", at / 3600, at / 60 % 60, at % 60));
        }
        for (end, of_piece) in ends.iter_mut().zip(piece.ends) {
            if of_piece > 0.0 {
                *end = seconds + of_piece.min(piece.seconds);
            }
        }
        seconds += piece.seconds;
    }
    let timeout = copy_timeout(bytes);
    let (input, keep_seconds) = match pieces {
        [piece] => (piece.path.clone(), piece.cut.then_some(piece.seconds)),
        _ => {
            let list = joined.join("runs.ffconcat");
            fs::write(&list, join_list(pieces))?;
            (list, None)
        }
    };
    let input = std::slice::from_ref(&input);
    let remux = |container: &str| {
        let output = joined.join(format!("{name}.{container}"));
        let args = live_recording_remux_args(input, &output, container, keep_seconds);
        write_recording(job, &args, &output, timeout).map(|()| output)
    };
    let output = if job.request.kind == DownloadKind::Audio {
        let codec = native_hls::audio_codec(&pieces[0].path, job.toolchain, job.control)?;
        let audio = native_hls::audio_output(audio_conversion(job.request)?, &codec);
        // An encoder runs many times faster than the sound plays.
        let timeout = timeout.max(Duration::from_secs_f64(seconds));
        let output = joined.join(format!("{name}.{}", audio.extension));
        let args = recording_audio_args(input, &output, audio.codec, keep_seconds);
        write_recording(job, &args, &output, timeout)?;
        output
    } else {
        match job.request.container.as_deref() {
            Some("mkv") => remux("mkv")?,
            Some(_) => remux("mp4")?,
            // MP4 cannot hold every codec, VP8 for one, and nobody asked for it.
            None => match remux("mp4") {
                Err(error) if !left_to_the_next_attempt(job, &error) => remux("mkv")?,
                written => written?,
            },
        }
    };
    let written = stream_ends(&recorded_streams(job, &output)?);
    // Where one run follows another, the time of a few packets can be lost.
    let allowed = 1.0 + 0.5 * pieces.len() as f64;
    if ends
        .iter()
        .zip(written)
        .any(|(end, written)| written + allowed < *end)
    {
        fs::remove_file(&output)?;
        return Err(unwritten_recording("FFmpeg"));
    }
    Ok((output, gaps))
}

/// The streams of a recording that its joined file holds, as FFmpeg names their kinds.
fn joined_kinds(job: &MediaJob) -> &'static [&'static str] {
    match job.request.kind {
        DownloadKind::Audio => &["a"],
        _ => &["v", "a"],
    }
}

/// How many seconds of `run` a joined file would hold. FFmpeg says it of the copy it would make,
/// because the durations that the files give are unreliable or missing. `None` where it cannot read
/// a run that holds more than its first moments, or takes longer than `timeout`, as it would for
/// every later attempt too.
fn recorded_seconds(job: &MediaJob, run: &Run, timeout: Duration) -> Result<Option<f64>> {
    let files = run.held_by().map(|(_, path)| path.clone());
    let files = files.collect::<Vec<_>>();
    let report = ["-progress", "pipe:1", "-nostats"].map(String::from);
    let args = copy_args(&files, joined_kinds(job), &report, Path::new("NUL"));
    let mut seconds = 0.0;
    let mut note = |time: Duration| seconds = time.as_secs_f64();
    let read = run_ffmpeg_reporting(
        &job.toolchain.ffmpeg,
        &args,
        timeout,
        job.control,
        &mut note,
    );
    let read = match read.map(|result| (kept_from_work(&result), result)) {
        Ok((Some(error), _)) => Err(error),
        Ok((None, result)) => Ok(result.status.success()),
        Err(error) => Err(error),
    };
    let too_slow = |error: &anyhow::Error| {
        !job.control.stop_requested()
            && crate::error_codes::code_of(error) == Some(crate::error_codes::MED_011)
    };
    match read {
        Err(error) if too_slow(&error) => Ok(None),
        Err(error) if left_to_the_next_attempt(job, &error) => Err(error),
        Ok(true) if seconds > 0.0 => {
            let mut names = run.held_by().map(|(name, _)| name);
            let forced = names.any(|name| is_part(name) || name.ends_with(CUT_SHORT));
            Ok(Some(if forced {
                without_unfinished_end(seconds)
            } else {
                seconds
            }))
        }
        _ => Ok((run.bytes() < EMPTY_RUN_BYTES).then_some(0.0)),
    }
}

/// How long a run that was ended by force is without its last second. One of up to two seconds is
/// kept whole.
fn without_unfinished_end(seconds: f64) -> f64 {
    if seconds > 2.0 {
        seconds - 1.0
    } else {
        seconds
    }
}

/// Copies what one run recorded into one file beside it and deletes the run's own files once that
/// file is on the disk and holds all of their sound and every picture from the first keyframe on,
/// so that joining takes no more than the size of the recording once over. `None` for a run that
/// ended before its first picture or sound. The files of a run end at different moments (video and
/// audio are recorded apart), and their own durations are unreliable (fragmented files carry the
/// stream's absolute timestamps), so the copy is what tells how long the run is.
fn copy_run(job: &MediaJob, workspace: &Path, joined: &Path, run: &Run) -> Result<Option<Piece>> {
    if let Some((_, copy)) = run.files.iter().find(|(name, _)| is_copy(name)) {
        let streams = recorded_streams(job, copy)?;
        run.delete_sources(copy);
        return Ok(Some(Piece::new(copy.clone(), &streams)));
    }
    let kinds = joined_kinds(job);
    let mut sources = Vec::new();
    let mut held = [0, 0];
    let mut expected = 0;
    for (_, path) in &run.files {
        let packets = packets(job, path)?;
        let of_kinds = match kinds {
            ["a"] => [0, packets[1]],
            _ => packets,
        };
        if of_kinds == [0, 0] {
            if path_bytes(path)? >= EMPTY_RUN_BYTES {
                return Err(unwritten_recording("ffprobe"));
            }
            continue;
        }
        let streams = recorded_streams(job, path)?;
        let wanted = |stream: &&Value| kinds.len() > 1 || stream["codec_type"] == "audio";
        expected += streams.iter().filter(wanted).count();
        for (sum, packets) in held.iter_mut().zip(of_kinds) {
            *sum += packets;
        }
        sources.push(path.clone());
    }
    if sources.is_empty() {
        return Ok(None);
    }
    let bytes = sources
        .iter()
        .map(|path| path_bytes(path))
        .sum::<Result<u64>>()?;
    let mut staged = joined.join("run.mkv");
    let args = copy_args(&sources, kinds, &[], &staged);
    write_recording(job, &args, &staged, copy_timeout(bytes))?;
    let mut streams = recorded_streams(job, &staged)?;
    let ends = stream_ends(&streams);
    let copied = packets(job, &staged)?;
    if streams.len() < expected
        || copied[1] < held[1]
        || (copied[0] < held[0] && !undecodable_opening(job, &sources, held[0] - copied[0])?)
        || (ends == [0.0, 0.0] && bytes >= EMPTY_RUN_BYTES)
    {
        return Err(unwritten_recording("FFmpeg"));
    }
    let forced = run.files.iter().any(|(name, _)| is_part(name));
    if let Some(shorter) = shorter_stream(ends).filter(|_| forced) {
        let trimmed = joined.join("trimmed.mkv");
        // For the time of this step the run is on the disk three times.
        require_space(&trimmed, path_bytes(&staged)?)?;
        let kind = ["v", "a"][shorter];
        // A stream that ends in the first moments of the run keeps half of them.
        let left_out = (ends[shorter] / 2.0).min(1.0);
        let keep = ends[shorter] - left_out;
        let trim = [
            format!("-bsf:{kind}"),
            format!("noise=drop='gte(dts*tb,{keep:.3})'"),
        ];
        let args = copy_args(std::slice::from_ref(&staged), kinds, &trim, &trimmed);
        write_recording(job, &args, &trimmed, copy_timeout(bytes))?;
        streams = recorded_streams(job, &trimmed)?;
        let longer = 1 - shorter;
        if packets(job, &trimmed)?[longer] < copied[longer] {
            return Err(unwritten_recording("FFmpeg"));
        }
        fs::remove_file(&staged)?;
        staged = trimmed;
    }
    OpenOptions::new().write(true).open(&staged)?.sync_all()?;
    let end = if forced { CUT_SHORT } else { WHOLE };
    let name = format!("{}{end}", run.stem());
    let copy = workspace.join(name_set_aside(run.number, run.from_start, &name));
    fs::rename(&staged, &copy)?;
    run.delete_sources(&copy);
    Ok(Some(Piece::new(copy, &streams)))
}

/// Whether the `missing` pictures that a copy of `files` lacks are the ones in front of the first
/// keyframes, which FFmpeg leaves out because nothing can show them.
fn undecodable_opening(job: &MediaJob, files: &[PathBuf], missing: u64) -> Result<bool> {
    let mut opening = 0;
    for file in files {
        let streams = recorded_streams(job, file)?;
        let videos = streams
            .iter()
            .filter(|stream| stream["codec_type"] == "video");
        for index in 0..videos.count() {
            let mut args = [
                "-v",
                "error",
                "-show_entries",
                "packet=flags",
                "-of",
                "csv=p=0",
            ]
            .map(str::to_string)
            .to_vec();
            args.extend(["-select_streams".into(), format!("v:{index}")]);
            args.extend(["-read_intervals".into(), format!("%+#{}", missing + 1)]);
            args.push(file.to_string_lossy().into_owned());
            let timeout = copy_timeout(path_bytes(file)?);
            let result = run_capture(&job.toolchain.ffprobe, &args, b"", timeout, job.control)?;
            if let Some(error) = kept_from_work(&result) {
                return Err(error);
            }
            let listing = String::from_utf8_lossy(&result.stdout);
            let mut pictures = listing.lines().filter(|line| !line.trim().is_empty());
            match pictures.position(|flags| flags.contains('K')) {
                Some(position) => opening += position as u64,
                None => return Ok(false),
            }
        }
    }
    Ok(opening == missing)
}

/// The one of video and audio that ends so long before the other that the end of the run is not
/// the end of both. The frame it was cut off in stands in front of what the other one goes on with,
/// where FFmpeg does not get past it, so its last second is left out of the copy.
fn shorter_stream(ends: [f64; 2]) -> Option<usize> {
    const TOGETHER: f64 = 2.0;
    let apart = ends[0] * ends[1] > 0.0 && (ends[0] - ends[1]).abs() > TOGETHER;
    apart.then_some(usize::from(ends[1] < ends[0]))
}

/// FFmpeg arguments that copy the streams `kinds` of every file in `files` into one Matroska file.
fn copy_args(files: &[PathBuf], kinds: &[&str], options: &[String], output: &Path) -> Vec<String> {
    let mut args = input_args(files);
    for index in 0..files.len() {
        for kind in kinds {
            args.extend(["-map".into(), format!("{index}:{kind}?")]);
        }
    }
    args.extend(["-c".into(), "copy".into()]);
    args.extend_from_slice(options);
    args.extend(["-f".into(), "matroska".into()]);
    args.push(output.to_string_lossy().into_owned());
    args
}

/// The list FFmpeg's `concat` demuxer reads.
fn join_list(pieces: &[Piece]) -> String {
    let mut list = String::from("ffconcat version 1.0\n");
    for piece in pieces {
        // `file:` keeps the extended form of a path from being taken for a relative one.
        let path = piece.path.to_string_lossy().replace('\'', r"'\''");
        list.push_str(&format!("file 'file:{path}'\n"));
        if piece.cut {
            list.push_str(&format!("outpoint {:.3}\n", piece.seconds));
        }
    }
    list
}

/// FFmpeg arguments that read `files`, a list of `join_list` among them.
fn input_args(files: &[PathBuf]) -> Vec<String> {
    let mut args = ["-y", "-v", "error", "-nostdin"]
        .map(str::to_string)
        .to_vec();
    for file in files {
        if file.extension().is_some_and(|end| end == "ffconcat") {
            args.extend(["-f", "concat", "-safe", "0"].map(str::to_string));
        }
        args.extend(["-i".into(), file.to_string_lossy().into_owned()]);
    }
    args
}

/// FFmpeg arguments that copy the audio and video of every part into one file. Live HLS
/// carries timed metadata streams the MP4 container cannot hold, so only audio and video
/// are mapped.
pub(super) fn live_recording_remux_args(
    parts: &[PathBuf],
    output: &Path,
    container: &str,
    keep_seconds: Option<f64>,
) -> Vec<String> {
    let mut args = input_args(parts);
    for index in 0..parts.len() {
        args.extend([
            "-map".into(),
            format!("{index}:v?"),
            "-map".into(),
            format!("{index}:a?"),
        ]);
    }
    if let Some(seconds) = keep_seconds {
        args.extend(["-t".into(), format!("{seconds:.3}")]);
    }
    args.extend(["-c".into(), "copy".into()]);
    if container == "mp4" {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }
    args.extend([
        "-f".into(),
        if container == "mkv" {
            "matroska"
        } else {
            "mp4"
        }
        .into(),
        output.to_string_lossy().into_owned(),
    ]);
    args
}

/// FFmpeg arguments that write the first audio stream of `input` with the options `codec`.
fn recording_audio_args(
    input: &[PathBuf],
    output: &Path,
    codec: &[&str],
    keep_seconds: Option<f64>,
) -> Vec<String> {
    let mut args = input_args(input);
    args.extend(["-map", "0:a:0"].map(str::to_string));
    if let Some(seconds) = keep_seconds {
        args.extend(["-t".into(), format!("{seconds:.3}")]);
    }
    args.extend(codec.iter().map(|arg| arg.to_string()));
    args.extend(["-movflags", "+faststart"].map(str::to_string));
    args.push(output.to_string_lossy().into_owned());
    args
}

/// The audio and video streams of `file`; none where it holds none.
fn recorded_streams(job: &MediaJob, file: &Path) -> Result<Vec<Value>> {
    let mut args = ["-v", "error", "-show_streams", "-of", "json"]
        .map(str::to_string)
        .to_vec();
    args.push(file.to_string_lossy().into_owned());
    // Finding the length of a long fragmented file takes thousands of seeks.
    let timeout = copy_timeout(path_bytes(file)?);
    let result = run_capture(&job.toolchain.ffprobe, &args, b"", timeout, job.control)?;
    if let Some(error) = kept_from_work(&result) {
        return Err(error);
    }
    let probe: Value = serde_json::from_slice(&result.stdout).unwrap_or_default();
    let mut streams = probe["streams"].as_array().cloned().unwrap_or_default();
    streams.retain(|stream| matches!(stream["codec_type"].as_str(), Some("audio" | "video")));
    if streams.is_empty() {
        read_through(file)?;
    }
    Ok(streams)
}

/// How many packets of video and of audio `file` holds, counted by reading all of it. A file that
/// ended before the header of its format was complete holds none.
fn packets(job: &MediaJob, file: &Path) -> Result<[u64; 2]> {
    let mut args = ["-v", "error", "-count_packets", "-show_entries"]
        .map(str::to_string)
        .to_vec();
    args.extend(["stream=codec_type,nb_read_packets", "-of", "json"].map(str::to_string));
    args.push(file.to_string_lossy().into_owned());
    let bytes = path_bytes(file)?;
    let timeout = copy_timeout(bytes);
    let result = run_capture(&job.toolchain.ffprobe, &args, b"", timeout, job.control)?;
    if let Some(error) = kept_from_work(&result) {
        return Err(error);
    }
    if !result.status.success() {
        read_through(file)?;
        if bytes <= HEADER_BYTES {
            return Ok([0, 0]);
        }
        return Err(unwritten_recording(&bounded_tail(
            result.stderr.trim(),
            4096,
        )));
    }
    let probe: Value = serde_json::from_slice(&result.stdout)?;
    let streams = probe["streams"].as_array().into_iter().flatten();
    let mut counts = [0, 0];
    for stream in streams {
        let kind = match stream["codec_type"].as_str() {
            Some("video") => 0,
            Some("audio") => 1,
            _ => continue,
        };
        let count = stream["nb_read_packets"].as_str();
        counts[kind] += count.and_then(|count| count.parse().ok()).unwrap_or(0);
    }
    Ok(counts)
}

/// When the last video and the last audio stream end, counted from the first packet of all; zero
/// for a kind that is not there.
fn stream_ends(streams: &[Value]) -> [f64; 2] {
    let spans = streams.iter().filter_map(stream_time_span);
    let start = spans.map(|span| span.0).reduce(f64::min).unwrap_or(0.0);
    ["video", "audio"].map(|kind| {
        let of_kind = streams.iter().filter(|stream| stream["codec_type"] == kind);
        let spans = of_kind.filter_map(stream_time_span);
        spans.map(|span| span.1 - start).fold(0.0, f64::max)
    })
}

/// The error of a tool that this computer kept from its work, which says nothing of the recording.
fn kept_from_work(result: &Captured) -> Option<anyhow::Error> {
    let reason = machine_failure(result)?;
    Some(machine_error(&reason, unwritten_recording(&reason)))
}

fn unwritten_recording(reason: &str) -> anyhow::Error {
    anyhow!(crate::i18n::ui_format!(
        "Canlı kaydın kaydedilen kısmı dosyaya yazılamadı: {0}",
        "The recorded part of the live stream could not be written to a file: {0}",
        reason
    ))
}

/// Runs FFmpeg to write `output`. It ends without an error where an input could not be opened or
/// read to its end, and only says so.
fn write_recording(
    job: &MediaJob,
    args: &[String],
    output: &Path,
    timeout: Duration,
) -> Result<()> {
    let written = run_capture(&job.toolchain.ffmpeg, args, b"", timeout, job.control);
    let written = match written.map(|result| (kept_from_work(&result), result)) {
        Ok((Some(error), _)) => Err(error),
        Ok((None, result)) if result.status.success() && path_bytes(output).unwrap_or(0) > 0 => {
            let unread = |line: &&str| {
                line.contains("Error during demuxing") || line.contains("Impossible to open")
            };
            match result.stderr.lines().rev().find(unread) {
                Some(line) => Err(unwritten_recording(line.trim())),
                None => Ok(()),
            }
        }
        Ok((None, result)) => Err(unwritten_recording(&bounded_tail(
            result.stderr.trim(),
            4096,
        ))),
        Err(error) => Err(unfinished_merge(error, timeout)),
    };
    if written.is_err() {
        let _ = fs::remove_file(output);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::TempDir;
    use serde_json::json;

    fn write(folder: &TempDir, files: &[(&str, &str)]) {
        for (name, content) in files {
            fs::write(folder.0.join(name), content).unwrap();
        }
    }

    /// Every file of the folder but the record of the run, with its content.
    fn contents(folder: &TempDir) -> Vec<(String, String)> {
        let names = file_names(&folder.0).unwrap();
        names
            .into_iter()
            .filter(|name| name != LIVE_RUN_FILE)
            .map(|name| {
                let content = fs::read_to_string(folder.0.join(&name)).unwrap();
                (name, content)
            })
            .collect()
    }

    fn pairs(files: &[(&str, &str)]) -> Vec<(String, String)> {
        let owned = |(name, content): &(&str, &str)| (name.to_string(), content.to_string());
        files.iter().map(owned).collect()
    }

    fn single(from_start: bool) -> LiveRun {
        LiveRun::new(&MediaInfo::default(), from_start, &json!({}), false)
    }

    fn keep_longest_by_size(runs: &mut Vec<Run>) {
        keep_longest_from_start(runs, &mut |_| Ok(None)).unwrap();
    }

    #[test]
    fn every_run_finds_the_files_of_the_runs_before_it_under_their_numbers() {
        let folder = TempDir::new("recording");
        single(false).start(&folder.0, false).unwrap();
        write(
            &folder,
            &[
                ("media.f1.mp4.part", "picture"),
                ("media.f2.m4a.part", "sound"),
            ],
        );
        single(false).start(&folder.0, false).unwrap();
        // The source broke off, and the tool took that for the end of the stream.
        write(&folder, &[("media.mp4", "second run")]);
        single(true).start(&folder.0, false).unwrap();
        write(&folder, &[("media.mp4.part", "third run")]);

        single(true).start(&folder.0, false).unwrap();

        assert_eq!(
            contents(&folder),
            pairs(&[
                ("recording-001-now-media.f1.mp4.part", "picture"),
                ("recording-001-now-media.f2.m4a.part", "sound"),
                ("recording-002-now-media.mp4", "second run"),
                ("recording-003-start-media.mp4.part", "third run"),
            ])
        );
        assert_eq!(recorded_bytes(&folder.0, false), 7 + 5 + 10 + 9);
    }

    #[test]
    fn a_run_leaves_the_tags_of_the_finished_file_to_a_later_start_without_readable_addresses() {
        let folder = TempDir::new("recording");
        let request = AddRequest {
            embed_tags: Some(true),
            ..AddRequest::default()
        };
        let page = "https://site.example/channel?key=SECRET";
        let tags = tags_of(&request, &json!({"title": "Channel", "webpage_url": page}));
        let mut run = single(false);
        run.keep_tags(&tags).unwrap();
        run.start(&folder.0, false).unwrap();

        let record = fs::read_to_string(folder.0.join(LIVE_RUN_FILE)).unwrap();
        assert!(!record.contains("site.example"), "{record}");
        let later = LiveRun::read(&folder.0).unwrap();
        assert_eq!(later.kept_tags().unwrap(), tags);
        assert!(!tags.is_empty());
        assert!(single(false).kept_tags().unwrap().is_empty());
    }

    #[test]
    fn what_an_earlier_version_joined_from_the_parts_beside_it_is_not_recorded_twice() {
        let folder = TempDir::new("recording");
        write(
            &folder,
            &[
                ("media.mp4.part", "recorded"),
                ("joined.mkv", "copy"),
                ("media.mp4", "copy"),
            ],
        );

        single(false).start(&folder.0, false).unwrap();

        assert_eq!(
            contents(&folder),
            pairs(&[("recording-001-now-media.mp4.part", "recorded")])
        );
    }

    #[test]
    fn an_item_an_earlier_version_left_unfinished_is_no_recording() {
        let folder = TempDir::new("recording");
        let mut packets = [0u8; 377];
        for at in [0, 188, 376] {
            packets[at] = 0x47;
        }
        for name in ["001 - Clip.mp4.part", "002 - Channel.mp4.part"] {
            fs::write(folder.0.join(name), packets).unwrap();
        }
        write(&folder, &[("001 - Clip.mp4.ytdl", "{}")]);

        let run = LiveRun::unrecorded(&folder.0, true).unwrap().unwrap();

        assert_eq!(run.entries, BTreeSet::from(["002".to_owned()]));
        run.adopt(&folder.0, true).unwrap();
        let mut names = file_names(&folder.0).unwrap();
        names.retain(|name| name != LIVE_RUN_FILE);
        assert_eq!(
            names,
            [
                "001 - Clip.mp4.part",
                "001 - Clip.mp4.ytdl",
                "recording-001-now-002 - Channel.mp4.part",
            ]
        );
    }

    #[test]
    fn only_the_live_entries_of_a_playlist_are_set_aside() {
        let inspection = json!({"requested_entries": [1, 4, 7], "entries": [
            {"title": "Clip"}, {"title": "Channel", "is_live": true}, null
        ]});
        let mut run = LiveRun::new(&MediaInfo::default(), false, &inspection, true);
        let folder = TempDir::new("recording");
        run.start(&folder.0, true).unwrap();
        write(
            &folder,
            &[
                ("001 - Clip.mp4", "finished"),
                ("004 - Channel.mp4.part", "live"),
                ("007 - Next.mp4.part", "no recording"),
            ],
        );

        run.start(&folder.0, true).unwrap();

        assert_eq!(
            contents(&folder),
            pairs(&[
                ("001 - Clip.mp4", "finished"),
                ("007 - Next.mp4.part", "no recording"),
                ("recording-001-now-004 - Channel.mp4.part", "live"),
            ])
        );
    }

    #[test]
    fn runs_from_the_beginning_stand_for_each_other_and_later_ones_follow() {
        let folder = TempDir::new("recording");
        write(
            &folder,
            &[
                ("recording-001-start-media.mp4.part", "the longest run"),
                ("recording-002-start-media.mp4.part", "short"),
                ("recording-003-now-media.mp4.part", "from then on"),
            ],
        );
        let request = AddRequest::default();
        let numbers = |last: &LiveRun| {
            let mut runs = recorded_runs(&folder.0, &request, last).unwrap();
            let runs = runs.get_mut("").unwrap();
            keep_longest_by_size(runs);
            runs.iter().map(|run| run.number).collect::<Vec<_>>()
        };
        assert_eq!(numbers(&single(true)), [1, 3]);

        let last = single(true);
        write(&folder, &[("media.mp4.part", "not as long")]);
        assert!(!outgrew_earlier_runs(&folder.0, &request, &last));
        write(
            &folder,
            &[("media.mp4.part", "longer than the longest run")],
        );
        assert!(outgrew_earlier_runs(&folder.0, &request, &last));
        assert_eq!(numbers(&last), [4, 3]);
    }

    /// A run can be recorded in another quality than the one before it, so its size says nothing.
    #[test]
    fn runs_are_compared_by_the_time_they_recorded() {
        const ENDED: &str = "media.mp4";
        const BROKEN_OFF: &str = "media.mp4.part";
        let kept = |recorded: &[(bool, &str, f64)]| {
            let runs = (1..)
                .zip(recorded)
                .map(|(number, (from_start, file, _))| Run {
                    number,
                    from_start: *from_start,
                    broadcast: String::new(),
                    files: vec![(file.to_string(), file.into())],
                });
            let mut runs = runs.collect::<Vec<_>>();
            let mut seconds = |run: &Run| Ok(Some(recorded[run.number as usize - 1].2));
            keep_longest_from_start(&mut runs, &mut seconds).unwrap();
            runs.iter().map(|run| run.number).collect::<Vec<_>>()
        };
        let (start, now) = (true, false);

        assert_eq!(
            kept(&[(start, BROKEN_OFF, 90.0), (start, BROKEN_OFF, 100.0)]),
            [2]
        );
        assert_eq!(
            kept(&[(start, BROKEN_OFF, 100.0), (start, BROKEN_OFF, 90.0)]),
            [1]
        );
        // The whole stream holds what was recorded of it before.
        let earlier = [(now, BROKEN_OFF, 40.0), (now, BROKEN_OFF, 50.0)];
        let ended = |seconds| [&earlier[..], &[(start, ENDED, seconds)]].concat();
        assert_eq!(kept(&ended(100.0)), [3]);
        // The source had only the last minute left.
        assert_eq!(kept(&ended(60.0)), [1, 2, 3]);
        let window = [
            (start, BROKEN_OFF, 90.0),
            (now, BROKEN_OFF, 10.0),
            (start, ENDED, 60.0),
        ];
        assert_eq!(kept(&window), [1, 2, 3]);
    }

    /// A crash leaves the copy of a run beside the files it was made of.
    #[test]
    fn a_run_with_a_copy_beside_its_files_counts_once() {
        let folder = TempDir::new("recording");
        write(
            &folder,
            &[
                ("recording-001-start-media.mp4.part", "a short run"),
                ("recording-001-start-media.cut.mkv", "a short run"),
                ("recording-002-start-media.mp4.part", "the longest run"),
            ],
        );
        let last = single(true);
        let mut runs = recorded_runs(&folder.0, &AddRequest::default(), &last).unwrap();
        let runs = runs.get_mut("").unwrap();
        let published = runs[0].published_files();
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].1, ".mkv");

        keep_longest_by_size(runs);

        assert_eq!(runs[0].number, 2);
    }

    #[test]
    fn a_recording_is_found_when_a_change_of_the_numbers_was_cut_off() {
        let folder = TempDir::new("recording");
        let output = folder.0.join("list");
        let request = AddRequest {
            url: "https://site.example/list".into(),
            kind: DownloadKind::Video,
            playlist: true,
            ..AddRequest::default()
        };
        let plan = OutputPlan::new(&output, &request, None).unwrap();
        let inspection = json!({"requested_entries": [2], "entries": [{"is_live": true}]});
        LiveRun::new(&MediaInfo::default(), false, &inspection, true)
            .start(&plan.workspace, true)
            .unwrap();
        let moving = ".moving-1-002-recording-001-now-003 - Channel.mp4.part";
        fs::write(plan.workspace.join(moving), "recorded").unwrap();

        let earlier = LiveRun::earlier(&output, true, false).unwrap();

        assert_eq!(earlier.map(|(_, bytes)| bytes), Some(8));
        let name = "recording-001-now-002 - Channel.mp4.part";
        assert!(plan.workspace.join(name).exists());
    }

    #[test]
    fn a_recording_from_the_beginning_comes_before_what_was_recorded_later() {
        let folder = TempDir::new("recording");
        write(
            &folder,
            &[
                ("recording-001-start-media.mp4.part", "short"),
                ("recording-002-now-media.mp4.part", "a later moment"),
                (
                    "recording-003-start-media.mp4.part",
                    "the longest one from the beginning",
                ),
            ],
        );
        let request = AddRequest::default();
        let numbers = |last: &LiveRun| {
            let mut runs = recorded_runs(&folder.0, &request, last).unwrap();
            let runs = runs.get_mut("").unwrap();
            keep_longest_by_size(runs);
            runs.iter().map(|run| run.number).collect::<Vec<_>>()
        };
        assert_eq!(numbers(&single(true)), [3, 2]);

        // The tool ended this one by itself, so it holds the stream from its beginning to its end.
        write(
            &folder,
            &[(
                "media.mp4",
                "the whole stream from its beginning to its end",
            )],
        );
        assert_eq!(numbers(&single(true)), [4]);

        // The app was closed before that file was saved, and the stream went on after all. What
        // was recorded then is not in the file.
        write(
            &folder,
            &[
                (
                    "recording-004-start-media.mp4",
                    "the whole stream from its beginning to a break",
                ),
                ("recording-005-now-media.mp4.part", "after the break"),
            ],
        );
        fs::remove_file(folder.0.join("media.mp4")).unwrap();
        assert_eq!(numbers(&single(false)), [4, 5]);
    }

    /// The address of a channel leads to another broadcast on another day.
    #[test]
    fn a_run_from_the_beginning_replaces_only_runs_of_its_own_broadcast() {
        const ENDED: &str = "media.mp4";
        const BROKEN_OFF: &str = "media.mp4.part";
        let kept = |runs: &[(&str, bool, &str, usize)]| {
            let folder = TempDir::new("recording");
            let mut last = LiveRun::default();
            for (id, from_start, file, bytes) in runs {
                let inspection = match *id {
                    "" => json!({"formats": []}),
                    id => json!({"extractor_key": "Site", "id": id, "formats": []}),
                };
                last = LiveRun::new(&MediaInfo::default(), *from_start, &inspection, false);
                last.start(&folder.0, false).unwrap();
                fs::write(folder.0.join(file), vec![0; *bytes]).unwrap();
            }
            let numbers = |last: &LiveRun| {
                let mut runs = recorded_runs(&folder.0, &AddRequest::default(), last).unwrap();
                let runs = runs.get_mut("").unwrap();
                keep_longest_by_size(runs);
                runs.iter().map(|run| run.number).collect::<Vec<_>>()
            };
            // The record in the work folder is all that the next start of the app has.
            let numbers = [numbers(&last), numbers(&LiveRun::read(&folder.0).unwrap())];
            assert_eq!(numbers[0], numbers[1], "{runs:?}");
            numbers[0].clone()
        };

        for (first, second) in [(ENDED, ENDED), (ENDED, BROKEN_OFF), (BROKEN_OFF, ENDED)] {
            for (short, long) in [(20, 30), (30, 20)] {
                let runs = |ids: [&'static str; 2]| {
                    kept(&[(ids[0], true, first, short), (ids[1], true, second, long)])
                };
                let case = format!("{first} {short}, {second} {long}");
                assert_eq!(runs(["monday", "tuesday"]), [1, 2], "{case}");
                // A shorter run that ended by itself holds the end of a stream whose beginning
                // the source no longer has.
                let kept = match (short > long, second) {
                    (true, ENDED) => vec![1, 2],
                    (true, _) => vec![1],
                    (false, _) => vec![2],
                };
                for ids in [["monday", "monday"], ["", "tuesday"], ["", ""]] {
                    assert_eq!(runs(ids), kept, "{case}, {ids:?}");
                }
            }
        }
        assert_eq!(
            kept(&[
                ("monday", true, BROKEN_OFF, 20),
                ("monday", false, BROKEN_OFF, 20),
                ("tuesday", true, BROKEN_OFF, 10),
                ("tuesday", true, ENDED, 90),
            ]),
            [1, 2, 4]
        );

        // The address leads back to the first broadcast.
        let there_and_back = |from_start: bool, file: &str, bytes: [usize; 3]| {
            kept(&[
                ("monday", from_start, BROKEN_OFF, bytes[0]),
                ("tuesday", from_start, file, bytes[1]),
                ("monday", from_start, file, bytes[2]),
            ])
        };
        assert_eq!(there_and_back(true, BROKEN_OFF, [20, 10, 30]), [3, 2]);
        assert_eq!(there_and_back(true, BROKEN_OFF, [30, 10, 20]), [1, 2]);
        assert_eq!(there_and_back(true, ENDED, [20, 90, 30]), [3, 2]);
        assert_eq!(there_and_back(false, BROKEN_OFF, [20, 10, 30]), [1, 3, 2]);
        // The run without an id goes on with the broadcast before it, not with the newest one.
        assert_eq!(
            kept(&[
                ("monday", true, BROKEN_OFF, 20),
                ("tuesday", true, BROKEN_OFF, 10),
                ("monday", true, BROKEN_OFF, 30),
                ("", true, BROKEN_OFF, 40),
            ]),
            [4, 2]
        );
        assert_eq!(
            kept(&[
                ("monday", false, BROKEN_OFF, 20),
                ("tuesday", false, BROKEN_OFF, 10),
                ("monday", true, ENDED, 40),
            ]),
            [3, 2]
        );
    }

    #[test]
    fn runs_from_the_oldest_moment_the_source_still_has_do_not_replace_each_other() {
        let kept = |days: i64| {
            let folder = TempDir::new("recording");
            let began = chrono::Utc::now().timestamp() - days * 24 * 60 * 60;
            let inspection = json!({"formats": [], "release_timestamp": began});
            let mut last = LiveRun::default();
            let part = "media.mp4.part";
            for (file, bytes) in [(part, 20), (part, 30), (part, 10), ("media.mp4", 90)] {
                last = LiveRun::new(&MediaInfo::default(), true, &inspection, false);
                last.start(&folder.0, false).unwrap();
                fs::write(folder.0.join(file), vec![0; bytes]).unwrap();
            }
            let mut runs = recorded_runs(&folder.0, &AddRequest::default(), &last).unwrap();
            let runs = runs.get_mut("").unwrap();
            keep_longest_by_size(runs);
            runs.iter().map(|run| run.number).collect::<Vec<_>>()
        };

        assert_eq!(kept(4), [4]);
        assert_eq!(kept(6), [1, 2, 3, 4]);
    }

    /// A slow disk is as slow for every later attempt.
    #[test]
    fn a_run_that_takes_too_long_to_read_is_compared_by_its_size() {
        let folder = TempDir::new("recording");
        let ffmpeg = folder.0.join("ffmpeg.cmd");
        fs::write(&ffmpeg, "@ping -n 60 127.0.0.1 > nul\r\n").unwrap();
        let tools =
            tools::VerifiedTools::staged("yt-dlp".into(), "deno".into(), ffmpeg, "ffprobe".into());
        let request = AddRequest::default();
        let file = folder.0.join("media.mp4.part");
        fs::write(&file, "recorded").unwrap();
        let run = Run {
            number: 1,
            from_start: true,
            broadcast: String::new(),
            files: vec![("media.mp4.part".into(), file.clone())],
        };
        let control = TransferControl::default();
        let measured = || {
            let job = MediaJob {
                request: &request,
                output: &file,
                toolchain: &tools,
                control: &control,
                network: &NetworkGovernor::new(2),
                id: "job-1",
            };
            recorded_seconds(&job, &run, Duration::from_millis(300))
        };

        assert_eq!(measured().unwrap(), None);
        control.cancel();
        assert!(measured().is_err());
    }

    #[test]
    fn the_files_of_a_run_get_one_number_when_setting_them_aside_is_cut_off() {
        use std::os::windows::fs::OpenOptionsExt;
        let folder = TempDir::new("recording");
        single(false).start(&folder.0, false).unwrap();
        write(
            &folder,
            &[
                ("media.f1.mp4.part", "picture"),
                ("media.f2.m4a.part", "sound"),
            ],
        );
        let held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(folder.0.join("media.f2.m4a.part"))
            .unwrap();
        assert!(single(false).start(&folder.0, false).is_err());
        drop(held);

        single(false).start(&folder.0, false).unwrap();

        assert_eq!(
            contents(&folder),
            pairs(&[
                ("recording-001-now-media.f1.mp4.part", "picture"),
                ("recording-001-now-media.f2.m4a.part", "sound"),
            ])
        );
    }

    #[test]
    fn an_item_that_is_not_live_counts_once_in_an_audio_playlist() {
        let folder = TempDir::new("recording");
        write(
            &folder,
            &[
                // An earlier attempt copied the finished item before it failed.
                ("recording-001-now-001 - Song.whole.mkv", "song"),
                ("001 - Song.m4a", "song"),
                ("recording-001-now-002 - Radio.m4a.part", "first run"),
                ("002 - Radio.m4a.part", "second run"),
                ("003 - Next.m4a.part", "unfinished"),
            ],
        );
        let inspection = json!({"entries": [{}, {"is_live": true}, {}]});
        let last = LiveRun::new(&MediaInfo::default(), false, &inspection, true);
        let request = AddRequest {
            kind: DownloadKind::Audio,
            playlist: true,
            ..AddRequest::default()
        };

        let entries = recorded_runs(&folder.0, &request, &last).unwrap();

        let runs = entries
            .iter()
            .map(|(entry, runs)| (entry.as_str(), runs.len()));
        assert_eq!(runs.collect::<Vec<_>>(), [("001", 1), ("002", 2)]);
        assert!(entries["001"][0].finished_file().is_some());
    }

    #[test]
    fn a_source_that_never_comes_back_ends_the_recording() {
        let control = TransferControl::default();
        let mut reconnects = Reconnects::default();
        let mut wait = |recorded| {
            reconnects.wait(recorded, &control, &mut |_| {}, 0);
            reconnects.given_up
        };
        let short = Duration::from_secs(5);
        let mut attempts = 0;
        while !wait(short) {
            attempts += 1;
            assert!(attempts < 100, "the attempts never end");
            // A run that recorded for a while shows that the source is there.
            if attempts == 3 {
                assert!(!wait(STEADY_RUN));
            }
        }
        assert_eq!(attempts, 3 + RECONNECT_WAITS.len() - 1);
        assert_eq!(reconnects.warnings().len(), 1);
    }

    #[test]
    fn a_stream_the_site_calls_over_is_told_from_a_source_out_of_reach() {
        let over = |line: &str| stream_is_over(&inspection_failure(&format!("ERROR: {line}"), &[]));
        for line in [
            "[site:stream] name: The channel is not currently live",
            "[site] name: This live event has ended.",
            "[site] name: The channel is offline",
        ] {
            assert!(over(line), "{line}");
        }
        for line in [
            "[generic] Unable to download webpage: HTTP Error 404: Not Found",
            "[site] name: Unable to download JSON metadata: ('Connection aborted.', timeout)",
            "[generic] live: Tunnel connection failed: 502 Bad Gateway",
            "[site] name: Unable to extract the player response; please report this issue",
        ] {
            assert!(!over(line), "{line}");
        }
    }

    #[test]
    fn a_join_leaves_out_the_unfinished_end_of_a_run_and_takes_any_folder_name() {
        let piece = |path: &str, cut| Piece {
            path: path.into(),
            seconds: 9.5,
            cut,
            ends: [9.5; 2],
            streams: Vec::new(),
        };
        let list = join_list(&[
            piece(r"\\?\C:\it's\a.mkv", true),
            piece(r"\\?\C:\it's\b.mkv", false),
        ]);
        assert_eq!(
            list,
            concat!(
                "ffconcat version 1.0\n",
                r"file 'file:\\?\C:\it'\''s\a.mkv'",
                "\noutpoint 9.500\n",
                r"file 'file:\\?\C:\it'\''s\b.mkv'",
                "\n"
            )
        );
    }

    #[test]
    fn a_joined_file_has_the_name_of_the_stream_it_is_made_of() {
        let stem = |names: &[&str]| {
            let files = names.iter().map(|name| (name.to_string(), PathBuf::new()));
            let run = Run {
                number: 1,
                from_start: false,
                broadcast: String::new(),
                files: files.collect(),
            };
            run.stem().to_owned()
        };
        assert_eq!(
            stem(&["media.f137.mp4.part", "media.f140.m4a.part"]),
            "media"
        );
        assert_eq!(stem(&["004 - Ch. 5.first.mp4.part"]), "004 - Ch. 5.first");
        assert_eq!(stem(&["004 - Channel.cut.mkv"]), "004 - Channel");
    }
}
