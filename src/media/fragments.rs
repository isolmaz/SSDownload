//! What the unfinished streams of a media tool run hold, so that a later run continues only behind
//! bytes that are known to be there.
//!
//! The tool downloads the fragments of a stream in parallel and appends them in order to
//! `<stream>.part`. The index it keeps in `<stream>.ytdl` counts finished downloads as well as
//! appended fragments, so a run that is ended at any moment can leave an index ahead of the file
//! or behind it. The tool is therefore told to keep the file of every fragment
//! (`<stream>.part-Frag<number>`): the fragment files whose sizes add up to the length of the
//! `.part` are the ones it holds. That point is recorded once the `.part` is on the disk, and only
//! then the fragment files before it are deleted, so a crash or a power loss leaves either the
//! record of a point or the files that prove it.

use super::*;
use std::{
    collections::BTreeMap,
    io::{Seek, SeekFrom},
};

const RECORD_FILE: &str = ".fragments";
/// How often a running tool's fragments are looked at. The fragment files of this time are what
/// the download needs on the disk beside its `.part`.
const CHECK_INTERVAL: Duration = Duration::from_secs(2);
const FRAGMENT_MARK: &str = ".part-Frag";
const UNFINISHED: &str = " (unfinished)";

/// The last fragment a stream's `.part` holds and where that fragment ends.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Appended {
    index: u64,
    bytes: u64,
    /// The fragments before `index` that the source no longer had and the tool left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    skipped: Vec<u64>,
}

pub(super) struct FragmentRecord {
    workspace: PathBuf,
    streams: BTreeMap<String, Appended>,
    /// Whether the tool may leave out a fragment the source no longer has.
    skips_allowed: bool,
    /// The playlist entries none of whose streams comes in fragments.
    pub(super) in_one_piece: BTreeSet<String>,
    /// The fragments the tool left out of the streams it finished.
    skipped: BTreeSet<u64>,
    checked_at: Instant,
}

/// The finished fragment files of every stream, by the stream's file name: number and size.
fn fragment_files(workspace: &Path) -> Result<BTreeMap<String, BTreeMap<u64, u64>>> {
    let mut streams = BTreeMap::<String, BTreeMap<u64, u64>>::new();
    for entry in fs::read_dir(workspace)? {
        let entry = entry?;
        let name = entry.file_name();
        // A fragment that is still being downloaded is `<number>.part`.
        let fragment = name
            .to_str()
            .and_then(|name| name.rsplit_once(FRAGMENT_MARK))
            .and_then(|(stream, number)| Some((stream, number.parse::<u64>().ok()?)));
        if let Some(((stream, number), file)) = fragment.zip(fs::metadata(entry.path()).ok()) {
            let files = streams.entry(stream.to_owned()).or_default();
            files.insert(number, file.len());
        }
    }
    Ok(streams)
}

/// The last of `files` that a `.part` of `length` bytes holds, counted on from `start`. `None`
/// where none of them ends there or more than one could. Where the `.part` is shorter than the files
/// together, `ends_inside` tells whether the last one is whole.
fn appended_until(
    start: &Appended,
    files: &BTreeMap<u64, u64>,
    length: u64,
    skips_allowed: bool,
) -> Option<Appended> {
    let mut reached = None;
    let mut next = start.clone();
    // AES-128 fills a fragment up to a multiple of 16 bytes with 1 to 16 bytes that the tool
    // takes off before it appends the fragment.
    let (mut most, mut padding) = (start.bytes, 0);
    for (&number, &size) in files.range(start.index + 1..) {
        if number != next.index + 1 {
            if !skips_allowed {
                break;
            }
            next.skipped.extend(next.index + 1..number);
        }
        next.index = number;
        most += size;
        if size % 16 == 0 {
            padding += 16;
        }
        if most.saturating_sub(padding) > length {
            break;
        }
        if length <= most {
            if reached.is_some() {
                return None;
            }
            next.bytes = length;
            reached = Some(next.clone());
        }
    }
    reached
}

/// Whether the first `length` bytes of `part` break off inside the fragment in `file`, 1 to `short`
/// bytes before its end. A fragment that is not encrypted has the same bytes in both. Those of an
/// encrypted one are not found in the `.part`, which holds them decrypted. The tool can have
/// appended more to the `.part` since its length was read.
fn ends_inside(part: &Path, length: u64, file: &Path, short: u64) -> std::io::Result<bool> {
    const COMPARED: u64 = 4096;
    if short == 0 {
        return Ok(false);
    }
    let before = |path: &Path, end: u64, bytes: u64| {
        let mut file = fs::File::open(path)?;
        file.seek(SeekFrom::Start(end.saturating_sub(bytes)))?;
        let mut before = vec![0; end.min(bytes) as usize];
        file.read_exact(&mut before).map(|()| before)
    };
    let written = before(part, length, COMPARED)?;
    let fragment = before(file, fs::metadata(file)?.len(), COMPARED + short)?;
    Ok((1..=short as usize).any(|missing| {
        let begun = &fragment[..fragment.len().saturating_sub(missing)];
        let compared = begun.len().min(written.len());
        written[written.len() - compared..] == begun[begun.len() - compared..]
    }))
}

/// Whether the tool's own downloader writes `stream`: beside the file it keeps an index and the
/// fragments. FFmpeg, which records a live stream, leaves neither.
pub(super) fn comes_in_fragments(names: &[String], stream: &str) -> bool {
    let rests = names.iter().filter_map(|name| name.strip_prefix(stream));
    let mut rests = rests.filter(|rest| *rest == ".ytdl" || rest.starts_with(FRAGMENT_MARK));
    rests.next().is_some()
}

/// Puts the unfinished files of a playlist that can be live recordings of an earlier version among
/// the finished ones, because a new download would delete them: such a version kept no record of
/// fragments, and nothing beside the file explains it.
pub(super) fn keep_unexplained_parts(workspace: &Path) -> Result<()> {
    if workspace.join(RECORD_FILE).exists() {
        return Ok(());
    }
    let names = file_names(workspace)?;
    let ready = workspace.join(READY_DIR);
    for name in &names {
        let path = workspace.join(name);
        let Some(stream) = name.strip_suffix(".part").filter(|_| !is_set_aside(&path)) else {
            continue;
        };
        let explained = stream.contains(FRAGMENT_MARK) || comes_in_fragments(&names, stream);
        if explained || path_bytes(&path)? == 0 {
            continue;
        }
        let (stem, end) = stream.rsplit_once('.').unwrap_or((stream, "mp4"));
        fs::create_dir_all(&ready)?;
        fs::rename(&path, ready.join(format!("{stem}{UNFINISHED}.{end}")))?;
    }
    Ok(())
}

/// The files `keep_unexplained_parts` has kept.
pub(super) fn kept_parts(workspace: &Path) -> Vec<String> {
    let mut names = file_names(&workspace.join(READY_DIR)).unwrap_or_default();
    names.retain(|name| name.contains(UNFINISHED));
    names
}

impl FragmentRecord {
    pub(super) fn open(workspace: &Path, skips_allowed: bool) -> Self {
        // Without a readable record nothing is known, and the unfinished streams start over.
        let streams = fs::read(workspace.join(RECORD_FILE))
            .ok()
            .and_then(|record| serde_json::from_slice(&record).ok())
            .unwrap_or_default();
        Self {
            workspace: workspace.to_path_buf(),
            streams,
            skips_allowed,
            in_one_piece: BTreeSet::new(),
            skipped: BTreeSet::new(),
            checked_at: Instant::now(),
        }
    }

    /// Drops every recorded point. The names they are recorded under are about to belong to other
    /// streams.
    pub(super) fn forget(workspace: &Path) -> Result<()> {
        let mut record = Self::open(workspace, false);
        if record.streams.is_empty() {
            return Ok(());
        }
        record.streams.clear();
        record.save()
    }

    fn save(&self) -> Result<()> {
        crate::recovery::atomic_write(
            &self.workspace.join(RECORD_FILE),
            &serde_json::to_vec(&self.streams)?,
        )
    }

    /// Looks at the fragments of a running tool once per interval. What cannot be recorded now
    /// stays in the fragment files for the next look.
    pub(super) fn check_when_due(&mut self) {
        if self.checked_at.elapsed() >= CHECK_INTERVAL {
            let _ = self.check();
            self.checked_at = Instant::now();
        }
    }

    /// Records how far every stream has been written and deletes the fragment files that are no
    /// longer needed for it.
    pub(super) fn check(&mut self) -> Result<()> {
        let mut unneeded = Vec::new();
        let mut changed = false;
        let mut listed = fragment_files(&self.workspace)?;
        for stream in self.streams.keys() {
            listed.entry(stream.clone()).or_default();
        }
        for (stream, files) in listed {
            let file_of = |number: &u64| {
                self.workspace
                    .join(format!("{stream}{FRAGMENT_MARK}{number}"))
            };
            let part = self.workspace.join(format!("{stream}.part"));
            let Ok(length) = fs::metadata(&part).map(|part| part.len()) else {
                // The tool gave the finished stream its name. It counts as finished once it is on
                // the disk.
                let finished = self.workspace.join(&stream);
                match OpenOptions::new().write(true).open(finished) {
                    Ok(finished) => finished.sync_data()?,
                    // The tool made another file of it.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
                let last = self.streams.remove(&stream);
                changed |= last.is_some();
                if self.skips_allowed {
                    let last = last.unwrap_or_default();
                    let mut next = last.index + 1;
                    for &number in files.range(next..).map(|(number, _)| number) {
                        self.skipped.extend(next..number);
                        next = number + 1;
                    }
                    self.skipped.extend(last.skipped);
                }
                unneeded.extend(files.keys().map(file_of));
                continue;
            };
            let start = self.streams.get(&stream).cloned().unwrap_or_default();
            // The tool rewrites the cues of a WebVTT stream while it appends them.
            let reached = if stream.ends_with(".vtt") {
                None
            } else {
                appended_until(&start, &files, length, self.skips_allowed)
            };
            let whole = |reached: &Appended| {
                let counted = files.range(start.index + 1..=reached.index);
                let bytes = start.bytes + counted.map(|(_, size)| size).sum::<u64>();
                let last = file_of(&reached.index);
                let broken_off = ends_inside(&part, length, &last, bytes - length);
                broken_off.is_ok_and(|broken_off| !broken_off)
            };
            if let Some(reached) = reached.filter(whole) {
                OpenOptions::new().write(true).open(&part)?.sync_data()?;
                let held = files.keys().take_while(|number| **number <= reached.index);
                unneeded.extend(held.map(file_of));
                self.streams.insert(stream, reached);
                changed = true;
            }
        }
        if changed {
            self.save()?;
        }
        for file in unneeded {
            let _ = fs::remove_file(file);
        }
        Ok(())
    }

    /// Prepares the work folder for a new run of the tool: every unfinished stream is cut back to
    /// the point recorded for it, and one without such a point is discarded. `continues` says
    /// whether the new run is sure to number the fragments as the runs before it did; otherwise
    /// no recorded point is of use. `fragmented` says whether the streams of the job come in
    /// fragments, which a `.part` alone does not show. Returns the discarded files and bytes.
    pub(super) fn settle(&mut self, continues: bool, fragmented: bool) -> Result<(usize, u64)> {
        let mut unfinished = self.streams.keys().cloned().collect::<BTreeSet<_>>();
        let mut fragments = Vec::new();
        for entry in fs::read_dir(&self.workspace)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| !name.starts_with('.')) else {
                continue;
            };
            // What earlier runs of a live recording left is no work of the next run.
            if is_set_aside(&entry.path()) {
                continue;
            }
            if let Some((stream, _)) = name.rsplit_once(FRAGMENT_MARK) {
                unfinished.insert(stream.to_owned());
                fragments.push(entry.path());
            } else if let Some(stream) = name.strip_suffix(".ytdl") {
                unfinished.insert(stream.to_owned());
            } else if let Some(stream) = name
                .strip_suffix(".part")
                .filter(|stream| fragmented && !self.in_one_piece.contains(entry_of(stream)))
            {
                unfinished.insert(stream.to_owned());
            }
        }
        let recordings = LiveRun::recorded_entries(&self.workspace);
        let (mut files, mut bytes) = (0, 0);
        for stream in unfinished {
            let part = self.workspace.join(format!("{stream}.part"));
            let state = self.workspace.join(format!("{stream}.ytdl"));
            let length = fs::metadata(&part).map(|part| part.len()).ok();
            let point = self
                .streams
                .get(&stream)
                .filter(|point| continues && length.is_some_and(|length| length >= point.bytes));
            if let Some(point) = point {
                OpenOptions::new()
                    .write(true)
                    .open(&part)?
                    .set_len(point.bytes)?;
                let index = serde_json::json!({
                    "downloader": {"current_fragment": {"index": point.index}}
                });
                fs::write(&state, index.to_string())?;
                continue;
            }
            self.streams.remove(&stream);
            // Without its `.part` the stream was given its name, but nothing says that the file
            // reached the disk. A recording is kept all the same.
            let named = self.workspace.join(&stream);
            let named = (!recordings.contains(entry_of(&stream))).then_some(named);
            for path in [part, state].into_iter().chain(named) {
                if let Ok(discarded) = fs::metadata(&path) {
                    fs::remove_file(&path)?;
                    files += 1;
                    bytes += discarded.len();
                }
            }
        }
        for fragment in fragments {
            fs::remove_file(fragment)?;
        }
        self.save()?;
        Ok((files, bytes))
    }

    /// The numbers of the fragments the source no longer had, over all streams.
    pub(super) fn skipped(&self) -> impl Iterator<Item = u64> + '_ {
        let unfinished = self.streams.values().flat_map(|stream| &stream.skipped);
        self.skipped.iter().chain(unfinished).copied()
    }
}

/// The playlist with every segment's initialization vector and byte offset written out where the
/// playlist leaves them to be counted. The tool counts them over the segments it downloads
/// itself, so a run that continues in the middle of the list would count wrong ones.
pub(super) fn with_explicit_positions(playlist: &str) -> String {
    let mut output = String::with_capacity(playlist.len());
    let mut sequence = 0u64;
    let mut implied_key = None;
    let mut range_end = 0u64;
    for line in playlist.lines() {
        let trimmed = line.trim();
        if let Some(first) = trimmed.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            sequence = first.trim().parse().unwrap_or(0);
        } else if trimmed.starts_with("#EXT-X-KEY:") {
            let given = trimmed.contains("IV=0x") || trimmed.contains("IV=0X");
            implied_key =
                (trimmed.contains("METHOD=AES-128") && !given).then(|| trimmed.to_owned());
        } else if let Some(range) = trimmed.strip_prefix("#EXT-X-BYTERANGE:") {
            let (length, offset) = match range.split_once('@') {
                Some((length, offset)) => (length, offset.trim().parse().unwrap_or(0)),
                None => (range, range_end),
            };
            range_end = offset + length.trim().parse::<u64>().unwrap_or(0);
            output.push_str(&format!("#EXT-X-BYTERANGE:{}@{offset}\n", length.trim()));
            continue;
        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
            if let Some(key) = &implied_key {
                output.push_str(&format!("{key},IV=0x{sequence:032x}\n"));
            }
            sequence += 1;
        }
        output.push_str(line);
        output.push('\n');
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::TempDir;

    fn sizes(files: &[(u64, u64)]) -> BTreeMap<u64, u64> {
        files.iter().copied().collect()
    }

    fn point(index: u64, bytes: u64) -> Appended {
        Appended {
            index,
            bytes,
            skipped: Vec::new(),
        }
    }

    #[test]
    fn the_sizes_of_the_fragment_files_say_which_fragment_was_appended_last() {
        let start = point(2, 5_000);
        let files = sizes(&[(2, 900), (3, 1_001), (4, 2_003), (5, 777)]);
        let until = |length| appended_until(&start, &files, length, false);

        assert_eq!(until(6_001), Some(point(3, 6_001)));
        assert_eq!(until(8_004), Some(point(4, 8_004)));
        assert_eq!(until(8_781), Some(point(5, 8_781)));
        // Nothing new, a fragment written halfway, and more than the files explain.
        for length in [5_000, 7_000, 8_782] {
            assert_eq!(until(length), None, "{length}");
        }
        // The third fragment is still being downloaded: the fourth cannot have been appended.
        let without_third = sizes(&[(4, 2_003), (5, 777)]);
        let reached = appended_until(&start, &without_third, 7_003, false);
        assert_eq!(reached, None);
    }

    #[test]
    fn the_padding_of_encrypted_fragments_is_not_in_the_file() {
        let files = sizes(&[(1, 1_600), (2, 3_200), (3, 160)]);
        let until = |length| appended_until(&Appended::default(), &files, length, false);

        assert_eq!(until(1_599), Some(point(1, 1_599)));
        assert_eq!(until(4_800 - 17), Some(point(2, 4_783)));
        assert_eq!(until(4_960 - 3), Some(point(3, 4_957)));
        assert_eq!(until(3_000), None);
        // Fragments as small as the padding do not tell where the file ends.
        let tiny = sizes(&[(1, 16), (2, 16)]);
        let reached = appended_until(&Appended::default(), &tiny, 16, false);
        assert_eq!(reached, None);
    }

    /// A fragment of 1600 bytes as the tool downloads it and as it appends it.
    fn fragment(number: u8, encrypted: bool) -> (Vec<u8>, Vec<u8>) {
        let bytes = (0..1_600u32).map(|at| (at * at % 251) as u8 ^ number);
        let bytes = bytes.collect::<Vec<_>>();
        match encrypted {
            true => {
                let decrypted = bytes[..1_600 - usize::from(number)].iter();
                let decrypted = decrypted.map(|byte| byte ^ 0xa5).collect();
                (bytes, decrypted)
            }
            false => (bytes.clone(), bytes),
        }
    }

    /// The tool appends the end of the fragment, or the next one, after the length was read.
    #[test]
    fn what_is_appended_after_the_length_was_read_does_not_make_a_fragment_whole() {
        let folder = TempDir::new("fragments");
        let [part, file] =
            ["media.mp4.part", "media.mp4.part-Frag2"].map(|name| folder.0.join(name));
        let encrypted = fragment(1, true).1;
        let (plain, next) = (fragment(2, false).1, fragment(3, false).1);
        fs::write(&file, &plain).unwrap();
        fs::write(&part, [&encrypted[..], &plain, &next].concat()).unwrap();
        let whole = (encrypted.len() + plain.len()) as u64;

        // The first fragment is a byte shorter than its file.
        assert!(ends_inside(&part, whole - 5, &file, 6).unwrap());
        assert!(!ends_inside(&part, whole, &file, 1).unwrap());
    }

    /// A source of several streams, or a stream whose playlist leaves out the key in the middle, is
    /// only partly encrypted. The end of the last fragment is not in the `.part` yet.
    #[test]
    fn a_fragment_that_is_not_encrypted_counts_only_once_all_of_it_is_there() {
        // Whether each fragment of the stream is encrypted.
        let streams: [(&str, &[bool]); 3] = [
            ("media.f1.mp4", &[true, true, true]),
            ("media.f2.m4a", &[false, false, false]),
            ("media.f3.mp4", &[true, true, false]),
        ];
        let folder = TempDir::new("fragments");
        let path = |name: &str| folder.0.join(name);
        let appended = |encrypted: &[bool]| {
            let fragments = (1..).zip(encrypted);
            let fragments = fragments.map(|(number, encrypted)| fragment(number, *encrypted).1);
            fragments.collect::<Vec<_>>().concat()
        };
        for (stream, encrypted) in streams {
            for (number, encrypted) in (1..).zip(encrypted) {
                let file = path(&format!("{stream}{FRAGMENT_MARK}{number}"));
                fs::write(file, fragment(number, *encrypted).0).unwrap();
            }
            let part = appended(encrypted);
            let missing = if encrypted[2] { 0 } else { 5 };
            let part = &part[..part.len() - missing];
            fs::write(path(&format!("{stream}.part")), part).unwrap();
        }
        let unrecorded = |stream: &str| path(&format!("{stream}{FRAGMENT_MARK}3")).exists();

        let mut record = FragmentRecord::open(&folder.0, false);
        record.check().unwrap();

        let left = streams.map(|(stream, _)| unrecorded(stream));
        assert_eq!(left, [false, true, true]);

        for (stream, encrypted) in streams {
            fs::write(path(&format!("{stream}.part")), appended(encrypted)).unwrap();
        }
        record.check().unwrap();

        assert_eq!(streams.map(|(stream, _)| unrecorded(stream)), [false; 3]);
        FragmentRecord::open(&folder.0, false)
            .settle(true, true)
            .unwrap();
        for (stream, encrypted) in streams {
            let part = fs::read(path(&format!("{stream}.part"))).unwrap();
            assert!(part == appended(encrypted), "{stream}");
        }
    }

    #[test]
    fn a_fragment_the_source_lost_is_remembered_where_the_tool_may_leave_it_out() {
        let files = sizes(&[(1, 1_001), (3, 2_003), (4, 777)]);

        let reached = appended_until(&Appended::default(), &files, 3_781, true).unwrap();

        assert_eq!((reached.index, reached.bytes), (4, 3_781));
        assert_eq!(reached.skipped, [2]);
    }

    #[test]
    fn the_fragments_a_finished_stream_lacks_are_known_after_it_got_its_name() {
        let folder = folder(&[FIRST, THIRD], &[(1, FIRST), (3, THIRD)]);
        let mut record = FragmentRecord::open(&folder.0, true);
        record.check().unwrap();
        let named = |number: u64| folder.0.join(format!("media.mp4{FRAGMENT_MARK}{number}"));
        fs::write(named(6), SECOND).unwrap();
        fs::rename(folder.0.join("media.mp4.part"), folder.0.join("media.mp4")).unwrap();

        record.check().unwrap();

        assert_eq!(record.skipped().collect::<BTreeSet<_>>(), [2, 4, 5].into());
        assert_eq!(names(&folder), ["media.mp4"]);
    }

    /// A work folder of one stream whose `.part` is made of `fragments` and is followed by the
    /// files of the fragments `kept`.
    fn folder(fragments: &[&[u8]], kept: &[(u64, &[u8])]) -> TempDir {
        let folder = TempDir::new("fragments");
        fs::write(folder.0.join("media.mp4.part"), fragments.concat()).unwrap();
        for (number, bytes) in kept {
            let name = format!("media.mp4{FRAGMENT_MARK}{number}");
            fs::write(folder.0.join(name), bytes).unwrap();
        }
        folder
    }

    fn names(folder: &TempDir) -> Vec<String> {
        let mut names = fs::read_dir(&folder.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != RECORD_FILE)
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    fn index(folder: &TempDir) -> u64 {
        let state = fs::read(folder.0.join("media.mp4.ytdl")).unwrap();
        let state: Value = serde_json::from_slice(&state).unwrap();
        state["downloader"]["current_fragment"]["index"]
            .as_u64()
            .unwrap()
    }

    const FIRST: &[u8] = b"the first fragment";
    const SECOND: &[u8] = b"the second one is longer";
    const THIRD: &[u8] = b"third";

    #[test]
    fn a_crash_after_a_look_at_the_fragments_leaves_the_point_of_that_look() {
        let folder = folder(&[FIRST, SECOND], &[(1, FIRST), (2, SECOND), (3, THIRD)]);
        FragmentRecord::open(&folder.0, false).check().unwrap();
        assert_eq!(names(&folder), ["media.mp4.part", "media.mp4.part-Frag3"]);
        // The tool goes on alone: it appends the third fragment, starts on the fourth, and dies
        // while it rewrites its index.
        let part = folder.0.join("media.mp4.part");
        fs::write(&part, [FIRST, SECOND, THIRD, b"half of the fou"].concat()).unwrap();
        fs::write(folder.0.join("media.mp4.ytdl"), b"").unwrap();

        let discarded = FragmentRecord::open(&folder.0, false).settle(true, true);

        assert_eq!(discarded.unwrap(), (0, 0));
        assert_eq!(fs::read(&part).unwrap(), [FIRST, SECOND].concat());
        assert_eq!(index(&folder), 2);
        assert_eq!(names(&folder), ["media.mp4.part", "media.mp4.ytdl"]);
    }

    #[test]
    fn a_stream_nothing_is_recorded_of_starts_over_and_a_finished_one_stays() {
        // What a version that kept no fragment files left at a stop.
        let folder = folder(&[FIRST, SECOND], &[]);
        fs::write(folder.0.join("media.f140.m4a"), b"the finished audio").unwrap();
        fs::write(
            folder.0.join("media.mp4.ytdl"),
            r#"{"downloader": {"current_fragment": {"index": 2}}}"#,
        )
        .unwrap();

        FragmentRecord::open(&folder.0, false)
            .settle(true, true)
            .unwrap();

        assert_eq!(names(&folder), ["media.f140.m4a"]);
    }

    #[test]
    fn a_partial_file_without_fragments_starts_over_among_streams_in_fragments() {
        // The sound of the video came in one piece and was not finished.
        let folder = folder(&[FIRST, SECOND], &[]);

        let discarded = FragmentRecord::open(&folder.0, false).settle(true, true);

        assert_eq!(discarded.unwrap().0, 1);
        assert_eq!(names(&folder), Vec::<String>::new());
    }

    /// The first entry of a playlist comes in fragments, and the second in one piece.
    #[test]
    fn an_entry_in_one_piece_goes_on_beside_one_in_fragments_that_starts_over() {
        let folder = TempDir::new("fragments");
        for name in [
            "001 - Stream.f1.mp4.part",
            "001 - Stream.f1.mp4.ytdl",
            "001 - Stream.f2.m4a.part",
            "002 - Clip.mp4.part",
        ] {
            fs::write(folder.0.join(name), FIRST).unwrap();
        }
        let mut record = FragmentRecord::open(&folder.0, false);
        record.in_one_piece = BTreeSet::from(["002".to_owned()]);

        let discarded = record.settle(false, true);

        assert_eq!(discarded.unwrap().0, 3);
        assert_eq!(names(&folder), ["002 - Clip.mp4.part"]);
    }

    #[test]
    fn a_file_of_a_playlist_that_can_be_a_recording_is_kept_among_the_finished_ones() {
        let folder = TempDir::new("fragments");
        for (name, content) in [
            ("001 - Clip.mp4.part", "fragments"),
            ("001 - Clip.mp4.ytdl", "the index of the tool"),
            ("002 - Channel.mp4.part", "recorded"),
        ] {
            fs::write(folder.0.join(name), content).unwrap();
        }

        keep_unexplained_parts(&folder.0).unwrap();
        FragmentRecord::open(&folder.0, false)
            .settle(false, true)
            .unwrap();

        let kept = kept_parts(&folder.0);
        assert_eq!(kept, ["002 - Channel (unfinished).mp4"]);
        let kept = folder.0.join(READY_DIR).join(&kept[0]);
        assert_eq!(fs::read_to_string(kept).unwrap(), "recorded");
    }

    #[test]
    fn a_recorded_point_is_of_no_use_to_a_run_that_may_number_the_fragments_anew() {
        let folder = folder(&[FIRST], &[(1, FIRST)]);
        FragmentRecord::open(&folder.0, false).check().unwrap();

        let discarded = FragmentRecord::open(&folder.0, false).settle(false, false);

        assert_eq!(discarded.unwrap(), (1, FIRST.len() as u64));
        assert_eq!(names(&folder), Vec::<String>::new());
    }

    #[test]
    fn a_file_shorter_than_its_recorded_point_starts_over() {
        let folder = folder(&[FIRST, SECOND], &[(1, FIRST), (2, SECOND)]);
        FragmentRecord::open(&folder.0, false).check().unwrap();
        fs::write(folder.0.join("media.mp4.part"), FIRST).unwrap();

        FragmentRecord::open(&folder.0, false)
            .settle(true, true)
            .unwrap();

        assert_eq!(names(&folder), Vec::<String>::new());
    }

    #[test]
    fn a_download_that_is_not_in_fragments_keeps_its_partial_file() {
        let folder = folder(&[FIRST], &[]);

        let discarded = FragmentRecord::open(&folder.0, false).settle(true, false);

        assert_eq!(discarded.unwrap(), (0, 0));
        assert_eq!(names(&folder), ["media.mp4.part"]);
    }

    #[test]
    fn a_stream_that_was_renamed_counts_as_finished_only_after_a_look_at_it() {
        for looked in [true, false] {
            let folder = folder(&[FIRST], &[(1, FIRST)]);
            let mut record = FragmentRecord::open(&folder.0, false);
            record.check().unwrap();
            fs::rename(folder.0.join("media.mp4.part"), folder.0.join("media.mp4")).unwrap();
            if looked {
                record.check().unwrap();
            }

            FragmentRecord::open(&folder.0, false)
                .settle(true, true)
                .unwrap();

            assert_eq!(folder.0.join("media.mp4").exists(), looked);
        }
    }

    #[test]
    fn implied_vectors_and_offsets_are_written_out_and_given_ones_stay() {
        let given = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:9\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n\
                     #EXTINF:2,\n0.ts\n#EXTINF:2,\n1.ts\n\
                     #EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=0x7\n#EXTINF:2,\n2.ts\n\
                     #EXT-X-KEY:METHOD=NONE\n#EXT-X-BYTERANGE:100@40\n#EXTINF:2,\n3.ts\n\
                     #EXT-X-BYTERANGE:60\n#EXTINF:2,\n3.ts\n#EXT-X-ENDLIST\n";

        let explicit = with_explicit_positions(given);

        let vector = |number: u64| {
            let segment = number - 9;
            format!("#EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=0x{number:032x}\n{segment}.ts\n")
        };
        assert!(explicit.contains(&vector(9)), "{explicit}");
        assert!(explicit.contains(&vector(10)), "{explicit}");
        assert!(
            explicit.contains("IV=0x7\n#EXTINF:2,\n2.ts\n"),
            "{explicit}"
        );
        assert!(explicit.contains("#EXT-X-BYTERANGE:100@40\n"), "{explicit}");
        assert!(explicit.contains("#EXT-X-BYTERANGE:60@140\n"), "{explicit}");

        let plain = "#EXTM3U\n#EXTINF:2,\nhttps://cdn.example/0.ts\n#EXT-X-ENDLIST\n";
        assert_eq!(with_explicit_positions(plain), plain);
    }
}
