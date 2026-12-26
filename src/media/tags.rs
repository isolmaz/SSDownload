//! Title, artist, album, date, page address, cover and chapters in the finished file.
//!
//! All of it is what a site says, so none of it becomes an argument or a path of a tool: the texts
//! and chapters reach FFmpeg as the values of a metadata file, and the cover as a JPEG the app
//! made of the downloaded picture.

use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::collections::BTreeMap;

/// What the source says of each file of a job, by the number the names of its files start with;
/// the empty text stands for the one file of any job that is no playlist.
pub(super) type Tags = BTreeMap<String, SourceTags>;

const MAX_TEXT: usize = 500;
const MAX_ADDRESS: usize = 2048;
/// FLAC and Ogg files number their chapters with three digits.
const MAX_CHAPTERS: usize = 999;
const MAX_COVER_BYTES: usize = 16 * 1024 * 1024;
const MAX_COVER_PIXELS: &str = "50000000";
const COVER_REDIRECTS: usize = 5;
/// The demuxers that may read a downloaded cover: pictures, and the MP4 family for AVIF. A
/// playlist or a script in its place is never followed.
const COVER_DEMUXERS: &str = "jpeg_pipe,png_pipe,webp_pipe,webp_anim,gif,bmp_pipe,mov";
const COVER_FILTER: &str = "scale=w='min(1280,iw)':h='min(1280,ih)':\
                            force_original_aspect_ratio=decrease,format=yuvj420p";

/// What the source says of one file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SourceTags {
    /// The texts by the name FFmpeg has for each tag.
    texts: BTreeMap<String, String>,
    /// The address of the cover.
    cover: Option<String>,
    chapters: Vec<Chapter>,
}

/// A chapter, in seconds from the start of the file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Chapter {
    start: f64,
    end: Option<f64>,
    title: Option<String>,
}

/// What goes into the files of `request`: nothing where it does not ask for it.
pub(super) fn tags_of(request: &AddRequest, inspection: &Value) -> Tags {
    if request.embed_tags != Some(true) {
        return Tags::new();
    }
    let entries = playlist_entries(inspection).filter(|(_, entry)| entry.is_object());
    let read = |entry: &Value| SourceTags::read(request, entry);
    if request.playlist {
        entries
            .map(|(number, entry)| (number, read(entry)))
            .collect()
    } else {
        // A page that comes as a list of one item is that item.
        entries
            .take(1)
            .map(|(_, entry)| (String::new(), read(entry)))
            .collect()
    }
}

impl SourceTags {
    fn read(request: &AddRequest, document: &Value) -> Self {
        let text = |field: &str| clean(document[field].as_str()?, MAX_TEXT);
        let names = |field: &str| {
            let names = document[field].as_array()?.iter().take(50);
            let names = names.filter_map(Value::as_str).collect::<Vec<_>>();
            clean(&names.join(", "), MAX_TEXT)
        };
        let address = string_field(document, "webpage_url")
            .or_else(|| string_field(document, "original_url"))
            .unwrap_or_default();
        // The tool names a bare stream or file after its address and dates it by its server.
        let title = text("title").filter(|title| !named_after(title, &address));
        let named = title.is_some();
        let is_media = !named
            || document["direct"] == true
            || media_manifest_url(&address)
            || direct_media_url(&address);
        let page = if is_media {
            request
                .top_page_url
                .as_deref()
                .or(request.page_url.as_deref())
        } else {
            Some(address.as_str())
        };
        let file_name = || {
            let name = request.filename.as_deref().filter(|_| !request.playlist)?;
            let name = without_media_extension(Path::new(name));
            clean(&name.to_string_lossy(), MAX_TEXT)
        };
        let texts = [
            ("title", text("track").or(title).or_else(file_name)),
            (
                "artist",
                names("artists")
                    .or_else(|| text("artist"))
                    .or_else(|| names("creators"))
                    .or_else(|| text("creator"))
                    .or_else(|| text("uploader"))
                    .or_else(|| text("channel")),
            ),
            ("album", text("album")),
            (
                "date",
                calendar_day(&document["release_date"])
                    .or_else(|| year(&document["release_year"]))
                    .or_else(|| calendar_day(&document["upload_date"]).filter(|_| named)),
            ),
            ("comment", page.and_then(page_address)),
        ];
        Self {
            texts: texts
                .into_iter()
                .filter_map(|(name, text)| Some((name.to_owned(), text?)))
                .collect(),
            cover: string_field(document, "thumbnail"),
            // A recording need not start where the stream did.
            chapters: if live_value(document) {
                Vec::new()
            } else {
                chapters_in(document)
            },
        }
    }
}

/// `value` on one line, without control characters and with at most `limit` characters; `None`
/// where nothing is left.
fn clean(value: &str, limit: usize) -> Option<String> {
    let text = value
        .chars()
        .take(limit)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

/// Whether `title` is only the name at the end of `address`.
fn named_after(title: &str, address: &str) -> bool {
    Url::parse(address)
        .ok()
        .and_then(|address| crate::transfer::url_file_name(&address))
        .is_some_and(|name| {
            let stem = name.rsplit_once('.').map_or(&*name, |(stem, _)| stem);
            clean(stem, MAX_TEXT).as_deref() == Some(title)
        })
}

/// The address of a web page without the user name and password it can hold.
fn page_address(value: &str) -> Option<String> {
    let mut address = Url::parse(value).ok()?;
    let _ = address.set_username("");
    let _ = address.set_password(None);
    let address = String::from(address);
    (validate_web_url(&address).is_ok() && address.len() <= MAX_ADDRESS).then_some(address)
}

/// `20240506` as `2024-05-06`.
fn calendar_day(value: &Value) -> Option<String> {
    let day = value
        .as_str()
        .filter(|day| day.len() == 8 && day.bytes().all(|byte| byte.is_ascii_digit()))?;
    Some(format!("{}-{}-{}", &day[..4], &day[4..6], &day[6..]))
}

fn year(value: &Value) -> Option<String> {
    let year = value.as_u64().filter(|year| (1000..=9999).contains(year))?;
    Some(year.to_string())
}

/// The chapters of an extractor's document, or of a file as ffprobe lists them.
fn chapters_in(document: &Value) -> Vec<Chapter> {
    document["chapters"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_CHAPTERS)
        .filter_map(|chapter| {
            Some(Chapter {
                start: numeric_seconds(&chapter["start_time"]).filter(|start| *start >= 0.0)?,
                end: numeric_seconds(&chapter["end_time"]),
                title: chapter["title"]
                    .as_str()
                    .or_else(|| chapter["tags"]["title"].as_str())
                    .and_then(|title| clean(title, MAX_TEXT)),
            })
        })
        .collect()
}

/// The chapters as a file of `length` seconds can have them: start and end in milliseconds, in
/// order, none reaching into the next or past the end of the file.
fn fitted(mut chapters: Vec<Chapter>, length: f64) -> Vec<(u64, u64, String)> {
    let millis = |seconds: f64| (seconds * 1000.0) as u64;
    chapters.sort_by(|a, b| a.start.total_cmp(&b.start));
    let starts = chapters
        .iter()
        .map(|chapter| millis(chapter.start))
        .collect::<Vec<_>>();
    let last = millis(length);
    chapters
        .into_iter()
        .enumerate()
        .filter_map(|(index, chapter)| {
            let start = starts[index];
            let next = starts.get(index + 1).map_or(last, |next| last.min(*next));
            let end = chapter.end.map_or(next, |end| next.min(millis(end)));
            let title = chapter.title.unwrap_or_else(|| (index + 1).to_string());
            (end > start).then_some((start, end, title))
        })
        .collect()
}

/// The containers the app writes tags into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    Mp3,
    Mp4,
    Mov,
    Matroska,
    Webm,
    Flac,
    Ogg,
}

impl Container {
    fn of(file: &Path) -> Option<Self> {
        let extension = file.extension()?.to_str()?.to_ascii_lowercase();
        Some(match extension.as_str() {
            "mp3" => Self::Mp3,
            "mov" => Self::Mov,
            "mkv" | "mka" => Self::Matroska,
            "webm" => Self::Webm,
            "flac" => Self::Flac,
            "opus" | "ogg" | "oga" => Self::Ogg,
            extension if MP4_FAMILY_EXTENSIONS.contains(&extension) => Self::Mp4,
            _ => return None,
        })
    }

    fn takes_a_cover(self) -> bool {
        !matches!(self, Self::Mov | Self::Webm)
    }

    /// Whether the file keeps its chapters among its texts, where FFmpeg reads them but does not
    /// write them for every codec.
    fn chapters_are_texts(self) -> bool {
        matches!(self, Self::Flac | Self::Ogg)
    }
}

/// What goes into one finished file, made ready in a folder beside it that goes with this value.
pub(super) struct Additions {
    folder: PathBuf,
    container: Container,
    /// The cover is a file of its own in the folder.
    cover: bool,
    /// How many videos and attached files the download holds. The cover comes after them.
    videos: usize,
    attachments: usize,
    /// What the user has to know of what is left out.
    pub(super) warning: Option<String>,
}

impl Drop for Additions {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.folder);
    }
}

impl Additions {
    /// Gets ready what `tags` add to `file`; `None` where the source says nothing. A cover or
    /// chapters `file` has of its own stay where the source gives none. A cover that cannot be had
    /// is left out with a warning.
    pub(super) fn prepare(job: &MediaJob, file: &Path, tags: &SourceTags) -> Result<Option<Self>> {
        if *tags == SourceTags::default() {
            return Ok(None);
        }
        let container = Container::of(file).context(crate::i18n::ui(
            "bu dosya türü bunları tutamaz",
            "this file type cannot hold them",
        ))?;
        let mut args = probe_args(file);
        args.insert(0, "-show_chapters".into());
        let probed = run_capture(
            &job.toolchain.ffprobe,
            &args,
            b"",
            Duration::from_secs(60),
            job.control,
        )?;
        let probe: Value = serde_json::from_slice(&probed.stdout)?;
        let streams = probe["streams"].as_array().cloned().unwrap_or_default();
        let count = |kind: &str| {
            let of_kind = |stream: &&Value| stream["codec_type"] == kind && !is_cover(stream);
            streams.iter().filter(of_kind).count()
        };
        let folder = file.with_file_name(".tags");
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir(&folder)?;
        let mut additions = Self {
            folder,
            container,
            cover: false,
            videos: count("video"),
            attachments: count("attachment"),
            warning: None,
        };
        let own_cover = streams
            .iter()
            .find(|stream| is_cover(stream))
            .and_then(|stream| stream["index"].as_u64());
        let mut picture = if container.takes_a_cover() {
            additions.picture(job, file, tags.cover.as_deref(), own_cover)?
        } else {
            None
        };
        // FFmpeg writes no picture stream into Ogg, whose files keep the cover among their texts.
        if container != Container::Ogg {
            if let Some(picture) = picture.take() {
                fs::write(additions.cover_file(), picture)?;
                additions.cover = true;
            }
        }
        let chapters = if tags.chapters.is_empty() {
            chapters_in(&probe)
        } else {
            tags.chapters.clone()
        };
        let length = output_time_span(&probe).map_or(0.0, |(start, end)| end - start);
        let metadata = metadata(
            &tags.texts,
            &fitted(chapters, length),
            container.chapters_are_texts(),
            picture.as_deref(),
        );
        fs::write(additions.metadata_file(), metadata)?;
        Ok(Some(additions))
    }

    /// The source's cover as JPEG, or the one `file` has at the stream `own`.
    fn picture(
        &mut self,
        job: &MediaJob,
        file: &Path,
        address: Option<&str>,
        own: Option<u64>,
    ) -> Result<Option<Vec<u8>>> {
        if let Some(address) = address {
            // The name says nothing of the content, so FFmpeg goes by the bytes.
            let image = self.folder.join("cover.bin");
            let picture = download_cover(job, address).and_then(|bytes| {
                fs::write(&image, bytes)?;
                jpeg(job, &image, "0:v:0", Some(COVER_DEMUXERS))
            });
            match picture {
                Ok(picture) => return Ok(Some(picture)),
                Err(error) if job.control.stop_requested() => return Err(error),
                Err(error) => {
                    record(job, &error);
                    if own.is_none() {
                        self.warning = Some(
                            crate::i18n::ui(
                                "Kapak resmi dosyaya eklenemedi",
                                "The cover image could not be added to the file",
                            )
                            .into(),
                        );
                    }
                }
            }
        }
        own.map(|index| jpeg(job, file, &format!("0:{index}"), None))
            .transpose()
    }

    fn metadata_file(&self) -> PathBuf {
        self.folder.join("tags.txt")
    }

    fn cover_file(&self) -> PathBuf {
        self.folder.join("cover.jpg")
    }

    /// Whether the download's attached files, such as the fonts of its subtitles, can be copied.
    pub(super) fn keeps_attachments(&self) -> bool {
        self.container == Container::Matroska
    }

    /// FFmpeg's input arguments for the metadata and the cover.
    pub(super) fn input_args(&self) -> Vec<String> {
        let input = |format: &str, path: PathBuf| {
            [
                "-f".into(),
                format.into(),
                "-protocol_whitelist".into(),
                "file,pipe".into(),
                "-i".into(),
                path.to_string_lossy().into_owned(),
            ]
        };
        let mut args = Vec::from(input("ffmetadata", self.metadata_file()));
        if self.cover && self.container != Container::Matroska {
            args.extend(input("jpeg_pipe", self.cover_file()));
        }
        args
    }

    /// FFmpeg's output arguments that write everything into the copy of input 0. `first` is the
    /// number of the first input of `input_args`.
    pub(super) fn output_args(&self, first: usize) -> Vec<String> {
        let mut args = Vec::new();
        let mut add = |option: String, value: String| args.extend([option, value]);
        // The first source of a tag wins, so the file's own tags fill in what is not given. Ogg
        // keeps its tags with the stream.
        if self.container == Container::Ogg {
            add("-map_metadata:s:a".into(), format!("{first}:g"));
            add("-map_metadata:s:a".into(), "0:s:a".into());
        } else {
            add("-map_metadata".into(), first.to_string());
            add("-map_metadata".into(), "0".into());
        }
        let chapters = if self.container.chapters_are_texts() {
            "-1".into()
        } else {
            first.to_string()
        };
        add("-map_chapters".into(), chapters);
        if self.cover && self.container == Container::Matroska {
            let stream = format!("-metadata:s:t:{}", self.attachments);
            let cover = self.cover_file().to_string_lossy().into_owned();
            add("-attach".into(), cover);
            add(stream.clone(), "mimetype=image/jpeg".into());
            add(stream, "filename=cover.jpg".into());
        } else if self.cover {
            let videos = self.videos;
            add("-map".into(), format!("{}:v:0", first + 1));
            add(format!("-disposition:v:{videos}"), "attached_pic".into());
            // The words ID3 and FLAC have for this kind of picture.
            add(
                format!("-metadata:s:v:{videos}"),
                "comment=Cover (front)".into(),
            );
        }
        match self.container {
            // Windows shows the tags of this version.
            Container::Mp3 => add("-id3v2_version".into(), "3".into()),
            Container::Mp4 | Container::Mov => {
                add("-movflags".into(), "+faststart".into());
                // Without it FFmpeg drops the Dolby Vision and 3D description of a video.
                add("-strict".into(), "unofficial".into());
            }
            _ => {}
        }
        args
    }
}

/// The warning for a file that is published without what the source says of it.
pub(super) fn tags_left_out(job: &MediaJob, error: &anyhow::Error) -> String {
    record(job, error);
    let reason = error.to_string();
    let reason = clean(reason.lines().next().unwrap_or_default(), 200);
    crate::i18n::ui_format!(
        "Başlık, kapak ve bölümler dosyaya eklenemedi: {0}",
        "The title, cover and chapters could not be added to the file: {0}",
        reason.unwrap_or_default()
    )
}

fn record(job: &MediaJob, error: &anyhow::Error) {
    crate::logging::record_job(
        job.id,
        crate::logging::Event::warn("download.tags").detail(format!("{error:#}")),
    );
}

/// Downloads the picture at `address` without the job's cookies and headers, which belong to
/// another resource.
fn download_cover(job: &MediaJob, address: &str) -> Result<Vec<u8>> {
    follow_cover(address, |target| {
        let mut easy = job.network.easy_for_url(target, job.control)?;
        easy.url(target.as_str())?;
        easy.useragent(tools::USER_AGENT)?;
        easy.follow_location(false)?;
        easy.connect_timeout(Duration::from_secs(20))?;
        easy.timeout(Duration::from_secs(60))?;
        easy.progress(true)?;
        let mut picture = Vec::new();
        {
            let mut transfer = easy.transfer();
            transfer.progress_function(|_, _, _, _| !job.control.stop_requested())?;
            transfer.write_function(|data| {
                if picture.len() + data.len() > MAX_COVER_BYTES {
                    return Ok(0);
                }
                picture.extend_from_slice(data);
                Ok(data.len())
            })?;
            transfer.perform()?;
        }
        let next = easy.redirect_url()?.map(str::to_owned);
        Ok((easy.response_code()?, next, picture))
    })
}

/// The picture at `address` or where that leads. `request` gives the status, the redirect target
/// and the body of one address.
fn follow_cover(
    address: &str,
    mut request: impl FnMut(&Url) -> Result<(u32, Option<String>, Vec<u8>)>,
) -> Result<Vec<u8>> {
    let mut address = address.to_owned();
    for _ in 0..=COVER_REDIRECTS {
        validate_web_url(&address)?;
        let target = Url::parse(&address)?;
        if !target.username().is_empty() || target.password().is_some() {
            bail!("the address of the cover holds a user name or a password");
        }
        let (status, next, picture) = request(&target)?;
        match status {
            200..=299 => return Ok(picture),
            300..=399 => {
                address = crate::transfer::redirected_url(&target, next.as_deref())?.into();
            }
            status => bail!("HTTP {status}"),
        }
    }
    bail!("too many redirects")
}

/// The picture at `stream` of `input` as a JPEG of bounded size. `demuxers` limits what `input`
/// may be.
fn jpeg(job: &MediaJob, input: &Path, stream: &str, demuxers: Option<&str>) -> Result<Vec<u8>> {
    let mut args = [
        "-v",
        "error",
        "-nostdin",
        "-max_pixels",
        MAX_COVER_PIXELS,
        "-protocol_whitelist",
        "file,pipe",
    ]
    .map(String::from)
    .to_vec();
    if let Some(demuxers) = demuxers {
        args.extend(["-format_whitelist".into(), demuxers.into()]);
    }
    args.extend(["-i".into(), input.to_string_lossy().into_owned()]);
    args.extend(["-map".into(), stream.into()]);
    args.extend(
        [
            "-frames:v",
            "1",
            "-vf",
            COVER_FILTER,
            "-c:v",
            "mjpeg",
            "-q:v",
            "2",
            "-f",
            "mjpeg",
            "pipe:1",
        ]
        .map(String::from),
    );
    let converted = run_capture(
        &job.toolchain.ffmpeg,
        &args,
        b"",
        Duration::from_secs(60),
        job.control,
    )?;
    if !converted.status.success() || !converted.stdout.starts_with(&[0xff, 0xd8]) {
        bail!("{}", bounded_tail(&converted.stderr, 1024));
    }
    Ok(converted.stdout)
}

/// The metadata file FFmpeg reads. `chapters_are_texts` writes the chapters as FLAC and Ogg files
/// hold them; `picture` is the cover of an Ogg file.
fn metadata(
    texts: &BTreeMap<String, String>,
    chapters: &[(u64, u64, String)],
    chapters_are_texts: bool,
    picture: Option<&[u8]>,
) -> String {
    let mut file = String::from(";FFMETADATA1\n");
    for (name, text) in texts {
        file.push_str(&entry(name, text));
    }
    if let Some(picture) = picture {
        let block = STANDARD.encode(picture_block(picture));
        file.push_str(&entry("METADATA_BLOCK_PICTURE", &block));
    }
    for (index, (start, end, title)) in chapters.iter().enumerate() {
        if chapters_are_texts {
            let clock = format!(
                "{:02}:{:02}:{:02}.{:03}",
                start / 3_600_000,
                start / 60_000 % 60,
                start / 1000 % 60,
                start % 1000
            );
            file.push_str(&entry(&format!("CHAPTER{index:03}"), &clock));
            file.push_str(&entry(&format!("CHAPTER{index:03}NAME"), title));
        } else {
            file.push_str(&format!(
                "[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={end}\n"
            ));
            file.push_str(&entry("title", title));
        }
    }
    file
}

/// A line of the metadata file, with the characters that mean something in it escaped.
fn entry(name: &str, value: &str) -> String {
    let mut line = format!("{name}=");
    for character in value.chars() {
        if matches!(character, '=' | ';' | '#' | '\\' | '\n') {
            line.push('\\');
        }
        line.push(character);
    }
    line.push('\n');
    line
}

/// The cover as the picture block of a FLAC file (RFC 9639, section 8.8), which an Ogg file holds
/// as a text.
fn picture_block(jpeg: &[u8]) -> Vec<u8> {
    const FRONT_COVER: u32 = 3;
    let kind = b"image/jpeg";
    let mut block = Vec::with_capacity(42 + jpeg.len());
    block.extend(FRONT_COVER.to_be_bytes());
    block.extend((kind.len() as u32).to_be_bytes());
    block.extend(kind);
    // No description, and an unknown width, height, depth and number of colours.
    block.extend([0u8; 20]);
    block.extend((jpeg.len() as u32).to_be_bytes());
    block.extend(jpeg);
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{Config, Document, Server, TempDir};
    use serde_json::json;

    fn asking(request: AddRequest) -> AddRequest {
        AddRequest {
            embed_tags: Some(true),
            ..request
        }
    }

    fn only(request: &AddRequest, document: &Value) -> SourceTags {
        let tags = tags_of(request, document);
        assert_eq!(tags.keys().collect::<Vec<_>>(), [""]);
        tags[""].clone()
    }

    fn texts(tags: &SourceTags) -> Vec<(&str, &str)> {
        let texts = tags.texts.iter();
        texts
            .map(|(name, text)| (name.as_str(), text.as_str()))
            .collect()
    }

    #[test]
    fn what_a_page_says_becomes_plain_bounded_text() {
        let document = json!({
            "title": "  -i C:\\secret.txt\r\n\tpart\u{0}two ",
            "artists": ["One", "Two"],
            "uploader": "somebody",
            "album": "a".repeat(5000),
            "release_date": "20240506",
            "upload_date": "20250101",
            "webpage_url": "https://user:password@site.example/watch?v=7",
            "thumbnail": "https://site.example/cover.webp",
        });

        let tags = only(&asking(AddRequest::default()), &document);

        assert_eq!(
            texts(&tags),
            [
                ("album", "a".repeat(MAX_TEXT).as_str()),
                ("artist", "One, Two"),
                ("comment", "https://site.example/watch?v=7"),
                ("date", "2024-05-06"),
                ("title", "-i C:\\secret.txt part two"),
            ]
        );
        assert_eq!(
            tags.cover.as_deref(),
            Some("https://site.example/cover.webp")
        );
    }

    #[test]
    fn a_download_that_does_not_ask_for_tags_gets_none() {
        let document = json!({"title": "Film", "webpage_url": "https://site.example/film"});
        for embed_tags in [None, Some(false)] {
            let request = AddRequest {
                embed_tags,
                ..AddRequest::default()
            };
            assert!(tags_of(&request, &document).is_empty());
        }
    }

    /// The tool calls such a stream `master`, dates it by the server's clock and gives its signed
    /// address as the page.
    #[test]
    fn a_bare_stream_is_described_by_the_page_it_was_found_on() {
        let document = json!({
            "title": "master",
            "upload_date": "20261225",
            "webpage_url": "https://cdn.example/a/master.m3u8?signature=SECRET",
            "extractor_key": "Generic",
        });
        let request = asking(AddRequest {
            filename: Some("A film. Part 1.mp4".into()),
            page_url: Some("https://player.example/embed/7".into()),
            top_page_url: Some("https://site.example/watch/7".into()),
            ..AddRequest::default()
        });

        assert_eq!(
            texts(&only(&request, &document)),
            [
                ("comment", "https://site.example/watch/7"),
                ("title", "A film. Part 1"),
            ]
        );
        assert_eq!(
            only(&asking(AddRequest::default()), &document),
            SourceTags::default()
        );
    }

    #[test]
    fn each_entry_of_a_playlist_has_tags_of_its_own() {
        let playlist = json!({
            "title": "List",
            "requested_entries": [4, 5, 6],
            "entries": [{"title": "Four"}, null, {"title": "Six", "album": "Other"}],
        });
        let request = asking(AddRequest {
            playlist: true,
            filename: Some("List".into()),
            ..AddRequest::default()
        });

        let tags = tags_of(&request, &playlist);

        assert_eq!(tags.keys().collect::<Vec<_>>(), ["004", "006"]);
        assert_eq!(texts(&tags["004"]), [("title", "Four")]);
        assert_eq!(texts(&tags["006"]), [("album", "Other"), ("title", "Six")]);
        // The one item of a page that is no playlist download.
        let single = json!({"title": "Page", "entries": [null, {"title": "Item"}]});
        assert_eq!(
            texts(&only(&asking(AddRequest::default()), &single)),
            [("title", "Item")]
        );
    }

    #[test]
    fn chapters_stay_in_order_and_inside_the_file() {
        let chapters = chapters_in(&json!({"chapters": [
            {"start_time": 60, "end_time": 5000, "title": "Late\nstart"},
            {"start_time": 0, "end_time": 90.5, "title": "First"},
            {"start_time": 100.25},
            {"start_time": 121, "end_time": 130, "title": "Past the end"},
            {"start_time": -3, "end_time": 4, "title": "Before the start"},
            {"end_time": 4, "title": "No start"},
        ]}));

        assert_eq!(
            fitted(chapters, 120.0),
            [
                (0, 60_000, "First".to_owned()),
                (60_000, 100_250, "Late start".to_owned()),
                (100_250, 120_000, "3".to_owned()),
            ]
        );
    }

    #[test]
    fn a_live_recording_gets_no_chapters_of_the_whole_stream() {
        let chapters = json!([{"start_time": 0, "end_time": 9, "title": "A"}]);
        let mut document = json!({"title": "Film", "is_live": true, "chapters": chapters});
        let request = asking(AddRequest::default());
        assert!(only(&request, &document).chapters.is_empty());
        document["is_live"] = false.into();
        assert_eq!(only(&request, &document).chapters.len(), 1);
    }

    #[test]
    fn a_value_is_never_more_than_one_value_of_the_metadata_file() {
        let texts = BTreeMap::from([("title".to_owned(), "a=b;c#d\\e\n[CHAPTER]".to_owned())]);
        let chapters = [(0, 61_005, "x=1".to_owned())];

        assert_eq!(
            metadata(&texts, &chapters, false, None),
            ";FFMETADATA1\ntitle=a\\=b\\;c\\#d\\\\e\\\n[CHAPTER]\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=61005\ntitle=x\\=1\n"
        );
        let later = [(3_661_005, 3_700_000, "Two".to_owned())];
        assert_eq!(
            metadata(&BTreeMap::new(), &later, true, None),
            ";FFMETADATA1\nCHAPTER000=01:01:01.005\nCHAPTER000NAME=Two\n"
        );
    }

    /// The folder never exists, so nothing is deleted with the value.
    fn additions(name: &str, cover: bool) -> Additions {
        Additions {
            folder: PathBuf::from("no-such-folder"),
            container: Container::of(Path::new(name)).unwrap(),
            cover,
            videos: 1,
            attachments: 2,
            warning: None,
        }
    }

    fn copy_args(name: &str, additions: &Additions) -> String {
        let subtitles = [PathBuf::from("s0.txt")];
        selected_output_args(
            Path::new(name),
            &subtitles,
            Path::new(name),
            &AddRequest::default(),
            0,
            Some(additions),
        )
        .join(" ")
    }

    #[test]
    fn a_cover_is_a_picture_of_the_file_and_never_a_video() {
        let mp4 = copy_args("film.mp4", &additions("film.mp4", true));
        assert!(mp4.contains("-map 0:V? "), "{mp4}");
        assert!(!mp4.contains("0:v?"), "{mp4}");
        // Input 0 is the download, 1 the subtitle, 2 the metadata and 3 the cover.
        assert!(
            mp4.contains("-map 3:v:0 -disposition:v:1 attached_pic"),
            "{mp4}"
        );
        assert!(
            mp4.contains("-map_metadata 2 -map_metadata 0 -map_chapters 2"),
            "{mp4}"
        );

        // It follows the two files that are attached already.
        let mkv = copy_args("film.mkv", &additions("film.mkv", true));
        assert!(mkv.contains("-map 0:t? "), "{mkv}");
        assert!(mkv.contains("-attach no-such-folder"), "{mkv}");
        assert!(mkv.contains("-metadata:s:t:2 mimetype=image/jpeg"), "{mkv}");
        assert!(!mkv.contains("attached_pic"), "{mkv}");

        let opus = copy_args("song.opus", &additions("song.opus", false));
        assert!(
            opus.contains("-map_metadata:s:a 2:g -map_metadata:s:a 0:s:a -map_chapters -1"),
            "{opus}"
        );
    }

    #[test]
    fn a_file_type_that_holds_no_tags_is_told_from_one_that_does() {
        for name in [
            "a.mp3", "a.M4A", "a.mp4", "a.mov", "a.mkv", "a.webm", "a.flac", "a.opus", "a.ogg",
        ] {
            assert!(Container::of(Path::new(name)).is_some(), "{name}");
        }
        for name in ["a.ts", "a.avi", "a.wav", "a.aac", "a"] {
            assert!(Container::of(Path::new(name)).is_none(), "{name}");
        }
        assert!(!Container::Webm.takes_a_cover());
    }

    #[test]
    fn a_cover_comes_over_http_only_and_within_its_limit() {
        let answer = |path: &str, status, header: &str, body: Vec<u8>| Document {
            path: path.into(),
            status,
            headers: vec![header.into()],
            body,
            unframed: false,
        };
        let picture = |path: &str, bytes| answer(path, 200, "Content-Type: image/png", bytes);
        let leading_to = |path: &str, target: &str| {
            answer(path, 302, &format!("Location: {target}"), Vec::new())
        };
        let server = Server::start(Config {
            documents: vec![
                picture("/cover", b"picture".to_vec()),
                picture("/huge", vec![0; MAX_COVER_BYTES + 1]),
                leading_to("/moved", "/cover"),
                leading_to("/local", "file:///C:/Windows/win.ini"),
                leading_to("/again", "/again"),
                answer("/gone", 404, "Content-Type: image/png", b"none".to_vec()),
            ],
            ..Config::default()
        });
        let tool = || PathBuf::from("no-such-tool");
        let toolchain = tools::VerifiedTools::staged(tool(), tool(), tool(), tool());
        let request = AddRequest::default();
        let job = MediaJob {
            request: &request,
            output: Path::new("film"),
            toolchain: &toolchain,
            control: &TransferControl::default(),
            network: &NetworkGovernor::new(2),
            id: "job-1",
        };

        for path in ["/cover", "/moved"] {
            let picture = download_cover(&job, &server.url(path));
            assert_eq!(picture.unwrap(), b"picture", "{path}");
        }
        for path in ["/huge", "/local", "/again", "/gone"] {
            assert!(download_cover(&job, &server.url(path)).is_err(), "{path}");
        }
        assert!(download_cover(&job, "file:///C:/Windows/win.ini").is_err());
        assert!(download_cover(&job, "C:\\Windows\\win.ini").is_err());
    }

    #[test]
    fn a_cover_on_https_is_never_fetched_over_plain_http() {
        let mut asked = Vec::new();
        let picture = follow_cover("https://images.example/cover", |target| {
            asked.push(target.to_string());
            Ok(match target.scheme() {
                "https" => (302, Some("http://images.example/cover".into()), Vec::new()),
                _ => (200, None, b"picture".to_vec()),
            })
        });
        assert!(picture.is_err());
        assert_eq!(asked, ["https://images.example/cover"]);
    }

    /// The source of a page chooses the address, and with it who the app would sign in as.
    #[test]
    fn a_cover_is_not_asked_for_with_a_user_name_or_a_password() {
        let ask = |address: &str, leads_to: Option<&str>| {
            let mut asked = 0;
            let picture = follow_cover(address, |_| {
                asked += 1;
                Ok(match leads_to.filter(|_| asked == 1) {
                    Some(next) => (302, Some(next.into()), Vec::new()),
                    None => (200, None, b"picture".to_vec()),
                })
            });
            (picture.is_ok(), asked)
        };
        assert_eq!(ask("https://192.168.1.1/cover", None), (true, 1));
        for address in [
            "https://admin:admin@192.168.1.1/cover",
            "https://admin@192.168.1.1/cover",
            "https://:admin@192.168.1.1/cover",
        ] {
            assert_eq!(ask(address, None), (false, 0), "{address}");
            let (saved, asked) = ask("https://images.example/cover", Some(address));
            assert_eq!((saved, asked), (false, 1), "{address}");
        }
    }

    /// A Matroska file that was written without knowing its end has a length only in its streams.
    #[test]
    fn chapters_stay_where_only_the_streams_give_the_length() {
        let folder = TempDir::new("tags-length");
        let ffprobe = folder.0.join("ffprobe.cmd");
        let probe = json!({
            "streams": [{"codec_type": "video", "start_time": "0.0", "duration": "60.0"}],
            "format": {"format_name": "matroska,webm"},
        });
        fs::write(folder.0.join("probe.json"), probe.to_string()).unwrap();
        fs::write(&ffprobe, "@type \"%~dp0probe.json\"\r\n").unwrap();
        let toolchain =
            tools::VerifiedTools::staged("yt-dlp".into(), "deno".into(), "none".into(), ffprobe);
        let file = folder.0.join("film.mkv");
        fs::write(&file, b"downloaded").unwrap();
        let request = asking(AddRequest::default());
        let job = MediaJob {
            request: &request,
            output: &folder.0.join("film"),
            toolchain: &toolchain,
            control: &TransferControl::default(),
            network: &NetworkGovernor::new(1),
            id: "job-1",
        };
        let chapters = json!([
            {"start_time": 0.0, "end_time": 30.0, "title": "One"},
            {"start_time": 30.0, "end_time": 60.0, "title": "Two"},
        ]);
        let tags = only(&request, &json!({"title": "Film", "chapters": chapters}));

        let additions = Additions::prepare(&job, &file, &tags).unwrap().unwrap();

        let metadata = fs::read_to_string(additions.metadata_file()).unwrap();
        assert_eq!(metadata.matches("[CHAPTER]").count(), 2, "{metadata}");
    }

    /// Tools that describe every file as a whole MP4 and copy nothing once they are given tags.
    #[test]
    fn a_file_that_takes_no_tags_is_published_as_it_was_downloaded() {
        let folder = TempDir::new("tags-fail");
        let (ffprobe, ffmpeg) = (folder.0.join("ffprobe.cmd"), folder.0.join("ffmpeg.cmd"));
        let probe = json!({
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "h264", "duration": "4.0"},
                {"index": 1, "codec_type": "audio", "codec_name": "aac", "duration": "4.0"},
            ],
            "format": {"format_name": "mov,mp4", "start_time": "0.0", "duration": "4.0"},
        });
        fs::write(folder.0.join("probe.json"), probe.to_string()).unwrap();
        fs::write(&ffprobe, "@type \"%~dp0probe.json\"\r\n").unwrap();
        fs::write(
            &ffmpeg,
            "@echo %* | findstr ffmetadata >nul || exit /b 0\r\n\
             @echo no tags today 1>&2\r\n@exit /b 1\r\n",
        )
        .unwrap();
        let toolchain =
            tools::VerifiedTools::staged("yt-dlp".into(), "deno".into(), ffmpeg, ffprobe);
        let file = folder.0.join("media.mp4");
        fs::write(&file, b"downloaded").unwrap();
        let request = asking(AddRequest {
            kind: DownloadKind::Video,
            container: Some("mp4".into()),
            ..AddRequest::default()
        });
        let job = MediaJob {
            request: &request,
            output: &folder.0.join("film"),
            toolchain: &toolchain,
            control: &TransferControl::default(),
            network: &NetworkGovernor::new(1),
            id: "job-1",
        };
        let tags = only(&request, &json!({"title": "Film"}));
        let info = MediaInfo::default();

        let Check::Passed(warnings) =
            check_file(&job, &request, &info, Some(&tags), &file, None).unwrap()
        else {
            panic!("the download itself is whole");
        };

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("no tags today"), "{warnings:?}");
        assert_eq!(fs::read(&file).unwrap(), b"downloaded");
        assert!(!folder.0.join(".tags").exists());
        assert!(!folder.0.join("selected-output.mp4").exists());
    }
}
