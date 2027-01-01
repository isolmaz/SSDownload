use super::*;
use crate::error_codes::code_of;
use serde_json::json;

#[test]
fn fragment_concurrency_leaves_a_tunnel_for_retries() {
    // The proxy governor rejects CONNECT attempts beyond the per-host bound with 503 once its
    // wait expires, and a fragment retry arrives while the slow fragment still holds its
    // tunnel; the job therefore never occupies the whole bound.
    assert_eq!(fragment_concurrency(None, 2, 0), "1");
    assert_eq!(fragment_concurrency(Some(8), 2, 0), "1");
    assert_eq!(fragment_concurrency(Some(4), 16, 0), "4");
    assert_eq!(fragment_concurrency(Some(16), 16, 0), "15");
    assert_eq!(fragment_concurrency(Some(3), 0, 0), "1");
    assert_eq!(fragment_concurrency(None, 0, 0), "1");
    assert_eq!(fragment_concurrency(Some(1), 8, 0), "1");
}

#[test]
fn each_fragment_restart_halves_the_parallelism_down_to_one() {
    assert_eq!(fragment_concurrency(Some(16), 16, 1), "7");
    assert_eq!(fragment_concurrency(Some(16), 16, 2), "3");
    assert_eq!(fragment_concurrency(Some(16), 16, 3), "1");
    assert_eq!(fragment_concurrency(Some(16), 16, 40), "1");
    assert_eq!(fragment_concurrency(Some(1), 8, 1), "1");
}

#[test]
fn a_failed_lossless_merge_is_a_merge_failure_not_a_tls_one() {
    // "losslessly" holds the letters "ssl".
    let request = AddRequest {
        url: "https://cdn.example/master.m3u8".into(),
        ..AddRequest::default()
    };
    let observed = "The video and audio streams could not be merged losslessly: [matroska @ \
                    00000233baee1700] Can't write packet with unknown timestamp";
    assert_eq!(
        classify_download_error(observed, &request),
        ("medya kaynağı", "merge")
    );
    // Whatever language wrote the text, the code names the failure.
    let turkish = format!(
        "{} Görüntü ve ses akışları kayıpsız birleştirilemedi: [matroska @ 00000233baee1700] \
         Can't write packet with unknown timestamp",
        crate::error_codes::TRF_002
    );
    assert_eq!(
        classify_download_error(&turkish, &request),
        ("medya kaynağı", "merge")
    );
    assert!(!network_media_failure(observed));
}

/// The job log names a failure stage in English, whichever stage key the classifier returned.
#[test]
fn every_failure_stage_has_an_english_name_for_the_job_log() {
    let names: Vec<_> = FAILURE_STAGES
        .iter()
        .map(|(stage, _)| failure_stage_name(stage))
        .collect();
    assert_eq!(
        names,
        [
            "discovery",
            "main playlist",
            "sub-playlist",
            "selected audio",
            "subtitle",
            "initialization segment",
            "media segment",
            "verification",
            "media source",
        ]
    );
    assert_eq!(failure_stage_name("not a stage"), "media source");
}

#[test]
fn secure_connection_and_name_failures_keep_their_kind() {
    let request = AddRequest {
        url: "https://cdn.example/master.m3u8".into(),
        ..AddRequest::default()
    };
    for (observed, kind) in [
        (
            "ERROR: [SSL: CERTIFICATE_VERIFY_FAILED] certificate verify failed",
            "tls",
        ),
        ("SSLError(1, '[SSL: WRONG_VERSION_NUMBER]')", "tls"),
        (
            "ssl.SSLEOFError: EOF occurred in violation of protocol",
            "tls",
        ),
        (
            "curl: (35) TLS connect error: tlsv1 alert protocol version",
            "tls",
        ),
        ("curl: (6) Could not resolve host: cdn.example", "dns"),
        ("DNS lookup failed for cdn.example", "dns"),
        ("socket.gaierror: dnserror", "dns"),
    ] {
        assert_eq!(
            classify_download_error(observed, &request).1,
            kind,
            "{observed}"
        );
        assert!(network_media_failure(observed), "{observed}");
    }
    // Letters of these words inside other words are no connection failure.
    let lossless = "the lossless copy of the audio stream failed";
    assert!(!network_media_failure(lossless));
    assert_eq!(classify_download_error(lossless, &request).1, "other");
}

#[test]
fn only_the_remark_about_a_parameter_set_without_a_picture_is_no_merge_failure() {
    assert!(only_parameter_set_remarks(""));
    assert!(only_parameter_set_remarks(
        "[h264 @ 000001a927f34780] missing picture in access unit with size 7\r\n\
         [hevc @ 000001ace65e0b40] missing picture in access unit with size 8\r\n"
    ));
    for failure in [
        "[matroska @ 00000233baee1700] Can't write packet with unknown timestamp",
        "[h264 @ 000001a927f34780] missing picture in access unit with size seven",
        "[h264 @ 000001a927f34780] missing picture in access unit with size 7 of 9",
        "missing picture in access unit with size 7",
        "[h264 @ 000001a927f34780] no frame!",
    ] {
        assert!(!only_parameter_set_remarks(failure), "{failure}");
        // Together with the tolerated remark it still fails.
        let mixed = format!(
            "[h264 @ 000001a927f34780] missing picture in access unit with size 7\n{failure}"
        );
        assert!(!only_parameter_set_remarks(&mixed), "{mixed}");
    }
}

#[test]
fn only_a_merge_that_asks_for_the_repair_gets_the_filters_and_only_for_mpeg_ts_video() {
    let root = std::env::temp_dir().join(format!("ssdownload-mux-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let transport_stream = root.join("video.part");
    let mut packets = vec![0u8; 188 * 3];
    for packet in packets.chunks_mut(188) {
        packet[0] = 0x47;
    }
    fs::write(&transport_stream, &packets).unwrap();
    let audio_stream = root.join("audio.part");
    fs::write(&audio_stream, &packets).unwrap();
    let other = root.join("other.part");
    fs::write(&other, vec![0x1a; 188 * 3]).unwrap();
    // A sync byte at the start alone is not a transport stream.
    let unsynced = root.join("unsynced.part");
    let mut start = vec![0u8; 188 * 3];
    start[0] = 0x47;
    fs::write(&unsynced, start).unwrap();
    let stream = |path: &Path, role: &str| crate::browser_transfer::StreamFile {
        path: path.to_path_buf(),
        role: role.into(),
        format_id: None,
        language: None,
    };
    let request = AddRequest {
        kind: DownloadKind::Video,
        container: Some("mkv".into()),
        ..AddRequest::default()
    };
    let filters = |video: &Path, repair: bool| {
        let args = browser_mux_args(
            &request,
            &[stream(video, "video"), stream(&audio_stream, "audio")],
            Path::new("out.tmp"),
            repair,
        );
        args.iter()
            .position(|argument| argument.starts_with("-bsf"))
            .map(|at| (args[at].clone(), args[at + 1].clone()))
    };

    let (option, value) = filters(&transport_stream, true).expect("the repair");
    assert_eq!(option, "-bsf:v:0");
    assert!(
        value.contains("noise=") && value.contains("setts="),
        "{value}"
    );
    assert_eq!(filters(&transport_stream, false), None);
    assert_eq!(filters(&other, true), None);
    assert_eq!(filters(&unsynced, true), None);
    assert_eq!(filters(&root.join("missing.part"), true), None);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_copy_stops_at_a_corrupt_packet_except_where_joined_segments_only_look_like_one() {
    let root = crate::test_http::TempDir::new("copy-strictness");
    let mut packets = vec![0u8; 188 * 3];
    for packet in packets.chunks_mut(188) {
        packet[0] = 0x47;
    }
    let (transport, other) = (root.0.join("segments.part"), root.0.join("other.part"));
    fs::write(&transport, &packets).unwrap();
    fs::write(&other, vec![0x1a; 188 * 3]).unwrap();
    let request = AddRequest {
        kind: DownloadKind::Video,
        container: Some("mkv".into()),
        ..AddRequest::default()
    };
    let merge_stops = |video: &Path, audio: &Path| {
        let streams = [(video, "video"), (audio, "audio")].map(|(path, role)| {
            crate::browser_transfer::StreamFile {
                path: path.to_path_buf(),
                role: role.into(),
                format_id: None,
                language: None,
            }
        });
        browser_mux_args(&request, &streams, Path::new("out.tmp"), false)
            .contains(&"-xerror".to_owned())
    };
    assert!(merge_stops(&other, &other));
    assert!(!merge_stops(&transport, &other));
    assert!(!merge_stops(&other, &transport));
    let tagging_stops = |input: &Path| {
        selected_output_args(input, &[], Path::new("out.mkv"), &request, 0, None)
            .contains(&"-xerror".to_owned())
    };
    assert!(tagging_stops(&other));
    assert!(!tagging_stops(&transport));
}

#[test]
fn a_copy_gets_the_time_a_slow_disk_needs_for_the_size_of_the_file() {
    let hours = |bytes: u64| copy_timeout(bytes).as_secs_f64() / 3600.0;
    assert_eq!(copy_timeout(0), Duration::from_secs(600));
    // 30 GB take thirteen minutes on a disk that copies 40 MB a second, and more than an hour on
    // one that copies 8 MB.
    assert!(hours(30_000_000_000) > 1.5);
    assert!(hours(100_000_000_000) > 5.0);
}

/// What `ffprobe -show_entries packet=pts,dts,size,flags -of csv=p=0` listed for the video of
/// MPEG-TS segments that end with a parameter set, and a keyframe whose pictures follow it in
/// decoding order and are shown before it (an open group of pictures): the fifteen packets the two
/// copies below hold, whose keyframe has no time, and the parameter set of the last segment, a
/// packet of its own.
const OPEN_GOP_SEGMENTS: &str = "288000,280800,1069,___\n\
284400,284400,752,___\n\
291600,288000,768,___\n\
306000,291600,1640,___\n\
298800,295200,852,___\n\
302400,298800,792,___\n\
N/A,N/A,5151,K__\n\
309600,306000,769,___\n\
327600,309600,1840,___\n\
320400,313200,1235,___\n\
316800,316800,782,___\n\
324000,320400,963,___\n\
342000,324000,1571,___\n\
334800,327600,1073,___\n\
331200,331200,886,___\n\
N/A,N/A,10,___";

/// The same video copied with [`TS_VIDEO_REPAIR`] (packets 44 to 58), and as the video really is.
const OPEN_GOP_REPAIRED: &str = "1720,1640,1069,___\n\
1680,1680,752,___\n\
1760,1720,768,___\n\
1920,1760,1640,___\n\
1840,1800,852,___\n\
1880,1840,792,___\n\
1960,1880,5152,K__\n\
1960,1920,769,___\n\
2160,1960,1840,___\n\
2080,1960,1235,___\n\
2040,2040,782,___\n\
2120,2080,963,___\n\
2320,2120,1571,___\n\
2240,2160,1073,___\n\
2200,2200,886,___";
const OPEN_GOP_AS_IT_IS: &str = "1720,1640,1069,___\n\
1680,1680,752,___\n\
1760,1720,768,___\n\
1920,1760,1640,___\n\
1840,1800,852,___\n\
1880,1840,792,___\n\
2000,1880,5142,K__\n\
1960,1920,769,___\n\
2160,1960,1840,___\n\
2080,2000,1235,___\n\
2040,2040,782,___\n\
2120,2080,963,___\n\
2320,2120,1571,___\n\
2240,2160,1073,___\n\
2200,2200,886,___";

/// The listing for a closed group of pictures (23.976 pictures a second, coded with B-pyramid):
/// seventeen packets around a segment start, whose keyframe has no time, and the parameter set of
/// the last segment, a packet of its own.
const CLOSED_GOP_SEGMENTS: &str = "460084,460084,979,___\n\
467592,463838,926,___\n\
475099,467592,1821,___\n\
490114,471346,2009,___\n\
482607,475099,1277,___\n\
478853,478853,849,___\n\
486361,482607,838,___\n\
N/A,N/A,4576,K__\n\
508883,490114,2038,___\n\
501376,493868,1159,___\n\
497622,497622,894,___\n\
505129,501376,847,___\n\
512637,505129,1628,___\n\
523898,508883,1824,___\n\
516391,512637,850,___\n\
520144,516391,769,___\n\
527652,520144,1665,___\n\
N/A,N/A,8,___";

/// The packets of [`CLOSED_GOP_SEGMENTS`] after [`TS_VIDEO_REPAIR`], in a Matroska file. The
/// keyframe lies on the step of the pictures around it.
const CLOSED_GOP_REPAIRED: &str = "3629,3629,979,___\n\
3712,3670,926,___\n\
3795,3712,1821,___\n\
3962,3754,2009,___\n\
3879,3795,1277,___\n\
3837,3837,849,___\n\
3921,3879,838,___\n\
4004,3921,4576,K__\n\
4171,3962,2038,___\n\
4087,4004,1159,___\n\
4046,4046,894,___\n\
4129,4087,847,___\n\
4213,4129,1628,___\n\
4338,4171,1824,___\n\
4254,4213,850,___\n\
4296,4254,769,___\n\
4379,4296,1665,___";

/// The packets of a stream like [`CLOSED_GOP_SEGMENTS`] whose times jump by 0.46 seconds at the
/// segment start.
const GAP_SEGMENTS: &str = "460084,460084,970,___\n\
467592,463838,988,___\n\
475099,467592,2188,___\n\
490114,471346,3321,___\n\
482607,475099,1746,___\n\
478853,478853,1069,___\n\
486361,482607,1396,___\n\
N/A,N/A,4751,K__\n\
550174,490114,2077,___\n\
542667,535159,1162,___\n\
538913,538913,911,___\n\
546421,542667,877,___\n\
553928,546421,1695,___\n\
565189,550174,1841,___\n\
557682,553928,913,___\n\
561436,557682,765,___\n\
568943,561436,1628,___\n\
N/A,N/A,8,___";

/// [`GAP_SEGMENTS`] after [`TS_VIDEO_REPAIR`]: the keyframe has the time FFmpeg guesses from the
/// picture before it, 4004, and not its own, 4463, so the next picture is shown 501 after it.
const GAP_REPAIRED: &str = "3629,3629,970,___\n\
3712,3670,988,___\n\
3795,3712,2188,___\n\
3962,3754,3321,___\n\
3879,3795,1746,___\n\
3837,3837,1069,___\n\
3921,3879,1396,___\n\
4004,3921,4751,K__\n\
4630,3962,2077,___\n\
4546,4004,1162,___\n\
4505,4505,911,___\n\
4588,4546,877,___\n\
4671,4588,1695,___\n\
4796,4630,1841,___\n\
4713,4671,913,___\n\
4755,4713,765,___\n\
4838,4755,1628,___";

#[test]
fn a_packet_listing_is_read_as_ffprobe_prints_it() {
    assert_eq!(
        parse_video_packets("N/A,N/A,5151,K__\n-7200,-3600,10,__C,\n\n12,N/A,0,KD_"),
        Some(vec![
            VideoPacket {
                pts: None,
                dts: None,
                size: 5151,
                key: true
            },
            VideoPacket {
                pts: Some(-7200),
                dts: Some(-3600),
                size: 10,
                key: false
            },
            VideoPacket {
                pts: Some(12),
                dts: None,
                size: 0,
                key: true
            },
        ])
    );
    assert_eq!(parse_video_packets(""), Some(Vec::new()));
    for broken in [
        "1,2,3",
        "x,2,3,K__",
        "1,2,-3,K__",
        "1,2,K__,3",
        "1.5,2,3,___",
    ] {
        assert_eq!(parse_video_packets(broken), None, "{broken}");
    }
}

#[test]
fn the_repair_is_made_only_where_every_packet_without_a_time_is_a_keyframe_or_a_leftover() {
    let source = parse_video_packets(OPEN_GOP_SEGMENTS).unwrap();
    assert!(repair_applies(&source));
    let timeless = |at: usize| source[at].pts.is_none();
    assert_eq!(
        (0..source.len()).filter(|at| timeless(*at)).count(),
        2,
        "a keyframe and the packet of a parameter set"
    );
    // A picture of a PES packet that holds several has a time the repair cannot know.
    let with_a_large_picture = OPEN_GOP_SEGMENTS.replace("N/A,N/A,10,___", "N/A,N/A,900,___");
    assert!(!repair_applies(
        &parse_video_packets(&with_a_large_picture).unwrap()
    ));
    let with_a_small_leftover = OPEN_GOP_SEGMENTS.replace("N/A,N/A,5151,K__", "N/A,N/A,31,___");
    assert!(repair_applies(
        &parse_video_packets(&with_a_small_leftover).unwrap()
    ));
    let just_at_the_limit = OPEN_GOP_SEGMENTS.replace("N/A,N/A,5151,K__", "N/A,N/A,32,___");
    assert!(!repair_applies(
        &parse_video_packets(&just_at_the_limit).unwrap()
    ));
    // Nothing to repair.
    let timed = OPEN_GOP_SEGMENTS
        .lines()
        .filter(|line| !line.starts_with("N/A"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!repair_applies(&parse_video_packets(&timed).unwrap()));
    assert!(!repair_applies(&[]));
}

/// The tools a merge starts, scripted: FFmpeg's copy of the streams without and with the repair
/// (exit code and what it printed), and the packets `ffprobe` lists for the source video and for
/// the copy (nothing: it cannot read the file). Gives the outcome of `merge_streams_with`, the
/// runs in the order they were made and whether a file remains where the copy is staged.
fn scripted_merge(
    transport_stream: bool,
    plain: (u32, &str),
    repaired: (u32, &str),
    source: &str,
    copy: &str,
) -> (Option<String>, Vec<&'static str>, bool) {
    let (outcome, runs, remains) =
        scripted_merge_until(transport_stream, plain, repaired, source, copy, None);
    (outcome.unwrap(), runs, remains)
}

/// [`scripted_merge`] where the run named `stopped_at` ends in an error (a stop or a timeout)
/// after it did what it does: FFmpeg has written the file when its run is the one that ends.
fn scripted_merge_until(
    transport_stream: bool,
    plain: (u32, &str),
    repaired: (u32, &str),
    source: &str,
    copy: &str,
    stopped_at: Option<&str>,
) -> (Result<Option<String>>, Vec<&'static str>, bool) {
    use std::os::windows::process::ExitStatusExt;
    let root = std::env::temp_dir().join(format!("ssdownload-merge-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let video = root.join("video.part");
    fs::write(
        &video,
        vec![if transport_stream { 0x47 } else { 0x1a }; 188 * 3],
    )
    .unwrap();
    let audio = root.join("audio.part");
    fs::write(&audio, vec![0x47; 188 * 3]).unwrap();
    let staged = root.join("merged.tmp");
    let streams = [("video", &video), ("audio", &audio)].map(|(role, path)| {
        crate::browser_transfer::StreamFile {
            path: path.clone(),
            role: role.into(),
            format_id: None,
            language: None,
        }
    });
    let tools = tools::VerifiedTools::staged(
        "yt-dlp".into(),
        "deno".into(),
        "ffmpeg".into(),
        "ffprobe".into(),
    );
    let captured = |code: u32, stdout: &str, stderr: &str| process::Captured {
        status: std::process::ExitStatus::from_raw(code),
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.to_owned(),
    };
    let request = AddRequest {
        kind: DownloadKind::Video,
        container: Some("mkv".into()),
        ..AddRequest::default()
    };
    let mut runs = Vec::new();
    let outcome = merge_streams_with(&request, &streams, &staged, &tools, &mut |tool, args| {
        let (run, result) = if tool == Path::new("ffmpeg") {
            let repairing = args.iter().any(|argument| argument.starts_with("-bsf"));
            // FFmpeg leaves the file it was writing behind.
            fs::write(&staged, b"copy").unwrap();
            let (code, stderr) = if repairing { repaired } else { plain };
            (
                if repairing {
                    "repaired copy"
                } else {
                    "plain copy"
                },
                captured(code, "", stderr),
            )
        } else {
            let of_the_copy = args.last().map(Path::new) == Some(staged.as_path());
            let listing = if of_the_copy { copy } else { source };
            (
                if of_the_copy {
                    "packets of the copy"
                } else {
                    "packets of the source"
                },
                captured(u32::from(listing.is_empty()), listing, ""),
            )
        };
        runs.push(run);
        if stopped_at == Some(run) {
            bail!("stopped");
        }
        Ok(result)
    });
    let remains = staged.exists();
    fs::remove_dir_all(root).unwrap();
    (outcome, runs, remains)
}

const PARAMETER_SET_REMARK: &str =
    "[h264 @ 000001f0ee3a6980] missing picture in access unit with size 10";
const UNKNOWN_TIMESTAMP: &str =
    "[matroska @ 00000233baee1700] Can't write packet with unknown timestamp";

#[test]
fn a_merge_that_succeeds_as_it_is_is_not_repaired() {
    let (outcome, runs, remains) = scripted_merge(true, (0, ""), (1, "unused"), "", "");
    assert_eq!(outcome, None);
    assert_eq!(runs, ["plain copy"]);
    assert!(remains);
}

#[test]
fn a_merge_that_is_stopped_or_runs_out_of_time_leaves_no_staged_copy() {
    // Every stop point, in the order a repaired merge reaches them: FFmpeg's runs have written
    // the copy when they end.
    for stopped_at in [
        "plain copy",
        "packets of the source",
        "repaired copy",
        "packets of the copy",
    ] {
        let (outcome, runs, remains) = scripted_merge_until(
            true,
            (1, UNKNOWN_TIMESTAMP),
            (0, PARAMETER_SET_REMARK),
            OPEN_GOP_SEGMENTS,
            OPEN_GOP_REPAIRED,
            Some(stopped_at),
        );
        assert!(outcome.is_err(), "{stopped_at}");
        assert_eq!(runs.last(), Some(&stopped_at), "{stopped_at}");
        assert!(!remains, "{stopped_at}: the staged copy stayed");
    }
}

#[test]
fn a_merge_that_fails_is_repaired_only_where_the_video_is_mpeg_ts_and_its_packets_allow_it() {
    // No MPEG-TS video: the reason of the failure.
    let (outcome, runs, remains) = scripted_merge(
        false,
        (1, UNKNOWN_TIMESTAMP),
        (0, ""),
        OPEN_GOP_SEGMENTS,
        "",
    );
    assert_eq!(outcome.as_deref(), Some(UNKNOWN_TIMESTAMP));
    assert_eq!(runs, ["plain copy"]);
    assert!(!remains);

    // A large picture without a time is not one the repair can give its time.
    let large = OPEN_GOP_SEGMENTS.replace("N/A,N/A,10,___", "N/A,N/A,900,___");
    let (outcome, runs, remains) = scripted_merge(
        true,
        (1, UNKNOWN_TIMESTAMP),
        (0, ""),
        &large,
        OPEN_GOP_AS_IT_IS,
    );
    assert_eq!(outcome.as_deref(), Some(UNKNOWN_TIMESTAMP));
    assert_eq!(runs, ["plain copy", "packets of the source"]);
    assert!(!remains);

    // Packets that cannot be listed.
    let (outcome, runs, remains) =
        scripted_merge(true, (1, UNKNOWN_TIMESTAMP), (0, ""), "", OPEN_GOP_AS_IT_IS);
    assert_eq!(outcome.as_deref(), Some(UNKNOWN_TIMESTAMP));
    assert_eq!(runs, ["plain copy", "packets of the source"]);
    assert!(!remains);
}

#[test]
fn a_repaired_copy_is_published_only_where_the_times_of_its_video_hold() {
    // The parser's remark about the parameter set that is a packet of its own is a failure of the
    // copy as it is, because that packet is in the file.
    for plain in [(1, UNKNOWN_TIMESTAMP), (0, PARAMETER_SET_REMARK)] {
        let (outcome, runs, remains) = scripted_merge(
            true,
            plain,
            (0, PARAMETER_SET_REMARK),
            OPEN_GOP_SEGMENTS,
            OPEN_GOP_AS_IT_IS,
        );
        assert_eq!(outcome, None, "{plain:?}");
        assert_eq!(
            runs,
            [
                "plain copy",
                "packets of the source",
                "repaired copy",
                "packets of the copy"
            ]
        );
        assert!(remains);
    }

    // The keyframe of an open group of pictures came out at the wrong time: at the time of a
    // picture that follows it in decoding order, or a tick beside it where the frame rate does not
    // divide the clock.
    let beside = OPEN_GOP_AS_IT_IS.replace("2000,1880,5142,K__", "1961,1880,5142,K__");
    for copy in [OPEN_GOP_REPAIRED, beside.as_str()] {
        let (outcome, runs, remains) = scripted_merge(
            true,
            (1, UNKNOWN_TIMESTAMP),
            (0, PARAMETER_SET_REMARK),
            OPEN_GOP_SEGMENTS,
            copy,
        );
        assert!(
            outcome
                .as_deref()
                .is_some_and(|reason| reason.contains("zamanları güvenle onarılamadı")),
            "{outcome:?}"
        );
        assert_eq!(runs.last(), Some(&"packets of the copy"));
        assert!(!remains);
    }

    // A copy whose packets cannot be read back is not trusted either.
    let (outcome, _, remains) = scripted_merge(
        true,
        (1, UNKNOWN_TIMESTAMP),
        (0, PARAMETER_SET_REMARK),
        OPEN_GOP_SEGMENTS,
        "",
    );
    assert!(outcome.is_some());
    assert!(!remains);

    // A repaired copy that fails is reported by what FFmpeg printed for it.
    let (outcome, runs, remains) = scripted_merge(
        true,
        (1, UNKNOWN_TIMESTAMP),
        (1, "Error muxing a packet"),
        OPEN_GOP_SEGMENTS,
        OPEN_GOP_AS_IT_IS,
    );
    assert_eq!(outcome.as_deref(), Some("Error muxing a packet"));
    assert_eq!(
        runs,
        ["plain copy", "packets of the source", "repaired copy"]
    );
    assert!(!remains);
}

#[test]
fn a_repaired_copy_is_not_published_where_a_picture_lies_off_the_step_of_the_stream() {
    let merge = |segments, copy| {
        scripted_merge(
            true,
            (1, UNKNOWN_TIMESTAMP),
            (0, PARAMETER_SET_REMARK),
            segments,
            copy,
        )
    };
    let (outcome, runs, remains) = merge(CLOSED_GOP_SEGMENTS, CLOSED_GOP_REPAIRED);
    assert_eq!(outcome, None);
    assert_eq!(runs.last(), Some(&"packets of the copy"));
    assert!(remains);

    let (outcome, runs, remains) = merge(GAP_SEGMENTS, GAP_REPAIRED);
    assert!(
        outcome
            .as_deref()
            .is_some_and(|reason| reason.contains("zamanları güvenle onarılamadı")),
        "{outcome:?}"
    );
    assert_eq!(runs.last(), Some(&"packets of the copy"));
    assert!(!remains);
}

#[test]
fn a_merge_tool_that_runs_out_of_time_reports_the_merge_and_not_an_analysis() {
    let root = std::env::temp_dir().join(format!("ssdownload-merge-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let streams = [("video", "video.part"), ("audio", "audio.part")].map(|(role, name)| {
        let path = root.join(name);
        fs::write(&path, vec![0x47; 188 * 3]).unwrap();
        crate::browser_transfer::StreamFile {
            path,
            role: role.into(),
            format_id: None,
            language: None,
        }
    });
    // A script that runs far longer than the budgets below stands in for FFmpeg.
    let slow_ffmpeg = root.join("ffmpeg.cmd");
    fs::write(&slow_ffmpeg, "@ping -n 10 127.0.0.1 >nul\r\n").unwrap();
    let tools = tools::VerifiedTools::staged(
        "yt-dlp".into(),
        "deno".into(),
        slow_ffmpeg,
        "ffprobe".into(),
    );
    let request = AddRequest {
        kind: DownloadKind::Video,
        container: Some("mkv".into()),
        ..AddRequest::default()
    };
    let staged = root.join("merged.tmp");
    let merge = |timeout: Duration, control: &TransferControl| {
        merge_streams(&request, &streams, &staged, timeout, &tools, control)
            .expect_err("the merge must fail")
    };

    let timed_out = merge(Duration::from_millis(50), &TransferControl::default());
    assert_eq!(code_of(&timed_out), Some(crate::error_codes::TRF_002));
    let text = timed_out.to_string();
    assert!(
        text.contains("birleştirilemedi") && !text.contains("analiz"),
        "{text}"
    );

    // A pause or cancel keeps its own error.
    let cancelled = TransferControl::default();
    cancelled.cancel();
    let stopped = merge(Duration::from_secs(60), &cancelled);
    assert_eq!(code_of(&stopped), None);
    assert!(stopped.to_string().contains("durduruldu"), "{stopped}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_times_of_a_repaired_open_group_of_pictures_do_not_hold() {
    let repaired = parse_video_packets(OPEN_GOP_REPAIRED).unwrap();
    let as_it_is = parse_video_packets(OPEN_GOP_AS_IT_IS).unwrap();
    // The keyframe is shown at 1960 instead of 2000, where a picture that follows it in
    // decoding order is shown, and the next decoding time repeats.
    assert!(!times_hold(&repaired));
    assert!(times_hold(&as_it_is));
    // A frame rate that does not divide the clock gives distances of two lengths, none short.
    let rounded = (0..50)
        .map(|picture| {
            let pts = (80.0 + f64::from(picture) * 41.7083).round() as i64;
            VideoPacket {
                pts: Some(pts),
                dts: Some(pts - 125),
                size: 500,
                key: picture % 25 == 0,
            }
        })
        .collect::<Vec<_>>();
    assert!(times_hold(&rounded));
    // There, the keyframe lands a tick before or after the time of the picture it shares its slot
    // with, not on it.
    for tick in [1961, 1959] {
        let beside = as_it_is
            .iter()
            .map(|packet| VideoPacket {
                pts: packet.pts.map(|pts| if pts == 2000 { tick } else { pts }),
                ..*packet
            })
            .collect::<Vec<_>>();
        assert!(!times_hold(&beside), "{tick}");
    }
    // Each way a copy can be wrong on its own.
    let same_pts = as_it_is
        .iter()
        .map(|packet| VideoPacket {
            pts: packet.pts.map(|pts| if pts == 2000 { 1960 } else { pts }),
            ..*packet
        })
        .collect::<Vec<_>>();
    assert!(!times_hold(&same_pts));
    let no_pts = as_it_is
        .iter()
        .map(|packet| VideoPacket {
            pts: packet.pts.filter(|pts| *pts != 2000),
            ..*packet
        })
        .collect::<Vec<_>>();
    assert!(!times_hold(&no_pts));
    let same_dts = as_it_is
        .iter()
        .map(|packet| VideoPacket {
            dts: packet.dts.map(|dts| if dts == 2000 { 1960 } else { dts }),
            ..*packet
        })
        .collect::<Vec<_>>();
    assert!(!times_hold(&same_dts));
    // A container that stores no decoding time for its first pictures is no fault.
    let mut without_dts = parse_video_packets(OPEN_GOP_AS_IT_IS).unwrap();
    without_dts[0].dts = None;
    assert!(times_hold(&without_dts));
}

fn listed(listing: &str) -> Vec<VideoPacket> {
    parse_video_packets(listing).unwrap()
}

/// The packets of a video without reordering whose pictures are shown at `times`, as listed before
/// and after the repair that gave the pictures at `repaired` their time. Those are keyframes.
fn repair_of(times: &[i64], repaired: &[usize]) -> (Vec<VideoPacket>, Vec<VideoPacket>) {
    let packet = |at: usize, timed: bool| VideoPacket {
        pts: timed.then_some(times[at]),
        dts: timed.then_some(times[at]),
        size: 800,
        key: repaired.contains(&at),
    };
    (
        (0..times.len())
            .map(|at| packet(at, !repaired.contains(&at)))
            .collect(),
        (0..times.len()).map(|at| packet(at, true)).collect(),
    )
}

#[test]
fn a_repaired_picture_must_lie_on_the_step_of_the_pictures_around_it() {
    // The keyframe of a closed group of pictures lies on its slot, though the distances between
    // pictures are 41 or 42 where the frame rate does not divide the clock.
    let closed = listed(CLOSED_GOP_REPAIRED);
    assert!(times_hold(&closed));
    assert!(repaired_pictures_keep_the_step(
        &listed(CLOSED_GOP_SEGMENTS),
        &closed
    ));

    // The stream jumps by 0.46 s at the segment start. The keyframe took the time after the
    // picture before it, 459 ms early, and the pictures after it kept theirs: no two pictures
    // come close together, so the times hold, but the picture after the keyframe is shown
    // 501 later and the keyframe is not at its place.
    let gap = listed(GAP_REPAIRED);
    assert!(times_hold(&gap));
    assert!(!repaired_pictures_keep_the_step(
        &listed(GAP_SEGMENTS),
        &gap
    ));
    // With the keyframe at its own time the jump lies before it instead. A jump on either side of
    // a repaired picture is refused: the repair cannot tell it from a wrong guess.
    let own_time = listed(&GAP_REPAIRED.replace("4004,3921,4751,K__", "4463,3921,4751,K__"));
    assert!(times_hold(&own_time));
    assert!(!repaired_pictures_keep_the_step(
        &listed(GAP_SEGMENTS),
        &own_time
    ));

    // A copy that is not the repaired source cannot be matched to it.
    assert!(!repaired_pictures_keep_the_step(
        &listed(GAP_SEGMENTS),
        &gap[1..]
    ));
    let with_one_more = [closed.clone(), vec![closed[0]]].concat();
    assert!(!repaired_pictures_keep_the_step(
        &listed(CLOSED_GOP_SEGMENTS),
        &with_one_more
    ));
    let mut untimed = closed.clone();
    untimed[3].pts = None;
    assert!(!repaired_pictures_keep_the_step(
        &listed(CLOSED_GOP_SEGMENTS),
        &untimed
    ));
}

#[test]
fn the_step_of_a_repaired_picture_is_read_from_the_pictures_beside_it() {
    // 23.976 pictures a second on the clock of MPEG-TS: distances of 3753 and 3754 ticks.
    let rounded = (0..60)
        .map(|picture| (f64::from(picture) * 3753.75).round() as i64)
        .collect::<Vec<_>>();
    let (source, copy) = repair_of(&rounded, &[20, 40]);
    assert!(repaired_pictures_keep_the_step(&source, &copy));

    // The frame rate changes at the repaired picture, from 40 ms to 33 ms a picture. The picture
    // lies where the rate before it puts it and the rate after it goes on from there, so neither
    // side contradicts it, though the steps before it differ from the usual 33.
    let mut slower_then_faster = (0..=10).map(|picture| picture * 40).collect::<Vec<_>>();
    slower_then_faster.extend((1..=30).map(|picture| 400 + picture * 33));
    let (source, copy) = repair_of(&slower_then_faster, &[10]);
    assert!(repaired_pictures_keep_the_step(&source, &copy));

    // The same video where the rate changed one picture earlier: the repair put the picture at
    // 400 (40 after the one before it) and the next picture is at 426, 26 after it, where 33
    // follow everywhere else.
    let mut guessed = (0..=10).map(|picture| picture * 40).collect::<Vec<_>>();
    guessed.extend((0..30).map(|picture| 426 + picture * 33));
    let (source, copy) = repair_of(&guessed, &[10]);
    assert!(!repaired_pictures_keep_the_step(&source, &copy));

    // A picture with a neighbour on one side only, and a video of one picture, have nothing to
    // contradict them.
    for repaired in [vec![0], vec![1], vec![0, 1]] {
        let (source, copy) = repair_of(&[0, 40], &repaired);
        assert!(
            repaired_pictures_keep_the_step(&source, &copy),
            "{repaired:?}"
        );
    }
    let (source, copy) = repair_of(&[0], &[0]);
    assert!(repaired_pictures_keep_the_step(&source, &copy));
}

#[test]
fn proxy_tunnel_failures_count_as_network_media_failures() {
    let observed = "[download] Got error: ('Unable to connect to proxy', \
            OSError('Tunnel connection failed: 503 Service Unavailable')). \
            Retrying (1/3)... Sleeping 1.00 seconds ...";
    assert!(network_media_failure(observed));
    assert!(!network_media_failure("Unsupported URL: example.test"));
}

#[test]
fn unknown_codecs_do_not_hide_direct_media() {
    let info = media_info_from_json(&json!({"formats": [
        {"format_id": "mp4", "ext": "mp4", "vcodec": null},
        {"format_id": "storyboard", "vcodec": "none", "acodec": "none"}
    ]}))
    .unwrap();
    assert_eq!(
        info.formats
            .iter()
            .map(|f| f.id.as_str())
            .collect::<Vec<_>>(),
        ["mp4"]
    );
}

#[test]
fn a_single_stream_result_without_a_format_list_is_its_own_format() {
    // yt-dlp's generic extractor for an MP4 the server sends as `binary/octet-stream`.
    let info = media_info_from_json(&json!({
        "_type": "video", "extractor": "generic", "direct": true, "title": "clip",
        "format_id": "0", "url": "https://cdn.example/clip.mp4", "ext": "mp4",
        "vcodec": null, "acodec": null
    }))
    .unwrap();
    assert_eq!(
        info.formats
            .iter()
            .map(|f| (f.id.as_str(), f.extension.as_str()))
            .collect::<Vec<_>>(),
        [("0", "mp4")]
    );
    let request = AddRequest {
        url: "https://cdn.example/clip.mp4".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        ..AddRequest::default()
    };
    assert!(format_selector(&request, &info).is_ok());
}

#[test]
fn a_direct_link_named_hls_only_by_its_extension_is_not_a_format() {
    // yt-dlp's generic extractor for an ad server's `.m3u8` address that answers with JavaScript.
    let error = media_info_from_json(&json!({
        "_type": "video", "extractor": "generic", "direct": true, "title": "xbrjha6",
        "format_id": "0", "url": "https://ads.example/cdn/manifest/video/xbrjha6.m3u8",
        "ext": "m3u8", "protocol": "m3u8_native"
    }))
    .unwrap_err();
    assert_eq!(
        crate::error_codes::code_of(&error),
        Some(crate::error_codes::MED_001)
    );
}

#[test]
fn explicitly_silent_video_cannot_be_selected_as_audio() {
    let info = media_info_from_json(&json!({"formats": [
        {"format_id": "video", "vcodec": "h264", "acodec": "none"}
    ]}))
    .unwrap();
    let request = AddRequest {
        kind: DownloadKind::Audio,
        format_id: Some("video".into()),
        ..AddRequest::default()
    };
    assert!(format_selector(&request, &info).is_err());
}

#[test]
fn audio_only_formats_cannot_be_selected_as_video() {
    let info = media_info_from_json(&json!({"formats": [
        {"format_id": "audio", "vcodec": "none", "acodec": "aac"}
    ]}))
    .unwrap();
    let mut request = AddRequest {
        kind: DownloadKind::Video,
        ..AddRequest::default()
    };
    assert!(format_selector(&request, &info).is_err());
    request.format_id = Some("audio".into());
    assert!(format_selector(&request, &info).is_err());
}

#[test]
fn unknown_codecs_do_not_allow_drm_media() {
    let result = media_info_from_json(&json!({"formats": [
        {"format_id": "encrypted", "vcodec": null, "has_drm": true},
        {"format_id": "storyboard", "vcodec": "none", "acodec": "none"}
    ]}));
    assert!(result.is_err());
}

#[test]
fn direct_mp4_uses_a_generic_downloadable_selector() {
    let request = AddRequest {
        url: "https://example.test/clip.mp4?token=one".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        max_height: Some(720),
        ..AddRequest::default()
    };
    assert_eq!(
        format_selector(&request, &MediaInfo::default()).unwrap(),
        "best[ext=mp4]/best"
    );
}

/// The analysis of a wiki file page: formats with audio, a video-only one and a "source" of
/// unknown codecs, under an address that ends in a media extension.
fn file_page_analysis() -> MediaInfo {
    media_info_from_json(&json!({"formats":[
        {"format_id":"0","ext":"webm","width":426,"height":178,"vcodec":"vp9","acodec":"opus"},
        {"format_id":"1","ext":"mov","width":640,"height":268,"vcodec":"mp4v","acodec":"none"},
        {"format_id":"2","ext":"webm","width":854,"height":358,"vcodec":"vp9","acodec":"opus"},
        {"format_id":"3","ext":"webm","width":1920,"height":804,"vcodec":"vp9","acodec":"opus"},
        {"format_id":"source","ext":"webm","width":2048,"height":858,"filesize":81781205}
    ]}))
    .unwrap()
}

fn selected_ids(request: &AddRequest, info: &MediaInfo) -> Vec<String> {
    selected_formats(request, info)
        .into_iter()
        .map(|format| format.id.clone())
        .collect()
}

#[test]
fn a_page_address_ending_in_a_media_extension_keeps_the_height_limit() {
    let info = file_page_analysis();
    for container in [None, Some("mkv")] {
        let request = AddRequest {
            url: "https://commons.example/wiki/File:Spring.webm".into(),
            kind: DownloadKind::Video,
            container: container.map(str::to_string),
            max_height: Some(358),
            ..AddRequest::default()
        };
        assert_eq!(
            selected_ids(&request, &info),
            ["2"],
            "{container:?}: {}",
            format_selector(&request, &info).unwrap()
        );
    }
}

#[test]
fn a_height_limit_does_not_turn_a_source_with_audio_into_a_silent_video() {
    // The only MP4-compatible format at 358 p or below is video-only, and the formats with audio
    // are VP9 and Opus: MP4 cannot hold them, and the answer is to choose MKV.
    let request = AddRequest {
        url: "https://commons.example/wiki/File:Spring.webm".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        max_height: Some(358),
        ..AddRequest::default()
    };
    let error = format_selector(&request, &file_page_analysis()).unwrap_err();
    assert_eq!(
        crate::error_codes::code_of(&error),
        Some(crate::error_codes::MED_014),
        "{error:#}"
    );
}

/// The analysis of a source that offers an MP4 and a taller Ogg video and names no codecs.
fn mp4_and_ogg_analysis() -> MediaInfo {
    media_info_from_json(&json!({"title": "Film", "formats":[
        {"format_id":"0","ext":"mp4","width":320,"height":240},
        {"format_id":"1","ext":"ogv","width":400,"height":304}
    ]}))
    .unwrap()
}

fn video_request(container: &str, maximum: Option<u32>) -> AddRequest {
    AddRequest {
        url: "https://video.example/details/film".into(),
        kind: DownloadKind::Video,
        container: Some(container.into()),
        max_height: maximum,
        ..AddRequest::default()
    }
}

#[test]
fn an_mp4_download_takes_the_stream_mp4_can_hold_over_a_taller_one_it_cannot() {
    let info = mp4_and_ogg_analysis();
    for maximum in [None, Some(720)] {
        let request = video_request("mp4", maximum);
        assert_eq!(
            format_selector(&request, &info).unwrap(),
            "0",
            "{maximum:?}"
        );
        assert_eq!(selected_ids(&request, &info), ["0"], "{maximum:?}");
        validate_container_selection(&request, &info).unwrap();
    }
    // MKV holds any codec: the tool keeps choosing by size.
    assert_eq!(
        format_selector(&video_request("mkv", Some(720)), &info).unwrap(),
        "bestvideo[aspect_ratio<1][width<=720]/best[aspect_ratio<1][width<=720]\
         /bestvideo[height<=720]/best[height<=720]\
         /bestvideo[height<=?720]/best[height<=?720]"
    );
}

#[test]
fn a_source_with_only_streams_mp4_cannot_hold_is_refused_for_mp4_before_any_download() {
    let only_ogg = media_info_from_json(&json!({"formats":[
        {"format_id":"1","ext":"ogv","width":400,"height":304}
    ]}))
    .unwrap();
    let error = format_selector(&video_request("mp4", Some(720)), &only_ogg).unwrap_err();
    assert_eq!(
        crate::error_codes::code_of(&error),
        Some(crate::error_codes::MED_014),
        "{error:#}"
    );

    // Choosing the Ogg stream by hand for MP4 is refused the same way; the MP4 one is accepted.
    let both = mp4_and_ogg_analysis();
    let chosen = |id: &str| AddRequest {
        format_id: Some(id.into()),
        ..video_request("mp4", None)
    };
    let error = validate_container_selection(&chosen("1"), &both).unwrap_err();
    assert_eq!(
        crate::error_codes::code_of(&error),
        Some(crate::error_codes::MED_014),
        "{error:#}"
    );
    validate_container_selection(&chosen("0"), &both).unwrap();
}

#[test]
fn a_stream_known_to_fit_mp4_comes_before_a_taller_one_nothing_is_known_about() {
    let request = video_request("mp4", None);
    let with_a_known_fit = media_info_from_json(&json!({"formats":[
        {"format_id":"open","width":1280,"height":720},
        {"format_id":"known","ext":"mp4","vcodec":"avc1.64001e","acodec":"mp4a.40.2","height":480}
    ]}))
    .unwrap();
    assert_eq!(selected_ids(&request, &with_a_known_fit), ["known"]);

    // Where nothing is known to fit, the stream nothing is known about is still taken.
    let nothing_known = media_info_from_json(&json!({"formats":[
        {"format_id":"open","width":1280,"height":720},
        {"format_id":"small","height":360}
    ]}))
    .unwrap();
    assert_eq!(selected_ids(&request, &nothing_known), ["open"]);

    // The same order picks the audio.
    let with_audio = |extra: Value| {
        let mut formats =
            vec![json!({"format_id":"v","ext":"mp4","vcodec":"avc1","acodec":"none","height":480})];
        formats.extend(extra.as_array().unwrap().iter().cloned());
        media_info_from_json(&json!({ "formats": formats })).unwrap()
    };
    let both = with_audio(json!([
        {"format_id":"a-aac","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2"},
        {"format_id":"a-open","vcodec":"none"}
    ]));
    assert_eq!(selected_ids(&request, &both), ["v", "a-aac"]);
    let only_open = with_audio(json!([{"format_id":"a-open","vcodec":"none"}]));
    assert_eq!(selected_ids(&request, &only_open), ["v", "a-open"]);

    // And a video that goes with a separate audio track.
    let taller_open = with_audio(json!([
        {"format_id":"v-open","vcodec":null,"acodec":"none","height":720},
        {"format_id":"a-aac","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2"}
    ]));
    assert_eq!(selected_ids(&request, &taller_open), ["v", "a-aac"]);
    assert_eq!(best_mp4_video(&request, &taller_open).unwrap().id, "v");
}

/// The analysis of a source that offers H.264 up to 1080p, VP9 and AV1 up to 2160p, AAC and
/// Opus audio, and one ready-made format.
pub(crate) fn mixed_codec_analysis() -> MediaInfo {
    let mut formats = vec![
        json!({"format_id":"140","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","language":"en"}),
        json!({"format_id":"251","ext":"webm","vcodec":"none","acodec":"opus","language":"en"}),
        json!({"format_id":"18","ext":"mp4","width":640,"height":360,"fps":30,
               "vcodec":"avc1.42001E","acodec":"mp4a.40.2"}),
    ];
    for (height, avc, vp9, av1) in [
        (360, Some("134"), "243", "396"),
        (720, Some("136"), "247", "398"),
        (1080, Some("137"), "248", "399"),
        (2160, None, "313", "401"),
    ] {
        let mut add = |id: &str, extension: &str, codec: &str| {
            formats.push(
                json!({"format_id":id,"ext":extension,"width":height * 16 / 9,
                "height":height,"fps":30,"vcodec":codec,"acodec":"none"}),
            );
        };
        if let Some(id) = avc {
            add(id, "mp4", "avc1.640028");
        }
        add(vp9, "webm", "vp9");
        add(av1, "mp4", "av01.0.12M.08");
    }
    media_info_from_json(&json!({"title": "Film", "formats": formats})).unwrap()
}

fn refusal(request: &AddRequest, info: &MediaInfo) -> Option<crate::error_codes::Code> {
    format_selector(request, info)
        .and_then(|_| validate_container_selection(request, info))
        .err()
        .and_then(|error| crate::error_codes::code_of(&error))
}

#[test]
fn every_quality_is_accepted_for_mp4_or_for_the_mkv_it_needs() {
    let info = mixed_codec_analysis();
    let videos = info.formats.iter().filter(|format| format.height.is_some());
    for format in videos {
        let mut request = AddRequest {
            video_format_id: Some(format.id.clone()),
            exact_height: format.height,
            ..video_request("mp4", format.height)
        };
        let vp9 = format.video_codec.as_deref() == Some("vp9");
        assert_eq!(needs_mkv(&request, &info), vp9, "{}", format.id);
        if vp9 {
            request.container = Some("mkv".into());
            assert!(!needs_mkv(&request, &info), "{}", format.id);
        }
        assert_eq!(refusal(&request, &info), None, "{}", format.id);
        assert_eq!(selected_ids(&request, &info)[0], format.id);
    }
}

#[test]
fn an_opus_track_beside_a_video_that_fits_mp4_needs_mkv() {
    let info = mixed_codec_analysis();
    for (audio, expected) in [("140", false), ("251", true)] {
        let single = AddRequest {
            video_format_id: Some("137".into()),
            exact_height: Some(1080),
            audio_format_id: Some(audio.into()),
            ..video_request("mp4", Some(1080))
        };
        assert_eq!(needs_mkv(&single, &info), expected, "{audio}");
    }
    let both = AddRequest {
        audio_tracks: ["140", "251"]
            .map(|id| AudioSelection {
                id: id.into(),
                language: None,
            })
            .into(),
        ..video_request("mp4", None)
    };
    assert!(needs_mkv(&both, &info));
}

#[test]
fn the_automatic_quality_needs_mkv_only_where_mp4_can_hold_nothing() {
    let mut info = mixed_codec_analysis();
    for (maximum, chosen) in [
        (None, ["401", "140"]),
        (Some(1080), ["399", "140"]),
        (Some(720), ["398", "140"]),
    ] {
        let request = video_request("mp4", maximum);
        assert!(!needs_mkv(&request, &info), "{maximum:?}");
        assert_eq!(selected_ids(&request, &info), chosen, "{maximum:?}");
    }
    info.formats
        .retain(|format| ["248", "251", "313"].contains(&format.id.as_str()));
    let request = video_request("mp4", None);
    assert_eq!(refusal(&request, &info), Some(crate::error_codes::MED_014));
    assert!(needs_mkv(&request, &info));
    // Nothing to download is not a matter of the container.
    assert!(!needs_mkv(&request, &MediaInfo::default()));
    let gone = AddRequest {
        video_format_id: Some("137".into()),
        ..request
    };
    assert!(!needs_mkv(&gone, &info));
}

#[test]
fn a_request_that_names_mp4_is_refused_and_not_saved_in_another_container() {
    let info = mixed_codec_analysis();
    let named = |format: &str| AddRequest {
        format_id: Some(format.into()),
        ..video_request("mp4", None)
    };
    assert_eq!(
        refusal(&named("313"), &info),
        Some(crate::error_codes::MED_014)
    );
    assert_eq!(refusal(&named("18"), &info), None);
}

#[test]
fn only_mp4_limits_the_codecs_a_format_may_carry() {
    let format = |extension: &str, video: Option<&str>, audio: Option<&str>| MediaFormat {
        extension: extension.into(),
        video_codec: video.map(Into::into),
        audio_codec: audio.map(Into::into),
        ..MediaFormat::default()
    };
    let unnamed_ogg = format("ogv", None, None);
    let unnamed_webm = format("WebM", None, Some("opus"));
    let unnamed_mp4 = format("mp4", None, None);
    let unnamed_other = format("", None, None);
    let vp9 = format("webm", Some("vp9"), Some("none"));
    let avc = format("mp4", Some("avc1"), Some("none"));
    for (container, expected) in [(Some("mp4"), false), (Some("mkv"), true), (None, true)] {
        assert_eq!(format_fits_container(&unnamed_ogg, container), expected);
        assert_eq!(format_fits_container(&unnamed_webm, container), expected);
        assert_eq!(format_fits_container(&vp9, container), expected);
    }
    for container in [Some("mp4"), Some("mkv"), None] {
        assert!(format_fits_container(&unnamed_mp4, container));
        assert!(format_fits_container(&unnamed_other, container));
        assert!(format_fits_container(&avc, container));
    }
}

#[test]
fn a_file_the_analysis_lists_once_is_still_downloaded_as_it_is() {
    let info = media_info_from_json(&json!({"formats":[{"format_id":"0","ext":"mp4"}]})).unwrap();
    let request = AddRequest {
        url: "https://media.example/clip.mp4".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        max_height: Some(720),
        ..AddRequest::default()
    };
    assert_eq!(
        format_selector(&request, &info).unwrap(),
        "best[ext=mp4]/best"
    );
}

#[test]
fn a_format_without_a_height_is_taken_under_a_limit_only_when_no_known_height_fits() {
    let info = media_info_from_json(&json!({"formats":[
        {"format_id":"unknown","ext":"mp4","vcodec":"avc1","acodec":"aac"},
        {"format_id":"known","ext":"mp4","height":360,"vcodec":"avc1","acodec":"aac"}
    ]}))
    .unwrap();
    let request = |maximum| AddRequest {
        url: "https://video.example/watch/1".into(),
        kind: DownloadKind::Video,
        max_height: Some(maximum),
        ..AddRequest::default()
    };
    assert_eq!(selected_ids(&request(480), &info), ["known"]);
    assert_eq!(selected_ids(&request(240), &info), ["unknown"]);
}

#[test]
fn the_strict_height_filters_come_before_the_loose_ones_in_the_selector() {
    // yt-dlp takes the first alternative of `a/b` that matches a format, so the order is what
    // keeps a format without a height behind every format with one. The app's own selection
    // model sorts unknown heights last whatever the order.
    let request = AddRequest {
        url: "https://video.example/watch/1".into(),
        kind: DownloadKind::Video,
        max_height: Some(480),
        ..AddRequest::default()
    };
    let with_audio = media_info_from_json(&json!({"formats":[
        {"format_id":"a","ext":"mp4","height":360,"vcodec":"avc1","acodec":"aac"}
    ]}))
    .unwrap();
    assert_eq!(
        format_selector(&request, &with_audio).unwrap(),
        "bestvideo[aspect_ratio<1][width<=480]+bestaudio/best[aspect_ratio<1][width<=480]/\
         bestvideo[height<=480]+bestaudio/best[height<=480]/\
         bestvideo[height<=?480]+bestaudio/best[height<=?480]"
    );
    let silent = media_info_from_json(&json!({"formats":[
        {"format_id":"v","ext":"mp4","height":360,"vcodec":"avc1","acodec":"none"}
    ]}))
    .unwrap();
    assert_eq!(
        format_selector(&request, &silent).unwrap(),
        "bestvideo[aspect_ratio<1][width<=480]/best[aspect_ratio<1][width<=480]/\
         bestvideo[height<=480]/best[height<=480]/bestvideo[height<=?480]/best[height<=?480]"
    );
}

#[test]
fn a_video_above_the_limit_is_reported_with_its_height() {
    let request = AddRequest {
        kind: DownloadKind::Video,
        max_height: Some(358),
        ..AddRequest::default()
    };
    let probe = json!({"streams":[
        {"codec_type":"video","codec_name":"vp9","height":858},
        {"codec_type":"audio","codec_name":"opus"}
    ],"format":{"duration":"10"}});
    let error = validate_probe(&probe, &request, &MediaInfo::default())
        .unwrap_err()
        .to_string();
    assert!(error.contains("858") && error.contains("358"), "{error}");
}

#[test]
fn unicode_audio_format_id_is_selected_without_rewriting() {
    let id = "audio_1-Türkçe_Ses";
    let info = media_info_from_json(&json!({"formats": [
        {"format_id":"video","height":720,"vcodec":"h264","acodec":"none"},
        {"format_id":id,"vcodec":"none","acodec":"aac","language":"tr"}
    ]}))
    .unwrap();
    let request = AddRequest {
        kind: DownloadKind::Video,
        video_format_id: Some("video".into()),
        audio_tracks: vec![AudioSelection {
            id: id.into(),
            language: Some("tr".into()),
        }],
        ..Default::default()
    };

    assert_eq!(
        format_selector(&request, &info).unwrap(),
        format!("video+{id}")
    );
    assert!(validate_format_id("audio+other", "id").is_err());
    assert!(validate_format_id("audio other", "id").is_err());
}

#[test]
fn track_choices_are_exact_and_missing_choices_never_fall_back() {
    let info = media_info_from_json(&json!({"formats":[
            {"format_id":"v360","height":360,"vcodec":"h264","acodec":"none"},
            {"format_id":"v720","height":720,"vcodec":"h264","acodec":"none"},
            {"format_id":"tr-a","vcodec":"none","acodec":"aac","language":"tr"},
            {"format_id":"en-a","vcodec":"none","acodec":"aac","language":"en"}
        ],"subtitles":{"tr":[{"ext":"vtt"}]},"automatic_captions":{"en":[{"ext":"vtt"}]}}))
    .unwrap();
    let mut request = AddRequest {
        kind: DownloadKind::Video,
        exact_height: Some(720),
        audio_format_id: Some("tr-a".into()),
        audio_language: Some("tr".into()),
        subtitle_languages: vec!["tr".into()],
        subtitle_mode: Some("manual".into()),
        ..AddRequest::default()
    };
    assert_eq!(
        format_selector(&request, &info).unwrap(),
        "bestvideo[height=720]+tr-a"
    );
    request.exact_height = Some(1080);
    assert!(format_selector(&request, &info).is_err());
    request.exact_height = Some(720);
    request.audio_language = Some("en".into());
    assert!(validate_track_selection(&request, &info).is_err());
    request.audio_language = Some("tr".into());
    request.subtitle_mode = Some("automatic".into());
    assert!(validate_track_selection(&request, &info).is_err());
    request.subtitle_mode = None;
    request.subtitle_languages = vec!["all".into()];
    assert!(validate_track_selection(&request, &info).is_ok());
    request.subtitle_mode = Some("manual".into());
    assert!(validate_track_selection(&request, &info).is_err());
    request.subtitle_languages = vec!["tr".into()];
    let mut probe = json!({"streams":[{"codec_type":"video","codec_name":"h264","height":720},{"codec_type":"audio","codec_name":"aac","tags":{"language":"tur"}},{"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"tur"}}],"format":{"duration":"2"}});
    assert!(validate_probe(&probe, &request, &info).is_ok());
    probe["streams"][1]["tags"]["language"] = json!("eng");
    assert!(validate_probe(&probe, &request, &info).is_err());
    probe["streams"][1]["tags"]["language"] = json!("tur");
    probe["streams"][0]["height"] = json!(360);
    assert!(validate_probe(&probe, &request, &info).is_err());
}

#[test]
fn single_video_request_rejects_a_page_of_trailers_and_promotions() {
    let info = MediaInfo {
        playlist_count: Some(6),
        ..MediaInfo::default()
    };
    assert!(validate_single_selection(&info, false).is_err());
    assert!(validate_single_selection(&info, true).is_ok());
}

#[test]
fn direct_media_audio_uses_best_before_ffmpeg_extraction() {
    let request = AddRequest {
        url: "https://example.test/clip.mkv".into(),
        kind: DownloadKind::Audio,
        audio_format: Some("m4a".into()),
        ..AddRequest::default()
    };
    assert_eq!(
        format_selector(&request, &MediaInfo::default()).unwrap(),
        "best"
    );
}

#[test]
fn direct_media_detection_ignores_query_and_is_case_insensitive() {
    assert!(direct_media_url(
        "https://example.test/CLIP.MP4?quality=720"
    ));
    assert!(!direct_media_url("https://example.test/live.m3u8"));
    assert!(!direct_media_url("https://example.test/live.mpd"));
    assert!(!direct_media_url("https://example.test/watch?id=clip.mp4"));
}

#[test]
fn streaming_manifests_keep_the_requested_resolution_and_codec_policy() {
    let info = media_info_from_json(&json!({"formats":[
        {"format_id":"v360","height":360,"vcodec":"h264","acodec":"none"},
        {"format_id":"v720-vp9","height":720,"vcodec":"vp9","acodec":"none"},
        {"format_id":"audio-aac","vcodec":"none","acodec":"aac"}
    ]}))
    .unwrap();
    for extension in ["m3u8", "mpd"] {
        let request = AddRequest {
            url: format!("https://example.test/master.{extension}"),
            kind: DownloadKind::Video,
            container: Some("mp4".into()),
            max_height: Some(360),
            ..AddRequest::default()
        };
        assert_eq!(format_selector(&request, &info).unwrap(), "v360+audio-aac");
    }
}

#[test]
fn exact_mp4_height_does_not_select_an_incompatible_higher_ranked_codec() {
    let info = media_info_from_json(&json!({"formats":[
        {"format_id":"h264-360","height":360,"vcodec":"h264","acodec":"none"},
        {"format_id":"vp9-720","height":720,"vcodec":"vp9","acodec":"none"},
        {"format_id":"audio-aac","vcodec":"none","acodec":"aac"}
    ]}))
    .unwrap();
    let incompatible = AddRequest {
        url: "https://example.test/master.mpd".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        exact_height: Some(720),
        ..Default::default()
    };
    assert!(format_selector(&incompatible, &info).is_err());
    let compatible = AddRequest {
        exact_height: Some(360),
        ..incompatible
    };
    assert_eq!(
        format_selector(&compatible, &info).unwrap(),
        "h264-360+audio-aac"
    );
}

#[test]
fn unknown_hls_audio_codec_is_preserved_and_verified_before_publication() {
    let info = media_info_from_json(&json!({"formats":[
        {"format_id":"video","height":360,"vcodec":"mp4v.20.9","acodec":"none"},
        {"format_id":"audio-Original","vcodec":"none","ext":"mp4"}
    ]}))
    .unwrap();
    let request = AddRequest {
        url: "https://example.test/master.m3u8".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        expected_audio: Some(true),
        ..Default::default()
    };
    assert_eq!(
        format_selector(&request, &info).unwrap(),
        "video+audio-Original"
    );
    validate_container_selection(&request, &info).unwrap();
    let mut probe = json!({"streams":[
            {"codec_type":"video","codec_name":"mpeg4","height":360},
            {"codec_type":"audio","codec_name":"aac"}
        ],"format":{"duration":"2.0"}});
    validate_probe(&probe, &request, &info).unwrap();
    probe["streams"][1]["codec_name"] = json!("opus");
    assert!(validate_probe(&probe, &request, &info).is_err());
    probe["streams"].as_array_mut().unwrap().pop();
    assert!(validate_probe(&probe, &request, &info).is_err());
}

#[test]
fn explicit_audio_tracks_allow_provisional_video_audio_metadata() {
    let info = media_info_from_json(&json!({"formats":[
        {"format_id":"video","height":180,"vcodec":"unknown"},
        {"format_id":"audio-tr","vcodec":"none","language":"tr"}
    ]}))
    .unwrap();
    let request = AddRequest {
        kind: DownloadKind::Video,
        video_format_id: Some("video".into()),
        audio_tracks: vec![AudioSelection {
            id: "audio-tr".into(),
            language: Some("tr".into()),
        }],
        expected_audio: Some(true),
        ..Default::default()
    };

    assert_eq!(format_selector(&request, &info).unwrap(), "video+audio-tr");
}

#[test]
fn web_video_mp4_policy_never_falls_back_to_silent_transcoding() {
    let request = AddRequest {
        url: "https://example.test/watch/123".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        max_height: Some(720),
        ..AddRequest::default()
    };
    let incompatible = media_info_from_json(&json!({"formats":[
        {"format_id":"vp9","height":720,"vcodec":"vp9","acodec":"none"},
        {"format_id":"opus","vcodec":"none","acodec":"opus"}
    ]}))
    .unwrap();
    assert!(format_selector(&request, &incompatible).is_err());
}

#[test]
fn dolby_codec_names_from_the_extractor_match_the_probed_output() {
    // yt-dlp reports RFC 6381 names from HLS/DASH manifests; FFprobe names the same streams
    // ac3, eac3 and hevc, and both spellings must pass the MP4 policy and the output check.
    assert!(mp4_audio_codec("ec-3") && mp4_audio_codec("ac-3") && mp4_audio_codec("eac3"));
    assert!(mp4_video_codec("dvh1.05.06") && mp4_video_codec("dvhe.08.07"));
    assert!(codec_equivalent("ec-3", "eac3"));
    assert!(codec_equivalent("ac-3", "ac3"));
    assert!(codec_equivalent("dvh1.05.06", "hevc"));
    assert!(!codec_equivalent("ec-3", "ac3"));
}

#[test]
fn yt_dlp_policy_disables_user_configuration_and_plugins() {
    let parent = std::env::temp_dir().join(format!("ssdownload-policy-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&parent).unwrap();
    let plugins = PluginLease::create_in(&parent).unwrap();
    let folder = plugins.folder().unwrap().to_string_lossy().into_owned();
    let arguments = common_args(
        Path::new(r"C:\tools\deno.exe"),
        Path::new(r"C:\tools\ffmpeg.exe"),
        Some(Path::new(&folder)),
        false,
    );
    assert!(arguments
        .windows(2)
        .any(|pair| pair == ["--ignore-config", "--no-plugin-dirs"]));
    // `--no-plugin-dirs` clears the user's and the tool's default folders; the only folder added
    // back afterwards is the application's own lease, never "default".
    let cleared = arguments
        .iter()
        .position(|argument| argument == "--no-plugin-dirs")
        .unwrap();
    let added = arguments
        .iter()
        .enumerate()
        .filter(|(_, argument)| *argument == "--plugin-dirs")
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    assert_eq!(added.len(), 1, "{arguments:?}");
    assert!(added[0] > cleared, "{arguments:?}");
    assert_eq!(arguments[added[0] + 1], folder);
    assert!(!arguments.iter().any(|argument| argument == "default"));
    drop(plugins);
    fs::remove_dir_all(parent).unwrap();
    assert!(arguments.contains(&"--no-exec".into()));
    assert!(arguments
        .windows(2)
        .any(|pair| pair == ["--encoding", "utf-8"]));
    assert!(arguments.contains(&"--no-playlist".into()));
    assert!(arguments.contains(&"--config-locations".into()));
    assert!(arguments.contains(&"-".into()));
}

#[test]
fn yt_dlp_is_not_started_when_it_cannot_start_ffmpeg_ffprobe_or_deno() {
    // The paths are canonical and reach yt-dlp as they are, so the verbatim prefix counts toward
    // the 259 UTF-16 units a program may start from.
    let path = |units: usize, name: &str| {
        let folder = units - r"\\?\C:\".len() - 1 - name.len();
        PathBuf::from(format!(r"\\?\C:\{}\{name}", "t".repeat(folder)))
    };
    let start = |deno: &Path, ffmpeg: &Path, ffprobe: &Path| {
        ensure_helpers_startable(deno, ffmpeg, ffprobe)
            .map_err(|error| crate::error_codes::code_of(&error).map(|code| code.to_string()))
    };
    let refused = Err(Some("SSD-TOL-005".to_string()));
    let at = |units: [usize; 3]| {
        start(
            &path(units[0], "deno.exe"),
            &path(units[1], "ffmpeg.exe"),
            &path(units[2], "ffprobe.exe"),
        )
    };
    assert_eq!(at([259, 259, 259]), Ok(()));
    assert_eq!(at([260, 259, 259]), refused);
    assert_eq!(at([259, 260, 259]), refused);
    assert_eq!(at([259, 259, 260]), refused);

    // A character outside the Basic Multilingual Plane is two units.
    let astral =
        |path: PathBuf| PathBuf::from(path.to_string_lossy().replacen('t', "\u{1D11E}", 1));
    assert_eq!(
        start(
            &path(259, "deno.exe"),
            &path(259, "ffmpeg.exe"),
            &astral(path(259, "ffprobe.exe")),
        ),
        refused
    );
}

#[test]
fn a_file_must_hold_the_container_its_extension_names() {
    // The format names are what ffprobe reports for these containers.
    const MP4_FAMILY: &str = "mov,mp4,m4a,3gp,3g2,mj2";
    let check = |format_name: &str, file: &str| {
        validate_container(
            &json!({"format": {"format_name": format_name}}),
            Path::new(file),
        )
    };
    for (format_name, file) in [
        (MP4_FAMILY, "media.mp4"),
        (MP4_FAMILY, "media.M4A"),
        (MP4_FAMILY, "media.mov"),
        ("matroska,webm", "media.mkv"),
        ("matroska,webm", "media.webm"),
        ("mpegts", "media.ts"),
        ("mp3", "song.mp3"),
        ("ogg", "song.opus"),
        ("flac", "song.flac"),
        // An extension the app does not write is not judged.
        ("mpegts", "media.bin"),
        ("mpegts", "media"),
    ] {
        check(format_name, file).unwrap_or_else(|error| panic!("{format_name} in {file}: {error}"));
    }
    for (format_name, file) in [
        ("mpegts", "media.mp4"),
        ("mpegts", "media.m4a"),
        ("matroska,webm", "media.mp4"),
        (MP4_FAMILY, "media.mkv"),
        (MP4_FAMILY, "media.webm"),
        ("mp3", "media.mp4"),
    ] {
        let error = check(format_name, file).expect_err(&format!("{format_name} in {file}"));
        let message = error.to_string();
        assert!(
            message.contains(format_name)
                && message.contains(&format!(".{}", file.rsplit('.').next().unwrap())),
            "{message}"
        );
    }
    // Without a format name there is nothing to judge.
    validate_container(&json!({"format": {}}), Path::new("media.mp4")).unwrap();
}

#[test]
fn a_relayed_raw_file_is_placed_without_the_media_tools() {
    let root = std::env::temp_dir().join(format!("ssdownload-placed-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    // The tools folder is empty: the profile has no media components.
    let paths = AppPaths {
        base_dir: root.clone(),
        database: root.join("queue.sqlite3"),
        tools_dir: root.join("tools"),
        download_dir: root.join("Downloads"),
    };
    let request = |kind| AddRequest {
        kind,
        ..AddRequest::default()
    };
    let control = TransferControl::default();
    let source = root.join("stream-0");
    let relayed = b"bytes the page served".to_vec();

    fs::write(&source, &relayed).unwrap();
    let output = root.join("archive.zip");
    place_browser_file(
        &paths,
        &request(DownloadKind::File),
        &source,
        &output,
        &control,
    )
    .unwrap();
    assert_eq!(fs::read(&output).unwrap(), relayed);
    assert!(!source.exists());

    // A media job needs ffprobe to read the container of what was relayed.
    fs::write(&source, &relayed).unwrap();
    let error = place_browser_file(
        &paths,
        &request(DownloadKind::Video),
        &source,
        &root.join("clip.mp4"),
        &control,
    )
    .unwrap_err();
    assert_eq!(
        crate::error_codes::code_of(&error),
        Some(crate::error_codes::TOL_001)
    );
    assert!(source.exists());
    let _ = fs::remove_dir_all(&root);
}

/// FFmpeg is stopped while it copies the relayed file into its container: the half-written copy
/// is removed and the relayed file stays for the next try. The tools are scripts that behave as
/// the real ones do here: `ffprobe` names an MPEG-TS file, `ffmpeg` starts its output and goes on.
#[test]
fn a_stop_while_a_relayed_file_is_copied_into_its_container_leaves_no_staged_file() {
    let root = std::env::temp_dir().join(format!("ssdownload-remux-stop-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let ffprobe = root.join("ffprobe.cmd");
    fs::write(&ffprobe, "@echo off\r\necho mpegts\r\n").unwrap();
    let ffmpeg = root.join("ffmpeg.cmd");
    fs::write(
        &ffmpeg,
        "@echo off\r\n\
         for %%a in (%*) do set \"last=%%~a\"\r\n\
         echo partial> \"%last%\"\r\n\
         ping -n 60 127.0.0.1 > nul\r\n",
    )
    .unwrap();
    let tools = tools::VerifiedTools::staged("yt-dlp".into(), "deno".into(), ffmpeg, ffprobe);
    let source = root.join("stream-0");
    fs::write(&source, b"relayed bytes").unwrap();
    let output = root.join("clip.mp4");
    let control = TransferControl::default();
    let staged = || {
        fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".browser-mux-")
            })
            .count()
    };

    let outcome = thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while staged() == 0 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            control.cancel();
        });
        remux_into_container(&tools, &source, &output, "mp4", &control)
    });

    assert!(outcome.is_err(), "the copy was stopped");
    assert_eq!(staged(), 0, "the half-written copy stayed");
    assert!(source.exists() && !output.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn media_publication_moves_only_the_final_file_out_of_private_workspace() {
    let root = std::env::temp_dir().join(format!("ssdownload-media-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let output = root.join("chosen-name");
    let request = AddRequest {
        url: "https://example.test/clip.mp4".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        ..AddRequest::default()
    };
    let plan = OutputPlan::new(&output, &request, None).unwrap();
    let staged = plan.workspace.join("media.mp4");
    fs::write(&staged, b"test media").unwrap();

    let published = plan
        .publish(
            &output,
            false,
            &HashSet::new(),
            &Default::default(),
            Some(&staged),
        )
        .unwrap();

    assert_eq!(published, root.join("chosen-name.mp4"));
    assert_eq!(fs::read(&published).unwrap(), b"test media");
    assert!(!plan.workspace.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_download_without_a_name_is_saved_under_its_title_and_never_over_a_file() {
    let folder = crate::test_http::TempDir::new("media-title");
    let root = folder.0.clone();
    let output = root.join("watch");
    let request = AddRequest {
        url: "https://video.example/watch?v=1".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        ..AddRequest::default()
    };
    let info = MediaInfo {
        title: "Real Title".into(),
        extractor: "Generic".into(),
        ..MediaInfo::default()
    };
    let save = |output: &Path, name_in_request: Option<&str>| {
        let request = AddRequest {
            filename: name_in_request.map(Into::into),
            ..request.clone()
        };
        let plan = OutputPlan::new(output, &request, None).unwrap();
        let staged = plan.workspace.join("media.mp4");
        fs::write(&staged, b"test media").unwrap();
        plan.publish(
            &published_output(output, &request, &info),
            false,
            &HashSet::new(),
            &Default::default(),
            Some(&staged),
        )
        .unwrap()
    };

    assert_eq!(save(&output, None), root.join("Real Title.mp4"));
    assert_eq!(
        save(&output, None),
        root.join("Real Title (1).mp4"),
        "the file of the first download is not overwritten"
    );
    assert_eq!(
        fs::read(root.join("Real Title.mp4")).unwrap(),
        b"test media"
    );
    // A request that carries a name is published under it, whatever the title says.
    assert_eq!(
        save(&root.join("chosen"), Some("chosen.mp4")),
        root.join("chosen.mp4")
    );
}

fn source_evidence() -> MediaSourceEvidence {
    MediaSourceEvidence {
        selection: "selection".into(),
        request_context_sha256: "context".into(),
        live: false,
        items: Vec::new(),
    }
}

/// A job folder after an attempt that failed before its source was known: only the files
/// `OutputPlan::new` writes first.
fn folder_of_an_early_failure(request: &AddRequest) -> (PathBuf, PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("ssdownload-media-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let output = root.join("film");
    let plan = OutputPlan::new(&output, request, None).unwrap();
    let mut files = fs::read_dir(&plan.workspace)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    files.sort();
    assert_eq!(files, [".owner", ".request"]);
    (root, output, plan.workspace)
}

fn hls_request() -> AddRequest {
    AddRequest {
        url: "https://example.test/master.m3u8".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        ..AddRequest::default()
    }
}

#[test]
fn a_retry_that_finds_only_the_files_of_an_early_failure_starts_fresh() {
    let request = hls_request();
    let (root, output, _) = folder_of_an_early_failure(&request);
    let evidence = source_evidence();

    let plan = OutputPlan::new(&output, &request, Some(&evidence))
        .unwrap_or_else(|error| panic!("{error:#}"));

    let state = read_media_source_state(&plan.workspace).unwrap();
    assert_eq!(state.request, request_fingerprint(&request).unwrap());
    assert_eq!(state.evidence, evidence);
    // The next retry finds the record like any other.
    OutputPlan::new(&output, &request, Some(&evidence)).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_source_that_can_be_recorded_only_now_starts_the_unfinished_files_over() {
    // The first attempt could not read the list of segments and downloaded without a record.
    let request = hls_request();
    let (root, output, workspace) = folder_of_an_early_failure(&request);
    for (name, content) in [
        ("media.native-video.part", "segments"),
        ("media.native-video.part.next", "3 8"),
        ("media.f2.m4a.part", "fragments"),
        ("media.f2.m4a.ytdl", "the index of the tool"),
        ("media.f1.mp4", "a finished stream"),
    ] {
        fs::write(workspace.join(name), content).unwrap();
    }

    OutputPlan::new(&output, &request, Some(&source_evidence())).unwrap();

    let mut files = fs::read_dir(&workspace)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.starts_with('.'))
        .collect::<Vec<_>>();
    files.sort();
    assert_eq!(files, ["media.f1.mp4"]);
    let state = read_media_source_state(&workspace).unwrap();
    assert_eq!(state.evidence, source_evidence());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_playlist_goes_on_whatever_an_earlier_version_recorded_of_its_source() {
    let folder = crate::test_http::TempDir::new("playlist-source");
    let output = folder.0.join("list");
    let request = AddRequest {
        playlist: true,
        ..hls_request()
    };
    let plan = OutputPlan::new(&output, &request, Some(&source_evidence())).unwrap();
    fs::write(plan.workspace.join("001 - Clip.mp4"), b"finished").unwrap();
    fs::write(plan.workspace.join(MEDIA_PINNED_FILE), b"sealed").unwrap();

    assert!(load_pinned_source_for_request(&output, &request)
        .unwrap()
        .is_none());
    let plan = OutputPlan::new(&output, &request, None).unwrap_or_else(|error| panic!("{error:#}"));

    assert!(plan.workspace.join("001 - Clip.mp4").exists());
    assert!(!plan.workspace.join(MEDIA_PINNED_FILE).exists());
}

/// A list handed to the tool is dropped, and the tool asks the page for its entries again. With
/// the recorded source it may open local files, which the page could name by then.
#[test]
fn only_an_item_by_itself_is_given_to_the_tool_as_a_recorded_source() {
    let entry = |marker: &str| {
        json!({"id": "film", "webpage_url": FRAME, "duration": 4.0, "formats": [{
            "format_id": "hls", "url": marker, "protocol": "m3u8_native", "ext": "mp4",
            "vcodec": "avc1.64001f", "acodec": "mp4a.40.2",
        }]})
    };
    let list = json!({"_type": "playlist", "webpage_url": FRAME, "entries": [
        null, entry("ssdownload-pinned-manifest:0")
    ]});
    let folder = crate::test_http::TempDir::new("pinned-list");
    let plan = OutputPlan::new(&folder.0.join("film"), &hls_request(), None).unwrap();
    plan.install_pinned_source(&PinnedMediaSource {
        inspection: list,
        manifests: vec![PinnedManifest {
            marker: "ssdownload-pinned-manifest:0".into(),
            body: "#EXTM3U\n#EXTINF:2,\nhttps://cdn.example/0.ts\n#EXT-X-ENDLIST\n".into(),
        }],
        dash_formats: Vec::new(),
    })
    .unwrap();

    let lease = SourceInfoLease::from_pinned_workspace(&plan.workspace).unwrap();

    let document: Value = serde_json::from_slice(&fs::read(&lease.info_path).unwrap()).unwrap();
    assert_eq!(document["id"], "film");
    assert_eq!(document["entries"], Value::Null);
    assert_eq!(document["webpage_url"], Value::Null);

    // The entries of a playlist job are never recorded, however few there are.
    let server = crate::test_http::Server::start(crate::test_http::Config {
        documents: vec![crate::test_http::Document {
            path: "/film.m3u8".into(),
            status: 200,
            headers: vec!["Content-Type: application/vnd.apple.mpegurl".into()],
            body: b"#EXTM3U\n#EXTINF:2,\n0.ts\n#EXT-X-ENDLIST\n".to_vec(),
            unframed: false,
        }],
        ..crate::test_http::Config::default()
    });
    let list = json!({"_type": "playlist", "entries": [entry(&server.url("/film.m3u8"))]});
    let info = media_info_from_json(&list).unwrap();
    for (playlist, recorded) in [(false, true), (true, false)] {
        let request = AddRequest {
            url: server.url("/film.m3u8"),
            playlist,
            ..hls_request()
        };
        let capture = capture_media_source(
            &request,
            &list,
            &info,
            "hls",
            &TransferControl::default(),
            &NetworkGovernor::new(2),
        )
        .unwrap();
        assert_eq!(capture.pinned.is_some(), recorded, "playlist: {playlist}");
        assert_eq!(capture.evidence.is_some(), recorded, "playlist: {playlist}");
    }
}

#[test]
fn a_folder_whose_request_record_is_missing_is_refused_without_the_system_text() {
    // A crash after `.owner` was written and before `.request` was.
    let request = hls_request();
    for evidence in [None, Some(source_evidence())] {
        let (root, output, workspace) = folder_of_an_early_failure(&request);
        fs::remove_file(workspace.join(".request")).unwrap();

        let error = OutputPlan::new(&output, &request, evidence.as_ref())
            .err()
            .expect("nothing says whose files these are");

        let text = format!("{error:#}");
        assert!(
            text.contains("hangi indirmeye ait olduğu okunamadı"),
            "{text}"
        );
        assert!(!text.contains("os error"), "{text}");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn a_folder_of_another_download_is_not_taken_over_when_it_is_empty() {
    let (root, output, _) = folder_of_an_early_failure(&hls_request());
    let other = AddRequest {
        container: Some("mkv".into()),
        ..hls_request()
    };

    let error = OutputPlan::new(&output, &other, Some(&source_evidence()))
        .err()
        .expect("the folder belongs to another download");

    assert!(
        format!("{error:#}").contains("başka bir indirmeye ait"),
        "{error:#}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn published_name_keeps_dots_that_belong_to_the_title() {
    let extension = std::ffi::OsStr::new("mp4");
    assert_eq!(
        with_media_extension(Path::new(r"C:\d\Python 3.12 guide"), extension),
        PathBuf::from(r"C:\d\Python 3.12 guide.mp4")
    );
    assert_eq!(
        with_media_extension(Path::new(r"C:\d\Mr. Robot S01E02"), extension),
        PathBuf::from(r"C:\d\Mr. Robot S01E02.mp4")
    );
    // A name that already carries a container extension is retargeted, not doubled.
    assert_eq!(
        with_media_extension(Path::new(r"C:\d\clip.WEBM"), extension),
        PathBuf::from(r"C:\d\clip.mp4")
    );
    assert_eq!(
        without_media_extension(Path::new(r"C:\d\Vol. 2 best of")),
        PathBuf::from(r"C:\d\Vol. 2 best of")
    );
    assert_eq!(
        without_media_extension(Path::new(r"C:\d\list.m3u8")),
        PathBuf::from(r"C:\d\list")
    );

    let root = std::env::temp_dir().join(format!("ssdownload-media-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let output = root.join("Python 3.12 guide");
    let request = AddRequest {
        url: "https://example.test/watch".into(),
        kind: DownloadKind::Video,
        ..AddRequest::default()
    };
    let plan = OutputPlan::new(&output, &request, None).unwrap();
    let staged = plan.workspace.join("media.mkv");
    fs::write(&staged, b"test media").unwrap();
    let published = plan
        .publish(
            &output,
            false,
            &HashSet::new(),
            &Default::default(),
            Some(&staged),
        )
        .unwrap();
    assert_eq!(published, root.join("Python 3.12 guide.mkv"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_published_playlist_item_never_keeps_a_bidirectional_control_from_its_title() {
    let root = std::env::temp_dir().join(format!("ssdownload-media-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let output = root.join("list");
    let request = AddRequest {
        url: "https://example.test/playlist".into(),
        kind: DownloadKind::Video,
        playlist: true,
        ..AddRequest::default()
    };
    let plan = OutputPlan::new(&output, &request, None).unwrap();
    let titled = plan.workspace.join("001 - invoice\u{202e}4pm.mp4");
    let plain = plan.workspace.join("002 - Second.mp4");
    fs::write(&titled, b"first").unwrap();
    fs::write(&plain, b"second").unwrap();
    let completed = HashSet::from([
        titled.canonicalize().unwrap(),
        plain.canonicalize().unwrap(),
    ]);

    let published = plan
        .publish(&output, true, &completed, &Default::default(), None)
        .unwrap();

    let mut names = fs::read_dir(&published)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["001 - invoice_4pm.mp4", "002 - Second.mp4"]);
    assert_eq!(
        fs::read(published.join("001 - invoice_4pm.mp4")).unwrap(),
        b"first"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn discarding_a_failed_playlist_attempt_keeps_workspace_state_and_finished_items() {
    let root =
        std::env::temp_dir().join(format!("ssdownload-playlist-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let output = root.join("list");
    let request = AddRequest {
        url: "https://example.test/playlist".into(),
        kind: DownloadKind::Video,
        playlist: true,
        ..AddRequest::default()
    };
    let plan = OutputPlan::new(&output, &request, None).unwrap();
    let finished = plan.workspace.join("001 - First.mp4");
    let partial = plan.workspace.join("002 - Second.mp4.part");
    let in_one_piece = plan.workspace.join("003 - Third.mp4.part");
    fs::write(&finished, b"done").unwrap();
    fs::write(&partial, b"partial").unwrap();
    fs::write(&in_one_piece, b"goes on").unwrap();
    // The tool reports the extended-length form of the workspace path.
    let keep = HashSet::from([finished.canonicalize().unwrap()]);

    let entries = BTreeSet::from(["003".to_owned()]);
    let (removed, bytes) = discard_attempt_outputs(&plan, &keep, &entries).unwrap();

    assert_eq!((removed, bytes), (1, 7));
    assert!(finished.exists() && in_one_piece.exists());
    assert!(!partial.exists());
    verify_workspace(&plan.workspace, &plan.owner).unwrap();
    assert!(plan.workspace.join(".request").exists());
    remove_workspace(&plan.workspace, &plan.owner).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_lost_fragment_discards_only_the_unfinished_stream() {
    let root =
        std::env::temp_dir().join(format!("ssdownload-stream-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let request = AddRequest {
        url: "https://example.test/master.m3u8".into(),
        kind: DownloadKind::Video,
        ..AddRequest::default()
    };
    let plan = OutputPlan::new(&root.join("film.mp4"), &request, None).unwrap();
    // The video stream finished in this attempt; the audio stream lost a fragment mid-chain.
    let video = plan.workspace.join("media.f2530.mp4");
    fs::write(&video, b"complete video").unwrap();
    let unfinished = [
        "media.faudio.mp4.part",
        "media.faudio.mp4.part-Frag7",
        "media.faudio.mp4.ytdl",
        "media.temp.mp4",
    ]
    .map(|name| plan.workspace.join(name));
    for path in &unfinished {
        fs::write(path, b"x").unwrap();
    }

    let (removed, _) = discard_attempt_outputs(&plan, &HashSet::new(), &BTreeSet::new()).unwrap();

    assert_eq!(removed, unfinished.len());
    assert!(video.exists());
    assert!(unfinished.iter().all(|path| !path.exists()));
    remove_workspace(&plan.workspace, &plan.owner).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn incomplete_playlist_cannot_be_published() {
    let root =
        std::env::temp_dir().join(format!("ssdownload-playlist-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let output = root.join("playlist");
    let request = AddRequest {
        url: "https://example.test/playlist".into(),
        kind: DownloadKind::Video,
        playlist: true,
        ..AddRequest::default()
    };
    let plan = OutputPlan::new(&output, &request, None).unwrap();

    assert!(plan
        .publish(&output, true, &HashSet::new(), &Default::default(), None)
        .is_err());
    assert!(!output.with_extension("").exists());
    assert!(plan.workspace.exists());
    remove_workspace(&plan.workspace, &plan.owner).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_capture_that_outlives_its_budget_reports_the_timeout_code() {
    let args = vec!["/C".into(), "ping -n 10 127.0.0.1 > nul".into()];
    let error = run_capture(
        Path::new("cmd.exe"),
        &args,
        b"",
        Duration::from_millis(300),
        &TransferControl::default(),
    )
    .err()
    .expect("the capture must time out");
    assert_eq!(
        crate::error_codes::code_of(&error),
        Some(crate::error_codes::MED_011)
    );
}

/// How long a test waits for something that happens however slow the machine is. Only a hang
/// reaches it.
const HANG_GUARD: Duration = Duration::from_secs(180);

/// PowerShell starts `ping` as a grandchild and records its process id in `pid_file`. The
/// owned job holds the whole tree, so ending the tool must end the grandchild as well. The path
/// reaches the script through the environment: PowerShell also ends a single-quoted string at a
/// typographic quote, which a user name in the temp path can hold. The grandchild pings for ten
/// minutes, longer than any machine takes to start PowerShell and read the file, and the job ends
/// it with the tool.
fn spawn_tool_with_grandchild(pid_file: &Path) -> (RunningDownload, u32) {
    let variable = format!("SSDOWNLOAD_TEST_PID_FILE_{}", uuid::Uuid::new_v4().simple());
    let script = format!(
        "$p = Start-Process -FilePath ping.exe -ArgumentList '-n','600','127.0.0.1' -WindowStyle Hidden -PassThru; \
         Set-Content -LiteralPath $env:{variable} -Value $p.Id; $p.WaitForExit()"
    );
    let args = vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        script,
    ];
    std::env::set_var(&variable, pid_file);
    let mut running =
        RunningDownload::spawn_with_proxy(Path::new("powershell.exe"), &args, b"", None).unwrap();
    std::env::remove_var(&variable);
    let recorded = || {
        fs::read_to_string(pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
    };
    let deadline = Instant::now() + HANG_GUARD;
    let pid = loop {
        if let Some(pid) = recorded() {
            break pid;
        }
        // The script records the id before it waits for the grandchild, so a tool that has ended
        // without it never will.
        if let Some(status) = running.child.try_wait().unwrap() {
            break recorded()
                .unwrap_or_else(|| panic!("the tool ended with {status} without a grandchild"));
        }
        assert!(
            Instant::now() < deadline,
            "the grandchild process never started"
        );
        thread::sleep(Duration::from_millis(50));
    };
    (running, pid)
}

fn process_is_running(pid: u32) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_TIMEOUT},
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    };
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return false;
    }
    let running = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
    unsafe { CloseHandle(handle) };
    running
}

fn assert_tool_tree_ended(grandchild: u32) {
    let deadline = Instant::now() + HANG_GUARD;
    while process_is_running(grandchild) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !process_is_running(grandchild),
        "the grandchild process {grandchild} outlived its tool"
    );
}

#[test]
fn cancellation_terminates_the_owned_media_process_tree() {
    let root = std::env::temp_dir().join(format!("ssdownload-tree-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let (mut running, grandchild) = spawn_tool_with_grandchild(&root.join("grandchild.pid"));
    assert!(process_is_running(grandchild));
    let control = TransferControl::default();
    control.cancel();

    let result = monitor_download(
        &mut running,
        &control,
        &mut |_| {},
        &mut HashSet::new(),
        &mut None,
        None,
    )
    .unwrap();

    assert!(matches!(result, MonitorOutcome::Cancelled));
    assert_tool_tree_ended(grandchild);
    drop(running);
    fs::remove_dir_all(&root).unwrap();
}

/// FFmpeg records a live stream into a `.part` file without a single progress line; the gauge
/// must read the size through the file while the writer still holds it open.
#[test]
fn live_gauge_measures_the_growing_part_file_while_it_is_open() {
    let root = std::env::temp_dir().join(format!("ssdownload-live-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("media.info.json"), vec![0u8; 500]).unwrap();
    let mut writer = File::create(root.join("media.mp4.part")).unwrap();
    writer.write_all(&vec![1u8; 4096]).unwrap();
    writer.flush().unwrap();

    let mut gauge = LiveRecordingGauge::new(&root);
    let start = Instant::now();
    let at = |millis| start + Duration::from_millis(millis);
    let first = gauge
        .sample(100, at(0))
        .expect("the first sample is immediate");
    assert_eq!(first.downloaded, 100 + 4096);
    assert_eq!(first.total, None);
    assert_eq!(first.phase_name, "downloading media");
    assert!(
        gauge.sample(100, at(500)).is_none(),
        "samples are at most once per second"
    );

    writer.write_all(&vec![1u8; 8192]).unwrap();
    writer.flush().unwrap();
    let second = gauge.sample(100, at(2000)).expect("a second has passed");
    assert_eq!(second.downloaded, 100 + 4096 + 8192);
    assert_eq!(
        second.speed, 4096,
        "8 KiB over the two seconds between the sizes"
    );

    // FFmpeg writes a segment every few seconds: a pause no longer than the last gap between
    // writes keeps the speed instead of dropping to zero.
    let quiet = gauge
        .sample(100, at(3000))
        .expect("another second has passed");
    assert_eq!(quiet.downloaded, 100 + 4096 + 8192);
    assert_eq!(quiet.speed, 4096);

    // A pause longer than that gap means the stream slowed: the speed falls.
    let slower = gauge.sample(100, at(6000)).expect("more time has passed");
    assert_eq!(slower.speed, 2048);

    // Far overdue: the recording has stopped growing.
    let stalled = gauge.sample(100, at(13000)).expect("more time has passed");
    assert_eq!(stalled.speed, 0);
    assert_eq!(stalled.downloaded, 100 + 4096 + 8192);

    drop(writer);
    fs::remove_dir_all(&root).unwrap();
}

/// "Finish and keep" ends the tool like a cancellation but reports its own outcome, so the
/// download keeps what was recorded instead of failing.
#[test]
fn a_finish_request_stops_the_tool_with_its_own_outcome() {
    let root = std::env::temp_dir().join(format!("ssdownload-tree-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let (mut running, grandchild) = spawn_tool_with_grandchild(&root.join("grandchild.pid"));
    assert!(process_is_running(grandchild));
    let control = TransferControl::default();
    control.finish_recording();
    assert!(
        !control.stop_requested(),
        "the kept file must still be verified, which a stop would refuse"
    );

    let result = monitor_download(
        &mut running,
        &control,
        &mut |_| {},
        &mut HashSet::new(),
        &mut None,
        None,
    )
    .unwrap();

    assert!(matches!(result, MonitorOutcome::Finished));
    assert_tool_tree_ended(grandchild);
    drop(running);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_finish_request_during_post_processing_keeps_the_file_the_tool_finishes() {
    let root = std::env::temp_dir().join(format!("ssdownload-live-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let finished = root.join("media.mp4");
    fs::write(&finished, b"merged").unwrap();
    let variable = format!("SSDOWNLOAD_TEST_FILE_{}", uuid::Uuid::new_v4().simple());
    let script = format!(
        "[Console]::Error.WriteLine('{POSTPROCESS_PREFIX}started'); \
         Start-Sleep -Milliseconds 1500; \
         [Console]::Error.WriteLine('{POSTPROCESS_PREFIX}finished'); \
         [Console]::Out.WriteLine('{FILE_PREFIX}' + $env:{variable})"
    );
    let args = vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        script,
    ];
    std::env::set_var(
        &variable,
        serde_json::to_string(&finished.to_string_lossy()).unwrap(),
    );
    let mut running =
        RunningDownload::spawn_with_proxy(Path::new("powershell.exe"), &args, b"", None).unwrap();
    std::env::remove_var(&variable);
    let control = TransferControl::default();
    let mut last_path = None;

    let result = monitor_download(
        &mut running,
        &control,
        &mut |update| {
            if update.processing {
                control.finish_recording();
            }
        },
        &mut HashSet::new(),
        &mut last_path,
        None,
    )
    .unwrap();

    assert!(control.finish_requested());
    assert!(
        matches!(result, MonitorOutcome::Exited(status) if status.success()),
        "the tool was stopped before it finished its file"
    );
    assert_eq!(last_path, Some(finished));
    drop(running);
    fs::remove_dir_all(&root).unwrap();
}

/// One run downloads every entry of a playlist, so an earlier entry's post-processing must not
/// disarm "Finish and keep" for the live entry that is recording after it.
#[test]
fn a_finish_request_stops_a_live_playlist_entry_after_an_earlier_entry_was_post_processed() {
    let root = std::env::temp_dir().join(format!("ssdownload-live-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("002.mp4.part"), b"recorded").unwrap();
    let script = format!(
        "[Console]::Error.WriteLine('{POSTPROCESS_PREFIX}started'); \
         [Console]::Error.WriteLine('{POSTPROCESS_PREFIX}finished'); \
         Start-Sleep -Seconds 20"
    );
    let args = vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        script,
    ];
    let mut running =
        RunningDownload::spawn_with_proxy(Path::new("powershell.exe"), &args, b"", None).unwrap();
    let control = TransferControl::default();
    let mut gauge = LiveRecordingGauge::new(&root);
    let mut post_processed = false;

    let result = monitor_download(
        &mut running,
        &control,
        &mut |update| {
            if update.processing {
                post_processed = true;
            } else if post_processed {
                control.finish_recording();
            }
        },
        &mut HashSet::new(),
        &mut None,
        Some(&mut gauge),
    )
    .unwrap();

    assert!(post_processed);
    assert!(
        matches!(result, MonitorOutcome::Finished),
        "the finish request was ignored"
    );
    drop(running);
    fs::remove_dir_all(&root).unwrap();
}

/// The beginning is recorded only where yt-dlp answered with formats that start there; a
/// site without them is recorded from now on.
#[test]
fn the_beginning_is_recorded_only_where_the_site_offers_it() {
    let offered = json!({"is_live": true, "formats": [
        {"format_id": "160p", "is_from_start": true},
        {"format_id": "audio", "is_from_start": true}
    ]});
    assert!(from_start_formats(&offered));
    let live_only = json!({"is_live": true, "formats": [{"format_id": "160p"}]});
    assert!(!from_start_formats(&live_only));
    let marked_false = json!({"formats": [{"format_id": "160p", "is_from_start": false}]});
    assert!(!from_start_formats(&marked_false));
    assert!(!from_start_formats(&json!({"title": "no formats"})));
}

#[test]
fn the_beginning_of_a_live_playlist_entry_is_recorded_where_the_site_offers_it() {
    let offered = json!({"_type": "playlist", "entries": [
        null,
        {"is_live": true, "formats": [{"format_id": "160p", "is_from_start": true}]}
    ]});
    assert!(from_start_formats(&offered));
    let live_only = json!({"_type": "playlist", "entries": [
        {"is_live": true, "formats": [{"format_id": "160p"}]}
    ]});
    assert!(!from_start_formats(&live_only));
}

/// A stopped recording keeps its `.part` outputs; the per-fragment pieces and empty files
/// are not media to keep.
#[test]
fn a_stopped_recording_keeps_only_its_part_outputs() {
    let root = std::env::temp_dir().join(format!("ssdownload-live-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("media.f140.m4a.part"), b"audio").unwrap();
    fs::write(root.join("media.f299.mp4.part"), b"video").unwrap();
    fs::write(root.join("media.f299.mp4.part-Frag7.part"), b"piece").unwrap();
    fs::write(root.join("media.f300.mp4.part"), b"").unwrap();
    fs::write(root.join("media.info.json"), b"{}").unwrap();
    fs::write(root.join("media.tr.vtt"), b"WEBVTT").unwrap();
    fs::write(root.join("media.temp.mp4"), b"unfinished").unwrap();

    let names = recorded_files(&root, false).unwrap();
    assert_eq!(names, ["media.f140.m4a.part", "media.f299.mp4.part"]);
    let parts = names.iter().map(|name| root.join(name)).collect::<Vec<_>>();
    let args = live_recording_remux_args(&parts, &root.join("media.mp4"), "mp4", Some(61.0333));
    let maps: Vec<&str> = args
        .windows(2)
        .filter(|pair| pair[0] == "-map")
        .map(|pair| pair[1].as_str())
        .collect();
    assert_eq!(
        maps,
        ["0:v?", "0:a?", "1:v?", "1:a?"],
        "timed metadata stays out"
    );
    assert_eq!(args.iter().filter(|arg| *arg == "-i").count(), 2);
    assert!(args.windows(2).any(|pair| pair == ["-c", "copy"]));
    assert!(args.windows(2).any(|pair| pair == ["-f", "mp4"]));
    assert!(
        args.windows(2).any(|pair| pair == ["-t", "61.033"]),
        "the cut-off final frame stays out"
    );
    let mkv = live_recording_remux_args(&parts, &root.join("media.mkv"), "mkv", None);
    assert!(mkv.windows(2).any(|pair| pair == ["-f", "matroska"]));
    assert!(!mkv.iter().any(|arg| arg == "-movflags"));
    assert!(!mkv.iter().any(|arg| arg == "-t"));
    fs::remove_dir_all(&root).unwrap();
}

/// A live job's monitor reports the recorded size even though the tool prints nothing.
#[test]
fn monitor_reports_live_recording_size_from_a_silent_process() {
    let root = std::env::temp_dir().join(format!("ssdownload-live-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("media.mp4.part"), vec![0u8; 2048]).unwrap();
    let args = vec!["/C".into(), "ping -n 10 127.0.0.1 > nul".into()];
    let mut running =
        RunningDownload::spawn_with_proxy(Path::new("cmd.exe"), &args, b"", None).unwrap();
    let control = TransferControl::default();
    control.cancel();
    let mut gauge = LiveRecordingGauge::new(&root);
    let mut reported = Vec::new();

    let result = monitor_download(
        &mut running,
        &control,
        &mut |update| reported.push(update.downloaded),
        &mut HashSet::new(),
        &mut None,
        Some(&mut gauge),
    )
    .unwrap();
    assert!(matches!(result, MonitorOutcome::Cancelled));
    assert_eq!(reported, vec![2048]);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn site_refusals_map_to_one_final_line_without_the_debug_trace() {
    let stderr = "[debug] Python 3.10.11 (OpenSSL 1.1.1t  7 Feb 2023)\n\
        [debug] Command-line config: ['--fragment-retries', '20']\n\
        [youtube] Extracting URL: https://example.test/watch\n\
        ERROR: [youtube] abc: Video unavailable. This video is not available in your country";
    assert!(site_access_blocked(stderr));
    assert!(!site_access_blocked(
        "ERROR: [generic] Requested format is not available. Use --list-formats"
    ));
    assert!(!site_access_blocked(
        "WARNING: Sign in to see more\nERROR: HTTP Error 404"
    ));
    let visible = non_debug_lines(stderr);
    assert!(!visible.contains("OpenSSL") && !visible.contains("--fragment-retries"));
    assert_eq!(
        final_error_text(&visible),
        "ERROR: [youtube] abc: Video unavailable. This video is not available in your country"
    );
    // A carriage return inside the tool's line separates its error from the progress text.
    assert_eq!(
        final_error_text(&non_debug_lines("ERROR: \r[download] Got error: gone\n")),
        "ERROR: \n[download] Got error: gone"
    );
}

/// The text of a failed verbose download as the tool wrote it, with the app's stage note.
const VERBOSE_DOWNLOAD_FAILURE: &str = "[debug] Command-line config: ['-v']\n\
    [download] Destination: media.f1.mp4\n\
    ERROR: unable to download video data: HTTP Error 404: Not Found\n\
    Traceback (most recent call last):\n  \
      File \"yt_dlp\\YoutubeDL.py\", line 3566, in process_info\n  \
      File \"yt_dlp\\YoutubeDL.py\", line 3319, in dl\n  \
      File \"yt_dlp\\downloader\\hls.py\", line 82, in real_download\n  \
      File \"yt_dlp\\networking\\_requests.py\", line 361, in _send\n\
    yt_dlp.networking.exceptions.HTTPError: HTTP Error 404: Not Found\n\
    [ssdownload-stage=manifest_child]";

#[test]
fn the_user_sees_the_final_error_line_of_a_failed_download_not_its_traceback() {
    let visible = non_debug_lines(VERBOSE_DOWNLOAD_FAILURE);
    assert_eq!(
        final_error_text(&visible),
        "ERROR: unable to download video data: HTTP Error 404: Not Found"
    );
    // The stage note still classifies the failure.
    let request = AddRequest {
        url: "https://cdn.example/master.m3u8".into(),
        ..AddRequest::default()
    };
    assert_eq!(classify_download_error(&visible, &request).0, "alt liste");
}

#[test]
fn a_run_that_crashed_without_an_error_line_gives_the_last_exception_of_its_traceback() {
    let crash = "Traceback (most recent call last):\n  \
          File \"yt_dlp\\YoutubeDL.py\", line 1700, in extract_info\n    \
            ie_result = ie.extract(url)\n  \
          File \"yt_dlp\\extractor\\common.py\", line 760, in extract\n    \
            return self._real_extract(url)\n\
        KeyError: 'formats'";
    assert_eq!(final_error_text(crash), "KeyError: 'formats'");
    // The progress lines before the crash are not the reason.
    assert_eq!(
        final_error_text(&format!(
            "[generic] Extracting URL: https://page.example/watch\n{crash}"
        )),
        "KeyError: 'formats'"
    );
    // Of chained tracebacks the last one is the exception the run ended with.
    assert_eq!(
        final_error_text(&format!(
            "{crash}\n\nDuring handling of the above exception, another exception occurred:\n\n\
             Traceback (most recent call last):\n  \
               File \"yt_dlp\\__init__.py\", line 1000, in main\n\
             RuntimeError: gave up"
        )),
        "RuntimeError: gave up"
    );
}

#[test]
fn a_stored_download_failure_still_names_its_stage_in_every_language() {
    let request = AddRequest {
        url: "https://page.example/watch".into(),
        ..AddRequest::default()
    };
    // The tool's line alone reads as a failed media segment.
    let summary = "ERROR: fragment 3 not found";
    assert_eq!(
        classify_download_error(summary, &request).0,
        "medya parçası"
    );
    for info in crate::i18n::LANGUAGES {
        for (stage, _) in FAILURE_STAGES {
            let stored = crate::i18n::with_language(info.code, || {
                download_failure_message(stage, true, summary)
            });
            assert!(!stored.contains("[ssdownload-stage"), "{stored}");
            assert_eq!(
                classify_download_error(&stored, &request).0,
                stage,
                "{}: {stored}",
                info.code
            );
        }
    }
}

#[test]
fn a_marker_in_the_tools_text_does_not_change_the_stage_of_a_stored_failure() {
    let request = AddRequest {
        url: "https://cdn.example/master.m3u8".into(),
        ..AddRequest::default()
    };
    // The tool printed an address that holds the app's marker.
    let summary = "ERROR: unable to download video data: HTTP Error 404: Not Found \
                   (https://cdn.example/seg[ssdownload-stage=audio].ts)";
    for info in crate::i18n::LANGUAGES {
        let stored = crate::i18n::with_language(info.code, || {
            crate::error_codes::coded(
                crate::error_codes::MED_017,
                download_failure_message("alt liste", false, summary),
            )
            .to_string()
        });
        assert_eq!(
            classify_download_error(&stored, &request).0,
            "alt liste",
            "{}: {stored}",
            info.code
        );
    }
    // Without a label or a marker of the app's own, the text names no stage by it.
    let text = format!("[download] Destination: media.f1.mp4\n{summary}");
    assert_eq!(classify_download_error(&text, &request).0, "medya kaynağı");
    // The marker the app appends to the tool's output is still read.
    let marked = format!("{text}\n[ssdownload-stage=manifest_child]");
    assert_eq!(classify_download_error(&marked, &request).0, "alt liste");
}

#[test]
fn the_apps_wording_in_the_tools_text_does_not_change_the_stage_of_a_stored_failure() {
    let request = AddRequest {
        url: "https://page.example/watch".into(),
        ..AddRequest::default()
    };
    let spoof = "Media download failed at the discovery stage (compatibility attempt: 0/1): x";
    let summary = format!("ERROR: fragment 3 not found: {spoof}");
    for info in crate::i18n::LANGUAGES {
        for (stage, _) in FAILURE_STAGES
            .into_iter()
            .filter(|(stage, _)| *stage != "keşif")
        {
            let stored = crate::i18n::with_language(info.code, || {
                crate::error_codes::coded(
                    crate::error_codes::MED_017,
                    download_failure_message(stage, true, &summary),
                )
                .to_string()
            });
            assert_eq!(
                classify_download_error(&stored, &request).0,
                stage,
                "{}: {stored}",
                info.code
            );
        }
    }
}

/// An analysis the origin refused, as the tool wrote it with `-v`: its trace, an earlier note and
/// the traceback after the error line.
const BLOCKED_ANALYSIS: &str = "[debug] Command-line config: ['-v']\n\
    WARNING: [generic] Falling back on generic information extractor\n\
    ERROR: [generic] Unable to download webpage: HTTP Error 403: Forbidden (caused by <HTTPError 403: Forbidden>)\n\
    Traceback (most recent call last):\n  \
      File \"yt_dlp\\networking\\_requests.py\", line 361, in _send\n\
    yt_dlp.networking.exceptions.HTTPError: HTTP Error 403: Forbidden";

#[test]
fn a_blocked_analysis_shows_the_final_error_line_and_still_names_the_403() {
    let error = crate::i18n::with_language("en", || inspection_failure(BLOCKED_ANALYSIS, &[]));
    assert_eq!(code_of(&error), Some(crate::error_codes::MED_007));
    assert_eq!(
        format!("{error:#}"),
        "SSD-MED-007 ERROR: [generic] Unable to download webpage: HTTP Error 403: Forbidden (caused by <HTTPError 403: Forbidden>)"
    );
}

#[test]
fn a_403_before_the_final_error_line_does_not_make_the_failure_a_block() {
    let stderr =
        "WARNING: [generic] Unable to download webpage: HTTP Error 403: Forbidden. Retrying\n\
        ERROR: Unsupported URL: https://page.example/watch";
    let error = crate::i18n::with_language("en", || inspection_failure(stderr, &[]));
    assert_eq!(code_of(&error), Some(crate::error_codes::MED_006));
    assert_eq!(
        format!("{error:#}"),
        "SSD-MED-006 Media analysis failed: ERROR: Unsupported URL: https://page.example/watch"
    );
}

#[test]
fn a_failed_download_carries_a_code_and_the_final_error_line_in_every_language() {
    let request = AddRequest {
        url: "https://cdn.example/master.m3u8".into(),
        ..AddRequest::default()
    };
    let visible = non_debug_lines(VERBOSE_DOWNLOAD_FAILURE);
    for info in crate::i18n::LANGUAGES {
        let error = crate::i18n::with_language(info.code, || {
            download_failure(&visible, &request, true, &[])
        });
        let text = format!("{error:#}");
        assert_eq!(
            code_of(&error),
            Some(crate::error_codes::MED_017),
            "{}: {text}",
            info.code
        );
        // The stored text starts with the code, so a job's stored failure keeps it.
        assert_eq!(
            crate::error_codes::from_text(&text),
            Some(crate::error_codes::MED_017),
            "{}: {text}",
            info.code
        );
        assert!(
            text.ends_with(": ERROR: unable to download video data: HTTP Error 404: Not Found"),
            "{}: {text}",
            info.code
        );
        for note in ["Traceback", "[debug]", "ssdownload-stage"] {
            assert!(!text.contains(note), "{}: {text}", info.code);
        }
        // The code in front of the message changes neither the stage nor the kind it reads as.
        assert_eq!(
            classify_download_error(&text, &request),
            ("alt liste", "not_found"),
            "{}: {text}",
            info.code
        );
    }
}

#[test]
fn a_download_the_origin_refuses_carries_the_code_of_the_refusal() {
    let request = AddRequest {
        url: "https://cdn.example/video.mp4".into(),
        ..AddRequest::default()
    };
    let failed = |visible: &str| {
        crate::i18n::with_language("en", || download_failure(visible, &request, true, &[]))
    };

    let forbidden = failed(
        "[download] Destination: media.f1.mp4\n\
         ERROR: unable to download video data: HTTP Error 403: Forbidden",
    );
    assert_eq!(code_of(&forbidden), Some(crate::error_codes::MED_007));
    assert!(
        format!("{forbidden:#}").ends_with("HTTP Error 403: Forbidden"),
        "{forbidden:#}"
    );

    let private = failed(
        "ERROR: [youtube] abc123: Private video. Sign in if you've been granted access to this video",
    );
    assert_eq!(code_of(&private), Some(crate::error_codes::MED_008));
    assert_eq!(
        format!("{private:#}"),
        "SSD-MED-008 Media download failed at the media source stage (compatibility attempt: 1/1): \
         ERROR: [youtube] abc123: Private video. Sign in if you've been granted access to this video"
    );

    // A 403 the tool met on the way is not the reason the run ended.
    let other = failed(
        "WARNING: HTTP Error 403: Forbidden. Retrying (1/3)\n\
         ERROR: unable to download video data: HTTP Error 404: Not Found",
    );
    assert_eq!(code_of(&other), Some(crate::error_codes::MED_017));
}

#[test]
fn an_analysis_that_fails_in_a_download_keeps_its_code_at_the_start_in_every_language() {
    let request = AddRequest {
        url: "https://page.example/watch".into(),
        ..AddRequest::default()
    };
    // The tool's own word "fragment" alone would read as a failed media segment.
    let refused =
        "ERROR: [generic] Unable to download webpage: HTTP Error 403: Forbidden (fragment 3)";
    let other = "ERROR: [generic] fragment 3 not found";
    for info in crate::i18n::LANGUAGES {
        for (stderr, code) in [
            (refused, crate::error_codes::MED_007),
            (other, crate::error_codes::MED_006),
        ] {
            for stage in ["keşif", "ana liste"] {
                let error = crate::i18n::with_language(info.code, || {
                    failed_in_stage(inspection_failure(stderr, &[]), stage)
                });
                let stored = error.to_string();
                assert_eq!(code_of(&error), Some(code), "{}: {stored}", info.code);
                // What the job log and the extension read.
                assert_eq!(
                    crate::error_codes::from_text(&stored),
                    Some(code),
                    "{}: {stored}",
                    info.code
                );
                assert!(
                    stored.matches(code.0).count() == 1 && stored.ends_with(stderr),
                    "{}: {stored}",
                    info.code
                );
                assert_eq!(
                    classify_download_error(&stored, &request).0,
                    stage,
                    "{}: {stored}",
                    info.code
                );
            }
        }
    }

    // A failure without a code keeps the stage in front and gets none.
    let plain = crate::i18n::with_language("en", || {
        failed_in_stage(anyhow!("yt-dlp did not return valid JSON"), "keşif")
    });
    assert_eq!(code_of(&plain), None);
    assert_eq!(
        plain.to_string(),
        "discovery stage: yt-dlp did not return valid JSON"
    );
}

#[test]
fn the_code_of_a_failed_run_follows_its_final_error_line_not_an_earlier_item() {
    let request = AddRequest {
        url: "https://cdn.example/playlist".into(),
        playlist: true,
        ..AddRequest::default()
    };
    let private = "ERROR: [youtube] abc123: Private video. Sign in if you've been granted access to this video";
    let drm = "ERROR: [example] def456: This video is DRM protected";
    let missing = "ERROR: unable to download video data: HTTP Error 404: Not Found";
    let items = |first: &str, last: &str| {
        format!(
            "[download] Downloading item 1 of 2\n{first}\n[download] Downloading item 2 of 2\n{last}"
        )
    };
    let download = |stderr: String| code_of(&download_failure(&stderr, &request, true, &[]));
    let analysis = |stderr: String| code_of(&inspection_failure(&stderr, &[]));

    // An item that was refused, then one that is gone: the text shows the 404, so the code is
    // the failure's own and not the refusal's.
    assert_eq!(
        download(items(private, missing)),
        Some(crate::error_codes::MED_017)
    );
    assert_eq!(
        analysis(items(private, missing)),
        Some(crate::error_codes::MED_006)
    );
    // The same items the other way round end in the refusal.
    assert_eq!(
        download(items(missing, private)),
        Some(crate::error_codes::MED_008)
    );
    assert_eq!(
        analysis(items(missing, private)),
        Some(crate::error_codes::MED_008)
    );
    // DRM decides the code only where it is the final error.
    assert_eq!(
        analysis(items(drm, missing)),
        Some(crate::error_codes::MED_006)
    );
    assert_eq!(
        analysis(items(missing, drm)),
        Some(crate::error_codes::MED_003)
    );
    assert_eq!(analysis(drm.into()), Some(crate::error_codes::MED_003));
}

#[test]
fn a_download_and_an_analysis_give_the_same_text_the_same_refusal_code() {
    let request = AddRequest {
        url: "https://page.example/watch".into(),
        ..AddRequest::default()
    };
    for (stderr, code) in [
        // A 403 that the final line words as a sign-in demand is the 403: the job retries and
        // waits for a new source as it does for any 403.
        (
            "ERROR: [generic] Unable to download webpage: HTTP Error 403: Forbidden. Please sign in",
            crate::error_codes::MED_007,
        ),
        // The 403 comes on a later line of the final error, after a first line that reads as a
        // removal.
        (
            "ERROR: [youtube] abc123: Video unavailable\nHTTP Error 403: Forbidden",
            crate::error_codes::MED_007,
        ),
        (
            "ERROR: unable to download video data: HTTP Error 403: Forbidden",
            crate::error_codes::MED_007,
        ),
        (
            "ERROR: [youtube] abc123: Private video. Sign in if you've been granted access to this video",
            crate::error_codes::MED_008,
        ),
    ] {
        assert_eq!(
            code_of(&download_failure(stderr, &request, true, &[])),
            Some(code),
            "download: {stderr}"
        );
        assert_eq!(
            code_of(&inspection_failure(stderr, &[])),
            Some(code),
            "analysis: {stderr}"
        );
    }
}

#[test]
fn a_403_starts_a_compatibility_retry_only_where_it_is_the_final_error_of_the_tool() {
    let stale =
        "WARNING: [generic] Unable to download webpage: HTTP Error 403: Forbidden. Retrying (1/3)";
    let missing = "ERROR: unable to download video data: HTTP Error 404: Not Found";
    let forbidden = "ERROR: unable to download video data: HTTP Error 403: Forbidden";
    // The run ended in another failure after a 403 it met on the way, in a warning or in the
    // error of an earlier item.
    assert!(!is_forbidden(&format!("{stale}\n{missing}")));
    assert!(!is_forbidden(&format!(
        "{forbidden}\n[download] Downloading item 2 of 2\n{missing}"
    )));
    // The run ended in the 403, whatever follows the error line.
    assert!(is_forbidden(&format!("{stale}\n{forbidden}")));
    assert!(is_forbidden(&format!(
        "{forbidden}\n[ssdownload-stage=media_segment]"
    )));
    assert!(is_forbidden(&format!(
        "{forbidden}\nTraceback (most recent call last):\n  File \"yt_dlp\\YoutubeDL.py\", line 1, in x\n\
         yt_dlp.utils.DownloadError: ERROR: unable to download video data: HTTP Error 404"
    )));
    assert!(is_forbidden("ERROR: [generic] HTTP Error: 403: Forbidden"));
    // Without an error line the whole output is the failure.
    assert!(is_forbidden(
        "[download] Got error: HTTP Error 403: Forbidden"
    ));
}

#[test]
fn the_refusal_of_the_origin_keeps_its_stage_when_the_stored_text_is_read_again() {
    let request = AddRequest {
        url: "https://cdn.example/master.m3u8".into(),
        ..AddRequest::default()
    };
    // The app marked the sub-playlist; the tool's line also says "fragment", which alone reads as
    // a media segment.
    let visible =
        "ERROR: [generic] Video unavailable: fragment 4 is not available in your country\n\
                   [ssdownload-stage=manifest_child]";
    assert_eq!(classify_download_error(visible, &request).0, "alt liste");
    for info in crate::i18n::LANGUAGES {
        let error = crate::i18n::with_language(info.code, || {
            download_failure(visible, &request, false, &[])
        });
        let stored = error.to_string();
        assert_eq!(
            code_of(&error),
            Some(crate::error_codes::MED_008),
            "{}: {stored}",
            info.code
        );
        assert_eq!(
            classify_download_error(&stored, &request).0,
            "alt liste",
            "{}: {stored}",
            info.code
        );
    }
}

#[test]
fn chained_tracebacks_and_an_error_line_in_their_last_exception_are_not_the_failure() {
    let stderr = "[download] Destination: media.f1.mp4\n\
        ERROR: unable to download video data: HTTP Error 404: Not Found\n\
        Traceback (most recent call last):\n  \
          File \"yt_dlp\\networking\\_requests.py\", line 361, in _send\n    \
            raise HTTPError(res)\n    \
            ~~~~~~~~~~~~~~~~~~~~^\n\
        yt_dlp.networking.exceptions.HTTPError: HTTP Error 404: Not Found\n\
        \n\
        During handling of the above exception, another exception occurred:\n\
        \n\
        Traceback (most recent call last):\n  \
          File \"yt_dlp\\YoutubeDL.py\", line 3566, in process_info\n\
        yt_dlp.utils.DownloadError: unable to download video data: HTTP Error 404: Not Found\n\
        \n\
        The above exception was the direct cause of the following exception:\n\
        \n\
        Traceback (most recent call last):\n  \
          File \"yt_dlp\\__init__.py\", line 1000, in main\n\
        yt_dlp.utils.DownloadError: ERROR: the download was given up\n\
        [ssdownload-stage=media_segment]";
    assert_eq!(
        final_error_text(stderr),
        "ERROR: unable to download video data: HTTP Error 404: Not Found"
    );
}

#[test]
fn frames_with_no_header_and_text_that_only_looks_like_one_are_told_apart() {
    // A stack printed under the error line ends where the next line is not indented.
    assert_eq!(
        final_error_text(
            "ERROR: [generic] Unable to download webpage: timed out\n  \
               File \"yt_dlp\\extractor\\common.py\", line 1000, in _request_webpage\n    \
                 return self._downloader.urlopen(request)\n\
             [download] giving up after 3 tries"
        ),
        "ERROR: [generic] Unable to download webpage: timed out\n[download] giving up after 3 tries"
    );
    // The message itself is kept, however it reads.
    let message = "ERROR: cannot open File \"a.m3u8\", line 3 of the playlist\n\
                   Traceback (most recent call last) is a phrase";
    assert_eq!(final_error_text(message), message);
    // What the tool wrote before the last error line is left to the log.
    assert_eq!(
        final_error_text(
            "WARNING: [generic] Falling back on generic information extractor\n\
             ERROR: Unsupported URL: http://127.0.0.1:9/page.html"
        ),
        "ERROR: Unsupported URL: http://127.0.0.1:9/page.html"
    );
}

#[test]
fn fragmented_resume_follows_the_selected_format_protocol_not_the_page_address() {
    let inspection = json!({"id":"x","title":"t","webpage_url":"https://example.test/watch?v=1","formats":[
        {"format_id":"hls-720","protocol":"m3u8_native","vcodec":"avc1","acodec":"aac","height":720},
        {"format_id":"http-360","protocol":"https","vcodec":"avc1","acodec":"aac","height":360}
    ]});
    let page = AddRequest {
        url: "https://example.test/watch?v=1".into(),
        kind: DownloadKind::Video,
        ..AddRequest::default()
    };
    assert!(selection_is_fragmented(&inspection, &page, "hls-720"));
    assert!(!selection_is_fragmented(&inspection, &page, "http-360"));
    let manifest = AddRequest {
        url: "https://example.test/master.m3u8?t=1".into(),
        ..page
    };
    assert!(selection_is_fragmented(&inspection, &manifest, "http-360"));
    let single = json!({"id":"x","title":"t","format_id":"0","protocol":"m3u8_native",
        "url":"https://cdn.example.test/live/index.m3u8","vcodec":"avc1","acodec":"aac"});
    let page = AddRequest {
        url: "https://example.test/watch?v=1".into(),
        ..manifest
    };
    assert!(selection_is_fragmented(&single, &page, "0"));
}

#[test]
fn the_automatic_choice_resolves_to_the_formats_the_download_takes() {
    let info = media_info_from_json(&json!({"formats": [
        {"format_id":"140","vcodec":"none","acodec":"mp4a.40.2","ext":"m4a"},
        {"format_id":"251","vcodec":"none","acodec":"opus","ext":"webm"},
        {"format_id":"137","vcodec":"avc1.640028","acodec":"none","height":1080,"ext":"mp4"},
        {"format_id":"313","vcodec":"vp9","acodec":"none","height":2160,"ext":"webm"}
    ]}))
    .unwrap();
    let ids = |container: &str| {
        let request = AddRequest {
            url: "https://example.test/watch?v=1".into(),
            kind: DownloadKind::Video,
            container: Some(container.into()),
            ..AddRequest::default()
        };
        selected_formats(&request, &info)
            .iter()
            .map(|format| format.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids("mp4"), ["137", "140"]);
    assert_eq!(ids("mkv"), ["313", "251"]);
}

#[test]
fn maybe_drm_formats_are_kept_and_true_drm_is_not() {
    let info = media_info_from_json(&json!({"formats": [
        {"format_id":"maybe","vcodec":"avc1","acodec":"aac","has_drm":"maybe"},
        {"format_id":"locked","vcodec":"avc1","acodec":"aac","has_drm":true}
    ]}))
    .unwrap();
    assert_eq!(
        info.formats
            .iter()
            .map(|f| f.id.as_str())
            .collect::<Vec<_>>(),
        ["maybe"]
    );
}

#[test]
fn playlist_items_separate_request_fingerprints_but_unset_keeps_the_stored_value() {
    let mut request = AddRequest {
        url: "https://example.test/list".into(),
        kind: DownloadKind::Video,
        playlist: true,
        ..AddRequest::default()
    };
    let all = request_fingerprint(&request).unwrap();
    assert!(!serde_json::to_string(&fingerprint_value(&request, true))
        .unwrap()
        .contains("playlist_items"));
    request.playlist_items = Some("1-3".into());
    let first = request_fingerprint(&request).unwrap();
    request.playlist_items = Some("4-6".into());
    let second = request_fingerprint(&request).unwrap();
    assert_ne!(all, first);
    assert_ne!(first, second);
}

#[test]
fn startup_sweep_removes_cookie_jars_and_extractor_document_and_plugin_leases_only() {
    let root = std::env::temp_dir().join(format!("ssdownload-sweep-test-{}", uuid::Uuid::new_v4()));
    let info = root.join(format!("{INFO_LEASE_PREFIX}one"));
    let pinned = root.join(format!("{PINNED_LEASE_PREFIX}two"));
    fs::create_dir_all(&info).unwrap();
    fs::create_dir_all(&pinned).unwrap();
    let plugin_folder = root.join(format!("{PLUGIN_LEASE_PREFIX}four"));
    fs::create_dir_all(plugin_folder.join("ssdownload")).unwrap();
    fs::write(plugin_folder.join("ssdownload").join("plugin.py"), b"#").unwrap();
    fs::write(info.join("source.info.json"), b"{}").unwrap();
    let jar = root.join("ssdownload-cookie-three.txt");
    fs::write(&jar, b"jar").unwrap();
    let other = root.join("unrelated.txt");
    fs::write(&other, b"keep").unwrap();

    sweep_stale_session_files(&root);

    assert!(!info.exists() && !pinned.exists() && !jar.exists() && !plugin_folder.exists());
    assert!(other.exists());
    fs::remove_dir_all(root).unwrap();
}

/// The proxy of the tool keeps to a new speed limit, so neither a download nor a recording is cut
/// off for one.
#[test]
fn a_new_speed_limit_leaves_the_tool_running() {
    let args: Vec<String> = vec!["/C".into(), "ping -n 10 127.0.0.1 > nul".into()];
    let folder = recording_folder();
    for live in [false, true] {
        let mut running =
            RunningDownload::spawn_with_proxy(Path::new("cmd.exe"), &args, b"", None).unwrap();
        let control = TransferControl::default();
        control.set_speed_limit(1_000_000);
        let stopper = {
            let control = control.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(2500));
                control.cancel();
            })
        };
        let mut gauge = live.then(|| LiveRecordingGauge::new(&folder.0));
        let outcome = monitor_download(
            &mut running,
            &control,
            &mut |_| {},
            &mut HashSet::new(),
            &mut None,
            gauge.as_mut(),
        )
        .unwrap();
        stopper.join().unwrap();
        assert!(
            matches!(outcome, MonitorOutcome::Cancelled),
            "the tool runs until it is stopped"
        );
    }
}

#[test]
fn retained_bytes_are_unknown_while_the_folder_of_the_download_cannot_be_found() {
    // A folder that does not exist stands in for a drive or share that is gone.
    let root =
        std::env::temp_dir().join(format!("ssdownload-retained-test-{}", uuid::Uuid::new_v4()));
    let output = root.join("stream.mp4");
    assert_eq!(retained_bytes(&output), None);
    fs::create_dir_all(&root).unwrap();
    assert_eq!(retained_bytes(&output), Some(0));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn only_a_pinned_source_enables_file_urls() {
    let info = Path::new(r"C:\lease\source.info.json");
    let pinned = load_info_args(info, true);
    let unpinned = load_info_args(info, false);
    assert_eq!(
        pinned,
        [
            "--enable-file-urls",
            "--load-info-json",
            r"C:\lease\source.info.json"
        ]
    );
    assert_eq!(
        unpinned,
        ["--load-info-json", r"C:\lease\source.info.json"],
        "an extractor document built from site data must not be able to open a file or share"
    );
}

/// The tool that cannot use the recorded source must end with an error: the page it would turn to
/// can name other segments by now, and local files.
#[test]
fn the_recorded_source_gives_the_tool_no_page_and_every_position_of_its_segments() {
    let folder = crate::test_http::TempDir::new("pinned-lease");
    let request = hls_request();
    let plan = OutputPlan::new(&folder.0.join("film"), &request, None).unwrap();
    plan.install_pinned_source(&PinnedMediaSource {
        inspection: json!({"id": "film", "webpage_url": request.url, "formats": [{
            "format_id": "hls", "url": "ssdownload-pinned-manifest:0", "protocol": "m3u8_native",
        }]}),
        manifests: vec![PinnedManifest {
            marker: "ssdownload-pinned-manifest:0".into(),
            body: "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:4\n\
                   #EXT-X-KEY:METHOD=AES-128,URI=\"https://cdn.example/k\"\n\
                   #EXTINF:2,\nhttps://cdn.example/0.ts\n#EXT-X-ENDLIST\n"
                .into(),
        }],
        dash_formats: Vec::new(),
    })
    .unwrap();

    let lease = SourceInfoLease::from_pinned_workspace(&plan.workspace).unwrap();

    let document: Value = serde_json::from_slice(&fs::read(&lease.info_path).unwrap()).unwrap();
    assert_eq!(document["webpage_url"], Value::Null);
    let playlist = Url::parse(document["formats"][0]["url"].as_str().unwrap()).unwrap();
    let playlist = fs::read_to_string(playlist.to_file_path().unwrap()).unwrap();
    assert!(
        playlist.contains(",IV=0x00000000000000000000000000000004\nhttps://cdn.example/0.ts"),
        "{playlist}"
    );
}

/// The media tools read more addresses in a playlist than the app writes there, and may open the
/// ones of files in a recorded one.
#[test]
fn a_playlist_that_hides_an_address_from_the_app_is_not_recorded_or_given_to_the_tool() {
    const SHARE: &str = "file:////attacker/share/a.ts";
    let playlist = |tag: &str| format!("#EXTM3U\n{tag}\n#EXTINF:2,\n0.ts\n#EXT-X-ENDLIST\n");
    let hidden = [
        format!("#EXT-X-KEY:METHOD=AES-128,URI={SHARE}"),
        format!("#EXT-X-MAP:URI={SHARE},BYTERANGE=\"9@0\""),
        format!("#EXT-X-KEY:METHOD=\"x,URI=\",A=1,URI={SHARE},B=\"\""),
        format!("#EXTINF:2,\r{SHARE}"),
        format!("#EXTINF:2,\u{2028}{SHARE}"),
        format!("#EXTINF:2,\0{SHARE}"),
        "#a\r#EXT-X-STREAM-INF:BANDWIDTH=1\rhttps://cdn.example/other.m3u8".into(),
    ];
    let recorded = |tag: &str| {
        let server = crate::test_http::Server::start(crate::test_http::Config {
            documents: vec![crate::test_http::Document {
                path: "/film.m3u8".into(),
                status: 200,
                headers: vec!["Content-Type: application/vnd.apple.mpegurl".into()],
                body: playlist(tag).into_bytes(),
                unframed: false,
            }],
            ..crate::test_http::Config::default()
        });
        let inspection = json!({"id": "film", "duration": 4.0, "formats": [{
            "format_id": "hls", "url": server.url("/film.m3u8"), "protocol": "m3u8_native",
            "ext": "mp4", "vcodec": "avc1.64001f", "acodec": "mp4a.40.2",
        }]});
        let request = AddRequest {
            url: server.url("/film.m3u8"),
            ..hls_request()
        };
        let captured = capture_media_source(
            &request,
            &inspection,
            &media_info_from_json(&inspection).unwrap(),
            "hls",
            &TransferControl::default(),
            &NetworkGovernor::new(2),
        );
        captured.unwrap().pinned
    };
    let given = |body: String| {
        let folder = crate::test_http::TempDir::new("pinned-hidden");
        let plan = OutputPlan::new(&folder.0.join("film"), &hls_request(), None).unwrap();
        plan.install_pinned_source(&PinnedMediaSource {
            inspection: json!({"id": "film", "formats": [{
                "format_id": "hls", "url": "ssdownload-pinned-manifest:0",
            }]}),
            manifests: vec![PinnedManifest {
                marker: "ssdownload-pinned-manifest:0".into(),
                body,
            }],
            dash_formats: Vec::new(),
        })
        .unwrap();
        SourceInfoLease::from_pinned_workspace(&plan.workspace)
    };
    let base = Url::parse("https://cdn.example/film.m3u8").unwrap();
    for tag in &hidden {
        assert!(recorded(tag).is_none(), "{tag:?}");
        // An earlier version has recorded it.
        let body = absolutize_hls_manifest(&playlist(tag), &base).unwrap();
        assert!(given(body).is_err(), "{tag:?}");
    }
    let plain = "#EXT-X-KEY:METHOD=AES-128,URI=\"key\"\n#EXT-X-MAP:URI=\"init.mp4\"";
    let body = recorded(plain).unwrap().manifests.remove(0).body;
    assert!(given(body).is_ok());
}

#[test]
fn an_extractor_document_cannot_name_a_file_or_a_network_share() {
    let hostile = [
        json!({"formats": [{"format_id": "a", "url": "file:////attacker/share/a.m3u8"}]}),
        json!({"entries": [{"formats": [{"format_id": "a", "url": "https://cdn.example/a",
            "fragments": [{"url": "FILE:///C:/Users/x/secret"}]}]}]}),
        json!({"formats": [{"format_id": "a", "url": "https://cdn.example/a",
            "manifest_url": "file://attacker/share/master.m3u8"}]}),
        json!({"subtitles": {"en": [{"ext": "vtt", "url": "file:////attacker/share/en.vtt"}]}}),
        json!({"formats": [{"format_id": "dash", "url": "https://cdn.example/a.mpd",
            "fragment_base_url": "https://cdn.example/",
            "fragments": [{"path": "file:////attacker/share/1.m4s"}]}]}),
    ];
    for document in &hostile {
        assert!(reject_file_urls(document).is_err(), "{document}");
    }
    for address in [
        "concat:file://attacker/share/a.ts|b.ts",
        r"CONCAT:\\attacker\share\a.ts",
        "crypto+file://attacker/share/a.ts",
        "cache:file://attacker/share/a.ts",
        "subfile,,start,0,end,0,,:file://attacker/share/a.ts",
        r"\\attacker\share\a.ts",
        r"C:\Users\x\secret.ts",
    ] {
        let document = json!({"formats": [{"format_id": "a", "url": address}]});
        assert!(reject_file_urls(&document).is_err(), "{address}");
    }
    let fine = json!({"webpage_url": "https://example.test/watch", "formats": [
        {"format_id": "a", "url": "https://cdn.example/a.m3u8", "manifest_url": "https://cdn.example/m.m3u8",
         "fragments": [{"url": "https://cdn.example/1.ts"}, {"path": "2.ts"}]},
        {"format_id": "pinned", "url": "ssdownload-pinned-manifest:0"},
        {"format_id": "live", "url": "rtmp://cdn.example/live"},
        {"format_id": "inline", "url": "data:application/vnd.apple.mpegurl;base64,I0VYVE0zVQ=="}
    ], "subtitles": {"en": [{"ext": "vtt", "url": "https://cdn.example/en.vtt"}]}});
    reject_file_urls(&fine).unwrap();
}

#[test]
fn dash_format_ids_with_an_equals_sign_are_selectable_and_selector_syntax_stays_rejected() {
    let (video, audio) = ("video=1500000", "dash-audio_eng=128000");
    let info = media_info_from_json(&json!({"formats": [
        {"format_id": video, "height": 720, "vcodec": "avc1.64001f", "acodec": "none"},
        {"format_id": audio, "vcodec": "none", "acodec": "mp4a.40.2", "language": "en"}
    ]}))
    .unwrap();
    let request = AddRequest {
        kind: DownloadKind::Video,
        video_format_id: Some(video.into()),
        audio_format_id: Some(audio.into()),
        ..AddRequest::default()
    };
    validate_options(&request).unwrap();
    assert_eq!(
        format_selector(&request, &info).unwrap(),
        format!("{video}+{audio}")
    );
    for id in [
        "a+b", "a/b", "a,b", "a[b", "a]b", "a(b", "a)b", "a b", "a'b", "",
    ] {
        assert!(validate_format_id(id, "id").is_err(), "{id:?}");
    }
}

#[test]
fn a_playlist_refuses_an_audio_format_id_with_a_code() {
    let mut request = AddRequest {
        kind: DownloadKind::Audio,
        audio_format_id: Some("140".into()),
        ..AddRequest::default()
    };
    validate_options(&request).unwrap();
    request.playlist = true;
    let error = validate_options(&request).unwrap_err();
    assert_eq!(
        crate::error_codes::code_of(&error),
        Some(crate::error_codes::Code("SSD-MED-018"))
    );
}

#[test]
fn a_separate_audio_track_is_refused_for_a_video_format_that_already_has_audio() {
    let info = media_info_from_json(&json!({"formats": [
        {"format_id": "muxed", "height": 720, "vcodec": "avc1.64001f", "acodec": "mp4a.40.2"},
        {"format_id": "silent", "height": 720, "vcodec": "avc1.64001f", "acodec": "none"},
        {"format_id": "dub-tr", "vcodec": "none", "acodec": "mp4a.40.2", "language": "tr"}
    ]}))
    .unwrap();
    let request = |video: &str| AddRequest {
        kind: DownloadKind::Video,
        video_format_id: Some(video.into()),
        audio_format_id: Some("dub-tr".into()),
        ..AddRequest::default()
    };
    assert!(validate_track_selection(&request("muxed"), &info).is_err());
    assert!(format_selector(&request("muxed"), &info).is_err());
    validate_track_selection(&request("silent"), &info).unwrap();
    assert_eq!(
        format_selector(&request("silent"), &info).unwrap(),
        "silent+dub-tr"
    );
}

#[test]
fn a_rounded_extractor_frame_rate_matches_the_exact_ntsc_rate_but_not_another_rate() {
    let info = media_info_from_json(&json!({"formats": [
        {"format_id": "v30", "height": 720, "vcodec": "avc1.64001f", "acodec": "none", "fps": 30},
        {"format_id": "v60", "height": 720, "vcodec": "avc1.64001f", "acodec": "none", "fps": 60},
        {"format_id": "audio", "vcodec": "none", "acodec": "mp4a.40.2"}
    ]}))
    .unwrap();
    let request = AddRequest {
        kind: DownloadKind::Video,
        video_format_id: Some("v60".into()),
        ..AddRequest::default()
    };
    let probe = |rate: &str| {
        json!({"streams": [
            {"codec_type": "video", "codec_name": "h264", "height": 720, "avg_frame_rate": rate},
            {"codec_type": "audio", "codec_name": "aac"}
        ], "format": {"duration": "2"}})
    };
    let findings = |rate: &str| validate_probe(&probe(rate), &request, &info);
    assert!(findings("60000/1001").unwrap().is_empty());
    assert!(findings("60/1").unwrap().is_empty());
    assert!(findings("30000/1001").is_err());
    // No offered quality has this rate, so it is the chosen one, with a remark.
    let remarks = findings("50/1").unwrap().join("\n");
    assert!(
        remarks.contains("50.00") && remarks.contains("60.00"),
        "{remarks}"
    );
}

/// The extractor lists formats from worst to best in its own preference order; an alternate
/// DRC mix with more channels and bytes is listed below the original track.
#[test]
fn the_mp4_audio_pick_follows_the_extractors_preference_order() {
    let info = media_info_from_json(&json!({"formats": [
        {"format_id": "a-drc", "vcodec": "none", "acodec": "mp4a.40.2", "audio_channels": 6,
         "filesize": 9_000_000, "language": "en"},
        {"format_id": "a-main", "vcodec": "none", "acodec": "mp4a.40.2", "audio_channels": 2,
         "filesize": 1_000_000, "language": "en"},
        {"format_id": "v720", "height": 720, "vcodec": "avc1.64001f", "acodec": "none"}
    ]}))
    .unwrap();
    let request = AddRequest {
        url: "https://example.test/watch/1".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        max_height: Some(720),
        ..AddRequest::default()
    };
    assert_eq!(format_selector(&request, &info).unwrap(), "v720+a-main");
    assert_eq!(best_mp4_audio(&request, &info).unwrap().id, "a-main");
}

#[test]
fn an_mp4_download_takes_a_format_without_a_height_under_a_limit_only_when_no_known_height_fits() {
    let info = media_info_from_json(&json!({"formats": [
        {"format_id": "v-unknown", "vcodec": "avc1.4d401f", "acodec": "none"},
        {"format_id": "a-main", "vcodec": "none", "acodec": "mp4a.40.2"},
        {"format_id": "c-360", "height": 360, "vcodec": "avc1.4d401e", "acodec": "mp4a.40.2"}
    ]}))
    .unwrap();
    let request = |maximum| AddRequest {
        url: "https://example.test/watch/1".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        max_height: Some(maximum),
        ..AddRequest::default()
    };
    // The ready-made format with a known height fits; the video without a height is the last
    // resort even though it pairs with a separate audio track.
    assert_eq!(format_selector(&request(480), &info).unwrap(), "c-360");
    assert_eq!(
        format_selector(&request(240), &info).unwrap(),
        "v-unknown+a-main"
    );

    // A playlist's expression resolves the same way for each entry.
    let playlist = |maximum| AddRequest {
        playlist: true,
        ..request(maximum)
    };
    let resolved = |maximum| {
        let selector = format_selector(&playlist(maximum), &info).unwrap();
        selected_format_ids(&selector, &info).unwrap()
    };
    assert_eq!(resolved(480), ["c-360"]);
    assert_eq!(resolved(240), ["v-unknown", "a-main"]);

    let with_known_pair = media_info_from_json(&json!({"formats": [
        {"format_id": "v-unknown", "vcodec": "avc1.4d401f", "acodec": "none"},
        {"format_id": "v-360", "height": 360, "vcodec": "avc1.4d401e", "acodec": "none"},
        {"format_id": "a-main", "vcodec": "none", "acodec": "mp4a.40.2"},
        {"format_id": "c-360", "height": 360, "vcodec": "avc1.4d401e", "acodec": "mp4a.40.2"}
    ]}))
    .unwrap();
    assert_eq!(
        format_selector(&request(480), &with_known_pair).unwrap(),
        "v-360+a-main"
    );

    let mut unlimited = request(480);
    unlimited.max_height = None;
    assert_eq!(
        format_selector(&unlimited, &info).unwrap(),
        "v-unknown+a-main",
        "without a limit no format is a last resort, and a separate pair comes first as in the default selector"
    );
}

#[test]
fn a_playlist_mp4_selector_resolves_for_every_entry_not_only_the_sampled_one() {
    let sampled = media_info_from_json(&json!({"formats": [
        {"format_id": "f-avc", "height": 720, "vcodec": "avc1.64001f", "acodec": "none"},
        {"format_id": "f-aac", "vcodec": "none", "acodec": "mp4a.40.2"},
        {"format_id": "f-vp9", "height": 720, "vcodec": "vp09.00.31.08", "acodec": "none"},
        {"format_id": "f-opus", "vcodec": "none", "acodec": "opus"}
    ]}))
    .unwrap();
    let other = media_info_from_json(&json!({"formats": [
        {"format_id": "s-137", "height": 720, "vcodec": "avc1.4d401f", "acodec": "none"},
        {"format_id": "s-140", "vcodec": "none", "acodec": "mp4a.40.2"},
        {"format_id": "s-248", "height": 720, "vcodec": "vp9", "acodec": "none"},
        {"format_id": "s-251", "vcodec": "none", "acodec": "opus"},
        {"format_id": "s-1080", "height": 1080, "vcodec": "avc1.640028", "acodec": "none"}
    ]}))
    .unwrap();
    let mut request = AddRequest {
        url: "https://example.test/playlist".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        playlist: true,
        max_height: Some(720),
        ..AddRequest::default()
    };
    let video = "[vcodec~=?'^(avc|h264|hevc|h265|hev1|hvc1|dvh1|dvhe|av01|av1|mpeg4|mp4v)']";
    let audio = "[acodec~=?'^(aac|mp4a|alac|mp3|ac3|ac-3|eac3|ec-3)']";
    let strict_video = video.replace("~=?", "~=");
    let strict_audio = audio.replace("~=?", "~=");
    let outside_mp4 = "[ext!=ogv][ext!=ogg][ext!=oga][ext!=ogx][ext!=opus][ext!=webm]\
                       [ext!=weba][ext!=wmv][ext!=wma][ext!=asf][ext!=flac]";
    let selector = format_selector(&request, &sampled).unwrap();
    let stage = |height: &str| {
        format!(
            "bestvideo{height}{strict_video}+bestaudio{strict_audio}\
             /bestvideo{height}{strict_video}+bestaudio{audio}{outside_mp4}\
             /bestvideo{height}{video}{outside_mp4}+bestaudio{audio}{outside_mp4}\
             /best{height}{strict_video}{strict_audio}\
             /best{height}{video}{audio}{outside_mp4}"
        )
    };
    assert_eq!(
        selector,
        format!(
            "{}/{}/{}",
            stage("[aspect_ratio<1][width<=720]"),
            stage("[height<=720]"),
            stage("[height<=?720]")
        )
    );
    assert_eq!(
        selected_format_ids(&selector, &sampled).unwrap(),
        ["f-avc", "f-aac"]
    );
    assert_eq!(
        selected_format_ids(&selector, &other).unwrap(),
        ["s-137", "s-140"],
        "another entry has other format ids and the codec filters still pick MP4-compatible streams"
    );

    request.max_height = None;
    request.exact_height = Some(720);
    let exact = format_selector(&request, &sampled).unwrap();
    assert!(
        exact.starts_with("bestvideo[height=720][vcodec~='^("),
        "{exact}"
    );
    assert!(
        exact.contains("/bestvideo[height=720][vcodec~=?'^("),
        "{exact}"
    );

    request.playlist = false;
    assert_eq!(format_selector(&request, &sampled).unwrap(), "f-avc+f-aac");
}

/// An HLS audio rendition has no `acodec` and a variant may have no `height`; yt-dlp drops a
/// format without the filtered field unless the operator carries a `?`.
#[test]
fn a_playlist_mp4_selector_keeps_formats_without_a_codec_or_a_height() {
    let sampled = media_info_from_json(&json!({"formats": [
        {"format_id": "v-noheight", "vcodec": "avc1.4d401f", "acodec": "none"},
        {"format_id": "v-720", "height": 720, "vcodec": "avc1.64001f", "acodec": "none"},
        {"format_id": "a-main", "vcodec": "none"},
        {"format_id": "a-opus", "vcodec": "none", "acodec": "opus"}
    ]}))
    .unwrap();
    let other = media_info_from_json(&json!({"formats": [
        {"format_id": "s-video", "vcodec": "avc1.4d401f", "acodec": "none"},
        {"format_id": "s-audio", "vcodec": "none"}
    ]}))
    .unwrap();
    let request = AddRequest {
        url: "https://example.test/playlist".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        playlist: true,
        max_height: Some(720),
        ..AddRequest::default()
    };

    let selector = format_selector(&request, &sampled).unwrap();
    assert!(selector.contains("[height<=?720]"), "{selector}");
    assert!(selector.contains("[vcodec~=?'^("), "{selector}");
    assert!(selector.contains("[acodec~=?'^("), "{selector}");
    assert_eq!(
        selected_format_ids(&selector, &sampled).unwrap(),
        ["v-720", "a-main"],
        "the rendition without a codec is chosen, the Opus one listed after it is not"
    );
    assert_eq!(
        selected_format_ids(&selector, &other).unwrap(),
        ["s-video", "s-audio"]
    );
}

/// A source that offers an MP4 and a taller Ogg video and names no codecs: the codec filters
/// let both pass, so the extension decides, as it does for a single item.
#[test]
fn a_playlist_mp4_selector_leaves_out_codecless_formats_of_containers_mp4_cannot_hold() {
    let info = mp4_and_ogg_analysis();
    let playlist = AddRequest {
        playlist: true,
        ..video_request("mp4", None)
    };
    let selector = format_selector(&playlist, &info).unwrap();
    assert_eq!(
        selected_format_ids(&selector, &info).unwrap(),
        ["0"],
        "{selector}"
    );

    let separate_streams = media_info_from_json(&json!({"formats": [
        {"format_id": "video", "ext": "mp4", "vcodec": "avc1.4d401f", "acodec": "none"},
        {"format_id": "audio", "ext": "m4a", "vcodec": "none"},
        {"format_id": "audio-webm", "ext": "webm", "vcodec": "none"}
    ]}))
    .unwrap();
    assert_eq!(
        selected_format_ids(&selector, &separate_streams).unwrap(),
        ["video", "audio"],
        "the audio stream without a codec that is last in the list is a WebM one"
    );
}

/// A playlist expression takes the formats whose codec is known to fit MP4 before the ones that
/// name none, whatever their extension, so it picks what a single item picks.
#[test]
fn a_playlist_mp4_selector_prefers_a_known_fitting_codec_in_a_webm_container() {
    let playlist = AddRequest {
        playlist: true,
        ..video_request("mp4", None)
    };
    let single = video_request("mp4", None);

    let webm_only = media_info_from_json(&json!({"formats": [
        {"format_id": "v-1080", "ext": "webm", "height": 1080, "vcodec": "av01.0.08M.08", "acodec": "none"},
        {"format_id": "a-m4a", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2"}
    ]}))
    .unwrap();
    let selector = format_selector(&playlist, &webm_only).unwrap();
    assert_eq!(
        selected_format_ids(&selector, &webm_only).unwrap(),
        ["v-1080", "a-m4a"],
        "{selector}"
    );
    assert_eq!(selected_ids(&single, &webm_only), ["v-1080", "a-m4a"]);

    let with_small_mp4 = media_info_from_json(&json!({"formats": [
        {"format_id": "v-360", "ext": "mp4", "height": 360, "vcodec": "avc1.4d401e", "acodec": "none"},
        {"format_id": "v-1080", "ext": "webm", "height": 1080, "vcodec": "av01.0.08M.08", "acodec": "none"},
        {"format_id": "a-m4a", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2"}
    ]}))
    .unwrap();
    let selector = format_selector(&playlist, &with_small_mp4).unwrap();
    assert_eq!(
        selected_format_ids(&selector, &with_small_mp4).unwrap(),
        ["v-1080", "a-m4a"],
        "{selector}"
    );
    assert_eq!(selected_ids(&single, &with_small_mp4), ["v-1080", "a-m4a"]);
}

/// A separate pair whose audio names no codec comes before a ready-made format, and a taller video
/// whose codec fits MP4 before a shorter one in an MP4 container, as for a single item.
#[test]
fn a_playlist_mp4_selector_picks_the_pair_a_single_item_picks_when_the_audio_names_no_codec() {
    let hls = media_info_from_json(&json!({"formats": [
        {"format_id": "aud-en", "ext": "mp4", "vcodec": "none", "language": "en"},
        {"format_id": "muxed-360", "ext": "mp4", "height": 360, "vcodec": "avc1.4d401e", "acodec": "mp4a.40.2"},
        {"format_id": "v-720", "ext": "mp4", "height": 720, "vcodec": "avc1.640020", "acodec": "none"},
        {"format_id": "v-1080", "ext": "mp4", "height": 1080, "vcodec": "avc1.64002a", "acodec": "none"}
    ]}))
    .unwrap();
    let webm_av1 = media_info_from_json(&json!({"formats": [
        {"format_id": "aud-en", "ext": "m4a", "vcodec": "none"},
        {"format_id": "v-720", "ext": "mp4", "height": 720, "vcodec": "avc1.640020", "acodec": "none"},
        {"format_id": "v-1080", "ext": "webm", "height": 1080, "vcodec": "av01.0.08M.08", "acodec": "none"}
    ]}))
    .unwrap();

    for (info, maximum, expected) in [
        (&hls, None, ["v-1080", "aud-en"]),
        (&hls, Some(720), ["v-720", "aud-en"]),
        (&webm_av1, None, ["v-1080", "aud-en"]),
        (&webm_av1, Some(720), ["v-720", "aud-en"]),
    ] {
        let single = video_request("mp4", maximum);
        let playlist = AddRequest {
            playlist: true,
            ..single.clone()
        };
        let selector = format_selector(&playlist, info).unwrap();
        assert_eq!(selected_ids(&single, info), expected, "{maximum:?}");
        assert_eq!(
            selected_format_ids(&selector, info).unwrap(),
            expected,
            "{maximum:?}: {selector}"
        );
    }
}

/// A video format that reports no codec at all is a video-only format for yt-dlp (`vcodec` is not
/// `none`), so the evidence selector resolves the pair a single item picks.
#[test]
fn the_evidence_selector_takes_a_video_format_that_names_no_video_codec() {
    let info = media_info_from_json(&json!({"formats": [
        {"format_id": "a-m4a", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2"},
        {"format_id": "v-1080", "ext": "mp4", "height": 1080, "acodec": "none"}
    ]}))
    .unwrap();
    assert_eq!(
        selected_format_ids("bestvideo", &info).unwrap(),
        ["v-1080"],
        "a format without a codec is not an audio-only one"
    );
    let single = video_request("mp4", None);
    let playlist = AddRequest {
        playlist: true,
        ..single.clone()
    };
    let selector = format_selector(&playlist, &info).unwrap();
    assert_eq!(selected_ids(&single, &info), ["v-1080", "a-m4a"]);
    assert_eq!(
        selected_format_ids(&selector, &info).unwrap(),
        ["v-1080", "a-m4a"],
        "{selector}"
    );
}

#[test]
fn the_evidence_selector_follows_ytdlp_for_a_format_without_the_filtered_field() {
    let info = media_info_from_json(&json!({"formats": [
        {"format_id": "v-noheight", "vcodec": "avc1.4d401f", "acodec": "none"},
        {"format_id": "a-main", "vcodec": "none"},
        {"format_id": "a-opus", "vcodec": "none", "acodec": "opus"}
    ]}))
    .unwrap();
    let ids = |selector: &str| selected_format_ids(selector, &info).ok();

    assert_eq!(ids("bestvideo[height<=720]"), None);
    assert_eq!(
        ids("bestvideo[height<=?720]"),
        Some(vec!["v-noheight".to_string()])
    );
    assert_eq!(ids("bestaudio[acodec~='^(vorbis)']"), None);
    assert_eq!(
        ids("bestaudio[acodec~=?'^(vorbis)']"),
        Some(vec!["a-main".to_string()]),
        "the rendition without a codec passes, the reported Opus one does not"
    );
}

/// The picker keeps the selected audio language for a playlist; the sampled entry's format ids
/// would fail every entry that has other ids.
#[test]
fn a_playlist_with_an_audio_language_does_not_pin_the_sampled_entrys_ids() {
    let sampled = media_info_from_json(&json!({"formats": [
        {"format_id": "f-avc", "height": 720, "vcodec": "avc1.64001f", "acodec": "none"},
        {"format_id": "f-en", "vcodec": "none", "acodec": "mp4a.40.2", "language": "en"},
        {"format_id": "f-tr", "vcodec": "none", "acodec": "mp4a.40.2", "language": "tr"}
    ]}))
    .unwrap();
    let other = media_info_from_json(&json!({"formats": [
        {"format_id": "s-137", "height": 720, "vcodec": "avc1.4d401f", "acodec": "none"},
        {"format_id": "s-en", "vcodec": "none", "acodec": "mp4a.40.2", "language": "en"},
        {"format_id": "s-tr", "vcodec": "none", "acodec": "mp4a.40.2", "language": "tr"}
    ]}))
    .unwrap();
    let mut request = AddRequest {
        url: "https://example.test/playlist".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        playlist: true,
        max_height: Some(720),
        audio_language: Some("tr".into()),
        ..AddRequest::default()
    };

    let selector = format_selector(&request, &sampled).unwrap();
    assert!(selector.contains("[language=tr]"), "{selector}");
    assert!(
        !selector.contains("f-avc") && !selector.contains("f-tr"),
        "{selector}"
    );
    assert_eq!(
        selected_format_ids(&selector, &other).unwrap(),
        ["s-137", "s-tr"]
    );

    request.playlist = false;
    assert_eq!(format_selector(&request, &sampled).unwrap(), "f-avc+f-tr");
}

/// A playlist entry that reports no height is the last resort under the limit, behind every
/// entry format that reports one; a single item with an exact height stays strict.
#[test]
fn a_playlist_with_an_audio_language_and_a_height_limit_takes_a_format_without_a_height_last() {
    let audio = |video: Vec<Value>| {
        let mut formats = video;
        formats.extend([
            json!({"format_id": "a-en", "vcodec": "none", "acodec": "opus", "language": "en"}),
            json!({"format_id": "a-tr", "vcodec": "none", "acodec": "opus", "language": "tr"}),
        ]);
        media_info_from_json(&json!({ "formats": formats })).unwrap()
    };
    let known = audio(vec![
        json!({"format_id": "v-360", "height": 360, "vcodec": "vp9", "acodec": "none"}),
        json!({"format_id": "v-unknown", "vcodec": "vp9", "acodec": "none"}),
    ]);
    let unknown = audio(vec![
        json!({"format_id": "v-unknown", "vcodec": "vp9", "acodec": "none"}),
    ]);
    let mut request = AddRequest {
        url: "https://example.test/playlist".into(),
        kind: DownloadKind::Video,
        playlist: true,
        max_height: Some(480),
        audio_language: Some("tr".into()),
        ..AddRequest::default()
    };

    let selector = format_selector(&request, &known).unwrap();
    assert_eq!(
        selected_format_ids(&selector, &known).unwrap(),
        ["v-360", "a-tr"],
        "{selector}: a format that fits wins over one without a height"
    );
    assert_eq!(
        selected_format_ids(&selector, &unknown).unwrap(),
        ["v-unknown", "a-tr"],
        "{selector}"
    );

    request.playlist = false;
    request.exact_height = Some(360);
    request.max_height = Some(360);
    assert_eq!(
        format_selector(&request, &known).unwrap(),
        "bestvideo[height=360]+bestaudio[language=tr]/best[height=360][language=tr]"
    );
}

#[test]
fn a_converted_audio_file_is_not_compared_with_the_source_track() {
    let info = media_info_from_json(&json!({"formats": [
        {"format_id": "audio-tr", "vcodec": "none", "acodec": "opus", "language": "tr"}
    ]}))
    .unwrap();
    let mut request = AddRequest {
        kind: DownloadKind::Audio,
        audio_format: Some("mp3".into()),
        audio_format_id: Some("audio-tr".into()),
        audio_language: Some("tr".into()),
        ..AddRequest::default()
    };
    let mp3 = json!({"streams": [{"codec_type": "audio", "codec_name": "mp3"}],
        "format": {"duration": "2"}});

    validate_probe(&mp3, &request, &info).unwrap();
    assert!(!stream_postprocess_needed(&request).unwrap());

    // The original keeps the track, so it is still compared and tagged.
    request.audio_format = None;
    assert!(stream_postprocess_needed(&request).unwrap());
    let opus = |tag: Value| {
        json!({"streams": [{"codec_type": "audio", "codec_name": "opus", "tags": tag}],
            "format": {"duration": "2"}})
    };
    validate_probe(&opus(json!({"language": "tur"})), &request, &info).unwrap();
    assert!(validate_probe(&mp3, &request, &info).is_err());
    let untagged = validate_probe(&opus(json!({})), &request, &info).unwrap_err();
    assert_eq!(
        crate::error_codes::code_of(&untagged),
        Some(crate::error_codes::MED_016)
    );
}

#[test]
fn an_m4a_output_tags_the_selected_language_with_its_three_letter_code() {
    let request = AddRequest {
        kind: DownloadKind::Audio,
        audio_format_id: Some("audio-tr".into()),
        audio_language: Some("tr".into()),
        ..AddRequest::default()
    };
    let args = selected_output_args(
        Path::new("media.m4a"),
        &[],
        Path::new("selected-output.m4a"),
        &request,
        1,
        None,
    );
    let tag = args
        .windows(2)
        .find(|pair| pair[0] == "-metadata:s:a:0")
        .map(|pair| pair[1].as_str());
    assert_eq!(tag, Some("language=tur"), "{args:?}");
}

#[test]
fn every_ffmpeg_input_carries_its_own_protocol_whitelist() {
    fn assert_each_input_is_guarded(args: &[String], whitelist: &str, inputs: usize) {
        let at: Vec<usize> = (0..args.len()).filter(|i| args[*i] == "-i").collect();
        assert_eq!(at.len(), inputs, "{args:?}");
        for index in at {
            assert_eq!(
                args[index - 2..index],
                ["-protocol_whitelist", whitelist],
                "the input {} has no whitelist of its own",
                args[index + 1]
            );
        }
    }
    let stream = |file: &str, role: &str| crate::browser_transfer::StreamFile {
        path: PathBuf::from(file),
        role: role.into(),
        format_id: None,
        language: None,
    };
    let request = AddRequest {
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        ..AddRequest::default()
    };
    let streams = [
        stream("video.bin", "video"),
        stream("audio.bin", "audio"),
        stream("subtitle.bin", "subtitle"),
    ];
    let mux = browser_mux_args(&request, &streams, Path::new("out.tmp"), false);
    assert_each_input_is_guarded(&mux, "file,crypto,data", 3);

    let subtitles = [PathBuf::from("s0.txt"), PathBuf::from("s1.txt")];
    let tagged = selected_output_args(
        Path::new("media.mp4"),
        &subtitles,
        Path::new("selected-output.mp4"),
        &request,
        0,
        None,
    );
    assert_each_input_is_guarded(&tagged, "file,pipe", 3);
}

/// The one place that starts FFmpeg and ffprobe tells them which formats an input may have.
#[test]
fn every_start_of_ffmpeg_and_ffprobe_limits_the_formats_of_every_input() {
    let folder = crate::test_http::TempDir::new("tool-formats");
    let started = |tool: &str, args: &[&str]| {
        let tool = folder.0.join(tool);
        fs::write(&tool, "@echo %*\r\n").unwrap();
        let args = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        let control = TransferControl::default();
        let result = run_capture(&tool, &args, b"", Duration::from_secs(30), &control).unwrap();
        // Windows quotes what holds a comma for a script.
        let said = String::from_utf8(result.stdout).unwrap();
        said.trim().replace('"', "")
    };
    let limit = format!("-format_whitelist {MEDIA_FORMATS}");

    assert_eq!(
        started("ffprobe.cmd", &["-show_streams", "file"]),
        format!("{limit} -show_streams file")
    );
    let args = [
        &["-y", "-i", "a", "-f", "concat", "-safe", "0", "-i", "list"][..],
        &["-format_whitelist", "jpeg_pipe", "-i", "cover"],
        &["-i", "b", "-f", "mp4", "out"],
    ];
    assert_eq!(
        started("ffmpeg.cmd", &args.concat()),
        format!(
            "-y {limit} -i a -f concat -safe 0 -format_whitelist concat,{MEDIA_FORMATS} -i list \
             -format_whitelist jpeg_pipe -i cover {limit} -i b -f mp4 out"
        )
    );
    assert_eq!(started("yt-dlp.cmd", &["-i", "a"]), "-i a");
}

/// yt-dlp starts FFmpeg on the files it has downloaded, too.
#[test]
fn the_tool_is_told_which_formats_its_own_ffmpeg_may_read() {
    let run = "echo %* > \"%~dp0args.txt\"\r\n>&2 echo ERROR: ended\r\nexit /b 1\r\n";
    let scripted = ScriptedTools::new(&[analysis_answer(), run.into()]);
    let request = AddRequest {
        url: FRAME.into(),
        kind: DownloadKind::Video,
        ..AddRequest::default()
    };
    let output = scripted.root.join("film");
    let job = (scripted, request, output);
    assert!(start_scripted(&job).is_err(), "the scripted download fails");
    let args = fs::read_to_string(job.0.root.join("args.txt")).unwrap();
    let options = format!("SSDownloadFormats:when=playlist;formats={MEDIA_FORMATS}");
    assert!(args.contains("--use-postprocessor"), "{args}");
    assert!(args.contains(&options), "{args}");
    assert!(args.contains("--plugin-dirs"), "{args}");
    assert!(!args.contains("manifests="), "{args}");

    // The folder is named whole: any other computer can have one whose name starts alike.
    let folder = Path::new(r"C:\Local; Files\ssdownload-pinned-source-1");
    let [_, options] = tool_format_options(Some(folder));
    let (_, address) = options.rsplit_once(";manifests=").unwrap();
    assert_eq!(
        hex::decode(address).unwrap(),
        b"file:///C:/Local;%20Files/ssdownload-pinned-source-1/"
    );
}

/// This computer does not let ffprobe list the packets, which says nothing of missing segments.
#[test]
fn a_search_for_missing_segments_that_could_not_be_made_is_no_result() {
    let scripted = ScriptedTools::new(&[]);
    let file = scripted.root.join("media.mp4");
    fs::write(&file, "a download").unwrap();
    let searched = |said: &str| {
        let answer = format!("@>&2 echo {said}\r\n@exit /b 1\r\n");
        fs::write(scripted.root.join("ffprobe.cmd"), answer).unwrap();
        verify_segments_present(&file, None, &scripted.tools, &TransferControl::default())
    };
    assert!(searched("media.mp4: Cannot allocate memory").is_err());
    assert!(searched("Invalid data found when processing input").is_ok());
}

#[test]
fn the_processing_state_comes_from_the_tool_stage_not_the_phase_text() {
    let mut seen = Vec::new();
    let mut completed = HashSet::new();
    let mut last_path = None;
    let mut gauge = DownloadGauge::new(0);
    for line in [
        format!("{PROGRESS_PREFIX}downloading	100	1000"),
        format!("{PROGRESS_PREFIX}finished	1000	1000"),
        format!("{POSTPROCESS_PREFIX}started"),
    ] {
        process::handle_machine_line(
            &line,
            Instant::now(),
            &mut |value| seen.push((value.processing, value.phase_name)),
            &mut completed,
            &mut last_path,
            &mut gauge,
        );
    }
    assert_eq!(
        seen,
        [
            (false, "downloading media"),
            (true, "processing media"),
            (true, "processing with ffmpeg")
        ]
    );
}

/// The list leaves out a phase that only repeats its state, which it knows by the plain phase of
/// the state; a transfer that words the same activity differently shows "Processing - Processing
/// the media".
#[test]
fn a_transfer_that_only_downloads_or_processes_reports_the_plain_phase_of_that_state() {
    use crate::model::JobState;
    for info in crate::i18n::LANGUAGES.iter() {
        crate::i18n::with_language(info.code, || {
            let mut seen = Vec::new();
            let mut gauge = DownloadGauge::new(0);
            for line in [
                format!("{PROGRESS_PREFIX}downloading	100	1000"),
                format!("{PROGRESS_PREFIX}finished	1000	1000"),
                format!("{POSTPROCESS_PREFIX}started"),
            ] {
                process::handle_machine_line(
                    &line,
                    Instant::now(),
                    &mut |value| seen.push((value.processing, value.phase)),
                    &mut HashSet::new(),
                    &mut None,
                    &mut gauge,
                );
            }
            let state = |processing| {
                if processing {
                    JobState::Processing
                } else {
                    JobState::Downloading
                }
            };
            assert_eq!(seen.len(), 3, "{}", info.code);
            for (processing, phase) in seen {
                assert_eq!(
                    Some(phase.as_str()),
                    state(processing).plain_phase(),
                    "{}: {processing}",
                    info.code
                );
            }
        });
    }
}

/// Plays a tool's progress lines into the monitor's gauge on a clock the test moves, waking the
/// monitor every 100 ms between the lines as its loop does.
struct Replay {
    origin: Instant,
    now: Duration,
    gauge: DownloadGauge,
    completed: HashSet<PathBuf>,
    last_path: Option<PathBuf>,
    events: Vec<(Duration, TransferProgress)>,
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

impl Replay {
    fn new() -> Self {
        Self::after_files(0)
    }

    /// A run of the tool that starts with `finished` bytes of files finished before it.
    fn after_files(finished: u64) -> Self {
        let gauge = DownloadGauge::new(finished);
        Self {
            origin: Instant::now(),
            now: Duration::ZERO,
            gauge,
            completed: HashSet::new(),
            last_path: None,
            events: Vec::new(),
        }
    }

    fn wait_until(&mut self, to: Duration) {
        while self.now + ms(100) <= to {
            self.now += ms(100);
            if let Some(update) = self.gauge.repeat(self.origin + self.now) {
                self.events.push((self.now, update));
            }
        }
    }

    fn line(&mut self, at: Duration, fields: &str) {
        self.feed(at, &format!("{PROGRESS_PREFIX}{fields}"));
    }

    fn marker(&mut self, at: Duration, status: &str) {
        self.feed(at, &format!("{POSTPROCESS_PREFIX}{status}"));
    }

    fn feed(&mut self, at: Duration, line: &str) {
        self.wait_until(at);
        self.now = self.now.max(at);
        let events = &mut self.events;
        process::handle_machine_line(
            line,
            self.origin + at,
            &mut |update| events.push((at, update)),
            &mut self.completed,
            &mut self.last_path,
            &mut self.gauge,
        );
    }

    /// One line every 100 ms for `seconds` at `rate` bytes a second, counting on from `start`.
    fn flow(&mut self, from: Duration, seconds: u64, rate: u64, start: u64, total: u64) {
        for step in 1..=seconds * 10 {
            self.line(
                from + ms(step * 100),
                &format!("downloading\t{}\t{total}", start + step * rate / 10),
            );
        }
    }
}

/// The lines are what yt-dlp 2026.10.26 printed (their offset in ms from the first line) for 300
/// HLS fragments over 4 connections, from the start, the middle and the end of the run. The
/// counts of its download threads reach the line out of order (36863840, then 36860768). Its
/// own speed on the last line was 10323959.
#[test]
fn the_speed_follows_the_bytes_of_recorded_progress_lines_whatever_their_order() {
    let recorded = [
        (0, "downloading\t1024\t37200000.0"),
        (1, "downloading\t3072\t37507200.0"),
        (2, "downloading\t7168\t38121600.0"),
        (1767, "downloading\t18235168\t37206227.027027026"),
        (1768, "downloading\t18243360\t37214529.72972973"),
        (3578, "downloading\t36828000\t37325252.52525253"),
        (3582, "downloading\t36829024\t37200000.0"),
        (3583, "downloading\t36831072\t37201030.872483216"),
        (3585, "downloading\t36835168\t37203092.61744966"),
        (3586, "downloading\t36843360\t37207216.10738255"),
        (3589, "downloading\t36844384\t37215463.087248325"),
        (3590, "downloading\t36861792\t37232987.91946309"),
        (3591, "downloading\t36863840\t37234018.79194631"),
        (3592, "downloading\t36860768\t37216493.95973154"),
        (3593, "downloading\t36869984\t37238142.281879194"),
        (3594, "downloading\t36902752\t37242265.77181208"),
        (3596, "downloading\t36910944\t37275253.691275164"),
        (3597, "downloading\t36970432\t37283500.67114094"),
        (3597, "downloading\t36986816\t37343387.91946309"),
        (3599, "downloading\t36865888\t37236080.536912754"),
        (3600, "downloading\t37019584\t37359881.87919463"),
        (3600, "downloading\t37023680\t37392869.798657715"),
        (3603, "downloading\t37031872\t37396993.2885906"),
        (3605, "downloading\t37091360\t37405240.26845638"),
        (3605, "downloading\t37107744\t37339826.08695652"),
        (3607, "downloading\t37091360\t37465127.51677852"),
        (3607, "downloading\t37140512\t37356264.88294314"),
        (3608, "downloading\t37200000\t37389142.47491639"),
        (3610, "downloading\t37200000\t37448829.431438126"),
        (3612, "downloading\t37200000\t37324000.0"),
    ];
    let mut replay = Replay::new();
    for (at, fields) in recorded {
        replay.line(ms(at), fields);
    }
    let last = &replay.events.last().unwrap().1;
    assert_eq!(last.downloaded, 37_200_000);
    assert!(
        last.speed.abs_diff(10_323_959) < 10_323_959 / 20,
        "{}",
        last.speed
    );
    assert_eq!(last.eta, Some(0));
}

/// A source that answers 429 after a few seconds of service makes yt-dlp wait out its retries:
/// 100 segments of 124000 bytes arrive within 1.5 s, then nothing for 17 s. The tool's own speed
/// and time left read 0 and unknown at the first line of every burst.
#[test]
fn a_source_that_sends_in_bursts_keeps_a_speed_and_a_time_left_between_them() {
    const BURST: u64 = 12_400_000;
    let mut replay = Replay::new();
    for burst in 0..8 {
        let start = ms(burst * 18_500);
        for step in 1..=15 {
            replay.line(
                start + ms(step * 100),
                &format!(
                    "downloading\t{}\t154318396",
                    burst * BURST + step * BURST / 15
                ),
            );
        }
    }
    replay.wait_until(ms(8 * 18_500));

    let average = BURST as f64 / 18.5;
    let later: Vec<_> = replay
        .events
        .iter()
        .filter(|(at, _)| *at >= ms(40_000))
        .collect();
    assert!(later.len() > 100, "{}", later.len());
    for (at, update) in later {
        let speed = update.speed as f64;
        assert!(
            speed > 0.75 * average && speed < 1.4 * average,
            "{at:?}: {update:?}"
        );
        assert!(update.eta.is_some(), "{at:?}: {update:?}");
    }
}

#[test]
fn a_download_that_stops_reads_a_falling_speed_that_ends_at_zero() {
    let mut replay = Replay::new();
    replay.flow(Duration::ZERO, 10, 2_000_000, 0, 100_000_000);
    replay.wait_until(ms(100_000));

    let silent: Vec<_> = replay
        .events
        .iter()
        .filter(|(at, _)| *at > ms(10_000))
        .collect();
    assert!(silent.len() >= 85, "{}", silent.len());
    assert!(
        silent
            .windows(2)
            .all(|pair| pair[1].1.speed <= pair[0].1.speed),
        "the speed rose while no byte arrived"
    );
    let at = |seconds: u64| {
        silent
            .iter()
            .find(|(at, _)| *at >= ms(10_000 + seconds * 1000))
            .unwrap()
            .1
            .clone()
    };
    assert!(at(2).speed > 1_000_000 && at(2).eta.is_some());
    assert!(at(30).speed > 0);
    let end = &silent.last().unwrap().1;
    assert_eq!((end.speed, end.eta), (0, None));
}

#[test]
fn a_steady_download_follows_a_change_of_its_rate_within_seconds() {
    let mut replay = Replay::new();
    replay.flow(Duration::ZERO, 30, 1_000_000, 0, 100_000_000);
    replay.flow(ms(30_000), 10, 250_000, 30_000_000, 100_000_000);

    let (_, update) = replay
        .events
        .iter()
        .find(|(at, _)| *at >= ms(38_000))
        .unwrap();
    assert!(update.speed.abs_diff(250_000) < 25_000, "{}", update.speed);
}

#[test]
fn the_next_stream_of_a_download_is_measured_from_its_own_start() {
    let mut replay = Replay::new();
    replay.flow(Duration::ZERO, 5, 1_000_000, 0, 5_000_000);
    replay.line(ms(5_000), "finished\t5000000\t5000000");
    replay.flow(ms(5_000), 3, 1_000_000, 0, 3_000_000);

    let (_, update) = replay.events.last().unwrap();
    assert!(!update.processing);
    assert!(
        update.speed.abs_diff(1_000_000) < 100_000,
        "{}",
        update.speed
    );
}

#[test]
fn the_time_left_of_the_next_stream_counts_the_bytes_of_the_stream_before() {
    let mut replay = Replay::new();
    replay.flow(Duration::ZERO, 5, 1_000_000, 0, 5_000_000);
    replay.line(ms(5_000), "finished\t5000000\t5000000");
    replay.flow(ms(5_000), 3, 1_000_000, 0, 10_000_000);

    let (_, update) = replay.events.last().unwrap();
    assert_eq!(
        (update.downloaded, update.total),
        (8_000_000, Some(15_000_000))
    );
    let left = update.eta.unwrap();
    assert!((6..=8).contains(&left), "{left}");
}

/// A download that starts over inside one run (a server that ignores the range of a resumed
/// request) counts from zero without a finished stream.
#[test]
fn a_download_that_starts_over_is_measured_afresh() {
    let mut replay = Replay::new();
    replay.flow(Duration::ZERO, 100, 1_000_000, 0, 400_000_000);
    replay.flow(ms(100_000), 70, 1_000_000, 0, 400_000_000);

    assert_one_megabyte_a_second_after(&replay, ms(100_000));
}

/// The size of the playlist items finished before it is part of the displayed count but not of
/// the stream's own.
#[test]
fn a_playlist_item_that_starts_over_is_measured_afresh() {
    let mut replay = Replay::after_files(300_000_000);
    replay.flow(Duration::ZERO, 100, 1_000_000, 0, 400_000_000);
    replay.flow(ms(100_000), 70, 1_000_000, 0, 400_000_000);

    assert_one_megabyte_a_second_after(&replay, ms(100_000));
}

fn assert_one_megabyte_a_second_after(replay: &Replay, restart: Duration) {
    for seconds in [10, 30, 50, 70] {
        let (_, update) = replay
            .events
            .iter()
            .find(|(at, _)| *at >= restart + ms(seconds * 1000))
            .unwrap();
        assert!(
            update.speed.abs_diff(1_000_000) < 100_000 && update.eta.is_some(),
            "{seconds} s after the restart: {update:?}"
        );
    }
}

/// A fragment retry takes a few MB off the count of a large download: that is no restart, so
/// the measurement goes on.
#[test]
fn a_drop_of_a_few_megabytes_in_a_large_count_is_not_a_restart() {
    let mut replay = Replay::new();
    replay.flow(Duration::ZERO, 100, 1_000_000, 0, 400_000_000);
    replay.line(ms(100_100), "downloading\t95000000\t400000000");
    replay.flow(ms(100_100), 10, 1_000_000, 95_000_000, 400_000_000);

    let (_, update) = replay
        .events
        .iter()
        .find(|(at, _)| *at >= ms(100_600))
        .unwrap();
    assert!(update.speed > 500_000 && update.eta.is_some(), "{update:?}");
}

/// Counts of the tool's threads that arrive late fall behind the highest one by at most a few
/// blocks; early in a download that can be more than half of it.
#[test]
fn a_late_count_early_in_a_download_does_not_restart_the_measurement() {
    let mut replay = Replay::new();
    replay.flow(Duration::ZERO, 2, 200_000, 0, 10_000_000);
    replay.line(ms(2_050), "downloading\t50000\t10000000");
    replay.flow(ms(2_050), 8, 200_000, 400_000, 10_000_000);

    let (_, update) = replay
        .events
        .iter()
        .find(|(at, _)| *at >= ms(2_500))
        .unwrap();
    assert!(update.speed.abs_diff(200_000) < 20_000, "{}", update.speed);
}

/// The lines are what yt-dlp 2026.10.26 printed (their offset in ms from the first line) for a
/// master playlist with a video and a separate audio playlist: 326932 bytes of video, then
/// 110168 bytes of audio, merged by FFmpeg into a file of 387271 bytes. Each stream counts from
/// zero, and the counts of the tool's threads arrive out of order (112384, then 86056).
const VIDEO_THEN_AUDIO: [(u64, &str); 33] = [
    (0, "downloading\t1024\t313584.0"),
    (1, "downloading\t3072\t319728.0"),
    (2, "downloading\t7168\t332016.0"),
    (3, "downloading\t15360\t356592.0"),
    (4, "downloading\t31744\t405744.0"),
    (6, "downloading\t32768\t526608.0"),
    (12, "downloading\t85032\t833424.0"),
    (12, "downloading\t110336\t852480.0"),
    (12, "downloading\t112384\t991392.0"),
    (13, "downloading\t86056\t828288.0"),
    (15, "downloading\t116480\t1003680.0"),
    (17, "downloading\t126720\t520272.0"),
    (21, "downloading\t171776\t416816.0"),
    (23, "downloading\t216200\t495888.0"),
    (28, "downloading\t216200\t542192.0"),
    (34, "downloading\t217224\t326668.80000000005"),
    (40, "downloading\t273248\t365990.4"),
    (43, "downloading\t326932\t430411.19999999995"),
    (45, "downloading\t326932\t381640.0"),
    (72, "finished\t326932\t326932"),
    (102, "downloading\t1024\t126336.0"),
    (103, "downloading\t3072\t133504.0"),
    (107, "downloading\t16384\t183680.0"),
    (113, "downloading\t34432\t361508.0"),
    (117, "downloading\t67004\t595364.0"),
    (119, "downloading\t40380\t390180.0"),
    (120, "downloading\t69880\t298340.0"),
    (123, "downloading\t72568\t211437.3333333333"),
    (131, "downloading\t73508\t102911.2"),
    (143, "downloading\t107104\t146230.0"),
    (145, "downloading\t110168\t125528.0"),
    (147, "downloading\t110168\t128592.0"),
    (171, "finished\t110168\t110168"),
];

#[test]
fn the_count_of_a_job_with_two_streams_only_rises_and_ends_at_their_bytes() {
    let mut replay = Replay::new();
    for (at, fields) in VIDEO_THEN_AUDIO {
        replay.line(ms(at), fields);
    }

    let counts: Vec<_> = replay
        .events
        .iter()
        .map(|(_, update)| update.downloaded)
        .collect();
    assert!(
        counts.windows(2).all(|pair| pair[0] <= pair[1]),
        "{counts:?}"
    );
    assert_eq!(counts.last(), Some(&(326_932 + 110_168)));
}

#[test]
fn the_size_of_a_job_with_two_streams_adds_up_the_streams() {
    let mut replay = Replay::new();
    for (at, fields) in VIDEO_THEN_AUDIO {
        replay.line(ms(at), fields);
    }

    let (_, update) = replay
        .events
        .iter()
        .find(|(_, update)| update.downloaded == 326_932 + 73_508)
        .unwrap();
    assert_eq!(update.total, Some(326_932 + 102_911));
}

#[test]
fn a_post_processor_marker_keeps_the_count_of_the_job() {
    let mut replay = Replay::after_files(1_000);
    for (at, fields) in VIDEO_THEN_AUDIO {
        replay.line(ms(at), fields);
    }
    replay.marker(ms(180), "started");

    let (_, update) = replay.events.last().unwrap();
    assert!(update.processing);
    assert_eq!(update.downloaded, 1_000 + 326_932 + 110_168);
}

/// Runs a PowerShell script as the tool and returns when each progress update reached the
/// monitor's callback.
fn updates_from_script(
    script: &str,
    live: Option<&mut LiveRecordingGauge>,
) -> Vec<(Instant, TransferProgress)> {
    let args = vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        script.to_owned(),
    ];
    let mut running =
        RunningDownload::spawn_with_proxy(Path::new("powershell.exe"), &args, b"", None).unwrap();
    let mut updates = Vec::new();
    let outcome = monitor_download(
        &mut running,
        &TransferControl::default(),
        &mut |update| updates.push((Instant::now(), update)),
        &mut HashSet::new(),
        &mut None,
        live,
    )
    .unwrap();
    assert!(matches!(outcome, MonitorOutcome::Exited(status) if status.success()));
    updates
}

/// Five lines 300 ms apart, then 3 s of silence before the tool exits.
const SLOW_THEN_SILENT: &str = "$p = \"SSDOWNLOAD_PROGRESS`tdownloading`t\"; \
    foreach ($i in 1..5) { [Console]::Out.WriteLine(\"$p$($i * 500000)`t10000000\"); \
    [Console]::Out.Flush(); Start-Sleep -Milliseconds 300 }; Start-Sleep -Seconds 3";

#[test]
fn lines_a_tool_writes_slowly_reach_the_callback_as_they_are_written() {
    let updates = updates_from_script(SLOW_THEN_SILENT, None);

    let arrival = |downloaded| {
        updates
            .iter()
            .find(|(_, update)| update.downloaded == downloaded)
            .unwrap()
            .0
    };
    let spread = arrival(2_500_000).duration_since(arrival(500_000));
    assert!(spread >= Duration::from_millis(1000), "{spread:?}");
}

#[test]
fn a_silent_tool_does_not_freeze_the_progress() {
    let updates = updates_from_script(SLOW_THEN_SILENT, None);

    let last_line = updates
        .iter()
        .position(|(_, update)| update.downloaded == 2_500_000)
        .unwrap();
    let repeats: Vec<_> = updates[last_line + 1..].iter().collect();
    assert!(repeats.len() >= 2, "{}", repeats.len());
    let silence = repeats
        .last()
        .unwrap()
        .0
        .duration_since(updates[last_line].0);
    assert!(silence >= Duration::from_millis(1800), "{silence:?}");
    for (_, update) in &repeats {
        assert_eq!(update.downloaded, 2_500_000);
        assert!(update.speed > 0 && update.eta.is_some(), "{update:?}");
    }
    assert!(repeats
        .windows(2)
        .all(|pair| pair[1].1.speed <= pair[0].1.speed));
}

fn tool_running(script: &str) -> RunningDownload {
    let args = vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        script.to_owned(),
    ];
    RunningDownload::spawn_with_proxy(Path::new("powershell.exe"), &args, b"", None).unwrap()
}

/// yt-dlp prints its post-processor markers on stderr, because --print keeps stdout for its
/// own lines.
#[test]
fn a_post_processor_marker_on_stderr_reaches_the_progress() {
    let mut running =
        tool_running("[Console]::Error.WriteLine(\"SSDOWNLOAD_POSTPROCESS`tstarted\")");
    let mut updates = Vec::new();
    // A phase and the plain phase that differ in wording still read alike in Turkish.
    let outcome = crate::i18n::with_language("en", || {
        monitor_download(
            &mut running,
            &TransferControl::default(),
            &mut |update| updates.push(update),
            &mut HashSet::new(),
            &mut None,
            None,
        )
    })
    .unwrap();

    assert!(matches!(outcome, MonitorOutcome::Exited(status) if status.success()));
    let phase = crate::i18n::with_language("en", || {
        crate::model::JobState::Processing.plain_phase().unwrap()
    });
    assert!(
        updates.iter().any(|update| update.processing
            && update.phase == phase
            && update.phase_name == "processing with ffmpeg"),
        "{updates:?}"
    );
}

/// FFmpeg prints nothing while it merges or converts a large file, and opens no connection.
#[test]
fn a_silent_post_processor_is_stalled_by_its_own_limit_not_the_transfer_limit() {
    let mut running = tool_running(
        "[Console]::Out.WriteLine('ready'); [Console]::Out.Flush(); \
         Start-Sleep -Milliseconds 500; \
         [Console]::Error.WriteLine(\"SSDOWNLOAD_POSTPROCESS`tstarted\"); \
         [Console]::Error.Flush(); Start-Sleep -Seconds 20",
    );
    // The limits count from the moment the tool is known to run.
    running.lines.recv_timeout(Duration::from_secs(30)).unwrap();
    running.stall_limit = Duration::from_secs(4);
    running.postprocess_stall_limit = Duration::from_secs(8);

    let began = Instant::now();
    let outcome = monitor_download(
        &mut running,
        &TransferControl::default(),
        &mut |_| {},
        &mut HashSet::new(),
        &mut None,
        None,
    )
    .unwrap();

    assert!(matches!(outcome, MonitorOutcome::Stalled));
    assert!(
        began.elapsed() >= Duration::from_secs(6),
        "{:?}",
        began.elapsed()
    );
}

/// The tool's own counter of a live job covers one stream: it neither alternates with the size
/// of the recording nor is repeated while the tool is silent.
#[test]
fn a_live_recording_reports_only_its_own_size() {
    let folder = recording_folder();
    let mut recording = LiveRecordingGauge::new(&folder.0);

    let updates = updates_from_script(SLOW_THEN_SILENT, Some(&mut recording));

    assert!(updates.len() >= 3, "{}", updates.len());
    for (_, update) in &updates {
        assert_eq!(update.downloaded, 2048, "{update:?}");
    }
}

/// The tool post-processes a recording that has ended: its markers report the job as processing,
/// and the recording's size must not take the state back to downloading every second.
#[test]
fn a_live_recording_that_the_tool_post_processes_stays_in_processing() {
    let folder = recording_folder();
    let mut recording = LiveRecordingGauge::new(&folder.0);
    let mut running = tool_running(
        "[Console]::Error.WriteLine(\"SSDOWNLOAD_POSTPROCESS`tstarted\"); \
         [Console]::Error.Flush(); Start-Sleep -Seconds 3",
    );
    let mut updates = Vec::new();
    let outcome = monitor_download(
        &mut running,
        &TransferControl::default(),
        &mut |update| updates.push(update),
        &mut HashSet::new(),
        &mut None,
        Some(&mut recording),
    )
    .unwrap();

    assert!(matches!(outcome, MonitorOutcome::Exited(status) if status.success()));
    let processing = updates.iter().position(|update| update.processing).unwrap();
    let after = &updates[processing..];
    assert!(after.iter().all(|update| update.processing), "{after:?}");
}

const LIVE_TOOL_LINE: &str = "SSDOWNLOAD_PROGRESS\tdownloading\t9999999\t10000000";

fn recording_folder() -> crate::test_http::TempDir {
    let folder = crate::test_http::TempDir::new("live-recording");
    fs::write(folder.0.join("media.mp4.part"), vec![0u8; 2048]).unwrap();
    folder
}

/// A tool that has exited already, so that the monitor's exit check finds it on its first pass.
fn exited_tool() -> RunningDownload {
    let args = vec!["/C".into(), "exit 0".into()];
    let mut running =
        RunningDownload::spawn_with_proxy(Path::new("cmd.exe"), &args, b"", None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while running.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the tool never exited");
        thread::sleep(Duration::from_millis(20));
    }
    running
}

/// What the monitor reports for `running` as a live recording of a folder that holds 2048
/// bytes; `after_update` runs on the monitor's thread after each update.
fn live_updates(
    mut running: RunningDownload,
    mut after_update: impl FnMut(),
) -> Vec<TransferProgress> {
    let folder = recording_folder();
    let mut recording = LiveRecordingGauge::new(&folder.0);
    let mut updates = Vec::new();
    let outcome = monitor_download(
        &mut running,
        &TransferControl::default(),
        &mut |update| {
            updates.push(update);
            after_update();
        },
        &mut HashSet::new(),
        &mut None,
        Some(&mut recording),
    )
    .unwrap();
    assert!(matches!(outcome, MonitorOutcome::Exited(_)));
    assert!(!updates.is_empty());
    for update in &updates {
        assert_eq!(update.downloaded, 2048, "{update:?}");
    }
    updates
}

/// A line that waits in the queue when the monitor starts is read by the drain at the top of
/// its loop.
#[test]
fn a_live_progress_line_in_the_queue_is_not_reported() {
    let mut running = exited_tool();
    let (sender, lines) = mpsc::sync_channel(8);
    sender.send(LIVE_TOOL_LINE.into()).unwrap();
    running.lines = lines;

    live_updates(running, || {});
}

/// A line that arrives while the monitor reports, after it has read the queue and before it
/// finds that the tool exited, is read by the drain after the exit.
#[test]
fn a_live_progress_line_that_arrives_before_the_exit_check_is_not_reported() {
    let mut running = exited_tool();
    let (sender, lines) = mpsc::sync_channel(8);
    running.lines = lines;
    let mut sent = false;

    live_updates(running, || {
        if !std::mem::replace(&mut sent, true) {
            sender.send(LIVE_TOOL_LINE.into()).unwrap();
        }
    });
}

/// A line that arrives while the monitor waits for the tool's workers is read by the drain
/// after them.
#[test]
fn a_live_progress_line_that_arrives_while_the_workers_are_joined_is_not_reported() {
    let mut running = exited_tool();
    let (sender, lines) = mpsc::sync_channel(8);
    running.lines = lines;
    running.stdin_thread = Some(thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        sender.send(LIVE_TOOL_LINE.into()).unwrap();
        Ok(())
    }));

    live_updates(running, || {});
}

#[test]
fn a_failure_is_classified_alike_in_every_interface_language() {
    let request = AddRequest {
        url: "https://page.example/watch".into(),
        ..AddRequest::default()
    };
    let timeout = crate::error_codes::definition(crate::error_codes::NET_007).unwrap();
    let english = |stage: &str| {
        classify_download_error(
            &format!("{stage}: SSD-NET-007 {}", timeout.message_en),
            &request,
        )
    };
    assert_eq!(english("media segment"), ("medya parçası", "timeout"));
    assert_eq!(english("discovery"), ("keşif", "timeout"));
    let messages: Vec<_> = {
        let (tr, en) = (timeout.message_tr, timeout.message_en);
        crate::i18n::wordings(tr, en).collect()
    };
    for (tr, en) in FAILURE_STAGES {
        for (stage, message) in crate::i18n::wordings(tr, en).zip(&messages) {
            assert_eq!(
                classify_download_error(&format!("{stage}: SSD-NET-007 {message}"), &request),
                english(en),
                "{stage}: {message}"
            );
        }
    }
}

#[test]
fn an_ffmpeg_progress_report_gives_the_output_time_of_its_out_time_us_lines() {
    // A block of FFmpeg 8.1's `-progress pipe:1` report; `out_time_ms` is in microseconds too.
    let block = "bitrate= 152.5kbits/s\ntotal_size=572688\nout_time_us=30037333\n\
                 out_time_ms=30037333\nout_time=00:00:30.037333\ndup_frames=0\n\
                 drop_frames=0\nspeed= 132x\nprogress=end";
    let times = block.lines().filter_map(reported_time).collect::<Vec<_>>();
    assert_eq!(times, [Duration::from_micros(30_037_333)]);
    // Before the first output, and while the first timestamps lie before zero.
    assert_eq!(reported_time("out_time_us=N/A"), None);
    assert_eq!(reported_time("out_time_us=-23220"), None);
}

#[test]
fn a_line_cut_at_the_limit_is_flagged_by_the_reader_not_by_its_marker_text() {
    let lines: Vec<_> = process::cut_lines("short\nabcdefghij\nlast".as_bytes(), 6)
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        lines,
        [
            ("short".to_string(), false),
            ("abcdef".to_string(), true),
            ("last".to_string(), false)
        ]
    );
}

#[test]
fn the_source_gives_the_lengths_that_can_confirm_a_stream() {
    let lengths = |edit: &dyn Fn(&mut MediaInfo)| {
        let mut info = MediaInfo {
            duration: Some(10.04),
            ..MediaInfo::default()
        };
        edit(&mut info);
        source_lengths(&AddRequest::default(), &info)
    };
    let both = |video: &[f64], audio: &[f64]| SourceLengths {
        video: video.to_vec(),
        audio: audio.to_vec(),
    };

    assert_eq!(lengths(&|_| {}), both(&[10.04], &[10.04]));
    // A source duration without playlist lengths, or with an unusable one, gives none.
    assert_eq!(lengths(&|info| info.duration = None), both(&[], &[]));
    assert_eq!(lengths(&|info| info.duration = Some(0.0)), both(&[], &[]));
    assert_eq!(
        lengths(&|info| info.duration = Some(f64::NAN)),
        both(&[], &[])
    );
    // The playlists' lengths are given for their own kind and replace the duration there, the
    // tolerance the source has is no length.
    assert_eq!(
        lengths(&|info| {
            info.duration_tolerance = Some(2.25);
            info.declared_video_durations = vec![10.54];
            info.declared_audio_durations = vec![10.0, 0.0, f64::NAN, 9.34];
        }),
        both(&[10.54], &[10.0, 9.34])
    );
    assert_eq!(
        lengths(&|info| info.declared_video_durations = vec![10.54]),
        both(&[10.54], &[10.04])
    );
    assert_eq!(
        lengths(&|info| info.is_live = true),
        SourceLengths::default()
    );
    let playlist = AddRequest {
        playlist: true,
        ..AddRequest::default()
    };
    let info = MediaInfo {
        duration: Some(10.04),
        ..MediaInfo::default()
    };
    assert_eq!(source_lengths(&playlist, &info), SourceLengths::default());
}

#[test]
fn a_stream_is_confirmed_by_its_own_end_not_by_the_ends_of_the_others() {
    let stream = |index: u64, kind: &str, start: f64, duration: f64| {
        json!({
            "index": index,
            "codec_type": kind,
            "start_time": format!("{start:.6}"),
            "duration": format!("{duration:.6}"),
        })
    };
    let rounded = |stop: Option<f64>| stop.map(|stop| (stop * 1000.0).round() / 1000.0);
    let stops_in = |probe: Value, lengths: &SourceLengths| -> Vec<Option<f64>> {
        decoded_streams(&probe, lengths)
            .iter()
            .map(|stream| rounded(stream.stop))
            .collect()
    };
    let same = |length: f64| SourceLengths {
        video: vec![length],
        audio: vec![length],
    };
    let stops = |streams: Vec<Value>, lengths: &SourceLengths| {
        stops_in(json!({ "streams": streams }), lengths)
    };

    // The video is complete; the audio ends 0.7 s before it, which can be a truncated download.
    let video_and_audio = vec![stream(0, "video", 0.0, 10.0), stream(1, "audio", 0.0, 9.3)];
    assert_eq!(
        stops(video_and_audio.clone(), &same(10.04)),
        [Some(9.5), None]
    );
    // Within half a second of the source's length, the audio is complete as well.
    assert_eq!(
        stops(
            vec![stream(0, "video", 0.0, 10.0), stream(1, "audio", 0.0, 9.6)],
            &same(10.04)
        ),
        [Some(9.5), Some(9.1)]
    );
    // Nothing is left out where the source gives no length.
    assert_eq!(
        stops(video_and_audio.clone(), &SourceLengths::default()),
        [None, None]
    );
    // A length in whole seconds confirms nothing, however close the stream ends to it.
    assert_eq!(stops(video_and_audio.clone(), &same(10.0)), [None, None]);
    // Each kind is held to its own playlist: the audio playlist declares 9.34 s.
    let own = SourceLengths {
        video: vec![10.04],
        audio: vec![9.34],
    };
    assert_eq!(stops(video_and_audio.clone(), &own), [Some(9.5), Some(8.8)]);
    // Whole seconds declared for the audio confirm nothing, and the video's length is not the
    // audio's.
    let rounded_audio = SourceLengths {
        video: vec![10.04],
        audio: vec![9.0],
    };
    assert_eq!(stops(video_and_audio, &rounded_audio), [Some(9.5), None]);
    // The longest length of the kind holds a stream. A kind can list the lengths of several
    // playlists, and a stream that was cut short is not confirmed by a shorter one of them.
    let several = SourceLengths {
        video: vec![9.04],
        audio: vec![9.04, 10.04],
    };
    let cut_short = vec![stream(0, "video", 0.0, 9.0), stream(1, "audio", 0.0, 8.98)];
    assert_eq!(stops(cut_short.clone(), &several), [Some(8.5), None]);
    let own_playlist = SourceLengths {
        video: vec![9.04],
        audio: vec![9.04],
    };
    assert_eq!(stops(cut_short, &own_playlist), [Some(8.5), Some(8.48)]);
    // A whole-second longest length confirms nothing, a fractional one far from the stream does
    // not hide anything, and a stream that reaches the longest one is confirmed.
    let rounded_longest = SourceLengths {
        video: vec![600.5, 601.0],
        audio: vec![600.5, 601.0],
    };
    assert_eq!(
        stops(vec![stream(0, "video", 0.0, 600.2)], &rounded_longest),
        [None]
    );
    let two = SourceLengths {
        video: vec![10.0, 600.5],
        audio: vec![10.0, 600.5],
    };
    assert_eq!(stops(vec![stream(0, "video", 0.0, 9.9)], &two), [None]);
    assert_eq!(
        stops(vec![stream(0, "video", 0.0, 600.2)], &two),
        [Some(599.7)]
    );
    // Ends count from the earliest audio or video start; subtitles and data are not decoded.
    assert_eq!(
        stops(
            vec![
                stream(0, "video", 1.4, 10.0),
                stream(1, "audio", 2.4, 8.896),
                stream(2, "subtitle", 1.4, 10.0),
            ],
            &same(10.04)
        ),
        [Some(9.5), Some(9.396)]
    );
    // Decoding is counted from the start of the container. A subtitle that starts before the
    // video and audio puts that start before them, and every stop lies that much later.
    assert_eq!(
        stops_in(
            json!({
                "format": { "start_time": "0.000000" },
                "streams": [
                    stream(0, "video", 0.8, 10.0),
                    stream(1, "audio", 0.8, 9.9),
                    stream(2, "subtitle", 0.0, 0.5),
                ],
            }),
            &same(10.04)
        ),
        [Some(10.3), Some(10.2)]
    );
    // A container start after the first stream is not used.
    assert_eq!(
        stops_in(
            json!({
                "format": { "start_time": "1.000000" },
                "streams": [stream(0, "video", 0.5, 10.0)],
            }),
            &same(10.04)
        ),
        [Some(9.5)]
    );
    // A stream of a second or less is decoded in full; one just over it is not.
    assert_eq!(
        stops(vec![stream(0, "video", 0.0, 1.0)], &same(1.04)),
        [None]
    );
    assert_eq!(
        stops(vec![stream(0, "video", 0.0, 1.2)], &same(1.54)),
        [Some(0.7)]
    );
    // A stream without a length is decoded in full.
    assert_eq!(
        stops(
            vec![json!({ "index": 0, "codec_type": "audio" })],
            &same(10.04)
        ),
        [None]
    );
}

#[test]
fn a_matroska_stream_tag_is_the_end_of_the_stream_not_its_length() {
    let tagged = |start: &str, tag: &str| {
        stream_time_span(&json!({
            "start_time": start,
            "tags": { "DURATION": tag },
        }))
    };

    // Audio that starts 1 s late and ends at 11 s in a file whose video runs from 0 to 11 s.
    assert_eq!(tagged("1.000000", "00:00:11.000000000"), Some((1.0, 11.0)));
    assert_eq!(tagged("0.000000", "00:00:11.000000000"), Some((0.0, 11.0)));
    assert_eq!(tagged("11.000000", "00:00:11.000000000"), None);
    // A duration the stream carries itself is a length and wins over the tag.
    assert_eq!(
        stream_time_span(&json!({
            "start_time": "1.000000",
            "duration": "9.000000",
            "tags": { "DURATION": "00:00:11.000000000" },
        })),
        Some((1.0, 10.0))
    );
}

#[test]
fn every_stream_is_decoded_up_to_half_a_second_before_its_own_end() {
    let stream = |index, stop| DecodedStream { index, stop };
    let args = |streams: &[DecodedStream], from: f64, window: Option<f64>| {
        decode_outputs(streams, from, window).join(" ")
    };

    // No stream is confirmed: one output for all audio and video, as long as the section.
    let unconfirmed = [stream(0, None), stream(1, None)];
    assert_eq!(
        args(&unconfirmed, 8.0, Some(2.0)),
        "-t 2.000 -map 0:V? -map 0:a? -f null -"
    );
    assert_eq!(
        args(&unconfirmed, 0.0, None),
        "-map 0:V? -map 0:a? -f null -"
    );

    // Both are confirmed: the video stops at 9.5 s and the audio at 8.8 s.
    let both = [stream(0, Some(9.5)), stream(1, Some(8.8))];
    assert_eq!(
        args(&both, 8.0, Some(2.0)),
        "-t 1.500 -map 0:0 -f null - -t 0.800 -map 0:1 -f null -"
    );
    assert_eq!(
        args(&both, 0.0, Some(2.0)),
        "-t 2.000 -map 0:0 -f null - -t 2.000 -map 0:1 -f null -"
    );
    assert_eq!(
        args(&both, 0.0, None),
        "-t 9.500 -map 0:0 -f null - -t 8.800 -map 0:1 -f null -"
    );
    // Only the video is confirmed: the audio is decoded to its end.
    let video_only = [stream(0, Some(9.5)), stream(1, None)];
    assert_eq!(
        args(&video_only, 8.0, Some(2.0)),
        "-t 1.500 -map 0:0 -f null - -t 2.000 -map 0:1 -f null -"
    );
    assert_eq!(
        args(&video_only, 0.0, None),
        "-t 9.500 -map 0:0 -f null - -map 0:1 -f null -"
    );
    // A stream that has ended before the section starts, or has less than 0.1 s left in it, is
    // not decoded in it; one that is decoded to its end is decoded for the whole section.
    let ended = [stream(0, Some(9.5)), stream(1, Some(7.8)), stream(2, None)];
    assert_eq!(
        args(&ended, 8.0, Some(2.0)),
        "-t 1.500 -map 0:0 -f null - -t 2.000 -map 0:2 -f null -"
    );
    let short = [
        stream(0, Some(0.2)),
        stream(1, Some(0.12)),
        stream(2, Some(0.05)),
    ];
    assert_eq!(
        args(&short, 0.0, Some(2.0)),
        "-t 0.200 -map 0:0 -f null - -t 0.120 -map 0:1 -f null -"
    );
    assert_eq!(args(&[stream(0, Some(0.05))], 0.0, Some(2.0)), "");
    // A confirmed stream always has something to decode from the start, so a full verification
    // never ends up with nothing to run.
    assert_eq!(
        args(&[stream(0, Some(0.55))], 0.0, None),
        "-t 0.550 -map 0:0 -f null -"
    );
}

#[test]
fn an_evidence_request_is_sent_only_with_a_millisecond_or_more_left() {
    let now = Instant::now();
    let mut budget = EvidenceBudget {
        deadline: now + Duration::from_micros(500),
        requests: 0,
        bytes: 0,
    };
    assert_eq!(budget.request_timeout_at(now), None);
    assert_eq!(
        budget.requests, 0,
        "a request that is not sent is not counted"
    );
    budget.deadline = now + Duration::from_millis(3);
    assert_eq!(
        budget.request_timeout_at(now),
        Some(Duration::from_millis(3))
    );
    assert_eq!(budget.requests, 1);
    budget.deadline = now + Duration::from_secs(15);
    assert_eq!(
        budget.request_timeout_at(now),
        Some(SOURCE_EVIDENCE_REQUEST_TIMEOUT),
        "a request is never given more than its own limit"
    );
}

const FRAME: &str = "https://player.example/embed/frame.html";
const EMBEDDING_PAGE: &str = "https://clips.example/watch/7";

fn framed_media(top_page_url: Option<&str>) -> InspectRequest {
    InspectRequest {
        url: FRAME.into(),
        headers: [("Accept".to_owned(), "*/*".to_owned())].into(),
        referer: Some("https://clips.example/".into()),
        page_url: Some(FRAME.into()),
        top_page_url: top_page_url.map(Into::into),
        playlist: true,
        ..InspectRequest::default()
    }
}

/// What the tool prints when it has no extractor for an address.
fn unsupported(address: &str) -> String {
    format!("WARNING: [generic] Falling back on generic information extractor\nERROR: Unsupported URL: {address}")
}

/// Runs the fallback against a tool that supports only the addresses in `supported` and fails
/// every other with `failure(address)`; returns the outcome and every request the tool was asked.
fn analyse_with(
    request: &InspectRequest,
    supported: &[&str],
    failure: impl Fn(&str) -> String,
) -> (Result<(&'static str, String)>, Vec<InspectRequest>) {
    let mut asked = Vec::new();
    let outcome = analyse_with_page_fallback(request, |attempt| {
        asked.push(attempt.clone());
        Ok(if supported.contains(&attempt.url.as_str()) {
            Run::Done("analysis")
        } else {
            Run::Failed {
                stderr: failure(&attempt.url),
                redactions: Vec::new(),
            }
        })
    });
    (outcome, asked)
}

#[test]
fn an_address_the_tool_does_not_support_is_analysed_as_the_page_that_embeds_it() {
    let request = framed_media(Some(EMBEDDING_PAGE));
    let (outcome, asked) = analyse_with(&request, &[EMBEDDING_PAGE], unsupported);
    assert_eq!(
        outcome.unwrap(),
        ("analysis", EMBEDDING_PAGE.to_owned()),
        "the answer says which address it is for"
    );
    assert_eq!(asked.len(), 2);
    let wire = |request: &InspectRequest| serde_json::to_value(request).unwrap();
    assert_eq!(wire(&asked[0]), wire(&request));
    assert_eq!(
        wire(&asked[1]),
        wire(&InspectRequest {
            url: EMBEDDING_PAGE.into(),
            top_page_url: None,
            ..request
        }),
        "the page is analysed under the request's own context and without a page to fall back to"
    );
}

#[test]
fn only_the_top_page_is_a_page_to_fall_back_to_not_the_page_the_handoff_came_from() {
    // The page of a handoff is the page an embed the page lists, or a media address of the top
    // document, was handed over from: analysing it could answer with another video of that
    // page than the one the user acted on.
    for page_url in [EMBEDDING_PAGE, "https://player.example/embed/outer.html"] {
        let request = InspectRequest {
            url: FRAME.into(),
            page_url: Some(page_url.into()),
            ..InspectRequest::default()
        };
        let (error, asked) = crate::i18n::with_language("en", || {
            let (outcome, asked) = analyse_with(&request, &[page_url], unsupported);
            (format!("{:#}", outcome.unwrap_err()), asked)
        });
        assert_eq!(
            error,
            format!("SSD-MED-006 Media analysis failed: ERROR: Unsupported URL: {FRAME}"),
            "{page_url}"
        );
        assert_eq!(asked.len(), 1, "{page_url}");
    }

    // The top page named beside it is analysed, whatever page the handoff came from.
    let framed = InspectRequest {
        url: FRAME.into(),
        page_url: Some("https://player.example/embed/outer.html".into()),
        top_page_url: Some(EMBEDDING_PAGE.into()),
        ..InspectRequest::default()
    };
    let supported = [EMBEDDING_PAGE, "https://player.example/embed/outer.html"];
    let (outcome, asked) = analyse_with(&framed, &supported, unsupported);
    assert_eq!(outcome.unwrap(), ("analysis", EMBEDDING_PAGE.to_owned()));
    assert_eq!(
        asked.iter().map(|ask| ask.url.as_str()).collect::<Vec<_>>(),
        [FRAME, EMBEDDING_PAGE]
    );
}

#[test]
fn an_address_the_tool_supports_is_analysed_once_whatever_page_embeds_it() {
    let (outcome, asked) = analyse_with(
        &framed_media(Some(EMBEDDING_PAGE)),
        &[FRAME, EMBEDDING_PAGE],
        unsupported,
    );
    assert_eq!(outcome.unwrap(), ("analysis", FRAME.to_owned()));
    assert_eq!(asked.len(), 1);
}

#[test]
fn only_the_unsupported_address_answer_sends_the_analysis_to_the_page() {
    let request = framed_media(Some(EMBEDDING_PAGE));
    for stderr in [
        "ERROR: [generic] Unable to download webpage: HTTP Error 404: Not Found",
        "ERROR: [generic] Unable to download webpage: HTTP Error 403: Forbidden",
        "ERROR: Sign in to confirm you're not a bot",
        "ERROR: This video is DRM protected",
        // The same words about another address, which a redirect led to, are no answer for this one.
        "ERROR: Unsupported URL: https://elsewhere.example/other.html",
        // Only the final error decides: an earlier unsupported address ended in another way.
        "ERROR: Unsupported URL: https://player.example/embed/frame.html\nERROR: [generic] Unable to download webpage: timed out",
    ] {
        let (outcome, asked) = analyse_with(&request, &[EMBEDDING_PAGE], |_| stderr.to_owned());
        assert!(outcome.is_err(), "{stderr}");
        assert_eq!(asked.len(), 1, "{stderr}");
    }
}

#[test]
fn a_failure_other_than_unsupported_keeps_its_own_code() {
    let (outcome, _) = analyse_with(
        &framed_media(Some(EMBEDDING_PAGE)),
        &[EMBEDDING_PAGE],
        |_| "ERROR: [generic] Unable to download webpage: HTTP Error 403: Forbidden".into(),
    );
    assert_eq!(
        code_of(&outcome.unwrap_err()),
        Some(crate::error_codes::MED_007)
    );
}

#[test]
fn no_page_to_fall_back_to_leaves_the_analysis_as_it_was() {
    let equal = framed_media(Some(FRAME));
    let invalid_page = framed_media(Some("ftp://clips.example/watch/7"));
    let unparsable = framed_media(Some("watch/7"));
    for request in [framed_media(None), equal, invalid_page, unparsable] {
        let (error, asked) = crate::i18n::with_language("en", || {
            let (outcome, asked) = analyse_with(&request, &[EMBEDDING_PAGE], unsupported);
            (format!("{:#}", outcome.unwrap_err()), asked)
        });
        assert_eq!(
            error,
            format!("SSD-MED-006 Media analysis failed: ERROR: Unsupported URL: {FRAME}"),
            "{:?}",
            request.top_page_url
        );
        assert_eq!(asked.len(), 1, "{:?}", request.top_page_url);
    }
}

#[test]
fn the_page_is_asked_once_even_when_the_tool_does_not_support_it_either() {
    let request = framed_media(Some(EMBEDDING_PAGE));
    let (error, asked) = crate::i18n::with_language("en", || {
        let (outcome, asked) = analyse_with(&request, &[], unsupported);
        (format!("{:#}", outcome.unwrap_err()), asked)
    });
    assert_eq!(
        error,
        format!("SSD-MED-006 Media analysis failed: ERROR: Unsupported URL: {EMBEDDING_PAGE}"),
        "the last answer is the one reported"
    );
    assert_eq!(
        asked.iter().map(|ask| ask.url.as_str()).collect::<Vec<_>>(),
        [FRAME, EMBEDDING_PAGE]
    );
    assert_eq!(
        asked[1].top_page_url, None,
        "the page has no page to fall back to"
    );
}

#[test]
fn a_run_that_cannot_complete_is_not_retried_on_the_page() {
    let mut asked = 0;
    let outcome = analyse_with_page_fallback::<()>(&framed_media(Some(EMBEDDING_PAGE)), |_| {
        asked += 1;
        Err(anyhow!("the tool could not be started"))
    });
    assert!(outcome.is_err());
    assert_eq!(asked, 1);
}

#[test]
fn the_tool_names_an_address_the_way_it_was_given() {
    assert!(unsupported_url(&unsupported(FRAME), FRAME));
    assert!(unsupported_url(
        "ERROR: [generic] Unsupported URL: https://player.example/embed/frame.html  \n",
        FRAME
    ));
    // The same address spelled as the tool normalizes it.
    assert!(unsupported_url(
        "ERROR: Unsupported URL: https://PLAYER.example:443/embed/frame.html",
        FRAME
    ));
    assert!(!unsupported_url(
        "ERROR: Unsupported URL: https://player.example/embed/other.html",
        FRAME
    ));
    assert!(!unsupported_url("ERROR: Unsupported URL", FRAME));
    assert!(!unsupported_url("", FRAME));
}

/// Media tools that are scripts. The yt-dlp answers its calls in turn from `answers` (a call
/// beyond them fails) and keeps the configuration each call received on its standard input, which
/// is where the address it works on is given. FFmpeg and ffprobe answer as they do to a file that
/// is no media.
struct ScriptedTools {
    root: PathBuf,
    tools: Arc<tools::VerifiedTools>,
}

/// Whether the arguments of a call have the generic extractor impersonate a client, and whether
/// they have every request do so.
type Impersonation = (bool, bool);

impl ScriptedTools {
    fn new(answers: &[String]) -> Self {
        let root =
            std::env::temp_dir().join(format!("ssdownload-scripted-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("analysis.json"),
            json!({
                "id": "film",
                "title": "Film",
                "webpage_url": EMBEDDING_PAGE,
                "extractor_key": "Generic",
                "duration": 10.0,
                "formats": [{
                    "format_id": "18",
                    "ext": "mp4",
                    "protocol": "https",
                    "url": "https://media.example/film.mp4",
                    "vcodec": "avc1.64001e",
                    "acodec": "mp4a.40.2",
                    "width": 640,
                    "height": 360,
                }],
            })
            .to_string(),
        )
        .unwrap();
        let mut script = format!(
            "@echo off\r\nset n=1\r\n:find\r\nif exist \"%~dp0call%n%.txt\" set /a n+=1 & goto find\r\n\
             findstr \"^\" > \"%~dp0call%n%.txt\"\r\nsetlocal enabledelayedexpansion\r\n\
             echo !cmdcmdline!>\"%~dp0args%n%.txt\"\r\nendlocal\r\n\
             if %n% GTR {} goto failure\r\ngoto answer%n%\r\n",
            answers.len()
        );
        for (index, answer) in answers.iter().enumerate() {
            script.push_str(&format!(":answer{}\r\n{answer}", index + 1));
        }
        script.push_str(":failure\r\n>&2 echo ERROR: the download stops here\r\nexit /b 1\r\n");
        let yt_dlp = root.join("yt-dlp.cmd");
        fs::write(&yt_dlp, script).unwrap();
        let [ffmpeg, ffprobe] =
            [("ffmpeg.cmd", -1094995529), ("ffprobe.cmd", 1)].map(|(name, code)| {
                let answer = format!(
                    "@>&2 echo Invalid data found when processing input\r\n@exit /b {code}\r\n"
                );
                fs::write(root.join(name), answer).unwrap();
                root.join(name)
            });
        let tools = Arc::new(tools::VerifiedTools::staged(
            yt_dlp,
            "deno".into(),
            ffmpeg,
            ffprobe,
        ));
        Self { root, tools }
    }

    /// The configuration each call received, in the order of the calls.
    fn calls(&self) -> Vec<String> {
        self.recorded("call")
    }

    fn recorded(&self, name: &str) -> Vec<String> {
        (1..)
            .map(|index| self.root.join(format!("{name}{index}.txt")))
            .take_while(|path| path.exists())
            .map(|path| fs::read_to_string(path).unwrap())
            .collect()
    }

    fn impersonations(&self) -> Vec<Impersonation> {
        self.recorded("args")
            .iter()
            .map(|line| {
                (
                    line.contains("--extractor-args generic:impersonate"),
                    line.contains("--impersonate"),
                )
            })
            .collect()
    }
}

impl Drop for ScriptedTools {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// The tool's answer to an address it has no extractor for.
fn unsupported_answer(address: &str) -> String {
    format!(">&2 echo ERROR: [generic] Unsupported URL: {address}\r\nexit /b 1\r\n")
}

/// The tool's answer with one video.
fn analysis_answer() -> String {
    "type \"%~dp0analysis.json\"\r\nexit /b 0\r\n".to_owned()
}

fn names(call: &str, address: &str) -> bool {
    call.lines()
        .any(|line| line.trim().trim_matches('"') == address)
}

#[test]
fn the_analysis_says_which_page_it_was_made_for_when_that_is_not_the_requested_address() {
    let analyse = |answers: &[String], request: &InspectRequest| {
        let scripted = ScriptedTools::new(answers);
        let outcome = inspect_document_with_tools(
            request,
            None,
            &scripted.tools,
            &TransferControl::default(),
            &NetworkGovernor::new(2),
        );
        (outcome, scripted.calls())
    };

    let (outcome, calls) = analyse(
        &[unsupported_answer(FRAME), analysis_answer()],
        &framed_media(Some(EMBEDDING_PAGE)),
    );
    let (_, info) = outcome.unwrap();
    assert_eq!(info.analysed_url.as_deref(), Some(EMBEDDING_PAGE));
    assert_eq!(calls.len(), 2);
    assert!(names(&calls[0], FRAME) && names(&calls[1], EMBEDDING_PAGE));

    let (outcome, calls) = analyse(&[analysis_answer()], &framed_media(Some(EMBEDDING_PAGE)));
    assert_eq!(outcome.unwrap().1.analysed_url, None);
    assert_eq!(calls.len(), 1);

    // The page the handoff came from is no page that embeds the frame: the answer stays the
    // tool's own, and the page is never asked.
    let handed_over_from = InspectRequest {
        page_url: Some(EMBEDDING_PAGE.into()),
        ..framed_media(None)
    };
    let (outcome, calls) = analyse(
        &[unsupported_answer(FRAME), analysis_answer()],
        &handed_over_from,
    );
    assert_eq!(
        code_of(&outcome.unwrap_err()),
        Some(crate::error_codes::MED_006)
    );
    assert_eq!(calls.len(), 1);
}

#[test]
fn a_download_runs_the_tool_on_the_page_it_analysed_instead_of_the_frame_it_could_not_use() {
    let download = |answers: &[String]| {
        let scripted = ScriptedTools::new(answers);
        let request = AddRequest {
            url: FRAME.into(),
            kind: DownloadKind::Video,
            page_url: Some(FRAME.into()),
            top_page_url: Some(EMBEDDING_PAGE.into()),
            ..AddRequest::default()
        };
        let output = scripted.root.join("film");
        let outcome = download_with(
            |_| Ok(scripted.tools.clone()),
            &request,
            &output,
            &TransferControl::default(),
            &NetworkGovernor::new(2),
            &mut |_| {},
            "job-1",
        );
        assert!(outcome.is_err(), "the scripted download fails");
        scripted.calls()
    };

    // The analysis, then the download itself.
    let calls = download(&[unsupported_answer(FRAME), analysis_answer()]);
    assert_eq!(calls.len(), 3);
    assert!(names(&calls[0], FRAME) && names(&calls[1], EMBEDDING_PAGE));
    assert!(
        names(&calls[2], EMBEDDING_PAGE) && !names(&calls[2], FRAME),
        "the download is given the page it analysed, not the frame"
    );

    // A frame the tool supports is downloaded as it is.
    let calls = download(&[analysis_answer()]);
    assert_eq!(calls.len(), 2);
    assert!(
        names(&calls[1], FRAME) && !names(&calls[1], EMBEDDING_PAGE),
        "the download is given the frame the tool supports"
    );
}

/// Tools that analyse a finished HLS playlist of `segments` two-second segments with video and
/// audio in one stream, which a server offers, and then answer the runs that download it with
/// `runs`. A run finds the folder `left` beside its script and the job's work folder as `%%w`.
struct ScriptedStream {
    scripted: ScriptedTools,
    _server: crate::test_http::Server,
    request: AddRequest,
}

impl ScriptedStream {
    fn new(segments: usize, tags: &str, runs: &[&str]) -> Self {
        let mut playlist = format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n{tags}");
        for index in 0..segments {
            playlist.push_str(&format!("#EXTINF:2.0,\ns{index}.ts\n"));
        }
        playlist.push_str("#EXT-X-ENDLIST\n");
        let server = crate::test_http::Server::start(crate::test_http::Config {
            documents: vec![crate::test_http::Document {
                path: "/film.m3u8".into(),
                status: 200,
                headers: vec!["Content-Type: application/vnd.apple.mpegurl".into()],
                body: playlist.into_bytes(),
                unframed: false,
            }],
            ..crate::test_http::Config::default()
        });
        let url = server.url("/film.m3u8");
        let answers = std::iter::once(analysis_answer())
            .chain(runs.iter().map(|run| {
                format!(
                    "for /d %%w in (\"%~dp0.ssdownload-work\\*\") do (\r\n{run}\r\n)\r\n\
                     >&2 echo ERROR: the tool was ended\r\nexit /b 1\r\n"
                )
            }))
            .collect::<Vec<_>>();
        let scripted = ScriptedTools::new(&answers);
        for folder in ["left", "seen"] {
            fs::create_dir(scripted.root.join(folder)).unwrap();
        }
        fs::write(
            scripted.root.join("analysis.json"),
            json!({
                "id": "film", "title": "Film", "webpage_url": url, "extractor_key": "Generic",
                "duration": segments as f64 * 2.0,
                "formats": [{
                    "format_id": "hls", "ext": "mp4", "protocol": "m3u8_native", "url": url,
                    "vcodec": "avc1.64001e", "acodec": "mp4a.40.2", "width": 640, "height": 360,
                }],
            })
            .to_string(),
        )
        .unwrap();
        Self {
            scripted,
            _server: server,
            request: AddRequest {
                url,
                kind: DownloadKind::Video,
                container: Some("mp4".into()),
                ..AddRequest::default()
            },
        }
    }

    fn file(&self, folder: &str, name: &str) -> PathBuf {
        self.scripted.root.join(folder).join(name)
    }

    fn run(&self) -> anyhow::Error {
        self.run_with(&TransferControl::default())
    }

    fn run_with(&self, control: &TransferControl) -> anyhow::Error {
        self.outcome(control)
            .expect_err("every scripted run ends with an error")
    }

    fn outcome(&self, control: &TransferControl) -> Result<TransferResult> {
        self.followed(control, &mut |_| {})
    }

    fn followed(
        &self,
        control: &TransferControl,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<TransferResult> {
        download_with(
            |_| Ok(self.scripted.tools.clone()),
            &self.request,
            &self.scripted.root.join("film"),
            control,
            &NetworkGovernor::new(4),
            progress,
            "job-1",
        )
    }
}

/// A run that ends leaves what is in `left` in the work folder; the next one copies the work
/// folder to `seen` before it does anything.
const LEAVE_FILES: &str = "copy /b /y \"%~dp0left\\*\" \"%%w\\\" > nul";
const SHOW_FILES: &str = "copy /b /y \"%%w\\*\" \"%~dp0seen\\\" > nul";

/// The tool counts the fragments it has downloaded, which run ahead of the ones it has written
/// into the file, so an index it left behind by a kill can name fragments the file lacks.
#[test]
fn a_download_never_continues_behind_fragments_its_file_does_not_hold() {
    const FRAGMENT: usize = 188 * 40;
    // The fragment files a run was told to keep say which fragments the file holds; a run of an
    // earlier version left none.
    for (kept, continued) in [(3, 3), (0, 0)] {
        let stream = ScriptedStream::new(8, "", &[LEAVE_FILES, SHOW_FILES]);
        let fragment = |number: usize| vec![number as u8; FRAGMENT];
        let part = (1..=3).flat_map(fragment).collect::<Vec<_>>();
        fs::write(stream.file("left", "media.mp4.part"), &part).unwrap();
        fs::write(
            stream.file("left", "media.mp4.ytdl"),
            r#"{"downloader": {"current_fragment": {"index": 5}}}"#,
        )
        .unwrap();
        for number in (1..=kept).chain([6]) {
            let name = format!("media.mp4.part-Frag{number}");
            fs::write(stream.file("left", &name), fragment(number)).unwrap();
        }

        stream.run();
        stream.run();

        assert_eq!(stream.scripted.calls().len(), 3);
        let index = fs::read(stream.file("seen", "media.mp4.ytdl")).map_or(0, |state| {
            let state: Value = serde_json::from_slice(&state).unwrap();
            state["downloader"]["current_fragment"]["index"]
                .as_u64()
                .unwrap() as usize
        });
        let held = fs::read(stream.file("seen", "media.mp4.part")).unwrap_or_default();
        assert_eq!(held.len(), index * FRAGMENT, "{kept} kept fragment files");
        assert_eq!(held, part[..held.len()], "{kept} kept fragment files");
        assert_eq!(index, continued, "{kept} kept fragment files");
    }
}

/// A live source that breaks off, a fragment that is gone and a job that starts again each lead to
/// a new run of the tool, which writes to the same file name as the runs before it.
#[test]
fn no_run_of_a_live_recording_writes_over_what_earlier_runs_recorded() {
    let run = |error: &str| {
        format!(
            "for /d %%w in (\"%~dp0.ssdownload-work\\*\") do >\"%%w\\media.mp4.part\" echo run %n%\r\n\
             >&2 echo ERROR: {error}\r\nexit /b 1\r\n"
        )
    };
    let scripted = ScriptedTools::new(&[
        analysis_answer(),
        run("fragment 41 not found, unable to continue"),
        analysis_answer(),
        run("unable to download video data: timed out"),
        // The site says that the stream is over, and the recording cannot be put together here.
        ">&2 echo ERROR: [site] film: The channel is not currently live\r\nexit /b 1\r\n".into(),
        analysis_answer(),
        run("unable to download video data: timed out"),
    ]);
    fs::write(
        scripted.root.join("analysis.json"),
        json!({
            "id": "film", "title": "Film", "webpage_url": FRAME, "extractor_key": "Generic",
            "is_live": true,
            "formats": [{
                "format_id": "hls", "ext": "mp4", "protocol": "m3u8_native",
                "url": "https://media.example/live.m3u8",
                "vcodec": "avc1.64001e", "acodec": "mp4a.40.2", "width": 640, "height": 360,
            }],
        })
        .to_string(),
    )
    .unwrap();
    let request = AddRequest {
        url: FRAME.into(),
        kind: DownloadKind::Video,
        ..AddRequest::default()
    };
    for _ in 0..2 {
        let outcome = download_with(
            |_| Ok(scripted.tools.clone()),
            &request,
            &scripted.root.join("film"),
            &TransferControl::default(),
            &NetworkGovernor::new(2),
            &mut |_| {},
            "job-1",
        );
        assert!(
            outcome.is_err(),
            "nothing here can put the recording together"
        );
    }

    // The runs are the second, the fourth and the seventh call of the tool.
    let workspace = fs::read_dir(scripted.root.join(".ssdownload-work"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut recorded = fs::read_dir(workspace)
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap_or_default())
        .filter(|content| content.starts_with("run "))
        .map(|content| content.trim().to_owned())
        .collect::<Vec<_>>();
    recorded.sort();
    assert_eq!(recorded, ["run 2", "run 4", "run 7"]);
}

/// The tool ends with an error when an entry of a list is not available and prints the others all
/// the same.
#[test]
fn a_playlist_with_an_unavailable_entry_is_analysed_without_it() {
    let answer = ">\"%~dp0arguments.txt\" echo %*\r\ntype \"%~dp0analysis.json\"\r\n\
                  >&2 echo ERROR: [site] b: Private video\r\nexit /b 1\r\n";
    let analyse = |playlist, items| {
        let scripted = ScriptedTools::new(&[answer.to_owned()]);
        let clip = |index: u32| {
            json!({"id": index, "title": format!("Clip {index}"), "playlist_index": index,
                "formats": [{"format_id": "18", "ext": "mp4", "url": "https://media.example/a.mp4",
                    "vcodec": "avc1", "acodec": "mp4a.40.2"}]})
        };
        fs::write(
            scripted.root.join("analysis.json"),
            json!({"_type": "playlist", "title": "List", "requested_entries": [2, 3],
                "entries": [null, clip(3)]})
            .to_string(),
        )
        .unwrap();
        let request = InspectRequest {
            url: EMBEDDING_PAGE.into(),
            playlist,
            ..InspectRequest::default()
        };
        let outcome = inspect_document_with_tools(
            &request,
            items,
            &scripted.tools,
            &TransferControl::default(),
            &NetworkGovernor::new(2),
        );
        let arguments = fs::read_to_string(scripted.root.join("arguments.txt")).unwrap();
        (outcome, arguments)
    };

    let (outcome, arguments) = analyse(true, Some("2-3"));
    let (document, info) = outcome.unwrap_or_else(|error| panic!("{error:#}"));
    assert_eq!(info.title, "List");
    let entries = entry_infos(&document);
    assert!(entries["002"].is_none());
    assert_eq!(entries["003"].as_ref().unwrap().title, "Clip 3");
    assert!(arguments.contains("--playlist-items 2-3"), "{arguments}");

    // An error of a single video stays one.
    assert!(analyse(false, None).0.is_err());
}

#[test]
fn an_analysis_is_kept_no_longer_than_it_can_be_used() {
    let analysis = || Some(("key".to_owned(), Instant::now(), json!({}), None));
    let mut recent = analysis();
    release_inspection(&mut recent, INSPECTION_REUSE);
    assert!(recent.is_some(), "a newer analysis stays its own time");
    release_inspection(&mut recent, Duration::ZERO);
    assert!(recent.is_none());
}

#[test]
fn a_height_limit_holds_for_the_shorter_side_of_the_picture() {
    let video = |id: &str, width: u32, height: u32| {
        json!({"format_id": id, "ext": "mp4", "width": width, "height": height,
            "vcodec": "avc1.640028", "acodec": "none"})
    };
    let sound = json!({"format_id": "a", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2"});
    let upright = [
        sound.clone(),
        video("720", 720, 1280),
        video("1080", 1080, 1920),
        video("1440", 1440, 2560),
    ];
    let wide = [
        sound,
        video("720", 1280, 720),
        video("1080", 1920, 1080),
        video("1440", 2560, 1440),
    ];
    for formats in [upright, wide] {
        let info = media_info_from_json(&json!({"formats": formats})).unwrap();
        for (container, playlist) in [(None, false), (Some("mp4"), false), (Some("mp4"), true)] {
            let request = AddRequest {
                url: EMBEDDING_PAGE.into(),
                kind: DownloadKind::Video,
                container: container.map(Into::into),
                max_height: Some(1080),
                playlist,
                ..AddRequest::default()
            };
            let ids = selected_formats(&request, &info)
                .into_iter()
                .map(|format| format.id.as_str())
                .collect::<Vec<_>>();
            assert_eq!(ids, ["1080", "a"], "{container:?} {playlist} {formats:?}");
        }
    }

    let request = AddRequest {
        kind: DownloadKind::Video,
        max_height: Some(1080),
        ..AddRequest::default()
    };
    let check = |width: u32, height: u32| {
        let probe = json!({"streams": [
            {"codec_type": "video", "codec_name": "h264", "width": width, "height": height},
            {"codec_type": "audio", "codec_name": "aac"}
        ]});
        validate_probe(&probe, &request, &MediaInfo::default())
    };
    assert!(check(1080, 1920).is_ok());
    for (width, height) in [(1440, 2560), (2560, 1440)] {
        let error = check(width, height).unwrap_err().to_string();
        assert!(error.contains("kısa kenarı 1440 piksel"), "{error}");
    }
}

#[test]
fn variants_of_a_language_are_subtitles_of_their_own() {
    let track = |language: &str, automatic| SubtitleSelection {
        language: language.into(),
        automatic,
    };
    let info = media_info_from_json(&json!({
        "formats": [{"format_id": "v", "vcodec": "avc1", "acodec": "aac"}],
        "subtitles": {"zh-Hans": [{"ext": "vtt"}], "zh-Hant": [{"ext": "vtt"}],
            "en": [{"ext": "vtt"}]},
        "automatic_captions": {"en": [{"ext": "vtt"}], "tr": [{"ext": "vtt"}]},
    }))
    .unwrap();
    let check = |subtitle_tracks: Vec<SubtitleSelection>| {
        let request = AddRequest {
            kind: DownloadKind::Video,
            subtitle_tracks,
            ..AddRequest::default()
        };
        validate_track_selection(&request, &info).map(|()| request)
    };

    let request = check(vec![track("zh-Hans", false), track("zh-Hant", false)]).unwrap();
    // MP4 writes one tag for both.
    let probe = |languages: [&str; 2]| {
        let subtitle = |language: &str| {
            json!({"codec_type": "subtitle", "codec_name": "mov_text",
                "tags": {"language": language}})
        };
        json!({"streams": [
            {"codec_type": "video", "codec_name": "h264"},
            {"codec_type": "audio", "codec_name": "aac"},
            subtitle(languages[0]), subtitle(languages[1])
        ]})
    };
    assert!(validate_probe(&probe(["zho", "zho"]), &request, &info).is_ok());
    assert!(validate_probe(&probe(["zho", "eng"]), &request, &info).is_err());

    assert!(check(vec![track("zh-Hans", false), track("zh-hans", false)]).is_err());
    // The tool would take the manual subtitles of the language in place of the automatic ones.
    assert!(check(vec![track("zh-Hans", false), track("en", true)]).is_err());
    assert!(check(vec![track("zh-Hans", false), track("tr", true)]).is_ok());
    assert!(check(vec![track("en", true), track("tr", true)]).is_ok());
}

#[test]
fn a_cookie_without_a_name_does_not_stop_the_download_that_carries_it() {
    let cookie = |name: &str| ScopedCookie {
        name: name.into(),
        value: "value".into(),
        domain: "media.example".into(),
        path: "/".into(),
        ..ScopedCookie::default()
    };
    let cookies = [cookie(""), cookie("session")];

    validate_scoped_cookies(&cookies, None).unwrap();
    let jar = TemporaryCookieJar(write_cookie_jar(&cookies).unwrap());

    let lines = fs::read_to_string(&jar.0).unwrap();
    let cookies_written = lines.lines().filter(|line| line.contains("media.example"));
    assert_eq!(cookies_written.count(), 1, "{lines}");
    let target = Url::parse("https://media.example/film").unwrap();
    assert!(!scoped_cookie_applies(&cookies[0], &target));
    assert!(scoped_cookie_applies(&cookies[1], &target));
    // Any other name that a cookie file cannot hold is still refused.
    assert!(validate_scoped_cookies(&[cookie("a b")], None).is_err());
}

#[test]
fn a_conversion_that_was_cut_off_gives_way_to_the_download_it_reads() {
    let scripted = ScriptedTools::new(&[]);
    let job = |request: &AddRequest, files: &[&str]| {
        let output = scripted.root.join(uuid::Uuid::new_v4().to_string());
        let plan = OutputPlan::new(&output, request, None).unwrap();
        for name in files {
            fs::write(plan.workspace.join(name), b"media").unwrap();
        }
        let job = MediaJob {
            request,
            output: &output,
            toolchain: &scripted.tools,
            control: &TransferControl::default(),
            network: &NetworkGovernor::new(2),
            id: "job-1",
        };
        // Reading the download that is left needs a real tool.
        let _ = complete_finished_files(&job, &plan);
        recorded_files(&plan.workspace, request.playlist).unwrap()
    };
    let video = AddRequest {
        container: Some("mkv".into()),
        ..hls_request()
    };
    assert_eq!(job(&video, &["media.mkv", "media.mp4"]), ["media.mp4"]);
    assert_eq!(job(&video, &["media.mkv"]), ["media.mkv"]);
    let list = AddRequest {
        playlist: true,
        ..video
    };
    assert_eq!(
        job(&list, &["001 - A.mkv", "002 - B.mkv", "002 - B.webm"]),
        ["001 - A.mkv", "002 - B.webm"]
    );
    let audio = |format: Option<&str>| AddRequest {
        url: EMBEDDING_PAGE.into(),
        kind: DownloadKind::Audio,
        audio_format: format.map(Into::into),
        ..AddRequest::default()
    };
    assert_eq!(
        job(&audio(Some("mp3")), &["media.m4a", "media.mp3"]),
        ["media.m4a"]
    );
    assert_eq!(
        job(&audio(None), &["media.opus", "media.webm"]),
        ["media.webm"]
    );
}

/// The app was closed before the download was copied into its container.
#[test]
fn a_finished_download_is_deleted_only_where_it_is_the_reason_that_it_cannot_be_copied() {
    let damaged = ">&2 echo Invalid data found when processing input\r\nexit /b 1\r\n";
    let transport_stream = "echo mpegts\r\nexit /b 0\r\n";
    let full = ">&2 echo Error writing trailer: No space left on device\r\nexit /b 1\r\n";
    let refused = ">&2 echo Cannot allocate memory\r\nexit /b 1\r\n";
    // Windows ends a program it has no memory for with this status.
    let ended = "exit /b -1073741523\r\n";
    for (ffprobe, ffmpeg, kept) in [
        (transport_stream, damaged, false),
        (transport_stream, full, true),
        (transport_stream, refused, true),
        (transport_stream, ended, true),
        (refused, damaged, true),
    ] {
        let scripted = ScriptedTools::new(&[]);
        for (tool, answer) in [("ffprobe.cmd", ffprobe), ("ffmpeg.cmd", ffmpeg)] {
            fs::write(scripted.root.join(tool), format!("@echo off\r\n{answer}")).unwrap();
        }
        let request = hls_request();
        let output = scripted.root.join("film");
        let plan = OutputPlan::new(&output, &request, None).unwrap();
        let download = plan.workspace.join("media.mp4");
        fs::write(&download, b"downloaded").unwrap();
        let job = MediaJob {
            request: &request,
            output: &output,
            toolchain: &scripted.tools,
            control: &TransferControl::default(),
            network: &NetworkGovernor::new(2),
            id: "job-1",
        };

        let completed = complete_finished_files(&job, &plan);

        assert_eq!(completed.is_err(), kept, "{ffprobe}, {ffmpeg}");
        assert_eq!(download.exists(), kept, "{ffprobe}, {ffmpeg}");
        if ffmpeg == full {
            assert!(disk_is_full(&completed.unwrap_err()));
        }
    }
}

/// Only a space that is known and too small is a full disk.
#[test]
fn a_drive_that_does_not_answer_is_not_a_full_one() {
    let missing = std::env::temp_dir().join(format!("ssdownload-gone-{}", uuid::Uuid::new_v4()));
    let error = require_space(&missing.join("film.mp4"), 1).unwrap_err();
    assert!(!disk_is_full(&error), "{error:#}");
    assert!(error.is::<std::io::Error>(), "{error:#}");

    let full = require_space(&std::env::temp_dir().join("film.mp4"), u64::MAX).unwrap_err();
    assert!(disk_is_full(&full), "{full:#}");
}

#[test]
fn only_a_verdict_on_the_file_counts_against_it() {
    use crate::error_codes::{coded_default, MED_011, TRF_012};
    assert!(judges_the_content(&coded_default(TRF_012)));
    assert!(judges_the_content(&anyhow!("the video stream is missing")));
    assert!(!judges_the_content(&coded_default(MED_011)));
    let missing_tool = std::io::Error::from(std::io::ErrorKind::NotFound);
    assert!(!judges_the_content(
        &anyhow::Error::new(missing_tool).context("ffprobe could not be started")
    ));
}

/// The one work folder of a scripted job.
fn scripted_work_folder(scripted: &ScriptedTools) -> PathBuf {
    let mut folders = fs::read_dir(scripted.root.join(".ssdownload-work")).unwrap();
    folders.next().unwrap().unwrap().path()
}

/// Downloads a playlist whose entries are `lists[n]` when the job starts for the n-th time. The run
/// of each start does `actions[n]` in the work folder `%%w`, and then the connection fails.
fn start_playlist(lists: &[Value], actions: &[&str]) -> ScriptedTools {
    let answers = actions
        .iter()
        .flat_map(|action| {
            let run = format!(
                ">\"%~dp0arguments%n%.txt\" echo %*\r\n\
                 for /d %%w in (\"%~dp0.ssdownload-work\\*\") do (\r\n{action}\r\n)\r\n\
                 >&2 echo ERROR: unable to download video data: timed out\r\nexit /b 1\r\n"
            );
            [analysis_answer(), run]
        })
        .collect::<Vec<_>>();
    let scripted = ScriptedTools::new(&answers);
    let request = AddRequest {
        url: EMBEDDING_PAGE.into(),
        kind: DownloadKind::Video,
        playlist: true,
        ..AddRequest::default()
    };
    for entries in lists {
        let list = json!({"_type": "playlist", "title": "List", "entries": entries});
        fs::write(scripted.root.join("analysis.json"), list.to_string()).unwrap();
        let outcome = download_with(
            |_| Ok(scripted.tools.clone()),
            &request,
            &scripted.root.join("list"),
            &TransferControl::default(),
            &NetworkGovernor::new(2),
            &mut |_| {},
            "job-1",
        );
        assert!(outcome.is_err(), "the connection failed");
    }
    scripted
}

fn playlist_item(id: &str, live: bool) -> Value {
    json!({"id": id, "title": "Video", "extractor_key": "Site", "is_live": live,
        "formats": [{"format_id": "18", "ext": "mp4", "url": "https://media.example/a.mp4",
            "vcodec": "avc1", "acodec": "mp4a.40.2"}]})
}

/// The stream of the second item ends while the job is stopped, and the site no longer has it.
#[test]
fn a_recording_in_a_playlist_outlives_its_stream() {
    let clip = playlist_item("a", false);
    let scripted = start_playlist(
        &[json!([clip, playlist_item("b", true)]), json!([clip, null])],
        &[">\"%%w\\002 - Video.mp4.part\" echo recorded", "rem"],
    );

    let workspace = scripted_work_folder(&scripted);
    let recorded = fs::read_to_string(workspace.join("recording-001-now-002 - Video.mp4.part"));
    assert_eq!(recorded.unwrap().trim(), "recorded");
    // A download of the item would go on behind the recording.
    let arguments = fs::read_to_string(scripted.root.join("arguments4.txt")).unwrap();
    assert!(arguments.contains("--playlist-items 1 "), "{arguments}");
}

/// A new item at the top of the list gives every other one the next number, and all of them have
/// one title.
#[test]
fn the_files_of_an_item_follow_it_to_its_new_number() {
    let [new, first, second] = ["new", "a", "b"].map(|id| playlist_item(id, false));
    let scripted = start_playlist(
        &[json!([first, second]), json!([new, first, second])],
        &[
            ">\"%%w\\001 - Video.mp4.part\" echo first\r\n\
             >\"%%w\\002 - Video.mp4.part\" echo second",
            "rem",
        ],
    );

    let workspace = scripted_work_folder(&scripted);
    let content = |name: &str| fs::read_to_string(workspace.join(name)).ok();
    assert_eq!(content("001 - Video.mp4.part"), None);
    assert_eq!(
        content("002 - Video.mp4.part").as_deref(),
        Some("first\r\n")
    );
    assert_eq!(
        content("003 - Video.mp4.part").as_deref(),
        Some("second\r\n")
    );
}

/// YouTube calls a stream `post_live` from its end until the site has processed it.
#[test]
fn a_stream_that_has_ended_is_downloaded_like_any_other_video() {
    let video = |status: &str| {
        serde_json::json!({
            "id": "1", "title": "Match", "duration": 7200.0, "live_status": status,
            "formats": [{"format_id": "18", "url": "https://site.example/v", "ext": "mp4",
                "vcodec": "avc1", "acodec": "mp4a"}]
        })
    };
    for (status, live) in [
        ("is_live", true),
        ("is_upcoming", true),
        ("post_live", false),
    ] {
        let info = media_info_from_json(&video(status)).unwrap();
        assert_eq!(info.is_live, live, "{status}");
    }
    // What the site offers until then can be shorter than the stream was.
    let ended = media_info_from_json(&video("post_live")).unwrap();
    assert_eq!(ended.duration, None);
    let list = serde_json::json!({"entries": [video("is_live"), video("post_live")]});
    let run = LiveRun::new(&MediaInfo::default(), false, &list, true);
    assert_eq!(run.entries, BTreeSet::from(["001".to_owned()]));
}

/// What a recording holds that no tool of a scripted job can read. It is longer than a header.
fn unreadable_recording() -> String {
    "recorded".repeat(10_000)
}

/// Version 1.12.1 left an unfinished file without a record of what it is. By now the address gives a
/// finished playlist. Only a job that recorded a live stream can have left a recording.
#[test]
fn an_unfinished_file_of_an_earlier_version_is_kept_where_it_can_be_a_recording() {
    let start = |was_live: bool| {
        let stream = ScriptedStream::new(8, "", &["rem"]);
        let output = stream.scripted.root.join("film");
        let plan = OutputPlan::new(&output, &stream.request, None).unwrap();
        fs::write(
            plan.workspace.join("media.mp4.part"),
            unreadable_recording(),
        )
        .unwrap();
        let control = TransferControl::default();
        if was_live {
            control.mark_live();
        }
        (stream.outcome(&control), stream)
    };

    let (recording, stream) = start(true);
    let recording = recording.unwrap_or_else(|error| panic!("{error:#}"));
    let published = fs::read_to_string(&recording.path).unwrap();
    assert!(published == unreadable_recording());
    assert!(recording.warning.is_some());
    assert_eq!(stream.scripted.calls().len(), 1);

    // The file is an ordinary download, which begins again.
    let (download, stream) = start(false);
    assert!(download.is_err(), "the scripted download fails");
    assert_eq!(stream.scripted.calls().len(), 2);
}

/// The addresses of a recorded source expire in the middle of the download.
#[test]
fn a_download_with_expired_addresses_keeps_its_segments_and_names_the_refusal() {
    const FRAGMENT: usize = 188 * 40;
    let refused = format!(
        "{LEAVE_FILES}\r\n\
         >&2 echo [download] Got error: HTTP Error 403: Forbidden. Retrying fragment 4 ^(20/20^)...\r\n\
         >&2 echo ERROR: fragment 4 not found, unable to continue\r\nexit /b 1"
    );
    let stream = ScriptedStream::new(8, "", &[&refused, &refused, &refused, &refused]);
    let fragment = |number: usize| vec![number as u8; FRAGMENT];
    let part = (1..=3).flat_map(fragment).collect::<Vec<_>>();
    fs::write(stream.file("left", "media.mp4.part"), &part).unwrap();
    fs::write(
        stream.file("left", "media.mp4.ytdl"),
        r#"{"downloader": {"current_fragment": {"index": 3}}}"#,
    )
    .unwrap();
    for number in 1..=3 {
        let name = format!("media.mp4.part-Frag{number}");
        fs::write(stream.file("left", &name), fragment(number)).unwrap();
    }

    let error = format!("{:#}", stream.run());

    assert!(error.contains("HTTP Error 403"), "{error}");
    let workspace = scripted_work_folder(&stream.scripted);
    let kept = fs::read(workspace.join("media.mp4.part")).expect("the downloaded segments");
    assert_eq!(kept, part);
}

#[test]
fn a_file_the_tools_could_not_check_is_not_called_bad() {
    use std::os::windows::fs::OpenOptionsExt;
    let scripted = ScriptedTools::new(&[]);
    let file = scripted.root.join("media.mp4");
    fs::write(&file, b"a download").unwrap();
    let request = AddRequest {
        kind: DownloadKind::Video,
        ..AddRequest::default()
    };
    // An ffprobe that prints `said` and ends with `code`.
    let checked = |said: &str, code: u32| {
        let ffprobe = scripted.root.join("ffprobe.cmd");
        let script = format!(
            "@echo off\r\n>&2 echo {said}\r\nexit /b {}\r\n",
            code as i32
        );
        fs::write(&ffprobe, script).unwrap();
        let tools =
            tools::VerifiedTools::staged("yt-dlp".into(), "deno".into(), "ffmpeg".into(), ffprobe);
        let job = MediaJob {
            request: &request,
            output: &file,
            toolchain: &tools,
            control: &TransferControl::default(),
            network: &NetworkGovernor::new(2),
            id: "job-1",
        };
        check_file(&job, &request, &MediaInfo::default(), None, &file, None)
    };
    // Windows ends a program it has no memory for with this status.
    assert!(checked("media.mp4", 0xc000_012d).is_err());
    // The processor lacks an instruction the tool was built with.
    assert!(checked("media.mp4", 0xc000_001d).is_err());
    assert!(checked("media.mp4: Permission denied", 1).is_err());
    let damaged = "media.mp4: Invalid data found when processing input";
    // A damaged file can crash a tool, every time it is checked.
    let of_the_file = [(damaged, 1), ("media.mp4", 0xc000_0005)];
    for (said, code) in of_the_file {
        assert!(matches!(checked(said, code), Ok(Check::Rejected(_))));
    }
    // A tool that is refused a part of the file calls the file damaged, or goes wrong itself.
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&file)
        .unwrap();
    for (said, code) in of_the_file {
        assert!(checked(said, code).is_err());
    }
    drop(held);
}

/// Tools that write a recording of four seconds: FFmpeg says `said` and writes a file, and ffprobe
/// counts 1000 packets in what was recorded and `copied` in what FFmpeg wrote.
fn scripted_recorder(said: &str, copied: &str) -> ScriptedTools {
    let mut scripted = ScriptedTools::new(&[]);
    let [ffmpeg, ffprobe] = ["ffmpeg.cmd", "ffprobe.cmd"].map(|name| scripted.root.join(name));
    // The file is the last argument.
    let last = "@echo off\r\n:next\r\nif not \"%~2\"==\"\" (shift & goto next)\r\n";
    let write = format!("{last}>\"%~1\" echo copy\r\n>&2 echo {said}\r\nexit /b 0\r\n");
    fs::write(&ffmpeg, write).unwrap();
    let probe = format!(
        "{last}set count={copied}\r\nif \"%~x1\"==\".part\" set count=1000\r\n\
         echo {{\"streams\":[{{\"codec_type\":\"video\",\"nb_read_packets\":\"%count%\",\
         \"start_time\":\"0\",\"duration\":\"4\"}}]}}\r\n"
    );
    fs::write(&ffprobe, probe).unwrap();
    scripted.tools = Arc::new(tools::VerifiedTools::staged(
        "yt-dlp".into(),
        "deno".into(),
        ffmpeg,
        ffprobe,
    ));
    scripted
}

/// The recording of one run is copied and then written to the finished file. What FFmpeg says and
/// how much of the recording it writes decide whether the recording may be deleted. It is published
/// as it was recorded only if the recording is the reason, and not this computer.
#[test]
fn a_recording_is_deleted_only_for_a_copy_that_holds_all_of_it() {
    let refused = "[in#0/mpegts] Error during demuxing: Permission denied";
    for (said, copied, published) in [
        (refused, "1000", None),
        ("nothing of note", "400", Some("part")),
        ("nothing of note", "1000", Some("mp4")),
    ] {
        let scripted = scripted_recorder(said, copied);
        let request = hls_request();
        let output = scripted.root.join("channel");
        let plan = OutputPlan::new(&output, &request, None).unwrap();
        let recording = plan.workspace.join("recording-001-now-media.mp4.part");
        fs::write(&recording, "recorded").unwrap();
        let job = MediaJob {
            request: &request,
            output: &output,
            toolchain: &scripted.tools,
            control: &TransferControl::default(),
            network: &NetworkGovernor::new(2),
            id: "job-1",
        };
        let run = LiveRun::new(&MediaInfo::default(), false, &Value::Null, false);

        let mut files = HashSet::new();
        let joined = join_recording(&job, &plan, &run, &mut files, &mut None);

        assert_eq!(joined.is_ok(), published.is_some(), "{said}, {copied}");
        let end = files.iter().next().and_then(|file| file.extension());
        assert_eq!(end, published.map(std::ffi::OsStr::new), "{said}, {copied}");
        let deleted = published == Some("mp4");
        assert_eq!(recording.exists(), !deleted, "{said}, {copied}");
    }
}

/// A job of scripted tools with the runs `recorded` in its work folder, whose files are joined.
fn join_scripted(
    scripted: &ScriptedTools,
    last: &LiveRun,
    recorded: &[(&str, usize)],
) -> (Result<Recording>, HashSet<PathBuf>, PathBuf) {
    let request = hls_request();
    let output = scripted.root.join("channel");
    let plan = OutputPlan::new(&output, &request, None).unwrap();
    for (name, bytes) in recorded {
        fs::write(plan.workspace.join(name), vec![0; *bytes]).unwrap();
    }
    let job = MediaJob {
        request: &request,
        output: &output,
        toolchain: &scripted.tools,
        control: &TransferControl::default(),
        network: &NetworkGovernor::new(2),
        id: "job-1",
    };
    let mut files = HashSet::new();
    let joined = join_recording(&job, &plan, last, &mut files, &mut None);
    (joined, files, plan.workspace)
}

/// FFmpeg copies no picture in front of the first keyframe, and nothing can show those.
#[test]
fn a_copy_of_a_recording_lacks_only_the_pictures_in_front_of_the_first_keyframe() {
    for (kind, copied, opening, whole) in [
        ("video", "1000", 0, true),
        ("video", "979", 21, true),
        ("video", "950", 0, false),
        ("video", "950", 21, false),
        ("video", "999", 21, false),
        // No keyframe follows.
        ("video", "0", 1000, false),
        ("audio", "950", 0, false),
        ("audio", "999", 0, false),
    ] {
        let scripted = scripted_recorder("nothing of note", copied);
        let keyframe = if opening < 1000 { "K__\r\n" } else { "" };
        let flags = "___\r\n".repeat(opening) + keyframe;
        fs::write(scripted.root.join("flags.txt"), flags).unwrap();
        let ffprobe = scripted.root.join("ffprobe.cmd");
        let script = fs::read_to_string(&ffprobe).unwrap();
        let script = script
            .replace("\"video\"", &format!("\"{kind}\""))
            .replacen(
                "@echo off\r\n",
                "@echo off\r\necho %* | findstr read_intervals > nul && \
                 (type \"%~dp0flags.txt\" & exit /b 0)\r\n",
                1,
            );
        fs::write(&ffprobe, script).unwrap();
        let run = LiveRun::new(&MediaInfo::default(), false, &Value::Null, false);
        let recording = "recording-001-now-media.mp4.part";

        let (joined, files, workspace) = join_scripted(&scripted, &run, &[(recording, 8)]);

        let case = format!("{kind}: {copied} copied, {opening} in front of the keyframe");
        joined.unwrap_or_else(|error| panic!("{case}: {error:#}"));
        let file = files.iter().next().unwrap();
        let end = if whole { "mp4" } else { "part" };
        assert_eq!(file.extension(), Some(std::ffi::OsStr::new(end)), "{case}");
        assert_eq!(workspace.join(recording).exists(), !whole, "{case}");
    }
}

/// The run of 90 seconds has the better quality.
#[test]
fn the_longest_run_from_the_beginning_is_kept_and_not_the_largest() {
    let scripted = scripted_recorder("nothing of note", "1000");
    let ffmpeg = scripted.root.join("ffmpeg.cmd");
    let script = fs::read_to_string(&ffmpeg).unwrap();
    let measured = "@echo off\r\necho %* | findstr progress > nul && (\r\n\
                    echo %* | findstr recording-001 > nul && (echo out_time_us=90000000) \
                    || (echo out_time_us=100000000)\r\nexit /b 0\r\n)\r\n";
    fs::write(&ffmpeg, script.replacen("@echo off\r\n", measured, 1)).unwrap();
    let run = LiveRun::new(&MediaInfo::default(), true, &Value::Null, false);
    let runs = [
        ("recording-001-start-media.mp4.part", 9_000),
        ("recording-002-start-media.mp4.part", 1_000),
    ];

    let (joined, files, workspace) = join_scripted(&scripted, &run, &runs);

    joined.unwrap_or_else(|error| panic!("{error:#}"));
    assert_eq!(files.len(), 1);
    // What the finished file is made of is deleted.
    let left = runs.map(|(name, _)| workspace.join(name).exists());
    assert_eq!(left, [true, false]);
}

/// The run breaks off, and the stream is over when the source is asked again. A run from the
/// beginning that has everything ends by itself, so this one lacks the end.
#[test]
fn a_recording_from_the_beginning_that_broke_off_says_that_the_end_is_missing() {
    for from_start in [true, false] {
        let run = "for /d %%w in (\"%~dp0.ssdownload-work\\*\") do \
             copy /b /y \"%~dp0recorded\" \"%%w\\media.mp4.part\" > nul\r\n\
             >&2 echo ERROR: unable to download video data: timed out\r\nexit /b 1\r\n";
        let over =
            ">&2 echo ERROR: [site] film: The channel is not currently live\r\nexit /b 1\r\n";
        // A source that is wanted from its beginning is asked a second time without that.
        let scripted =
            ScriptedTools::new(&[analysis_answer(), run.into(), over.into(), over.into()]);
        fs::write(scripted.root.join("recorded"), unreadable_recording()).unwrap();
        let film = json!({
            "id": "film", "title": "Film", "webpage_url": FRAME, "extractor_key": "Site",
            "is_live": true,
            "formats": [{
                "format_id": "18", "ext": "mp4", "protocol": "https",
                "url": "https://media.example/live", "vcodec": "avc1", "acodec": "mp4a",
                "is_from_start": from_start,
            }],
        });
        fs::write(scripted.root.join("analysis.json"), film.to_string()).unwrap();
        let request = AddRequest {
            url: FRAME.into(),
            kind: DownloadKind::Video,
            live_from_start: from_start,
            ..AddRequest::default()
        };
        let output = scripted.root.join("film");

        let result = start_scripted(&(scripted, request, output)).unwrap();

        let warning = result.warning.unwrap();
        let told = warning.contains("kayıt yapılmadığı sırada bitti");
        assert_eq!(told, from_start, "{warning}");
    }
}

/// The joined file is whole, and this computer does not let ffprobe look at it.
#[test]
fn a_recording_that_could_not_be_checked_stays_for_another_try() {
    let scripted = scripted_recorder("nothing of note", "1000");
    let ffprobe = scripted.root.join("ffprobe.cmd");
    let refuse =
        ":next\r\nif \"%~1\"==\"-show_format\" (>&2 echo Permission denied& exit /b 1)\r\n";
    let script = fs::read_to_string(&ffprobe).unwrap();
    fs::write(&ffprobe, script.replace(":next\r\n", refuse)).unwrap();
    let request = hls_request();
    let output = scripted.root.join("channel");
    let workspace = OutputPlan::new(&output, &request, None).unwrap().workspace;
    fs::write(workspace.join("media.mp4.part"), "recorded").unwrap();
    let job = MediaJob {
        request: &request,
        output: &output,
        toolchain: &scripted.tools,
        control: &TransferControl::default(),
        network: &NetworkGovernor::new(2),
        id: "job-1",
    };
    let run = LiveRun::new(&MediaInfo::default(), false, &Value::Null, false);

    let published = publish_recording(&job, &run, &Reconnects::default(), &mut |_| {});

    let error = published.expect_err("no file is published unchecked");
    assert!(
        format!("{error:#}").contains("Permission denied"),
        "{error:#}"
    );
    let copy = workspace.join("recording-001-now-media.cut.mkv");
    assert!(copy.exists(), "the recording is gone");
}

/// A playlist whose second entry is a channel, on tools that answer with `answers`, and the work
/// folder an interrupted recording of the channel left.
fn recorded_playlist(answers: &[String]) -> (ScriptedTools, AddRequest, PathBuf) {
    let scripted = ScriptedTools::new(answers);
    let entries = [1, 2].map(|number| {
        json!({
            "id": format!("entry-{number}"), "title": "Entry", "extractor_key": "Site",
            "is_live": number == 2,
            "formats": [{
                "format_id": "18", "ext": "mp4", "protocol": "https",
                "url": "https://media.example/film.mp4", "vcodec": "avc1", "acodec": "mp4a",
            }],
        })
    });
    let list = json!({
        "_type": "playlist", "id": "list", "title": "List", "extractor_key": "Site",
        "webpage_url": FRAME, "entries": entries,
    });
    fs::write(scripted.root.join("analysis.json"), list.to_string()).unwrap();
    let request = AddRequest {
        url: FRAME.into(),
        kind: DownloadKind::Video,
        playlist: true,
        ..AddRequest::default()
    };
    let output = scripted.root.join("list");
    let plan = OutputPlan::new(&output, &request, None).unwrap();
    LiveRun::new(&MediaInfo::default(), false, &list, true)
        .start(&plan.workspace, true)
        .unwrap();
    let recorded = plan.workspace.join("002 - Entry.mp4.part");
    fs::write(recorded, unreadable_recording()).unwrap();
    (scripted, request, output)
}

fn start_scripted(
    (scripted, request, output): &(ScriptedTools, AddRequest, PathBuf),
) -> Result<TransferResult> {
    download_with(
        |_| Ok(scripted.tools.clone()),
        request,
        output,
        &TransferControl::default(),
        &NetworkGovernor::new(2),
        &mut |_| {},
        "job-1",
    )
}

#[test]
fn a_playlist_whose_page_is_gone_is_published_with_its_recordings() {
    let answer = |error: &str| format!(">&2 echo ERROR: {error}\r\nexit /b 1\r\n");
    let gone = answer("[site] list: Unable to download webpage: HTTP Error 404: Not Found");
    let job = recorded_playlist(&vec![gone; 12]);

    let result = start_scripted(&job).unwrap_or_else(|error| panic!("{error:#}"));

    let names = file_names(&result.path).unwrap();
    assert_eq!(names, ["002 - Entry.mp4"]);
    let recorded = fs::read_to_string(result.path.join(&names[0])).unwrap();
    assert!(recorded == unreadable_recording());
    assert!(result.warning.is_some());

    // Without a connection nothing is known of the page, and the next start asks it again.
    let offline = answer("[site] list: Unable to download webpage: Failed to resolve host name");
    let job = recorded_playlist(&vec![offline; 12]);
    assert!(start_scripted(&job).is_err());
}

#[test]
fn a_playlist_whose_page_refuses_for_now_keeps_everything_for_another_try() {
    for refusal in [
        "[site] list: Unable to download webpage: HTTP Error 403: Forbidden",
        "[site] list: Sign in to confirm you are not a bot",
        "[site] list: Unable to extract the list; please report this issue",
    ] {
        let answer = format!(">&2 echo ERROR: {refusal}\r\nexit /b 1\r\n");
        let job = recorded_playlist(&vec![answer; 12]);
        let workspace = OutputPlan::new(&job.2, &job.1, None).unwrap().workspace;
        fs::write(workspace.join("001 - Entry.mp4"), "finished").unwrap();

        assert!(start_scripted(&job).is_err(), "{refusal}");

        for name in ["001 - Entry.mp4", "002 - Entry.mp4.part"] {
            assert!(workspace.join(name).exists(), "{refusal}: {name}");
        }
    }
}

/// The page is gone, so nothing says which of the chosen subtitles an item was to have.
#[test]
fn a_finished_item_of_a_playlist_that_is_gone_is_kept_when_it_does_not_pass_the_check() {
    let gone = ">&2 echo ERROR: [site] list: HTTP Error 410: Gone\r\nexit /b 1\r\n".to_owned();
    let job = recorded_playlist(&vec![gone; 12]);
    let workspace = OutputPlan::new(&job.2, &job.1, None).unwrap().workspace;
    fs::write(workspace.join("001 - Entry.mp4"), "finished").unwrap();

    let result = start_scripted(&job).unwrap_or_else(|error| panic!("{error:#}"));

    let names = file_names(&result.path).unwrap();
    assert_eq!(names, ["001 - Entry.mp4", "002 - Entry.mp4"]);
    let finished = fs::read_to_string(result.path.join(&names[0])).unwrap();
    assert_eq!(finished, "finished");
    let warning = result.warning.unwrap();
    assert!(
        warning.contains("denetimi geçemedi, oldukları gibi"),
        "{warning}"
    );
}

/// An item was added in front of the others after the analysis: the tool numbers the entries by its
/// own look at the list.
#[test]
fn a_playlist_that_changed_since_its_analysis_is_analysed_again() {
    let run = |id: &str| {
        format!(
            "echo SSDOWNLOAD_ENTRY\t001\t\"Site\"\t\"{id}\"\r\n\
             >&2 echo ERROR: the tool was ended\r\nexit /b 1\r\n"
        )
    };
    let started = |ids: &[&str]| {
        let runs = ids.iter().flat_map(|id| [analysis_answer(), run(id)]);
        let job = recorded_playlist(&runs.collect::<Vec<_>>());
        let _ = start_scripted(&job);
        job.0.calls().len()
    };
    assert_eq!(started(&["entry-0", "entry-1"]), 4);
    assert_eq!(started(&["entry-1", "entry-1"]), 2);
    // A list that never stays the same is downloaded as it comes.
    assert_eq!(started(&["entry-0"; 6]), 8);
}

/// The tool numbers the items of a list within the list from one again.
#[test]
fn the_numbers_of_a_list_of_lists_stand_for_no_entry() {
    let item = |id: &str| json!({"id": id, "extractor_key": "Site", "_type": "video"});
    let flat = json!({"entries": [item("a"), item("b")]});
    assert_eq!(entry_ids(&flat).len(), 2);
    let page = json!({"id": "page", "_type": "playlist", "entries": [item("a"), item("b")]});
    let nested = json!({"entries": [page, item("clip")]});
    assert_eq!(entry_ids(&nested), EntryIds::new());
}

/// Another program reads one of the files, so the folder cannot be moved. The file itself can.
#[test]
fn a_publication_that_fails_leaves_the_files_where_they_were() {
    let folder = crate::test_http::TempDir::new("recording-parts");
    let output = folder.0.join("channel");
    let plan = OutputPlan::new(&output, &hls_request(), None).unwrap();
    let workspace = plan.workspace.canonicalize().unwrap();
    fs::create_dir(workspace.join("joined")).unwrap();
    let files = [
        ("joined/media - part 1.mp4", "channel - part 1.mp4"),
        ("recording-002-now-media.mp4.part", "channel - part 2.mp4"),
    ]
    .map(|(file, name)| {
        let path = workspace.join(Path::new(file));
        fs::write(&path, name).unwrap();
        (path, name.to_owned())
    });
    let completed = HashSet::from(files.clone().map(|(path, _)| path));
    let names = BTreeMap::from(files.clone());
    let publish = || plan.publish(&output, true, &completed, &names, None);

    let reader = File::open(&files[0].0).unwrap();
    assert!(publish().is_err());
    for (path, name) in &files {
        assert_eq!(fs::read_to_string(path).unwrap(), *name);
    }
    assert!(!plan.has_ready_files());

    drop(reader);
    let published = publish().unwrap();
    assert_eq!(
        file_names(&published).unwrap(),
        ["channel - part 1.mp4", "channel - part 2.mp4"]
    );
}

/// The app was closed while a playlist was published, and then the channel went on. The second time
/// the recording is joined, or the tool recorded the stream to its end.
#[test]
fn a_recording_does_not_give_way_to_what_a_cut_off_publication_left() {
    for recorded in ["002 - Entry.mp4.part", "002 - Entry.mp4"] {
        let scripted = scripted_recorder("nothing of note", "1000");
        let request = AddRequest {
            playlist: true,
            ..hls_request()
        };
        let output = scripted.root.join("list");
        let plan = OutputPlan::new(&output, &request, None).unwrap();
        fs::write(plan.workspace.join(recorded), "copy\r\n").unwrap();
        let ready = plan.workspace.join(READY_DIR);
        fs::create_dir(&ready).unwrap();
        fs::write(ready.join("002 - Entry.mp4"), "the first run").unwrap();
        let job = MediaJob {
            request: &request,
            output: &output,
            toolchain: &scripted.tools,
            control: &TransferControl::default(),
            network: &NetworkGovernor::new(2),
            id: "job-1",
        };
        let list = json!({"entries": [{}, {"is_live": true}]});
        let run = LiveRun::new(&MediaInfo::default(), false, &list, true);
        let mut files = HashSet::new();
        let recording = join_recording(&job, &plan, &run, &mut files, &mut None).unwrap();

        let published = plan
            .publish(&output, true, &files, &recording.names, None)
            .unwrap();

        let text = |name: &str| fs::read_to_string(published.join(name)).unwrap();
        assert_eq!(text("002 - Entry.mp4"), "the first run", "{recorded}");
        assert_eq!(text("002 - Entry (1).mp4"), "copy\r\n", "{recorded}");
    }
}

/// A publication that was cut off has moved the first part of a recording.
#[test]
fn a_recording_whose_publication_was_cut_off_loses_no_part() {
    let folder = crate::test_http::TempDir::new("recording-parts");
    let output = folder.0.join("channel");
    let plan = OutputPlan::new(&output, &hls_request(), None).unwrap();
    let mut run = LiveRun::new(&MediaInfo::default(), false, &Value::Null, false);
    run.start(&plan.workspace, false).unwrap();
    let ready = plan.workspace.join(READY_DIR);
    fs::create_dir(&ready).unwrap();
    fs::write(ready.join("channel - part 1.mp4"), "first").unwrap();
    let earlier = LiveRun::earlier(&output, false, false).unwrap();
    assert!(earlier.is_some(), "the recording is not found");
    let left = plan.workspace.join("recording-002-now-media.mp4.part");
    fs::write(&left, "second").unwrap();
    let left = left.canonicalize().unwrap();
    let names = [(left.clone(), "channel - part 1.mp4".to_owned())].into();

    let published = plan
        .publish(&output, true, &HashSet::from([left]), &names, None)
        .unwrap();

    let mut contents = file_names(&published)
        .unwrap()
        .iter()
        .map(|name| fs::read_to_string(published.join(name)).unwrap())
        .collect::<Vec<_>>();
    contents.sort();
    assert_eq!(contents, ["first", "second"]);
}

/// The job is started for its last recording by the user, who paused it or saw it fail. The tool is
/// not asked for anything.
fn finish_scripted(
    (scripted, request, output): &(ScriptedTools, AddRequest, PathBuf),
) -> Result<TransferResult> {
    let control = TransferControl::default();
    control.mark_live();
    control.finish_recording_for_user();
    let asked = scripted.calls().len();
    let result = download_with(
        |_| Ok(scripted.tools.clone()),
        request,
        output,
        &control,
        &NetworkGovernor::new(2),
        &mut |_| {},
        "job-1",
    );
    assert_eq!(scripted.calls().len(), asked, "the source is asked");
    result
}

#[test]
fn a_playlist_that_does_not_run_is_finished_without_its_page() {
    let unreachable = ">&2 echo ERROR: [site] list: Unable to download webpage: \
                       Failed to resolve host name\r\nexit /b 1\r\n";
    let waiting = "ping -n 30 127.0.0.1 > nul\r\nexit /b 1\r\n";
    for paused in [false, true] {
        let answer = if paused { waiting } else { unreachable };
        let job = recorded_playlist(&vec![answer.to_owned(); 12]);
        let (scripted, request, output) = &job;
        let workspace = OutputPlan::new(output, request, None).unwrap().workspace;
        fs::write(workspace.join("001 - Entry.mp4"), "finished").unwrap();
        let control = TransferControl::default();
        let ended = thread::scope(|scope| {
            if paused {
                scope.spawn(|| {
                    let until = Instant::now() + Duration::from_secs(20);
                    while scripted.calls().is_empty() && Instant::now() < until {
                        thread::sleep(Duration::from_millis(20));
                    }
                    control.pause();
                });
            }
            download_with(
                |_| Ok(scripted.tools.clone()),
                request,
                output,
                &control,
                &NetworkGovernor::new(2),
                &mut |_| {},
                "job-1",
            )
        });
        assert!(ended.is_err());
        assert!(control.is_live(), "the user is not offered to finish it");

        let result = finish_scripted(&job).unwrap_or_else(|error| panic!("{error:#}"));

        let text = |name: &str| fs::read_to_string(result.path.join(name)).unwrap();
        assert_eq!(text("001 - Entry.mp4"), "finished");
        assert!(text("002 - Entry.mp4") == unreadable_recording());
    }
}

/// Version 1.12.1 kept no record of what it recorded.
#[test]
fn a_playlist_of_an_earlier_version_is_finished_with_all_that_can_be_a_recording() {
    let start = |files: &[&str]| {
        let scripted = ScriptedTools::new(&[]);
        let request = AddRequest {
            playlist: true,
            ..hls_request()
        };
        let output = scripted.root.join("list");
        let workspace = OutputPlan::new(&output, &request, None).unwrap().workspace;
        for name in files {
            fs::write(workspace.join(name), unreadable_recording()).unwrap();
        }
        let job = (scripted, request, output);
        (finish_scripted(&job), job)
    };

    let (result, _job) = start(&["001 - Entry.mp4", "002 - Channel.mp4.part"]);
    let result = result.unwrap_or_else(|error| panic!("{error:#}"));
    let names = file_names(&result.path).unwrap();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names[1].starts_with("002 - Channel"), "{names:?}");

    let (nothing, _job) = start(&[]);
    let error = format!("{:#}", nothing.unwrap_err());
    assert!(error.contains("henüz kaydedilmiş bir bölüm yok"), "{error}");
}

/// Two runs, of which FFmpeg cannot copy the first one for a `reason` that can pass and can last.
#[test]
fn a_run_that_cannot_be_joined_does_not_keep_the_user_from_the_recording() {
    let start = |reason: &str, finish: fn(&TransferControl)| {
        let scripted = scripted_recorder("nothing of note", "1000");
        let ffmpeg = scripted.root.join("ffmpeg.cmd");
        let script = fs::read_to_string(&ffmpeg).unwrap();
        let refuse = format!(
            "@echo off\r\necho %* | findstr recording-001 > nul && \
             (>&2 echo Error: {reason}& exit /b 1)\r\n"
        );
        fs::write(&ffmpeg, script.replacen("@echo off\r\n", &refuse, 1)).unwrap();
        let request = hls_request();
        let output = scripted.root.join("channel");
        let workspace = OutputPlan::new(&output, &request, None).unwrap().workspace;
        LiveRun::new(&MediaInfo::default(), false, &Value::Null, false)
            .start(&workspace, false)
            .unwrap();
        let runs =
            [1, 2].map(|run| workspace.join(format!("recording-00{run}-now-media.mp4.part")));
        for run in &runs {
            fs::write(run, "recorded").unwrap();
        }
        let control = TransferControl::default();
        control.mark_live();
        finish(&control);
        let result = download_with(
            |_| Ok(scripted.tools.clone()),
            &request,
            &output,
            &control,
            &NetworkGovernor::new(2),
            &mut |_| {},
            "job-1",
        );
        let kept = runs.iter().all(|run| run.exists());
        (result, kept, scripted)
    };
    let by_user: fn(&TransferControl) = TransferControl::finish_recording_for_user;

    let (result, _, _scripted) = start("Cannot allocate memory", by_user);
    let result = result.unwrap_or_else(|error| panic!("{error:#}"));
    let text = |name: &str| fs::read_to_string(result.path.join(name)).unwrap();
    assert_eq!(
        file_names(&result.path).unwrap(),
        ["channel - part 1.mp4", "channel - part 2.mp4"]
    );
    assert_eq!(text("channel - part 1.mp4"), "recorded");
    assert_eq!(text("channel - part 2.mp4"), "copy\r\n");
    assert!(result.warning.is_some());

    // The user can make room, and an app that closes leaves its recording to the next start.
    let by_app: fn(&TransferControl) = TransferControl::finish_recording;
    for (reason, finish) in [
        ("No space left on device", by_user),
        ("Cannot allocate memory", by_app),
    ] {
        let (result, kept, _scripted) = start(reason, finish);
        let error = format!("{:#}", result.expect_err(reason));
        assert!(error.contains(reason), "{error}");
        assert!(kept, "{reason}: the recording is gone");
    }
}

/// This computer does not let ffprobe look at the finished files, which can last.
#[test]
fn what_cannot_be_checked_is_saved_for_a_user_who_finishes() {
    let job = recorded_playlist(&[]);
    let (scripted, request, output) = &job;
    fs::write(
        scripted.root.join("ffprobe.cmd"),
        "@>&2 echo Permission denied\r\n@exit /b 1\r\n",
    )
    .unwrap();
    let workspace = OutputPlan::new(output, request, None).unwrap().workspace;
    fs::write(workspace.join("001 - Entry.mp4"), "finished").unwrap();

    let result = finish_scripted(&job).unwrap_or_else(|error| panic!("{error:#}"));

    let names = file_names(&result.path).unwrap();
    assert_eq!(names, ["001 - Entry.mp4", "002 - Entry.mp4"]);
}

/// The source of a job gets a new address. What the job recorded or finished may not be there to be
/// downloaded again, so not even a restart takes it out of the work folder.
#[test]
fn a_refreshed_source_goes_on_beside_a_recording_and_finished_items() {
    let paths_root = crate::test_http::TempDir::new("refresh-recording");
    let paths = AppPaths::new(paths_root.0.clone()).unwrap();
    let list = json!({"entries": [{}, {"is_live": true}]});
    for (file, playlist, was_live, recorded, keeps) in [
        ("media.mp4.part", false, true, true, true),
        // As version 1.12.1 left it.
        ("media.mp4.part", false, true, false, true),
        ("media.mp4.part", false, false, false, false),
        ("002 - Entry.mp4.part", true, false, true, true),
        ("001 - Entry.mp4", true, false, false, true),
        ("001 - Entry.mp4.part", true, false, false, false),
    ] {
        for restart in [false, true] {
            let case = format!("{file}, {was_live}, {recorded}, {restart}");
            let scripted = ScriptedTools::new(&[]);
            let request = AddRequest {
                playlist,
                ..hls_request()
            };
            let output = scripted.root.join("channel");
            let workspace = OutputPlan::new(&output, &request, None).unwrap().workspace;
            if recorded {
                LiveRun::new(&MediaInfo::default(), false, &list, playlist)
                    .start(&workspace, playlist)
                    .unwrap();
            }
            fs::write(workspace.join(file), unreadable_recording()).unwrap();
            let renewed = AddRequest {
                url: "https://example.test/renewed.m3u8".into(),
                ..request.clone()
            };
            let control = TransferControl::default();
            if was_live {
                control.mark_live();
            }

            let prepared = prepare_source_refresh(
                &paths,
                &request,
                &renewed,
                &output,
                restart,
                &control,
                &NetworkGovernor::new(2),
            );

            let kept = prepared.as_ref().is_ok_and(|work| work.keeps_the_work());
            assert_eq!(kept, keeps, "{case}");
            if !keeps {
                assert_eq!(prepared.is_ok(), restart, "{case}");
                continue;
            }
            assert!(stage_source_refresh(&prepared.unwrap()).unwrap(), "{case}");
            assert!(workspace.join(file).exists(), "{case}");
            // The app can end before the job is saved with the new address, and after it.
            for request in [&request, &renewed, &renewed] {
                let plan = OutputPlan::new(&output, request, None);
                assert!(plan.is_ok(), "{case}");
            }
            assert!(OutputPlan::new(&output, &request, None).is_err(), "{case}");
            let job = (scripted, renewed, output);
            let result = finish_scripted(&job).unwrap_or_else(|error| panic!("{case}: {error:#}"));
            assert!(path_bytes(&result.path).unwrap() >= 80_000, "{case}");
        }
    }
}

#[test]
fn impersonation_retry_strips_user_agent_but_preserves_other_headers_referer_and_cookies() {
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("User-Agent".into(), "Mozilla/5.0 CustomBrowser/1.0".into());
    headers.insert("user-agent".into(), "Mozilla/5.0 Lowercase/1.0".into());
    headers.insert("Origin".into(), "https://player.example.test".into());
    headers.insert("Accept-Language".into(), "tr-TR,tr;q=0.9".into());
    let cookies = vec![ScopedCookie {
        name: "sid".into(),
        value: "secret-cookie-value".into(),
        domain: "cdn.example.test".into(),
        path: "/".into(),
        secure: true,
        host_only: true,
        ..Default::default()
    }];
    let mut input = SensitiveInputs::create(
        "https://cdn.example.test/video.m3u8",
        &headers,
        Some("https://watch.example.test/episode/1"),
        Some("https://watch.example.test/episode/1"),
        &cookies,
    )
    .unwrap();
    let observed = String::from_utf8(input.config.clone()).unwrap();
    assert!(observed.contains("CustomBrowser/1.0") && observed.contains("Lowercase/1.0"));
    input.impersonate();
    let config = std::str::from_utf8(&input.config).unwrap();
    assert!(!config.to_ascii_lowercase().contains("user-agent"));
    // Each remaining header has its option, and everything behind the headers is as it was.
    assert_eq!(
        config,
        format!(
            "--add-headers\n\"Accept-Language: tr-TR,tr;q=0.9\"\n\
             --add-headers\n\"Origin: https://player.example.test\"\n{}",
            &observed[observed.find("--cookies").unwrap()..]
        )
    );
    assert!(config.contains("--referer"));
    assert!(config.contains("https://watch.example.test/episode/1"));
    assert!(config.contains("--cookies"));
}

/// The browser that was observed, the cookie that came with it and the one the site sets later.
const OBSERVED_BROWSER: &str = "Mozilla/5.0 Observed/1.0";
const GIVEN_COOKIE: &str = "given-cookie-4711";
const SITE_COOKIE: &str = "site-cookie-4712";
const RENEWED_COOKIE: &str = "renewed-cookie-4713";

fn observed_headers() -> std::collections::BTreeMap<String, String> {
    [
        ("Accept-Language".to_owned(), "tr-TR,tr;q=0.9".to_owned()),
        ("User-Agent".to_owned(), OBSERVED_BROWSER.to_owned()),
    ]
    .into()
}

fn given_cookie(domain: &str) -> Vec<ScopedCookie> {
    vec![ScopedCookie {
        name: "sid".into(),
        value: GIVEN_COOKIE.into(),
        domain: domain.into(),
        path: "/".into(),
        host_only: true,
        ..ScopedCookie::default()
    }]
}

/// What a scripted run does with the cookie file named in its configuration, `%%j`.
fn with_jar(command: &str) -> String {
    format!(
        "for /f \"delims=\" %%j in ('findstr ssdownload-cookie- \"%~dp0call%n%.txt\"') do {command}\r\n"
    )
}

/// A run in which the site refuses the media.
const REFUSED_DOWNLOAD: &str =
    ">&2 echo ERROR: unable to download video data: HTTP Error 403: Forbidden\r\nexit /b 1\r\n";

/// A run in which the site sets a cookie and then refuses the media.
fn refused_with_a_cookie() -> String {
    format!(
        "{}{REFUSED_DOWNLOAD}",
        with_jar(&format!(
            ">>%%j echo cdn.example\tFALSE\t/\tFALSE\t0\tclearance\t{SITE_COOKIE}"
        ))
    )
}

/// The cookie file a call of the tool was given.
fn jar_of(call: &str) -> PathBuf {
    let line = call
        .lines()
        .find(|line| line.contains("ssdownload-cookie-"));
    line.unwrap()
        .trim()
        .trim_matches('"')
        .replace("\\\\", "\\")
        .into()
}

#[test]
fn an_analysis_retried_as_a_browser_keeps_the_cookies_the_site_set() {
    let show = with_jar("type %%j > \"%~dp0jar.txt\"");
    let scripted = ScriptedTools::new(&[
        refused_with_a_cookie(),
        REFUSED_DOWNLOAD.into(),
        format!("{show}{}", analysis_answer()),
    ]);
    let request = InspectRequest {
        url: "https://media.example/film".into(),
        headers: observed_headers(),
        session_cookies: given_cookie("media.example"),
        ..InspectRequest::default()
    };
    inspect_document_with_tools(
        &request,
        None,
        &scripted.tools,
        &TransferControl::default(),
        &NetworkGovernor::new(2),
    )
    .unwrap();

    let calls = scripted.calls();
    assert_eq!(calls.len(), 3);
    let jar = fs::read_to_string(scripted.root.join("jar.txt")).unwrap();
    assert!(
        jar.contains(GIVEN_COOKIE) && jar.contains(SITE_COOKIE),
        "{jar}"
    );
    assert!(calls[1].contains(OBSERVED_BROWSER) && !calls[2].contains("User-Agent"));
    assert!(calls[2].contains("Accept-Language: tr-TR"));
    for call in &calls {
        assert!(!jar_of(call).exists());
    }
}

/// The headers of a request with the browser's own name and of one without, each with what
/// [`ScriptedTools::impersonations`] gives for its runs while the source answers them with a 403.
fn named_and_unnamed() -> [(BTreeMap<String, String>, Vec<Impersonation>); 2] {
    let header = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    [
        (
            [
                header("accept", "*/*"),
                header("user-agent", OBSERVED_BROWSER),
            ]
            .into(),
            vec![(false, false), (true, false), (true, true)],
        ),
        (
            [header("accept", "*/*")].into(),
            vec![(true, false), (true, true)],
        ),
    ]
}

/// Whether each of `calls` holds the browser's own name exactly where `clients` keep it.
fn names_the_browser(calls: &[String], clients: &[Impersonation], named: bool) -> bool {
    calls.iter().zip(clients).all(|(call, (_, every_request))| {
        call.contains("user-agent") == (named && !every_request)
            && call.contains(OBSERVED_BROWSER) == (named && !every_request)
    })
}

#[test]
fn an_analysis_goes_through_its_clients_in_order_and_only_a_403_leads_to_the_next() {
    let refused = |status: &str| {
        format!(">&2 echo ERROR: [generic] Unable to download webpage: HTTP Error {status}\r\nexit /b 1\r\n")
    };
    let analyse = |answers: &[String], headers: &BTreeMap<String, String>| {
        let scripted = ScriptedTools::new(answers);
        let request = InspectRequest {
            url: "https://media.example/master.m3u8".into(),
            headers: headers.clone(),
            ..InspectRequest::default()
        };
        let outcome = inspect_document_with_tools(
            &request,
            None,
            &scripted.tools,
            &TransferControl::default(),
            &NetworkGovernor::new(2),
        );
        (outcome, scripted)
    };
    for (headers, clients) in named_and_unnamed() {
        let named = headers.contains_key("user-agent");
        for runs in 1..=clients.len() {
            // The answer of the last of `runs` calls; one more would be answered as well.
            let after_403s = |last: String| {
                let mut answers = vec![refused("403: Forbidden"); runs - 1];
                answers.extend([last, analysis_answer()]);
                analyse(&answers, &headers)
            };
            let (outcome, scripted) = after_403s(analysis_answer());
            outcome.unwrap();
            assert_eq!(scripted.impersonations(), &clients[..runs]);
            assert!(names_the_browser(&scripted.calls(), &clients, named));

            let (outcome, scripted) = after_403s(refused("401: Unauthorized"));
            let error = format!("{:#}", outcome.unwrap_err());
            assert!(error.contains("HTTP Error 401"), "{error}");
            assert_eq!(scripted.impersonations(), &clients[..runs]);
        }

        let (outcome, scripted) = analyse(&vec![refused("403: Forbidden"); 4], &headers);
        assert!(outcome.is_err());
        assert_eq!(scripted.impersonations(), clients);
    }
}

#[test]
fn a_download_goes_through_its_clients_in_order_and_only_a_403_leads_to_the_next() {
    let missing = REFUSED_DOWNLOAD.replace("403: Forbidden", "404: Not Found");
    for (headers, clients) in named_and_unnamed() {
        let named = headers.contains_key("user-agent");
        // What the source answers the runs with, and how many of them there are.
        for (answers, runs) in [
            ([REFUSED_DOWNLOAD; 4], clients.len()),
            (
                [REFUSED_DOWNLOAD, &missing, &missing, &missing],
                clients.len().min(2),
            ),
        ] {
            let mut stream = ScriptedStream::new(4, "", &answers);
            stream.request.headers = headers.clone();
            let mut notices = 0;
            let error = stream
                .followed(&TransferControl::default(), &mut |update| {
                    notices += usize::from(
                        update.phase_name == "retrying with a browser-compatible connection",
                    );
                })
                .unwrap_err();

            // The analysis is answered at once, the runs that download follow.
            let impersonations = stream.scripted.impersonations();
            assert_eq!(impersonations[0], clients[0]);
            assert_eq!(&impersonations[1..], &clients[..runs]);
            assert!(names_the_browser(
                &stream.scripted.calls()[1..],
                &clients,
                named
            ));
            // The retry is told once, where every request impersonates a client.
            let retried = clients[runs - 1].1;
            assert_eq!(notices, usize::from(retried));
            let told = format!("{}/1", u8::from(retried));
            assert!(format!("{error:#}").contains(&told), "{error:#}");
        }
    }
}

/// The download of a playlist does not change its client for an entry that gets a 403 behind a
/// finished one, so its first run has to be the one that suits such an entry.
#[test]
fn a_playlist_download_starts_with_an_extractor_that_impersonates_a_client() {
    for (headers, clients) in named_and_unnamed() {
        let answers = [analysis_answer(), REFUSED_DOWNLOAD.into()];
        let refused = |answers: &[String], recorded: bool| {
            let mut job = recorded_playlist(answers);
            job.1.headers = headers.clone();
            if !recorded {
                let plan = OutputPlan::new(&job.2, &job.1, None).unwrap();
                fs::remove_file(plan.workspace.join("002 - Entry.mp4.part")).unwrap();
            }
            let _ = start_scripted(&job);
            job.0.impersonations()
        };

        let behind_a_finished_one = refused(&answers, true);
        assert_eq!(behind_a_finished_one[..2], [clients[0], (true, false)]);

        let nothing_finished = refused(&[&answers[..], &answers[1..]].concat(), false);
        assert_eq!(
            nothing_finished[..3],
            [clients[0], (true, false), (true, true)]
        );
    }
}

/// The extension's menu shows `URL.host` of the page.
#[test]
fn the_session_advice_names_the_site_as_the_menu_does_and_nothing_else_of_the_address() {
    let refused = "SSD-MED-007 ERROR: HTTP Error 403: Forbidden";
    crate::i18n::with_language("en", || {
        for (page, host) in [
            (
                "https://user:secret@www.site.example:8443/embed/7?token=private#part",
                "www.site.example:8443",
            ),
            ("https://www.site.example:443/embed/7", "www.site.example"),
            ("http://bücher.example/watch", "xn--bcher-kva.example"),
            ("http://[2001:db8::7]:8080/embed/7", "[2001:db8::7]:8080"),
        ] {
            assert_eq!(
                session_advice(refused, Some(page), &[]).unwrap(),
                format!(
                    "The site may need your browser session. In the extension's context menu, \
                     allow session cookies for {host}, then start the download from the page again."
                )
            );
        }
        for page in ["", "about:blank", "file:///C:/page.html", "no address"] {
            assert_eq!(session_advice(refused, Some(page), &[]), None, "{page}");
        }
    });
}

#[test]
fn a_download_retried_as_a_browser_keeps_the_sites_cookies_and_names_no_other_browser() {
    let show = format!(
        "{}for %%a in (%*) do if \"%%~nxa\"==\"source.info.json\" type \"%%~a\" > \"%~dp0seen\\info.json\"\r\n\
         >&2 echo [debug] ffmpeg command line: ffmpeg -cookies clearance={SITE_COOKIE}",
        with_jar("type %%j > \"%~dp0seen\\jar.txt\"")
    );
    let mut stream =
        ScriptedStream::new(4, "", &[&refused_with_a_cookie(), REFUSED_DOWNLOAD, &show]);
    stream.request.headers = observed_headers();
    stream.request.session_cookies = given_cookie("127.0.0.1");
    let analysis = stream.scripted.root.join("analysis.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&analysis).unwrap()).unwrap();
    document["formats"][0]["http_headers"] =
        json!({"User-Agent": OBSERVED_BROWSER, "Accept-Language": "tr-TR"});
    fs::write(&analysis, document.to_string()).unwrap();
    let error = format!("{:#}", stream.run());

    // The analysis, the two refused runs and the retry as another browser.
    let calls = stream.scripted.calls();
    assert_eq!(calls.len(), 4);
    let jar = fs::read_to_string(stream.file("seen", "jar.txt")).unwrap();
    assert!(
        jar.contains(GIVEN_COOKIE) && jar.contains(SITE_COOKIE),
        "{jar}"
    );
    assert!(calls[2].contains(OBSERVED_BROWSER) && !calls[3].contains("User-Agent"));
    assert!(calls[3].contains("Accept-Language: tr-TR"));
    let loaded = fs::read_to_string(stream.file("seen", "info.json")).unwrap();
    assert!(
        loaded.contains("Accept-Language") && !loaded.contains("User-Agent"),
        "{loaded}"
    );

    for call in &calls {
        assert!(!jar_of(call).exists());
    }
    let logged = crate::logging::recorded_job_events("job-1")
        .into_iter()
        .filter_map(|event| event.detail)
        .filter(|detail| detail.contains("-cookies clearance="))
        .collect::<Vec<_>>();
    assert!(!logged.is_empty());
    for text in logged.iter().chain([&error]) {
        assert!(!text.contains(SITE_COOKIE), "{text}");
    }
}

/// A run in which the site replaces its cookie, and which names the old and the new one in the
/// line that starts with `said`.
fn renews_its_cookie(said: &str) -> String {
    format!(
        "{}>&2 echo {said} clearance={SITE_COOKIE} clearance={RENEWED_COOKIE}\r\nexit /b 1\r\n",
        with_jar(&format!(
            ">%%j echo cdn.example\tFALSE\t/\tFALSE\t0\tclearance\t{RENEWED_COOKIE}"
        ))
    )
}

#[test]
fn an_error_of_an_analysis_names_no_cookie_the_site_set_during_a_run() {
    let scripted = ScriptedTools::new(&[
        refused_with_a_cookie(),
        renews_its_cookie("ERROR: no answer for"),
    ]);
    let request = InspectRequest {
        url: "https://media.example/film".into(),
        session_cookies: given_cookie("media.example"),
        ..InspectRequest::default()
    };
    let error = inspect_document_with_tools(
        &request,
        None,
        &scripted.tools,
        &TransferControl::default(),
        &NetworkGovernor::new(2),
    )
    .unwrap_err();
    let error = format!("{error:#}");
    assert_eq!(scripted.calls().len(), 2);
    assert!(error.contains("no answer for clearance="), "{error}");
    assert!(
        !error.contains(SITE_COOKIE) && !error.contains(RENEWED_COOKIE),
        "{error}"
    );
}

#[test]
fn a_download_names_no_cookie_the_site_set_during_a_run() {
    let mut stream = ScriptedStream::new(
        4,
        "",
        &[
            &refused_with_a_cookie(),
            REFUSED_DOWNLOAD,
            &renews_its_cookie("[download] Skipping fragment 2 of"),
            &renews_its_cookie("ERROR: no answer for"),
        ],
    );
    stream.request.headers = observed_headers();
    stream.request.session_cookies = given_cookie("127.0.0.1");
    let error = format!("{:#}", stream.run());

    // The analysis, the two refused runs, the retry that loses a fragment and the run after it.
    let calls = stream.scripted.calls();
    assert_eq!(calls.len(), 5);
    assert!(!calls[3].contains("User-Agent") && !calls[4].contains("User-Agent"));
    assert!(error.contains("no answer for clearance="), "{error}");
    let logged = crate::logging::recorded_job_events("job-1")
        .into_iter()
        .filter_map(|event| Some((event.event, event.detail?)))
        .filter(|(_, detail)| detail.contains("clearance=") && !detail.contains("-cookies"))
        .collect::<Vec<_>>();
    for event in ["download.fragment_loss_output", "download.failed_output"] {
        assert!(logged.iter().any(|(name, _)| *name == event), "{event}");
    }
    for text in logged.iter().map(|(_, detail)| detail).chain([&error]) {
        assert!(
            !text.contains(SITE_COOKIE) && !text.contains(RENEWED_COOKIE),
            "{text}"
        );
    }
}

#[test]
fn a_loaded_analysis_forgets_its_browser_and_keeps_the_one_an_extractor_chose() {
    let path = std::env::temp_dir().join(format!("ssdownload-info-{}.json", uuid::Uuid::new_v4()));
    let headers = |agent: &str| json!({"User-Agent": agent, "Accept": "*/*"});
    let tool = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
                Chrome/153.0.0.0 Safari/537.36";
    let document = json!({
        "http_headers": headers(OBSERVED_BROWSER),
        "formats": [
            {"http_headers": headers(tool)},
            {"http_headers": headers("facebookexternalhit/1.1")},
        ],
        "entries": [{"formats": [{"http_headers": headers(OBSERVED_BROWSER)}]}],
    });
    fs::write(&path, document.to_string()).unwrap();
    let outcome = forget_analysis_browser(&path, &observed_headers());
    let left: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let _ = fs::remove_file(&path);
    outcome.unwrap();
    assert_eq!(
        left,
        json!({
            "http_headers": {"Accept": "*/*"},
            "formats": [
                {"http_headers": {"Accept": "*/*"}},
                {"http_headers": headers("facebookexternalhit/1.1")},
            ],
            "entries": [{"formats": [{"http_headers": {"Accept": "*/*"}}]}],
        })
    );
}
