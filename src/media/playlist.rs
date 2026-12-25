//! Playlists: their entries, what is asked of each of them, and the ones a download leaves out.

use super::*;
use std::collections::BTreeMap;

/// What the analysis says of each entry, by the number the names of its files start with; `None`
/// where it says nothing.
pub(super) type Entries = BTreeMap<String, Option<MediaInfo>>;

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
