//! End-to-end HLS downloads through the installed yt-dlp and FFmpeg against a local server.
//! They need the media tools the app installs, so they run explicitly:
//! `cargo test --lib hls_tests -- --ignored`.

use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
};

#[derive(Default)]
struct Source {
    video_seconds: u32,
    audio_seconds: u32,
    /// Answers 404 to this file's first requests.
    failing: Option<(&'static str, usize)>,
    /// Closes the connection of this file's first requests without a reply.
    dropped: Option<(&'static str, usize)>,
    /// Holds every segment response this long, so a test can act mid-download.
    segment_delay: Duration,
    /// A tag added to both media playlists.
    playlist_tag: Option<&'static str>,
    /// Downloads into a folder 164 characters deep, so the files of the media workspace pass
    /// the 259 characters of an unprefixed Windows path.
    deep_folder: bool,
    /// The video and the audio of `video_seconds` in one playlist, the only one the master
    /// playlist offers.
    muxed: bool,
    /// Segments of this many seconds instead of 2, each listed as lasting exactly that long, the
    /// shorter last one too.
    listed_seconds: Option<u32>,
    /// Every video segment ends with a parameter set after its last picture.
    trailing_parameter_set: bool,
}

struct Server {
    site: PathBuf,
    requests: Mutex<Vec<String>>,
    failing: Option<(&'static str, usize)>,
    dropped: Option<(&'static str, usize)>,
    segment_delay: Duration,
}

struct Fixture {
    root: PathBuf,
    /// Where the download is saved.
    folder: PathBuf,
    paths: AppPaths,
    master: String,
    server: Arc<Server>,
}

/// Every test of the process shares one profile, so a test that finishes never removes the
/// folder another test's download is using.
fn shared_profile() -> AppPaths {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let root = ROOT.get_or_init(|| {
        std::env::temp_dir().join(format!("ssdownload-hls-profile-{}", std::process::id()))
    });
    let mut paths = AppPaths::new(root.clone()).unwrap();
    paths.tools_dir = PathBuf::from(std::env::var("LOCALAPPDATA").unwrap())
        .join("SSDownload")
        .join("tools");
    paths
}

/// Appends the picture parameter set libopenh264 writes to the last picture of every video
/// segment in `site` (`v0.ts`, `v1.ts`, ...), as a packet that continues the last PES. The
/// continuity counters of the video are numbered again over all segments, as one muxer wrote them.
fn end_video_segments_with_a_parameter_set(site: &Path) {
    const PACKET: usize = 188;
    let parameter_set = [0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80];
    let mut counter = 0u8;
    for index in 0.. {
        let path = site.join(format!("v{index}.ts"));
        let Ok(data) = fs::read(&path) else { break };
        let pid_of = |packet: &[u8]| (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
        let payload_of = |packet: &[u8]| {
            let start = if packet[3] & 0x20 != 0 {
                5 + packet[4] as usize
            } else {
                4
            };
            packet.get(start..).unwrap_or_default().to_vec()
        };
        let video = data
            .chunks(PACKET)
            .find(|packet| {
                packet[1] & 0x40 != 0 && payload_of(packet).starts_with(&[0, 0, 1, 0xe0])
            })
            .map(pid_of)
            .expect("a video PES");
        let mut packets = data.chunks(PACKET).map(<[u8]>::to_vec).collect::<Vec<_>>();
        let last = packets
            .iter()
            .rposition(|packet| pid_of(packet) == video)
            .unwrap();
        let mut stuffing = vec![0x47, (video >> 8) as u8, video as u8, 0x30];
        let adaptation = PACKET - 5 - parameter_set.len();
        stuffing.push(adaptation as u8);
        stuffing.push(0);
        stuffing.resize(PACKET - parameter_set.len(), 0xff);
        stuffing.extend(parameter_set);
        packets.insert(last + 1, stuffing);
        for packet in packets
            .iter_mut()
            .filter(|packet| pid_of(packet) == video && packet[3] & 0x10 != 0)
        {
            packet[3] = (packet[3] & 0xf0) | counter;
            counter = (counter + 1) & 0x0f;
        }
        fs::write(&path, packets.concat()).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    /// Encodes the video and audio playlists in 2 s segments, or in those of `listed_seconds`,
    /// and serves them with a master playlist that offers the audio as a separate rendition.
    fn new(source: Source) -> Self {
        let root = std::env::temp_dir().join(format!("ssdownload-hls-{}", uuid::Uuid::new_v4()));
        let site = root.join("site");
        fs::create_dir_all(&site).unwrap();
        let paths = shared_profile();
        let tools = tools::verified_toolchain(&paths, &TransferControl::default())
            .expect("the installed media tools");
        let segment_seconds = source.listed_seconds.unwrap_or(2).to_string();
        let encode = |input: &str, codec: &[&str], playlist: &str, segment: &str| {
            let status = std::process::Command::new(&tools.ffmpeg)
                .args(["-v", "error", "-f", "lavfi", "-i", input])
                .args(codec)
                .args(["-f", "hls", "-hls_time", segment_seconds.as_str()])
                .args(["-hls_playlist_type", "vod"])
                .arg("-hls_segment_filename")
                .arg(site.join(segment))
                .arg(site.join(playlist))
                .status()
                .unwrap();
            assert!(status.success());
            if let Some(tag) = source.playlist_tag {
                let path = site.join(playlist);
                let body = fs::read_to_string(&path).unwrap();
                fs::write(
                    &path,
                    body.replacen("#EXTM3U\n", &format!("#EXTM3U\n{tag}\n"), 1),
                )
                .unwrap();
            }
            if let Some(seconds) = source.listed_seconds {
                let path = site.join(playlist);
                let listed = fs::read_to_string(&path)
                    .unwrap()
                    .lines()
                    .map(|line| match line.starts_with("#EXTINF:") {
                        true => format!("#EXTINF:{seconds},\n"),
                        false => format!("{line}\n"),
                    })
                    .collect::<String>();
                fs::write(&path, listed).unwrap();
            }
        };
        let master = if source.muxed {
            encode(
                &format!(
                    "testsrc=size=320x180:rate=25:duration={0} [out0]; \
                     sine=frequency=440:sample_rate=48000:duration={0} [out1]",
                    source.video_seconds
                ),
                &[
                    "-c:v",
                    "libopenh264",
                    "-g",
                    "50",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "64k",
                ],
                "muxed.m3u8",
                "m%d.ts",
            );
            "#EXTM3U\n#EXT-X-VERSION:3\n\
             #EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=320x180,CODECS=\"avc1.42c00d,mp4a.40.2\"\n\
             muxed.m3u8\n"
        } else {
            encode(
                &format!(
                    "testsrc=size=320x180:rate=25:duration={}",
                    source.video_seconds
                ),
                &["-c:v", "libopenh264", "-g", "50"],
                "video.m3u8",
                "v%d.ts",
            );
            encode(
                &format!(
                    "sine=frequency=440:sample_rate=48000:duration={}",
                    source.audio_seconds
                ),
                &["-c:a", "aac", "-b:a", "64k"],
                "audio.m3u8",
                "a%d.ts",
            );
            if source.trailing_parameter_set {
                end_video_segments_with_a_parameter_set(&site);
            }
            "#EXTM3U\n#EXT-X-VERSION:3\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Turkish\",LANGUAGE=\"tr\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio.m3u8\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=320x180,CODECS=\"avc1.42c00d,mp4a.40.2\",AUDIO=\"aud\"\n\
             video.m3u8\n"
        };
        fs::write(site.join("master.m3u8"), master).unwrap();
        let server = Arc::new(Server {
            site,
            requests: Mutex::new(Vec::new()),
            failing: source.failing,
            dropped: source.dropped,
            segment_delay: source.segment_delay,
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let master = format!("http://{}/master.m3u8", listener.local_addr().unwrap());
        let serving = Arc::clone(&server);
        thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let server = Arc::clone(&serving);
                thread::spawn(move || server.serve(stream));
            }
        });
        let folder = if source.deep_folder {
            let padding = 164_usize.saturating_sub(root.as_os_str().len() + 1).max(1);
            root.join("d".repeat(padding))
        } else {
            root.clone()
        };
        fs::create_dir_all(&folder).unwrap();
        Self {
            root,
            folder,
            paths,
            master,
            server,
        }
    }

    fn download(&self, control: &TransferControl, connections: u8) -> Result<PathBuf> {
        let request = AddRequest {
            url: self.master.clone(),
            kind: DownloadKind::Video,
            filename: Some("film.mp4".into()),
            container: Some("mp4".into()),
            expected_audio: Some(true),
            connections: Some(connections),
            ..AddRequest::default()
        };
        let output = self.folder.join("film.mp4");
        download(
            &self.paths,
            &request,
            &output,
            control,
            &NetworkGovernor::new(16),
            &mut |_| {},
            "hls-end-to-end",
        )?;
        Ok(output)
    }

    /// Downloads the best audio as `format` (`original` for the source's own), with every status
    /// the download reported.
    fn download_audio(&self, format: &str) -> (PathBuf, Vec<TransferProgress>) {
        let request = AddRequest {
            url: self.master.clone(),
            kind: DownloadKind::Audio,
            audio_format: Some(format.into()),
            connections: Some(4),
            ..AddRequest::default()
        };
        let mut updates = Vec::new();
        let result = download(
            &self.paths,
            &request,
            &self.root.join("song"),
            &TransferControl::default(),
            &NetworkGovernor::new(16),
            &mut |update| updates.push(update),
            "hls-audio",
        )
        .unwrap_or_else(|error| panic!("{format}: {error:#}"));
        (result.path, updates)
    }

    /// The bytes of the segments the encoder wrote for `prefix`.
    fn segment_bytes(&self, prefix: &str) -> u64 {
        fs::read_dir(&self.server.site)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| {
                let name = entry.file_name().into_string().unwrap();
                name.starts_with(prefix) && name.ends_with(".ts")
            })
            .map(|entry| entry.metadata().unwrap().len())
            .sum()
    }

    /// How often each segment the encoder wrote for `prefix` was requested, in playlist order.
    fn requests(&self, prefix: &str) -> Vec<usize> {
        let requests = self.server.requests.lock().unwrap();
        let segments = fs::read_dir(&self.server.site)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with(prefix) && name.ends_with(".ts"))
            .count();
        assert!(segments > 0);
        (0..segments)
            .map(|index| {
                let name = format!("{prefix}{index}.ts");
                requests.iter().filter(|served| **served == name).count()
            })
            .collect()
    }

    /// Positions in the request order of the first and last request for a `prefix` segment.
    fn span(&self, prefix: &str) -> (usize, usize) {
        let requests = self.server.requests.lock().unwrap();
        let positions = requests
            .iter()
            .enumerate()
            .filter(|(_, name)| name.starts_with(prefix) && name.ends_with(".ts"))
            .map(|(position, _)| position)
            .collect::<Vec<_>>();
        (positions[0], positions[positions.len() - 1])
    }

    /// The number of packets in the output's video stream.
    fn video_packets(&self, output: &Path) -> u64 {
        let tools = tools::verified_toolchain(&self.paths, &TransferControl::default()).unwrap();
        let probe = std::process::Command::new(&tools.ffprobe)
            .args(["-v", "error", "-select_streams", "v", "-count_packets"])
            .args(["-show_entries", "stream=nb_read_packets", "-of", "csv=p=0"])
            .arg(output)
            .output()
            .unwrap();
        String::from_utf8_lossy(&probe.stdout)
            .trim()
            .parse()
            .unwrap()
    }

    fn stream_seconds(&self, output: &Path, kind: &str) -> f64 {
        let tools = tools::verified_toolchain(&self.paths, &TransferControl::default()).unwrap();
        let probe = std::process::Command::new(&tools.ffprobe)
            .args(["-v", "error", "-show_entries", "stream=codec_type,duration"])
            .args(["-of", "json"])
            .arg(output)
            .output()
            .unwrap();
        let value: Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = value["streams"].as_array().unwrap();
        let stream = streams.iter().find(|stream| stream["codec_type"] == kind);
        stream.unwrap_or_else(|| panic!("no {kind}: {value}"))["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap()
    }
}

impl Server {
    /// How many requests for a segment came in.
    fn served_segments(&self) -> usize {
        let requests = self.requests.lock().unwrap();
        requests.iter().filter(|name| name.ends_with(".ts")).count()
    }

    fn serve(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let name = line
                .split_whitespace()
                .nth(1)
                .and_then(|target| target.rsplit('/').next())
                .unwrap_or_default()
                .to_owned();
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 {
                    return;
                }
                if header == "\r\n" {
                    break;
                }
            }
            let count = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(name.clone());
                requests.iter().filter(|served| **served == name).count()
            };
            if self
                .dropped
                .is_some_and(|(file, times)| file == name && count <= times)
            {
                return;
            }
            if name.ends_with(".ts") {
                thread::sleep(self.segment_delay);
            }
            let refused = self
                .failing
                .is_some_and(|(file, times)| file == name && count <= times);
            let body = (!refused)
                .then(|| fs::read(self.site.join(&name)).ok())
                .flatten();
            let reply = match &body {
                Some(body) => format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()),
                None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into(),
            };
            if writer.write_all(reply.as_bytes()).is_err()
                || body.is_some_and(|body| writer.write_all(&body).is_err())
            {
                return;
            }
        }
    }
}

/// The check a downloaded tool set passes before it replaces the active one also passes with the
/// installed tools, and takes seconds.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn the_installed_tools_pass_the_self_test() {
    let tools = tools::verified_toolchain(&shared_profile(), &TransferControl::default())
        .expect("the installed media tools");
    let scratch =
        std::env::temp_dir().join(format!("ssdownload-selftest-{}", uuid::Uuid::new_v4()));
    let started = Instant::now();
    let result = self_test(&tools, &scratch, &TransferControl::default());
    let elapsed = started.elapsed();
    let _ = fs::remove_dir_all(&scratch);

    result.expect("the self-test of the installed tools");
    assert!(elapsed < Duration::from_secs(30), "{elapsed:?}");
}

/// A tool set that has just been through the self-test, whether it passed or failed, and its
/// scratch folder can be deleted at once: none of the check's processes keeps a file open.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_tool_set_can_be_deleted_right_after_its_self_test() {
    let installed = tools::verified_toolchain(&shared_profile(), &TransferControl::default())
        .expect("the installed media tools");
    let ffmpeg_dir = installed.ffmpeg.parent().unwrap();

    // The second set has a tool that cannot do yt-dlp's work, so its self-test fails.
    for (broken, yt_dlp) in [(false, &installed.yt_dlp), (true, &installed.ffprobe)] {
        let root = std::env::temp_dir().join(format!("ssdownload-staged-{}", uuid::Uuid::new_v4()));
        let scratch = root.with_file_name(format!(
            "{}-selftest",
            root.file_name().unwrap().to_string_lossy()
        ));
        let stage = |source: &Path, target: PathBuf| {
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::copy(source, &target).unwrap();
            target
        };
        let staged = tools::VerifiedTools::staged(
            stage(yt_dlp, root.join("yt-dlp").join("yt-dlp.exe")),
            stage(&installed.deno, root.join("deno").join("deno.exe")),
            stage(
                &installed.ffmpeg,
                root.join("ffmpeg").join("bin").join("ffmpeg.exe"),
            ),
            stage(
                &installed.ffprobe,
                root.join("ffmpeg").join("bin").join("ffprobe.exe"),
            ),
        );
        for entry in fs::read_dir(ffmpeg_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "dll") {
                stage(
                    &path,
                    root.join("ffmpeg")
                        .join("bin")
                        .join(path.file_name().unwrap()),
                );
            }
        }

        let result = self_test(&staged, &scratch, &TransferControl::default());
        assert_eq!(result.is_err(), broken, "{result:?}");
        let removed = fs::remove_dir_all(&root).and(fs::remove_dir_all(&scratch));

        removed.expect("the folders of the checked set could not be deleted");
        assert!(!root.exists() && !scratch.exists());
    }
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_source_with_a_longer_audio_playlist_downloads_both_streams_at_once() {
    // The audio playlist runs 8 s past the video's, as streaming sites serve it.
    let fixture = Fixture::new(Source {
        video_seconds: 12,
        audio_seconds: 20,
        segment_delay: Duration::from_millis(100),
        ..Source::default()
    });
    let output = fixture
        .download(&TransferControl::default(), 16)
        .expect("the download");

    assert!((fixture.stream_seconds(&output, "video") - 12.0).abs() < 0.5);
    assert!((fixture.stream_seconds(&output, "audio") - 20.0).abs() < 0.5);
    assert!(fixture.requests("v").iter().all(|count| *count == 1));
    assert!(fixture.requests("a").iter().all(|count| *count == 1));
    // The audio stream starts before the video stream ends: one pass, not one after the other.
    let (first_audio, _) = fixture.span("a");
    let (_, last_video) = fixture.span("v");
    assert!(first_audio < last_video, "{first_audio} {last_video}");
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn video_segments_that_end_with_a_parameter_set_merge_with_every_picture_and_no_other() {
    // The parser hands the trailing parameter set of the last segment over as a packet of its
    // own, without a picture.
    let fixture = Fixture::new(Source {
        video_seconds: 8,
        audio_seconds: 8,
        trailing_parameter_set: true,
        ..Source::default()
    });
    let output = fixture
        .download(&TransferControl::default(), 4)
        .unwrap_or_else(|error| panic!("{error:#}"));

    assert_eq!(fixture.video_packets(&output), 200);
    assert!((fixture.stream_seconds(&output, "video") - 8.0).abs() < 0.1);
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_server_that_drops_the_connection_once_at_the_analysis_fails_that_attempt_retryably() {
    let fixture = Fixture::new(Source {
        video_seconds: 4,
        audio_seconds: 4,
        dropped: Some(("master.m3u8", 1)),
        ..Source::default()
    });

    let first = fixture
        .download(&TransferControl::default(), 4)
        .expect_err("the first attempt");

    assert!(
        crate::engine::retryable_error(&first),
        "not retried: {first:#}"
    );
    let output = fixture
        .download(&TransferControl::default(), 4)
        .unwrap_or_else(|error| panic!("the retry failed after: {first:#}\n{error:#}"));
    assert!((fixture.stream_seconds(&output, "video") - 4.0).abs() < 0.5);
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn joined_segments_are_repaired_where_their_packets_call_for_it_and_the_copy_is_read_back() {
    let control = TransferControl::default();
    let tools =
        tools::verified_toolchain(&shared_profile(), &control).expect("the installed media tools");
    let timeout = Duration::from_secs(120);
    let request = AddRequest {
        kind: DownloadKind::Video,
        container: Some("mkv".into()),
        ..AddRequest::default()
    };
    for trailing_parameter_set in [false, true] {
        let fixture = Fixture::new(Source {
            video_seconds: 6,
            audio_seconds: 6,
            trailing_parameter_set,
            ..Source::default()
        });
        let join = |prefix: &str| {
            let joined = fixture.root.join(format!("{prefix}.joined.ts"));
            let segments = (0..)
                .map(|index| fixture.server.site.join(format!("{prefix}{index}.ts")))
                .take_while(|path| path.exists())
                .map(|path| fs::read(path).unwrap())
                .collect::<Vec<_>>();
            fs::write(&joined, segments.concat()).unwrap();
            joined
        };
        let streams = [("video", join("v")), ("audio", join("a"))].map(|(role, path)| {
            crate::browser_transfer::StreamFile {
                path,
                role: role.into(),
                format_id: None,
                language: None,
            }
        });
        let staged = fixture.root.join("merged.mkv");

        // The merge fails as it is exactly where the segments end with a parameter set.
        let plain = run_capture(
            &tools.ffmpeg,
            &browser_mux_args(&request, &streams, &staged, false),
            b"",
            timeout,
            &control,
        )
        .unwrap();
        assert_eq!(
            plain.status.success() && plain.stderr.trim().is_empty(),
            !trailing_parameter_set,
            "{}",
            plain.stderr
        );
        let _ = fs::remove_file(&staged);

        let mut run = |executable: &Path, args: &[String]| {
            run_capture(executable, args, b"", timeout, &control)
        };
        let packets = video_packets(&streams[0].path, 0, &tools.ffprobe, &mut run)
            .unwrap()
            .expect("the packets of the joined segments");
        assert_eq!(repair_applies(&packets), trailing_parameter_set);

        let reason = merge_streams(&request, &streams, &staged, timeout, &tools, &control).unwrap();
        assert_eq!(
            reason, None,
            "trailing parameter set: {trailing_parameter_set}"
        );
        let merged = video_packets(&staged, 0, &tools.ffprobe, &mut run)
            .unwrap()
            .expect("the packets of the copy");
        assert_eq!(merged.len(), 150);
        assert!(times_hold(&merged));
    }
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_failed_download_and_a_failed_analysis_show_the_error_line_without_the_python_trace() {
    // The video playlist is gone for good: yt-dlp fails the download with a traceback.
    let fixture = Fixture::new(Source {
        video_seconds: 4,
        audio_seconds: 4,
        failing: Some(("video.m3u8", 1000)),
        ..Source::default()
    });
    let failure = format!(
        "{:#}",
        fixture
            .download(&TransferControl::default(), 4)
            .expect_err("the download")
    );
    assert!(failure.contains("HTTP Error 404"), "{failure}");
    for internal in ["Traceback", "File \"", "[ssdownload-stage", "yt_dlp"] {
        assert!(!failure.contains(internal), "{internal}: {failure}");
    }

    // A page with no media: yt-dlp warns, then fails the analysis.
    fs::write(
        fixture.server.site.join("page.html"),
        "<html>no media</html>",
    )
    .unwrap();
    let analysis = InspectRequest {
        url: fixture.master.replace("master.m3u8", "page.html"),
        ..InspectRequest::default()
    };
    let failure = format!(
        "{:#}",
        inspect_controlled(
            &fixture.paths,
            &analysis,
            &TransferControl::default(),
            &NetworkGovernor::new(16),
        )
        .expect_err("the analysis")
    );
    assert!(failure.starts_with("SSD-MED-006 "), "{failure}");
    assert!(failure.contains("ERROR: "), "{failure}");
    assert!(!failure.contains("WARNING:"), "{failure}");
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_failing_segment_is_retried_alone_without_restarting_its_stream() {
    let fixture = Fixture::new(Source {
        video_seconds: 12,
        audio_seconds: 20,
        failing: Some(("a5.ts", 3)),
        ..Source::default()
    });
    let output = fixture
        .download(&TransferControl::default(), 16)
        .expect("the download");

    assert!((fixture.stream_seconds(&output, "audio") - 20.0).abs() < 0.5);
    assert!(fixture.requests("v").iter().all(|count| *count == 1));
    let audio = fixture.requests("a");
    assert_eq!(audio[5], 4, "{audio:?}");
    assert!(
        audio
            .iter()
            .enumerate()
            .all(|(index, count)| index == 5 || *count == 1),
        "{audio:?}"
    );
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_paused_download_resumes_after_the_segments_it_already_has() {
    let fixture = Fixture::new(Source {
        video_seconds: 40,
        audio_seconds: 40,
        segment_delay: Duration::from_millis(300),
        ..Source::default()
    });
    let control = TransferControl::default();
    let pausing = control.clone();
    let server = Arc::clone(&fixture.server);
    thread::spawn(move || {
        while server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|name| name.ends_with(".ts"))
            .count()
            < 12
        {
            thread::sleep(Duration::from_millis(20));
        }
        pausing.pause();
    });
    // Two connections per host: four segments at a time, so most are finished at the pause.
    let paused = fixture.download(&control, 2).unwrap_err();
    assert!(format!("{paused:#}").contains("SSD-TRF-009"), "{paused:#}");
    let before =
        fixture.requests("v").iter().sum::<usize>() + fixture.requests("a").iter().sum::<usize>();

    let output = fixture
        .download(&TransferControl::default(), 2)
        .expect("the resumed download");

    assert!((fixture.stream_seconds(&output, "video") - 40.0).abs() < 0.5);
    assert!((fixture.stream_seconds(&output, "audio") - 40.0).abs() < 0.5);
    let video = fixture.requests("v");
    let audio = fixture.requests("a");
    // Only the four requests the pause cut short are made again.
    let repeated = video
        .iter()
        .chain(&audio)
        .filter(|count| **count > 1)
        .count();
    assert!(before >= 12, "{before}");
    assert!(repeated <= 4, "{video:?} {audio:?}");
    assert!(video
        .iter()
        .chain(&audio)
        .all(|count| (1..=2).contains(count)));
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_retry_after_an_attempt_that_never_reached_its_source_starts_fresh() {
    // The video playlist does not answer twice: the first attempt cannot take the source's
    // evidence and its download fails before a single segment is written. The retry finds the
    // job folder with nothing but the files the app writes first.
    let fixture = Fixture::new(Source {
        video_seconds: 6,
        audio_seconds: 6,
        failing: Some(("video.m3u8", 2)),
        ..Source::default()
    });
    let first = fixture
        .download(&TransferControl::default(), 4)
        .expect_err("the first attempt");
    let work = fixture.folder.join(".ssdownload-work");
    let mut left = Vec::new();
    for folder in fs::read_dir(&work).unwrap() {
        for file in fs::read_dir(folder.unwrap().path()).unwrap() {
            left.push(file.unwrap().file_name().into_string().unwrap());
        }
    }
    left.sort();
    assert_eq!(left, [".fragments", ".owner", ".request"], "{first:#}");

    let output = fixture
        .download(&TransferControl::default(), 4)
        .unwrap_or_else(|error| panic!("the retry failed after: {first:#}\n{error:#}"));
    assert!((fixture.stream_seconds(&output, "video") - 6.0).abs() < 0.5);
}

#[test]
#[ignore = "needs the installed media tools and waits out yt-dlp's fragment retries (~5 min)"]
fn a_playlist_the_app_does_not_download_itself_keeps_its_finished_video_through_yt_dlp() {
    // A tag the native downloader does not know leaves the source to yt-dlp. yt-dlp tries a
    // fragment 21 times (1 + `--fragment-retries 20`) before it gives the stream up, so the
    // first attempt loses `a5.ts` and the restart gets it.
    let fixture = Fixture::new(Source {
        video_seconds: 12,
        audio_seconds: 20,
        failing: Some(("a5.ts", 21)),
        playlist_tag: Some("#EXT-X-DATERANGE:ID=\"intro\",START-DATE=\"2026-01-01T00:00:00Z\""),
        ..Source::default()
    });
    let output = fixture
        .download(&TransferControl::default(), 16)
        .expect("the download");

    assert!((fixture.stream_seconds(&output, "audio") - 20.0).abs() < 0.5);
    // The video stream finished before the loss and is not downloaded again.
    assert!(fixture.requests("v").iter().all(|count| *count == 1));
    let audio = fixture.requests("a");
    assert!(audio[5] > 21, "{audio:?}");
    assert!(
        audio
            .iter()
            .enumerate()
            .all(|(index, count)| index == 5 || (1..=2).contains(count)),
        "{audio:?}"
    );
    // yt-dlp downloads the formats one after the other.
    let (first_audio, _) = fixture.span("a");
    let (_, last_video) = fixture.span("v");
    assert!(last_video < first_audio, "{first_audio} {last_video}");
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_download_started_from_the_picker_does_not_analyze_the_source_again() {
    let fixture = Fixture::new(Source {
        video_seconds: 6,
        audio_seconds: 6,
        ..Source::default()
    });
    let analysis = InspectRequest {
        url: fixture.master.clone(),
        ..InspectRequest::default()
    };
    inspect_controlled(
        &fixture.paths,
        &analysis,
        &TransferControl::default(),
        &NetworkGovernor::new(16),
    )
    .expect("the picker's analysis");
    let masters = || {
        let requests = fixture.server.requests.lock().unwrap();
        requests
            .iter()
            .filter(|name| *name == "master.m3u8")
            .count()
    };
    let analyzed = masters();

    fixture
        .download(&TransferControl::default(), 16)
        .expect("the download");

    assert_eq!(masters(), analyzed);
}

/// An encoder that writes its last frame twice with one timestamp leaves a file that decodes in
/// full; a damaged frame still fails verification.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_repeated_last_frame_timestamp_passes_verification_but_a_damaged_frame_does_not() {
    let root = std::env::temp_dir().join(format!("ssdownload-verify-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let tools = tools::verified_toolchain(&shared_profile(), &TransferControl::default())
        .expect("the installed media tools");
    let ffmpeg = |args: &[&str]| {
        let status = std::process::Command::new(&tools.ffmpeg)
            .args(["-v", "error", "-y"])
            .args(args)
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(status.success(), "{args:?}");
    };
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=320x180:rate=25:duration=4",
        "-f",
        "lavfi",
        "-i",
        "sine=duration=4",
        "-c:v",
        "libopenh264",
        "-g",
        "50",
        "-c:a",
        "aac",
        "-shortest",
        "source.ts",
    ]);
    // The 100th and last frame takes its predecessor's presentation time; the others are
    // shifted two frames later so presentation never precedes decoding.
    ffmpeg(&[
        "-i",
        "source.ts",
        "-map",
        "0",
        "-c",
        "copy",
        "-bsf:v",
        "setts=pts='if(eq(N\\,99)\\,PREV_OUTPTS\\,PTS+7200)'",
        "repeated.ts",
    ]);
    ffmpeg(&["-i", "repeated.ts", "-c", "copy", "repeated.mp4"]);
    ffmpeg(&["-i", "source.ts", "-c", "copy", "damaged.mp4"]);
    let mut bytes = fs::read(root.join("damaged.mp4")).unwrap();
    let middle = bytes.len() / 2;
    let mut state = 0x9e37_79b9_u32;
    for byte in &mut bytes[middle..middle + 16 * 1024] {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *byte = state as u8;
    }
    fs::write(root.join("damaged.mp4"), bytes).unwrap();
    let request = AddRequest {
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        ..AddRequest::default()
    };
    let verify = |name: &str| {
        verify_media_output(
            &root.join(name),
            &request,
            &MediaInfo::default(),
            &tools,
            &TransferControl::default(),
        )
    };

    let repeated = verify("repeated.mp4");
    let damaged = verify("damaged.mp4");
    let _ = fs::remove_dir_all(&root);

    repeated.expect("a repeated last timestamp is not a decoding error");
    let error = damaged.expect_err("a damaged frame fails verification");
    assert!(
        error
            .to_string()
            .contains(crate::i18n::ui("çözülemedi", "could not be decoded")),
        "{error}"
    );
}

fn run_ffmpeg(tools: &tools::VerifiedTools, root: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-y", "-nostdin"])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap()
}

/// A 10 s H.264 video and a 10 s AAC track from the real FFmpeg. The track's ADTS frames are
/// changed before they are muxed into an MP4, so a test decides what the audio looks like.
struct EndFixture {
    root: PathBuf,
    tools: Arc<tools::VerifiedTools>,
    audio: Vec<u8>,
    /// Byte offset of each ADTS frame, then the length of the track.
    frames: Vec<usize>,
}

impl EndFixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("ssdownload-end-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let tools = tools::verified_toolchain(&shared_profile(), &TransferControl::default())
            .expect("the installed media tools");
        let encodes: [&[&str]; 2] = [
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x180:rate=25:duration=10",
                "-c:v",
                "libopenh264",
                "-g",
                "50",
                "video.mp4",
            ],
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=10",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "audio.aac",
            ],
        ];
        for args in encodes {
            assert!(run_ffmpeg(&tools, &root, args).status.success(), "{args:?}");
        }
        let audio = fs::read(root.join("audio.aac")).unwrap();
        let mut frames = Vec::new();
        let mut at = 0;
        while at + 7 <= audio.len() {
            frames.push(at);
            // The 13-bit frame length spans bytes 3 to 5 of the ADTS header.
            at += (usize::from(audio[at + 3] & 3) << 11)
                | (usize::from(audio[at + 4]) << 3)
                | (usize::from(audio[at + 5]) >> 5);
        }
        frames.push(audio.len());
        Self {
            root,
            tools,
            audio,
            frames,
        }
    }

    fn last_frame(&self) -> usize {
        self.frames.len() - 2
    }

    /// The track up to the first 33 payload bytes of frame `index`, as a download that ends
    /// inside that frame has it.
    fn ending_inside(&self, index: usize) -> Vec<u8> {
        self.audio[..self.frames[index] + 40].to_vec()
    }

    /// Replaces the payload of `frames` with noise. Their headers stay, so the track still parses.
    fn add_noise(&self, audio: &mut [u8], frames: std::ops::Range<usize>) {
        let mut state = 0x9e37_79b9_u32;
        for index in frames {
            for byte in &mut audio[self.frames[index] + 7..self.frames[index + 1]] {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *byte = state as u8;
            }
        }
    }

    /// The video muxed with `audio` in place of the generated track, as `file` (its extension
    /// picks the container).
    fn mux(&self, file: &str, audio: &[u8], extra: &[&str]) -> PathBuf {
        let input = format!("{file}.aac");
        fs::write(self.root.join(&input), audio).unwrap();
        let mut args = vec![
            "-i",
            "video.mp4",
            "-i",
            &input,
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c",
            "copy",
        ];
        args.extend_from_slice(extra);
        args.push(file);
        let muxed = run_ffmpeg(&self.tools, &self.root, &args);
        assert!(
            muxed.status.success(),
            "{}",
            String::from_utf8_lossy(&muxed.stderr)
        );
        self.root.join(file)
    }

    fn verify(&self, file: &Path, full: bool, info: &MediaInfo) -> Result<()> {
        let request = AddRequest {
            kind: DownloadKind::Video,
            container: Some("mp4".into()),
            full_verification: full,
            ..AddRequest::default()
        };
        self.verify_request(file, &request, info)
    }

    fn verify_request(&self, file: &Path, request: &AddRequest, info: &MediaInfo) -> Result<()> {
        verify_media_output(
            file,
            request,
            info,
            &self.tools,
            &TransferControl::default(),
        )
        .map(|_| ())
    }

    /// The source as the extractor describes it: `seconds` long, with the tolerance an HLS
    /// source gets for two-second segments.
    fn source(seconds: f64, hls: bool) -> MediaInfo {
        MediaInfo {
            duration: Some(seconds),
            duration_tolerance: hls.then_some(2.25),
            ..MediaInfo::default()
        }
    }
}

impl Drop for EndFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn decode_failure(full: bool) -> &'static str {
    if full {
        crate::i18n::ui(
            "Tam medya doğrulaması: ses/görüntü baştan sona çözülemedi",
            "Full media verification: the audio/video could not be decoded from start to end",
        )
    } else {
        crate::i18n::ui(
            "Medya doğrulaması: örneklenen başlangıç/orta/bitiş bölümü çözülemedi",
            "Media verification: the sampled start/middle/end section could not be decoded",
        )
    }
}

/// A download whose last segment ends inside an AAC frame plays in full, but decoding that frame
/// reports an error. Where the source's duration confirms the file, the decoded streams stop half
/// a second before their end, so that frame is not judged: in an MP4 and in an MPEG-TS file that
/// does not start at zero.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_download_that_ends_inside_its_last_audio_frame_passes_verification() {
    let fixture = EndFixture::new();
    let cut_audio = fixture.ending_inside(fixture.last_frame());
    for extension in ["mp4", "ts"] {
        let whole = fixture.mux(&format!("whole.{extension}"), &fixture.audio, &[]);
        let cut = fixture.mux(&format!("cut.{extension}"), &cut_audio, &[]);

        let decoded = run_ffmpeg(
            &fixture.tools,
            &fixture.root,
            &[
                "-xerror",
                "-sseof",
                "-2",
                "-i",
                &format!("cut.{extension}"),
                "-map",
                "0:a",
                "-f",
                "null",
                "-",
            ],
        );
        assert!(
            !decoded.status.success(),
            "{extension}: the cut frame is a decode error to FFmpeg itself"
        );
        if extension == "ts" {
            let probe = std::process::Command::new(&fixture.tools.ffprobe)
                .args(["-v", "error", "-show_entries", "format=start_time"])
                .args(["-of", "default=nw=1:nk=1"])
                .arg(&cut)
                .output()
                .unwrap();
            let start: f64 = String::from_utf8_lossy(&probe.stdout)
                .trim()
                .parse()
                .unwrap();
            assert!(start > 1.0, "the file starts at {start} s");
        }
        for full in [false, true] {
            let source = EndFixture::source(10.04, false);
            fixture
                .verify(&whole, full, &source)
                .unwrap_or_else(|error| {
                    panic!("{extension}, the intact file, full {full}: {error:#}")
                });
            fixture.verify(&cut, full, &source).unwrap_or_else(|error| {
                panic!("{extension}, the cut frame, full {full}: {error:#}")
            });
        }
    }
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn damage_in_front_of_the_last_audio_frame_still_fails_verification() {
    let fixture = EndFixture::new();
    let last = fixture.last_frame();
    // Frames 180-199 are at 3.8-4.3 s, frames 424-428 at 9.1-9.2 s, 0.8 s before the end.
    let mut middle = fixture.audio.clone();
    fixture.add_noise(&mut middle, 180..200);
    let mut tail = fixture.audio.clone();
    fixture.add_noise(&mut tail, last - 45..last - 40);
    let mut tail_and_cut = fixture.ending_inside(last);
    fixture.add_noise(&mut tail_and_cut, last - 45..last - 40);
    // The audio ends inside frame 450, at 9.6 s, with noise in frames 400-404 (8.5 s) in front.
    let mut early_end = fixture.ending_inside(450);
    fixture.add_noise(&mut early_end, 400..405);

    for (name, audio) in [
        ("middle", middle),
        ("tail", tail),
        ("tail_and_cut", tail_and_cut),
        ("early_end", early_end),
    ] {
        let file = fixture.mux(&format!("{name}.mp4"), &audio, &[]);
        for full in [false, true] {
            let error = fixture
                .verify(&file, full, &EndFixture::source(10.04, true))
                .expect_err(&format!("{name}, full {full}"));
            assert_eq!(
                error.to_string(),
                decode_failure(full),
                "{name}, full {full}"
            );
        }
    }
}

/// The audio of an HLS source can end before its video, and the source's tolerance lets that pass.
/// Where the source's length is within half a second of the audio's own end, the cut frame of
/// that audio is not judged; the same file without a confirming duration is decoded to its end
/// and fails.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_stream_that_ends_before_the_others_is_bounded_by_its_own_end() {
    let fixture = EndFixture::new();
    // Frame 436 starts at 9.3 s: the audio ends inside it, the video runs to 10 s. The source is
    // 9.6 s, so each stream ends within half a second of it, and a stop 0.5 s before the
    // video's end would reach the cut frame.
    let audio = fixture.ending_inside(436);
    for extension in ["mp4", "ts"] {
        let file = fixture.mux(&format!("early.{extension}"), &audio, &[]);
        for full in [false, true] {
            fixture
                .verify(&file, full, &EndFixture::source(9.6, true))
                .unwrap_or_else(|error| panic!("{extension}, full {full}: {error:#}"));
            let unconfirmed = MediaInfo {
                duration: None,
                ..EndFixture::source(9.6, true)
            };
            let error = fixture
                .verify(&file, full, &unconfirmed)
                .expect_err(&format!("{extension}, full {full}, no source duration"));
            assert_eq!(
                error.to_string(),
                decode_failure(full),
                "{extension}, full {full}"
            );
        }
    }
}

/// One stream cut short in a download whose other stream is complete is not a complete download,
/// although the source's tolerance accepts the file: the cut stream ends more than half a second
/// before the source's length, so it is decoded to its end and the cut frame fails.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_stream_cut_short_in_an_otherwise_complete_download_is_refused() {
    let fixture = EndFixture::new();
    // Frame 390 starts at 8.3 s: the audio ends inside it, 1.7 s before the video.
    let audio = fixture.ending_inside(390);
    for extension in ["mp4", "ts"] {
        let file = fixture.mux(&format!("cut.{extension}"), &audio, &[]);
        for full in [false, true] {
            let error = fixture
                .verify(&file, full, &EndFixture::source(10.04, true))
                .expect_err(&format!("{extension}, full {full}"));
            assert_eq!(
                error.to_string(),
                decode_failure(full),
                "{extension}, full {full}"
            );
        }
    }
}

/// An extractor may report a source of 10.9 s as 10, and an old playlist may list whole-second
/// segments, so only a length with a fractional part confirms the end of a file. The tolerance the
/// source has says how far the streams may differ from a length, not that the length is exact: a
/// file of 9.6 s that ends in a cut frame is decoded to its end against a duration of 10 s with the
/// tolerance of an HLS source, with or without playlists that declare 10.9 s or 10 s. Against a
/// duration of 10.04 s, or playlists that declare 9.64 s and 9.62 s, the same file is within half
/// a second of its source.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn only_a_length_with_a_fraction_confirms_the_end_of_a_file() {
    let fixture = EndFixture::new();
    // Frame 448 starts at 9.56 s: the audio ends inside it, the video where `-t` stops it.
    let file = fixture.mux("rounded.mp4", &fixture.ending_inside(448), &["-t", "9.6"]);
    let declared = |duration: f64, video: f64, audio: f64| MediaInfo {
        declared_video_durations: vec![video],
        declared_audio_durations: vec![audio],
        ..EndFixture::source(duration, true)
    };
    for full in [false, true] {
        for (label, info) in [
            ("10 s", EndFixture::source(10.0, false)),
            ("10 s and a tolerance", EndFixture::source(10.0, true)),
            ("10 s and playlists of 10.9 s", declared(10.0, 10.9, 10.9)),
            ("10 s and playlists of 10 s", declared(10.0, 10.0, 10.0)),
            (
                "10.04 s and playlists of 10.9 s",
                declared(10.04, 10.9, 10.9),
            ),
        ] {
            let error = fixture
                .verify(&file, full, &info)
                .expect_err(&format!("{label}, full {full}"));
            assert_eq!(
                error.to_string(),
                decode_failure(full),
                "{label}, full {full}"
            );
        }
        for (label, info) in [
            ("10.04 s", EndFixture::source(10.04, false)),
            ("10.04 s and a tolerance", EndFixture::source(10.04, true)),
            ("10 s and playlists of 9.64 s", declared(10.0, 9.64, 9.62)),
        ] {
            fixture
                .verify(&file, full, &info)
                .unwrap_or_else(|error| panic!("{label}, full {full}: {error:#}"));
        }
    }
}

/// The video and the audio of an HLS source can come from playlists of different lengths. A stream
/// is confirmed by the length of its own playlist: audio that ends inside a frame at 9.3 s is
/// complete where its playlist declares 9.34 s, and cut short where the playlist declares 10.04 s.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_stream_is_confirmed_by_the_length_its_own_playlist_declares() {
    let fixture = EndFixture::new();
    // Frame 436 starts at 9.3 s: the audio ends inside it, the video runs to 10 s.
    let audio = fixture.ending_inside(436);
    let declared = |audio: f64| MediaInfo {
        declared_video_durations: vec![10.04],
        declared_audio_durations: vec![audio],
        ..EndFixture::source(10.04, true)
    };
    for extension in ["mp4", "ts"] {
        let file = fixture.mux(&format!("playlists.{extension}"), &audio, &[]);
        for full in [false, true] {
            fixture
                .verify(&file, full, &declared(9.34))
                .unwrap_or_else(|error| panic!("{extension}, full {full}: {error:#}"));
            let error = fixture
                .verify(&file, full, &declared(10.04))
                .expect_err(&format!(
                    "{extension}, full {full}, a longer audio playlist"
                ));
            assert_eq!(
                error.to_string(),
                decode_failure(full),
                "{extension}, full {full}"
            );
        }
    }
}

/// A kind can list the lengths of several playlists: a master playlist without `CODECS` leaves the
/// codecs of its variants unnamed, so the video playlist's length counts for the audio too, and
/// several audio renditions can be selected. A stream is held to the longest of them, so audio
/// that stops short of the longest length is not confirmed by a shorter one it happens to end at.
/// The file has video to 9 s and audio that ends inside a frame at 9 s, 1 s short of a playlist of
/// 10.04 s and 21 s short of one of 30.04 s.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_stream_is_held_to_the_longest_length_its_kind_declares() {
    let fixture = EndFixture::new();
    // Frame 421 starts at 8.98 s: the audio ends inside it, the video where `-t` stops it.
    let file = fixture.mux("listed.mp4", &fixture.ending_inside(421), &["-t", "9"]);
    let listed = |duration: Option<f64>, audio: &[f64]| MediaInfo {
        duration,
        declared_video_durations: vec![9.04],
        declared_audio_durations: audio.to_vec(),
        ..EndFixture::source(10.04, true)
    };
    for full in [false, true] {
        fixture
            .verify(&file, full, &listed(Some(10.04), &[9.04]))
            .unwrap_or_else(|error| panic!("the audio playlist of 9.04 s, full {full}: {error:#}"));
        for (label, info) in [
            (
                "audio playlists of 9.04 s and 10.04 s",
                listed(Some(10.04), &[9.04, 10.04]),
            ),
            (
                "an audio playlist of 10.04 s",
                listed(Some(10.04), &[10.04]),
            ),
            (
                "audio playlists of 9.04 s and 30.04 s, no duration",
                listed(None, &[9.04, 30.04]),
            ),
        ] {
            let error = fixture
                .verify(&file, full, &info)
                .expect_err(&format!("{label}, full {full}"));
            assert_eq!(
                error.to_string(),
                decode_failure(full),
                "{label}, full {full}"
            );
        }
        let error = fixture
            .verify(&file, full, &listed(None, &[30.04]))
            .expect_err(&format!("an audio playlist of 30.04 s, full {full}"));
        assert_eq!(
            crate::error_codes::code_of(&error),
            Some(crate::error_codes::TRF_012),
            "full {full}: {error:#}"
        );
    }
}

/// FFmpeg writes the tag `DURATION` of a Matroska stream as the end time of the stream, so audio
/// that starts a second late and ends in a cut frame at 11 s is confirmed by a source of 11.04 s and
/// its last frame is left out.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_matroska_stream_that_starts_late_is_bounded_by_its_end_time() {
    let fixture = EndFixture::new();
    fs::write(
        fixture.root.join("late.aac"),
        fixture.ending_inside(fixture.last_frame()),
    )
    .unwrap();
    let muxed = run_ffmpeg(
        &fixture.tools,
        &fixture.root,
        &[
            "-i",
            "video.mp4",
            "-itsoffset",
            "1",
            "-i",
            "late.aac",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c",
            "copy",
            "late.mkv",
        ],
    );
    assert!(
        muxed.status.success(),
        "{}",
        String::from_utf8_lossy(&muxed.stderr)
    );
    let file = fixture.root.join("late.mkv");
    let probe = std::process::Command::new(&fixture.tools.ffprobe)
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(&file)
        .output()
        .unwrap();
    let probe: Value = serde_json::from_slice(&probe.stdout).unwrap();
    let audio = probe["streams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stream| stream["codec_type"] == "audio")
        .unwrap();
    assert!(
        audio["duration"].is_null() && audio["tags"]["DURATION"].is_string(),
        "the audio has only the tag: {audio}"
    );

    for full in [false, true] {
        fixture
            .verify(&file, full, &EndFixture::source(11.04, true))
            .unwrap_or_else(|error| panic!("full {full}: {error:#}"));
    }
}

/// FFmpeg counts a decode run from the start of the container, which a subtitle that starts a
/// little before the audio and video puts earlier than both. Here the video and audio start at
/// 0.8 s and a cue at 0 sets the start of the container, so a stop half a second before the end of
/// a stream is 0.5 s before it on that timeline. Damage in the audio 0.7 s before its end is
/// decoded and the cut last frame is not.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn decoding_stops_half_a_second_before_the_end_counted_from_the_container_start() {
    let fixture = EndFixture::new();
    fs::write(
        fixture.root.join("cue.srt"),
        "1\n00:00:00,000 --> 00:00:00,500\nhello\n",
    )
    .unwrap();
    // Frames 418-421 start at 8.92-8.98 s of the audio, which is 9.72-9.78 s in the file.
    let clean = fixture.ending_inside(fixture.last_frame());
    let mut damaged = clean.clone();
    fixture.add_noise(&mut damaged, 418..422);
    let mut files = Vec::new();
    for (name, audio) in [("clean", &clean), ("damaged", &damaged)] {
        let input = format!("{name}.aac");
        let output = format!("{name}.mkv");
        fs::write(fixture.root.join(&input), audio).unwrap();
        let muxed = run_ffmpeg(
            &fixture.tools,
            &fixture.root,
            &[
                "-itsoffset",
                "0.8",
                "-i",
                "video.mp4",
                "-itsoffset",
                "0.8",
                "-i",
                &input,
                "-i",
                "cue.srt",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:s",
                "-c:v",
                "copy",
                "-c:a",
                "copy",
                "-c:s",
                "srt",
                &output,
            ],
        );
        assert!(
            muxed.status.success(),
            "{}",
            String::from_utf8_lossy(&muxed.stderr)
        );
        files.push(fixture.root.join(output));
    }
    let probe = std::process::Command::new(&fixture.tools.ffprobe)
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(&files[0])
        .output()
        .unwrap();
    let probe: Value = serde_json::from_slice(&probe.stdout).unwrap();
    let start = |value: &Value| numeric_seconds(&value["start_time"]).unwrap();
    let video = probe["streams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stream| stream["codec_type"] == "video")
        .unwrap();
    assert!(
        start(&probe["format"]) < 0.1 && start(video) > 0.7,
        "the container starts at {}, the video at {}",
        start(&probe["format"]),
        start(video)
    );

    for full in [false, true] {
        fixture
            .verify(&files[0], full, &EndFixture::source(10.04, true))
            .unwrap_or_else(|error| panic!("the clean file, full {full}: {error:#}"));
        let error = fixture
            .verify(&files[1], full, &EndFixture::source(10.04, true))
            .expect_err(&format!("the damaged file, full {full}"));
        assert_eq!(error.to_string(), decode_failure(full), "full {full}");
    }
}

/// A download that is cut short ends inside a frame, and so does a source whose last segment
/// does. Only the source's duration tells them apart, so the end is decoded wherever that does
/// not confirm the file to within half a second: whatever the source's tolerance, for a playlist,
/// a live recording and a source without a duration. The source of 9.04 s confirms the file that
/// ends at 9 s.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_download_cut_short_inside_a_frame_is_refused_unless_the_source_confirms_it() {
    let fixture = EndFixture::new();
    // Frame 421 starts at 8.98 s: the audio ends inside it, the video where `-t` stops it.
    let short = fixture.mux("short.mp4", &fixture.ending_inside(421), &["-t", "9"]);
    let playlist = AddRequest {
        kind: DownloadKind::Video,
        playlist: true,
        ..AddRequest::default()
    };
    let live = MediaInfo {
        is_live: true,
        ..EndFixture::source(10.04, true)
    };

    // The default tolerance of half a second sees a second missing on its own.
    let missing = crate::i18n::ui_format!(
        "Medya doğrulaması: çıktı süresi kaynakla eşleşmiyor (erken bitiş toleransı {tolerance:.3} sn; geç bitiş {0:.3} sn)",
        "Media verification: the output duration does not match the source (early-end tolerance {tolerance:.3} s; late end {0:.3} s)",
        1.5,
        tolerance = 0.5
    );
    for full in [false, true] {
        let error = fixture
            .verify(&short, full, &EndFixture::source(10.0, false))
            .expect_err("a second shorter than the source");
        assert_eq!(error.to_string(), missing, "full {full}");

        for (label, info) in [
            ("an HLS source's tolerance", EndFixture::source(10.04, true)),
            ("no source duration", MediaInfo::default()),
            ("a live recording", live.clone()),
        ] {
            let error = fixture
                .verify(&short, full, &info)
                .expect_err(&format!("{label}, full {full}"));
            assert_eq!(
                error.to_string(),
                decode_failure(full),
                "{label}, full {full}"
            );
        }
        let error = fixture
            .verify_request(
                &short,
                &AddRequest {
                    full_verification: full,
                    ..playlist.clone()
                },
                &EndFixture::source(10.04, true),
            )
            .expect_err("a playlist");
        assert_eq!(
            error.to_string(),
            decode_failure(full),
            "a playlist, full {full}"
        );

        fixture
            .verify(&short, full, &EndFixture::source(9.04, false))
            .unwrap_or_else(|error| panic!("the same file when its source ends there: {error:#}"));
    }
}

/// Speech-recognition captions can hold cues that end where they start and two cues that start
/// together; they still reach the MP4 as one subtitle track, also when the request names no
/// container and the source's MP4 is kept.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn captions_with_empty_and_simultaneous_cues_mux_into_mp4() {
    let root = std::env::temp_dir().join(format!("ssdownload-captions-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let tools = tools::verified_toolchain(&shared_profile(), &TransferControl::default())
        .expect("the installed media tools");
    let status = std::process::Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=size=320x180:rate=25:duration=8")
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=duration=8",
            "-c:v",
            "libopenh264",
        ])
        .args(["-c:a", "aac", "-shortest", "video.mp4"])
        .current_dir(&root)
        .status()
        .unwrap();
    assert!(status.success());
    let captions = "1\n00:00:01,50 --> 00:00:01,50\nInvisible\n\n\
                    2\n00:00:03,01 --> 00:00:03,61\nWhere\n\n\
                    3\n00:00:03,01 --> 00:00:03,61\nwhere.\n\n\
                    4\n00:00:05,00 --> 00:00:06,00\nThere\n";
    fs::write(root.join("served.srt"), captions).unwrap();
    fs::write(root.join("captions.srt"), captions).unwrap();
    let request = AddRequest {
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        external_subtitles: vec![ExternalSubtitle {
            language: "en".into(),
            label: "English".into(),
            ..ExternalSubtitle::default()
        }],
        ..AddRequest::default()
    };
    let kept_request = AddRequest {
        container: None,
        ..request.clone()
    };
    let mux = |request: &AddRequest, subtitle: &str, output: &str| {
        let args = selected_output_args(
            &root.join("video.mp4"),
            &[root.join(subtitle)],
            &root.join(output),
            request,
            1,
            None,
        );
        std::process::Command::new(&tools.ffmpeg)
            .args(args)
            .output()
            .unwrap()
    };
    let verify = |request: &AddRequest, output: &str| {
        verify_media_output(
            &root.join(output),
            request,
            &MediaInfo::default(),
            &tools,
            &TransferControl::default(),
        )
    };

    let served = mux(&request, "served.srt", "served.mp4");
    let checked = validate_external_subtitle_file(
        &root.join("captions.srt"),
        &request.external_subtitles[0],
        Some(8.0),
        None,
    );
    let muxed = mux(&request, "captions.srt", "captions.mp4");
    let verified = verify(&request, "captions.mp4");
    // A request without a container keeps the source's MP4.
    let kept = mux(&kept_request, "captions.srt", "kept.mp4");
    let kept_verified = verify(&kept_request, "kept.mp4");
    let text = std::process::Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(root.join("captions.mp4"))
        .args(["-map", "0:s", "-f", "srt", "-"])
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&root);

    assert!(
        !served.status.success(),
        "the captions as served cannot be stored in MP4"
    );
    checked.expect("the captions pass validation");
    assert!(
        muxed.status.success() && muxed.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&muxed.stderr)
    );
    let text = String::from_utf8_lossy(&text.stdout).replace("\r\n", "\n");
    assert!(text.contains("Where\nwhere."), "{text}");
    assert!(text.contains("There"), "{text}");
    assert!(!text.contains("Invisible"), "{text}");
    verified.expect("the MP4 with the captions passes verification");
    assert!(
        kept.status.success() && kept.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&kept.stderr)
    );
    kept_verified.expect("the kept MP4 with the captions passes verification");
}

/// The browser transfer writes the segments of an HLS variant one after the other. A variant that
/// holds the video and the audio together, sent as an `audio` stream for an audio-only request,
/// gives an output with the audio alone that passes the verification, for both segment kinds; sent
/// as a `video` or `file` stream the same request is refused.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn the_audio_of_a_combined_stream_is_muxed_and_verified_as_an_audio_only_output() {
    let paths = shared_profile();
    let tools = tools::verified_toolchain(&paths, &TransferControl::default())
        .expect("the installed media tools");
    for (label, fragmented) in [("MPEG-TS segments", false), ("fMP4 segments", true)] {
        let root =
            std::env::temp_dir().join(format!("ssdownload-combined-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let mut encode = std::process::Command::new(&tools.ffmpeg);
        encode
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc=size=320x180:rate=25:duration=4")
            .args(["-f", "lavfi", "-i"])
            .arg("sine=frequency=440:sample_rate=48000:duration=4")
            .args([
                "-c:v",
                "libopenh264",
                "-g",
                "50",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
            ])
            .args(["-f", "hls", "-hls_time", "2", "-hls_playlist_type", "vod"]);
        if fragmented {
            encode
                .args(["-hls_segment_type", "fmp4", "-hls_fmp4_init_filename"])
                .arg(root.join("init.mp4"));
        }
        let extension = if fragmented { "m4s" } else { "ts" };
        encode
            .arg("-hls_segment_filename")
            .arg(root.join(format!("seg%d.{extension}")))
            .arg(root.join("variant.m3u8"));
        assert!(encode.status().unwrap().success(), "{label}: encoding");

        let mut bytes = if fragmented {
            fs::read(root.join("init.mp4")).unwrap()
        } else {
            Vec::new()
        };
        let mut segments = 0;
        while let Ok(segment) = fs::read(root.join(format!("seg{segments}.{extension}"))) {
            bytes.extend(segment);
            segments += 1;
        }
        assert!(segments >= 2, "{label}: {segments} segments");
        let combined = root.join("stream-1");
        fs::write(&combined, bytes).unwrap();

        let request = AddRequest {
            url: "https://site.example/master.m3u8".into(),
            kind: DownloadKind::Audio,
            audio_format_id: Some("hls-300".into()),
            expected_audio: Some(true),
            ..AddRequest::default()
        };
        let stream = |role: &str| crate::browser_transfer::StreamFile {
            path: combined.clone(),
            role: role.into(),
            format_id: Some("hls-300".into()),
            language: None,
        };
        let streams = [stream("audio")];
        let output = root.join("audio.mkv");
        let control = TransferControl::default();
        mux_browser_streams(&paths, &request, &streams, &output, &control)
            .unwrap_or_else(|error| panic!("{label}: {error:#}"));
        verify_external_result(&paths, &request, &output, &streams, Some(4.0), true)
            .unwrap_or_else(|error| panic!("{label}: {error:#}"));
        for (role, refusal) in [
            (
                "video",
                crate::i18n::ui(
                    "Tarayıcı yalnız ses aktarımında görüntü akışı gönderdi",
                    "The browser sent a video stream in an audio-only transfer",
                ),
            ),
            (
                "file",
                crate::i18n::ui(
                    "Tarayıcı bilinmeyen bir medya akışı rolü gönderdi",
                    "The browser sent an unknown media stream role",
                ),
            ),
        ] {
            let refused = root.join(format!("{role}.mkv"));
            let error = mux_browser_streams(&paths, &request, &[stream(role)], &refused, &control)
                .err()
                .unwrap_or_else(|| panic!("{label}: the same stream sent as {role} is accepted"));
            assert_eq!(error.to_string(), refusal, "{label}: {role}");
        }

        let probe = std::process::Command::new(&tools.ffprobe)
            .args(["-v", "error", "-show_entries", "stream=codec_type"])
            .args(["-of", "json"])
            .arg(&output)
            .output()
            .unwrap();
        let value: Value = serde_json::from_slice(&probe.stdout).unwrap();
        let kinds = value["streams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|stream| stream["codec_type"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(
            kinds,
            ["audio"],
            "{label}: the output holds the audio alone"
        );
    }
}

/// The download folder is the user's choice and holds the media workspace, whose files then pass
/// the 259 characters of an unprefixed Windows path. Both downloaders still finish with an MP4.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_download_into_a_deep_folder_completes_as_an_mp4() {
    // A tag the app's own downloader does not know leaves the source to yt-dlp.
    let unknown_tag = "#EXT-X-DATERANGE:ID=\"intro\",START-DATE=\"2026-01-01T00:00:00Z\"";
    for (label, playlist_tag) in [
        ("the app's own downloader", None),
        ("yt-dlp", Some(unknown_tag)),
    ] {
        let fixture = Fixture::new(Source {
            video_seconds: 6,
            audio_seconds: 6,
            playlist_tag,
            deep_folder: true,
            ..Source::default()
        });
        let output = fixture
            .download(&TransferControl::default(), 4)
            .unwrap_or_else(|error| panic!("{label}: {error:#}"));

        let owner = crate::output::identity(&output).unwrap();
        let part_file = workspace_path(&output, &owner).join("media.fhls-300.mp4.part");
        assert!(
            part_file.as_os_str().len() > 259,
            "{label}: the work files must pass MAX_PATH: {part_file:?}"
        );
        let tools = tools::verified_toolchain(&fixture.paths, &TransferControl::default()).unwrap();
        let container = container_of(&tools, &output);
        assert!(
            container.split(',').any(|name| name == "mp4"),
            "{label}: {container}"
        );
        assert!((fixture.stream_seconds(&output, "video") - 6.0).abs() < 0.5);
        assert!((fixture.stream_seconds(&output, "audio") - 6.0).abs() < 0.5);
    }
}

/// ffprobe's name for the container of `file`.
fn container_of(tools: &tools::VerifiedTools, file: &Path) -> String {
    let probe = std::process::Command::new(&tools.ffprobe)
        .args(["-v", "error", "-show_entries", "format=format_name"])
        .args(["-of", "default=nw=1:nk=1"])
        .arg(file)
        .output()
        .unwrap();
    String::from_utf8_lossy(&probe.stdout).trim().to_owned()
}

/// yt-dlp that cannot start FFmpeg warns, keeps the MPEG-TS it downloaded under an `.mp4` name
/// and exits successfully. Such a file, or any file whose container is not the one its extension
/// names, fails verification; the real containers behind the same extensions pass.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_file_in_another_container_than_its_extension_names_fails_verification() {
    let root = std::env::temp_dir().join(format!("ssdownload-container-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let tools = tools::verified_toolchain(&shared_profile(), &TransferControl::default())
        .expect("the installed media tools");
    let ffmpeg = |args: &[&str]| {
        let output = std::process::Command::new(&tools.ffmpeg)
            .args(["-v", "error", "-y"])
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}");
    };
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=320x180:rate=25:duration=4",
        "-f",
        "lavfi",
        "-i",
        "sine=duration=4",
        "-c:v",
        "libopenh264",
        "-g",
        "50",
        "-c:a",
        "aac",
        "-shortest",
        "source.mkv",
    ]);
    // (file, muxer forced for the copy, whether the extension names that container)
    let copies = [
        ("right.mp4", "mp4", true),
        ("right.mov", "mov", true),
        ("right.mkv", "matroska", true),
        ("wrong.mp4", "mpegts", false),
        ("wrong.mov", "matroska", false),
        ("wrong.mkv", "mp4", false),
    ];
    for (file, muxer, _) in copies {
        ffmpeg(&["-i", "source.mkv", "-c", "copy", "-f", muxer, file]);
    }
    let audio_copies = [("right.m4a", "ipod", true), ("wrong.m4a", "mpegts", false)];
    for (file, muxer, _) in audio_copies {
        ffmpeg(&["-i", "source.mkv", "-vn", "-c", "copy", "-f", muxer, file]);
    }
    let verify = |file: &str, kind: DownloadKind| {
        let request = AddRequest {
            kind,
            ..AddRequest::default()
        };
        verify_media_output(
            &root.join(file),
            &request,
            &MediaInfo::default(),
            &tools,
            &TransferControl::default(),
        )
    };

    let outcomes = copies
        .iter()
        .map(|(file, _, right)| (file, right, verify(file, DownloadKind::Video)))
        .chain(
            audio_copies
                .iter()
                .map(|(file, _, right)| (file, right, verify(file, DownloadKind::Audio))),
        )
        .collect::<Vec<_>>();
    let _ = fs::remove_dir_all(&root);

    for (file, right, outcome) in outcomes {
        if *right {
            outcome.unwrap_or_else(|error| panic!("{file}: {error:#}"));
        } else {
            let error = outcome.expect_err(file);
            let extension = file.rsplit('.').next().unwrap();
            assert!(
                error.to_string().contains(&format!(".{extension}")),
                "{file}: {error}"
            );
        }
    }
}

/// The browser relays a muxed HLS playlist as one file of MPEG-TS segments, and a packed-audio
/// playlist as raw ADTS, whatever container the job's name promises. A media job gets a copy of
/// the file in the container its name asks for, also when the segments were muxed one by one; a
/// file already in it and a raw file job are moved as they are.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_relayed_file_is_copied_into_the_container_its_name_promises() {
    let paths = shared_profile();
    let tools = tools::verified_toolchain(&paths, &TransferControl::default())
        .expect("the installed media tools");
    let root = std::env::temp_dir().join(format!("ssdownload-relayed-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let ffmpeg = |args: &[&str]| {
        let output = std::process::Command::new(&tools.ffmpeg)
            .args(["-v", "error", "-y"])
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let sources = [
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=320x180:rate=25:duration=4",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=4",
        "-c:v",
        "libopenh264",
        "-g",
        "50",
        "-c:a",
        "aac",
        "-b:a",
        "64k",
    ];
    let encode = |extra: &[&str]| ffmpeg(&[&sources[..], extra].concat());
    encode(&[
        "-f",
        "hls",
        "-hls_time",
        "2",
        "-hls_playlist_type",
        "vod",
        "-hls_segment_filename",
        "seg%d.ts",
        "variant.m3u8",
    ]);
    let mut transport = Vec::new();
    let mut segments = 0;
    while let Ok(segment) = fs::read(root.join(format!("seg{segments}.ts"))) {
        transport.extend(segment);
        segments += 1;
    }
    assert!(segments >= 2, "{segments} segments");
    // Segments muxed one by one restart the continuity counters of the transport stream, and
    // FFmpeg flags the packets at the join as corrupt. The offset undoes the muxer's start delay
    // of 1.4 s, so the timestamps stay continuous.
    ffmpeg(&[
        "-copyts",
        "-i",
        "seg1.ts",
        "-c",
        "copy",
        "-output_ts_offset",
        "-1.4",
        "-f",
        "mpegts",
        "seg1-restarted.ts",
    ]);
    let mut restarted = fs::read(root.join("seg0.ts")).unwrap();
    restarted.extend(fs::read(root.join("seg1-restarted.ts")).unwrap());
    encode(&["-f", "mp4", "right.mp4"]);
    let in_mp4 = fs::read(root.join("right.mp4")).unwrap();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=4",
        "-c:a",
        "aac",
        "-f",
        "adts",
        "packed.aac",
    ]);
    let packed = fs::read(root.join("packed.aac")).unwrap();

    // (job name, relayed bytes, kind, container of the request, ffprobe's name for the result)
    let jobs = [
        ("a.mp4", &transport, DownloadKind::Video, Some("mp4"), "mp4"),
        (
            "b.mkv",
            &transport,
            DownloadKind::Video,
            Some("mkv"),
            "matroska",
        ),
        ("c.mp4", &in_mp4, DownloadKind::Video, Some("mp4"), "mp4"),
        ("d.m4a", &packed, DownloadKind::Audio, None, "mp4"),
        ("e.mp4", &transport, DownloadKind::File, None, "mpegts"),
        ("f.mp4", &restarted, DownloadKind::Video, Some("mp4"), "mp4"),
    ];
    let control = TransferControl::default();
    let mut failures = Vec::new();
    for (name, bytes, kind, container, expected) in jobs {
        let source = root.join(format!("stream-{name}"));
        fs::write(&source, bytes).unwrap();
        let request = AddRequest {
            url: "https://site.example/master.m3u8".into(),
            kind,
            container: container.map(str::to_owned),
            ..AddRequest::default()
        };
        let output = root.join(name);
        if let Err(error) = place_browser_file(&paths, &request, &source, &output, &control) {
            failures.push(format!("{name}: {error:#}"));
            continue;
        }
        if source.exists() {
            failures.push(format!("{name}: the relayed file is still in the transfer"));
        }
        let container = container_of(&tools, &output);
        if !container.split(',').any(|format| format == expected) {
            failures.push(format!("{name}: holds {container}, not {expected}"));
        }
        if kind == DownloadKind::File {
            if fs::read(&output).unwrap() != *bytes {
                failures.push(format!("{name}: a raw file job changed the bytes"));
            }
        } else if let Err(error) =
            verify_external_result(&paths, &request, &output, &[], Some(4.0), true)
        {
            failures.push(format!("{name}: {error:#}"));
        }
        if name == "c.mp4" && fs::read(&output).unwrap() != *bytes {
            failures.push(format!("{name}: a file in the right container changed"));
        }
    }
    let _ = fs::remove_dir_all(&root);
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A relayed MPEG-TS file whose audio ends inside its last frame is copied into the container its
/// name promises and then verified like any download: the copy keeps the cut frame instead of
/// stopping on it, the verification leaves that frame out where the source's length confirms the
/// audio's end and decodes it where the length is a whole number of seconds, and audio that stops
/// well before the video is refused for its length.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_relayed_transport_stream_with_a_cut_last_frame_is_copied_and_then_verified() {
    let fixture = EndFixture::new();
    let paths = shared_profile();
    let control = TransferControl::default();
    let request = AddRequest {
        url: "https://site.example/master.m3u8".into(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        ..AddRequest::default()
    };
    let place = |name: &str, audio: &[u8]| -> PathBuf {
        let relayed = fixture.mux(&format!("{name}.ts"), audio, &[]);
        let output = fixture.root.join(format!("{name}.mp4"));
        place_browser_file(&paths, &request, &relayed, &output, &control)
            .unwrap_or_else(|error| panic!("{name}: {error:#}"));
        assert!(!relayed.exists(), "{name}: the relayed file is still there");
        let container = container_of(&fixture.tools, &output);
        assert!(
            container.split(',').any(|format| format == "mp4"),
            "{name}: holds {container}"
        );
        output
    };
    // The last frame is cut at 10 s; the other file's audio ends inside frame 390, at 8.3 s.
    let cut = place("cut", &fixture.ending_inside(fixture.last_frame()));
    let early = place("early", &fixture.ending_inside(390));

    for full in [false, true] {
        fixture
            .verify(&cut, full, &EndFixture::source(10.04, false))
            .unwrap_or_else(|error| {
                panic!("the cut frame, source of 10.04 s, full {full}: {error:#}")
            });
        let error = fixture
            .verify(&cut, full, &EndFixture::source(10.0, false))
            .expect_err(&format!("the cut frame, source of 10 s, full {full}"));
        assert_eq!(error.to_string(), decode_failure(full), "full {full}");
        let error = fixture
            .verify(&early, full, &EndFixture::source(10.04, false))
            .expect_err(&format!("the audio 1.7 s short, full {full}"));
        assert_eq!(
            crate::error_codes::code_of(&error),
            Some(crate::error_codes::TRF_012),
            "full {full}: {error:#}"
        );
    }
}

/// yt-dlp starts FFmpeg, FFprobe and Deno from the canonical paths the app gives it, and finds
/// each of them exactly where the path, verbatim prefix included, is at most 259 UTF-16 units:
/// the check refuses the paths yt-dlp cannot use and no others.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn yt_dlp_finds_the_tools_exactly_where_the_check_lets_them_start() {
    let tools = tools::verified_toolchain(&shared_profile(), &TransferControl::default())
        .expect("the installed media tools");
    let root = std::env::temp_dir().join(format!("ssdownload-reach-{}", uuid::Uuid::new_v4()));
    let units = |path: &Path| path.to_string_lossy().encode_utf16().count();
    // A folder under `root` in which a file called `name` has `target` units, the prefix counted.
    let folder = |name: &str, target: usize| {
        let padding = target - units(Path::new(r"\\?\")) - units(&root) - 2 - name.len();
        let folder = PathBuf::from(format!(r"\\?\{}\{}", root.display(), "p".repeat(padding)));
        fs::create_dir_all(&folder).unwrap();
        folder
    };
    let link = |from: &Path, folder: &Path| {
        let to = folder.join(from.file_name().unwrap());
        fs::hard_link(from, &to)
            .or_else(|_| fs::copy(from, &to).map(|_| ()))
            .unwrap_or_else(|error| panic!("{from:?} to {to:?}: {error}"));
        to
    };
    let bin = tools.ffmpeg.parent().unwrap();
    let ffmpeg_in = |ffprobe_units: usize| {
        let folder = folder("ffprobe.exe", ffprobe_units);
        for entry in fs::read_dir(bin).unwrap() {
            link(&entry.unwrap().path(), &folder);
        }
        folder
    };
    let reach = |ffmpeg_folder: &Path, deno: &Path| {
        let output = std::process::Command::new(&tools.yt_dlp)
            .args(["-v", "--ignore-config", "--ffmpeg-location"])
            .arg(ffmpeg_folder)
            .arg("--js-runtimes")
            .arg(format!("deno:{}", deno.display()))
            .output()
            .unwrap();
        let report = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
        // yt-dlp leaves the line out when it found none of the tools.
        let line = |marker: &str| {
            report
                .lines()
                .find(|line| line.contains(marker))
                .unwrap_or_default()
                .to_owned()
        };
        (line("exe versions:"), line("JS runtimes:"))
    };

    let deno_at = |target: usize| link(&tools.deno, &folder("deno.exe", target));
    let mut reached = Vec::new();
    let mut ffmpeg_folders = Vec::new();
    for ffprobe_units in [259, 260, 261] {
        let ffmpeg_folder = ffmpeg_in(ffprobe_units);
        let (tools_line, _) = reach(&ffmpeg_folder, &tools.deno);
        let ffmpeg = ffmpeg_folder.join("ffmpeg.exe");
        let ffprobe = ffmpeg_folder.join("ffprobe.exe");
        assert_eq!(units(&ffprobe), ffprobe_units);
        let allowed = ensure_helpers_startable(&tools.deno, &ffmpeg, &ffprobe).is_ok();
        reached.push((
            ffprobe_units,
            tools_line.contains("ffmpeg"),
            tools_line.contains("ffprobe"),
            allowed,
        ));
        ffmpeg_folders.push(ffmpeg_folder);
    }
    for deno_units in [259, 260] {
        let deno = deno_at(deno_units);
        let (tools_line, runtimes) = reach(&ffmpeg_folders[0], &deno);
        let allowed = ensure_helpers_startable(&deno, &tools.ffmpeg, &tools.ffprobe).is_ok();
        reached.push((
            deno_units,
            tools_line.contains("ffmpeg"),
            runtimes.contains("deno"),
            allowed,
        ));
    }
    let _ = fs::remove_dir_all(&root);

    // (length of the file, ffmpeg found, the other tool found, the check lets the job start)
    assert_eq!(
        reached,
        [
            (259, true, true, true),
            (260, true, false, false),
            (261, false, false, false),
            (259, true, true, true),
            (260, true, false, false),
        ]
    );
}

/// An audio download of an audio rendition, or of a playlist that holds the video too, runs in
/// the app and gives what yt-dlp gives for the same media: the same file type and the very same
/// audio packets, as MP3 and as the source's own AAC.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn an_audio_download_converts_in_the_app_as_yt_dlp_converts_it() {
    let tools = tools::verified_toolchain(&shared_profile(), &TransferControl::default())
        .expect("the installed media tools");
    let packets = |path: &Path| {
        let digest = std::process::Command::new(&tools.ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:a", "-c", "copy", "-f", "md5", "-"])
            .output()
            .unwrap();
        assert!(digest.status.success(), "{}", path.display());
        String::from_utf8_lossy(&digest.stdout).trim().to_owned()
    };
    for muxed in [false, true] {
        for (format, extension, phase) in [
            ("mp3", "mp3", "Ses MP3 biçimine dönüştürülüyor"),
            ("original", "m4a", "Ses M4A dosyasına kopyalanıyor"),
        ] {
            let case = format!("{format}, muxed: {muxed}");
            let source = |playlist_tag| Source {
                video_seconds: 12,
                audio_seconds: 12,
                muxed,
                playlist_tag,
                ..Source::default()
            };
            let native = Fixture::new(source(None));
            let (converted, updates) = native.download_audio(format);
            let reference = Fixture::new(source(Some(
                "#EXT-X-DATERANGE:ID=\"intro\",START-DATE=\"2026-01-01T00:00:00Z\"",
            )));
            let (expected, reference_updates) = reference.download_audio(format);

            for output in [&converted, &expected] {
                assert_eq!(
                    output.extension().and_then(|value| value.to_str()),
                    Some(extension),
                    "{case}"
                );
            }
            assert_eq!(packets(&converted), packets(&expected), "{case}");
            // The app fetched every segment of the one playlist once, and none of the video's.
            let (taken, left) = if muxed { ("m", None) } else { ("a", Some("v")) };
            assert!(
                native.requests(taken).iter().all(|count| *count == 1),
                "{case}"
            );
            if let Some(left) = left {
                assert!(
                    native.requests(left).iter().all(|count| *count == 0),
                    "{case}"
                );
            }
            // The app converted the first download itself and left the second to yt-dlp. The
            // conversion reports last, as processing and with the bytes downloaded, so a queue's
            // byte quota counts those and not the size of the converted file.
            let last = updates.last().unwrap();
            assert!(last.processing && last.phase.starts_with(phase), "{case}");
            assert_eq!(last.downloaded, native.segment_bytes(taken), "{case}");
            assert!(
                !reference_updates
                    .iter()
                    .any(|update| update.phase.starts_with(phase)),
                "{case}"
            );
        }
    }
}

/// An audio playlist that lists every segment at the target duration, the shorter last one too,
/// lists more than its audio lasts. Without a video playlist the audio is not held to that
/// length, so the download passes its verification in the app and through yt-dlp alike.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn an_audio_download_passes_when_its_lone_playlist_lists_every_segment_at_the_target_duration() {
    let tools = tools::verified_toolchain(&shared_profile(), &TransferControl::default())
        .expect("the installed media tools");
    for playlist_tag in [
        None,
        Some("#EXT-X-DATERANGE:ID=\"intro\",START-DATE=\"2026-01-01T00:00:00Z\""),
    ] {
        // 59 segments of 10 s and one of 3 s, each listed as 10 s.
        let fixture = Fixture::new(Source {
            video_seconds: 2,
            audio_seconds: 593,
            listed_seconds: Some(10),
            playlist_tag,
            ..Source::default()
        });
        let listed = fs::read_to_string(fixture.server.site.join("audio.m3u8")).unwrap();
        assert_eq!(listed.matches("#EXTINF:10,").count(), 60, "{listed}");
        let (output, updates) = fixture.download_audio("mp3");
        // The app converts the audio of the plain playlist and leaves the tagged one to yt-dlp.
        let converted_in_app = updates
            .iter()
            .any(|update| update.phase.starts_with("Ses MP3 biçimine dönüştürülüyor"));
        assert_eq!(converted_in_app, playlist_tag.is_none());
        let probe = std::process::Command::new(&tools.ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(&output)
            .output()
            .unwrap();
        let seconds: f64 = String::from_utf8_lossy(&probe.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!((seconds - 593.0).abs() < 0.5, "{seconds}");
    }
}

/// A pause while FFmpeg converts the downloaded audio stops FFmpeg and leaves no output of it,
/// but keeps the joined audio: the resumed download fetches no segment again and converts all of
/// it once more.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_conversion_paused_midway_leaves_no_output_and_starts_over_from_the_joined_audio() {
    // Ten minutes of audio, which the MP3 encoder needs some seconds for; it reports its
    // progress every half second.
    let fixture = Fixture::new(Source {
        video_seconds: 2,
        audio_seconds: 600,
        ..Source::default()
    });
    let request = AddRequest {
        url: fixture.master.clone(),
        kind: DownloadKind::Audio,
        audio_format: Some("mp3".into()),
        connections: Some(4),
        ..AddRequest::default()
    };
    let output = fixture.root.join("song");
    // The files of that name in the download's work folder.
    let in_work = |name: &str| {
        fs::read_dir(fixture.root.join(".ssdownload-work"))
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path().join(name))
            .filter(|path| path.exists())
            .collect::<Vec<_>>()
    };
    let converting = "Ses MP3 biçimine dönüştürülüyor";
    let control = TransferControl::default();
    let mut staged_at_pause = None;
    let mut last_report = String::new();
    let paused = download(
        &fixture.paths,
        &request,
        &output,
        &control,
        &NetworkGovernor::new(16),
        &mut |update| {
            if !update.phase.starts_with(converting) {
                return;
            }
            // Pause once FFmpeg has written part of the output.
            if staged_at_pause.is_none() && !update.phase.ends_with(": %0") {
                staged_at_pause = Some(in_work("media.native.temp.mp3").len());
                control.pause();
            }
            last_report = update.phase;
        },
        "hls-audio-pause",
    )
    .expect_err("the conversion was paused");
    assert!(control.is_paused(), "{paused:#}");
    assert_eq!(staged_at_pause, Some(1), "{paused:#}");
    assert!(!last_report.ends_with(": %100"), "{last_report}");
    // FFmpeg holds its output open while it runs, so the output is gone only once it has ended.
    assert!(in_work("media.native.temp.mp3").is_empty());
    assert!(in_work("media.mp3").is_empty());
    let joined = in_work("media.native-audio.part");
    assert_eq!(joined.len(), 1);
    assert_eq!(
        fs::metadata(&joined[0]).unwrap().len(),
        fixture.segment_bytes("a")
    );

    let mut resumed = Vec::new();
    let result = download(
        &fixture.paths,
        &request,
        &output,
        &TransferControl::default(),
        &NetworkGovernor::new(16),
        &mut |update| resumed.push(update.phase),
        "hls-audio-pause",
    )
    .unwrap_or_else(|error| panic!("the resumed download: {error:#}"));
    assert!(fixture.requests("a").iter().all(|count| *count == 1));
    let conversion = resumed
        .iter()
        .filter(|phase| phase.starts_with(converting))
        .collect::<Vec<_>>();
    assert!(conversion[0].ends_with(": %0"), "{conversion:?}");
    assert!(
        conversion.last().unwrap().ends_with(": %100"),
        "{conversion:?}"
    );
    let tools = tools::verified_toolchain(&fixture.paths, &TransferControl::default()).unwrap();
    let probe = std::process::Command::new(&tools.ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(&result.path)
        .output()
        .unwrap();
    let seconds: f64 = String::from_utf8_lossy(&probe.stdout)
        .trim()
        .parse()
        .unwrap();
    assert!((seconds - 600.0).abs() < 0.5, "{seconds}");
}

/// FFmpeg's progress report reaches the caller while FFmpeg runs, not only at its end.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn ffmpeg_reports_its_output_time_while_it_converts() {
    let tools = tools::verified_toolchain(&shared_profile(), &TransferControl::default())
        .expect("the installed media tools");
    // The input is read at five times its speed: 15 s of audio take about 3 s, and FFmpeg
    // reports every half second.
    let args = [
        "-v",
        "error",
        "-nostdin",
        "-readrate",
        "5",
        "-f",
        "lavfi",
        "-i",
        "sine=duration=15",
        "-acodec",
        "libmp3lame",
        "-progress",
        "pipe:1",
        "-nostats",
        "-f",
        "null",
        "-",
    ]
    .map(String::from);
    let started = Instant::now();
    let mut reports = Vec::new();
    let result = run_ffmpeg_reporting(
        &tools.ffmpeg,
        &args,
        Duration::from_secs(60),
        &TransferControl::default(),
        &mut |written| reports.push((started.elapsed(), written)),
    )
    .unwrap();
    assert!(result.status.success(), "{}", result.stderr);
    assert!(reports.len() >= 3, "{reports:?}");
    assert!(
        reports.windows(2).all(|pair| pair[0].1 <= pair[1].1),
        "{reports:?}"
    );
    let (first, last) = (reports[0], reports[reports.len() - 1]);
    assert!(last.1 >= Duration::from_secs(14), "{reports:?}");
    assert!(last.0 - first.0 >= Duration::from_secs(1), "{reports:?}");
}

/// The work folder of the fixture's one job.
fn work_folder(fixture: &Fixture) -> PathBuf {
    fs::read_dir(fixture.folder.join(".ssdownload-work"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}

/// Pauses `control` once `segments` segments have been requested.
fn pause_after(fixture: &Fixture, control: &TransferControl, segments: usize) {
    let (server, control) = (Arc::clone(&fixture.server), control.clone());
    thread::spawn(move || {
        let requested = || {
            let requests = server.requests.lock().unwrap();
            requests.iter().filter(|name| name.ends_with(".ts")).count()
        };
        while requested() < segments {
            thread::sleep(Duration::from_millis(5));
        }
        control.pause();
    });
}

/// Encrypts the first `count` segments of a muxed fixture with AES-128.
fn encrypt_first_segments(fixture: &Fixture, count: usize) {
    const KEY: &str = "000102030405060708090a0b0c0d0e0f";
    let site = &fixture.server.site;
    let tools = tools::verified_toolchain(&fixture.paths, &TransferControl::default()).unwrap();
    fs::write(site.join("key"), hex::decode(KEY).unwrap()).unwrap();
    for index in 0..count {
        let segment = site.join(format!("m{index}.ts"));
        let encrypted = site.join("encrypted");
        let status = std::process::Command::new(&tools.ffmpeg)
            .args(["-y", "-v", "fatal", "-f", "data", "-i"])
            .arg(&segment)
            .args(["-map", "0", "-c", "copy", "-f", "data"])
            .args(["-encryption_key", KEY, "-encryption_iv", KEY])
            .arg(format!("crypto:{}", encrypted.display()))
            .status()
            .unwrap();
        assert!(status.success());
        let bytes = |file: &Path| fs::metadata(file).unwrap().len();
        assert_eq!(bytes(&encrypted), bytes(&segment) / 16 * 16 + 16);
        fs::rename(&encrypted, &segment).unwrap();
    }
    let playlist = site.join("muxed.m3u8");
    let listed = fs::read_to_string(&playlist).unwrap();
    let mut keyed = String::new();
    let mut segments = 0;
    for line in listed.lines() {
        if line.starts_with("#EXTINF:") {
            if segments == 0 {
                keyed.push_str(&format!(
                    "#EXT-X-KEY:METHOD=AES-128,URI=\"key\",IV=0x{KEY}\n"
                ));
            } else if segments == count {
                keyed.push_str("#EXT-X-KEY:METHOD=NONE\n");
            }
            segments += 1;
        }
        keyed.push_str(&format!("{line}\n"));
    }
    fs::write(&playlist, keyed).unwrap();
}

/// yt-dlp downloads a playlist that holds video and audio, four segments at a time. A stop in the
/// middle can leave its count of segments ahead of the file it writes; every picture has to be in
/// the finished file all the same, also where the first segments are encrypted.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_muxed_playlist_paused_in_the_middle_has_every_picture_after_it_resumes() {
    for (paused_after, encrypted) in [(8, 0), (14, 0), (22, 0), (10, 15), (22, 15)] {
        let fixture = Fixture::new(Source {
            video_seconds: 60,
            muxed: true,
            segment_delay: Duration::from_millis(250),
            ..Source::default()
        });
        if encrypted > 0 {
            encrypt_first_segments(&fixture, encrypted);
        }
        let control = TransferControl::default();
        pause_after(&fixture, &control, paused_after);
        let paused = fixture.download(&control, 4).unwrap_err();
        assert!(format!("{paused:#}").contains("SSD-TRF-009"), "{paused:#}");
        // The race between the tool's threads leaves such an index once in some fifteen stops.
        let state = work_folder(&fixture).join("media.mp4.ytdl");
        let index = fs::read(&state)
            .ok()
            .and_then(|state| serde_json::from_slice::<Value>(&state).ok())
            .and_then(|state| state["downloader"]["current_fragment"]["index"].as_u64())
            .unwrap_or(paused_after as u64);
        let ahead = serde_json::json!({"downloader": {"current_fragment": {"index": index + 2}}});
        fs::write(&state, ahead.to_string()).unwrap();

        let output = fixture
            .download(&TransferControl::default(), 4)
            .unwrap_or_else(|error| panic!("paused after {paused_after}: {error:#}"));

        assert_eq!(fixture.video_packets(&output), 60 * 25, "{paused_after}");
        let requests = fixture.requests("m");
        assert!(
            requests.iter().filter(|count| **count == 1).count() >= paused_after / 2,
            "the segments of the first run were thrown away: {requests:?}"
        );
    }
}

/// The limit holds for the four segments that yt-dlp fetches at once together, and a new limit
/// takes effect without a second run, which would fetch segments again.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_speed_limit_holds_for_all_segments_together_and_changes_without_a_new_run() {
    let fixture = Fixture::new(Source {
        video_seconds: 60,
        muxed: true,
        ..Source::default()
    });
    let bytes = fixture.segment_bytes("m");
    let control = TransferControl::default();
    control.set_speed_limit(bytes / 20);
    let changing = control.clone();
    let server = Arc::clone(&fixture.server);
    thread::spawn(move || {
        let requested = || {
            let requests = server.requests.lock().unwrap();
            requests.iter().filter(|name| name.ends_with(".ts")).count()
        };
        while requested() < 10 {
            thread::sleep(Duration::from_millis(20));
        }
        changing.set_speed_limit(bytes / 15);
    });

    let started = Instant::now();
    fixture.download(&control, 4).expect("the download");

    // At four times the limit the segments take five seconds, and starting the tools a few more.
    assert!(
        started.elapsed() >= Duration::from_secs(13),
        "{bytes} bytes in {:?}",
        started.elapsed()
    );
    let requests = fixture.requests("m");
    assert!(requests.iter().all(|count| *count == 1), "{requests:?}");
}

/// Turns the fixture's address into a live playlist that lists the last eight segments and moves
/// on by one every second. Once `gone_after` segments have been requested it is gone for four
/// seconds, longer than FFmpeg waits before it reads the playlist again, and after the last segment
/// it says that the stream has ended.
fn broadcast(fixture: &Fixture, segments: usize, gone_after: Arc<AtomicUsize>) {
    let site = fixture.server.site.clone();
    let publish = move |last: usize| {
        let first = last.saturating_sub(7);
        let mut playlist = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{first}\n"
        );
        for index in first..=last {
            playlist.push_str(&format!("#EXTINF:2.0,\nm{index}.ts\n"));
        }
        if last + 1 == segments {
            playlist.push_str("#EXT-X-ENDLIST\n");
        }
        // A reader may hold the old one for a moment.
        while fs::write(site.join("next"), &playlist).is_err()
            || fs::rename(site.join("next"), site.join("master.m3u8")).is_err()
        {
            thread::sleep(Duration::from_millis(10));
        }
    };
    publish(3);
    let server = Arc::clone(&fixture.server);
    thread::spawn(move || {
        for last in 4..segments {
            thread::sleep(Duration::from_secs(1));
            if server.served_segments() >= gone_after.load(Ordering::Relaxed) {
                gone_after.store(usize::MAX, Ordering::Relaxed);
                fs::remove_file(server.site.join("master.m3u8")).unwrap();
                thread::sleep(Duration::from_secs(4));
            }
            publish(last);
        }
    });
}

/// How many different segments of a muxed fixture have been requested.
fn requested_segments(fixture: &Fixture) -> usize {
    let requests = fixture.requests("m");
    requests.iter().filter(|count| **count > 0).count()
}

fn record(
    fixture: &Fixture,
    kind: DownloadKind,
    control: &TransferControl,
) -> Result<TransferResult> {
    let request = AddRequest {
        url: fixture.master.clone(),
        audio_format: (kind == DownloadKind::Audio).then(|| "mp3".into()),
        container: (kind == DownloadKind::Video).then(|| "mp4".into()),
        kind,
        ..AddRequest::default()
    };
    download(
        &fixture.paths,
        &request,
        &fixture.folder.join("channel"),
        control,
        &NetworkGovernor::new(16),
        &mut |_| {},
        "live-end-to-end",
    )
}

/// The recording holds what came before a pause and before a moment in which the source was gone,
/// and it ends with the stream.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_live_recording_holds_every_run_after_a_pause_and_a_break_of_its_source() {
    let fixture = Fixture::new(Source {
        video_seconds: 110,
        muxed: true,
        deep_folder: true,
        ..Source::default()
    });
    let gone_after = Arc::new(AtomicUsize::new(usize::MAX));
    broadcast(&fixture, 55, Arc::clone(&gone_after));
    let control = TransferControl::default();
    pause_after(&fixture, &control, 12);
    let paused = record(&fixture, DownloadKind::Video, &control).unwrap_err();
    assert!(format!("{paused:#}").contains("SSD-TRF-009"), "{paused:#}");

    gone_after.store(fixture.server.served_segments() + 5, Ordering::Relaxed);
    let result = record(&fixture, DownloadKind::Video, &TransferControl::default()).unwrap();

    let warning = result.warning.expect("a warning that names the gaps");
    assert_eq!(
        warning.matches(":").count() - 1,
        2 * 2,
        "two gaps: {warning}"
    );
    // Each forced end costs the last second, and what the recorder had not yet written.
    let segments = requested_segments(&fixture) as f64;
    let seconds = fixture.stream_seconds(&result.path, "video");
    assert!(
        seconds >= segments * 2.0 - 8.0 && seconds <= 120.0,
        "{seconds} s of {segments} requested segments"
    );
    assert!(segments >= 24.0, "{segments} requested segments");
    let sound = fixture.stream_seconds(&result.path, "audio");
    let apart = (sound - seconds).abs();
    assert!(
        apart <= 0.5,
        "{sound} s of sound for {seconds} s of picture"
    );
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_live_audio_recording_that_is_finished_early_is_converted_and_kept() {
    let fixture = Fixture::new(Source {
        video_seconds: 80,
        muxed: true,
        ..Source::default()
    });
    broadcast(&fixture, 40, Arc::new(AtomicUsize::new(usize::MAX)));
    let control = TransferControl::default();
    let (server, finishing) = (Arc::clone(&fixture.server), control.clone());
    thread::spawn(move || {
        let requested = || {
            let requests = server.requests.lock().unwrap();
            requests.iter().filter(|name| name.ends_with(".ts")).count()
        };
        while requested() < 10 {
            thread::sleep(Duration::from_millis(20));
        }
        finishing.finish_recording();
    });

    let result = record(&fixture, DownloadKind::Audio, &control).unwrap();

    assert_eq!(result.path.extension().unwrap(), "mp3");
    assert_eq!(result.warning, None);
    let tools = tools::verified_toolchain(&fixture.paths, &TransferControl::default()).unwrap();
    let probe = std::process::Command::new(&tools.ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name:format=duration",
        ])
        .args(["-of", "csv=p=0"])
        .arg(&result.path)
        .output()
        .unwrap();
    let probe = String::from_utf8_lossy(&probe.stdout).into_owned();
    let (codec, seconds) = probe.trim().split_once('\n').unwrap();
    assert_eq!(codec.trim(), "mp3");
    assert!(seconds.trim().parse::<f64>().unwrap() >= 12.0, "{probe}");
}

/// The segments `range` of a muxed fixture as FFmpeg records them.
fn recorded_segments(fixture: &Fixture, range: std::ops::Range<usize>) -> Vec<u8> {
    range
        .flat_map(|index| fs::read(fixture.server.site.join(format!("m{index}.ts"))).unwrap())
        .collect()
}

/// Neither an error of the disk nor another program that holds a file ends FFmpeg with an error:
/// it writes what it could read. The recording stays as it is until all of it can be read.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_recording_is_joined_only_from_all_that_was_recorded() {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::LockFile;
    let fixture = Fixture::new(Source {
        video_seconds: 60,
        muxed: true,
        ..Source::default()
    });
    let request = AddRequest {
        url: fixture.master.clone(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        ..AddRequest::default()
    };
    let output = fixture.folder.join("channel");
    let plan = OutputPlan::new(&output, &request, None).unwrap();
    let recorded = recorded_segments(&fixture, 0..30);
    let part = |number: usize| {
        plan.workspace
            .join(format!("recording-{number:03}-now-media.mp4.part"))
    };
    fs::write(part(1), &recorded).unwrap();
    fs::write(part(2), &recorded).unwrap();
    let tools = tools::verified_toolchain(&fixture.paths, &TransferControl::default()).unwrap();
    let join = || -> Result<f64> {
        let job = MediaJob {
            request: &request,
            output: &output,
            toolchain: &tools,
            control: &TransferControl::default(),
            network: &NetworkGovernor::new(2),
            id: "join",
        };
        let run = LiveRun::new(&MediaInfo::default(), false, &Value::Null, false);
        let (mut files, mut last) = (HashSet::new(), None);
        join_recording(&job, &plan, &run, &mut files, &mut last)?;
        Ok(fixture.stream_seconds(&last.expect("a joined file"), "video"))
    };

    // Nothing else can read a locked range, as if the disk had lost it.
    let locked = fs::File::open(part(2)).unwrap();
    let from = u32::try_from(recorded.len() * 2 / 5).unwrap();
    let handle = locked.as_raw_handle();
    assert_ne!(unsafe { LockFile(handle, from, 0, 4096, 0) }, 0);
    assert!(join().is_err());
    assert_eq!(fs::metadata(part(2)).unwrap().len(), recorded.len() as u64);
    drop(locked);
    assert!(join().unwrap() >= 116.0);

    let copy = plan.workspace.join("recording-002-now-media.cut.mkv");
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(copy)
        .unwrap();
    assert!(join().is_err());
    drop(held);
    assert!(join().unwrap() >= 116.0);
}

/// What FFmpeg makes of `input` with `args`.
fn converted(fixture: &Fixture, input: &[u8], args: &[&str]) -> Vec<u8> {
    let [from, to] = ["convert.in", "convert.out"].map(|name| fixture.folder.join(name));
    fs::write(&from, input).unwrap();
    let tools = tools::verified_toolchain(&fixture.paths, &TransferControl::default()).unwrap();
    let result = std::process::Command::new(&tools.ffmpeg)
        .args(["-y", "-v", "error", "-i"])
        .arg(&from)
        .args(args)
        .arg(&to)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{said}");
    fs::read(to).unwrap()
}

/// Lets a job whose stream has ended publish the recorded `files`.
fn publish_recorded(fixture: &Fixture, files: &[(&str, &[u8])]) -> TransferResult {
    publish_recorded_in(fixture, Some("mp4"), files)
}

fn publish_recorded_in(
    fixture: &Fixture,
    container: Option<&str>,
    files: &[(&str, &[u8])],
) -> TransferResult {
    let request = AddRequest {
        url: fixture.master.clone(),
        kind: DownloadKind::Video,
        container: container.map(str::to_owned),
        expected_audio: Some(true),
        ..AddRequest::default()
    };
    let output = fixture.folder.join("channel");
    let plan = OutputPlan::new(&output, &request, None).unwrap();
    LiveRun::new(&MediaInfo::default(), false, &Value::Null, false)
        .start(&plan.workspace, false)
        .unwrap();
    for (name, content) in files {
        fs::write(plan.workspace.join(name), content).unwrap();
    }
    download(
        &fixture.paths,
        &request,
        &output,
        &TransferControl::default(),
        &NetworkGovernor::new(2),
        &mut |_| {},
        "recorded",
    )
    .unwrap_or_else(|error| panic!("{error:#}"))
}

fn muxed_fixture() -> Fixture {
    Fixture::new(Source {
        video_seconds: 60,
        muxed: true,
        ..Source::default()
    })
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_run_that_ended_in_its_first_moments_does_not_hold_up_the_recording() {
    let fixture = muxed_fixture();
    let sound = [
        &["-map", "0:a", "-c", "copy", "-bsf:a", "aac_adtstoasc"][..],
        &["-movflags", "+empty_moov+frag_keyframe", "-f", "mp4"],
    ]
    .concat();
    let mut header = converted(&fixture, &recorded_segments(&fixture, 0..1), &sound);
    let content = header.windows(4).position(|name| name == b"moof").unwrap();
    header.truncate(content - 4);
    let start = &recorded_segments(&fixture, 10..11)[..32 << 10];

    let result = publish_recorded(
        &fixture,
        &[
            (
                "recording-001-now-media.mp4.part",
                &recorded_segments(&fixture, 0..10),
            ),
            ("recording-002-now-media.mp4.part", &header),
            ("recording-003-now-media.mp4.part", start),
            (
                "recording-004-now-media.mp4.part",
                &recorded_segments(&fixture, 12..20),
            ),
        ],
    );

    assert_eq!(result.path.extension().unwrap(), "mp4");
    let seconds = fixture.stream_seconds(&result.path, "video");
    assert!(seconds >= 33.0, "{seconds}");
}

#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn runs_that_do_not_fit_into_one_file_are_published_as_parts() {
    let fixture = muxed_fixture();
    let sound = converted(
        &fixture,
        &recorded_segments(&fixture, 10..15),
        &["-map", "0:a", "-c", "copy", "-f", "mpegts"],
    );
    let damaged = vec![0x55; 3 << 19];

    let result = publish_recorded(
        &fixture,
        &[
            (
                "recording-001-now-media.mp4.part",
                &recorded_segments(&fixture, 0..5),
            ),
            (
                "recording-002-now-media.mp4.part",
                &recorded_segments(&fixture, 5..10),
            ),
            ("recording-003-now-media.mp4.part", &sound),
            (
                "recording-004-now-media.mp4.part",
                &recorded_segments(&fixture, 15..20),
            ),
            ("recording-005-now-media.mp4.part", &damaged),
        ],
    );

    let names = file_names(&result.path).unwrap();
    let expected = [1, 2, 3, 4].map(|number| format!("channel - part {number}.mp4"));
    assert_eq!(names, expected);
    let seconds =
        |index: usize, kind| fixture.stream_seconds(&result.path.join(&names[index]), kind);
    assert!(seconds(0, "video") >= 18.0);
    assert!(seconds(1, "audio") >= 8.0);
    assert!(seconds(2, "video") >= 8.0);
    assert_eq!(fs::read(result.path.join(&names[3])).unwrap(), damaged);
    let warning = result.warning.unwrap();
    assert!(warning.contains(&names[3]), "{warning}");
}

/// The recorder lost the sound: the check misses it, and nothing brings it back.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_recording_that_does_not_pass_the_check_is_published_with_a_warning() {
    let fixture = muxed_fixture();
    let silent = converted(
        &fixture,
        &recorded_segments(&fixture, 0..10),
        &["-map", "0:v", "-c", "copy", "-f", "mpegts"],
    );

    let result = publish_recorded(&fixture, &[("recording-001-now-media.mp4.part", &silent)]);

    assert!(fixture.stream_seconds(&result.path, "video") >= 18.0);
    let warning = result.warning.unwrap();
    assert!(warning.contains("denetimi geçemedi"), "{warning}");
}

/// Picture and sound were recorded apart, and the sound stopped early, in the middle of a frame.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_recording_is_as_long_as_its_longest_stream() {
    let fixture = muxed_fixture();
    // The header of a fragmented file needs what only a finished one knows of the sound.
    let whole = ["-c", "copy", "-bsf:a", "aac_adtstoasc", "-f", "mp4"];
    let whole = converted(&fixture, &recorded_segments(&fixture, 0..20), &whole);
    let fragmented = |stream| {
        let args = [
            &["-map", stream, "-c", "copy", "-frag_duration", "1000000"][..],
            &["-movflags", "+empty_moov+frag_keyframe", "-f", "mp4"],
        ];
        converted(&fixture, &whole, &args.concat())
    };
    let (picture, sound) = (fragmented("0:v"), fragmented("0:a"));

    let result = publish_recorded(
        &fixture,
        &[
            ("recording-001-now-media.f1.mp4.part", &picture),
            (
                "recording-001-now-media.f2.m4a.part",
                &sound[..sound.len() * 2 / 5 + 7],
            ),
            ("recording-002-now-media.f1.mp4.part", &picture),
            ("recording-002-now-media.f2.m4a.part", &sound),
        ],
    );

    let video = fixture.stream_seconds(&result.path, "video");
    let audio = fixture.stream_seconds(&result.path, "audio");
    assert!(video >= 76.0 && audio >= 76.0, "{video} s and {audio} s");
}

/// The first run is filled up to a constant rate, and larger than the longer one after it.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn the_longest_run_from_the_beginning_is_published_and_not_the_largest() {
    let fixture = muxed_fixture();
    let filled = ["-c", "copy", "-muxrate", "8M", "-f", "mpegts"];
    let short = converted(&fixture, &recorded_segments(&fixture, 0..5), &filled);
    let long = recorded_segments(&fixture, 0..15);
    assert!(short.len() > long.len() * 2);

    let result = publish_recorded(
        &fixture,
        &[
            ("recording-001-start-media.mp4.part", &short),
            ("recording-002-start-media.mp4.part", &long),
        ],
    );

    let seconds = fixture.stream_seconds(&result.path, "video");
    assert!((28.0..31.0).contains(&seconds), "{seconds} s");
}

/// The sound broke off within its first second.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn the_first_moments_of_a_stream_that_stopped_early_stay_in_the_recording() {
    let fixture = muxed_fixture();
    let whole = ["-c", "copy", "-bsf:a", "aac_adtstoasc", "-f", "mp4"];
    let whole = converted(&fixture, &recorded_segments(&fixture, 0..5), &whole);
    let fragmented = |stream, seconds| {
        let args = [
            &["-map", stream, "-t", seconds, "-c", "copy"][..],
            &["-frag_duration", "100000", "-movflags"],
            &["+empty_moov+frag_keyframe", "-f", "mp4"],
        ];
        converted(&fixture, &whole, &args.concat())
    };

    let result = publish_recorded(
        &fixture,
        &[
            (
                "recording-001-now-media.f1.mp4.part",
                &fragmented("0:v", "20"),
            ),
            (
                "recording-001-now-media.f2.m4a.part",
                &fragmented("0:a", "0.8"),
            ),
        ],
    );

    let audio = fixture.stream_seconds(&result.path, "audio");
    assert!((0.2..1.0).contains(&audio), "{audio} s");
}

/// MP4 takes no VP8, and the user has not asked for a container.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn runs_in_a_codec_that_mp4_cannot_hold_become_one_file_all_the_same() {
    let fixture = muxed_fixture();
    let args = [
        "-an",
        "-c:v",
        "libvpx",
        "-deadline",
        "realtime",
        "-f",
        "webm",
    ];
    let run = converted(&fixture, &recorded_segments(&fixture, 0..2), &args);

    let result = publish_recorded_in(
        &fixture,
        None,
        &[
            ("recording-001-now-media.webm.part", &run),
            ("recording-002-now-media.webm.part", &run),
        ],
    );

    assert_eq!(result.path.extension().unwrap(), "mkv");
    let tools = tools::verified_toolchain(&fixture.paths, &TransferControl::default()).unwrap();
    let probe = std::process::Command::new(&tools.ffprobe)
        .args(["-v", "error", "-show_entries", "format=duration"])
        .args(["-of", "csv=p=0"])
        .arg(&result.path)
        .output()
        .unwrap();
    let seconds: f64 = String::from_utf8_lossy(&probe.stdout)
        .trim()
        .parse()
        .unwrap();
    // A run has 4 s and is published without its last second, which may be unfinished.
    assert!((5.5..6.5).contains(&seconds), "{seconds} s");
}

/// What a source delivers as media can be a text that names a file elsewhere, on a share of any
/// computer. Here it names the file beside it.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn the_media_tools_open_no_file_that_a_download_only_names() {
    let fixture = muxed_fixture();
    let control = TransferControl::default();
    let tools = tools::verified_toolchain(&fixture.paths, &control).unwrap();
    let run = |tool: &Path, args: &[&str]| {
        let args = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        run_capture(tool, &args, b"", Duration::from_secs(60), &control).unwrap()
    };
    let named = fixture.folder.join("named.ts");
    fs::write(&named, recorded_segments(&fixture, 0..1)).unwrap();
    let manifest = r#"<?xml version="1.0"?>
        <MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S"
            profiles="urn:mpeg:dash:profile:isoff-main:2011"><Period><AdaptationSet
            mimeType="video/mp4"><Representation id="1" bandwidth="1000"><BaseURL>named.ts</BaseURL>
            <SegmentList duration="4"><SegmentURL media="named.ts"/></SegmentList>
        </Representation></AdaptationSet></Period></MPD>"#;
    for (text, name) in [
        (manifest, "media.mp4.part"),
        ("ffconcat version 1.0\nfile named.ts\n", "media.ts.part"),
    ] {
        let file = fixture.folder.join(name);
        fs::write(&file, text).unwrap();
        let file = file.to_str().unwrap();
        let copy = fixture.folder.join("copy.mkv");
        let probed = run(&tools.ffprobe, &["-v", "error", "-show_streams", file]);
        assert!(
            probed.stdout.is_empty() && !probed.status.success(),
            "{name}"
        );
        let args = [
            "-y",
            "-v",
            "error",
            "-i",
            file,
            "-c",
            "copy",
            copy.to_str().unwrap(),
        ];
        assert!(!run(&tools.ffmpeg, &args).status.success(), "{name}");
    }

    // Every format on the list has the name the tools give it.
    let known = run(&tools.ffmpeg, &["-hide_banner", "-demuxers"]).stdout;
    let known = String::from_utf8(known).unwrap();
    let known = known.split_whitespace().flat_map(|name| name.split(','));
    let known = known.collect::<HashSet<_>>();
    let unknown = MEDIA_FORMATS
        .split(',')
        .filter(|name| !known.contains(name));
    assert_eq!(unknown.collect::<Vec<_>>(), [""; 0]);
}

/// yt-dlp starts FFmpeg and ffprobe on what it has downloaded, and neither opens a file that the
/// download only names. A manifest of the app names the files of the source.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn the_tool_opens_no_file_that_a_download_only_names() {
    let fixture = muxed_fixture();
    let control = TransferControl::default();
    let tools = tools::verified_toolchain(&fixture.paths, &control).unwrap();
    let named = fixture.folder.join("named.ts");
    fs::write(&named, recorded_segments(&fixture, 0..1)).unwrap();
    let text = format!(
        r#"<?xml version="1.0"?>
        <MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S"
            profiles="urn:mpeg:dash:profile:isoff-main:2011"><Period><AdaptationSet
            mimeType="video/mp2t"><Representation id="1" bandwidth="1000"><BaseURL>{}</BaseURL>
        </Representation></AdaptationSet></Period></MPD>"#,
        named.to_str().unwrap().replace('\\', "/")
    );
    let site = &fixture.server.site;
    fs::write(site.join("text.mp4"), &text).unwrap();
    fs::write(site.join("text.vtt"), &text).unwrap();
    fs::write(site.join("film.mp4"), recorded_segments(&fixture, 0..2)).unwrap();
    let address = |name: &str| {
        let master = Url::parse(&fixture.master).unwrap();
        master.join(name).unwrap().to_string()
    };
    let manifests = fixture.folder.join(format!("{PINNED_LEASE_PREFIX}1"));
    fs::create_dir(&manifests).unwrap();
    let manifest = manifests.join("manifest-0.m3u8");
    let segment = address("m0.ts");
    let playlist =
        format!("#EXTM3U\n#EXT-X-TARGETDURATION:9\n#EXTINF:4,\n{segment}\n#EXT-X-ENDLIST\n");
    fs::write(&manifest, playlist).unwrap();
    let manifest = Url::from_file_path(&manifest).unwrap().to_string();

    let lease = PluginLease::create_in(&fixture.folder).unwrap();
    let plugins = Some(lease.folder().unwrap());
    let download = |plugins: Option<&Path>, url: &str, protocol: &str, options: &[&str]| {
        let output = fixture.folder.join("out");
        let _ = fs::remove_dir_all(&output);
        let info = fixture.folder.join("info.json");
        let document = serde_json::json!({
            "id": "film", "title": "Film", "extractor": "generic", "extractor_key": "Generic",
            "formats": [{"format_id": "1", "url": url, "ext": "mp4", "protocol": protocol,
                "vcodec": "h264", "acodec": "aac"}],
            "subtitles": {"en": [{"url": address("text.vtt"), "ext": "vtt"}]}
        });
        fs::write(&info, document.to_string()).unwrap();
        let mut args = common_args(&tools.deno, &tools.ffmpeg, plugins, false);
        args.extend(tool_format_options(Some(&manifests)));
        args.extend(load_info_args(&info, protocol == "m3u8"));
        args.extend(options.iter().map(|option| option.to_string()));
        let template = output.join("out.%(ext)s").to_string_lossy().into_owned();
        args.extend(["--output".into(), template]);
        let limit = Duration::from_secs(60);
        let run = run_capture(&tools.yt_dlp, &args, b"", limit, &control).unwrap();
        let files = file_names(&output).unwrap_or_default();
        (run.status.success(), files)
    };

    let audio = ["--extract-audio", "--audio-format", "mp3"];
    let film = address("film.mp4");
    let files = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    assert_eq!(
        download(plugins, &film, "http", &audio),
        (true, files(&["out.mp3"]))
    );
    assert_eq!(
        download(plugins, &manifest, "m3u8", &[]),
        (true, files(&["out.mp4"]))
    );
    // A file of this computer that is no manifest of the app, as FFmpeg would open it.
    let other = Url::from_file_path(&named).unwrap();
    for address in [other.to_string(), format!("concat:{other}")] {
        assert_eq!(
            download(plugins, &address, "m3u8", &[]),
            (false, files(&[])),
            "{address}"
        );
    }
    assert_eq!(
        download(plugins, &address("text.mp4"), "http", &audio),
        (false, files(&["out.mp4"]))
    );
    let (embedded, _) = download(plugins, &film, "http", &["--write-subs", "--embed-subs"]);
    assert!(!embedded);
    // Without the plugin that holds them to the list, nothing is downloaded.
    assert_eq!(download(None, &film, "http", &audio), (false, files(&[])));
}

/// Version 1.12.1 was stopped in a recording, and the stream has ended since then.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_recording_an_earlier_version_left_is_published() {
    let fixture = Fixture::new(Source {
        video_seconds: 40,
        muxed: true,
        ..Source::default()
    });
    let request = AddRequest {
        url: fixture.master.clone(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        ..AddRequest::default()
    };
    let output = fixture.folder.join("channel");
    let plan = OutputPlan::new(&output, &request, None).unwrap();
    let recorded = recorded_segments(&fixture, 0..15);
    fs::write(plan.workspace.join("media.mp4.part"), recorded).unwrap();
    let control = TransferControl::default();
    control.mark_live();

    let result = record(&fixture, DownloadKind::Video, &control).unwrap();

    let seconds = fixture.stream_seconds(&result.path, "video");
    assert!((27.0..=30.5).contains(&seconds), "{seconds}");
    let mut missed_end = Reconnects::default();
    missed_end.ended_unseen = true;
    assert_eq!(result.warning, Some(missed_end.warnings().concat()));
}

/// The tool names each entry as the analysis does, and a page with several videos, which is a list
/// itself, does not make it look as if the list had changed: the list is read once for the analysis
/// and once for the download.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_list_that_stays_the_same_is_downloaded_by_the_first_run() {
    let fixture = muxed_fixture();
    let site = fixture.server.site.clone();
    let videos = ["first.m3u8", "second.m3u8"].map(|name| {
        fs::copy(site.join("master.m3u8"), site.join(name)).unwrap();
        format!("<video><source src=\"{name}\" type=\"application/x-mpegURL\"></video>")
    });
    let page = videos.concat();
    let page = format!("<html><head><title>Page</title></head><body>{page}</body></html>");
    fs::write(site.join("page.html"), page).unwrap();
    let items = ["page.html", "master.m3u8"].map(|name| {
        let address = fixture.master.replace("master.m3u8", name);
        format!("<item><title>Item</title><link>{address}</link></item>")
    });
    let feed = format!(
        "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>Feed</title>{}</channel></rss>",
        items.concat()
    );
    fs::write(site.join("feed.rss"), feed).unwrap();
    let request = AddRequest {
        url: fixture.master.replace("master.m3u8", "feed.rss"),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        playlist: true,
        ..AddRequest::default()
    };

    download(
        &fixture.paths,
        &request,
        &fixture.folder.join("feed"),
        &TransferControl::default(),
        &NetworkGovernor::new(16),
        &mut |_| {},
        "list",
    )
    .unwrap_or_else(|error| panic!("{error:#}"));

    let requests = fixture.server.requests.lock().unwrap();
    let read = requests.iter().filter(|name| *name == "feed.rss").count();
    assert_eq!(read, 2);
}

/// The first item is a video and the second one a channel that is off the air when the paused job
/// goes on.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_playlist_is_published_with_the_recording_of_a_channel_that_is_gone() {
    let fixture = Fixture::new(Source {
        video_seconds: 40,
        muxed: true,
        ..Source::default()
    });
    broadcast(&fixture, 20, Arc::new(AtomicUsize::new(usize::MAX)));
    let site = fixture.server.site.clone();
    let clip = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n\
                #EXTINF:2.0,\nm0.ts\n#EXTINF:2.0,\nm1.ts\n#EXTINF:2.0,\nm2.ts\n#EXT-X-ENDLIST\n";
    fs::write(site.join("clip.m3u8"), clip).unwrap();
    let items = ["clip.m3u8", "master.m3u8"].map(|name| {
        let address = fixture.master.replace("master.m3u8", name);
        format!("<item><title>Item</title><link>{address}</link></item>")
    });
    let feed = format!(
        "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>Feed</title>{}</channel></rss>",
        items.concat()
    );
    fs::write(site.join("feed.rss"), feed).unwrap();
    let request = AddRequest {
        url: fixture.master.replace("master.m3u8", "feed.rss"),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        playlist: true,
        ..AddRequest::default()
    };
    let start = |control: &TransferControl| {
        download(
            &fixture.paths,
            &request,
            &fixture.folder.join("feed"),
            control,
            &NetworkGovernor::new(16),
            &mut |_| {},
            "live-playlist",
        )
    };
    let control = TransferControl::default();
    pause_after(&fixture, &control, 11);
    let paused = start(&control).unwrap_err();
    assert!(format!("{paused:#}").contains("SSD-TRF-009"), "{paused:#}");
    let channel = site.join("master.m3u8");
    while !fs::read_to_string(&channel).is_ok_and(|list| list.contains("ENDLIST")) {
        thread::sleep(Duration::from_millis(100));
    }
    fs::remove_file(channel).unwrap();

    let result = start(&TransferControl::default()).unwrap_or_else(|error| panic!("{error:#}"));

    let mut files = fs::read_dir(&result.path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    files.sort();
    let names = files
        .iter()
        .map(|file| file.file_name().unwrap().to_string_lossy()[..5].to_owned())
        .collect::<Vec<_>>();
    assert_eq!(names, ["001 -", "002 -"]);
    let seconds = fixture.stream_seconds(&files[1], "video");
    assert!(seconds >= 6.0, "{seconds}");
    assert!(result.warning.is_some(), "the channel did not come back");
}

/// Subtitles that the page offers beside its video.
fn subtitles_beside(fixture: &Fixture) -> Vec<ExternalSubtitle> {
    let cue = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nA line\n";
    fs::write(fixture.server.site.join("lines.vtt"), cue).unwrap();
    vec![ExternalSubtitle {
        url: fixture.master.replace("master.m3u8", "lines.vtt"),
        language: "en".into(),
        label: "English".into(),
        kind: "subtitles".into(),
        ..ExternalSubtitle::default()
    }]
}

/// Once the source is whole again, a retry gets a file with chosen subtitles anew as well.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_download_with_chosen_subtitles_that_failed_the_check_is_downloaded_again() {
    let fixture = Fixture::new(Source {
        video_seconds: 30,
        muxed: true,
        ..Source::default()
    });
    let request = AddRequest {
        url: fixture.master.clone(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        external_subtitles: subtitles_beside(&fixture),
        ..AddRequest::default()
    };
    let output = fixture.folder.join("film.mp4");
    let start = || {
        download(
            &fixture.paths,
            &request,
            &output,
            &TransferControl::default(),
            &NetworkGovernor::new(16),
            &mut |_| {},
            "subtitled",
        )
    };
    // Segments of nothing but stuffing leave the last ten seconds out.
    let mut stuffing = [0xffu8; 188];
    stuffing[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
    let last = (10..15).map(|index| fixture.server.site.join(format!("m{index}.ts")));
    let last = last.map(|path| (fs::read(&path).unwrap(), path));
    let last = last.collect::<Vec<_>>();
    for (_, path) in &last {
        fs::write(path, stuffing.repeat(20)).unwrap();
    }
    assert!(start().is_err());

    for (whole, path) in &last {
        fs::write(path, whole).unwrap();
    }
    let result = start().unwrap_or_else(|error| panic!("{error:#}"));

    assert_eq!(fixture.video_packets(&result.path), 30 * 25);
}

/// The label of the sound is one that MP4 does not know, and the subtitles are still added.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_file_that_lacks_only_a_label_gets_its_chosen_subtitles() {
    let fixture = Fixture::new(Source {
        video_seconds: 10,
        audio_seconds: 10,
        ..Source::default()
    });
    let master = fixture.server.site.join("master.m3u8");
    let listed = fs::read_to_string(&master).unwrap();
    let relabelled = listed.replace("LANGUAGE=\"tr\"", "LANGUAGE=\"qq\"");
    fs::write(&master, relabelled).unwrap();
    let request = AddRequest {
        url: fixture.master.clone(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        audio_language: Some("qq".into()),
        external_subtitles: subtitles_beside(&fixture),
        ..AddRequest::default()
    };

    let result = download(
        &fixture.paths,
        &request,
        &fixture.folder.join("film.mp4"),
        &TransferControl::default(),
        &NetworkGovernor::new(16),
        &mut |_| {},
        "unlabelled-subtitled",
    )
    .unwrap_or_else(|error| panic!("{error:#}"));

    let warning = result.warning.expect("a warning");
    assert!(warning.contains("SSD-MED-016"), "{warning}");
    let tools = tools::verified_toolchain(&fixture.paths, &TransferControl::default()).unwrap();
    let probe = std::process::Command::new(&tools.ffprobe)
        .args(["-v", "error", "-show_entries", "stream=codec_type"])
        .args(["-of", "csv=p=0"])
        .arg(&result.path)
        .output()
        .unwrap();
    let kinds = String::from_utf8_lossy(&probe.stdout).into_owned();
    assert!(kinds.contains("subtitle"), "{kinds}");
}

/// A stop while yt-dlp rewrites the joined segments as MP4 leaves them under the name of the
/// finished file.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn segments_joined_under_the_final_name_are_repaired_without_a_new_download() {
    let fixture = Fixture::new(Source {
        video_seconds: 30,
        muxed: true,
        segment_delay: Duration::from_millis(250),
        ..Source::default()
    });
    let control = TransferControl::default();
    pause_after(&fixture, &control, 4);
    fixture.download(&control, 2).unwrap_err();
    let workspace = work_folder(&fixture);
    for entry in fs::read_dir(&workspace).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("media.") || name == ".fragments" {
            fs::remove_file(path).unwrap();
        }
    }
    let joined = (0..15)
        .flat_map(|index| fs::read(fixture.server.site.join(format!("m{index}.ts"))).unwrap());
    fs::write(workspace.join("media.mp4"), joined.collect::<Vec<_>>()).unwrap();
    fixture.server.requests.lock().unwrap().clear();

    let output = fixture
        .download(&TransferControl::default(), 2)
        .unwrap_or_else(|error| panic!("{error:#}"));

    assert_eq!(fixture.video_packets(&output), 30 * 25);
    assert!(fixture.requests("m").iter().all(|count| *count == 0));
}

/// Once the source is whole again, a retry gets the file that failed the check anew.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_download_that_failed_the_check_is_downloaded_again() {
    let fixture = Fixture::new(Source {
        video_seconds: 30,
        muxed: true,
        ..Source::default()
    });
    let segment = fixture.server.site.join("m7.ts");
    let whole = fs::read(&segment).unwrap();
    // A segment of nothing but stuffing leaves a hole of two seconds.
    let mut stuffing = [0xffu8; 188];
    stuffing[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
    fs::write(&segment, stuffing.repeat(20)).unwrap();
    let rejected = fixture
        .download(&TransferControl::default(), 4)
        .unwrap_err();
    assert!(
        format!("{rejected:#}").contains("SSD-TRF-012"),
        "{rejected:#}"
    );

    fs::write(&segment, whole).unwrap();
    let output = fixture
        .download(&TransferControl::default(), 4)
        .unwrap_or_else(|error| panic!("{error:#}"));

    assert_eq!(fixture.video_packets(&output), 30 * 25);
}

/// MP4 has no label for a language it does not know, and the sound is right all the same.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_file_that_lacks_only_the_label_of_its_sound_is_published_with_a_warning() {
    let fixture = Fixture::new(Source {
        video_seconds: 10,
        audio_seconds: 10,
        ..Source::default()
    });
    let master = fixture.server.site.join("master.m3u8");
    let listed = fs::read_to_string(&master).unwrap();
    fs::write(
        &master,
        listed.replace("LANGUAGE=\"tr\"", "LANGUAGE=\"qq\""),
    )
    .unwrap();
    let request = AddRequest {
        url: fixture.master.clone(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        audio_language: Some("qq".into()),
        ..AddRequest::default()
    };

    let result = download(
        &fixture.paths,
        &request,
        &fixture.folder.join("film.mp4"),
        &TransferControl::default(),
        &NetworkGovernor::new(16),
        &mut |_| {},
        "unlabelled",
    )
    .unwrap_or_else(|error| panic!("{error:#}"));

    assert!(result.path.is_file());
    let warning = result.warning.expect("a warning");
    assert!(warning.contains("SSD-MED-016"), "{warning}");
}

/// The source refuses the second item for good: the others are published, and the warning names
/// the one that is missing.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_playlist_is_published_without_the_item_its_source_refuses() {
    let fixture = Fixture::new(Source {
        video_seconds: 6,
        muxed: true,
        ..Source::default()
    });
    let site = &fixture.server.site;
    let mut items = String::new();
    for index in 1..=3 {
        let address = fixture.master.replace("master", &format!("item{index}"));
        items.push_str(&format!(
            "<item><title>Item {index}</title><link>{address}</link></item>"
        ));
        if index != 2 {
            fs::copy(
                site.join("muxed.m3u8"),
                site.join(format!("item{index}.m3u8")),
            )
            .unwrap();
        }
    }
    let feed = format!(
        "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>Feed</title>{items}</channel></rss>"
    );
    fs::write(site.join("feed.rss"), feed).unwrap();
    let request = AddRequest {
        url: fixture.master.replace("master.m3u8", "feed.rss"),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        playlist: true,
        ..AddRequest::default()
    };

    let result = download(
        &fixture.paths,
        &request,
        &fixture.folder.join("feed"),
        &TransferControl::default(),
        &NetworkGovernor::new(16),
        &mut |_| {},
        "partial-playlist",
    )
    .unwrap_or_else(|error| panic!("{error:#}"));

    let mut names = fs::read_dir(&result.path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["001 - Item 1.mp4", "003 - Item 3.mp4"]);
    let warning = result.warning.expect("a warning that names the item");
    assert!(warning.contains(": 2 ("), "{warning}");
    assert!(warning.contains("404"), "{warning}");
}

/// A title that would be an option, a comment or a second value if it were not taken as text.
const TITLE: &str = "-y A film = #1; \\ ü";
const CHAPTERS: [(f64, &str); 2] = [(0.0, "Intro"), (3.0, "The = rest")];

/// Adds a page that describes the fixture's video as sites do, with an author, a day, a cover and
/// two chapters. Returns its address.
fn page_about(fixture: &Fixture) -> String {
    let tools = tools::verified_toolchain(&fixture.paths, &TransferControl::default()).unwrap();
    let site = &fixture.server.site;
    let drawn = run_ffmpeg(
        &tools,
        site,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=640x360",
            "-frames:v",
            "1",
            "cover.png",
        ],
    );
    assert!(drawn.status.success());
    let address = |name: &str| fixture.master.replace("master.m3u8", name);
    let video = serde_json::json!({
        "@context": "https://schema.org",
        "@type": "VideoObject",
        "name": TITLE,
        "author": {"@type": "Person", "name": "An author"},
        "uploadDate": "2024-05-06T07:08:09Z",
        "thumbnailUrl": address("cover.png"),
        "contentUrl": address("master.m3u8"),
        "hasPart": [
            {"@type": "Clip", "name": CHAPTERS[0].1, "startOffset": 0, "endOffset": 3},
            {"@type": "Clip", "name": CHAPTERS[1].1, "startOffset": 3, "endOffset": 10},
        ],
    });
    let page =
        format!("<html><head><script type=\"application/ld+json\">{video}</script></head></html>");
    fs::write(site.join("watch.html"), page).unwrap();
    address("watch.html")
}

/// What ffprobe reads back of a finished file.
struct Described {
    tags: serde_json::Map<String, Value>,
    /// The start and the title of each.
    chapters: Vec<(f64, String)>,
    /// The width of each picture that is a cover.
    covers: Vec<u64>,
    /// The streams that are none.
    streams: Vec<String>,
}

impl Described {
    fn read(file: &Path) -> Self {
        let tools = tools::verified_toolchain(&shared_profile(), &TransferControl::default())
            .expect("the installed media tools");
        let probe = std::process::Command::new(&tools.ffprobe)
            .args(["-v", "error", "-show_streams", "-show_format"])
            .args(["-show_chapters", "-of", "json"])
            .arg(file)
            .output()
            .unwrap();
        let probe: Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = probe["streams"].as_array().unwrap();
        // An Ogg file keeps its tags with the sound.
        let tags = probe["format"]["tags"]
            .as_object()
            .or_else(|| streams[0]["tags"].as_object());
        let tags = tags.unwrap().iter();
        let chapters = probe["chapters"].as_array().unwrap().iter();
        let (covers, streams): (Vec<_>, Vec<_>) = streams.iter().partition(|s| is_cover(s));
        Self {
            tags: tags
                .map(|(name, text)| (name.to_lowercase(), text.clone()))
                .collect(),
            chapters: chapters
                .map(|chapter| {
                    let title = chapter["tags"]["title"].as_str().unwrap();
                    let start = numeric_seconds(&chapter["start_time"]).unwrap();
                    (start, title.to_owned())
                })
                .collect(),
            covers: covers
                .iter()
                .map(|cover| cover["width"].as_u64().unwrap())
                .collect(),
            streams: streams
                .iter()
                .filter_map(|stream| stream["codec_type"].as_str())
                .filter(|kind| matches!(*kind, "video" | "audio"))
                .map(str::to_owned)
                .collect(),
        }
    }

    /// Fails unless the file holds what `page_about` says of the video.
    fn assert_complete(&self, page: &str, covers: &[u64], label: &str) {
        for (name, text) in [
            ("title", TITLE),
            ("artist", "An author"),
            ("date", "2024-05-06"),
            ("comment", page),
        ] {
            assert_eq!(self.tags[name], text, "{label}: {name}");
        }
        let chapters = CHAPTERS.map(|(start, title)| (start, title.to_owned()));
        assert_eq!(self.chapters, chapters, "{label}");
        assert_eq!(self.covers, covers, "{label}");
    }
}

/// Every container the app writes keeps the tags, the chapters and, but for WebM, the cover, and
/// passes the full check with them. A file that has them already, as after a stop just before it
/// was published, stays the same.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn every_container_holds_the_tags_the_cover_and_the_chapters_of_its_source() {
    let fixture = Fixture::new(Source {
        video_seconds: 2,
        muxed: true,
        ..Source::default()
    });
    let page = page_about(&fixture);
    let tools = tools::verified_toolchain(&fixture.paths, &TransferControl::default()).unwrap();
    let document = serde_json::json!({
        "title": TITLE,
        "uploader": "An author",
        "upload_date": "20240506",
        "webpage_url": page,
        "thumbnail": fixture.master.replace("master.m3u8", "cover.png"),
        "chapters": [
            {"title": CHAPTERS[0].1, "start_time": 0, "end_time": 3},
            // Longer than the file, which must not become longer.
            {"title": CHAPTERS[1].1, "start_time": 3, "end_time": 60},
        ],
    });
    let info = MediaInfo {
        duration: Some(10.0),
        ..MediaInfo::default()
    };
    let picture = "testsrc=size=320x180:rate=25:duration=10";
    let files: [(&str, &[&str]); 8] = [
        ("song.mp3", &["-vn"]),
        ("song.m4a", &["-vn"]),
        ("song.opus", &["-vn"]),
        ("song.ogg", &["-vn", "-c:a", "libvorbis"]),
        ("song.flac", &["-vn"]),
        ("film.mp4", &["-c:v", "libopenh264", "-c:a", "aac"]),
        ("film.mkv", &["-c:v", "libopenh264", "-c:a", "aac"]),
        ("film.webm", &["-c:v", "libvpx", "-c:a", "libopus"]),
    ];
    for (name, codecs) in files {
        let mut args = vec!["-f", "lavfi", "-i", picture];
        args.extend(["-f", "lavfi", "-i", "sine=duration=10"]);
        args.extend(codecs);
        args.push(name);
        let made = run_ffmpeg(&tools, &fixture.folder, &args);
        assert!(made.status.success(), "{name}");
        let file = fixture.folder.join(name);
        let is_video = name.starts_with("film");
        let request = AddRequest {
            kind: if is_video {
                DownloadKind::Video
            } else {
                DownloadKind::Audio
            },
            embed_tags: Some(true),
            full_verification: true,
            ..AddRequest::default()
        };
        let job = MediaJob {
            request: &request,
            output: &file,
            toolchain: &tools,
            control: &TransferControl::default(),
            network: &NetworkGovernor::new(2),
            id: "containers",
        };
        let tags = tags_of(&request, &document);
        for run in 1..=2 {
            let label = format!("{name}, run {run}");
            let checked = check_file(&job, &request, &info, tags.get(""), &file, None);
            let Check::Passed(warnings) = checked.unwrap() else {
                panic!("{label}: rejected");
            };
            assert!(warnings.is_empty(), "{label}: {warnings:?}");
            let described = Described::read(&file);
            let covers: &[u64] = if name == "film.webm" { &[] } else { &[640] };
            described.assert_complete(&page, covers, &label);
            let streams: &[&str] = if is_video {
                &["video", "audio"]
            } else {
                &["audio"]
            };
            assert_eq!(described.streams, streams, "{label}");
        }
    }
}

/// The app's own download, the tool's and a conversion describe the file alike, also after a
/// pause.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_resumed_download_is_described_like_its_page_whichever_way_it_takes() {
    for muxed in [false, true] {
        let fixture = Fixture::new(Source {
            video_seconds: 30,
            audio_seconds: 30,
            muxed,
            segment_delay: Duration::from_millis(250),
            ..Source::default()
        });
        let page = page_about(&fixture);
        for kind in [DownloadKind::Video, DownloadKind::Audio] {
            let label = format!("muxed: {muxed}, {kind:?}");
            let request = AddRequest {
                url: page.clone(),
                kind,
                container: (kind == DownloadKind::Video).then(|| "mp4".into()),
                audio_format: (kind == DownloadKind::Audio).then(|| "mp3".into()),
                connections: Some(2),
                embed_tags: Some(true),
                ..AddRequest::default()
            };
            let run = |control: &TransferControl| {
                download(
                    &fixture.paths,
                    &request,
                    &fixture.folder.join(format!("{kind:?}")),
                    control,
                    &NetworkGovernor::new(16),
                    &mut |_| {},
                    "described",
                )
            };
            fixture.server.requests.lock().unwrap().clear();
            let control = TransferControl::default();
            pause_after(&fixture, &control, 4);
            let paused = run(&control).unwrap_err();
            assert!(format!("{paused:#}").contains("SSD-TRF-009"), "{paused:#}");

            let result = run(&TransferControl::default())
                .unwrap_or_else(|error| panic!("{label}: {error:#}"));

            assert_eq!(result.warning, None, "{label}");
            Described::read(&result.path).assert_complete(&page, &[640], &label);
        }
    }
}

/// Each item has its own title and cover. The cover that is gone costs its item nothing else.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn each_item_of_a_playlist_is_described_by_what_its_source_says_of_it() {
    let fixture = Fixture::new(Source {
        video_seconds: 6,
        muxed: true,
        ..Source::default()
    });
    page_about(&fixture);
    let site = &fixture.server.site;
    let mut items = String::new();
    for (index, cover) in [(1, "cover.png"), (2, "gone.png")] {
        fs::copy(
            site.join("muxed.m3u8"),
            site.join(format!("item{index}.m3u8")),
        )
        .unwrap();
        let address = |name: &str| fixture.master.replace("master.m3u8", name);
        items.push_str(&format!(
            "<item><title>Item {index}</title><link>{}</link><itunes:image href=\"{}\"/></item>",
            address(&format!("item{index}.m3u8")),
            address(cover)
        ));
    }
    let feed = format!(
        "<?xml version=\"1.0\"?><rss version=\"2.0\" \
         xmlns:itunes=\"http://www.itunes.com/dtds/podcast-1.0.dtd\">\
         <channel><title>Feed</title>{items}</channel></rss>"
    );
    fs::write(site.join("feed.rss"), feed).unwrap();
    let request = AddRequest {
        url: fixture.master.replace("master.m3u8", "feed.rss"),
        page_url: Some("https://site.example/feed".into()),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        playlist: true,
        embed_tags: Some(true),
        ..AddRequest::default()
    };

    let result = download(
        &fixture.paths,
        &request,
        &fixture.folder.join("feed"),
        &TransferControl::default(),
        &NetworkGovernor::new(16),
        &mut |_| {},
        "described-playlist",
    )
    .unwrap_or_else(|error| panic!("{error:#}"));

    let uncovered = crate::i18n::ui(
        "Kapak resmi dosyaya eklenemedi",
        "The cover image could not be added to the file",
    );
    assert_eq!(result.warning.as_deref(), Some(uncovered));
    for (index, covers) in [(1, vec![640]), (2, Vec::new())] {
        let name = format!("00{index} - Item {index}.mp4");
        let described = Described::read(&result.path.join(&name));
        assert_eq!(described.tags["title"], format!("Item {index}"));
        assert_eq!(described.tags["comment"], "https://site.example/feed");
        assert_eq!(described.covers, covers, "{name}");
    }
}
