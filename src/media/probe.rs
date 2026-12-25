//! Output validation: ffprobe stream, duration, resolution and track checks.

use super::*;

/// How far apart the ends of a video and an audio stream may be when the source gives no
/// fragment timing, and how far an audio track extracted alone from a source with a picture may
/// end before the source's duration. AAC priming (2112 samples) and a last frame padded to 1024 samples move an end by
/// 0.4 s at 8 kHz and 0.07 s at 48 kHz, and a progressive file can end its audio before its
/// picture without any damage. A lost segment of an HLS or DASH stream is usually longer (2 to
/// 10 s), so the bound stays below that.
const STREAM_END_GAP: f64 = 1.5;

pub(super) fn validate_probe(value: &Value, request: &AddRequest, info: &MediaInfo) -> Result<()> {
    let streams = value["streams"].as_array().ok_or_else(|| {
        anyhow!(crate::i18n::ui(
            "Medya doğrulaması: akış bulunamadı",
            "Media verification: no streams found"
        ))
    })?;
    if request.kind != DownloadKind::Audio && request.container.as_deref() == Some("mp4") {
        for stream in streams {
            let compatible = match stream["codec_type"].as_str() {
                Some("video") => stream["codec_name"].as_str().is_some_and(mp4_video_codec),
                Some("audio") => stream["codec_name"].as_str().is_some_and(mp4_audio_codec),
                _ => true,
            };
            if !compatible {
                bail!(crate::i18n::ui("Medya doğrulaması: gerçek codec MP4 uyumluluk koşulunu karşılamıyor; MKV seçin. Yeniden kodlama yapılmadı", "Media verification: the actual codec does not meet the MP4 compatibility requirement; choose MKV. No re-encoding was done"));
            }
        }
    }
    let has = |kind: &str| {
        streams.iter().any(|s| {
            s["codec_type"] == kind && s["codec_name"].as_str().is_some_and(|c| c != "unknown")
        })
    };
    if request.kind != DownloadKind::Audio && !has("video") {
        bail!(crate::i18n::ui(
            "Medya doğrulaması: görüntü akışı eksik",
            "Media verification: the video stream is missing"
        ));
    }
    if request.kind == DownloadKind::Audio && has("video") {
        bail!(crate::i18n::ui(
            "Medya doğrulaması: yalnız ses çıktısında beklenmeyen görüntü akışı var",
            "Media verification: unexpected video stream in an audio-only output"
        ));
    }
    if !has("audio")
        && (request.kind == DownloadKind::Audio
            || request.expected_audio == Some(true)
            || audio_offered(info)
            || info.formats.is_empty())
    {
        bail!(crate::i18n::ui("Medya doğrulaması: seçilen ses akışı eksik; kaynağın gerçekten sessiz olduğu doğrulanamadı. Ana HLS/DASH listesini seçin", "Media verification: the selected audio stream is missing; it could not be confirmed that the source is truly silent. Pick the main HLS/DASH playlist"));
    }
    if request.kind != DownloadKind::Audio {
        if let Some(id) = &request.video_format_id {
            let selected = info
                .formats
                .iter()
                .find(|format| format.id == *id)
                .ok_or_else(|| {
                    anyhow!(crate::i18n::ui(
                        "Medya doğrulaması: seçilen görüntü biçimi metadata içinde yok",
                        "Media verification: the selected video format is not in the metadata"
                    ))
                })?;
            let video = streams
                .iter()
                .find(|stream| stream["codec_type"] == "video")
                .ok_or_else(|| {
                    anyhow!(crate::i18n::ui(
                        "Medya doğrulaması: seçilen görüntü akışı çıktıda yok",
                        "Media verification: the selected video stream is not in the output"
                    ))
                })?;
            if selected
                .height
                .is_some_and(|height| video["height"].as_u64() != Some(height as u64))
            {
                bail!(crate::i18n::ui(
                    "Medya doğrulaması: seçilen görüntü yüksekliği çıktıda eşleşmiyor",
                    "Media verification: the selected video height does not match in the output"
                ));
            }
            if let (Some(expected), Some(actual)) = (
                selected.video_codec.as_deref(),
                video["codec_name"].as_str(),
            ) {
                if !codec_equivalent(expected, actual) {
                    bail!(crate::i18n::ui(
                        "Medya doğrulaması: seçilen görüntü codec'i çıktıda eşleşmiyor",
                        "Media verification: the selected video codec does not match in the output"
                    ));
                }
            }
            if let Some(expected) = selected.fps {
                let actual = rational_value(&video["avg_frame_rate"])
                    .or_else(|| rational_value(&video["r_frame_rate"]));
                // Extractors often round the rate (60 for 60000/1001): the tolerance scales with it.
                let tolerance = (expected * 0.002).max(0.05);
                if actual.is_none_or(|actual| (actual - expected).abs() > tolerance) {
                    bail!(crate::i18n::ui("Medya doğrulaması: seçilen görüntü kare hızı çıktıda eşleşmiyor", "Media verification: the selected video frame rate does not match in the output"));
                }
            }
            if selected
                .dynamic_range
                .as_deref()
                .is_some_and(is_hdr_dynamic_range)
                && !matches!(
                    video["color_transfer"].as_str(),
                    Some("smpte2084" | "arib-std-b67")
                )
            {
                bail!(crate::i18n::ui("Medya doğrulaması: seçilen HDR/dinamik aralık çıktıda doğrulanamadı", "Media verification: the selected HDR/dynamic range could not be verified in the output"));
            }
        }
        if let Some(exact) = request.exact_height {
            if !streams
                .iter()
                .any(|s| s["codec_type"] == "video" && s["height"].as_u64() == Some(exact as u64))
            {
                bail!(crate::i18n::ui(
                    "Medya doğrulaması: seçilen kesin çözünürlük çıktıda yok",
                    "Media verification: the selected exact resolution is not in the output"
                ));
            }
        }
        if let Some(max) = request.max_height {
            let above = streams
                .iter()
                .filter(|s| s["codec_type"] == "video")
                .filter_map(|s| s["height"].as_u64())
                .find(|height| *height > max as u64);
            if let Some(height) = above {
                bail!(
                    "{}",
                    crate::i18n::ui_format!(
                        "Medya doğrulaması: video {height} piksel yüksekliğinde, istenen {max} sınırını aşıyor",
                        "Media verification: the video is {height} pixels high, above the requested limit of {max}",
                        height = height,
                        max = max
                    )
                );
            }
        }
    }
    let audio_streams = streams
        .iter()
        .filter(|stream| stream["codec_type"] == "audio")
        .collect::<Vec<_>>();
    if !request.audio_tracks.is_empty() {
        if audio_streams.len() != request.audio_tracks.len() {
            bail!(crate::i18n::ui(
                "Medya doğrulaması: seçilen ses parçalarının tamamı çıktıda yok",
                "Media verification: not all selected audio tracks are in the output"
            ));
        }
        for (index, (stream, selected)) in
            audio_streams.iter().zip(&request.audio_tracks).enumerate()
        {
            let selected_format = exact_audio_format(info, &selected.id)?;
            if let Some(expected) = selected_format.audio_codec.as_deref() {
                let actual = stream["codec_name"].as_str().ok_or_else(|| {
                    anyhow!(crate::i18n::ui(
                        "Medya doğrulaması: seçilen ses codec'i çıktıda yok",
                        "Media verification: the selected audio codec is not in the output"
                    ))
                })?;
                if !codec_equivalent(expected, actual) {
                    bail!(
                        crate::i18n::ui("Medya doğrulaması: ses parçası sırası/codec'i seçilen akışla eşleşmiyor", "Media verification: the audio track order/codec does not match the selected stream")
                    );
                }
            }
            if let Some(language) = &selected.language {
                let actual = stream["tags"]["language"]
                    .as_str()
                    .filter(|value| !matches!(*value, "und" | "unknown"))
                    .ok_or_else(|| {
                        crate::error_codes::coded(
                            crate::error_codes::MED_016,
                            crate::i18n::ui("Medya doğrulaması: seçilen ses dil etiketi çıktıda yok", "Media verification: the selected audio language tag is not in the output"),
                        )
                    })?;
                if language_key(actual) != language_key(language) {
                    bail!(crate::i18n::ui("Medya doğrulaması: ses parçası sırası/dili seçilen akışla eşleşmiyor", "Media verification: the audio track order/language does not match the selected stream"));
                }
            }
            let is_default = stream["disposition"]["default"].as_i64() == Some(1);
            if is_default != (index == 0) {
                bail!(crate::i18n::ui("Medya doğrulaması: çoklu ses varsayılan akış işareti doğrulanamadı", "Media verification: the default-stream flag of the multiple audio tracks could not be verified"));
            }
        }
    } else if request.audio_format_id.is_some() || request.audio_language.is_some() {
        if audio_streams.len() != 1 {
            bail!(crate::i18n::ui(
                "Medya doğrulaması: seçilen tek ses parçası doğrulanamadı",
                "Media verification: the selected single audio track could not be verified"
            ));
        }
        let audio = audio_streams[0];
        // The exact `--format` pins the track; a converted file does not carry the source
        // track's codec or language tag.
        let converted = audio_conversion(request)?.is_some();
        if let Some(id) = request.audio_format_id.as_ref().filter(|_| !converted) {
            let selected_format = exact_audio_format(info, id)?;
            if let Some(expected) = selected_format.audio_codec.as_deref() {
                let actual = audio["codec_name"].as_str().ok_or_else(|| {
                    anyhow!(crate::i18n::ui(
                        "Medya doğrulaması: seçilen ses codec'i çıktıda yok",
                        "Media verification: the selected audio codec is not in the output"
                    ))
                })?;
                if !codec_equivalent(expected, actual) {
                    bail!(crate::i18n::ui(
                        "Medya doğrulaması: seçilen ses codec'i çıktıda eşleşmiyor",
                        "Media verification: the selected audio codec does not match in the output"
                    ));
                }
            }
        }
        if let Some(language) = request.audio_language.as_ref().filter(|_| !converted) {
            let actual = audio["tags"]["language"]
                .as_str()
                .filter(|value| !matches!(*value, "und" | "unknown"))
                .ok_or_else(|| {
                    crate::error_codes::coded(
                        crate::error_codes::MED_016,
                        crate::i18n::ui("Medya doğrulaması: seçilen ses dil etiketi çıktıda yok", "Media verification: the selected audio language tag is not in the output"),
                    )
                })?;
            if language_key(actual) != language_key(language) {
                bail!(crate::i18n::ui(
                    "Medya doğrulaması: ses dili seçilen dille eşleşmiyor",
                    "Media verification: the audio language does not match the selected language"
                ));
            }
        }
    }

    let video_spans = streams
        .iter()
        .filter(|stream| stream["codec_type"] == "video")
        .filter_map(stream_time_span)
        .collect::<Vec<_>>();
    let audio_spans = streams
        .iter()
        .filter(|stream| stream["codec_type"] == "audio")
        .filter_map(stream_time_span)
        .collect::<Vec<_>>();
    // Content first: a missing or duplicated fragment shifts a stream's timeline, and that is the
    // reason the user has to act on. Metadata findings are reported only for intact streams.
    let start_tolerance = info.duration_tolerance.unwrap_or(0.5).clamp(0.25, 2.0);
    let end_tolerance = start_tolerance;
    let end_gap = info
        .duration_tolerance
        .map_or(STREAM_END_GAP, |_| end_tolerance);
    // Source playlists may declare different lengths for video and audio; each stream is then
    // held to its own playlist instead of to its counterpart.
    let declared =
        !info.declared_video_durations.is_empty() && !info.declared_audio_durations.is_empty();
    if declared {
        for (kind, spans, lengths) in [
            ("video", &video_spans, &info.declared_video_durations),
            ("audio", &audio_spans, &info.declared_audio_durations),
        ] {
            for span in spans.iter() {
                let length = span.1 - span.0;
                // Whole-second segment lengths are rounded and drift from the stream by up to
                // a second every quarter hour (6.006 s segments listed as 6).
                let fits = |declared: &f64| {
                    let drift = if declared.fract() == 0.0 {
                        declared * 0.002
                    } else {
                        0.0
                    };
                    (declared - length).abs() <= end_tolerance + drift
                };
                if !lengths.iter().any(fits) {
                    let declared = lengths
                        .iter()
                        .map(|length| format!("{length:.1}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let stream_name = if kind == "video" {
                        crate::i18n::ui("görüntü", "video")
                    } else {
                        crate::i18n::ui("ses", "audio")
                    };
                    crate::bail_code!(
                        crate::error_codes::TRF_012,
                        "{}",
                        crate::i18n::ui_format!(
                            "Medya doğrulaması: {stream} akışı {length:.1} sn, kaynak listesi {declared} sn bildiriyor (eksik ya da yinelenen parça).",
                            "Media verification: the {stream} stream lasts {length:.1} s, its source playlist declares {declared} s (missing or duplicated fragment).",
                            stream = stream_name,
                            length = length,
                            declared = declared
                        )
                    );
                }
            }
        }
    }
    // Rounding drifts both playlists alike, while a lost segment moves one stream alone: with
    // whole-second lengths, the streams' distances from their own playlists have to agree.
    let rounded = declared
        && info
            .declared_video_durations
            .iter()
            .chain(&info.declared_audio_durations)
            .any(|length| length.fract() == 0.0);
    let residual = |span: (f64, f64), lengths: &[f64]| {
        lengths
            .iter()
            .map(|declared| span.1 - span.0 - declared)
            .min_by(|a, b| a.abs().total_cmp(&b.abs()))
            .unwrap_or(0.0)
    };
    if let Some(video) = video_spans.first().copied() {
        for (index, audio) in audio_spans.iter().enumerate() {
            let drift_differs = rounded
                && (residual(video, &info.declared_video_durations)
                    - residual(*audio, &info.declared_audio_durations))
                .abs()
                    > end_tolerance;
            if (video.0 - audio.0).abs() > start_tolerance
                || (!declared && (video.1 - audio.1).abs() > end_gap)
                || drift_differs
            {
                crate::bail_code!(
                    crate::error_codes::TRF_012,
                    "{}",
                    crate::i18n::ui_format!("Medya doğrulaması: görüntü {0:.1} sn, ses akışı {1}: {2:.1} sn; akış uzunlukları uyuşmuyor (eksik ya da yinelenen parça).", "Media verification: video {0:.1} s, audio stream {1}: {2:.1} s; the stream lengths do not match (missing or duplicated fragment).", video.1 - video.0, index + 1, audio.1 - audio.0)
                );
            }
        }
    }

    let subtitle_streams = streams
        .iter()
        .filter(|stream| stream["codec_type"] == "subtitle")
        .collect::<Vec<_>>();
    if !request.subtitle_tracks.is_empty() {
        if subtitle_streams.len() != request.subtitle_tracks.len() {
            bail!(crate::i18n::ui(
                "Medya doğrulaması: seçilen altyazı akışlarının tamamı çıktıda yok",
                "Media verification: not all selected subtitle streams are in the output"
            ));
        }
        for selected in &request.subtitle_tracks {
            if !subtitle_streams.iter().any(|stream| {
                stream["tags"]["language"]
                    .as_str()
                    .is_some_and(|actual| language_key(actual) == language_key(&selected.language))
            }) {
                bail!(
                    "{}",
                    crate::i18n::ui_format!(
                        "Medya doğrulaması: seçilen altyazı çıktıda yok: {0}",
                        "Media verification: the selected subtitle is not in the output: {0}",
                        selected.language
                    )
                );
            }
        }
    }
    if !request.external_subtitles.is_empty() {
        if subtitle_streams.len() != request.external_subtitles.len() {
            bail!(crate::i18n::ui(
                "Medya doğrulaması: seçilen harici altyazıların tamamı çıktıda yok",
                "Media verification: not all selected external subtitles are in the output"
            ));
        }
        // An MP4 with no default subtitle enables its first one, which reads back as default.
        // The file's own format decides: a request without a container keeps the source's.
        let first_enabled = value["format"]["format_name"]
            .as_str()
            .is_some_and(|name| name.split(',').any(|format| format == "mp4"))
            && !request
                .external_subtitles
                .iter()
                .any(|subtitle| subtitle.is_default);
        for (index, selected) in request.external_subtitles.iter().enumerate() {
            let stream = subtitle_streams[index];
            // Matroska stores no tag for an undetermined language.
            let language_matches = match stream["tags"]["language"].as_str() {
                Some(actual) => language_key(actual) == language_key(&selected.language),
                None => language_key(&selected.language) == language_key("und"),
            };
            if !language_matches {
                bail!(crate::i18n::ui("Medya doğrulaması: harici altyazı dili/sırası seçilen track ile eşleşmiyor", "Media verification: the external subtitle language/order does not match the selected track"));
            }
            let is_default = stream["disposition"]["default"].as_i64() == Some(1);
            if is_default != (selected.is_default || (first_enabled && index == 0)) {
                bail!(crate::i18n::ui(
                    "Medya doğrulaması: harici altyazı varsayılan işareti eşleşmiyor",
                    "Media verification: the external subtitle default flag does not match"
                ));
            }
        }
    }
    // Legacy CLI subtitle patterns keep yt-dlp semantics; the popup sends exact codes.
    for language in request.subtitle_languages.iter().filter(|language| {
        request.subtitle_mode.is_some()
            || !(language.as_str() == "all" || language.contains(['*', '.']))
    }) {
        if !subtitle_streams.iter().any(|s| {
            s["tags"]["language"]
                .as_str()
                .is_some_and(|l| language_key(l) == language_key(language))
        }) {
            bail!(
                "{}",
                crate::i18n::ui_format!(
                    "Medya doğrulaması: seçilen altyazı çıktıda yok: {language}",
                    "Media verification: the selected subtitle is not in the output: {language}",
                    language = language
                )
            );
        }
    }

    let output_span = output_time_span(value);
    if !request.playlist && !info.is_live {
        if let Some(expected) = info
            .duration
            .filter(|duration| duration.is_finite() && *duration > 0.0)
        {
            let actual = output_span
                .map(|(start, end)| end - start)
                .filter(|duration| duration.is_finite() && *duration > 0.0)
                .ok_or_else(|| anyhow!(crate::i18n::ui("Medya doğrulaması: kaynak süresi biliniyor ancak çıktı zaman damgaları okunamadı", "Media verification: the source duration is known but the output timestamps could not be read")))?;
            let tolerance = info.duration_tolerance.unwrap_or(0.5).clamp(0.25, 10.0);
            // Extractors can truncate source duration to whole seconds. That
            // uncertainty extends the upper bound only; it must never excuse
            // missing media below the declared duration. Explicit fragment
            // timing already supplies its own bounded tolerance.
            let quantization = if info.duration_tolerance.is_none() && expected.fract() == 0.0 {
                1.0
            } else {
                0.0
            };
            // The audio of a file whose audio ends before its picture is shorter than the source.
            // A source that lists only audio formats has no picture to end after.
            let audio_only = !info.formats.is_empty()
                && info
                    .formats
                    .iter()
                    .all(|format| stream_absent(format.video_codec.as_deref()));
            let early = if request.kind == DownloadKind::Audio && !audio_only {
                tolerance.max(end_gap)
            } else {
                tolerance
            };
            if actual < expected - early || actual > expected + tolerance + quantization {
                bail!(
                    "{}",
                    crate::i18n::ui_format!("Medya doğrulaması: çıktı süresi kaynakla eşleşmiyor (erken bitiş toleransı {tolerance:.3} sn; geç bitiş {0:.3} sn)", "Media verification: the output duration does not match the source (early-end tolerance {tolerance:.3} s; late end {0:.3} s)", tolerance + quantization, tolerance = early)
                );
            }
        }
    }
    Ok(())
}

/// Start and end of the output: the container's, else those of its audio and video streams.
fn output_time_span(probe: &Value) -> Option<(f64, f64)> {
    format_time_span(&probe["format"]).or_else(|| {
        probe["streams"]
            .as_array()?
            .iter()
            .filter(|stream| matches!(stream["codec_type"].as_str(), Some("video" | "audio")))
            .filter_map(stream_time_span)
            .reduce(|left, right| (left.0.min(right.0), left.1.max(right.1)))
    })
}

/// Whether ffprobe's `format_name` (the demuxer's comma-separated aliases) is the container the
/// extension promises. An extension the app does not write is not judged.
pub(super) fn container_matches_extension(format_name: &str, extension: &str) -> bool {
    let expected: &[&str] = match extension.to_ascii_lowercase().as_str() {
        "mp4" | "m4v" | "m4a" | "mov" | "3gp" => &["mp4"],
        "mkv" | "mka" | "webm" => &["matroska", "webm"],
        "ts" => &["mpegts"],
        "mp3" => &["mp3"],
        "aac" => &["aac"],
        "flac" => &["flac"],
        "wav" => &["wav"],
        "ogg" | "oga" | "opus" => &["ogg"],
        "avi" => &["avi"],
        _ => return true,
    };
    format_name.split(',').any(|name| expected.contains(&name))
}

pub(super) fn validate_container(probe: &Value, path: &Path) -> Result<()> {
    let (Some(format_name), Some(extension)) = (
        probe["format"]["format_name"].as_str(),
        path.extension().and_then(|extension| extension.to_str()),
    ) else {
        return Ok(());
    };
    if !container_matches_extension(format_name, extension) {
        bail!(
            "{}",
            crate::i18n::ui_format!(
                "Medya doğrulaması: dosyanın içeriği ({0}) .{1} uzantısıyla eşleşmiyor",
                "Media verification: the file's content ({0}) does not match its .{1} extension",
                format_name,
                extension
            )
        );
    }
    Ok(())
}

pub(super) fn rational_value(value: &Value) -> Option<f64> {
    if let Some(number) = value.as_f64() {
        return number.is_finite().then_some(number);
    }
    let text = value.as_str()?;
    if let Some((numerator, denominator)) = text.split_once('/') {
        let numerator = numerator.parse::<f64>().ok()?;
        let denominator = denominator.parse::<f64>().ok()?;
        return (denominator != 0.0).then_some(numerator / denominator);
    }
    text.parse::<f64>().ok().filter(|number| number.is_finite())
}

pub(super) fn codec_equivalent(expected: &str, actual: &str) -> bool {
    fn family(value: &str) -> String {
        let value = value
            .split('.')
            .next()
            .unwrap_or(value)
            .to_ascii_lowercase();
        let family = match value.as_str() {
            "avc1" | "avc" | "h264" => "h264",
            "hev1" | "hvc1" | "dvh1" | "dvhe" | "hevc" | "h265" => "hevc",
            "av01" | "av1" => "av1",
            "vp09" | "vp9" => "vp9",
            "mp4v" | "mpeg4" => "mpeg4",
            "mp4a" | "aac" => "aac",
            "ac3" | "ac-3" => "ac3",
            "eac3" | "ec-3" => "eac3",
            _ => return value,
        };
        family.to_owned()
    }
    let expected_family = family(expected);
    !expected_family.is_empty() && expected_family == family(actual)
}

pub(super) fn numeric_seconds(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite())
}

pub(super) fn time_base_seconds(value: &Value) -> Option<f64> {
    let (numerator, denominator) = value.as_str()?.split_once('/')?;
    let numerator = numerator.parse::<f64>().ok()?;
    let denominator = denominator.parse::<f64>().ok()?;
    (denominator != 0.0).then_some(numerator / denominator)
}

/// Start and end of a stream. A Matroska stream without a duration of its own has the tag
/// `DURATION`, which FFmpeg writes as the end time of the stream, not its length.
pub(super) fn stream_time_span(stream: &Value) -> Option<(f64, f64)> {
    let time_base = time_base_seconds(&stream["time_base"]);
    let start = numeric_seconds(&stream["start_time"])
        .or_else(|| Some(numeric_seconds(&stream["start_pts"])? * time_base?))
        .unwrap_or(0.0);
    let duration = numeric_seconds(&stream["duration"])
        .or_else(|| Some(numeric_seconds(&stream["duration_ts"])? * time_base?));
    match duration {
        Some(duration) => (duration > 0.0).then_some((start, start + duration)),
        None => {
            let end = parse_clock_timestamp(stream["tags"]["DURATION"].as_str()?)?;
            (end > start).then_some((start, end))
        }
    }
}

pub(super) fn format_time_span(format: &Value) -> Option<(f64, f64)> {
    let start = numeric_seconds(&format["start_time"]).unwrap_or(0.0);
    let duration = numeric_seconds(&format["duration"])?;
    (duration > 0.0).then_some((start, start + duration))
}

pub(super) fn parse_clock_timestamp(value: &str) -> Option<f64> {
    let mut fields = value.trim().split(':').collect::<Vec<_>>();
    let seconds = fields.pop()?.replace(',', ".").parse::<f64>().ok()?;
    let minutes = fields.pop().unwrap_or("0").parse::<f64>().ok()?;
    let hours = fields.pop().unwrap_or("0").parse::<f64>().ok()?;
    (fields.is_empty() && seconds.is_finite() && minutes >= 0.0 && hours >= 0.0)
        .then_some(hours * 3600.0 + minutes * 60.0 + seconds)
}

/// Whether FFmpeg reported a problem reading or decoding the file. The null muxer's own
/// complaints about the decoded frames' timestamps are left out: an encoder that writes its
/// last frame twice with one timestamp leaves a file that decodes and plays in full.
fn decode_errors(stderr: &str) -> bool {
    let mut muxer_line = false;
    stderr
        .lines()
        .filter(|line| !line.trim().is_empty())
        .any(|line| {
            muxer_line = line.starts_with("[null @ ")
                || (muxer_line && line.trim_start().starts_with("Last message repeated"));
            !muxer_line
        })
}

/// A download whose last segment ends inside a frame plays, but that frame cannot be decoded.
/// Where the source confirms a stream, decoding stops this long before the end of the stream
/// (see `source_lengths`).
const END_MARGIN: f64 = 0.5;

/// A stream with less than this left to decode in a run is not decoded in it.
const MIN_DECODE: f64 = 0.1;

/// The lengths the source gives for the video and for the audio streams of the output.
#[derive(Debug, Default, PartialEq)]
pub(super) struct SourceLengths {
    pub(super) video: Vec<f64>,
    pub(super) audio: Vec<f64>,
}

/// The lengths with which the source can confirm that a stream is complete.
///
/// A download that is cut short ends with a frame that cannot be decoded, just like a source whose
/// last segment ends inside a frame, and the cut is always in the last moments of the stream. The
/// decoder cannot tell the two apart, so the end of a stream is left out only where a length the
/// source gives for that stream confirms it (see `decoded_streams`): the lengths the source's
/// playlists declare for that kind of stream or, where it declares none, the source's duration. A
/// playlist job and a live recording have none.
pub(super) fn source_lengths(request: &AddRequest, info: &MediaInfo) -> SourceLengths {
    if request.playlist || info.is_live {
        return SourceLengths::default();
    }
    let of_kind = |declared: &[f64]| -> Vec<f64> {
        let lengths = if declared.is_empty() {
            info.duration.into_iter().collect()
        } else {
            declared.to_vec()
        };
        lengths
            .into_iter()
            .filter(|seconds: &f64| seconds.is_finite() && *seconds > 0.0)
            .collect()
    };
    SourceLengths {
        video: of_kind(&info.declared_video_durations),
        audio: of_kind(&info.declared_audio_durations),
    }
}

/// An audio or video stream of the output.
pub(super) struct DecodedStream {
    pub(super) index: u64,
    /// Where decoding of the stream stops, counted from the start of the container, which is where
    /// FFmpeg starts the timeline of the decode: `END_MARGIN` before the end of the stream where
    /// the source confirms the stream, and else at its end (`None`).
    pub(super) stop: Option<f64>,
}

/// The streams to decode. A stream is confirmed when its end, counted from the earliest audio or
/// video start, is more than twice the margin and at most `END_MARGIN` before the length the
/// source gives for it, and that length has a fractional part: an extractor or an old playlist may
/// have cut a length in whole seconds by up to a second, and the margin could then hide more than
/// `END_MARGIN`. A kind can list the lengths of several playlists, one of which may belong to
/// another stream (a playlist whose codecs are unknown counts for both kinds), so the stream is
/// held to the longest: a stream cut short is not confirmed by the shorter length it happens to
/// end at. A stream that ends earlier, such as the audio of a file whose video is complete, may be
/// cut short and is decoded to its end.
pub(super) fn decoded_streams(probe: &Value, lengths: &SourceLengths) -> Vec<DecodedStream> {
    let streams = probe["streams"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|stream| {
            let given = match stream["codec_type"].as_str()? {
                "video" => &lengths.video,
                "audio" => &lengths.audio,
                _ => return None,
            };
            Some((stream["index"].as_u64()?, stream_time_span(stream), given))
        })
        .collect::<Vec<_>>();
    let first = streams
        .iter()
        .filter_map(|(_, span, _)| span.map(|(start, _)| start))
        .reduce(f64::min)
        .unwrap_or(0.0);
    // A subtitle or data stream can start before the first audio or video stream.
    let origin =
        numeric_seconds(&probe["format"]["start_time"]).map_or(first, |start| start.min(first));
    streams
        .into_iter()
        .map(|(index, span, given)| {
            let stop = span.and_then(|(_, end)| {
                let own = end - first;
                let length = given.iter().copied().max_by(f64::total_cmp)?;
                (length.fract() != 0.0 && own > 2.0 * END_MARGIN && own >= length - END_MARGIN)
                    .then_some(end - origin - END_MARGIN)
            });
            DecodedStream { index, stop }
        })
        .collect()
}

/// The mapping and output arguments of an FFmpeg decode run over `window` seconds (`None`: to the
/// end) from `from` on the container's timeline. Streams that are decoded to their end go to one
/// output. Otherwise every stream has an output of its own, which stops at the stream's `stop`.
/// Empty when no stream has enough left to decode.
pub(super) fn decode_outputs(
    streams: &[DecodedStream],
    from: f64,
    window: Option<f64>,
) -> Vec<String> {
    let limit = |length: Option<f64>| -> Vec<String> {
        length
            .map(|seconds| vec!["-t".to_string(), format!("{seconds:.3}")])
            .unwrap_or_default()
    };
    if streams.iter().all(|stream| stream.stop.is_none()) {
        let mut args = limit(window);
        args.extend(["-map", "0:v?", "-map", "0:a?", "-f", "null", "-"].map(String::from));
        return args;
    }
    let mut args = Vec::new();
    for stream in streams {
        let to_stop = stream.stop.map(|stop| stop - from);
        let length = match (to_stop, window) {
            (Some(to_stop), Some(window)) => Some(to_stop.min(window)),
            (to_stop, window) => to_stop.or(window),
        };
        if length.is_some_and(|seconds| seconds < MIN_DECODE) {
            continue;
        }
        args.extend(limit(length));
        args.extend(["-map".to_string(), format!("0:{}", stream.index)]);
        args.extend(["-f", "null", "-"].map(String::from));
    }
    args
}

pub(super) fn probe_args(path: &Path) -> Vec<String> {
    vec![
        "-v".into(),
        "error".into(),
        "-protocol_whitelist".into(),
        "file,pipe".into(),
        "-show_streams".into(),
        "-show_format".into(),
        "-of".into(),
        "json".into(),
        path.to_string_lossy().into_owned(),
    ]
}

pub(super) fn verify_media_output(
    path: &Path,
    request: &AddRequest,
    info: &MediaInfo,
    tools: &tools::VerifiedTools,
    control: &TransferControl,
) -> Result<()> {
    let result = run_capture(
        &tools.ffprobe,
        &probe_args(path),
        b"",
        Duration::from_secs(60),
        control,
    )?;
    if !result.status.success() {
        bail!(crate::i18n::ui(
            "Medya doğrulaması: çıktı okunamadı",
            "Media verification: the output could not be read"
        ));
    }
    let probe: Value = serde_json::from_slice(&result.stdout)?;
    validate_probe(&probe, request, info)?;
    validate_container(&probe, path)?;

    let span = output_time_span(&probe);
    let duration = span.map(|(start, end)| end - start);
    let streams = decoded_streams(&probe, &source_lengths(request, info));
    if request.full_verification {
        let mut args: Vec<String> = [
            "-v",
            "error",
            "-xerror",
            "-nostdin",
            "-protocol_whitelist",
            "file,pipe",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        args.extend(["-i".into(), path.to_string_lossy().into_owned()]);
        args.extend(decode_outputs(&streams, 0.0, None));
        let decoded = run_capture(
            &tools.ffmpeg,
            &args,
            b"",
            Duration::from_secs(24 * 60 * 60),
            control,
        )?;
        if !decoded.status.success() || decode_errors(&decoded.stderr) {
            bail!(crate::i18n::ui(
                "Tam medya doğrulaması: ses/görüntü baştan sona çözülemedi",
                "Full media verification: the audio/video could not be decoded from start to end"
            ));
        }
        return Ok(());
    }

    // Start, two bounded middle positions and end are decoded. This deliberately
    // reports bounded sampling rather than claiming a full-file integrity pass.
    let mut samples = vec![None];
    if let Some(duration) = duration.filter(|seconds| *seconds > 6.0) {
        samples.push(Some(duration / 3.0));
        samples.push(Some(duration * 2.0 / 3.0));
    }
    if duration.is_none_or(|seconds| seconds > 2.0) {
        samples.push(Some(-2.0));
    }
    for offset in samples {
        let from = match offset {
            Some(seconds) if seconds < 0.0 => duration.map_or(0.0, |duration| duration + seconds),
            Some(seconds) => seconds,
            None => 0.0,
        };
        let outputs = decode_outputs(&streams, from, Some(2.0));
        if outputs.is_empty() {
            continue;
        }
        let mut args: Vec<String> = ["-v", "error", "-xerror", "-nostdin"]
            .into_iter()
            .map(str::to_string)
            .collect();
        if let Some(seconds) = offset {
            if seconds < 0.0 {
                args.extend(["-sseof".into(), seconds.to_string()]);
            } else {
                args.extend(["-ss".into(), format!("{seconds:.3}")]);
            }
        }
        args.extend([
            "-protocol_whitelist".into(),
            "file,pipe".into(),
            "-i".into(),
            path.to_string_lossy().into_owned(),
        ]);
        args.extend(outputs);
        let decoded = run_capture(&tools.ffmpeg, &args, b"", Duration::from_secs(60), control)?;
        if !decoded.status.success() || decode_errors(&decoded.stderr) {
            bail!(crate::i18n::ui(
                "Medya doğrulaması: örneklenen başlangıç/orta/bitiş bölümü çözülemedi",
                "Media verification: the sampled start/middle/end section could not be decoded"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_selected_codec_without_an_alias_matches_the_same_codec_in_the_output() {
        let info = media_info_from_json(&json!({"duration": 10, "formats": [
            {"format_id": "v", "height": 360, "vcodec": "vp8", "acodec": "none"},
            {"format_id": "a", "vcodec": "none", "acodec": "mp2"}
        ]}))
        .unwrap();
        let request = AddRequest {
            kind: DownloadKind::Video,
            video_format_id: Some("v".into()),
            audio_format_id: Some("a".into()),
            ..AddRequest::default()
        };
        let probe = |video: &str, audio: &str| {
            json!({"streams": [
                {"codec_type": "video", "codec_name": video, "height": 360},
                {"codec_type": "audio", "codec_name": audio}
            ], "format": {"duration": "10"}})
        };
        validate_probe(&probe("vp8", "mp2"), &request, &info).unwrap();
        assert!(validate_probe(&probe("vp9", "mp2"), &request, &info).is_err());
        assert!(validate_probe(&probe("vp8", "mp3"), &request, &info).is_err());
    }

    #[test]
    fn a_codec_string_of_a_playlist_matches_the_name_ffprobe_gives_that_codec() {
        for (listed, found) in [
            ("avc3.64001f", "h264"),
            ("avc1.64001f", "h264"),
            ("vp08.00.41.08", "vp8"),
            ("mp4a.40.34", "mp3"),
            ("mp4a.6B", "mp3"),
            ("mp4a.69", "mp3"),
            ("mp4a.40.2", "aac"),
            ("mp4a.a5", "ac3"),
            ("mp4a.a6", "eac3"),
        ] {
            assert!(codec_equivalent(listed, found), "{listed} is {found}");
        }
        for (listed, found) in [
            ("avc3.64001f", "hevc"),
            ("vp08.00.41.08", "vp9"),
            ("mp4a.40.34", "aac"),
            ("mp4a.40.2", "mp3"),
        ] {
            assert!(!codec_equivalent(listed, found), "{listed} is not {found}");
        }
    }

    /// An embedded cover as ffprobe lists it.
    fn cover(index: u64, height: u32) -> Value {
        json!({"index": index, "codec_type": "video", "codec_name": "mjpeg", "height": height,
               "disposition": {"default": 0, "attached_pic": 1}})
    }

    fn output(streams: Value) -> Value {
        json!({"streams": streams, "format": {"duration": "10"}})
    }

    #[test]
    fn a_cover_is_not_a_video_of_the_output() {
        let song = AddRequest {
            kind: DownloadKind::Audio,
            ..AddRequest::default()
        };
        let film = AddRequest {
            kind: DownloadKind::Video,
            container: Some("mp4".into()),
            max_height: Some(360),
            ..AddRequest::default()
        };
        let accepted = |request: &AddRequest, streams: Value| {
            validate_probe(&output(streams), request, &MediaInfo::default()).is_ok()
        };
        let audio = json!({"index": 0, "codec_type": "audio", "codec_name": "aac"});
        let video = json!({"index": 1, "codec_type": "video", "codec_name": "h264", "height": 360});

        assert!(accepted(&song, json!([audio, cover(1, 3000)])));
        assert!(accepted(&film, json!([audio, video, cover(2, 3000)])));
        // Moving pictures in an audio file, and a cover in place of the video, are still wrong.
        assert!(!accepted(&song, json!([audio, video])));
        assert!(!accepted(&song, json!([audio, video, cover(2, 3000)])));
        assert!(!accepted(&film, json!([audio, cover(1, 360)])));

        let decoded = decoded_streams(
            &output(json!([audio, cover(1, 3000)])),
            &SourceLengths::default(),
        );
        assert_eq!(
            decoded.iter().map(|stream| stream.index).collect::<Vec<_>>(),
            [0]
        );
    }

    /// Whether an output with this video stream is published when `id` was chosen from `formats`.
    fn published(formats: &Value, id: &str, video: Value) -> bool {
        let info = media_info_from_json(&json!({"duration": 10, "formats": formats})).unwrap();
        let request = AddRequest {
            kind: DownloadKind::Video,
            video_format_id: Some(id.into()),
            ..AddRequest::default()
        };
        let audio = json!({"codec_type": "audio", "codec_name": "aac"});
        validate_probe(&output(json!([video, audio])), &request, &info).is_ok()
    }

    #[test]
    fn a_frame_rate_is_wrong_only_where_another_offered_quality_has_it() {
        let format = |id: &str, height: u32, fps: u32| {
            json!({"format_id": id, "height": height, "fps": fps,
                   "vcodec": "avc1.640028", "acodec": "none"})
        };
        let video = |height: u32, average: &str, lowest: &str| {
            json!({"codec_type": "video", "codec_name": "h264", "height": height,
                   "avg_frame_rate": average, "r_frame_rate": lowest})
        };
        // A 30 fps clip without 3 % of its frames, and one whose timestamps give no usable rate.
        let only = json!([format("1080p30", 1080, 30)]);
        assert!(published(&only, "1080p30", video(1080, "52350/1799", "30/1")));
        assert!(published(&only, "1080p30", video(1080, "52350/1799", "90000/1")));

        let both = json!([
            format("720p30", 720, 30),
            format("1080p30", 1080, 30),
            format("1080p60", 1080, 60)
        ]);
        assert!(published(&both, "1080p60", video(1080, "60/1", "60/1")));
        assert!(!published(&both, "1080p60", video(1080, "30/1", "30/1")));
        // The rate alone does not make a 1080p output the 720p quality.
        let other_height = json!([format("720p30", 720, 30), format("1080p60", 1080, 60)]);
        assert!(published(&other_height, "1080p60", video(1080, "30/1", "30/1")));
        assert!(!published(&other_height, "1080p60", video(720, "30/1", "30/1")));
    }

    #[test]
    fn a_nominal_height_is_wrong_only_where_another_offered_quality_has_the_real_one() {
        let format = |id: &str, height: u32| {
            json!({"format_id": id, "height": height, "vcodec": "avc1.640028", "acodec": "none"})
        };
        let video = |height: u32| {
            json!({"codec_type": "video", "codec_name": "h264", "height": height})
        };
        let formats = json!([format("480p", 480), format("720p", 720), format("1080p", 1080)]);
        // A wide film sold as 1080p.
        assert!(published(&formats, "1080p", video(800)));
        assert!(published(&formats, "1080p", video(1088)));
        assert!(!published(&formats, "1080p", video(720)));
        assert!(!published(&formats, "720p", video(1080)));

        let info = media_info_from_json(&json!({"duration": 10, "formats": formats})).unwrap();
        let audio = json!({"codec_type": "audio", "codec_name": "aac"});
        let accepted = |request: AddRequest, height: u32| {
            validate_probe(&output(json!([video(height), audio])), &request, &info).is_ok()
        };
        let exact = || AddRequest {
            kind: DownloadKind::Video,
            exact_height: Some(1080),
            ..AddRequest::default()
        };
        let limit = || AddRequest {
            kind: DownloadKind::Video,
            max_height: Some(720),
            ..AddRequest::default()
        };
        assert!(accepted(exact(), 800));
        assert!(!accepted(exact(), 720));
        assert!(accepted(limit(), 816));
        assert!(!accepted(limit(), 1080));
    }

    #[test]
    fn an_hdr_label_is_wrong_only_where_the_output_is_an_offered_sdr_quality() {
        let format = |id: &str, codec: &str, range: &str| {
            json!({"format_id": id, "height": 1080, "vcodec": codec, "acodec": "none",
                   "dynamic_range": range})
        };
        let video = |pixels: &str, transfer: &str| {
            json!({"codec_type": "video", "codec_name": "av1", "height": 1080,
                   "pix_fmt": pixels, "color_transfer": transfer})
        };
        let formats = json!([
            format("sdr", "av01.0.08M.08", "SDR"),
            format("hdr", "av01.0.09M.10.0.110.01.01.01.0", "HDR10")
        ]);
        assert!(published(&formats, "hdr", video("yuv420p10le", "smpte2084")));
        // Ten-bit video without an HDR transfer, which extractors label HDR10 all the same.
        assert!(published(&formats, "hdr", video("yuv420p10le", "unknown")));
        assert!(!published(&formats, "hdr", video("yuv420p", "bt709")));
    }

    #[test]
    fn a_length_the_playlists_declare_outranks_the_whole_minutes_of_the_page() {
        let info = MediaInfo {
            duration: Some(1800.0),
            duration_tolerance: Some(6.25),
            declared_video_durations: vec![1752.4],
            declared_audio_durations: vec![1752.4],
            ..MediaInfo::default()
        };
        let request = AddRequest {
            kind: DownloadKind::Video,
            ..AddRequest::default()
        };
        let lasting = |seconds: &str| {
            json!({"streams": [
                {"codec_type": "video", "codec_name": "h264", "duration": seconds},
                {"codec_type": "audio", "codec_name": "aac", "duration": seconds}
            ], "format": {"duration": seconds}})
        };
        assert!(validate_probe(&lasting("1752.4"), &request, &info).is_ok());
        assert!(validate_probe(&lasting("1740.4"), &request, &info).is_err());
    }
}
