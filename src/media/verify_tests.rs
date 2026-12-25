//! Downloads of intact but unusual sources, and of damaged ones, through the installed media
//! tools against a local server. They run explicitly:
//! `cargo test --lib verify_tests -- --ignored`.

use super::*;
use crate::test_http::{Config, Document, Server, TempDir};
use serde_json::json;

/// A folder of files that a server offers, and the media tools the application installed.
struct Site {
    folder: TempDir,
    paths: AppPaths,
    tools: Arc<tools::VerifiedTools>,
}

impl Site {
    fn new() -> Self {
        let folder = TempDir::new("verify");
        fs::create_dir_all(folder.0.join("site")).unwrap();
        let mut paths = AppPaths::new(folder.0.join("profile")).unwrap();
        paths.tools_dir = PathBuf::from(std::env::var("LOCALAPPDATA").unwrap())
            .join("SSDownload")
            .join("tools");
        let tools = tools::verified_toolchain(&paths, &TransferControl::default())
            .expect("the installed media tools");
        Self {
            folder,
            paths,
            tools,
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.folder.0.join("site").join(name)
    }

    /// Runs FFmpeg among the site's files.
    fn ffmpeg(&self, args: &[&str]) {
        let status = std::process::Command::new(&self.tools.ffmpeg)
            .args(["-v", "error", "-y", "-nostdin"])
            .args(args)
            .current_dir(self.folder.0.join("site"))
            .status()
            .unwrap();
        assert!(status.success(), "{args:?}");
    }

    /// Serves the site's files and downloads `name` as `request` asks, saved as `saved_as`.
    fn download(&self, name: &str, request: AddRequest, saved_as: &str) -> Result<PathBuf> {
        let documents = fs::read_dir(self.folder.0.join("site"))
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let kind = match path.extension().and_then(|extension| extension.to_str()) {
                    Some("m3u8") => "application/vnd.apple.mpegurl",
                    Some("mp3") => "audio/mpeg",
                    _ => "video/mp2t",
                };
                Document {
                    path: format!("/{}", path.file_name().unwrap().to_string_lossy()),
                    status: 200,
                    headers: vec![format!("Content-Type: {kind}")],
                    body: fs::read(&path).unwrap(),
                    unframed: false,
                }
            })
            .collect();
        let server = Server::start(Config {
            documents,
            ..Config::default()
        });
        let request = AddRequest {
            url: server.url(&format!("/{name}")),
            ..request
        };
        let folder = TempDir::new("verify-saved");
        let result = download(
            &self.paths,
            &request,
            &folder.0.join(saved_as),
            &TransferControl::default(),
            &NetworkGovernor::new(16),
            &mut |_| {},
            "verify",
        )?;
        let kept = self.folder.0.join(result.path.file_name().unwrap());
        fs::rename(&result.path, &kept).unwrap();
        Ok(kept)
    }
}

fn film() -> AddRequest {
    AddRequest {
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        expected_audio: Some(true),
        ..AddRequest::default()
    }
}

/// Every segment is an MPEG-TS file of its own, so the continuity counters start again at each
/// join of the separate video and audio playlists. The merge copies such streams, and damage
/// inside a segment is still found.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn separate_streams_of_segments_muxed_one_by_one_are_merged_and_damage_in_one_is_found() {
    let site = Site::new();
    let streams: [(&str, &[&str], &str); 2] = [
        (
            "testsrc=size=320x180:rate=25:duration=8",
            &["-c:v", "libopenh264", "-g", "50"],
            "video",
        ),
        (
            "sine=frequency=440:sample_rate=48000:duration=8",
            &["-c:a", "aac"],
            "audio",
        ),
    ];
    for (input, codec, name) in streams {
        let (list, segments) = (format!("{name}.m3u8"), format!("{name}%d.ts"));
        let mut args = vec!["-f", "lavfi", "-i", input];
        args.extend(codec);
        args.extend(["-f", "segment", "-segment_time", "2"]);
        args.extend(["-segment_format", "mpegts", "-segment_list", &list]);
        args.push(&segments);
        site.ffmpeg(&args);
    }
    fs::write(
        site.file("master.m3u8"),
        "#EXTM3U\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Main\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=320x180,CODECS=\"avc1.42c00d,mp4a.40.2\",AUDIO=\"aud\"\n\
         video.m3u8\n",
    )
    .unwrap();

    site.download("master.m3u8", film(), "film.mp4")
        .unwrap_or_else(|error| panic!("the intact segments: {error:#}"));

    let mut damaged = fs::read(site.file("video1.ts")).unwrap();
    let mut state = 0x9e37_79b9_u32;
    let packets = damaged.len() / 188;
    for packet in damaged.chunks_mut(188).take(packets - 4).skip(20) {
        for byte in &mut packet[60..] {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = state as u8;
        }
    }
    fs::write(site.file("video1.ts"), damaged).unwrap();
    assert!(site.download("master.m3u8", film(), "film.mp4").is_err());
}

/// A song with a cover is saved with it, whether it is kept as it comes or asked for in the format
/// it already has.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_song_with_a_cover_is_saved() {
    let site = Site::new();
    site.ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=duration=10",
        "-c:a",
        "libmp3lame",
        "plain.mp3",
    ]);
    site.ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=300x300",
        "-frames:v",
        "1",
        "-update",
        "1",
        "cover.jpg",
    ]);
    site.ffmpeg(&[
        "-i",
        "plain.mp3",
        "-i",
        "cover.jpg",
        "-map",
        "0:a",
        "-map",
        "1:v",
        "-c",
        "copy",
        "-disposition:v",
        "attached_pic",
        "song.mp3",
    ]);
    for format in ["original", "mp3"] {
        let request = AddRequest {
            kind: DownloadKind::Audio,
            audio_format: Some(format.into()),
            ..AddRequest::default()
        };
        let saved = site
            .download("song.mp3", request, "saved")
            .unwrap_or_else(|error| panic!("{format}: {error:#}"));
        assert_eq!(saved.extension().unwrap(), "mp3", "{format}");
    }
}

/// A playlist of protocol version 2 lists whole seconds: ten segments of 10.4 s as 10 s each.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_playlist_that_lists_whole_seconds_does_not_fail_for_what_they_leave_out() {
    let site = Site::new();
    site.ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=320x180:rate=24:duration=104",
        "-f",
        "lavfi",
        "-i",
        "sine=sample_rate=48000:duration=104",
        "-c:v",
        "libopenh264",
        "-g",
        "250",
        "-c:a",
        "aac",
        "-f",
        "hls",
        "-hls_time",
        "10",
        "-hls_flags",
        "round_durations",
        "-hls_playlist_type",
        "vod",
        "whole.m3u8",
    ]);
    let listed = fs::read_to_string(site.file("whole.m3u8")).unwrap();
    assert_eq!(listed.matches("#EXTINF:10,").count(), 10, "{listed}");

    site.download("whole.m3u8", film(), "film.mp4")
        .unwrap_or_else(|error| panic!("{error:#}"));
}

/// A file joined without one of its segments keeps the time that segment had, so neither its
/// length nor decoding it shows the loss. The times of its packets do.
#[test]
#[ignore = "needs the installed media tools; run explicitly"]
fn a_file_joined_without_one_of_its_segments_is_refused() {
    let site = Site::new();
    site.ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=320x180:rate=25:duration=12",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=12",
        "-c:v",
        "libopenh264",
        "-g",
        "50",
        "-c:a",
        "aac",
        "-f",
        "segment",
        "-segment_time",
        "2",
        "-segment_format",
        "mpegts",
        "-segment_list",
        "whole.m3u8",
        "part%d.ts",
    ]);
    let pinned = PinnedMediaSource {
        inspection: json!({"formats": [
            {"format_id": "0", "url": "pinned", "vcodec": "avc1", "acodec": "mp4a"}
        ]}),
        manifests: vec![PinnedManifest {
            marker: "pinned".into(),
            body: fs::read_to_string(site.file("whole.m3u8")).unwrap(),
        }],
        dash_formats: Vec::new(),
    };
    let joined = |name: &str, parts: &[usize]| {
        let bytes = parts
            .iter()
            .flat_map(|part| fs::read(site.file(&format!("part{part}.ts"))).unwrap())
            .collect::<Vec<_>>();
        fs::write(site.file("joined.ts"), bytes).unwrap();
        site.ffmpeg(&["-i", "joined.ts", "-c", "copy", name]);
        verify_segments_present(
            &site.file(name),
            Some(&pinned),
            &site.tools,
            &TransferControl::default(),
        )
    };

    let remarks = joined("whole.mp4", &[0, 1, 2, 3, 4, 5]).unwrap();
    assert!(remarks.is_empty(), "{remarks:?}");
    let error = joined("short.mp4", &[0, 1, 2, 4, 5]).unwrap_err();
    assert_eq!(
        crate::error_codes::code_of(&error),
        Some(crate::error_codes::TRF_012),
        "{error:#}"
    );
    let text = error.to_string();
    assert!(
        text.contains("0:00:06") && text.contains("0:00:08"),
        "{text}"
    );
}
