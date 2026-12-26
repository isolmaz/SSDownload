//! Output validation: ffprobe stream, duration, resolution and track checks.

use super::*;

/// How far apart the ends of a video and an audio stream may be when the source gives no
/// fragment timing, and how far an audio track extracted alone from a source with a picture may
/// end before the source's duration. AAC priming (2112 samples) and a last frame padded to 1024 samples move an end by
/// 0.4 s at 8 kHz and 0.07 s at 48 kHz, and a progressive file can end its audio before its
/// picture without any damage. A lost segment of an HLS or DASH stream is usually longer (2 to
/// 10 s), so the bound stays below that.
const STREAM_END_GAP: f64 = 1.5;

/// Whether a stream is an embedded cover, which FFmpeg lists as a video stream of one picture.
pub(super) fn is_cover(stream: &Value) -> bool {
    stream["disposition"]["attached_pic"].as_i64() == Some(1)
}

/// How far the height of a video may be from the one its source names: video is coded in blocks
/// of up to 16 lines, and some encoders keep the lines they add (1088 for 1080).
const HEIGHT_ROUNDING: u64 = 16;

/// How far the output's video is from what the source says of a format's height, frame rate and
/// dynamic range: 0 for a match, 1 within `HEIGHT_ROUNDING`, 2 for a miss, and `None` where the
/// source or the output does not say.
fn quality_distance(format: &MediaFormat, video: &Value) -> [Option<u8>; 3] {
    let height =
        format
            .height
            .zip(video["height"].as_u64())
            .map(|(named, actual)| match u64::from(named).abs_diff(actual) {
                0 => 0,
                1..=HEIGHT_ROUNDING => 1,
                _ => 2,
            });
    // A video with a few frames missing has a lower average, and still the rate its timestamps
    // are laid out for.
    let rates = ["avg_frame_rate", "r_frame_rate"]
        .iter()
        .filter_map(|field| rational_value(&video[*field]))
        .collect::<Vec<_>>();
    let rate = format.fps.filter(|_| !rates.is_empty()).map(|expected| {
        // Extractors often round the rate (60 for 60000/1001): the tolerance scales with it.
        let tolerance = (expected * 0.002).max(0.05);
        let matches = |actual: &f64| (actual - expected).abs() <= tolerance;
        if rates.iter().any(matches) {
            0
        } else {
            2
        }
    });
    let hdr = matches!(
        video["color_transfer"].as_str(),
        Some("smpte2084" | "arib-std-b67")
    );
    let eight_bit = video["pix_fmt"]
        .as_str()
        .is_some_and(|pixels| !pixels.contains("p10") && !pixels.contains("p12"));
    let range = match format.dynamic_range.as_deref().map(is_hdr_dynamic_range) {
        Some(true) => Some(if hdr { 0 } else { 2 }),
        // Extractors label ten-bit video HDR whatever its transfer is, so only eight-bit video
        // speaks for a format they call SDR.
        Some(false) if eight_bit && !hdr => Some(0),
        _ => None,
    };
    [height, rate, range]
}

/// Holds the output's video to what the source says of the `chosen` format and gives what
/// differs. Height, frame rate and dynamic range are only announced: a wide film sold as 1080p, a
/// variable frame rate or ten-bit video labelled HDR is the chosen quality all the same. It is
/// another quality, and fails, where a format the source offers beside it describes the output
/// better.
fn check_quality(chosen: &MediaFormat, video: &Value, info: &MediaInfo) -> Result<Vec<String>> {
    let own = quality_distance(chosen, video);
    let total = |distance: &[Option<u8>; 3]| distance.iter().flatten().sum::<u8>();
    // The distances of the other offered formats that have the output's height and codec, as far
    // as the source names them, and describe it better on the whole.
    let better = info
        .formats
        .iter()
        .filter(|format| format.id != chosen.id && !stream_absent(format.video_codec.as_deref()))
        .filter(|format| {
            format
                .video_codec
                .as_deref()
                .zip(video["codec_name"].as_str())
                .is_none_or(|(expected, actual)| codec_equivalent(expected, actual))
        })
        .map(|format| quality_distance(format, video))
        .filter(|other| other[0] != Some(2) && total(other) < total(&own))
        .collect::<Vec<_>>();
    let is_other = |field: usize| {
        better.iter().any(|other| {
            other[field]
                .zip(own[field])
                .is_some_and(|(other, own)| other < own)
        })
    };
    let mut differences = Vec::new();
    if let (Some(1..), Some(named), Some(actual)) =
        (own[0], chosen.height, video["height"].as_u64())
    {
        if is_other(0) {
            bail!(crate::i18n::ui(
                "Medya doğrulaması: seçilen görüntü yüksekliği çıktıda eşleşmiyor",
                "Media verification: the selected video height does not match in the output"
            ));
        }
        if own[0] == Some(2) {
            differences.push(crate::i18n::ui_format!(
                "Medya doğrulaması: video {0} piksel yüksekliğinde, kaynak {1} bildirmişti",
                "Media verification: the video is {0} pixels high, the source announced {1}",
                actual,
                named
            ));
        }
    }
    if let (Some(2), Some(expected)) = (own[1], chosen.fps) {
        if is_other(1) {
            bail!(crate::i18n::ui(
                "Medya doğrulaması: seçilen görüntü kare hızı çıktıda eşleşmiyor",
                "Media verification: the selected video frame rate does not match in the output"
            ));
        }
        differences.push(crate::i18n::ui_format!(
            "Medya doğrulaması: video saniyede {0:.2} kare, kaynak {1:.2} bildirmişti",
            "Media verification: the video has {0:.2} frames per second, the source announced {1:.2}",
            rational_value(&video["avg_frame_rate"]).unwrap_or_default(),
            expected
        ));
    }
    if own[2] == Some(2) {
        let text = crate::i18n::ui(
            "Medya doğrulaması: seçilen HDR/dinamik aralık çıktıda doğrulanamadı",
            "Media verification: the selected HDR/dynamic range could not be verified in the output",
        );
        if is_other(2) {
            bail!(text);
        }
        differences.push(text.into());
    }
    Ok(differences)
}

/// Checks what ffprobe says of the output against the request and the source. Gives what differs
/// from the source's description without showing that the output is wrong.
pub(super) fn validate_probe(
    value: &Value,
    request: &AddRequest,
    info: &MediaInfo,
) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    let streams = value["streams"]
        .as_array()
        .ok_or_else(|| {
            anyhow!(crate::i18n::ui(
                "Medya doğrulaması: akış bulunamadı",
                "Media verification: no streams found"
            ))
        })?
        .iter()
        .filter(|stream| !is_cover(stream))
        .collect::<Vec<_>>();
    if request.kind != DownloadKind::Audio && request.container.as_deref() == Some("mp4") {
        for stream in &streams {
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
        let video = streams
            .iter()
            .find(|stream| stream["codec_type"] == "video")
            .ok_or_else(|| {
                anyhow!(crate::i18n::ui(
                    "Medya doğrulaması: seçilen görüntü akışı çıktıda yok",
                    "Media verification: the selected video stream is not in the output"
                ))
            })?;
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
            warnings.extend(check_quality(selected, video, info)?);
        }
        // A height asked for picks a format by the height the source lists for it, `None` when
        // it lists no such format.
        let differences = |listed: Option<u32>| {
            let named = MediaFormat {
                height: Some(listed?),
                ..MediaFormat::default()
            };
            check_quality(&named, video, info).ok()
        };
        let listed = info
            .formats
            .iter()
            .filter(|format| !stream_absent(format.video_codec.as_deref()))
            .filter_map(|format| format.height)
            .collect::<Vec<_>>();
        let actual = video["height"].as_u64();
        if let Some(exact) = request
            .exact_height
            .filter(|exact| actual != Some(u64::from(*exact)))
        {
            let Some(found) = differences(listed.contains(&exact).then_some(exact)) else {
                bail!(crate::i18n::ui(
                    "Medya doğrulaması: seçilen kesin çözünürlük çıktıda yok",
                    "Media verification: the selected exact resolution is not in the output"
                ));
            };
            warnings.extend(found);
        }
        // The limit holds for the shorter side of the picture.
        let side = actual.map(|height| video["width"].as_u64().map_or(height, |w| w.min(height)));
        if let Some((max, side)) = request
            .max_height
            .zip(side)
            .filter(|(max, side)| *side > u64::from(*max))
        {
            let within = info
                .formats
                .iter()
                .filter(|format| !stream_absent(format.video_codec.as_deref()))
                .filter(|format| limited_side(format).is_some_and(|side| side <= max))
                .filter_map(|format| format.height)
                .max();
            if let Some(found) = differences(within) {
                warnings.extend(found);
            } else {
                bail!(
                    "{}",
                    crate::i18n::ui_format!(
                        "Medya doğrulaması: videonun kısa kenarı {side} piksel, istenen {max} sınırını aşıyor",
                        "Media verification: the shorter side of the video is {side} pixels, above the requested limit of {max}",
                        side = side,
                        max = max
                    )
                );
            }
        }
        // A format chosen by its id and by its height differs twice in the same way.
        let mut said = HashSet::new();
        warnings.retain(|warning: &String| said.insert(warning.clone()));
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
        let converted = audio_conversion(request)?.is_some() || becomes_mp3(request, info)?;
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
        .filter_map(|stream| stream_time_span(stream))
        .collect::<Vec<_>>();
    let audio_spans = streams
        .iter()
        .filter(|stream| stream["codec_type"] == "audio")
        .filter_map(|stream| stream_time_span(stream))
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
                // Nominal segment lengths drift from the stream by up to a second every quarter
                // hour (6.006 s segments listed as 6.000), and lengths listed in whole seconds
                // by up to half a second a segment.
                let fits = |declared: &f64| {
                    let drift = if declared.fract() == 0.0 {
                        declared * 0.002
                    } else {
                        0.0
                    };
                    (declared - length).abs() <= end_tolerance + drift.max(info.declared_rounding)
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
    // rounded lengths, the streams' distances from their own playlists have to agree. Where the
    // segments of the two are cut at different places, whole seconds round them differently, and
    // the streams have to end together instead.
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
            let ends_differ = (video.1 - audio.1).abs() > end_gap;
            if (video.0 - audio.0).abs() > start_tolerance
                || (!declared && ends_differ)
                || (drift_differs && (info.declared_rounding == 0.0 || ends_differ))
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
        // A container can write the variants of a language (`zh-Hans`, `zh-Hant`) as one tag.
        for selected in &request.subtitle_tracks {
            let key = language_key(&selected.language);
            let chosen = request
                .subtitle_tracks
                .iter()
                .filter(|track| language_key(&track.language) == key);
            let written = subtitle_streams.iter().filter(|stream| {
                let actual = stream["tags"]["language"].as_str();
                actual.is_some_and(|actual| language_key(actual) == key)
            });
            if written.count() < chosen.count() {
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
        let usable = |duration: &f64| duration.is_finite() && *duration > 0.0;
        // What the source's playlists declare outranks the duration its page gives, which can be
        // in whole minutes. Where they declare both kinds, every stream has been held to its own
        // playlist above.
        let listed = info
            .declared_video_durations
            .iter()
            .chain(&info.declared_audio_durations)
            .copied()
            .filter(usable)
            .reduce(f64::max);
        let page = info.duration.filter(usable);
        if let Some(expected) = listed.or(page) {
            let actual = output_span
                .map(|(start, end)| end - start)
                .filter(usable)
                .ok_or_else(|| anyhow!(crate::i18n::ui("Medya doğrulaması: kaynak süresi biliniyor ancak çıktı zaman damgaları okunamadı", "Media verification: the source duration is known but the output timestamps could not be read")))?;
            let tolerance =
                info.duration_tolerance.unwrap_or(0.5).clamp(0.25, 10.0) + info.declared_rounding;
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
            let mismatch = |expected: f64| {
                // Extractors can truncate source duration to whole seconds. That
                // uncertainty extends the upper bound only; it must never excuse
                // missing media below the declared duration. Explicit fragment
                // timing already supplies its own bounded tolerance.
                let quantization = if info.duration_tolerance.is_none() && expected.fract() == 0.0 {
                    1.0
                } else {
                    0.0
                };
                let late = tolerance + quantization;
                (actual < expected - early || actual > expected + late).then(|| {
                    crate::i18n::ui_format!("Medya doğrulaması: çıktı süresi kaynakla eşleşmiyor (erken bitiş toleransı {tolerance:.3} sn; geç bitiş {0:.3} sn)", "Media verification: the output duration does not match the source (early-end tolerance {tolerance:.3} s; late end {0:.3} s)", late, tolerance = early)
                })
            };
            if let Some(text) = mismatch(expected).filter(|_| !declared) {
                bail!("{text}");
            }
            if listed.is_some() {
                let in_whole_minutes =
                    |page: &f64| page % 60.0 == 0.0 && (actual - page).abs() < 60.0;
                warnings.extend(
                    page.filter(|page| !in_whole_minutes(page))
                        .and_then(mismatch),
                );
            }
        }
    }
    Ok(warnings)
}

/// Start and end of the output: the container's, else those of its audio and video streams.
pub(super) fn output_time_span(probe: &Value) -> Option<(f64, f64)> {
    format_time_span(&probe["format"]).or_else(|| {
        probe["streams"]
            .as_array()?
            .iter()
            .filter(|stream| matches!(stream["codec_type"].as_str(), Some("video" | "audio")))
            .filter(|stream| !is_cover(stream))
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

/// Whether a codec as a source names it (an RFC 6381 string or a plain name) is the codec ffprobe
/// names.
/// Whether an audio download that is to stay as it is becomes an MP3 file all the same: its codec
/// has no audio file of its own, as Dolby Digital and DTS have none.
fn becomes_mp3(request: &AddRequest, info: &MediaInfo) -> Result<bool> {
    const OWN_FILE: [&str; 6] = ["aac", "mp3", "opus", "vorbis", "flac", "alac"];
    let Some(id) = &request.audio_format_id else {
        return Ok(false);
    };
    let codec = exact_audio_format(info, id)?.audio_codec.as_deref();
    Ok(request.kind == DownloadKind::Audio
        && codec.is_some_and(|codec| !OWN_FILE.iter().any(|own| codec_equivalent(codec, own))))
}

pub(super) fn codec_equivalent(expected: &str, actual: &str) -> bool {
    fn family(value: &str) -> String {
        let value = value.to_ascii_lowercase();
        // `mp4a` is a container of codecs; what follows it says which one a stream holds.
        let audio = match value.strip_prefix("mp4a.") {
            Some("40.34" | "69" | "6b") => Some("mp3"),
            Some("a5") => Some("ac3"),
            Some("a6") => Some("eac3"),
            _ => None,
        };
        if let Some(audio) = audio {
            return audio.to_owned();
        }
        let name = value.split('.').next().unwrap_or(&value);
        let family = match name {
            "avc1" | "avc3" | "avc" | "h264" => "h264",
            "hev1" | "hvc1" | "dvh1" | "dvhe" | "hevc" | "h265" => "hevc",
            "av01" | "av1" => "av1",
            "vp08" | "vp8" => "vp8",
            "vp09" | "vp9" => "vp9",
            "mp4v" | "mpeg4" => "mpeg4",
            "mp4a" | "aac" => "aac",
            "ac3" | "ac-3" => "ac3",
            "eac3" | "ec-3" => "eac3",
            "dts" | "dtsc" | "dtse" | "dtsh" | "dtsl" => "dts",
            name => name,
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

/// An audio or video stream of the output; a cover is none.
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
        .filter(|stream| !is_cover(stream))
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
        // `V` leaves out covers.
        args.extend(["-map", "0:V?", "-map", "0:a?", "-f", "null", "-"].map(String::from));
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

/// Checks the file against the request and the source and decodes a part of it, or all of it. Gives
/// what differs from the source's description without showing that the file is wrong.
pub(super) fn verify_media_output(
    path: &Path,
    request: &AddRequest,
    info: &MediaInfo,
    tools: &tools::VerifiedTools,
    control: &TransferControl,
) -> Result<Vec<String>> {
    let result = run_capture(
        &tools.ffprobe,
        &probe_args(path),
        b"",
        Duration::from_secs(60),
        control,
    )?;
    if let Some(reason) = machine_failure(&result) {
        return Err(unchecked(&reason));
    }
    if !result.status.success() {
        bail!(crate::i18n::ui(
            "Medya doğrulaması: çıktı okunamadı",
            "Media verification: the output could not be read"
        ));
    }
    let probe: Value = serde_json::from_slice(&result.stdout)?;
    let warnings = validate_probe(&probe, request, info)?;
    validate_container(&probe, path)?;

    let span = output_time_span(&probe);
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
        if let Some(reason) = machine_failure(&decoded) {
            return Err(unchecked(&reason));
        }
        if !decoded.status.success() || decode_errors(&decoded.stderr) {
            bail!(crate::i18n::ui(
                "Tam medya doğrulaması: ses/görüntü baştan sona çözülemedi",
                "Full media verification: the audio/video could not be decoded from start to end"
            ));
        }
        return Ok(warnings);
    }

    let mut run = |tool: &Path, args: &[String]| {
        // A sample is two seconds; the decode that judges its messages starts well before it.
        let limit = if tool == tools.ffprobe { 10 * 60 } else { 60 };
        let result = run_capture(tool, args, b"", Duration::from_secs(limit), control)?;
        match machine_failure(&result) {
            Some(reason) => Err(unchecked(&reason)),
            None => Ok(result),
        }
    };
    if !samples_decode(path, &streams, span, tools, &mut run)? {
        bail!(crate::i18n::ui(
            "Medya doğrulaması: örneklenen başlangıç/orta/bitiş bölümü çözülemedi",
            "Media verification: the sampled start/middle/end section could not be decoded"
        ));
    }
    Ok(warnings)
}

/// How long a sample is.
const SAMPLE: f64 = 2.0;

/// Whether the start, two bounded middle positions and the end of the file decode; `span` is the
/// container's time. This deliberately is bounded sampling and claims no full-file integrity.
fn samples_decode(
    path: &Path,
    streams: &[DecodedStream],
    span: Option<(f64, f64)>,
    tools: &tools::VerifiedTools,
    run: RunTool,
) -> Result<bool> {
    let duration = span.map(|(start, end)| end - start);
    let mut samples = vec![None];
    if let Some(duration) = duration.filter(|seconds| *seconds > 6.0) {
        samples.push(Some(duration / 3.0));
        samples.push(Some(duration * 2.0 / 3.0));
    }
    if duration.is_none_or(|seconds| seconds > SAMPLE) {
        samples.push(Some(-SAMPLE));
    }
    for offset in samples {
        let from = match offset {
            Some(seconds) if seconds < 0.0 => duration.map_or(0.0, |duration| duration + seconds),
            Some(seconds) => seconds,
            None => 0.0,
        };
        let outputs = decode_outputs(streams, from, Some(SAMPLE));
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
        let decoded = run(&tools.ffmpeg, &args)?;
        if !decoded.status.success() {
            return Ok(false);
        }
        if !decode_errors(&decoded.stderr) {
            continue;
        }
        // The decoder went through the sample but had something to say. At the start of the
        // file that is damage; further in it can be about the place where it started.
        let Some((origin, _)) = span.filter(|_| from > 0.0) else {
            return Ok(false);
        };
        for stream in streams {
            if damaged_beyond_the_start(path, stream, origin, from, tools, run)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// How long before a sample the decode starts that judges the messages printed for it, and how
/// long before the sample the messages about that start are over. The distance between two
/// keyframes, rarely above ten seconds, fits into both halves of that lead.
const LEAD: f64 = 40.0;
const SETTLED: f64 = 20.0;

/// Whether decoding `stream` in the sample at `from` prints more than the messages a decoder gives
/// when it starts inside the stream. `from` counts from `origin`, the start of the container.
///
/// Where the groups of pictures refer to each other, the first keyframe a decoder gets names
/// pictures before it, and the decoder reports them as missing although the file holds them. Such
/// messages belong to the start and move with it, and damage stays where it is. The stream is
/// therefore decoded twice from well before the sample, once until the decoder has settled and
/// once through the sample: whatever the longer run prints on top is in the file. ffprobe
/// decodes exactly the packets of its interval, so the runs agree on the part they share.
fn damaged_beyond_the_start(
    path: &Path,
    stream: &DecodedStream,
    origin: f64,
    from: f64,
    tools: &tools::VerifiedTools,
    run: RunTool,
) -> Result<bool> {
    let end = from + SAMPLE;
    let until = stream.stop.map_or(end, |stop| stop.min(end));
    if until - from < MIN_DECODE {
        return Ok(false);
    }
    let start = from - LEAD;
    // How many lines decoding up to `until` prints, `None` where they cannot be counted.
    let mut messages = |until: f64| -> Result<Option<usize>> {
        let interval = if start > 0.0 {
            format!("{:.3}%{:.3}", origin + start, origin + until)
        } else {
            format!("%{:.3}", origin + until)
        };
        let args = [
            "-v",
            "repeat+error",
            "-protocol_whitelist",
            "file,pipe",
            "-select_streams",
            &stream.index.to_string(),
            "-read_intervals",
            &interval,
            "-show_frames",
            "-show_entries",
            "frame=pts_time",
            "-of",
            "csv=p=0",
            &path.to_string_lossy(),
        ]
        .map(String::from);
        let decoded = run(&tools.ffprobe, &args)?;
        let complete = decoded.status.success() && decoded.stderr.len() < MAX_ERROR_BYTES / 2;
        Ok(complete.then(|| {
            decoded
                .stderr
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count()
        }))
    };
    // From the first packet on, a decoder has nothing to miss.
    let settling = if start > 0.0 {
        messages(from - SETTLED)?
    } else {
        Some(0)
    };
    let through = messages(until)?;
    Ok(through
        .zip(settling)
        .is_none_or(|(through, settling)| through > settling))
}

/// The shortest time without a packet that is a hole; the shortest segments in use last a second.
const MIN_HOLE: f64 = 0.9;

/// How far the ends of a hole may be from the edges of the segments a source lists. The audio of a
/// segment ends at a whole frame, and listed lengths are rounded.
const SEGMENT_EDGE: f64 = 0.15;

/// A stretch of a stream without a packet.
struct Hole {
    from: f64,
    to: f64,
    /// Whether whole segments can be what is missing: a segment of video starts at a keyframe,
    /// and one whose only picture is the keyframe before the hole is there.
    between_segments: bool,
}

impl Hole {
    fn seconds(&self) -> f64 {
        self.to - self.from
    }
}

/// When the packets of an audio or video stream are shown.
struct StreamTimes {
    video: bool,
    start: f64,
    end: f64,
    holes: Vec<Hole>,
    /// Whether the packets keep their distance apart from the holes. Those of a screen recording
    /// or of speech with its silence cut out do not, and a hole says nothing there.
    steady: bool,
}

impl StreamTimes {
    /// `packets` are the time of each packet and whether it is a keyframe. `None` for a stream of
    /// a single packet.
    fn new(video: bool, mut packets: Vec<(f64, bool)>) -> Option<Self> {
        packets.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (first, last) = (packets.first()?.0, packets.last()?.0);
        let mut steps = packets
            .windows(2)
            .map(|pair| pair[1].0 - pair[0].0)
            .collect::<Vec<_>>();
        if steps.is_empty() {
            return None;
        }
        let middle = steps.len() / 2;
        let step = *steps.select_nth_unstable_by(middle, f64::total_cmp).1;
        let uneven = steps.iter().filter(|other| **other > 3.0 * step).count();
        let least = MIN_HOLE.max(10.0 * step);
        let holes = packets
            .windows(2)
            .enumerate()
            .filter(|(_, pair)| pair[1].0 - pair[0].0 > least)
            .map(|(index, pair)| Hole {
                from: pair[0].0 + step,
                to: pair[1].0,
                // Pictures shown before the keyframe they follow in decoding order can come first.
                between_segments: !video
                    || (!pair[0].1 && packets[index + 1..].iter().take(8).any(|(_, key)| *key)),
            })
            .collect();
        Some(Self {
            video,
            start: first,
            end: last + step,
            holes,
            steady: uneven <= (steps.len() / 1000).max(4),
        })
    }
}

/// The audio and video streams of an `ffprobe` listing that has a line `<stream>,<time>,<flags>`
/// for every packet and a line `<stream>,<kind>,<whether it is a cover>` for every stream.
fn stream_times(listing: &str) -> Vec<StreamTimes> {
    let mut packets = std::collections::BTreeMap::<u64, Vec<(f64, bool)>>::new();
    let mut kinds = std::collections::BTreeMap::<u64, bool>::new();
    for line in listing.lines() {
        let mut fields = line.trim().split(',');
        let (Some(stream), Some(second), Some(third)) = (
            fields.next().and_then(|field| field.parse::<u64>().ok()),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        if let Ok(time) = second.parse::<f64>() {
            packets
                .entry(stream)
                .or_default()
                .push((time, third.contains('K')));
        } else if second == "audio" || (second == "video" && third == "0") {
            kinds.insert(stream, second == "video");
        }
    }
    kinds
        .into_iter()
        .filter_map(|(stream, video)| StreamTimes::new(video, packets.remove(&stream)?))
        .collect()
}

/// Whether `hole` is a run of whole segments of `timeline`, which lasts as long as `stream`.
///
/// A list says nothing of a gap in its own source: the segments go on behind it, and the stream
/// lasts longer than they do together. Only a hole that the listed segments leave no other way to
/// explain is a run of them.
fn is_run_of_segments(hole: &Hole, stream: &StreamTimes, timeline: &SegmentTimeline) -> bool {
    let listed = timeline.segments.iter().sum::<f64>();
    // Nominal lengths drift from the stream evenly.
    let even = 0.95..1.05;
    let scale = (stream.end - stream.start) / listed;
    if !even.contains(&scale) {
        return false;
    }
    let missing = stream.holes.iter().map(Hole::seconds).sum::<f64>();
    let held = stream.end - stream.start - missing;
    // What the listed segments last beyond what the stream holds.
    let lost = listed - held;
    if lost < hole.seconds() / 2.0 {
        return false;
    }
    let average = listed / timeline.segments.len() as f64;
    let near = SEGMENT_EDGE * average.min(1.0);
    // Whole seconds, and lengths that explain more than what is missing, are not exact enough to
    // tell a lost segment from a gap: the hole can also follow a segment as they are without one.
    let exact = !timeline.whole_seconds && lost <= missing + hole.seconds() / 2.0;
    if !exact && even.contains(&(held / listed)) {
        let mut edge = stream.start;
        for segment in &timeline.segments {
            edge += segment * held / listed;
            if (edge - hole.from).abs() <= near {
                return false;
            }
        }
    }
    let mut edge = stream.start;
    let mut opened = false;
    for segment in &timeline.segments {
        opened |= (edge - hole.from).abs() <= near;
        edge += segment * scale;
        if opened && (edge - hole.to).abs() <= near {
            return true;
        }
    }
    false
}

/// Judges the holes in the streams of a file made of segments.
///
/// The file is refused where a hole is a run of whole segments the source lists for that time:
/// every segment has packets, so those were left out. Any other hole can be the source's own, and
/// the first one is given as a warning, unless the source announces breaks or goes on with the
/// other kind of stream in the segments they share. A stream whose packets keep no steady
/// distance has no holes to speak of.
fn judge_holes(streams: &[StreamTimes], timelines: &[SegmentTimeline]) -> Result<Option<String>> {
    let clock = |seconds: f64| {
        let start = streams
            .iter()
            .map(|stream| stream.start)
            .fold(f64::INFINITY, f64::min);
        let seconds = (seconds - start).round() as u64;
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    };
    let mut warning = None;
    for stream in streams.iter().filter(|stream| stream.steady) {
        let name = if stream.video {
            crate::i18n::ui("görüntü", "video")
        } else {
            crate::i18n::ui("ses", "audio")
        };
        for hole in &stream.holes {
            let other_goes_on = streams
                .iter()
                .filter(|other| other.video != stream.video)
                .any(|other| {
                    !other.holes.iter().any(|gap| {
                        gap.to.min(hole.to) - gap.from.max(hole.from) > (hole.to - hole.from) / 2.0
                    })
                });
            let mut explained = false;
            for timeline in timelines
                .iter()
                .filter(|timeline| timeline.describes(stream.video))
            {
                if timeline.video && timeline.audio && other_goes_on {
                    explained = true;
                } else if timeline.breaks > 0 {
                    explained |= stream.holes.len() <= timeline.breaks;
                } else if hole.between_segments && is_run_of_segments(hole, stream, timeline) {
                    crate::bail_code!(
                        crate::error_codes::TRF_012,
                        "{}",
                        crate::i18n::ui_format!(
                            "Medya doğrulaması: {0} akışında {1} ile {2} arası yok, oysa kaynak bu aralık için parça listeliyor (eksik parça).",
                            "Media verification: the {0} stream has nothing from {1} to {2}, although the source lists segments for that time (missing fragment).",
                            name,
                            clock(hole.from),
                            clock(hole.to)
                        )
                    );
                }
            }
            if !explained {
                warning.get_or_insert_with(|| {
                    crate::i18n::ui_format!(
                        "Medya doğrulaması: {0} akışında {1} ile {2} arası yok; bu bölüm kaynakta da eksik olabilir",
                        "Media verification: the {0} stream has nothing from {1} to {2}; the source may lack that part too",
                        name,
                        clock(hole.from),
                        clock(hole.to)
                    )
                });
            }
        }
    }
    Ok(warning)
}

/// Looks for missing segments in the middle of a file that was put together from a segmented
/// source, which neither its length nor its decoding shows. `pinned` is the source's own list of
/// segments, where it is known. The times of the packets come without decoding, from reading the
/// file once. Gives what may be missing without being shown to be.
pub(super) fn verify_segments_present(
    path: &Path,
    pinned: Option<&PinnedMediaSource>,
    tools: &tools::VerifiedTools,
    control: &TransferControl,
) -> Result<Vec<String>> {
    let args = [
        "-v",
        "error",
        "-protocol_whitelist",
        "file,pipe",
        "-show_entries",
        "packet=stream_index,pts_time,flags:stream=index,codec_type:stream_disposition=attached_pic",
        "-of",
        "csv=p=0",
        &path.to_string_lossy(),
    ]
    .map(String::from);
    let timeout = copy_timeout(fs::metadata(path)?.len());
    let listed = run_capture(&tools.ffprobe, &args, b"", timeout, control)?;
    if let Some(reason) = machine_failure(&listed) {
        return Err(unchecked(&reason));
    }
    if !listed.status.success() {
        crate::logging::record(
            crate::logging::Event::warn("media.segments_unchecked")
                .detail(bounded_tail(&listed.stderr, 1024)),
        );
        return Ok(Vec::new());
    }
    let streams = stream_times(&String::from_utf8_lossy(&listed.stdout));
    let timelines = pinned.map(pinned_timelines).unwrap_or_default();
    let mut warnings = Vec::from_iter(judge_holes(&streams, &timelines)?);
    if ends_early_in_whole_seconds(&streams, &timelines) {
        warnings.push(
            crate::i18n::ui(
                "Medya doğrulaması: kaynak, parça sürelerini tam saniye olarak veriyor ve dosya bunların toplamından kısa; eksik parça olmadığı doğrulanamadı",
                "Media verification: the source gives its segment lengths in whole seconds and the file is shorter than their sum; a missing part could not be ruled out",
            )
            .into(),
        );
    }
    Ok(warnings)
}

/// Whether a stream ends earlier than the segments listed for it, by more than nominal lengths
/// drift and by no more than whole seconds can leave out.
fn ends_early_in_whole_seconds(streams: &[StreamTimes], timelines: &[SegmentTimeline]) -> bool {
    streams.iter().any(|stream| {
        let length = stream.end - stream.start;
        let mut listed = timelines
            .iter()
            .filter(|timeline| timeline.describes(stream.video) && timeline.whole_seconds)
            .map(|timeline| timeline.segments.iter().sum::<f64>())
            .peekable();
        listed.peek().is_some() && listed.all(|listed| length < listed * 0.998 - STREAM_END_GAP)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Dolby Digital and DTS have no audio file of their own, so what is to stay as it is becomes
    /// an MP3 file.
    #[test]
    fn audio_without_a_file_type_of_its_own_passes_as_the_mp3_file_it_becomes() {
        let passes = |kind: DownloadKind, codec: &str| {
            let info = media_info_from_json(&json!({"duration": 10, "formats": [
                {"format_id": "a", "vcodec": "none", "acodec": codec}
            ]}))
            .unwrap();
            let request = AddRequest {
                kind,
                audio_format_id: Some("a".into()),
                ..AddRequest::default()
            };
            let probe = json!({"streams": [{"codec_type": "audio", "codec_name": "mp3"}],
                "format": {"duration": "10"}});
            validate_probe(&probe, &request, &info).is_ok()
        };
        for codec in ["ac-3", "ec-3", "dtsc"] {
            assert!(passes(DownloadKind::Audio, codec), "{codec}");
        }
        assert!(!passes(DownloadKind::Audio, "mp4a.40.2"));
        assert!(!passes(DownloadKind::Video, "ac-3"));
    }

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
            ("dtsc", "dts"),
            ("dtse", "dts"),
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
            decoded
                .iter()
                .map(|stream| stream.index)
                .collect::<Vec<_>>(),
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
        assert!(published(
            &only,
            "1080p30",
            video(1080, "52350/1799", "30/1")
        ));
        assert!(published(
            &only,
            "1080p30",
            video(1080, "52350/1799", "90000/1")
        ));

        let both = json!([
            format("720p30", 720, 30),
            format("1080p30", 1080, 30),
            format("1080p60", 1080, 60)
        ]);
        assert!(published(&both, "1080p60", video(1080, "60/1", "60/1")));
        assert!(!published(&both, "1080p60", video(1080, "30/1", "30/1")));
        // The rate alone does not make a 1080p output the 720p quality.
        let other_height = json!([format("720p30", 720, 30), format("1080p60", 1080, 60)]);
        assert!(published(
            &other_height,
            "1080p60",
            video(1080, "30/1", "30/1")
        ));
        assert!(!published(
            &other_height,
            "1080p60",
            video(720, "30/1", "30/1")
        ));
    }

    #[test]
    fn a_nominal_height_is_wrong_only_where_another_offered_quality_has_the_real_one() {
        let format = |id: &str, height: u32| json!({"format_id": id, "height": height, "vcodec": "avc1.640028", "acodec": "none"});
        let video =
            |height: u32| json!({"codec_type": "video", "codec_name": "h264", "height": height});
        let formats = json!([
            format("480p", 480),
            format("720p", 720),
            format("1080p", 1080)
        ]);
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
        assert!(published(
            &formats,
            "hdr",
            video("yuv420p10le", "smpte2084")
        ));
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

    #[test]
    fn what_differs_from_the_source_without_being_wrong_is_said() {
        let formats = [(1080, 60.0), (720, 60.0)].map(|(height, fps)| MediaFormat {
            id: height.to_string(),
            height: Some(height),
            fps: Some(fps),
            video_codec: Some("avc1.640028".into()),
            ..MediaFormat::default()
        });
        let info = MediaInfo {
            duration: Some(1000.5),
            duration_tolerance: Some(6.25),
            declared_video_durations: vec![1752.4],
            declared_audio_durations: vec![1752.4],
            formats: formats.to_vec(),
            ..MediaInfo::default()
        };
        // The height, asked for by the format and by its height, is one remark.
        let request = AddRequest {
            kind: DownloadKind::Video,
            video_format_id: Some("1080".into()),
            exact_height: Some(1080),
            ..AddRequest::default()
        };
        let remarks = |height: u32, rate: &str| {
            let probe = json!({"streams": [
                {"codec_type": "video", "codec_name": "h264", "height": height,
                 "avg_frame_rate": rate, "duration": "1752.4"},
                {"codec_type": "audio", "codec_name": "aac", "duration": "1752.4"}
            ], "format": {"duration": "1752.4"}});
            validate_probe(&probe, &request, &info).unwrap()
        };

        // Only the length of the page is off, then height and frame rate too.
        assert_eq!(remarks(1088, "60/1").len(), 1);
        let all = remarks(800, "48/1");
        assert_eq!(all.len(), 3, "{all:?}");
        assert!(all[0].contains("800") && all[0].contains("1080"), "{all:?}");
    }

    #[test]
    fn lengths_listed_in_whole_seconds_may_be_off_by_half_a_second_a_segment() {
        let request = AddRequest {
            kind: DownloadKind::Video,
            ..AddRequest::default()
        };
        // 29 video segments of about 10.4 s listed as 10 s each, two of them as 9 s; the audio is
        // cut into thirty segments of 10 s.
        let mut info = MediaInfo {
            duration: Some(288.0),
            duration_tolerance: Some(10.0),
            declared_video_durations: vec![288.0],
            declared_audio_durations: vec![300.0],
            declared_rounding: 14.5,
            ..MediaInfo::default()
        };
        let probe = |video: f64, audio: f64| {
            json!({"streams": [
                {"codec_type": "video", "codec_name": "h264", "duration": video},
                {"codec_type": "audio", "codec_name": "aac", "duration": audio}
            ], "format": {"duration": video.max(audio)}})
        };
        assert!(validate_probe(&probe(300.0, 300.0), &request, &info).is_ok());
        // One stream without two of its segments, and more than rounding explains.
        assert!(validate_probe(&probe(279.2, 300.0), &request, &info).is_err());
        assert!(validate_probe(&probe(310.0, 310.0), &request, &info).is_err());
        // The same lengths listed with fractions are exact.
        info.declared_rounding = 0.0;
        assert!(validate_probe(&probe(300.0, 300.0), &request, &info).is_err());
    }

    /// What decoding H.264 with open groups of pictures from the middle of a file prints.
    const SEEK_REMARK: &str = "[h264 @ 000001a927f34780] mmco: unref short failure\n";

    /// Samples a file that lasts from 1 to 121 s. The decode at `sample` exits with `code` and
    /// prints `said`; one that starts well before prints one line until it has settled and
    /// `through` lines through the sample. Gives the verdict and the intervals of the latter.
    fn sampled(sample: &str, code: u32, said: &str, through: usize) -> (bool, Vec<String>) {
        use std::os::windows::process::ExitStatusExt;
        let tools = tools::VerifiedTools::staged(
            "yt-dlp".into(),
            "deno".into(),
            "ffmpeg".into(),
            "ffprobe".into(),
        );
        let streams = [DecodedStream {
            index: 0,
            stop: None,
        }];
        let mut intervals = Vec::new();
        let verdict = samples_decode(
            Path::new("film.mp4"),
            &streams,
            Some((1.0, 121.0)),
            &tools,
            &mut |tool, args| {
                let after = |name: &str| {
                    let at = args.iter().position(|argument| argument == name)?;
                    args.get(at + 1).cloned()
                };
                let (code, stderr) = if tool == Path::new("ffprobe") {
                    let interval = after("-read_intervals").unwrap();
                    let lines = if interval.ends_with("%61.000") {
                        1
                    } else {
                        through
                    };
                    intervals.push(interval);
                    (0, SEEK_REMARK.repeat(lines))
                } else if after("-ss").unwrap_or_default() == sample {
                    (code, said.to_owned())
                } else {
                    (0, String::new())
                };
                Ok(process::Captured {
                    status: std::process::ExitStatus::from_raw(code),
                    stdout: Vec::new(),
                    stderr,
                })
            },
        );
        (verdict.unwrap(), intervals)
    }

    #[test]
    fn a_message_about_the_place_where_a_sample_starts_is_no_damage() {
        let (intact, intervals) = sampled("80.000", 0, SEEK_REMARK, 1);
        assert!(intact);
        assert_eq!(intervals, ["41.000%61.000", "41.000%83.000"]);
        // The sample a third into the file is compared with a decode from its beginning.
        let (intact, intervals) = sampled("40.000", 0, SEEK_REMARK, 0);
        assert!(intact);
        assert_eq!(intervals, ["%43.000"]);
    }

    #[test]
    fn a_message_that_stays_when_the_decoder_starts_earlier_is_damage() {
        assert!(!sampled("80.000", 0, SEEK_REMARK, 3).0);
        assert!(!sampled("40.000", 0, SEEK_REMARK, 1).0);
        // A decode that stops, and any message at the beginning of the file, need no comparison.
        assert_eq!(sampled("80.000", 1, SEEK_REMARK, 1), (false, Vec::new()));
        assert_eq!(sampled("", 0, SEEK_REMARK, 0), (false, Vec::new()));
    }

    type Packets = Vec<(f64, bool)>;

    /// Sixty seconds of packets less those from `from` to `to`: 25 pictures a second with a
    /// keyframe every two seconds, or the frames of 48 kHz AAC.
    fn packets(video: bool, from: f64, to: f64) -> Packets {
        let step = if video { 0.04 } else { 1024.0 / 48000.0 };
        (0..(60.0 / step) as usize)
            .map(|index| (index as f64 * step, !video || index % 50 == 0))
            .filter(|(time, _)| !(from - 0.001..to - 0.001).contains(time))
            .collect()
    }

    /// A stream of `count` segments of `frames` frames each, after the fourth of which nothing
    /// follows for `gap` frames.
    fn with_a_gap(count: usize, frames: usize, gap: usize) -> [Option<Packets>; 2] {
        [true, false].map(|video| {
            let step = if video { 0.04 } else { 0.02 };
            let scale = if video { 1 } else { 2 };
            let times = (0..count * frames * scale).map(|index| {
                let behind = if index < 4 * frames * scale {
                    0
                } else {
                    gap * scale
                };
                let key = !video || index % frames == 0;
                ((index + behind) as f64 * step, key)
            });
            Some(times.collect())
        })
    }

    #[test]
    fn a_gap_of_the_source_that_its_list_does_not_show_does_not_refuse_the_file() {
        let listed = |count, whole_seconds| {
            [true, false].map(|video| SegmentTimeline {
                segments: vec![2.0; count],
                whole_seconds,
                ..segments(video, !video)
            })
        };
        // The streams last as long as all listed segments and the gap together.
        let remark = judged(with_a_gap(150, 50, 50), &listed(150, false)).unwrap();
        assert!(remark.expect("a remark").contains("0:00:08"));
        // Whole seconds leave open how long the segments are.
        let remark = judged(with_a_gap(150, 49, 49), &listed(150, true)).unwrap();
        assert!(remark.expect("a remark").contains("0:00:08"));
        // Here one of the listed segments is what is missing.
        assert!(judged(with_a_gap(149, 50, 50), &listed(150, false)).is_err());
    }

    /// Thirty segments of two seconds.
    fn segments(video: bool, audio: bool) -> SegmentTimeline {
        SegmentTimeline {
            video,
            audio,
            segments: vec![2.0; 30],
            breaks: 0,
            whole_seconds: false,
        }
    }

    fn judged(
        streams: [Option<Packets>; 2],
        timelines: &[SegmentTimeline],
    ) -> Result<Option<String>> {
        let streams = streams
            .into_iter()
            .zip([true, false])
            .filter_map(|(packets, video)| StreamTimes::new(video, packets?))
            .collect::<Vec<_>>();
        judge_holes(&streams, timelines)
    }

    #[test]
    fn a_file_without_a_segment_its_source_lists_is_refused() {
        let whole = |video| Some(packets(video, 0.0, 0.0));
        let without = |video| Some(packets(video, 20.0, 24.0));
        let muxed = || [segments(true, true)];
        let separate = || [segments(true, false), segments(false, true)];
        assert_eq!(judged([whole(true), whole(false)], &muxed()).unwrap(), None);

        for (streams, timelines) in [
            ([without(true), without(false)], &muxed()[..]),
            ([without(true), whole(false)], &separate()[..]),
            ([whole(true), without(false)], &separate()[..]),
            ([None, without(false)], &separate()[1..]),
        ] {
            let error = judged(streams, timelines).unwrap_err();
            assert_eq!(
                crate::error_codes::code_of(&error),
                Some(crate::error_codes::TRF_012),
                "{error:#}"
            );
            let text = error.to_string();
            assert!(
                text.contains("0:00:20") && text.contains("0:00:24"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_hole_the_source_can_have_itself_does_not_refuse_the_file() {
        let whole = |video| Some(packets(video, 0.0, 0.0));
        let separate = [segments(true, false), segments(false, true)];
        // Speech with a pause cut out, a segment whose only picture is its keyframe, and a source
        // whose segments are not known.
        let pause = Some(packets(false, 21.3, 24.9));
        let still = Some(packets(true, 20.04, 24.0));
        let unknown = Some(packets(true, 20.0, 24.0));
        for (streams, timelines) in [
            ([whole(true), pause], &separate[..]),
            ([still, whole(false)], &separate[..]),
            ([unknown, whole(false)], &separate[..0]),
        ] {
            let remark = judged(streams, timelines).unwrap().expect("a remark");
            assert!(remark.contains("0:00:2"), "{remark}");
        }

        // The other stream goes on in the same segments, or the playlist announces the break.
        let without = |video| Some(packets(video, 20.0, 24.0));
        let muxed = [segments(true, true)];
        assert_eq!(judged([without(true), whole(false)], &muxed).unwrap(), None);
        let broken = [SegmentTimeline {
            breaks: 1,
            ..segments(true, true)
        }];
        assert_eq!(
            judged([without(true), without(false)], &broken).unwrap(),
            None
        );

        // A screen recording: a picture whenever something moves.
        let mut time = 0.0;
        let recording = (0..400)
            .map(|index| {
                time += [0.03, 0.03, 0.1, 0.4, 1.7][index % 5];
                (time, index % 50 == 0)
            })
            .collect();
        assert_eq!(judged([Some(recording), None], &separate).unwrap(), None);
    }

    #[test]
    fn the_packets_of_a_cover_and_packets_without_a_time_are_left_out() {
        // ffprobe's listing of a song with a cover, shortened.
        let listing = "1,0.025056,K__\n0,0.025057,KD_\n0,N/A,K__\n0,0.051179,K__\n\
                       0,0.077301,K__\n0,audio,0\n1,video,1\n";
        let streams = stream_times(listing);
        assert_eq!(streams.len(), 1);
        assert!(!streams[0].video && streams[0].holes.is_empty());
        assert!((streams[0].end - 0.103).abs() < 0.001);
    }

    #[test]
    fn a_file_shorter_than_its_whole_second_playlist_cannot_be_called_complete() {
        let lasting = |seconds: f64| {
            let video = packets(true, seconds, 60.0);
            [StreamTimes::new(true, video).unwrap()]
        };
        let listed = |whole_seconds| {
            [SegmentTimeline {
                whole_seconds,
                ..segments(true, false)
            }]
        };
        assert!(ends_early_in_whole_seconds(&lasting(57.6), &listed(true)));
        assert!(!ends_early_in_whole_seconds(&lasting(59.0), &listed(true)));
        // Fractions are exact, and held to in the comparison of the lengths.
        assert!(!ends_early_in_whole_seconds(&lasting(57.6), &listed(false)));
    }
}
