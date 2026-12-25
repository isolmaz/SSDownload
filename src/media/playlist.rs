//! Playlists: their entries, what is asked of each of them, and the ones a download leaves out.

use super::*;
use std::collections::BTreeMap;

/// What the analysis says of each entry, by the number the names of its files start with; `None`
/// where it says nothing.
pub(super) type Entries = BTreeMap<String, Option<MediaInfo>>;

/// What identifies the entry behind a number.
pub(super) type EntryIds = BTreeMap<String, String>;

/// Which entry each number in the names of the work folder stands for.
const NUMBERS_FILE: &str = ".entries";
/// A file that is getting another number:
/// `.moving-<generation>-<its number so far>-<its name from then on>`.
const MOVING_PREFIX: &str = ".moving-";

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Numbers {
    /// Counts how often files have been given other numbers.
    generation: u64,
    ids: EntryIds,
}

impl Numbers {
    fn read(workspace: &Path) -> Self {
        let record = fs::read(workspace.join(NUMBERS_FILE)).ok();
        record
            .and_then(|record| serde_json::from_slice(&record).ok())
            .unwrap_or_default()
    }
}

/// The entries that the numbers in the work folder stand for.
pub(super) fn recorded_ids(workspace: &Path) -> EntryIds {
    Numbers::read(workspace).ids
}

/// What identifies every entry. Nothing does where an entry is a playlist itself: the tool numbers
/// the items in it from one again, so that a number can stand for several of them.
pub(super) fn entry_ids(inspection: &Value) -> EntryIds {
    if playlist_entries(inspection).any(|(_, entry)| entry["_type"] == "playlist") {
        return EntryIds::new();
    }
    playlist_entries(inspection)
        .filter_map(|(number, entry)| Some((number, source_id(entry)?)))
        .collect()
}

/// What identifies an item of an analysis: its site and its id there.
pub(super) fn source_id(item: &Value) -> Option<String> {
    let id = item["id"].as_str()?;
    let site = item["extractor_key"].as_str().unwrap_or_default();
    Some(format!("{site} {id}"))
}

/// The number of the entry a file of the work folder belongs to, one that is set aside too.
pub(super) fn number_of(name: &str) -> &str {
    entry_of(set_aside_name(name).map_or(name, |(_, _, original)| original))
}

/// The name of a file of the work folder with `number` in place of the number of its entry.
fn with_number(name: &str, number: &str) -> String {
    match set_aside_name(name) {
        Some((run, from_start, original)) => {
            name_set_aside(run, from_start, &with_number(original, number))
        }
        None => format!("{number}{}", &name[entry_of(name).len()..]),
    }
}

/// Gives the files of an entry that has another place in the list by now the number of that place,
/// so that no file is taken for one of another entry with the same title. An entry that is no
/// longer listed gives way to the one that has its number and goes behind the last one.
pub(super) fn follow_entries(workspace: &Path, listed: &Entries, now: &EntryIds) -> Result<()> {
    let record = Numbers::read(workspace);
    finish_moves(workspace)?;
    let numbers = listed.keys().chain(record.ids.keys());
    let numbers = numbers.filter_map(|number| number.parse::<u64>().ok());
    let mut last = numbers.max().unwrap_or(0);
    let mut ids = now.clone();
    let mut moves = EntryIds::new();
    for (number, id) in &record.ids {
        if now.get(number) == Some(id) {
            continue;
        }
        let place = now.iter().find(|(place, entry)| {
            *entry == id
                && record.ids.get(*place) != Some(id)
                && !moves.values().any(|taken| taken == *place)
        });
        let place = match place {
            Some((place, _)) => place.clone(),
            None if now.contains_key(number) => {
                last += 1;
                format!("{last:03}")
            }
            None => number.clone(),
        };
        ids.insert(place.clone(), id.clone());
        if place != *number {
            moves.insert(number.clone(), place);
        }
    }
    if ids == record.ids {
        return Ok(());
    }
    let generation = record.generation + 1;
    if !moves.is_empty() {
        FragmentRecord::forget(workspace)?;
        for name in file_names(workspace)? {
            let number = number_of(&name);
            if let Some(place) = moves.get(number).filter(|_| !name.starts_with('.')) {
                let moved = with_number(&name, place);
                let moving = format!("{MOVING_PREFIX}{generation}-{number}-{moved}");
                fs::rename(workspace.join(&name), workspace.join(moving))?;
            }
        }
    }
    crate::recovery::atomic_write(
        &workspace.join(NUMBERS_FILE),
        &serde_json::to_vec(&Numbers { generation, ids })?,
    )?;
    finish_moves(workspace)
}

/// Ends a change of numbers: forwards where the new numbers are the recorded ones, and backwards
/// where it was cut off before that. No file is in the way of another, because every file that
/// changes its number has been moved out of the way before the first one gets its new name.
pub(super) fn finish_moves(workspace: &Path) -> Result<()> {
    let generation = Numbers::read(workspace).generation;
    for name in file_names(workspace)? {
        let moving = name.strip_prefix(MOVING_PREFIX);
        let Some((begun, moving)) = moving.and_then(|moving| moving.split_once('-')) else {
            continue;
        };
        let Some((number, moved)) = moving.split_once('-') else {
            continue;
        };
        let target = if begun.parse() == Ok(generation) {
            moved.to_owned()
        } else {
            with_number(moved, number)
        };
        fs::rename(workspace.join(&name), workspace.join(target))?;
    }
    Ok(())
}

/// The entries of a playlist, each with the number the names of its files start with. A source that
/// is no playlist is the only entry of its job, and the tool writes `NA` for its number.
pub(super) fn playlist_entries(root: &Value) -> impl Iterator<Item = (String, &Value)> {
    let entries = root["entries"].as_array();
    let single = entries.is_none().then(|| ("NA".to_owned(), root));
    let numbered = entries.into_iter().flatten().enumerate();
    numbered
        .map(|(position, entry)| {
            let number = root["requested_entries"][position]
                .as_u64()
                .or_else(|| entry["playlist_index"].as_u64())
                .unwrap_or(position as u64 + 1);
            (format!("{number:03}"), entry)
        })
        .chain(single)
}

/// The entries `numbers` as the tool takes them: `1-3,5`.
pub(super) fn item_list<'a>(numbers: impl Iterator<Item = &'a String>) -> String {
    let mut ranges = Vec::<(u64, u64)>::new();
    for number in numbers.filter_map(|number| number.parse::<u64>().ok()) {
        match ranges.last_mut() {
            Some((_, last)) if *last + 1 == number => *last = number,
            _ => ranges.push((number, number)),
        }
    }
    let ranges = ranges.iter().map(|(first, last)| match first == last {
        true => first.to_string(),
        false => format!("{first}-{last}"),
    });
    ranges.collect::<Vec<_>>().join(",")
}

pub(super) fn entry_infos(inspection: &Value) -> Entries {
    playlist_entries(inspection)
        .map(|(number, entry)| (number, media_info_from_json(entry).ok()))
        .collect()
}

/// The request as it applies to one entry, which need not offer all that the list as a whole does,
/// and whether the entry offers every chosen subtitle.
pub(super) fn entry_request(request: &AddRequest, entry: &MediaInfo) -> (AddRequest, bool) {
    let offers = |language: &str, automatic: Option<bool>| {
        entry.subtitle_tracks.iter().any(|track| {
            track.language == language && automatic.is_none_or(|wanted| track.automatic == wanted)
        })
    };
    let mode = match request.subtitle_mode.as_deref() {
        Some("manual") => Some(false),
        Some("automatic") => Some(true),
        _ => None,
    };
    let chosen = request.subtitle_tracks.len() + request.subtitle_languages.len();
    let mut asked = request.clone();
    asked
        .subtitle_tracks
        .retain(|track| offers(&track.language, Some(track.automatic)));
    asked.subtitle_languages.retain(|language| {
        language == "all" || language.contains(['*', '.']) || offers(language, mode)
    });
    if explicitly_silent(entry) {
        asked.expected_audio = None;
    }
    let complete = asked.subtitle_tracks.len() + asked.subtitle_languages.len() == chosen;
    (asked, complete)
}

/// The errors the tool reported, one for each entry it gave up.
pub(super) fn tool_errors(stderr: &str, redactions: &[String]) -> Vec<String> {
    const SHOWN: usize = 160;
    stderr
        .lines()
        .filter(|line| line.starts_with("ERROR: "))
        .map(|line| {
            let line = useful_error(line, redactions);
            let line = line.trim_start_matches("ERROR: ");
            match line.char_indices().nth(SHOWN) {
                Some((end, _)) => format!("{}…", &line[..end]),
                None => line.to_owned(),
            }
        })
        .collect()
}

/// Whether the tool gave an entry up because the connection failed, which a later run can make
/// good. A source that refuses an entry (404, 403 and the like) will refuse it again.
pub(super) fn connection_failed(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    let refused = lower.split("http error ").skip(1).any(|status| {
        status.starts_with('4') && !status.starts_with("408") && !status.starts_with("429")
    });
    !refused && (network_media_failure(error) || lower.contains("connection"))
}

/// Whether the analysis failed because the address leads nowhere any more. Every other refusal can
/// pass: a login, a limit of the site or a tool that has to be updated.
pub(super) fn source_is_gone(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_ascii_lowercase();
    ["http error 404", "http error 410"]
        .iter()
        .any(|answer| text.contains(answer))
}

/// The entries `numbers` as the user counts them, with the reasons where there is one for each.
pub(super) fn name_entries<'a>(
    numbers: impl ExactSizeIterator<Item = &'a String>,
    reasons: &[String],
) -> Vec<String> {
    let paired = numbers.len() == reasons.len();
    numbers
        .enumerate()
        .map(|(index, number)| {
            let number = number.trim_start_matches('0');
            if paired {
                format!("{number} ({})", reasons[index])
            } else {
                number.to_owned()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn files_keep_to_their_entry_through_every_change_of_the_list() {
        let folder = crate::test_http::TempDir::new("numbers");
        let follow = |ids: &[&str]| {
            let entries = ids.iter().map(|id| match *id {
                "" => Value::Null,
                id => json!({"id": id, "title": "Clip"}),
            });
            let list = json!({"entries": entries.collect::<Vec<_>>()});
            follow_entries(&folder.0, &entry_infos(&list), &entry_ids(&list)).unwrap();
            let names = file_names(&folder.0).unwrap().into_iter();
            names
                .filter(|name| !name.starts_with('.'))
                .map(|name| fs::read_to_string(folder.0.join(&name)).unwrap() + " " + &name)
                .collect::<Vec<_>>()
        };
        follow(&["a", "b", "c"]);
        for (name, entry) in [
            ("001 - Clip.mp4", "a"),
            ("002 - Clip.mp4.part", "b"),
            ("recording-001-now-003 - Clip.mp4.part", "c"),
        ] {
            fs::write(folder.0.join(name), entry).unwrap();
        }
        assert_eq!(
            follow(&["c", "a", "b"]),
            [
                "a 002 - Clip.mp4",
                "b 003 - Clip.mp4.part",
                "c recording-001-now-001 - Clip.mp4.part",
            ]
        );
        // One entry cannot be analysed now, and one is no longer listed.
        assert_eq!(
            follow(&["", "new", "b"]),
            [
                "b 003 - Clip.mp4.part",
                "a 004 - Clip.mp4",
                "c recording-001-now-001 - Clip.mp4.part",
            ]
        );
    }

    #[test]
    fn a_change_of_numbers_that_was_cut_off_is_ended_or_taken_back() {
        for (recorded, name) in [(1, "002 - Clip.mp4"), (0, "001 - Clip.mp4")] {
            let folder = crate::test_http::TempDir::new("numbers");
            let record = Numbers {
                generation: recorded,
                ids: EntryIds::new(),
            };
            let record = serde_json::to_vec(&record).unwrap();
            fs::write(folder.0.join(NUMBERS_FILE), record).unwrap();
            fs::write(folder.0.join(".moving-1-001-002 - Clip.mp4"), "a").unwrap();

            follow_entries(&folder.0, &Entries::new(), &EntryIds::new()).unwrap();

            assert_eq!(file_names(&folder.0).unwrap(), [NUMBERS_FILE, name]);
        }
    }

    #[test]
    fn an_entry_has_the_number_the_tool_gives_its_files() {
        let numbers = |playlist: Value| {
            let entries = playlist_entries(&playlist).map(|(number, _)| number);
            entries.collect::<Vec<_>>()
        };
        // Entries 5 to 7 were asked for, and the first of them is not available.
        assert_eq!(
            numbers(json!({
                "requested_entries": [5, 6, 7],
                "entries": [null, {"playlist_index": 6}, {"playlist_index": 7}]
            })),
            ["005", "006", "007"]
        );
        assert_eq!(
            numbers(json!({"entries": [{"id": "a"}, null]})),
            ["001", "002"]
        );
        assert_eq!(numbers(json!({"id": "a film"})), ["NA"]);

        let left = ["001", "002", "003", "005", "1000", "NA"].map(String::from);
        assert_eq!(item_list(left.iter()), "1-3,5,1000");
    }

    #[test]
    fn an_entry_is_held_only_to_what_it_offers() {
        let track = |language: &str, automatic| SubtitleTrack {
            language: language.into(),
            automatic,
        };
        let request = AddRequest {
            subtitle_tracks: vec![
                SubtitleSelection {
                    language: "tr".into(),
                    automatic: false,
                },
                SubtitleSelection {
                    language: "en".into(),
                    automatic: true,
                },
            ],
            expected_audio: Some(true),
            playlist: true,
            ..AddRequest::default()
        };
        let silent = MediaInfo {
            subtitle_tracks: vec![track("tr", true), track("en", true)],
            formats: vec![MediaFormat {
                id: "v".into(),
                video_codec: Some("avc1".into()),
                audio_codec: Some("none".into()),
                ..MediaFormat::default()
            }],
            ..MediaInfo::default()
        };

        let (asked, complete) = entry_request(&request, &silent);

        let languages = asked.subtitle_tracks.iter().map(|track| &track.language);
        assert_eq!(languages.collect::<Vec<_>>(), ["en"]);
        assert_eq!(asked.expected_audio, None);
        assert!(!complete);

        let full = MediaInfo {
            subtitle_tracks: vec![track("tr", false), track("en", true)],
            ..MediaInfo::default()
        };
        let (asked, complete) = entry_request(&request, &full);
        assert_eq!(asked.subtitle_tracks.len(), 2);
        assert_eq!(asked.expected_audio, Some(true));
        assert!(complete);
    }

    #[test]
    fn a_refused_entry_is_told_from_a_failed_connection() {
        for error in [
            "[site] b: Unable to download webpage: HTTP Error 404: Not Found",
            "[site] b: Private video. Sign in if you've been granted access to this video",
            "unable to download video data: HTTP Error 403: Forbidden",
        ] {
            assert!(!connection_failed(error), "{error}");
        }
        for error in [
            "[site] b: Unable to download webpage: HTTP Error 503: Service Unavailable",
            "[site] b: HTTP Error 429: Too Many Requests",
            "unable to download video data: The read operation timed out",
            "[site] b: ('Connection aborted.', ConnectionResetError(10054))",
        ] {
            assert!(connection_failed(error), "{error}");
        }
    }

    #[test]
    fn a_reason_is_given_only_where_every_entry_has_one() {
        let numbers = ["002".to_owned(), "010".to_owned()];
        let reasons = ["private".to_owned(), "removed".to_owned()];
        assert_eq!(
            name_entries(numbers.iter(), &reasons),
            ["2 (private)", "10 (removed)"]
        );
        assert_eq!(name_entries(numbers.iter(), &reasons[..1]), ["2", "10"]);
    }
}
