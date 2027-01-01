use crate::process::ProcessJob;
use crate::{
    model::{
        AddRequest, AudioSelection, DownloadKind, ExternalSubtitle, InspectRequest, MediaFormat,
        MediaInfo, ScopedCookie, SubtitleSelection, SubtitleTrack, TransferControl,
        TransferProgress, TransferResult,
    },
    network::{ExternalProxy, NetworkGovernor},
    paths::AppPaths,
    tools,
};
use anyhow::{anyhow, bail, Context, Result};
use curl::easy::List;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use url::Url;
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

mod evidence;
mod fragments;
mod metadata;
mod naming;
mod native_hls;
mod playlist;
mod plugin;
mod postprocess;
mod probe;
mod process;
mod recording;
mod selection;
mod selftest;
mod session;
mod tags;
mod workspace;
use evidence::*;
use fragments::*;
use metadata::*;
pub(crate) use naming::picker_file_name;
use naming::published_output;
use playlist::*;
use plugin::*;
pub(crate) use postprocess::validate_options;
use postprocess::*;
use probe::*;
use process::*;
use recording::*;
use selection::*;
pub(crate) use selection::{format_fits_container, needs_mkv, selected_formats};
pub(crate) use selftest::self_test;
#[cfg(test)]
pub(crate) use selftest::stubs;
use session::*;
pub(crate) use session::{scoped_cookie_applies, sweep_stale_cookie_jars};
use tags::*;
#[cfg(test)]
pub(crate) use tests::mixed_codec_analysis;
use workspace::*;
pub(crate) use workspace::{
    cancel_source_refresh, finish_source_refresh, has_partial_output, prepare_source_refresh,
    retained_bytes, stage_source_refresh, PreparedSourceRefresh,
};

const INSPECT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_INSPECT_OUTPUT: usize = 128 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 32 * 1024;
/// A downloaded stream must show progress within this window or its transfer is reconnected.
const STALL_LIMIT: Duration = Duration::from_secs(180);
/// A post-processor (merge, remux, audio conversion of a long file) is silent while FFmpeg works.
const POSTPROCESS_STALL_LIMIT: Duration = Duration::from_secs(60 * 60);
/// How often a stream may be re-downloaded after a skipped fragment or a stall.
const FRAGMENT_RESTARTS: u32 = 2;
const STALL_RESTARTS: u32 = 3;

const PROGRESS_PREFIX: &str = "SSDOWNLOAD_PROGRESS\t";
const POSTPROCESS_PREFIX: &str = "SSDOWNLOAD_POSTPROCESS\t";
const FILE_PREFIX: &str = "SSDOWNLOAD_FILE\t";
const ENTRY_PREFIX: &str = "SSDOWNLOAD_ENTRY\t";
/// How often a playlist that changed between its analysis and its download is analysed again.
const RELISTINGS: u32 = 3;

/// yt-dlp's wording for a tunnel the application's own loopback proxy refused.
fn local_tunnel_refused(stderr: &str) -> bool {
    stderr.contains("Unable to connect to proxy") || stderr.contains("Tunnel connection failed")
}

/// Inspects a web page or direct manifest using the verified application-private yt-dlp.
pub(crate) fn inspect_controlled(
    paths: &AppPaths,
    request: &InspectRequest,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Result<MediaInfo> {
    validate_web_url(&request.url)?;
    if control.stop_requested() {
        bail!(crate::i18n::ui(
            "Kaynak hazırlığı durduruldu",
            "Source preparation was stopped"
        ));
    }
    let toolchain = tools::verified_toolchain(paths, control)?;
    inspect_with_tools(request, &toolchain, control, network)
}

fn inspect_with_tools(
    request: &InspectRequest,
    toolchain: &tools::VerifiedTools,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Result<MediaInfo> {
    let (value, info) = inspect_document_with_tools(request, None, toolchain, control, network)?;
    remember_inspection(request, &value, info.analysed_url.as_deref());
    Ok(info)
}

/// The tool's document and what it holds for the source. The information names the address the
/// tool analysed when that is the page that embeds the request's address. `items` are the chosen
/// entries of a playlist; without them all are analysed.
fn inspect_document_with_tools(
    request: &InspectRequest,
    items: Option<&str>,
    toolchain: &tools::VerifiedTools,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Result<(Value, MediaInfo)> {
    let ((value, mut info), url) = analyse_with_page_fallback(request, |attempt| {
        run_inspection(attempt, items, toolchain, control, network)
    })?;
    info.analysed_url = (url != request.url).then_some(url);
    Ok((value, info))
}

/// How one run of the tool for one address ended.
enum Run<T> {
    Done(T),
    /// The tool's error output, kept apart from the error it becomes so that a run another
    /// address makes good is never logged as a failure.
    Failed {
        stderr: String,
        redactions: Vec<String>,
    },
}

/// Runs `run` for the request's address. A media frame's own address can be a player page the
/// tool has no extractor for while the page that embeds it is one, so when the tool answers that
/// it does not support the address and the request names the page that embeds the frame, `run` is
/// called once more for that page and never again. Returns the answer with the address it is for.
fn analyse_with_page_fallback<T>(
    request: &InspectRequest,
    mut run: impl FnMut(&InspectRequest) -> Result<Run<T>>,
) -> Result<(T, String)> {
    let (stderr, redactions) = match run(request)? {
        Run::Done(answer) => return Ok((answer, request.url.clone())),
        Run::Failed { stderr, redactions } => (stderr, redactions),
    };
    let Some(page) = page_fallback(request, &stderr) else {
        return Err(inspection_failure(&stderr, &redactions));
    };
    crate::logging::record(
        crate::logging::Event::info("inspect.page_fallback")
            .host(crate::logging::host_of(&request.url).unwrap_or_default()),
    );
    let page_request = InspectRequest {
        url: page.to_owned(),
        top_page_url: None,
        ..request.clone()
    };
    match run(&page_request)? {
        Run::Done(answer) => Ok((answer, page_request.url)),
        Run::Failed { stderr, redactions } => Err(inspection_failure(&stderr, &redactions)),
    }
}

/// The page to analyse in place of `request.url`, when the tool's final error says it does not
/// support `request.url` and the request names the page that embeds the frame it belongs to. A
/// request that names no such page keeps the tool's answer: the page the handoff came from can
/// hold other videos than the one the user acted on.
fn page_fallback<'a>(request: &'a InspectRequest, stderr: &str) -> Option<&'a str> {
    let page = request
        .top_page_url
        .as_deref()
        .filter(|page| *page != request.url && validate_web_url(page).is_ok())?;
    unsupported_url(stderr, &request.url).then_some(page)
}

/// Whether the tool's final error is "Unsupported URL: <url>" for this very address; the same
/// words about another address (one a redirect led to) are not the answer for this one.
fn unsupported_url(stderr: &str, url: &str) -> bool {
    final_error_line(stderr).is_some_and(|line| {
        line.rsplit_once("Unsupported URL: ").is_some_and(|(_, printed)| {
            let printed = printed.trim();
            printed == url
                || matches!((Url::parse(printed), Url::parse(url)), (Ok(printed), Ok(url)) if printed == url)
        })
    })
}

fn run_inspection(
    request: &InspectRequest,
    items: Option<&str>,
    toolchain: &tools::VerifiedTools,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Result<Run<(Value, MediaInfo)>> {
    let yt_dlp = &toolchain.yt_dlp;
    let deno = &toolchain.deno;
    let ffmpeg = &toolchain.ffmpeg;
    let mut secrets = SensitiveInputs::create(
        &request.url,
        &request.headers,
        request.referer.as_deref(),
        request.page_url.as_deref(),
        &request.session_cookies,
    )?;
    ensure_helpers_startable(deno, ffmpeg, &toolchain.ffprobe)?;
    let plugins = plugin_lease();
    let args = common_args(
        deno,
        ffmpeg,
        plugin_folder(plugins.as_ref()),
        request.playlist,
    );
    let mut command_args = args;
    command_args.extend([
        "--dump-single-json".into(),
        "--skip-download".into(),
        "--no-allow-unplayable-formats".into(),
    ]);
    if let Some(items) = items {
        command_args.extend(["--playlist-items".into(), items.into()]);
    }
    if request.live_from_start {
        command_args.push("--live-from-start".into());
    }
    // The download phase goes through the same clients in the same order.
    let clients = clients_for(&request.headers);
    let mut captured = run_ytdlp_capture(
        yt_dlp,
        &with_client(&command_args, clients[0]),
        &mut secrets.config,
        &mut secrets.redactions,
        INSPECT_TIMEOUT,
        control,
        network,
    )?;
    // A refused local tunnel is capacity, not the source: wait briefly and ask once more.
    if !captured.status.success() && local_tunnel_refused(&captured.stderr) {
        for _ in 0..40 {
            if control.stop_requested() {
                bail!(crate::i18n::ui(
                    "Kaynak hazırlığı durduruldu",
                    "Source preparation was stopped"
                ));
            }
            thread::sleep(Duration::from_millis(50));
        }
        recheck_plugin_dirs(&mut command_args, plugins.as_ref());
        captured = run_ytdlp_capture(
            yt_dlp,
            &with_client(&command_args, clients[0]),
            &mut secrets.config,
            &mut secrets.redactions,
            INSPECT_TIMEOUT,
            control,
            network,
        )?;
    }
    secrets.redact_jar();
    for client in &clients[1..] {
        if captured.status.success() || !is_forbidden(&captured.stderr) {
            break;
        }
        recheck_plugin_dirs(&mut command_args, plugins.as_ref());
        if *client == Client::Impersonated {
            secrets.impersonate();
        }
        captured = run_ytdlp_capture(
            yt_dlp,
            &with_client(&command_args, *client),
            &mut secrets.config,
            &mut secrets.redactions,
            INSPECT_TIMEOUT,
            control,
            network,
        )?;
        secrets.redact_jar();
    }
    let document = (captured.stdout.len() <= MAX_INSPECT_OUTPUT)
        .then(|| serde_json::from_slice::<Value>(&captured.stdout));
    // The tool ends with an error when an entry of a playlist is not available, and still gives
    // the others.
    let holds_entries = |document: &Option<serde_json::Result<Value>>| {
        matches!(document, Some(Ok(value))
            if playlist_entries(value).any(|(_, entry)| entry.is_object()))
    };
    if !captured.status.success() {
        if !request.playlist || !holds_entries(&document) {
            return Ok(Run::Failed {
                stderr: captured.stderr,
                redactions: std::mem::take(&mut secrets.redactions),
            });
        }
        let errors = tool_errors(&captured.stderr, &secrets.redactions);
        crate::logging::record(
            crate::logging::Event::warn("inspect.playlist_items").detail(errors.join("\n")),
        );
    }
    let Some(document) = document else {
        crate::bail_code!(
            crate::error_codes::MED_006,
            "{}",
            crate::i18n::ui_format!(
                "Medya analizi çıktısı {0} MB sınırını aştı",
                "The media analysis output exceeded the {0} MB limit",
                MAX_INSPECT_OUTPUT / (1024 * 1024)
            )
        );
    };
    let value = document.context(crate::i18n::ui(
        "Medya bileşeni geçerli medya bilgisi döndürmedi",
        "The media component did not return valid media information",
    ))?;
    let info = media_info_from_json(&value)?;
    validate_single_selection(&info, request.playlist)?;
    Ok(Run::Done((value, info)))
}

/// The error of an analysis whose tool failed. The user sees the tool's final error text; the
/// log keeps its whole output. The code tells the user (and support) which stage failed.
pub(crate) fn inspection_failure(stderr: &str, redactions: &[String]) -> anyhow::Error {
    let detail = useful_error(stderr, redactions);
    let short = useful_error(&final_error_text(stderr), redactions);
    if drm_protected(stderr) {
        crate::logging::record(crate::logging::Event::failure(
            "inspect.drm",
            crate::error_codes::MED_003,
            detail,
        ));
        return crate::error_codes::coded_default(crate::error_codes::MED_003);
    }
    if is_forbidden(&short) {
        crate::logging::record(crate::logging::Event::failure(
            "inspect.blocked",
            crate::error_codes::MED_007,
            detail,
        ));
        return crate::error_codes::coded(crate::error_codes::MED_007, short);
    }
    if site_access_blocked(stderr) {
        crate::logging::record(crate::logging::Event::failure(
            "inspect.access",
            crate::error_codes::MED_008,
            detail,
        ));
        return crate::error_codes::coded(crate::error_codes::MED_008, short);
    }
    crate::logging::record(crate::logging::Event::failure(
        "inspect.failed",
        crate::error_codes::MED_006,
        detail,
    ));
    crate::error_codes::coded(
        crate::error_codes::MED_006,
        crate::i18n::ui_format!(
            "Medya analizi başarısız: {detail}",
            "Media analysis failed: {detail}",
            detail = short
        ),
    )
}

/// How long an analysis answers the download of the same source: long enough to pick a
/// quality and press Download, short enough for the signed addresses inside it to hold.
const INSPECTION_REUSE: Duration = Duration::from_secs(120);

type RecentInspection = (String, Instant, Value, Option<String>);

/// The picker's latest analysis with the address the tool analysed when it is another than the
/// request's, keyed by everything that shapes it.
static RECENT_INSPECTION: Mutex<Option<RecentInspection>> = Mutex::new(None);

fn inspection_key(request: &InspectRequest) -> String {
    use sha2::{Digest, Sha256};
    let identity = serde_json::to_vec(&(
        &request.url,
        &request.headers,
        &request.session_cookies,
        &request.referer,
        &request.page_url,
        &request.top_page_url,
        request.playlist,
        request.live_from_start,
    ))
    .unwrap_or_default();
    hex::encode(Sha256::digest(identity))
}

/// Keeps the analysis for as long as it can answer a download. It can hold many megabytes, so it
/// does not stay until the next one takes its place.
fn remember_inspection(request: &InspectRequest, value: &Value, analysed_url: Option<&str>) {
    *RECENT_INSPECTION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((
        inspection_key(request),
        Instant::now(),
        value.clone(),
        analysed_url.map(str::to_owned),
    ));
    let _ = thread::Builder::new()
        .name("inspection-release".into())
        .spawn(|| {
            thread::sleep(INSPECTION_REUSE);
            let mut recent = RECENT_INSPECTION
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            release_inspection(&mut recent, INSPECTION_REUSE);
        });
}

fn release_inspection(recent: &mut Option<RecentInspection>, age: Duration) {
    if recent
        .as_ref()
        .is_some_and(|(_, at, _, _)| at.elapsed() >= age)
    {
        *recent = None;
    }
}

/// The analysis the picker just made for this exact source, taken once: a download started
/// from the picker does not run yt-dlp a second time, and a retry analyzes afresh.
fn reuse_inspection(request: &InspectRequest) -> Option<(Value, MediaInfo)> {
    let mut recent = RECENT_INSPECTION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let matches = recent.as_ref().is_some_and(|(key, at, _, _)| {
        at.elapsed() < INSPECTION_REUSE && *key == inspection_key(request)
    });
    if !matches {
        return None;
    }
    let (_, _, value, analysed_url) = recent.take()?;
    let mut info = media_info_from_json(&value).ok()?;
    validate_single_selection(&info, request.playlist).ok()?;
    info.analysed_url = analysed_url;
    Some((value, info))
}

fn validate_single_selection(info: &MediaInfo, playlist: bool) -> Result<()> {
    if !playlist && info.playlist_count.is_some_and(|count| count > 1) {
        crate::bail_code!(
            crate::error_codes::MED_010,
            "{}",
            crate::i18n::ui(
                "Sayfa birden fazla bağımsız video içeriyor; fragman veya reklam seçilmemesi için videoyu tarayıcıda oynatıp video üzerindeki düğmeyi kullanın",
                "The page contains more than one independent video; to avoid picking a trailer or ad, play the video in the browser and use the button on the video"
            )
        );
    }
    Ok(())
}

/// Downloads and post-processes media through an owned yt-dlp/FFmpeg process tree.
pub(crate) fn download(
    paths: &AppPaths,
    request: &AddRequest,
    output: &Path,
    control: &TransferControl,
    network: &NetworkGovernor,
    progress: &mut dyn FnMut(TransferProgress),
    job_id: &str,
) -> Result<TransferResult> {
    download_with(
        |control| tools::verified_toolchain(paths, control),
        request,
        output,
        control,
        network,
        progress,
        job_id,
    )
}

/// A media download with what every step of it needs.
struct MediaJob<'a> {
    request: &'a AddRequest,
    output: &'a Path,
    toolchain: &'a tools::VerifiedTools,
    control: &'a TransferControl,
    network: &'a NetworkGovernor,
    id: &'a str,
}

/// The files a job finished, with what is known of them.
#[derive(Default)]
struct Finished<'a> {
    files: HashSet<PathBuf>,
    last: Option<PathBuf>,
    warnings: Vec<String>,
    /// Set for files the tool put together from fragments, whose holes only their packets show:
    /// the recorded source, where there is one.
    fragments: Option<Option<&'a PinnedMediaSource>>,
    /// What a playlist was to give.
    entries: Entries,
    /// The entries that were recorded live; the empty text stands for a job of one stream.
    recorded: BTreeSet<String>,
    /// The names to publish the files of a recording under.
    names: BTreeMap<PathBuf, String>,
    /// Why the tool left entries out.
    errors: Vec<String>,
    /// What the source says of each file, to be written into it.
    tags: Tags,
}

/// `download` with the media tools taken from `toolchain_of`, which is asked once the request is
/// accepted.
fn download_with(
    toolchain_of: impl FnOnce(&TransferControl) -> Result<Arc<tools::VerifiedTools>>,
    request: &AddRequest,
    output: &Path,
    control: &TransferControl,
    network: &NetworkGovernor,
    progress: &mut dyn FnMut(TransferProgress),
    job_id: &str,
) -> Result<TransferResult> {
    validate_web_url(&request.url)?;
    reject_unsafe_media_headers(&request.headers)?;
    refuse_when_stopped(control)?;
    let from_start;
    let request = if request.live_from_start {
        from_start = live_from_start_request(request);
        &from_start
    } else {
        request
    };
    let toolchain = toolchain_of(control)?;
    let job = MediaJob {
        request,
        output,
        toolchain: &toolchain,
        control,
        network,
        id: job_id,
    };
    let mut reconnects = Reconnects::default();
    loop {
        match attempt(&job, &mut reconnects, progress) {
            Ok(Some(result)) => return Ok(result),
            Ok(None) => {}
            Err(error) => {
                // A playlist can hold a recording while it downloads other entries. The user can
                // finish it wherever the job stops.
                if LiveRun::earlier(output, request.playlist, false).is_ok_and(|run| run.is_some())
                {
                    control.mark_live();
                }
                return Err(error);
            }
        }
    }
}

fn refuse_when_stopped(control: &TransferControl) -> Result<()> {
    if control.is_cancelled() {
        crate::bail_code!(crate::error_codes::TRF_008);
    }
    if control.is_paused() {
        crate::bail_code!(crate::error_codes::TRF_009);
    }
    Ok(())
}

/// Runs the job from the analysis of its source to the published file. `None` when a live source
/// broke off: the next attempt goes on with the recording, or ends it where the stream is over.
fn attempt(
    job: &MediaJob,
    reconnects: &mut Reconnects,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<Option<TransferResult>> {
    let MediaJob {
        request,
        output,
        toolchain,
        control,
        network,
        id: job_id,
    } = *job;
    refuse_when_stopped(control)?;
    let was_live = control.is_live();
    let earlier = LiveRun::earlier(output, request.playlist, was_live)?;
    let nothing = LiveRun::default();
    let last = earlier.as_ref().map(|(run, _)| run);
    let last = last.or(control.finish_requested().then_some(&nothing));
    if let Some(run) = last.filter(|_| reconnects.given_up || control.finish_requested()) {
        return publish_recording(job, run, reconnects, progress).map(Some);
    }
    // A playlist has other entries that are still to be downloaded.
    let alone = earlier.as_ref().filter(|_| !request.playlist);
    let earlier_bytes = alone.map_or(0, |(_, bytes)| *bytes);

    let effective_referer = request.referer.as_deref();
    let items = request
        .playlist_items
        .as_deref()
        .filter(|_| request.playlist);
    let mut entries = Entries::new();
    let mut ids = EntryIds::new();
    let (mut info, source_capture, selector, failure_stages, from_start, mut live_run, tags) =
        if let Some((pinned, evidence)) = load_pinned_source_for_request(output, request)? {
            let info = media_info_from_json(&pinned.inspection)?;
            let from_start = from_start_formats(&pinned.inspection);
            let selector = format_selector(request, &info)?;
            let failure_stages =
                DownloadFailureStages::from_inspection(&pinned.inspection, request, &selector);
            let tags = tags_of(request, &pinned.inspection);
            (
                info,
                MediaSourceCapture {
                    evidence: Some(evidence),
                    pinned: Some(pinned),
                    fallback_inspection: None,
                },
                selector,
                failure_stages,
                from_start,
                None,
                tags,
            )
        } else {
            let mut inspect_request = InspectRequest {
                url: request.url.clone(),
                headers: request.headers.clone(),
                referer: effective_referer.map(str::to_string),
                page_url: request.page_url.clone(),
                top_page_url: request.top_page_url.clone(),
                session_cookies: request.session_cookies.clone(),
                playlist: request.playlist,
                live_from_start: request.live_from_start,
                ..InspectRequest::default()
            };
            let reused = match items {
                Some(_) => None,
                None => reuse_inspection(&inspect_request),
            };
            let mut inspected = match reused {
                Some(reused) => Ok(reused),
                None => inspect_document_with_tools(
                    &inspect_request,
                    items,
                    toolchain,
                    control,
                    network,
                ),
            };
            // Which sites keep a running stream from its beginning is yt-dlp's knowledge; where
            // it finds none, the stream is recorded from now on instead of failing.
            if inspected.is_err() && inspect_request.live_from_start && !control.stop_requested() {
                inspect_request.live_from_start = false;
                inspected = inspect_document_with_tools(
                    &inspect_request,
                    items,
                    toolchain,
                    control,
                    network,
                );
            }
            if let Some((run, bytes)) = &earlier {
                let over = match &inspected {
                    Ok((_, info)) => alone.is_some() && !info.is_live,
                    Err(error) => stream_is_over(error),
                };
                if over {
                    // A run from the beginning that reached the end ends by itself.
                    reconnects.ended_unseen = !reconnects.recorded || run.from_start;
                    return publish_recording(job, run, reconnects, progress).map(Some);
                }
                // What a playlist still offers is downloaded once its page can be reached again.
                let wait = |error: &anyhow::Error| {
                    alone.is_some() || control.finish_requested() || source_is_gone(error)
                };
                if inspected.as_ref().err().is_some_and(wait) && !control.stop_requested() {
                    reconnects.wait(Duration::ZERO, control, progress, *bytes);
                    return Ok(None);
                }
            }
            let (inspection, info) = inspected.map_err(|error| {
                let phase = if media_manifest_url(&request.url) {
                    "ana liste"
                } else {
                    "keşif"
                };
                failed_in_stage(error, phase)
            })?;
            let from_start = from_start_formats(&inspection);
            let selector = format_selector(request, &info)?;
            let failure_stages =
                DownloadFailureStages::from_inspection(&inspection, request, &selector);
            let capture =
                capture_media_source(request, &inspection, &info, &selector, control, network)?;
            if request.playlist {
                entries = entry_infos(&inspection);
                ids = entry_ids(&inspection);
            }
            let tags = tags_of(request, &inspection);
            let mut live_run = (info.is_live || earlier.is_some())
                .then(|| LiveRun::new(&info, from_start, &inspection, request.playlist));
            if let Some(run) = &mut live_run {
                run.keep_tags(&tags)?;
            }
            (
                info,
                capture,
                selector,
                failure_stages,
                from_start,
                live_run,
                tags,
            )
        };
    if info.duration_tolerance.is_none() && !request.playlist {
        info.duration_tolerance = source_capture
            .pinned
            .as_ref()
            .and_then(pinned_hls_duration_tolerance);
    }
    if let Some(pinned) = source_capture.pinned.as_ref().filter(|_| !request.playlist) {
        (info.declared_video_durations, info.declared_audio_durations) =
            pinned_hls_declared_durations(pinned);
        info.declared_rounding = pinned_hls_rounding(pinned);
    }
    validate_track_selection(request, &info)?;
    validate_container_selection(request, &info)?;
    let live = info.is_live;
    if live {
        control.mark_live();
        crate::logging::record_job(
            job_id,
            crate::logging::Event::warn("download.live").detail(format!(
                "{} live stream recording",
                crate::error_codes::MED_009
            )),
        );
    } else {
        control.unmark_live();
    }
    // A live source has no end the app can predict: say so on every progress update instead of
    // the plain "Downloading media" that would read as a stuck download.
    let mut report = |mut update: TransferProgress| {
        update.downloaded = update.downloaded.saturating_add(earlier_bytes);
        if live && update.phase == crate::i18n::ui("Medya indiriliyor", "Downloading media") {
            let from_now = request.live_from_start && !from_start;
            update.phase = if from_now {
                crate::i18n::ui(
                    "Site yayının başını sunmuyor; canlı yayın şu andan itibaren kaydediliyor",
                    "The site does not offer the stream's beginning; recording it from now on",
                )
            } else {
                crate::i18n::ui(
                    "Canlı yayın kaydediliyor; yayın bitene kadar sürer",
                    "Recording a live stream; it runs until the stream ends",
                )
            }
            .into();
            update.phase_name = if from_now {
                "recording a live stream from now on"
            } else {
                "recording a live stream"
            };
        }
        progress(update);
    };
    let progress: &mut dyn FnMut(TransferProgress) = &mut report;
    let yt_dlp = &toolchain.yt_dlp;
    let deno = &toolchain.deno;
    let ffmpeg = &toolchain.ffmpeg;

    let conversion = audio_conversion(request)?;
    let output_plan = OutputPlan::new(output, request, source_capture.evidence.as_ref())?;
    if let Some(parent) = output_plan.template.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Some(pinned) = source_capture.pinned.as_ref() {
        output_plan.install_pinned_source(pinned)?;
    }
    if request.playlist {
        follow_entries(&output_plan.workspace, &entries, &ids)?;
    }
    let ended = match (&mut live_run, &earlier) {
        (Some(run), Some((last, _))) if request.playlist => {
            last.adopt(&output_plan.workspace, true)?;
            run.end_recordings(&output_plan.workspace)?
        }
        (None, None) => {
            LiveRun::forget(&output_plan.workspace);
            BTreeSet::new()
        }
        _ => BTreeSet::new(),
    };
    if request.playlist && was_live && failure_stages.fragmented {
        keep_unexplained_parts(&output_plan.workspace)?;
    }
    let items = if ended.is_empty() {
        items.map(str::to_owned)
    } else {
        Some(item_list(
            entries.keys().filter(|number| !ended.contains(*number)),
        ))
    };
    let nothing_left = !ended.is_empty() && items.as_deref() == Some("");
    let source_info = if source_capture.pinned.is_some() {
        Some(SourceInfoLease::from_pinned_workspace(
            &output_plan.workspace,
        )?)
    } else if let Some(inspection) = source_capture.fallback_inspection.as_ref() {
        Some(SourceInfoLease::from_inspection(inspection)?)
    } else {
        None
    };

    // The address the tool is started with when no analysis is loaded into it: the analysed one.
    let source_url = info.analysed_url.as_deref().unwrap_or(&request.url);
    let mut secrets = SensitiveInputs::create_for_download(
        source_url,
        &request.headers,
        effective_referer,
        request.page_url.as_deref(),
        &request.session_cookies,
        source_info.is_none(),
    )?;
    let plugins = plugin_lease();
    let mut base_args = common_args(
        deno,
        ffmpeg,
        plugin_folder(plugins.as_ref()),
        request.playlist,
    );
    if let Some(items) = items {
        base_args.extend(["--playlist-items".into(), items]);
    }
    // Retain the tool's request trace only in bounded, redacted failure output so
    // an HTTP status can be tied to the selected media graph node.
    base_args.push("--verbose".into());
    if from_start {
        base_args.push("--live-from-start".into());
    }
    if live {
        // FFmpeg records a live DASH stream into a plain MP4, whose index is written only when
        // FFmpeg ends on its own, and finishing a recording stops it by force: fragments keep
        // what was recorded readable. Keyframes cut fragments only in a video track, so a
        // recording without video is cut every 5 s instead. Live HLS is recorded as MPEG-TS,
        // which ignores these options. A forced stop also loses what FFmpeg has not written yet,
        // up to 256 KiB, which is 16 s of a radio stream: it writes each packet at once.
        base_args.extend([
            "--downloader-args".into(),
            "ffmpeg_o:-movflags +frag_keyframe+empty_moov -frag_duration 5000000 -flush_packets 1"
                .into(),
        ]);
    }
    if let Some(source_info) = &source_info {
        base_args.extend(load_info_args(
            &source_info.info_path,
            source_capture.pinned.is_some(),
        ));
    }
    base_args.extend([
        "--continue".into(),
        "--part".into(),
        "--no-overwrites".into(),
        "--no-keep-video".into(),
        // 20 fragment retries: a transient tunnel/503 error must not kill a multi-GB VOD. Sleeps
        // are capped at 15s so a permanently unavailable fragment surfaces within minutes while
        // the backoff still bounds retry pressure toward signed origins.
        "--fragment-retries".into(),
        "20".into(),
        // They prove how far a stream is written, and `FragmentRecord` deletes them.
        "--keep-fragments".into(),
        "--retry-sleep".into(),
        "fragment:exp=1:15".into(),
        "--retry-sleep".into(),
        "http:exp=1:15".into(),
        "--retries".into(),
        "3".into(),
        "--file-access-retries".into(),
        "3".into(),
        "--windows-filenames".into(),
        "--no-allow-unplayable-formats".into(),
    ]);
    // Never accept a hole in a finished stream: without this yt-dlp writes the stream with the
    // missing fragment. A live recording goes on behind it instead, because nothing brings back
    // what the stream has moved past.
    if !live {
        base_args.push("--abort-on-unavailable-fragments".into());
    }
    base_args.extend(marker_args());
    let manifests = source_info
        .as_ref()
        .filter(|_| source_capture.pinned.is_some());
    base_args.extend(tool_format_options(
        manifests.map(|lease| lease.root.as_path()),
    ));
    base_args.extend([
        "--format".into(),
        selector,
        "--output".into(),
        output_plan.template.to_string_lossy().into_owned(),
    ]);

    // Fragment connections beyond the governor's per-host bound only churn
    // proxy 503s without adding throughput: the effective parallelism was
    // always min(requested, per_host_limit). Ask for exactly that so the
    // child never fights its own proxy for tunnel slots.
    // Fragment parallelism is appended per attempt: each retry after a lost fragment halves it.
    if request.kind != DownloadKind::Audio {
        if let Some(container) = request.container.as_deref() {
            base_args.extend([
                "--merge-output-format".into(),
                container.into(),
                "--remux-video".into(),
                container.into(),
            ]);
        }
    }
    if !request.audio_tracks.is_empty() {
        base_args.push("--audio-multistreams".into());
    }
    // The runs of a live recording are converted once they are joined.
    if request.kind == DownloadKind::Audio && !live {
        base_args.extend([
            "--extract-audio".into(),
            "--audio-format".into(),
            conversion.unwrap_or("best").into(),
        ]);
        // yt-dlp's default MP3 quality is VBR 5 (about 130 kbps); the best source audio is kept
        // at V0. Other conversions take no VBR scale.
        if conversion == Some("mp3") {
            base_args.extend(["--audio-quality".into(), "0".into()]);
        }
    }
    if !request.subtitle_tracks.is_empty() {
        let manual = request.subtitle_tracks.iter().any(|track| !track.automatic);
        let automatic = request.subtitle_tracks.iter().any(|track| track.automatic);
        base_args.push(
            if manual {
                "--write-subs"
            } else {
                "--no-write-subs"
            }
            .into(),
        );
        base_args.push(
            if automatic {
                "--write-auto-subs"
            } else {
                "--no-write-auto-subs"
            }
            .into(),
        );
        let languages = request
            .subtitle_tracks
            .iter()
            .map(|track| track.language.as_str())
            .collect::<Vec<_>>()
            .join(",");
        base_args.extend(["--sub-langs".into(), languages, "--embed-subs".into()]);
    } else if !request.subtitle_languages.is_empty() {
        let languages = validate_subtitle_languages(&request.subtitle_languages)?;
        base_args.push(
            if request.subtitle_mode.as_deref() == Some("automatic") {
                "--no-write-subs"
            } else {
                "--write-subs"
            }
            .into(),
        );
        base_args.push(
            if request.subtitle_mode.as_deref() == Some("manual") {
                "--no-write-auto-subs"
            } else {
                "--write-auto-subs"
            }
            .into(),
        );
        base_args.extend(["--sub-langs".into(), languages]);
        if request.kind != DownloadKind::Audio {
            base_args.push("--embed-subs".into());
        }
    }

    // A finished HLS source with separate video and audio playlists, or the one playlist of an
    // audio download, downloads in the app; every other source goes through yt-dlp below.
    let native = source_capture
        .pinned
        .as_ref()
        .filter(|_| !live)
        .and_then(|pinned| native_hls::native_streams(pinned, request));
    let joined_here = native.is_some();
    let mut native_output = match native {
        Some(streams) => {
            crate::logging::record_job(
                job_id,
                crate::logging::Event::info("download.native_hls").detail(format!(
                    "streams={}",
                    streams
                        .iter()
                        .map(native_hls::NativeStream::summary)
                        .collect::<Vec<_>>()
                        .join(" ")
                )),
            );
            Some(native_hls::download_streams(
                &streams,
                &output_plan.workspace,
                request,
                toolchain,
                control,
                network,
                progress,
            )?)
        }
        None => {
            ensure_helpers_startable(deno, ffmpeg, &toolchain.ffprobe)?;
            if !live {
                complete_finished_files(job, &output_plan)?;
            }
            None
        }
    };
    let mut completed_files = HashSet::new();
    let mut last_path = None;
    // An entry of a playlist that gets a 403 behind a finished one is not asked for as the next
    // client, so the first run is already the one whose extractor impersonates a client.
    let clients = match clients_for(&request.headers) {
        [Client::Named, others @ ..] if request.playlist => others,
        clients => clients,
    };
    let mut impersonates = false;
    let mut fragment_restarts = 0u32;
    let mut stall_restarts = 0u32;
    let mut errors = Vec::new();
    loop {
        if nothing_left {
            break;
        }
        if let Some(path) = native_output.take() {
            completed_files.insert(path.clone());
            last_path = Some(path);
            break;
        }
        if control.is_cancelled() {
            bail!(crate::i18n::ui(
                "İndirme iptal edildi",
                "The download was cancelled"
            ));
        }
        if control.is_paused() {
            bail!(crate::i18n::ui(
                "İndirme duraklatıldı",
                "The download was paused"
            ));
        }
        let client = clients[reconnects.refused_clients];
        let may_change_client = reconnects.refused_clients + 1 < clients.len();
        let mut args = with_client(&base_args, client);
        if client == Client::Impersonated && !std::mem::replace(&mut impersonates, true) {
            secrets.impersonate();
            if let Some(source_info) = &source_info {
                forget_analysis_browser(&source_info.info_path, &request.headers)?;
            }
        }
        args.extend([
            "--concurrent-fragments".into(),
            fragment_concurrency(
                request.connections,
                network.per_host_limit(),
                fragment_restarts,
            ),
        ]);
        progress(TransferProgress {
            ranges: None,
            resumable: None,
            processing: false,
            downloaded: completed_file_bytes(&completed_files),
            total: None,
            speed: 0,
            eta: None,
            phase_name: "downloading media",
            phase: crate::i18n::ui("Medya indiriliyor", "Downloading media").into(),
        });

        // Files finished before this attempt are known good; of the attempt's own files only the
        // streams the tool finished survive a lost fragment.
        let known_good = completed_files.clone();
        verify_workspace(&output_plan.workspace, &output_plan.owner)?;
        if let Some(run) = &mut live_run {
            run.start(&output_plan.workspace, request.playlist)?;
            reconnects.recorded = true;
        }
        let mut fragments = FragmentRecord::open(&output_plan.workspace, live);
        fragments
            .in_one_piece
            .clone_from(&failure_stages.in_one_piece);
        let discarded =
            fragments.settle(source_capture.pinned.is_some(), failure_stages.fragmented)?;
        if discarded.0 > 0 {
            crate::logging::record_job(
                job_id,
                crate::logging::Event::warn("download.fragment_restart_discard").detail(format!(
                    "discarded files={} bytes={}",
                    discarded.0, discarded.1
                )),
            );
        }
        require_plugins(plugins.as_ref())?;
        let mut running = RunningDownload::spawn_ytdlp(
            yt_dlp,
            &args,
            &mut secrets.config,
            &mut secrets.redactions,
            control,
            network,
            live,
        )?;
        running.fragments = Some(fragments);
        if reconnects.relisted < RELISTINGS {
            running.entries = ids.clone();
        }
        let mut live_gauge = live.then(|| LiveRecordingGauge::new(&output_plan.workspace));
        let outcome = monitor_download(
            &mut running,
            control,
            progress,
            &mut completed_files,
            &mut last_path,
            live_gauge.as_mut(),
        )?;
        secrets.redact_jar();
        if let Some(fragments) = &running.fragments {
            reconnects.skipped.extend(fragments.skipped());
        }
        // Only a new analysis tells whether the stream of a live run that ended is over. A run
        // from the beginning ends by itself once the site says so.
        let may_go_on = match &outcome {
            MonitorOutcome::Stalled => true,
            MonitorOutcome::Exited(status) => !from_start || !status.success(),
            _ => false,
        };
        if let Some(run) = live_run.as_ref().filter(|_| may_go_on && !request.playlist) {
            let bytes = recorded_bytes(&output_plan.workspace, false);
            let stderr = running.stderr_text();
            let refused = bytes == earlier_bytes && may_change_client && is_forbidden(&stderr);
            if bytes > 0 && !refused {
                let visible = non_debug_lines(&stderr);
                let lines = visible.lines().collect::<Vec<_>>();
                crate::logging::record_job(
                    job_id,
                    crate::logging::Event::warn("download.live_run_ended").detail(useful_error(
                        &lines[lines.len().saturating_sub(12)..].join("\n"),
                        &secrets.redactions,
                    )),
                );
                let steady =
                    !from_start || outgrew_earlier_runs(&output_plan.workspace, request, run);
                let recorded = live_gauge
                    .filter(|_| steady)
                    .map_or(Duration::ZERO, |gauge| gauge.recorded_for());
                let bytes = bytes.saturating_sub(earlier_bytes);
                reconnects.wait(recorded, control, progress, bytes);
                return Ok(None);
            }
        }
        match outcome {
            MonitorOutcome::Stalled => {
                stall_restarts = stall_restarts.saturating_add(1);
                if stall_restarts > STALL_RESTARTS {
                    crate::bail_code!(crate::error_codes::TRF_001);
                }
                progress(TransferProgress {
                    ranges: None,
                    resumable: None,
                    phase_name: "reconnecting after a stall",
                    phase: crate::i18n::ui_format!(
                        "Aktarım ilerlemedi; bağlantı yenileniyor ({0}).",
                        "The transfer stalled; reconnecting ({0}).",
                        stall_restarts
                    ),
                    ..TransferProgress::default()
                });
                continue;
            }
            MonitorOutcome::Paused => crate::bail_code!(crate::error_codes::TRF_009),
            MonitorOutcome::Cancelled => crate::bail_code!(crate::error_codes::TRF_008),
            MonitorOutcome::Finished => break,
            MonitorOutcome::Relisted => {
                reconnects.relisted += 1;
                return Ok(None);
            }
            MonitorOutcome::Exited(status) => {
                if status.success() {
                    if let Some(error) = running.input_error.take() {
                        return Err(error).context(crate::i18n::ui(
                            "Medya isteği gönderilemedi",
                            "Could not send the media request",
                        ));
                    }
                }
                let mut stderr = running.stderr_text();
                // A loaded analysis gives the same addresses to every run, so a refusal is final.
                let refusal = refused_fragment(&stderr)
                    .filter(|_| source_info.is_some() && !status.success())
                    .map(|answer| format!("\nERROR: {answer}"));
                if let Some(refusal) = &refusal {
                    stderr.push_str(refusal);
                }
                // A skipped fragment leaves a permanent hole. The segments of a recorded source are
                // cut back to what is known to be whole before the next run; of any other source
                // this attempt's unfinished files are discarded, so that the affected stream is
                // downloaded again.
                if !live && refusal.is_none() && fragment_loss(&stderr) {
                    // The tool's own account of the loss, which the restart below hides.
                    let visible = non_debug_lines(&stderr);
                    let lines = visible.lines().collect::<Vec<_>>();
                    crate::logging::record_job(
                        job_id,
                        crate::logging::Event::warn("download.fragment_loss_output").detail(
                            useful_error(
                                &lines[lines.len().saturating_sub(12)..].join("\n"),
                                &secrets.redactions,
                            ),
                        ),
                    );
                    let cut_back = source_capture.pinned.is_some();
                    let discarded = if cut_back {
                        (0, 0)
                    } else {
                        discard_attempt_outputs(
                            &output_plan,
                            &known_good,
                            &failure_stages.in_one_piece,
                        )?
                    };
                    if cut_back || discarded.0 > 0 {
                        fragment_restarts = fragment_restarts.saturating_add(1);
                        progress(TransferProgress {
                            ranges: None,
                            resumable: None,
                            phase_name: "restarting after a skipped fragment",
                            phase: if cut_back {
                                crate::i18n::ui_format!(
                                    "Aktarım ilerlemedi; bağlantı yenileniyor ({0}).",
                                    "The transfer stalled; reconnecting ({0}).",
                                    fragment_restarts
                                )
                            } else {
                                crate::i18n::ui_format!("Parça atlandı; atılan yarım dosyalar: {0} ({1:.1} MB). Akış baştan indiriliyor (deneme {2}, bağlantı sayısı: {3}).", "A fragment was skipped; unfinished files discarded: {0} ({1:.1} MB). The stream restarts (attempt {2}, connections: {3}).", discarded.0, discarded.1 as f64 / (1024.0 * 1024.0), fragment_restarts + 1, fragment_concurrency(request.connections, network.per_host_limit(), fragment_restarts))
                            },
                            ..TransferProgress::default()
                        });
                        crate::logging::record_job(
                            job_id,
                            crate::logging::Event::warn("download.fragment_skip").detail(format!(
                                "discarded files={} bytes={} attempt={}",
                                discarded.0, discarded.1, fragment_restarts
                            )),
                        );
                        if fragment_restarts <= FRAGMENT_RESTARTS {
                            continue;
                        }
                        if !request.playlist || completed_files.is_empty() {
                            crate::bail_code!(
                                crate::error_codes::TRF_011,
                                "{}",
                                crate::i18n::ui_format!("Kaynak parçaları tekrar tekrar düşürdü; akış {0} kez baştan indirildi ve bütünlük sağlanamadı. Kaynağı daha sonra yeniden deneyin.", "The source kept dropping fragments; the stream was restarted {0} times and integrity could not be ensured. Try the source again later.", fragment_restarts)
                            );
                        }
                    }
                }
                if !status.success() {
                    // The tool goes on behind an entry of a playlist that fails. What a failed
                    // connection cost is left to the next attempt, and what the source refuses
                    // stays out.
                    let recorded = live_run.is_some()
                        && recorded_bytes(&output_plan.workspace, request.playlist) > 0;
                    if request.playlist && (recorded || !completed_files.is_empty()) {
                        errors = tool_errors(&stderr, &secrets.redactions);
                        if !errors.iter().any(|error| connection_failed(error)) {
                            break;
                        }
                    }
                    let error = if network_media_failure(&stderr) {
                        failure_stages.annotate(&stderr)
                    } else {
                        stderr
                    };
                    // Retry the identical selection as the next client, preserving context and
                    // partial files. Only the last one impersonates a client for media requests.
                    if may_change_client && is_forbidden(&error) && completed_files.is_empty() {
                        reconnects.refused_clients += 1;
                        if clients[reconnects.refused_clients] == Client::Impersonated {
                            progress(TransferProgress {
                                ranges: None,
                                resumable: None,
                                phase_name: "retrying with a browser-compatible connection",
                                phase: crate::i18n::ui(
                                    "Sunucu 403 döndürdü; aynı kaynak tarayıcı uyumlu bağlantıyla bir kez deneniyor",
                                    "The server returned 403; retrying the same source once with a browser-compatible connection",
                                )
                                .into(),
                                ..TransferProgress::default()
                            });
                        }
                        continue;
                    }
                    let redacted = useful_error(&error, &secrets.redactions);
                    if format_unavailable(&redacted) {
                        crate::bail_code!(
                            crate::error_codes::MED_015,
                            "{}",
                            crate::i18n::ui_format!("Seçilen kalite indirme anında kaynağın listesinde yok; kaynak yenilenmiş olabilir. Kaynağı yeniden çözümleyip var olan bir kaliteyi seçin. {0}", "The selected quality was not in the source's list at download time; the source may have been refreshed. Analyze the source again and pick an available quality. {0}", available_qualities(&info))
                        );
                    }
                    crate::logging::record_job(
                        job_id,
                        crate::logging::Event::warn("download.failed_output").detail(redacted),
                    );
                    return Err(download_failure(
                        &non_debug_lines(&error),
                        request,
                        client == Client::Impersonated,
                        &secrets.redactions,
                    ));
                }
                break;
            }
        }
    }

    if request.playlist {
        // The tool knows nothing of the entries it finished before the list lost them.
        let recorded = live_run.as_ref().map(|run| run.entries.clone());
        let mut lost = finished_entries(&output_plan.workspace, &recorded.unwrap_or_default())?;
        lost.retain(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            !entries.contains_key(entry_of(&name))
        });
        completed_files.extend(lost);
    }
    let mut recording = Recording::default();
    if let Some(run) = &live_run {
        let bytes = recorded_bytes(&output_plan.workspace, request.playlist);
        control.mark_live();
        progress(processing_recording(bytes.saturating_sub(earlier_bytes)));
        recording = join_recording(job, &output_plan, run, &mut completed_files, &mut last_path)?;
        recording.warnings.extend(reconnects.warnings());
        let unknown = |number: &String| entries.get(number).is_none_or(Option::is_none);
        if ended.iter().any(unknown) {
            recording.warnings.push(source_gone());
        }
    }
    // The app's own downloader has every listed segment, so a hole there is the source's.
    let pinned = source_capture.pinned.as_ref().filter(|_| !request.playlist);
    let fragments = (failure_stages.fragmented && !live && !joined_here).then_some(pinned);
    let finished = Finished {
        files: completed_files,
        last: last_path,
        warnings: recording.warnings,
        names: recording.names,
        fragments,
        entries,
        recorded: live_run.map_or_else(BTreeSet::new, |run| run.entries),
        errors,
        tags,
    };
    publish_files(job, &output_plan, &info, finished).map(Some)
}

fn processing_recording(bytes: u64) -> TransferProgress {
    TransferProgress {
        downloaded: bytes,
        phase_name: "processing the live recording",
        phase: crate::i18n::ui(
            "Canlı kayıt bitirildi; kaydedilen kısım işleniyor",
            "Live recording finished; processing the recorded part",
        )
        .into(),
        processing: true,
        ..TransferProgress::default()
    }
}

/// Ends a recording that has no run to wait for: `run` was the last one.
fn publish_recording(
    job: &MediaJob,
    run: &LiveRun,
    reconnects: &Reconnects,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<TransferResult> {
    job.control.mark_live();
    let plan = OutputPlan::new(job.output, job.request, None)?;
    let playlist = job.request.playlist;
    let recorded = LiveRun::is_recorded(&plan.workspace);
    run.adopt(&plan.workspace, playlist)?;
    if playlist && !recorded {
        keep_unexplained_parts(&plan.workspace)?;
    }
    progress(processing_recording(recorded_bytes(
        &plan.workspace,
        playlist,
    )));
    let mut files = HashSet::new();
    let mut entries = Entries::new();
    if playlist {
        files.extend(finished_entries(&plan.workspace, &run.entries)?);
        let numbers = recorded_ids(&plan.workspace).into_keys();
        entries.extend(numbers.map(|number| (number, None)));
    }
    let mut last = None;
    let Recording {
        names,
        mut warnings,
    } = join_recording(job, &plan, run, &mut files, &mut last)?;
    warnings.extend(reconnects.warnings());
    let tags = run.kept_tags().unwrap_or_else(|error| {
        warnings.push(tags_left_out(job, &error));
        Tags::new()
    });
    let finished = Finished {
        files,
        last,
        warnings,
        names,
        entries,
        recorded: run.entries.clone(),
        tags,
        ..Finished::default()
    };
    publish_files(job, &plan, &run.info, finished)
}

/// Checks the finished files and moves the ones that pass to the job's destination. An entry of a
/// playlist that does not pass is left out as long as another one does. A recording is published in
/// any case, because it cannot be downloaded again, and so is an entry of which the source says
/// nothing any more.
fn publish_files(
    job: &MediaJob,
    plan: &OutputPlan,
    info: &MediaInfo,
    finished: Finished,
) -> Result<TransferResult> {
    let request = job.request;
    let mut warnings = finished.warnings;
    let mut passed = HashSet::new();
    let mut missing = finished.entries;
    let mut rejected = Vec::new();
    let mut unsubtitled = Vec::new();
    let mut unchecked = Vec::new();
    let mut doubtful = Vec::new();
    let published = published_output(job.output, request, info);
    let mut names = finished.names;
    if !request.playlist {
        let title = without_media_extension(&published);
        let title = title.file_name().unwrap_or_default().to_string_lossy();
        for name in names.values_mut() {
            if let Some(end) = name.strip_prefix("media") {
                *name = format!("{title}{end}");
            }
        }
    }
    let mut files = finished.files.into_iter().collect::<Vec<_>>();
    files.sort();
    for path in files {
        let file = plan.checked_output(&path)?;
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        // Only the names of playlist files start with the number of an entry.
        let number = match request.playlist {
            true => number_of(&name).to_owned(),
            false => String::new(),
        };
        // A run that the tool ended by itself is a file like any other, set aside or not.
        let raw = is_part(&name) || is_copy(&name);
        if raw && is_set_aside(&file) {
            missing.remove(&number);
            unchecked.extend(names.get(&path).cloned());
            passed.insert(path);
            continue;
        }
        let recorded = finished.recorded.contains(&number);
        // A recording is as long as it is, whatever the source offers by now.
        let as_recorded = |info: MediaInfo| MediaInfo {
            is_live: true,
            duration: None,
            ..info
        };
        let mut entry = missing.remove(&number).flatten();
        let unknown = request.playlist && entry.is_none();
        let mut own = None;
        if recorded {
            entry = entry.map(as_recorded);
            own = Some(as_recorded(info.clone()));
        }
        let info = own.as_ref().unwrap_or(info);
        let tags = finished.tags.get(&number);
        let checked = match &entry {
            Some(entry) => {
                let (asked, complete) = entry_request(request, entry);
                if !complete {
                    unsubtitled.push(number.clone());
                }
                check_file(job, &asked, entry, tags, &file, finished.fragments)
            }
            None => check_file(job, request, info, tags, &file, finished.fragments),
        };
        // What was added to a recording can fail for ever; what this computer keeps from the check
        // does not.
        let of_the_file = |error: &anyhow::Error| {
            let code = crate::error_codes::code_of(error);
            judges_the_content(error) || code == Some(crate::error_codes::TRF_002)
        };
        let finishing = job.control.finish_requested_by_user();
        let mut doubted = unknown;
        let checked = match checked {
            Err(error)
                if (finishing || recorded && of_the_file(&error))
                    && !disk_is_full(&error)
                    && !job.control.stop_requested() =>
            {
                doubted |= request.playlist;
                Check::Rejected(error)
            }
            checked => checked?,
        };
        match checked {
            Check::Passed(found) => {
                for warning in found {
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                }
                passed.insert(path);
            }
            Check::Rejected(error) if recorded => {
                warnings.push(crate::i18n::ui_format!(
                    "Kayıt denetimi geçemedi; bazı bölümleri hasarlı veya eksik olabilir: {0}",
                    "The recording did not pass the check; parts of it can be damaged or missing: {0}",
                    error
                ));
                passed.insert(path);
            }
            Check::Rejected(error) if doubted => {
                doubtful.push(format!("{} ({error})", number.trim_start_matches('0')));
                passed.insert(path);
            }
            Check::Rejected(error) if request.playlist => {
                fs::remove_file(&file)?;
                rejected.push((number, error));
            }
            Check::Rejected(error) => {
                discard_rejected(plan)?;
                return Err(error);
            }
        }
    }
    let mut left_out = name_entries(missing.keys(), &finished.errors);
    if passed.is_empty() && !rejected.is_empty() {
        return Err(rejected.swap_remove(0).1);
    }
    left_out.extend(
        rejected
            .iter()
            .map(|(number, error)| format!("{} ({error})", number.trim_start_matches('0'))),
    );
    if !left_out.is_empty() {
        warnings.push(crate::i18n::ui_format!(
            "Listenin şu öğeleri eksik: {0}",
            "These playlist items are missing: {0}",
            left_out.join(", ")
        ));
    }
    if !doubtful.is_empty() {
        warnings.push(crate::i18n::ui_format!(
            "Listenin şu öğeleri denetimi geçemedi, oldukları gibi kaydedildi: {0}",
            "These playlist items did not pass the check and were saved as they are: {0}",
            doubtful.join(", ")
        ));
    }
    if !unchecked.is_empty() {
        warnings.push(crate::i18n::ui_format!(
            "İşlenemeyen kayıt parçaları denetlenmeden, kaydedildikleri gibi bırakıldı: {0}",
            "Parts of the recording that could not be processed were saved as they were recorded, without a check: {0}",
            unchecked.join(", ")
        ));
    }
    let kept = kept_parts(&plan.workspace);
    if !kept.is_empty() {
        warnings.push(crate::i18n::ui_format!(
            "Bu yarım dosyalar önceki bir sürümün canlı kaydı olabilir, oldukları gibi kaydedildi: {0}",
            "These unfinished files can be live recordings of an earlier version and were saved as they are: {0}",
            kept.join(", ")
        ));
    }
    if !unsubtitled.is_empty() {
        warnings.push(crate::i18n::ui_format!(
            "Listenin şu öğelerinde seçilen altyazıların tümü yok: {0}",
            "These playlist items do not have all chosen subtitles: {0}",
            name_entries(unsubtitled.iter(), &[]).join(", ")
        ));
    }
    let folder = request.playlist || names.len() > 1 || plan.has_ready_files();
    let result_path = plan.publish(
        &published,
        folder,
        &passed,
        &names,
        finished.last.as_deref(),
    )?;
    let bytes = path_bytes(&result_path)?;
    Ok(TransferResult {
        path: result_path,
        bytes,
        warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
    })
}

/// What the check of a finished file found.
enum Check {
    /// The file is what was asked for; the texts say what the user has to know of it.
    Passed(Vec<String>),
    /// The file holds something else, or not all of it.
    Rejected(anyhow::Error),
}

/// Adds what the request asks for beside the download to `file` and checks it. An error means that
/// the check could not be made and says nothing of the file.
///
/// A tool that this computer keeps from its work can fail as it does on a damaged file. A check
/// that fails is therefore repeated, and the file is called bad only if it does not pass either
/// time and all of it can be read.
fn check_file(
    job: &MediaJob,
    request: &AddRequest,
    info: &MediaInfo,
    tags: Option<&SourceTags>,
    file: &Path,
    fragments: Option<Option<&PinnedMediaSource>>,
) -> Result<Check> {
    let check = || check_once(job, request, info, tags, file, fragments);
    let could_not_check =
        |error: &anyhow::Error| error.chain().any(|cause| cause.is::<std::io::Error>());
    let mut found = check();
    let bad = matches!(found, Ok(Check::Rejected(_)));
    let repeat = bad || found.as_ref().err().is_some_and(could_not_check);
    if repeat && !job.control.stop_requested() {
        found = check();
    }
    match found {
        Ok(Check::Rejected(error)) if bad && !job.control.stop_requested() => {
            read_through(file)?;
            Ok(Check::Rejected(error))
        }
        Ok(Check::Rejected(error)) => Err(error),
        found => found,
    }
}

/// One check of `file`. A file that does not pass with `tags` is checked as it was downloaded, and
/// published without them if it passes.
fn check_once(
    job: &MediaJob,
    request: &AddRequest,
    info: &MediaInfo,
    tags: Option<&SourceTags>,
    file: &Path,
    fragments: Option<Option<&PinnedMediaSource>>,
) -> Result<Check> {
    let MediaJob {
        toolchain,
        control,
        network,
        ..
    } = *job;
    let is = |error: &anyhow::Error, code| crate::error_codes::code_of(error) == Some(code);
    let judged = |found: Result<Vec<String>>| match found {
        Ok(found) => Ok(Check::Passed(found)),
        Err(error) if judges_the_content(&error) => Ok(Check::Rejected(error)),
        Err(error) => Err(error),
    };
    let verify =
        |request: &AddRequest| verify_media_output(file, request, info, toolchain, control);
    let without_labels = |asked: &mut AddRequest| {
        asked.audio_language = None;
        for track in &mut asked.audio_tracks {
            track.language = None;
        }
    };
    let check = |additions: Option<&Additions>| -> Result<Check> {
        let mut asked = request.clone();
        let mut label = None;
        let (error, of_download) = loop {
            let processed = postprocess_selected_streams(
                file, &asked, info, additions, toolchain, control, network,
            );
            let (found, of_download) = match processed {
                Ok(Processed::Unneeded) => (verify(&asked), true),
                Ok(Processed::Output(found)) => (found, false),
                Ok(Processed::WrongDownload(error)) => (Err(error), true),
                // A copy that fails can have met damage in the download.
                Err(error) if is(&error, crate::error_codes::TRF_002) => (Err(error), false),
                Err(error) => return Err(error),
            };
            match found {
                Ok(mut found) => {
                    found.extend(label);
                    return Ok(Check::Passed(found));
                }
                // Only the label of the chosen audio is missing: the file is of use without it.
                Err(error) if label.is_none() && is(&error, crate::error_codes::MED_016) => {
                    without_labels(&mut asked);
                    label = Some(error.to_string());
                }
                Err(error) => break (error, of_download),
            }
        };
        if of_download {
            return judged(Err(error));
        }
        // What was made of the download is wrong, which need not be the fault of the download.
        without_labels(&mut asked);
        asked.external_subtitles.clear();
        match judged(verify(&asked))? {
            Check::Passed(_) => Err(error),
            rejected => Ok(rejected),
        }
    };
    let check_tagged = |tags: &SourceTags| -> Result<Option<Check>> {
        let Some(additions) = Additions::prepare(job, file, tags)? else {
            return Ok(None);
        };
        Ok(Some(match check(Some(&additions))? {
            Check::Passed(mut found) => {
                found.extend(additions.warning.clone());
                Check::Passed(found)
            }
            rejected => rejected,
        }))
    };
    let checked = match tags.and_then(|tags| check_tagged(tags).transpose()) {
        None => check(None)?,
        Some(Ok(Check::Passed(found))) => Check::Passed(found),
        Some(Ok(Check::Rejected(error)) | Err(error)) if control.stop_requested() => {
            return Err(error);
        }
        Some(Ok(Check::Rejected(error)) | Err(error)) => match check(None)? {
            Check::Passed(mut found) => {
                found.push(tags_left_out(job, &error));
                Check::Passed(found)
            }
            rejected => rejected,
        },
    };
    match (checked, fragments) {
        (Check::Passed(mut found), Some(pinned)) => {
            let segments = verify_segments_present(file, pinned, toolchain, control);
            Ok(match judged(segments)? {
                Check::Passed(more) => {
                    found.extend(more);
                    Check::Passed(found)
                }
                rejected => rejected,
            })
        }
        (checked, _) => Ok(checked),
    }
}

/// Whether the error of a check says something of the file, and not that a tool could not be
/// started, ran out of time or gave no readable answer.
fn judges_the_content(error: &anyhow::Error) -> bool {
    let answered = error
        .chain()
        .all(|cause| !cause.is::<std::io::Error>() && !cause.is::<serde_json::Error>());
    let code = crate::error_codes::code_of(error);
    answered && code.is_none_or(|code| code == crate::error_codes::TRF_012)
}

pub(crate) fn verify_external_result(
    paths: &AppPaths,
    request: &AddRequest,
    path: &Path,
    streams: &[crate::browser_transfer::StreamFile],
    source_duration: Option<f64>,
    full_verification: bool,
) -> Result<u64> {
    if !path.is_file() {
        bail!(crate::i18n::ui(
            "Doğrulanacak tarayıcı medya çıktısı bulunamadı",
            "The browser media output to verify was not found"
        ));
    }
    validate_options(request)?;
    let control = TransferControl::default();
    let toolchain = tools::verified_toolchain(paths, &control)?;
    // The source may be accessible only inside the authorized browser document.
    // Stream identities/languages were matched there and checked by the muxer;
    // verify the local result without fetching the manifest from another engine.
    let info = MediaInfo {
        duration: source_duration,
        formats: streams
            .iter()
            .filter_map(|stream| {
                Some(MediaFormat {
                    id: stream.format_id.clone()?,
                    video_codec: (stream.role == "audio").then(|| "none".into()),
                    audio_codec: (stream.role == "video").then(|| "none".into()),
                    language: stream.language.clone(),
                    ..MediaFormat::default()
                })
            })
            .collect(),
        ..MediaInfo::default()
    };
    let mut verification_request = request.clone();
    verification_request.full_verification = full_verification;
    verify_media_output(path, &verification_request, &info, &toolchain, &control)?;
    path_bytes(path)
}

pub(crate) fn mux_browser_streams(
    paths: &AppPaths,
    request: &AddRequest,
    streams: &[crate::browser_transfer::StreamFile],
    output: &Path,
    control: &TransferControl,
) -> Result<()> {
    validate_options(request)?;
    if output.exists() {
        bail!(crate::i18n::ui(
            "Tarayıcı medya hedefi zaten var; mevcut kullanıcı dosyasının üzerine yazılmadı",
            "The browser media target already exists; the existing user file was not overwritten"
        ));
    }
    for stream in streams {
        if !stream.path.is_file() {
            bail!(crate::i18n::ui(
                "Tarayıcı medya akışı çalışma dosyasında bulunamadı",
                "The browser media stream was not found in the working file"
            ));
        }
        if !matches!(stream.role.as_str(), "video" | "audio" | "subtitle") {
            bail!(crate::i18n::ui(
                "Tarayıcı bilinmeyen bir medya akışı rolü gönderdi",
                "The browser sent an unknown media stream role"
            ));
        }
    }
    let videos = streams
        .iter()
        .filter(|stream| stream.role == "video")
        .collect::<Vec<_>>();
    let audios = streams
        .iter()
        .filter(|stream| stream.role == "audio")
        .collect::<Vec<_>>();
    let subtitles = streams
        .iter()
        .filter(|stream| stream.role == "subtitle")
        .collect::<Vec<_>>();
    if request.kind != DownloadKind::Audio && videos.len() != 1 {
        bail!(crate::i18n::ui(
            "Tarayıcı aktarımında tam bir seçili görüntü akışı bulunamadı",
            "The browser transfer does not contain exactly one selected video stream"
        ));
    }
    if request.kind == DownloadKind::Audio && !videos.is_empty() {
        bail!(crate::i18n::ui(
            "Tarayıcı yalnız ses aktarımında görüntü akışı gönderdi",
            "The browser sent a video stream in an audio-only transfer"
        ));
    }
    let expected_audio = if !request.audio_tracks.is_empty() {
        request.audio_tracks.len()
    } else if request.audio_format_id.is_some()
        || request.audio_language.is_some()
        || request.kind == DownloadKind::Audio
        || request.expected_audio == Some(true)
    {
        1
    } else {
        audios.len()
    };
    if audios.len() != expected_audio {
        bail!(crate::i18n::ui(
            "Tarayıcı aktarımında seçilen ses akışlarının tamamı bulunamadı",
            "Not all selected audio streams were found in the browser transfer"
        ));
    }
    for (index, stream) in audios.iter().enumerate() {
        let expected_id = request
            .audio_tracks
            .get(index)
            .map(|selection| selection.id.as_str())
            .or(request.audio_format_id.as_deref());
        if expected_id.is_some() && stream.format_id.as_deref() != expected_id {
            bail!(crate::i18n::ui(
                "Tarayıcı ses akışı seçilen format kimliğiyle eşleşmiyor",
                "The browser audio stream does not match the selected format id"
            ));
        }
        let expected_language = request
            .audio_tracks
            .get(index)
            .and_then(|selection| selection.language.as_deref())
            .or(request.audio_language.as_deref());
        if expected_language.is_some()
            && stream.language.as_deref().is_none_or(|actual| {
                language_key(actual) != language_key(expected_language.unwrap())
            })
        {
            bail!(crate::i18n::ui(
                "Tarayıcı ses akışı seçilen dille eşleşmiyor",
                "The browser audio stream does not match the selected language"
            ));
        }
    }
    if let Some(id) = &request.video_format_id {
        let video = videos.first().context(crate::i18n::ui(
            "Tarayıcı aktarımında seçilen görüntü akışı bulunamadı",
            "The selected video stream was not found in the browser transfer",
        ))?;
        if video.format_id.as_deref() != Some(id.as_str()) {
            bail!(crate::i18n::ui(
                "Tarayıcı görüntü akışı seçilen format kimliğiyle eşleşmiyor",
                "The browser video stream does not match the selected format id"
            ));
        }
    }
    let expected_subtitles = if !request.external_subtitles.is_empty() {
        request.external_subtitles.len()
    } else if !request.subtitle_tracks.is_empty() {
        request.subtitle_tracks.len()
    } else {
        request.subtitle_languages.len()
    };
    if subtitles.len() != expected_subtitles {
        bail!(crate::i18n::ui(
            "Tarayıcı aktarımında seçilen altyazı akışlarının tamamı bulunamadı",
            "Not all selected subtitle streams were found in the browser transfer"
        ));
    }

    let tools = tools::verified_toolchain(paths, control)?;
    let parent = output.parent().context(crate::i18n::ui(
        "Tarayıcı medya hedef klasörü eksik",
        "The browser media target folder is missing",
    ))?;
    fs::create_dir_all(parent)?;
    for subtitle in &subtitles {
        if let Ok(text) = fs::read_to_string(&subtitle.path) {
            if let Some(playable) = without_unmuxable_cues(&text) {
                fs::write(&subtitle.path, playable)?;
            }
        }
    }
    let staged = parent.join(format!(".browser-mux-{}.tmp", uuid::Uuid::new_v4()));
    let bytes = streams
        .iter()
        .filter_map(|stream| fs::metadata(&stream.path).ok())
        .map(|meta| meta.len())
        .sum();
    if let Some(reason) = merge_streams(
        request,
        streams,
        &staged,
        copy_timeout(bytes),
        &tools,
        control,
    )? {
        crate::bail_code!(
            crate::error_codes::TRF_002,
            "{}",
            crate::i18n::ui_format!(
                "Tarayıcı medya akışları kayıpsız birleştirilemedi: {0}",
                "The browser media streams could not be merged losslessly: {0}",
                reason
            )
        );
    }
    if let Err(error) = fs::rename(&staged, output) {
        let _ = fs::remove_file(&staged);
        return Err(error).context(crate::i18n::ui(
            "Tarayıcı medya çıktısı hedefe alınamadı",
            "Could not move the browser media output to its target",
        ));
    }
    Ok(())
}

/// Moves the one file the browser relayed to `output`. A media job's file holds what the page
/// served, such as the MPEG-TS segments of an HLS playlist, whatever container the job's name
/// promises, so it is copied into that container without re-encoding where it differs. A raw file
/// job keeps its bytes.
pub(crate) fn place_browser_file(
    paths: &AppPaths,
    request: &AddRequest,
    source: &Path,
    output: &Path,
    control: &TransferControl,
) -> Result<()> {
    let extension = output
        .extension()
        .and_then(|extension| extension.to_str())
        .filter(|_| matches!(request.kind, DownloadKind::Video | DownloadKind::Audio));
    let Some(extension) = extension else {
        fs::rename(source, output)?;
        return Ok(());
    };
    let tools = tools::verified_toolchain(paths, control)?;
    remux_into_container(&tools, source, output, extension, control)
}

/// Completes the files the tool finished downloading and was stopped converting. It takes a file
/// that has the name of its result for done, whatever the file holds: the segments of an HLS
/// stream as they were joined, or a conversion that was cut off beside the download it reads.
fn complete_finished_files(job: &MediaJob, plan: &OutputPlan) -> Result<()> {
    const AUDIO: [&str; 6] = ["mp3", "m4a", "opus", "ogg", "flac", "aac"];
    let request = job.request;
    let mut files = recorded_files(&plan.workspace, request.playlist)?;
    // A recording is completed when its runs are joined.
    let recorded = LiveRun::recorded_entries(&plan.workspace);
    files.retain(|name| !name.ends_with(".part") && !recorded.contains(entry_of(name)));
    let conversion = audio_conversion(request)?;
    let is_result = |extension: &str| match (request.kind == DownloadKind::Audio, conversion) {
        (true, Some(target)) => extension == target,
        (true, None) => AUDIO.contains(&extension),
        (false, _) => request.container.as_deref() == Some(extension),
    };
    // The tool deletes what it converts once the result is complete.
    let cut_off = |name: &String| {
        name.rsplit_once('.').is_some_and(|(stem, extension)| {
            is_result(extension)
                && files
                    .iter()
                    .filter_map(|other| other.rsplit_once('.'))
                    .any(|(other, source)| other == stem && !is_result(source))
        })
    };
    let (unfinished, finished): (Vec<_>, Vec<_>) = files.iter().partition(|name| cut_off(name));
    for name in unfinished {
        fs::remove_file(plan.workspace.join(name))?;
    }
    for name in finished {
        let path = plan.workspace.join(name);
        let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
        let repair = || remux_into_container(job.toolchain, &path, &path, extension, job.control);
        let refused = |error: &anyhow::Error| {
            !job.control.stop_requested()
                && crate::error_codes::code_of(error) == Some(crate::error_codes::TRF_002)
        };
        let repaired = match repair() {
            Err(error) if refused(&error) => repair(),
            repaired => repaired,
        };
        if let Err(error) = repaired {
            if !refused(&error) {
                return Err(error);
            }
            // What cannot be repaired, though all of it can be read, is downloaded again.
            read_through(&path)?;
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Puts `source` at `output`, which can be the same path, in the container `extension` names: a
/// file already in it is renamed, any other is copied into it by FFmpeg. Whatever stops the copy,
/// the file FFmpeg was writing does not stay behind.
fn remux_into_container(
    tools: &tools::VerifiedTools,
    source: &Path,
    output: &Path,
    extension: &str,
    control: &TransferControl,
) -> Result<()> {
    let probed = run_capture(
        &tools.ffprobe,
        &[
            "-v".into(),
            "error".into(),
            "-protocol_whitelist".into(),
            "file,pipe".into(),
            "-show_entries".into(),
            "format=format_name".into(),
            "-of".into(),
            "default=nw=1:nk=1".into(),
            source.to_string_lossy().into_owned(),
        ],
        b"",
        Duration::from_secs(60),
        control,
    )?;
    if let Some(reason) = machine_failure(&probed) {
        return Err(unchecked(&reason));
    }
    let format_name = String::from_utf8_lossy(&probed.stdout);
    // A file ffprobe cannot read is left for the verification to report.
    if !probed.status.success() || container_matches_extension(format_name.trim(), extension) {
        if source != output {
            fs::rename(source, output)?;
        }
        return Ok(());
    }
    let bytes = fs::metadata(source)?.len();
    require_space(output, bytes)?;
    let parent = output.parent().context(crate::i18n::ui(
        "Tarayıcı medya hedef klasörü eksik",
        "The browser media target folder is missing",
    ))?;
    // The extension picks the muxer.
    let staged = parent.join(format!(".browser-mux-{}.{extension}", uuid::Uuid::new_v4()));
    let timeout = copy_timeout(bytes);
    // No `-xerror`: segments muxed one by one restart the transport stream's continuity counters,
    // FFmpeg flags the packets at each join as corrupt, and `-xerror` stops at the first.
    let result = match run_capture(
        &tools.ffmpeg,
        &[
            "-v".into(),
            "error".into(),
            "-nostdin".into(),
            "-protocol_whitelist".into(),
            "file,crypto,data".into(),
            "-i".into(),
            source.to_string_lossy().into_owned(),
            "-map".into(),
            "0:v?".into(),
            "-map".into(),
            "0:a?".into(),
            "-c".into(),
            "copy".into(),
            staged.to_string_lossy().into_owned(),
        ],
        b"",
        timeout,
        control,
    ) {
        Ok(result) => result,
        Err(error) => {
            let _ = fs::remove_file(&staged);
            let too_slow = crate::error_codes::code_of(&error) == Some(crate::error_codes::MED_011);
            let error = unfinished_merge(error, timeout);
            // How long the copy takes says nothing of the file.
            return Err(if too_slow {
                machine_error("", error)
            } else {
                error
            });
        }
    };
    if !result.status.success() || !result.stderr.trim().is_empty() {
        let _ = fs::remove_file(&staged);
        let reason = bounded_tail(&result.stderr, 4096);
        let message = crate::i18n::ui_format!(
            "Tarayıcı medya akışları kayıpsız birleştirilemedi: {0}",
            "The browser media streams could not be merged losslessly: {0}",
            reason
        );
        return Err(match machine_failure(&result) {
            Some(reason) => machine_error(&reason, anyhow!(message)),
            None => crate::error_codes::coded(crate::error_codes::TRF_002, message),
        });
    }
    if let Err(error) = fs::rename(&staged, output) {
        let _ = fs::remove_file(&staged);
        return Err(error).context(crate::i18n::ui(
            "Tarayıcı medya çıktısı hedefe alınamadı",
            "Could not move the browser media output to its target",
        ));
    }
    if source != output {
        let _ = fs::remove_file(source);
    }
    Ok(())
}

/// Bitstream filters for the video of joined MPEG-TS segments.
///
/// A segment can end with a parameter set after its last picture. The parser of H.264 and HEVC
/// hands it over as the start of the next picture, so once the segments are joined the first
/// picture of every later segment comes without a time, which a container cannot store, and the
/// last segment's parameter set comes as a packet of its own that holds no picture.
///
/// `noise` leaves out a packet without a time that is no keyframe and under 32 bytes (a parameter
/// set or a delimiter). `setts` gives a packet without a time its decoding time plus the delay the
/// stream starts with. That is the time of a picture only when it is shown at that delay after it
/// is decoded, as the keyframe of a closed group of pictures is. A keyframe that pictures follow
/// in decoding order and precede in time (an open group of pictures) gets a wrong time unless it
/// is shown as long after it is decoded as the first picture is, and a picture that is no
/// keyframe gets a wrong time, so [`merge_streams`] repairs a video only where [`repair_applies`]
/// and publishes the copy only where [`times_hold`] and [`repaired_pictures_keep_the_step`].
const TS_VIDEO_REPAIR: &str = "noise=drop='eq(pts,nopts)*not(key)*lt(size,32)',setts=pts='if(eq(PTS,NOPTS),DTS+STARTPTS-STARTDTS,PTS)'";

/// Whether the file is MPEG-TS: its packets are 188 bytes, each starting with the sync byte.
fn is_mpeg_ts(path: &Path) -> bool {
    let mut head = [0u8; 377];
    fs::File::open(path)
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut head))
        .is_ok()
        && [0, 188, 376].iter().all(|at| head[*at] == 0x47)
}

/// A packet of a video stream, as `ffprobe` lists it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct VideoPacket {
    pts: Option<i64>,
    dts: Option<i64>,
    size: u64,
    key: bool,
}

/// The packets `ffprobe -show_entries packet=pts,dts,size,flags -of csv=p=0` lists, one line
/// `pts,dts,size,flags` each, `N/A` for a time the packet lacks and a `K` among the flags of a
/// keyframe; `None` for a line of another shape.
fn parse_video_packets(listing: &str) -> Option<Vec<VideoPacket>> {
    let time = |field: &str| match field {
        "N/A" => Some(None),
        field => field.parse().ok().map(Some),
    };
    listing
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut fields = line.split(',');
            Some(VideoPacket {
                pts: time(fields.next()?)?,
                dts: time(fields.next()?)?,
                size: fields.next()?.parse().ok()?,
                key: fields.next()?.contains('K'),
            })
        })
        .collect()
}

/// Runs a tool with its arguments and captures what it printed.
type RunTool<'a> = &'a mut dyn FnMut(&Path, &[String]) -> Result<process::Captured>;

/// The packets of the `index`th video stream of `path`; `None` where they could not be listed.
fn video_packets(
    path: &Path,
    index: usize,
    ffprobe: &Path,
    run: RunTool,
) -> Result<Option<Vec<VideoPacket>>> {
    let args = [
        "-v",
        "error",
        "-protocol_whitelist",
        "file,pipe",
        "-select_streams",
        &format!("v:{index}"),
        "-show_entries",
        "packet=pts,dts,size,flags",
        "-of",
        "csv=p=0",
    ]
    .map(String::from)
    .into_iter()
    .chain([path.to_string_lossy().into_owned()])
    .collect::<Vec<_>>();
    let listed = run(ffprobe, &args)?;
    Ok(listed
        .status
        .success()
        .then(|| parse_video_packets(&String::from_utf8_lossy(&listed.stdout)))
        .flatten())
}

/// Whether [`TS_VIDEO_REPAIR`] gives the pictures their times: some packet has none, and every
/// one without a time is a keyframe or under 32 bytes, as the repair assumes. A large packet that
/// is no keyframe (a picture of a PES packet that holds several) has a time of its own that the
/// repair cannot know.
fn repair_applies(packets: &[VideoPacket]) -> bool {
    let mut timeless = packets
        .iter()
        .filter(|packet| packet.pts.is_none())
        .peekable();
    timeless.peek().is_some() && timeless.all(|packet| packet.key || packet.size < 32)
}

/// Whether the times of a repaired video can be trusted: every picture has a time, no two pictures
/// are shown less than half the usual distance apart, and the decoding times rise.
///
/// The pictures that kept their time fill the video's slots one by one, so a picture that lost its
/// time has exactly one slot left, and only its own time fits into it. The repair gives a keyframe
/// that pictures follow in decoding order and precede in time (an open group of pictures) a time
/// that is early by as many pictures as precede it, which lands on the slot of one of them: two
/// pictures share a time, or, where the frame rate does not divide the clock, lie a tick apart.
fn times_hold(packets: &[VideoPacket]) -> bool {
    let Some(mut shown) = packets
        .iter()
        .map(|packet| packet.pts)
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    shown.sort_unstable();
    let mut distances = shown
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .collect::<Vec<_>>();
    distances.sort_unstable();
    let half_a_picture = distances
        .get(distances.len() / 2)
        .map_or(0, |usual| usual / 2);
    distances
        .first()
        .is_none_or(|shortest| *shortest >= half_a_picture.max(1))
        && packets
            .windows(2)
            .all(|pair| pair[0].dts.zip(pair[1].dts).is_none_or(|(a, b)| a < b))
}

/// Whether two distances between neighbouring pictures are one step: they differ by no more than
/// the rounding to the clock's ticks (a tick) and an eighth of the shorter.
fn same_step(a: i64, b: i64) -> bool {
    a.abs_diff(b) <= 1 + (a.min(b) / 8).unsigned_abs()
}

/// Whether every picture of `copy` that had no time in `source` (the video before
/// [`TS_VIDEO_REPAIR`]) lies on the step of the pictures around it.
///
/// FFmpeg guesses the decoding time of a packet without a time from the packet before it: its
/// time plus its duration. That is the time of the picture only where nothing lies between the two.
/// Where the stream has a gap at the start of a segment, the picture lands before the gap while the
/// pictures after it keep their own times, so no two pictures come close together and
/// [`times_hold`] passes it, yet it is shown at a wrong time. In the order the pictures are
/// shown, the distance from such a picture to the one before it or to the one after it then
/// differs from the distance beside it ([`same_step`]). The step is read from the neighbours, not
/// from the whole video, so that a video whose frame rate changes is judged where it changes.
///
/// A copy that does not hold the packets of `source` less the ones the repair leaves out cannot be
/// matched to it and is refused.
fn repaired_pictures_keep_the_step(source: &[VideoPacket], copy: &[VideoPacket]) -> bool {
    let kept = source
        .iter()
        .filter(|packet| !(packet.pts.is_none() && !packet.key && packet.size < 32));
    if kept.clone().count() != copy.len() {
        return false;
    }
    let Some(mut shown) = copy
        .iter()
        .map(|packet| packet.pts)
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    shown.sort_unstable();
    let steps = shown
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .collect::<Vec<_>>();
    let step_at = |at: Option<usize>| at.and_then(|at| steps.get(at)).copied();
    let like_beyond = |step: Option<usize>, beyond: Option<usize>| {
        step_at(step)
            .zip(step_at(beyond))
            .is_none_or(|(step, beyond)| same_step(step, beyond))
    };
    kept.zip(copy)
        .filter(|(before, _)| before.pts.is_none())
        .all(|(_, repaired)| {
            repaired
                .pts
                .and_then(|pts| shown.binary_search(&pts).ok())
                .is_some_and(|at| {
                    like_beyond(at.checked_sub(1), at.checked_sub(2))
                        && like_beyond(Some(at), Some(at + 1))
                })
        })
}

/// Copies the streams into `staged` without re-encoding. `None`: it is there. `Some(reason)`:
/// it is not, and `reason` says why.
///
/// A copy of MPEG-TS video that fails is made once more with [`TS_VIDEO_REPAIR`], where the
/// packets of every such video show that the repair gives it the right times, and the copy is
/// kept only where it passes [`times_hold`] and [`repaired_pictures_keep_the_step`]; a video the
/// repair cannot be trusted with fails with the reason of the first copy.
fn merge_streams(
    request: &AddRequest,
    streams: &[crate::browser_transfer::StreamFile],
    staged: &Path,
    timeout: Duration,
    tools: &tools::VerifiedTools,
    control: &TransferControl,
) -> Result<Option<String>> {
    merge_streams_with(request, streams, staged, tools, &mut |executable, args| {
        run_capture(executable, args, b"", timeout, control)
            .map_err(|error| unfinished_merge(error, timeout))
    })
}

/// How long reading or copying a file of `bytes` may take: at least ten minutes, and enough for a
/// disk or a network share that moves 5 MB a second.
fn copy_timeout(bytes: u64) -> Duration {
    Duration::from_secs((bytes / (5 << 20)).max(10 * 60))
}

/// The error of a merge tool that did not finish within `timeout`, which names the merge and not
/// a media analysis. Any other error, such as a stop, is kept.
fn unfinished_merge(error: anyhow::Error, timeout: Duration) -> anyhow::Error {
    if crate::error_codes::code_of(&error) == Some(crate::error_codes::MED_011) {
        crate::error_codes::coded(
            crate::error_codes::TRF_002,
            crate::i18n::ui_format!(
                "Akışlar {0} saniye içinde birleştirilemedi",
                "The streams could not be merged within {0} seconds",
                timeout.as_secs()
            ),
        )
    } else {
        error
    }
}

/// The copy FFmpeg wrote to `staged` is kept only by a merge that came out clean (`Ok(None)`). A
/// merge that failed, was stopped or ran out of time leaves a half-written file there.
fn merge_streams_with(
    request: &AddRequest,
    streams: &[crate::browser_transfer::StreamFile],
    staged: &Path,
    tools: &tools::VerifiedTools,
    run: RunTool,
) -> Result<Option<String>> {
    let merged = copy_streams(request, streams, staged, tools, run);
    if !matches!(merged, Ok(None)) {
        let _ = fs::remove_file(staged);
    }
    merged
}

fn copy_streams(
    request: &AddRequest,
    streams: &[crate::browser_transfer::StreamFile],
    staged: &Path,
    tools: &tools::VerifiedTools,
    run: RunTool,
) -> Result<Option<String>> {
    let plain = run(
        &tools.ffmpeg,
        &browser_mux_args(request, streams, staged, false),
    )?;
    if plain.status.success() && plain.stderr.trim().is_empty() {
        return Ok(None);
    }
    let _ = fs::remove_file(staged);
    let failed = Some(bounded_tail(&plain.stderr, 4096));
    let transport_streams = streams
        .iter()
        .filter(|stream| stream.role == "video")
        .enumerate()
        .filter(|(_, stream)| is_mpeg_ts(&stream.path))
        .map(|(index, stream)| (index, stream.path.as_path()))
        .collect::<Vec<_>>();
    if transport_streams.is_empty() {
        return Ok(failed);
    }
    let mut sources = Vec::new();
    for (_, path) in &transport_streams {
        match video_packets(path, 0, &tools.ffprobe, run)? {
            Some(packets) if repair_applies(&packets) => sources.push(packets),
            _ => return Ok(failed),
        }
    }
    let repaired = run(
        &tools.ffmpeg,
        &browser_mux_args(request, streams, staged, true),
    )?;
    if !merged_cleanly(&repaired) {
        return Ok(Some(bounded_tail(&repaired.stderr, 4096)));
    }
    for ((index, _), source) in transport_streams.iter().zip(&sources) {
        let packets = video_packets(staged, *index, &tools.ffprobe, run)?;
        if !packets
            .as_deref()
            .is_some_and(|copy| times_hold(copy) && repaired_pictures_keep_the_step(source, copy))
        {
            return Ok(Some(
                crate::i18n::ui(
                    "Görüntünün zamanları güvenle onarılamadı; dosya yayınlanmadı",
                    "The times of the video could not be restored reliably, so the file was not published",
                )
                .into(),
            ));
        }
    }
    Ok(None)
}

/// Whether a merge with [`TS_VIDEO_REPAIR`] ran without a failure: FFmpeg succeeded and printed
/// nothing at error level but the parsers' remark about a parameter set without a picture, the
/// packet that the repair leaves out. Without the repair that packet is in the copy.
fn merged_cleanly(result: &process::Captured) -> bool {
    result.status.success() && only_parameter_set_remarks(&result.stderr)
}

fn only_parameter_set_remarks(stderr: &str) -> bool {
    stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .all(is_parameter_set_remark)
}

/// `[h264 @ 000001a927f34780] missing picture in access unit with size 7`
fn is_parameter_set_remark(line: &str) -> bool {
    line.strip_prefix('[')
        .and_then(|rest| rest.split_once("] "))
        .and_then(|(_, text)| text.strip_prefix("missing picture in access unit with size "))
        .is_some_and(|size| !size.is_empty() && size.bytes().all(|byte| byte.is_ascii_digit()))
}

/// FFmpeg arguments that copy the browser's stream files into one container.
fn browser_mux_args(
    request: &AddRequest,
    streams: &[crate::browser_transfer::StreamFile],
    staged: &Path,
    repair: bool,
) -> Vec<String> {
    let audios = streams
        .iter()
        .filter(|stream| stream.role == "audio")
        .collect::<Vec<_>>();
    let subtitle_count = streams
        .iter()
        .filter(|stream| stream.role == "subtitle")
        .count();
    let mut args = vec!["-v".into(), "error".into(), "-nostdin".into()];
    // Segments muxed one by one restart the continuity counters of MPEG-TS, and FFmpeg flags the
    // packets at each join as corrupt, where `-xerror` would stop. Damage inside a segment is
    // left to the verification of the output.
    if !streams.iter().any(|stream| is_mpeg_ts(&stream.path)) {
        args.push("-xerror".into());
    }
    // The whitelist is an input option: every input needs its own.
    for stream in streams {
        args.extend([
            "-protocol_whitelist".into(),
            "file,crypto,data".into(),
            "-i".into(),
            stream.path.to_string_lossy().into_owned(),
        ]);
    }
    for (index, stream) in streams.iter().enumerate() {
        let specifier = match stream.role.as_str() {
            "video" => "v:0",
            "audio" => "a:0",
            "subtitle" => "s:0",
            _ => unreachable!(),
        };
        args.extend(["-map".into(), format!("{index}:{specifier}")]);
    }
    args.extend(["-c:v".into(), "copy".into(), "-c:a".into(), "copy".into()]);
    let videos = streams.iter().filter(|stream| stream.role == "video");
    for (index, video) in videos.enumerate() {
        if repair && is_mpeg_ts(&video.path) {
            args.extend([format!("-bsf:v:{index}"), TS_VIDEO_REPAIR.into()]);
        }
    }
    if subtitle_count > 0 {
        args.extend([
            "-c:s".into(),
            if request.container.as_deref() == Some("mp4") {
                "mov_text"
            } else {
                "srt"
            }
            .into(),
        ]);
    }
    for (index, audio) in audios.iter().enumerate() {
        let language = request
            .audio_tracks
            .get(index)
            .and_then(|selection| selection.language.as_deref())
            .or(request.audio_language.as_deref())
            .or(audio.language.as_deref());
        if let Some(language) = language {
            args.extend([
                format!("-metadata:s:a:{index}"),
                format!(
                    "language={}",
                    tag_language(language, request.container.as_deref())
                ),
            ]);
        }
        args.extend([
            format!("-disposition:a:{index}"),
            if index == 0 { "default" } else { "0" }.into(),
        ]);
    }
    for index in 0..subtitle_count {
        let (language, is_default) = if let Some(selected) = request.external_subtitles.get(index) {
            (Some(selected.language.as_str()), selected.is_default)
        } else if let Some(selected) = request.subtitle_tracks.get(index) {
            (Some(selected.language.as_str()), false)
        } else {
            (
                request.subtitle_languages.get(index).map(String::as_str),
                false,
            )
        };
        if let Some(language) = language {
            args.extend([
                format!("-metadata:s:s:{index}"),
                format!(
                    "language={}",
                    tag_language(language, request.container.as_deref())
                ),
            ]);
        }
        args.extend([
            format!("-disposition:s:{index}"),
            if is_default { "default" } else { "0" }.into(),
        ]);
    }
    let muxer = match request.container.as_deref() {
        None | Some("mkv") => "matroska",
        Some(container) => container,
    };
    args.extend(["-f".into(), muxer.into()]);
    args.push(staged.to_string_lossy().into_owned());
    args
}

/// Arguments that make yt-dlp download from a captured extractor document. Only the pinned
/// bundle needs `--enable-file-urls`, because its manifests are local files; an unpinned
/// document is built from remote site data and must never be able to open a file or share.
fn load_info_args(info_path: &Path, pinned: bool) -> Vec<String> {
    let mut args = Vec::with_capacity(3);
    if pinned {
        args.push("--enable-file-urls".into());
    }
    args.extend([
        "--load-info-json".into(),
        info_path.to_string_lossy().into_owned(),
    ]);
    args
}

/// yt-dlp starts FFmpeg, FFprobe and Deno from the paths it is given, and a program starts only
/// from a path of at most 259 UTF-16 units; the verbatim prefix of a canonical path counts.
/// Past that yt-dlp treats the tool as not installed, warns and carries on, which leaves streams
/// unmerged or in the wrong container and still exits successfully.
fn ensure_helpers_startable(deno: &Path, ffmpeg: &Path, ffprobe: &Path) -> Result<()> {
    let startable = |path: &Path| path.to_string_lossy().encode_utf16().count() <= 259;
    if ![deno, ffmpeg, ffprobe].into_iter().all(startable) {
        crate::bail_code!(crate::error_codes::TOL_005);
    }
    Ok(())
}

/// The arguments that make yt-dlp report its progress, its post-processors and the finished
/// file as the marker lines the download monitor reads, and each entry of a playlist before it is
/// downloaded.
fn marker_args() -> Vec<String> {
    vec![
        "--newline".into(),
        "--progress".into(),
        "--progress-template".into(),
        format!("download:{PROGRESS_PREFIX}%(progress.status)s\t%(progress.downloaded_bytes)s\t%(progress.total_bytes,progress.total_bytes_estimate)s"),
        "--progress-template".into(),
        format!("postprocess:{POSTPROCESS_PREFIX}%(progress.status)s"),
        "--print".into(),
        format!("after_move:{FILE_PREFIX}%(filepath)j"),
        "--print".into(),
        format!("pre_process:{ENTRY_PREFIX}%(playlist_index)03d\t%(extractor_key)j\t%(id)j"),
    ]
}

/// `plugins` is the folder of a [`PluginLease`]: `--no-plugin-dirs` drops every folder of the
/// user and of the tool, and the application's own folder is the only one added back. Without
/// one, the run goes without plugins.
fn common_args(deno: &Path, ffmpeg: &Path, plugins: Option<&Path>, playlist: bool) -> Vec<String> {
    let ffmpeg_dir = ffmpeg.parent().unwrap_or(ffmpeg);
    let mut args: Vec<String> = vec!["--ignore-config".into(), "--no-plugin-dirs".into()];
    if let Some(plugins) = plugins {
        args.extend([
            "--plugin-dirs".into(),
            plugins.to_string_lossy().into_owned(),
        ]);
    }
    args.extend([
        "--no-exec".into(),
        // Without it the frozen tool writes stdout/stderr in the Windows ANSI code page and drops
        // everything outside it, while every reader here decodes UTF-8.
        "--encoding".into(),
        "utf-8".into(),
        "--config-locations".into(),
        "-".into(),
        "--no-cache-dir".into(),
        "--ffmpeg-location".into(),
        ffmpeg_dir.to_string_lossy().into_owned(),
        "--js-runtimes".into(),
        format!("deno:{}", deno.to_string_lossy()),
        if playlist {
            "--yes-playlist".into()
        } else {
            "--no-playlist".into()
        },
    ]);
    args
}

/// The client the source sees in a run of the tool.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Client {
    /// The browser the request names in its `User-Agent`, and no other: an impersonated client
    /// brings headers and a connection of its own, which can contradict that name.
    Named,
    /// The generic extractor impersonates a client and keeps a `User-Agent` the request holds. It
    /// is the one that fits a site that ties its cookies to that name and checks the connection.
    Extractor,
    /// Every request impersonates a client, and [`SensitiveInputs::impersonate`] leaves the
    /// `User-Agent` out.
    Impersonated,
}

/// The clients a request with `headers` is sent as, in this order; the next one only after a 403.
fn clients_for(headers: &BTreeMap<String, String>) -> &'static [Client] {
    let clients = &[Client::Named, Client::Extractor, Client::Impersonated];
    let named = headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("user-agent"));
    if named {
        clients
    } else {
        &clients[1..]
    }
}

/// `args` with the options that make a run appear as `client`.
fn with_client(args: &[String], client: Client) -> Vec<String> {
    let mut args = args.to_vec();
    if client != Client::Named {
        args.extend(["--extractor-args".into(), "generic:impersonate".into()]);
    }
    if client == Client::Impersonated {
        args.extend(["--impersonate".into(), "".into()]);
    }
    args
}

/// Whether the tool's final error ([`last_error`]) is a 403: a 403 it met on the way, in a warning
/// or an earlier error, is not the reason the run ended.
fn is_forbidden(error: &str) -> bool {
    let last = last_error(error);
    last.contains("HTTP Error 403") || last.contains("HTTP Error: 403")
}

/// Phrases of yt-dlp's final `ERROR:` line when the origin refuses the media for this viewer
/// (region, removal, privacy, membership, sign-in) as opposed to a transport or tool failure.
const SITE_ACCESS_PHRASES: &[&str] = &[
    "video unavailable",
    "not available in your country",
    "geo restrict",
    "geo-restrict",
    "private video",
    "video is private",
    "has been removed",
    "has been terminated",
    "members-only",
    "members only",
    "join this channel",
    "sign in",
    "log in",
    "login required",
    "age-restricted",
    "confirm your age",
];

fn site_access_blocked(stderr: &str) -> bool {
    final_error_line(stderr).is_some_and(|line| {
        let lower = line.to_ascii_lowercase();
        SITE_ACCESS_PHRASES
            .iter()
            .any(|phrase| lower.contains(phrase))
    })
}

/// The tool's last `ERROR:` line: the failure that ended the run, whatever the lines before it
/// said (an earlier item of a playlist may have failed another way).
fn final_error_line(stderr: &str) -> Option<String> {
    let last = last_error(stderr);
    last.starts_with("ERROR:")
        .then(|| last.lines().next().unwrap_or_default().to_owned())
}

/// The tool's output without its `[debug]` trace (version header, argument echo, request log).
fn non_debug_lines(text: &str) -> String {
    text.replace('\r', "\n")
        .lines()
        .filter(|line| !line.trim_start().starts_with("[debug]"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The failure a user can act on: from the last `ERROR:` line to the end, bounded, without the
/// Python traceback the tool prints after it and the app's own stage notes; when the tool
/// crashed and printed no `ERROR:` line, the exception line that ended its last traceback. The
/// whole output is kept in the log only.
fn final_error_text(text: &str) -> String {
    bounded_tail(&last_error(text), 2048)
}

/// [`final_error_text`] without the bound, for the code to be decided from.
fn last_error(text: &str) -> String {
    let (text, exception) = without_tracebacks(text);
    let text = text.trim();
    match (text.rfind("ERROR:"), exception) {
        (Some(start), _) => text[start..].trim().to_owned(),
        (None, Some(exception)) => exception.to_owned(),
        (None, None) => text.to_owned(),
    }
}

/// The text without Python tracebacks (`Traceback (most recent call last):`, its frames, the
/// exception line that ends it and the notes that chain tracebacks), without frames printed on
/// their own (a stack under an `ERROR:` line), and without the lines of [`DownloadFailureStages`];
/// with it, the exception line that ended the last traceback. A traceback can end in
/// `yt_dlp.utils.DownloadError: ERROR: ...`, which is not the failure when an `ERROR:` line
/// precedes it.
fn without_tracebacks(text: &str) -> (String, Option<&str>) {
    #[derive(PartialEq)]
    enum Trace {
        Outside,
        /// After the header: frames, then the exception line.
        Header,
        /// After a frame with no header.
        Frames,
    }
    let mut trace = Trace::Outside;
    let mut kept = Vec::new();
    let mut exception = None;
    for line in text.lines() {
        let trimmed = line.trim();
        let indented = line.starts_with([' ', '\t']);
        if trace != Trace::Outside && (indented || trimmed.is_empty()) {
            continue;
        }
        if trace == Trace::Header {
            trace = Trace::Outside;
            exception = Some(trimmed);
            continue;
        }
        trace = Trace::Outside;
        if trimmed == "Traceback (most recent call last):" {
            trace = Trace::Header;
        } else if indented && trimmed.starts_with("File \"") && trimmed.contains("\", line ") {
            trace = Trace::Frames;
        } else if !trimmed.starts_with("During handling of the above exception")
            && !trimmed.starts_with("The above exception was the direct cause")
            && !trimmed.starts_with("[ssdownload-stage=")
        {
            kept.push(line);
        }
    }
    (kept.join("\n"), exception)
}

/// yt-dlp drops DRM formats and, when nothing else remains, ends with an `ERROR: ... This video
/// is DRM protected` line instead of JSON; a per-format warning about skipped formats is not it,
/// and neither is an earlier error of a run that ended another way.
fn drm_protected(stderr: &str) -> bool {
    final_error_line(stderr).is_some_and(|line| line.to_ascii_lowercase().contains("drm protected"))
}

/// The answer of a source that refuses the tool a segment, where the tool gave a stream up for
/// that: `HTTP Error 403: Forbidden`. The error it ends with names only the segment.
fn refused_fragment(stderr: &str) -> Option<&str> {
    let mut lines = stderr.lines().rev();
    let (_, last) = lines.find_map(|line| line.split_once("Got error: "))?;
    let answer = last.split(". ").next().unwrap_or(last);
    let status = answer.strip_prefix("HTTP Error ")?;
    let refused = ["401", "403", "410"]
        .into_iter()
        .any(|refusal| status.starts_with(refusal));
    (refused && fragment_loss(stderr)).then_some(answer)
}

/// yt-dlp reports a hole in the stream instead of failing the download: "[download] fragment not
/// found; Skipping fragment 5". A resumed `.part` file keeps that hole forever, so the attempt
/// that produced it must be thrown away rather than continued.
fn fragment_loss(stderr: &str) -> bool {
    if stderr.contains("Skipping fragment")
        || stderr.contains("Skipping already downloaded fragment")
    {
        return true;
    }
    // A stream given up names its fragment: "fragment 6 not found, unable to continue".
    if stderr.match_indices("fragment").any(|(index, word)| {
        stderr[index + word.len()..]
            .trim_start_matches(|c: char| c == ' ' || c.is_ascii_digit())
            .starts_with("not found")
    }) {
        return true;
    }
    // The field failure: the fragment temp file disappeared under the downloader.
    stderr.contains("No such file or directory") && stderr.contains(".part-Frag")
}

/// The distinct video heights the analyzed source still offers, so a failure that names the
/// selected quality can also say what the user may pick instead.
fn available_qualities(info: &MediaInfo) -> String {
    let mut heights: Vec<u32> = info
        .formats
        .iter()
        .filter_map(|format| format.height)
        .filter(|height| *height > 0)
        .collect();
    heights.sort_unstable();
    heights.dedup();
    if heights.is_empty() {
        return crate::i18n::ui(
            "Analizde çözünürlük bilgisi yok.",
            "The analysis has no resolution information.",
        )
        .into();
    }
    let list = heights
        .iter()
        .map(|height| format!("{height}p"))
        .collect::<Vec<_>>()
        .join(", ");
    crate::i18n::ui_format!(
        "Analizde görülen çözünürlükler: {list}",
        "Resolutions seen in the analysis: {list}",
        list = list
    )
}

/// yt-dlp could not satisfy the requested selection: the manifest resolved for the download no
/// longer offers the quality (or track) that the analysis had shown. Reported with its own code
/// because the fix is "analyze again and pick an available quality", not "retry".
fn format_unavailable(error: &str) -> bool {
    error.contains("Requested format is not available")
        || error.contains("requested format not available")
}

/// Fragment parallelism cannot exceed the network governor's per-host tunnel
/// bound; requesting more only produced proxy 503s and fragment aborts.
/// Each restart after a lost fragment halves the parallelism: fewer requests ease a source that
/// drops them, while the restarted stream still downloads in parallel.
fn fragment_concurrency(requested: Option<u8>, per_host_limit: u8, restarts: u32) -> String {
    // One tunnel of the per-host bound stays free. A slow fragment keeps its connection open while
    // the downloader opens a fresh one for a retry; a job that holds the whole bound turns that
    // retry into a local 503 and then into a lost fragment.
    let headroom = per_host_limit.saturating_sub(1).max(1);
    requested
        .unwrap_or(4)
        .clamp(1, 16)
        .min(headroom)
        .checked_shr(restarts)
        .unwrap_or(0)
        .max(1)
        .to_string()
}

/// Whether a lowercased text has a word that starts with `prefix` (`ssl` in `SSLError`,
/// `[SSL: CERTIFICATE_VERIFY_FAILED]`; not the one in `lossless`).
fn has_word_starting_with(lower: &str, prefix: &str) -> bool {
    lower
        .match_indices(prefix)
        .any(|(at, _)| !lower[..at].ends_with(|before: char| before.is_alphabetic()))
}

fn network_media_failure(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("http error")
        || lower.contains("forbidden")
        || lower.contains("certificate")
        || has_word_starting_with(&lower, "tls")
        || has_word_starting_with(&lower, "ssl")
        || lower.contains("resolve host")
        || lower.contains("name or service not known")
        || has_word_starting_with(&lower, "dns")
        || lower.contains("timed out")
        || lower.contains("timeout")
        // Local proxy tunnel saturation/failure; transient by construction.
        || lower.contains("tunnel connection failed")
        || lower.contains("unable to connect to proxy")
        || lower.contains("503 service unavailable")
}

/// A stored failure text lowercased for matching, read alike whatever interface language wrote
/// it: every language's name of a failure stage becomes the English one, and each stable code
/// the text carries adds its English message.
pub(crate) fn failure_reading(error: &str) -> String {
    let mut lower = error.to_ascii_lowercase();
    for (tr, en) in FAILURE_STAGES {
        for wording in crate::i18n::wordings(tr, en) {
            lower = lower.replace(&wording.to_ascii_lowercase(), &en.to_ascii_lowercase());
        }
    }
    for entry in crate::error_codes::TABLE
        .iter()
        .filter(|entry| error.contains(entry.code.0))
    {
        lower.push('\n');
        lower.push_str(&entry.message_en.to_ascii_lowercase());
    }
    lower
}

/// What the user can do about a 401 or 403 for a request the browser handed over (it names its
/// page) without session cookies. The app cannot tell a missing session from an expired address;
/// starting again from the page helps with both.
pub(crate) fn session_advice(
    error: &str,
    page_url: Option<&str>,
    cookies: &[ScopedCookie],
) -> Option<String> {
    use crate::error_codes::{from_text, MED_007, NET_012};
    if !cookies.is_empty() {
        return None;
    }
    let host = menu_host(page_url?)?;
    let code = from_text(error);
    let refused = code == Some(MED_007)
        || code == Some(NET_012)
        || error.contains("HTTP Error 401")
        || error.contains("HTTP Error: 401");
    refused.then(|| {
        crate::i18n::ui_format!(
            "Site, tarayıcıdaki oturumunuzu istiyor olabilir. Eklentinin sağ tık menüsünden {0} için oturum çerezlerine izin verip indirmeyi sayfadan yeniden başlatın.",
            "The site may need your browser session. In the extension's context menu, allow session cookies for {0}, then start the download from the page again.",
            host
        )
    })
}

/// The site of `page_url` as the extension's menu names it: the host, with a port that is not
/// the usual one, and nothing else of the address.
pub(crate) fn menu_host(page_url: &str) -> Option<String> {
    let url = url::Url::parse(page_url).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.has_host())
        .then(|| url[url::Position::BeforeHost..url::Position::AfterPort].to_owned())
}

/// `error` with its [`session_advice`] before the technical text. The code stays in front, where
/// it is read back from.
pub(crate) fn with_session_advice(
    error: &str,
    page_url: Option<&str>,
    cookies: &[ScopedCookie],
) -> Option<String> {
    let advice = session_advice(error, page_url, cookies)?;
    Some(match error.split_once(char::is_whitespace) {
        Some((code, text)) if crate::error_codes::from_text(error).is_some() => {
            format!("{code} {advice} {text}")
        }
        _ => format!("{advice} {error}"),
    })
}

pub(crate) fn classify_download_error(
    error: &str,
    request: &AddRequest,
) -> (&'static str, &'static str) {
    let lower = failure_reading(error);
    let kind = if lower.contains("could not be merged") {
        "merge"
    } else if lower.contains("certificate")
        || has_word_starting_with(&lower, "tls")
        || has_word_starting_with(&lower, "ssl")
    {
        "tls"
    } else if lower.contains("resolve host")
        || lower.contains("name or service not known")
        || has_word_starting_with(&lower, "dns")
    {
        "dns"
    } else if [
        "http 401",
        "http 403",
        "http error 401",
        "http error 403",
        "http error: 401",
        "http error: 403",
        "forbidden",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
    {
        "access_denied"
    } else if ["http 404", "http error 404", "http error: 404"]
        .iter()
        .any(|pattern| lower.contains(pattern))
    {
        "not_found"
    } else if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("zaman aşımı")
    {
        "timeout"
    } else if lower.contains("doğrulama")
        || lower.contains("verification")
        || lower.contains("checksum")
    {
        "verification"
    } else {
        "other"
    };
    // An access/TLS failure must not erase which part of the media graph failed.
    let phase = if let Some(phase) = named_download_failure_stage(error) {
        phase
    } else if let Some(phase) = marked_download_failure_phase(error) {
        phase
    } else if lower.contains("subtitle") || lower.contains("altyazı") {
        "altyazı"
    } else if lower.contains("initialization")
        || lower.contains("init segment")
        || lower.contains("başlatma parçası")
    {
        "başlatma parçası"
    } else if lower.contains("fragment")
        || lower.contains("segment")
        || lower.contains("medya parçası")
    {
        "medya parçası"
    } else if lower.contains("seçilen ses")
        || lower.contains("selected audio")
        || ((!request.audio_tracks.is_empty()
            || request.audio_format_id.is_some()
            || request.expected_audio == Some(true))
            && lower.contains("audio"))
    {
        "seçilen ses"
    } else if lower.contains("alt liste")
        || lower.contains("sub-playlist")
        || lower.contains("representation")
        || lower.contains("variant playlist")
    {
        "alt liste"
    } else if lower.contains("medya analizi başarısız")
        || lower.contains("media analysis failed")
        || lower.contains("media extractor failed")
        || lower.contains("discovery")
    {
        if media_manifest_url(&request.url) {
            "ana liste"
        } else {
            "keşif"
        }
    } else if lower.contains("ana liste")
        || lower.contains("main playlist")
        || lower.contains("m3u8")
        || lower.contains("mpd")
        || lower.contains("manifest")
    {
        "ana liste"
    } else if lower.contains("doğrulama")
        || lower.contains("verification")
        || lower.contains("checksum")
    {
        "doğrulama"
    } else {
        "medya kaynağı"
    };
    (phase, kind)
}

const MAX_FAILURE_STAGE_URLS: usize = 256;

#[derive(Default)]
struct DownloadFailureStages {
    urls: Vec<(String, &'static str)>,
    /// A selected stream is delivered as HLS/DASH fragments, whatever the page address looks like.
    fragmented: bool,
    /// The playlist entries none of whose selected streams is.
    in_one_piece: BTreeSet<String>,
}

/// Whether any stream the selector picks is fragmented (HLS/DASH), judged from the extractor's
/// own protocol for the selected formats; the address suffix only covers a bare manifest URL.
fn selection_is_fragmented(inspection: &Value, request: &AddRequest, selector: &str) -> bool {
    if media_manifest_url(&request.url) {
        return true;
    }
    let roots: Vec<&Value> = match inspection.get("entries").and_then(Value::as_array) {
        Some(entries) => entries.iter().filter(|entry| !entry.is_null()).collect(),
        None => vec![inspection],
    };
    let mut roots = roots.into_iter();
    roots.any(|root| item_is_fragmented(root, selector) == Some(true))
}

/// The same of one item; `None` where it is not known which streams the selector picks of it.
fn item_is_fragmented(root: &Value, selector: &str) -> Option<bool> {
    let info = media_info_from_json(root).ok()?;
    let ids = selected_format_ids(selector, &info).ok()?;
    // A result without a format list is its own format, as in `parse_formats`.
    let formats = match root.get("formats").and_then(Value::as_array) {
        Some(formats) => formats.iter().collect(),
        None => vec![root],
    };
    Some(formats.into_iter().any(|format| {
        format
            .get("format_id")
            .and_then(Value::as_str)
            .is_some_and(|id| ids.iter().any(|selected| selected == id))
            && (format
                .get("protocol")
                .and_then(Value::as_str)
                .is_some_and(|protocol| protocol.contains("m3u8") || protocol.contains("dash"))
                || format
                    .get("fragments")
                    .and_then(Value::as_array)
                    .is_some_and(|fragments| !fragments.is_empty()))
    }))
}

impl DownloadFailureStages {
    fn from_inspection(inspection: &Value, request: &AddRequest, selector: &str) -> Self {
        let mut stages = Self {
            fragmented: selection_is_fragmented(inspection, request, selector),
            ..Self::default()
        };
        if request.playlist {
            let entries = playlist_entries(inspection)
                .filter(|(_, entry)| item_is_fragmented(entry, selector) == Some(false));
            stages.in_one_piece = entries.map(|(number, _)| number).collect();
        }
        if media_manifest_url(&request.url) {
            if let Ok(url) = Url::parse(&request.url) {
                stages.add(url, "manifest_root");
            }
        }

        if let Some(entries) = inspection.get("entries").and_then(Value::as_array) {
            for entry in entries.iter().filter(|entry| !entry.is_null()) {
                collect_failure_stages(&mut stages, entry, request, selector);
            }
        } else {
            collect_failure_stages(&mut stages, inspection, request, selector);
        }
        stages
    }

    fn add(&mut self, url: Url, phase: &'static str) {
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return;
        }
        let url: String = url.into();
        if let Some((_, previous)) = self.urls.iter_mut().find(|(known, _)| known == &url) {
            if failure_stage_rank(phase) > failure_stage_rank(previous) {
                *previous = phase;
            }
            return;
        }
        if self.urls.len() < MAX_FAILURE_STAGE_URLS {
            self.urls.push((url, phase));
        }
    }

    fn annotate(&self, error: &str) -> String {
        let mut matched = None;
        for (url, phase) in &self.urls {
            if let Some(position) = error.rfind(url) {
                if matched.is_none_or(|(last, _)| position > last) {
                    matched = Some((position, *phase));
                }
            }
        }
        matched.map_or_else(
            || error.to_string(),
            |(_, phase)| format!("{error}\n[ssdownload-stage={phase}]"),
        )
    }
}

fn collect_failure_stages(
    stages: &mut DownloadFailureStages,
    root: &Value,
    request: &AddRequest,
    selector: &str,
) {
    let Ok(info) = media_info_from_json(root) else {
        return;
    };
    let Ok(selected_ids) = selected_format_ids(selector, &info) else {
        return;
    };
    let Some(formats) = root.get("formats").and_then(Value::as_array) else {
        return;
    };
    let source = Url::parse(&request.url).ok();
    for format_id in selected_ids {
        let Some(format) = formats.iter().find(|format| {
            format.get("format_id").and_then(Value::as_str) == Some(format_id.as_str())
        }) else {
            continue;
        };
        let audio = format.get("vcodec").and_then(Value::as_str) == Some("none");
        let format_url = format.get("url").and_then(Value::as_str).and_then(|value| {
            Url::parse(value)
                .ok()
                .filter(|url| matches!(url.scheme(), "http" | "https"))
        });
        if let Some(url) = format_url.as_ref() {
            if audio {
                stages.add(url.clone(), "audio");
            } else if media_manifest_url(url.as_str()) && source.as_ref() != Some(url) {
                stages.add(url.clone(), "manifest_child");
            }
        }

        let fragment_base = format
            .get("fragment_base_url")
            .and_then(Value::as_str)
            .or_else(|| format.get("url").and_then(Value::as_str))
            .and_then(|value| Url::parse(value).ok());
        let Some(fragments) = format.get("fragments").and_then(Value::as_array) else {
            continue;
        };
        for fragment in fragments {
            let Some(url) = dash_fragment_url(fragment, fragment_base.as_ref()) else {
                continue;
            };
            let phase = if audio {
                "audio"
            } else if fragment
                .get("initialization")
                .or_else(|| fragment.get("is_initialization"))
                .or_else(|| fragment.get("init"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                "initialization"
            } else {
                "media_segment"
            };
            stages.add(url, phase);
        }
    }
}

fn failure_stage_rank(phase: &str) -> u8 {
    match phase {
        "manifest_root" => 0,
        "manifest_child" => 1,
        "media_segment" => 2,
        "initialization" => 3,
        "audio" => 4,
        _ => 0,
    }
}

fn media_manifest_url(value: &str) -> bool {
    Url::parse(value)
        .ok()
        .and_then(|url| {
            url.path()
                .rsplit_once('.')
                .map(|(_, extension)| extension.to_ascii_lowercase())
        })
        .is_some_and(|extension| matches!(extension.as_str(), "m3u8" | "mpd"))
}

/// The failure stages [`classify_download_error`] returns. The Turkish wording is also the
/// stable stage key the diagnostics match; only the display text is localized.
const FAILURE_STAGES: [(&str, &str); 9] = [
    ("keşif", "discovery"),
    ("ana liste", "main playlist"),
    ("alt liste", "sub-playlist"),
    ("seçilen ses", "selected audio"),
    ("altyazı", "subtitle"),
    ("başlatma parçası", "initialization segment"),
    ("medya parçası", "media segment"),
    ("doğrulama", "verification"),
    ("medya kaynağı", "media source"),
];

/// The English name of a failure stage returned by [`classify_download_error`], for the job log.
pub(crate) fn failure_stage_name(stage: &str) -> &'static str {
    FAILURE_STAGES
        .iter()
        .find(|(tr, _)| *tr == stage)
        .map_or("media source", |(_, en)| en)
}

/// The wording of a failure stage returned by [`classify_download_error`].
fn failure_stage_label(stage: &str) -> &'static str {
    for (tr, en) in FAILURE_STAGES {
        if tr == stage {
            return crate::i18n::ui(tr, en);
        }
    }
    crate::i18n::ui("medya kaynağı", "media source")
}

/// The error of an analysis that failed in the stage `phase` of a download. The text of a failure
/// that carries a code starts with it, as every other failure's does; the stage follows, where
/// [`named_download_failure_stage`] reads it.
fn failed_in_stage(error: anyhow::Error, phase: &str) -> anyhow::Error {
    let text = format!("{error:#}");
    let code = crate::error_codes::code_of_text(&error);
    let detail = code
        .and_then(|code| text.strip_prefix(code.0))
        .map_or(text.as_str(), str::trim_start);
    let message = crate::i18n::ui_format!(
        "{0} aşamasında {error:#}",
        "{0} stage: {error:#}",
        failure_stage_label(phase),
        error = detail
    );
    match code {
        Some(code) => crate::error_codes::coded(code, message),
        None => anyhow!(message),
    }
}

/// The error of a download whose tool failed, from the tool's output without its `[debug]` trace:
/// `SSD-MED-007` when the tool's final error is a 403, `SSD-MED-008` when the origin otherwise
/// refuses the media and `SSD-MED-017` otherwise; [`inspection_failure`] checks in the same order.
/// The message names the failed stage and gives the tool's final error text.
pub(crate) fn download_failure(
    visible: &str,
    request: &AddRequest,
    compatibility_retry: bool,
    redactions: &[String],
) -> anyhow::Error {
    let phase = classify_download_error(&useful_error(visible, redactions), request).0;
    let summary = useful_error(&final_error_text(visible), redactions);
    let code = if is_forbidden(&summary) {
        crate::error_codes::MED_007
    } else if site_access_blocked(visible) {
        crate::error_codes::MED_008
    } else {
        crate::error_codes::MED_017
    };
    crate::error_codes::coded(
        code,
        download_failure_message(phase, compatibility_retry, &summary),
    )
}

/// The message of a download that stopped in `phase`, a stage [`classify_download_error`] returns.
fn download_failure_message(phase: &str, compatibility_retry: bool, summary: &str) -> String {
    crate::i18n::ui_format!(
        "{0} aşamasında medya indirmesi başarısız (uyumluluk denemesi: {1}/1): {2}",
        "Media download failed at the {0} stage (compatibility attempt: {1}/1): {2}",
        failure_stage_label(phase),
        u8::from(compatibility_retry),
        summary
    )
}

/// The stage a [`download_failure_message`] or a [`failed_in_stage`] names, read in whichever
/// interface language wrote it: the stored message carries the stage by its label only. The label
/// opens the message, after its code; the same words further in are the tool's own text and name
/// nothing.
fn named_download_failure_stage(error: &str) -> Option<&'static str> {
    let text = error.trim_start();
    let text = if crate::error_codes::from_text(text).is_some() {
        text.split_once(char::is_whitespace)
            .map_or("", |(_, rest)| rest.trim_start())
    } else {
        text
    };
    crate::i18n::ui_templates!(
        "{0} aşamasında medya indirmesi başarısız (uyumluluk denemesi: {1}/1): {2}",
        "Media download failed at the {0} stage (compatibility attempt: {1}/1): {2}"
    )
    .into_iter()
    .chain(crate::i18n::ui_templates!(
        "{0} aşamasında {error:#}",
        "{0} stage: {error:#}"
    ))
    .find_map(|template| {
        let (before, rest) = template.split_once("{0}")?;
        let after = &rest[..rest.find('{')?];
        FAILURE_STAGES.into_iter().find_map(|(tr, en)| {
            crate::i18n::wordings(tr, en)
                .any(|stage| text.starts_with(&format!("{before}{stage}{after}")))
                .then_some(tr)
        })
    })
}

/// The stage [`DownloadFailureStages::annotate`] marked: its marker ends the text, as a word of
/// its own. The same words inside the tool's output name nothing.
fn marked_download_failure_phase(error: &str) -> Option<&'static str> {
    let last = error.split_whitespace().next_back()?;
    [
        ("[ssdownload-stage=manifest_root]", "ana liste"),
        ("[ssdownload-stage=manifest_child]", "alt liste"),
        ("[ssdownload-stage=audio]", "seçilen ses"),
        ("[ssdownload-stage=initialization]", "başlatma parçası"),
        ("[ssdownload-stage=media_segment]", "medya parçası"),
    ]
    .into_iter()
    .find_map(|(marker, phase)| (last == marker).then_some(phase))
}

struct Language {
    /// ISO 639-1 two-letter code.
    code: &'static str,
    /// ISO 639-2/T three-letter code, the tag written into media files.
    tag: &'static str,
    /// Other three-letter and deprecated codes that name the same language.
    aliases: &'static [&'static str],
}

const fn language(
    code: &'static str,
    tag: &'static str,
    aliases: &'static [&'static str],
) -> Language {
    Language { code, tag, aliases }
}

/// ISO 639-2/T pairs: yt-dlp 2026.08.19 ISO639Utils; bibliographic and deprecated aliases:
/// Unicode CLDR 48 supplementalMetadata.xml.
const LANGUAGES: &[Language] = &[
    language("aa", "aar", &[]),
    language("ab", "abk", &[]),
    language("ae", "ave", &[]),
    language("af", "afr", &[]),
    language("ak", "aka", &[]),
    language("am", "amh", &[]),
    language("an", "arg", &[]),
    language("ar", "ara", &[]),
    language("as", "asm", &[]),
    language("av", "ava", &[]),
    language("ay", "aym", &[]),
    language("az", "aze", &[]),
    language("ba", "bak", &[]),
    language("be", "bel", &[]),
    language("bg", "bul", &[]),
    language("bh", "bih", &[]),
    language("bi", "bis", &[]),
    language("bm", "bam", &[]),
    language("bn", "ben", &[]),
    language("bo", "bod", &["tib"]),
    language("br", "bre", &[]),
    language("bs", "bos", &[]),
    language("ca", "cat", &[]),
    language("ce", "che", &[]),
    language("ch", "cha", &[]),
    language("co", "cos", &[]),
    language("cr", "cre", &[]),
    language("cs", "ces", &["cze"]),
    language("cu", "chu", &[]),
    language("cv", "chv", &[]),
    language("cy", "cym", &["wel"]),
    language("da", "dan", &[]),
    language("de", "deu", &["ger"]),
    language("dv", "div", &[]),
    language("dz", "dzo", &["adp"]),
    language("ee", "ewe", &[]),
    language("el", "ell", &["gre"]),
    language("en", "eng", &[]),
    language("eo", "epo", &[]),
    language("es", "spa", &[]),
    language("et", "est", &[]),
    language("eu", "eus", &["baq"]),
    language("fa", "fas", &["pe", "per"]),
    language("ff", "ful", &[]),
    language("fi", "fin", &[]),
    language("fj", "fij", &[]),
    language("fo", "fao", &[]),
    language("fr", "fra", &["fre"]),
    language("fy", "fry", &[]),
    language("ga", "gle", &[]),
    language("gd", "gla", &[]),
    language("gl", "glg", &[]),
    language("gn", "grn", &[]),
    language("gu", "guj", &[]),
    language("gv", "glv", &[]),
    language("ha", "hau", &[]),
    language("he", "heb", &["iw"]),
    language("hi", "hin", &[]),
    language("ho", "hmo", &[]),
    language("hr", "hrv", &["scr"]),
    language("ht", "hat", &[]),
    language("hu", "hun", &[]),
    language("hy", "hye", &["arm"]),
    language("hz", "her", &[]),
    language("ia", "ina", &[]),
    language("id", "ind", &["in"]),
    language("ie", "ile", &[]),
    language("ig", "ibo", &[]),
    language("ii", "iii", &[]),
    language("ik", "ipk", &[]),
    language("io", "ido", &[]),
    language("is", "isl", &["ice"]),
    language("it", "ita", &[]),
    language("iu", "iku", &[]),
    language("ja", "jpn", &[]),
    language("jv", "jav", &["jw"]),
    language("ka", "kat", &["geo"]),
    language("kg", "kon", &[]),
    language("ki", "kik", &[]),
    language("kj", "kua", &[]),
    language("kk", "kaz", &[]),
    language("kl", "kal", &[]),
    language("km", "khm", &[]),
    language("kn", "kan", &[]),
    language("ko", "kor", &[]),
    language("kr", "kau", &[]),
    language("ks", "kas", &[]),
    language("ku", "kur", &[]),
    language("kv", "kom", &[]),
    language("kw", "cor", &[]),
    language("ky", "kir", &[]),
    language("la", "lat", &[]),
    language("lb", "ltz", &[]),
    language("lg", "lug", &[]),
    language("li", "lim", &[]),
    language("ln", "lin", &[]),
    language("lo", "lao", &[]),
    language("lt", "lit", &[]),
    language("lu", "lub", &[]),
    language("lv", "lav", &[]),
    language("mg", "mlg", &[]),
    language("mh", "mah", &[]),
    language("mi", "mri", &["mao"]),
    language("mk", "mkd", &["mac"]),
    language("ml", "mal", &[]),
    language("mn", "mon", &[]),
    language("mr", "mar", &[]),
    language("ms", "msa", &["may"]),
    language("mt", "mlt", &[]),
    language("my", "mya", &["bur"]),
    language("na", "nau", &[]),
    language("nb", "nob", &[]),
    language("nd", "nde", &[]),
    language("ne", "nep", &[]),
    language("ng", "ndo", &[]),
    language("nl", "nld", &["dut"]),
    language("nn", "nno", &[]),
    language("no", "nor", &[]),
    language("nr", "nbl", &[]),
    language("nv", "nav", &[]),
    language("ny", "nya", &[]),
    language("oc", "oci", &[]),
    language("oj", "oji", &[]),
    language("om", "orm", &[]),
    language("or", "ori", &[]),
    language("os", "oss", &[]),
    language("pa", "pan", &[]),
    language("pi", "pli", &[]),
    language("pl", "pol", &[]),
    language("ps", "pus", &[]),
    language("pt", "por", &[]),
    language("qu", "que", &[]),
    language("rm", "roh", &[]),
    language("rn", "run", &[]),
    language("ro", "ron", &["mo", "rum"]),
    language("ru", "rus", &[]),
    language("rw", "kin", &[]),
    language("sa", "san", &[]),
    language("sc", "srd", &[]),
    language("sd", "snd", &[]),
    language("se", "sme", &[]),
    language("sg", "sag", &[]),
    language("si", "sin", &[]),
    language("sk", "slk", &["slo"]),
    language("sl", "slv", &[]),
    language("sm", "smo", &[]),
    language("sn", "sna", &[]),
    language("so", "som", &[]),
    language("sq", "sqi", &["alb"]),
    language("sr", "srp", &["scc"]),
    language("ss", "ssw", &[]),
    language("st", "sot", &[]),
    language("su", "sun", &[]),
    language("sv", "swe", &[]),
    language("sw", "swa", &[]),
    language("ta", "tam", &[]),
    language("te", "tel", &[]),
    language("tg", "tgk", &[]),
    language("th", "tha", &[]),
    language("ti", "tir", &[]),
    language("tk", "tuk", &[]),
    language("tl", "tgl", &[]),
    language("tn", "tsn", &[]),
    language("to", "ton", &[]),
    language("tr", "tur", &[]),
    language("ts", "tso", &[]),
    language("tt", "tat", &[]),
    language("tw", "twi", &[]),
    language("ty", "tah", &[]),
    language("ug", "uig", &[]),
    language("uk", "ukr", &[]),
    language("ur", "urd", &[]),
    language("uz", "uzb", &[]),
    language("ve", "ven", &[]),
    language("vi", "vie", &[]),
    language("vo", "vol", &[]),
    language("wa", "wln", &[]),
    language("wo", "wol", &[]),
    language("xh", "xho", &[]),
    language("yi", "yid", &["ji"]),
    language("yo", "yor", &[]),
    language("za", "zha", &[]),
    language("zh", "zho", &["chi"]),
    language("zu", "zul", &[]),
];

/// ISO 639-2 form of a language tag. The MP4 (mov) muxer writes only three-letter codes and
/// silently drops anything else, so a selected "tr" never reaches the file.
fn iso639_2(value: &str) -> String {
    let key = language_key(value);
    match LANGUAGES.iter().find(|language| language.code == key) {
        Some(language) => language.tag.to_owned(),
        None => key,
    }
}

/// Language value written into the container. Matroska keeps any string, the MP4 muxer needs the
/// ISO 639-2 form; normalising for both keeps existing output unchanged and new MP4 files tagged.
fn tag_language(value: &str, container: Option<&str>) -> String {
    if container == Some("mp4") {
        iso639_2(value)
    } else {
        value.to_owned()
    }
}

fn language_key(value: &str) -> String {
    let mut key = value.to_ascii_lowercase();
    if let Some(end) = key.find(['-', '_']) {
        key.truncate(end);
    }
    if let Some(language) = LANGUAGES
        .iter()
        .find(|language| language.tag == key || language.aliases.contains(&key.as_str()))
    {
        key.clear();
        key.push_str(language.code);
    }
    key
}

fn validate_track_selection(request: &AddRequest, info: &MediaInfo) -> Result<()> {
    if !request.audio_tracks.is_empty()
        && (request.audio_format_id.is_some() || request.audio_language.is_some())
    {
        bail!(crate::i18n::ui("Çoklu ses seçimi eski tek ses seçimiyle birlikte kullanılamaz", "Multiple audio selection cannot be used together with the legacy single audio selection"));
    }
    if !request.subtitle_tracks.is_empty()
        && (!request.subtitle_languages.is_empty() || request.subtitle_mode.is_some())
    {
        bail!(crate::i18n::ui("Açık altyazı seçimi eski altyazı seçimiyle birlikte kullanılamaz", "Explicit subtitle selection cannot be used together with the legacy subtitle selection"));
    }
    if !request.external_subtitles.is_empty()
        && (!request.subtitle_tracks.is_empty()
            || !request.subtitle_languages.is_empty()
            || request.subtitle_mode.is_some())
    {
        bail!(crate::i18n::ui(
            "HTML track altyazıları ile çıkarıcı altyazıları aynı istekte karıştırılamaz",
            "HTML track subtitles and extractor subtitles cannot be mixed in one request"
        ));
    }
    if let Some(id) = &request.video_format_id {
        let video = info
            .formats
            .iter()
            .find(|format| format.id == *id && !stream_absent(format.video_codec.as_deref()))
            .ok_or_else(|| {
                anyhow!(crate::i18n::ui("Seçilen görüntü biçimi artık bulunmuyor; başka biçime otomatik geçilmedi", "The selected video format is no longer available; no automatic switch to another format was made"))
            })?;
        if request
            .exact_height
            .is_some_and(|height| video.height != Some(height))
        {
            crate::bail_code!(crate::error_codes::MED_012);
        }
        // yt-dlp keeps the first audio stream of a merge, so a dub beside a video that already
        // carries audio would be dropped silently.
        if request.kind != DownloadKind::Audio
            && request.audio_format_id.is_some()
            && stream_present(video.audio_codec.as_deref())
        {
            bail!(crate::i18n::ui(
                "Ayrı ses parçası yalnız ses içermeyen bir görüntü biçimiyle birleştirilebilir",
                "A separate audio track can only be merged with a video format that has no audio"
            ));
        }
    } else if let Some(height) = request.exact_height {
        if !info
            .formats
            .iter()
            .any(|f| f.height == Some(height) && !stream_absent(f.video_codec.as_deref()))
        {
            crate::bail_code!(
                crate::error_codes::MED_012,
                "{}",
                crate::i18n::ui_format!("Seçilen {height}p kalitesi artık bulunmuyor; başka kaliteye otomatik geçilmedi", "The selected {height}p quality is no longer available; no automatic switch to another quality was made", height = height)
            );
        }
    }

    let mut audio_ids = BTreeSet::new();
    for selection in &request.audio_tracks {
        validate_audio_selection(selection)?;
        if !audio_ids.insert(selection.id.as_str()) {
            crate::bail_code!(crate::error_codes::MED_012);
        }
        let audio = exact_audio_format(info, &selection.id)?;
        if let Some(language) = &selection.language {
            if audio.language.as_deref().map(language_key) != Some(language_key(language)) {
                crate::bail_code!(
                    crate::error_codes::MED_012,
                    "{}",
                    crate::i18n::ui_format!(
                        "Seçilen ses parçasının dili değişti: {0}",
                        "The language of the selected audio track changed: {0}",
                        selection.id
                    )
                );
            }
        }
    }
    if let Some(id) = &request.audio_format_id {
        let audio = exact_audio_format(info, id)?;
        if let Some(language) = &request.audio_language {
            if audio.language.as_deref().map(language_key) != Some(language_key(language)) {
                bail!(crate::i18n::ui(
                    "Seçilen ses parçasının dili değişti",
                    "The language of the selected audio track changed"
                ));
            }
        }
    } else if let Some(language) = &request.audio_language {
        if !info.formats.iter().any(|f| {
            (stream_present(f.audio_codec.as_deref())
                || (stream_absent(f.video_codec.as_deref())
                    && !stream_absent(f.audio_codec.as_deref())))
                && f.language.as_deref().map(language_key) == Some(language_key(language))
        }) {
            crate::bail_code!(crate::error_codes::MED_012);
        }
    }

    let mut subtitle_languages = BTreeSet::new();
    for selection in &request.subtitle_tracks {
        validate_subtitle_selection(selection)?;
        // Variants of a language (`zh-Hans` and `zh-Hant`) are subtitles of their own.
        let variant = selection.language.to_ascii_lowercase().replace('_', "-");
        if !subtitle_languages.insert(variant) {
            bail!(
                "{}",
                crate::i18n::ui_format!("Aynı dil için manuel ve otomatik altyazı birlikte veya yinelenerek seçilemez: {0}", "Manual and automatic subtitles for the same language cannot be selected together or twice: {0}", selection.language)
            );
        }
        if !info.subtitle_tracks.iter().any(|track| {
            track.language == selection.language && track.automatic == selection.automatic
        }) {
            crate::bail_code!(
                crate::error_codes::MED_012,
                "{}",
                crate::i18n::ui_format!(
                    "Seçilen altyazı artık bulunmuyor: {0}",
                    "The selected subtitle is no longer available: {0}",
                    selection.language
                )
            );
        }
        // Asked for both kinds, yt-dlp takes the manual subtitle wherever there is one.
        let replaced = selection.automatic
            && request.subtitle_tracks.iter().any(|track| !track.automatic)
            && info
                .subtitle_tracks
                .iter()
                .any(|track| track.language == selection.language && !track.automatic);
        if replaced {
            crate::bail_code!(
                crate::error_codes::MED_012,
                "{}",
                crate::i18n::ui_format!(
                    "Kaynakta {0} dili için manuel altyazı da var; bu dilin otomatik altyazısı başka bir manuel altyazıyla birlikte indirilemez. {0} için manuel altyazıyı seçin.",
                    "The source also has manual subtitles in {0}, so the automatic ones cannot be downloaded together with another manual subtitle. Choose the manual subtitles for {0}.",
                    selection.language
                )
            );
        }
    }
    // Legacy CLI subtitle patterns keep yt-dlp semantics; the popup sends exact codes.
    for language in request.subtitle_languages.iter().filter(|language| {
        request.subtitle_mode.is_some()
            || !(language.as_str() == "all" || language.contains(['*', '.']))
    }) {
        let exists = info.subtitle_tracks.iter().any(|s| {
            &s.language == language
                && match request.subtitle_mode.as_deref() {
                    Some("manual") => !s.automatic,
                    Some("automatic") => s.automatic,
                    _ => true,
                }
        });
        if !exists {
            crate::bail_code!(
                crate::error_codes::MED_012,
                "{}",
                crate::i18n::ui_format!(
                    "Seçilen altyazı bulunamadı: {language}",
                    "The selected subtitle was not found: {language}",
                    language = language
                )
            );
        }
    }
    Ok(())
}

fn exact_audio_format<'a>(info: &'a MediaInfo, id: &str) -> Result<&'a MediaFormat> {
    info.formats
        .iter()
        .find(|format| {
            format.id == id
                && stream_absent(format.video_codec.as_deref())
                && !stream_absent(format.audio_codec.as_deref())
        })
        .ok_or_else(|| {
            anyhow!(
                "{}",
                crate::i18n::ui_format!(
                    "Seçilen ses parçası artık bulunmuyor: {id}",
                    "The selected audio track is no longer available: {id}",
                    id = id
                )
            )
        })
}

fn validate_audio_selection(selection: &AudioSelection) -> Result<()> {
    validate_format_id(
        &selection.id,
        crate::i18n::ui("Ses format kimliği", "Audio format id"),
    )?;
    if let Some(language) = &selection.language {
        validate_language(language, crate::i18n::ui("Ses dili", "Audio language"))?;
    }
    Ok(())
}

fn validate_subtitle_selection(selection: &SubtitleSelection) -> Result<()> {
    validate_language(
        &selection.language,
        crate::i18n::ui("Altyazı dili", "Subtitle language"),
    )
}

fn selected_tracks_format(request: &AddRequest, info: &MediaInfo) -> Result<String> {
    validate_track_selection(request, info)?;
    let sizes = match (request.exact_height, request.max_height) {
        (Some(exact), _) => vec![format!("[height={exact}]")],
        (None, Some(maximum)) => height_limit_filters(maximum).to_vec(),
        (None, None) => vec![String::new()],
    };
    let picked = if let Some(id) = &request.video_format_id {
        Some(id.clone())
    } else if request.kind == DownloadKind::Video && request.container.as_deref() == Some("mp4") {
        Some(best_mp4_video(request, info)?.id.clone())
    } else {
        None
    };
    // The picked format, or the best one of the sizes in the order they are tried, each followed
    // by `rest`.
    let video_with = |rest: &str| match &picked {
        Some(id) => format!("{id}{rest}"),
        None => sizes
            .iter()
            .map(|size| format!("bestvideo{size}{rest}"))
            .collect::<Vec<_>>()
            .join("/"),
    };
    let language = request
        .audio_language
        .as_ref()
        .map(|l| format!("[language={l}]"))
        .unwrap_or_default();
    if !request.audio_tracks.is_empty() {
        if request.kind != DownloadKind::Video {
            bail!(crate::i18n::ui(
                "Çoklu ses seçimi yalnız video çıktısında kullanılabilir",
                "Multiple audio selection is only available for video output"
            ));
        }
        if let Some(selected) = request
            .video_format_id
            .as_ref()
            .and_then(|id| info.formats.iter().find(|format| format.id == *id))
        {
            if stream_present(selected.audio_codec.as_deref()) {
                bail!(crate::i18n::ui("Ayrı ses parçaları yalnız ses içermeyen bir görüntü biçimiyle birleştirilebilir", "Separate audio tracks can only be merged with a video format that has no audio"));
            }
        }
        let audio = request
            .audio_tracks
            .iter()
            .map(|track| track.id.as_str())
            .collect::<Vec<_>>()
            .join("+");
        return Ok(video_with(&format!("+{audio}")));
    }
    if let Some(id) = &request.audio_format_id {
        if request.kind == DownloadKind::Audio {
            return Ok(id.clone());
        }
        return Ok(video_with(&format!("+{id}")));
    }
    if request.kind == DownloadKind::Audio {
        return Ok(format!("bestaudio{language}/best{language}"));
    }
    if request.audio_language.is_some() {
        if request.container.as_deref() == Some("mp4") {
            let audio = best_mp4_audio(request, info)?;
            return Ok(if request.playlist {
                playlist_mp4_selector(request, true)
            } else {
                video_with(&format!("+{}", audio.id))
            });
        }
        return Ok(match &picked {
            Some(id) => std::iter::once(format!("{id}+bestaudio{language}"))
                .chain(sizes.iter().map(|size| format!("best{size}{language}")))
                .collect::<Vec<_>>()
                .join("/"),
            None => sizes
                .iter()
                .map(|size| format!("bestvideo{size}+bestaudio{language}/best{size}{language}"))
                .collect::<Vec<_>>()
                .join("/"),
        });
    }
    if let Some(id) = &request.video_format_id {
        let selected = info
            .formats
            .iter()
            .find(|format| format.id == *id)
            .context(crate::i18n::ui(
                "Seçilen görüntü biçimi bulunamadı",
                "The selected video format was not found",
            ))?;
        if stream_present(selected.audio_codec.as_deref()) || !audio_offered(info) {
            return Ok(id.clone());
        }
        if request.container.as_deref() == Some("mp4") {
            return Ok(format!("{id}+{}", best_mp4_audio(request, info)?.id));
        }
        return Ok(format!("{id}+bestaudio"));
    }
    if !audio_offered(info) {
        return Ok(video_with(""));
    }
    if request.container.as_deref() == Some("mp4") {
        let audio = best_mp4_audio(request, info)?;
        return Ok(video_with(&format!("+{}", audio.id)));
    }
    Ok(sizes
        .iter()
        .map(|size| format!("bestvideo{size}+bestaudio/best{size}"))
        .collect::<Vec<_>>()
        .join("/"))
}

fn reject_unsafe_media_headers(headers: &std::collections::BTreeMap<String, String>) -> Result<()> {
    if headers.keys().any(|name| {
        name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("cookie")
    }) {
        bail!(crate::i18n::ui("Authorization veya Cookie başlığı tek medya başlık bloğuyla ana kaynak, alt liste ve parça sunucularına güvenle sınırlandırılamaz. Kaynak kapsamlı oturum çerezleri veya imzalı bağlantı kullanın.", "An Authorization or Cookie header cannot be safely limited to the main source, sub-playlist and segment servers with a single media header block. Use source-scoped session cookies or a signed link."));
    }
    Ok(())
}

/// An id is embedded in the `--format` expression, so it may not hold a selector operator or
/// bracket. `=` stays allowed: DASH ids such as `video=1500000` carry it and yt-dlp reads it as
/// part of the id.
fn validate_format_id(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 200
        || !value.chars().all(|character| {
            character.is_alphanumeric() || matches!(character, '-' | '_' | '.' | '=')
        })
    {
        bail!(
            "{}",
            crate::i18n::ui_format!("{label} geçersiz", "{label} is invalid", label = label)
        );
    }
    Ok(())
}

fn validate_language(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    {
        bail!(
            "{}",
            crate::i18n::ui_format!("{label} geçersiz", "{label} is invalid", label = label)
        );
    }
    Ok(())
}

fn validate_external_subtitles(values: &[ExternalSubtitle]) -> Result<()> {
    if values.iter().filter(|subtitle| subtitle.is_default).count() > 1 {
        bail!(crate::i18n::ui(
            "Yalnız bir harici altyazı varsayılan olabilir",
            "Only one external subtitle can be the default"
        ));
    }
    let mut identities = BTreeSet::new();
    for subtitle in values {
        validate_web_url(&subtitle.url)?;
        validate_language(
            &subtitle.language,
            crate::i18n::ui("Harici altyazı dili", "External subtitle language"),
        )?;
        if !matches!(subtitle.kind.as_str(), "subtitles" | "captions") {
            bail!(crate::i18n::ui(
                "Harici track türü yalnız subtitles veya captions olabilir",
                "The external track kind can only be subtitles or captions"
            ));
        }
        if subtitle.label.len() > 200
            || subtitle
                .label
                .bytes()
                .any(|byte| matches!(byte, 0 | b'\r' | b'\n'))
        {
            bail!(crate::i18n::ui(
                "Harici altyazı etiketi geçersiz",
                "The external subtitle label is invalid"
            ));
        }
        crate::validation::validate_headers(&subtitle.headers)?;
        reject_unsafe_media_headers(&subtitle.headers)?;
        if let Some(referer) = &subtitle.referer {
            validate_web_url(referer)?;
        }
        if !identities.insert((&subtitle.url, &subtitle.language, &subtitle.kind)) {
            bail!(crate::i18n::ui(
                "Aynı harici altyazı birden fazla kez seçilemez",
                "The same external subtitle cannot be selected more than once"
            ));
        }
    }
    Ok(())
}

fn audio_conversion(request: &AddRequest) -> Result<Option<&'static str>> {
    if request.kind != DownloadKind::Audio {
        return Ok(None);
    }
    let value = request
        .audio_format
        .as_deref()
        .unwrap_or("original")
        .trim()
        .to_ascii_lowercase();
    match value.as_str() {
        "" | "original" | "best" => Ok(None),
        "mp3" => Ok(Some("mp3")),
        "m4a" => Ok(Some("m4a")),
        "opus" => Ok(Some("opus")),
        "flac" => Ok(Some("flac")),
        other => bail!(
            "{}",
            crate::i18n::ui_format!("Desteklenmeyen ses çıktısı: {other}. Kullanılabilir seçenekler: original, MP3, M4A, Opus, FLAC", "Unsupported audio output: {other}. Available options: original, MP3, M4A, Opus, FLAC", other = other)
        ),
    }
}

fn validate_subtitle_languages(values: &[String]) -> Result<String> {
    let mut valid = Vec::with_capacity(values.len());
    for value in values {
        let value = value.trim();
        if value.is_empty()
            || value.len() > 64
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'*'))
        {
            bail!(
                "{}",
                crate::i18n::ui_format!(
                    "Geçersiz altyazı dili seçimi: {value}",
                    "Invalid subtitle language selection: {value}",
                    value = value
                )
            );
        }
        valid.push(value);
    }
    Ok(valid.join(","))
}

#[cfg(test)]
mod hls_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod verify_tests;
#[cfg(test)]
mod output_validation_tests {
    use super::*;

    #[test]
    fn a_download_takes_the_pickers_analysis_of_the_same_source_once() {
        let picked = InspectRequest {
            url: "https://media.example/master.m3u8".into(),
            referer: Some("https://site.example/".into()),
            ..InspectRequest::default()
        };
        let analysis = json!({"title": "Film", "formats": [{"format_id": "hd", "url": "https://media.example/hd.m3u8"}]});
        let other = InspectRequest {
            referer: None,
            ..picked.clone()
        };

        let embedded = InspectRequest {
            top_page_url: Some("https://site.example/watch".into()),
            ..picked.clone()
        };

        remember_inspection(&picked, &analysis, None);
        // A different source neither gets nor discards it.
        assert!(reuse_inspection(&other).is_none());
        // The page that embeds the source is part of what shapes the analysis.
        assert!(reuse_inspection(&embedded).is_none());
        let (value, info) = reuse_inspection(&picked).expect("the picker's analysis");
        assert_eq!(value, analysis);
        assert_eq!(info.title, "Film");
        assert_eq!(info.analysed_url, None);
        // Taken once: a retry analyzes afresh.
        assert!(reuse_inspection(&picked).is_none());

        // The address the tool analysed travels with the analysis.
        remember_inspection(&embedded, &analysis, Some("https://site.example/watch"));
        let (_, info) = reuse_inspection(&embedded).expect("the analysis of the page");
        assert_eq!(
            info.analysed_url.as_deref(),
            Some("https://site.example/watch")
        );

        remember_inspection(&picked, &analysis, None);
        if let Some((_, at, _, _)) = RECENT_INSPECTION.lock().unwrap().as_mut() {
            *at = Instant::now() - INSPECTION_REUSE;
        }
        assert!(reuse_inspection(&picked).is_none());
    }
    use serde_json::json;
    #[test]
    fn output_validation_rejects_missing_audio_and_wrong_duration_or_quality() {
        let request = AddRequest {
            kind: DownloadKind::Video,
            max_height: Some(360),
            ..Default::default()
        };
        let info = MediaInfo {
            duration: Some(10.0),
            ..Default::default()
        };
        let mut probe = json!({"streams":[{"codec_type":"video","codec_name":"h264","height":360}],"format":{"duration":"10"}});
        assert!(validate_probe(&probe, &request, &info).is_err());
        probe["streams"]
            .as_array_mut()
            .unwrap()
            .push(json!({"codec_type":"audio","codec_name":"aac"}));
        assert!(validate_probe(&probe, &request, &info).is_ok());
        probe["format"]["duration"] = json!("3");
        assert!(validate_probe(&probe, &request, &info).is_err());
        probe["format"]["duration"] = json!("10");
        probe["streams"][0]["height"] = json!(720);
        assert!(validate_probe(&probe, &request, &info).is_err());
    }

    #[test]
    fn explicit_silence_is_distinct_from_unknown_or_previously_expected_audio() {
        let mut request = AddRequest {
            kind: DownloadKind::Video,
            ..Default::default()
        };
        let probe = json!({"streams":[{"codec_type":"video","codec_name":"h264"}],"format":{"duration":"2"}});
        let info = media_info_from_json(
            &json!({"formats":[{"format_id":"v","vcodec":"h264","acodec":"none"}]}),
        )
        .unwrap();
        assert!(validate_probe(&probe, &request, &info).is_ok());
        assert!(validate_probe(&probe, &request, &MediaInfo::default()).is_err());
        request.expected_audio = Some(true);
        assert!(validate_probe(&probe, &request, &info).is_err());
        request.format_id = Some("v".into());
        // No identified audio stream anywhere in the manifest: pairing with
        // bestaudio would make yt-dlp fail before any byte is downloaded.
        assert_eq!(format_selector(&request, &info).unwrap(), "v");
    }

    #[test]
    fn media_request_preserves_full_observed_referer() {
        let referer = "https://example.test/watch/film?id=12";
        let input = SensitiveInputs::create(
            "https://cdn.test/film.m3u8",
            &Default::default(),
            Some(referer),
            None,
            &[],
        )
        .unwrap();
        assert!(std::str::from_utf8(&input.config)
            .unwrap()
            .contains(referer));
    }

    #[test]
    fn partition_cookies_need_the_page_context_and_never_a_referer() {
        let media = "https://cdn.test/master.m3u8";
        let page = "https://watch.example.test/title";
        let consent = ScopedCookie {
            name: "sid".into(),
            value: "private".into(),
            domain: "cdn.test".into(),
            path: "/".into(),
            secure: true,
            host_only: true,
            store_id: Some("profile-1".into()),
            partition_key: Some("https://example.test".into()),
            ..Default::default()
        };
        let authorized = |page_url: Option<&str>, referer: Option<&str>| {
            SensitiveInputs::create(
                media,
                &Default::default(),
                referer,
                page_url,
                std::slice::from_ref(&consent),
            )
            .map(|input| std::str::from_utf8(&input.config).unwrap().to_owned())
        };

        // The browser handed this off from the page and observed no Referer at all: the
        // partitioned cookie still reaches yt-dlp, and the page never becomes a Referer.
        let input = SensitiveInputs::create(
            media,
            &Default::default(),
            None,
            Some(page),
            std::slice::from_ref(&consent),
        )
        .unwrap();
        let config = std::str::from_utf8(&input.config).unwrap();
        assert!(config.contains("--cookies"));
        assert!(!config.contains("--referer"));
        assert!(!config.contains(page));
        let jar = std::fs::read_to_string(input.cookie_jar.as_ref().unwrap()).unwrap();
        assert!(jar.starts_with("# Netscape HTTP Cookie File"));
        assert!(jar.contains("\tsid\tprivate"));

        // No page means no context to authorize the partition: the request is refused
        // instead of sending the cookie unscoped or silently dropping it.
        assert!(authorized(None, None).is_err());
        assert!(authorized(Some(""), None).is_err());
        // An independently observed Referer is not the page the cookie was collected on,
        // even when its host would satisfy the partition key.
        assert!(authorized(None, Some(page)).is_err());
        assert!(authorized(Some("https://elsewhere.test/title"), Some(page)).is_err());
        // A supplied page must be a real web source page before it authorizes anything.
        for invalid in ["not a url", "file:///C:/page.html"] {
            assert!(authorized(Some(invalid), None).is_err());
        }
        // Two different partitions still cannot be combined in one request.
        let mut other_partition = consent.clone();
        other_partition.name = "other".into();
        other_partition.partition_key = Some("https://second.example.test".into());
        assert!(SensitiveInputs::create(
            media,
            &Default::default(),
            None,
            Some(page),
            &[consent.clone(), other_partition],
        )
        .is_err());

        // The matching page authorizes the cookie, while its own network Referer keeps the
        // exactly observed value.
        let referer = "https://embed.other.test/frame";
        let config = authorized(Some(page), Some(referer)).unwrap();
        assert!(config.contains("--cookies"));
        assert!(config.contains(referer));
    }

    #[test]
    fn bounded_source_tolerance_rejects_minute_truncation_but_accepts_segment_drift() {
        let request = AddRequest {
            kind: DownloadKind::Video,
            expected_audio: Some(true),
            ..Default::default()
        };
        let info = MediaInfo {
            duration: Some(6024.290),
            duration_tolerance: Some(6.25),
            ..Default::default()
        };
        let mut probe = json!({"streams":[
            {"codec_type":"video","codec_name":"h264","start_time":"0","duration":"6023.0646"},
            {"codec_type":"audio","codec_name":"aac","start_time":"0.021","duration":"6023.00"}
        ],"format":{"start_time":"0","duration":"6023.0646"}});
        assert!(validate_probe(&probe, &request, &info).is_ok());
        probe["format"]["duration"] = json!("5964.0");
        assert!(validate_probe(&probe, &request, &info).is_err());
    }

    #[test]
    fn whole_second_metadata_does_not_excuse_truncated_media() {
        let request = AddRequest {
            kind: DownloadKind::Video,
            expected_audio: Some(true),
            ..Default::default()
        };
        let mut info = MediaInfo {
            duration: Some(6023.0),
            ..Default::default()
        };
        let mut probe = json!({"streams":[
            {"codec_type":"video","codec_name":"h264","start_time":"0.021","duration":"6024.269"},
            {"codec_type":"audio","codec_name":"aac","start_time":"0","duration":"6024.277"}
        ],"format":{"start_time":"0","duration":"6024.290"}});
        assert!(validate_probe(&probe, &request, &info).is_ok());
        probe["format"]["duration"] = json!("6022.49");
        assert!(validate_probe(&probe, &request, &info).is_err());
        probe["format"]["duration"] = json!("6024.51");
        assert!(validate_probe(&probe, &request, &info).is_err());
        info.duration = Some(6023.0646);
        probe["format"]["duration"] = json!("6024.290");
        assert!(validate_probe(&probe, &request, &info).is_err());
    }

    #[test]
    fn timestamp_units_cover_vfr_end_alignment_without_percentages() {
        let request = AddRequest {
            kind: DownloadKind::Video,
            expected_audio: Some(true),
            ..Default::default()
        };
        let info = MediaInfo {
            duration: Some(12.0),
            duration_tolerance: Some(0.5),
            ..Default::default()
        };
        let probe = json!({"streams":[
            {"codec_type":"video","codec_name":"h264","time_base":"1/90000","start_pts":0,"duration_ts":1080000},
            {"codec_type":"audio","codec_name":"aac","time_base":"1/48000","start_pts":1024,"duration_ts":575000}
        ],"format":{}});
        assert!(validate_probe(&probe, &request, &info).is_ok());
    }

    #[test]
    fn clean_independent_stream_tail_is_bounded_without_hiding_a_different_cut() {
        let request = AddRequest {
            kind: DownloadKind::Video,
            expected_audio: Some(true),
            ..Default::default()
        };
        let mut info = MediaInfo::default();
        let mut probe = json!({"streams":[
            {"codec_type":"video","codec_name":"h264","start_time":"0","duration":"5604.5"},
            {"codec_type":"audio","codec_name":"aac","start_time":"0","duration":"5602.7"}
        ],"format":{"start_time":"0","duration":"5604.5"}});
        assert!(validate_probe(&probe, &request, &info).is_err());
        let mut source = PinnedMediaSource {
            inspection: json!({}),
            manifests: vec![PinnedManifest {
                marker: "selected".into(),
                body: "#EXTM3U\n#EXTINF:1.75,\nsegment.ts\n#EXT-X-ENDLIST\n".into(),
            }],
            dash_formats: Vec::new(),
        };
        info.duration_tolerance = pinned_hls_duration_tolerance(&source);
        assert!(validate_probe(&probe, &request, &info).is_ok());
        source.manifests[0].body = "#EXTM3U\n#EXTINF:NaN,\nsegment.ts\n#EXT-X-ENDLIST\n".into();
        info.duration_tolerance = pinned_hls_duration_tolerance(&source);
        assert!(validate_probe(&probe, &request, &info).is_err());

        info.duration_tolerance = Some(1.5);
        probe["streams"][1]["duration"] = json!(5600.0);
        assert!(validate_probe(&probe, &request, &info).is_err());
    }

    /// What ffprobe reports for a 20 s progressive MP4 (H.264 and AAC at 44.1 kHz, made with
    /// FFmpeg) whose audio was cut to `audio_seconds`; the container lasts as long as its longest
    /// stream.
    fn progressive_mp4_probe(audio_seconds: f64) -> Value {
        json!({"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","height":180,"time_base":"1/12800",
             "start_pts":0,"start_time":"0.000000","duration_ts":256000,"duration":"20.000000"},
            {"index":1,"codec_type":"audio","codec_name":"aac","time_base":"1/44100",
             "start_pts":0,"start_time":"0.000000",
             "duration_ts":(audio_seconds * 44100.0).round() as u64,
             "duration":format!("{audio_seconds:.6}")}
        ],"format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2","start_time":"0.000000",
                    "duration":format!("{:.6}", audio_seconds.max(20.0))}})
    }

    #[test]
    fn a_progressive_file_whose_audio_stops_a_little_before_its_picture_passes() {
        let request = AddRequest {
            kind: DownloadKind::Video,
            expected_audio: Some(true),
            ..Default::default()
        };
        let info = MediaInfo {
            duration: Some(20.0),
            ..Default::default()
        };
        for audio_seconds in [20.0, 19.3, 18.6] {
            let probe = progressive_mp4_probe(audio_seconds);
            validate_probe(&probe, &request, &info)
                .unwrap_or_else(|error| panic!("{audio_seconds} s of audio: {error:#}"));
        }
    }

    #[test]
    fn a_lost_or_repeated_stretch_of_audio_still_fails_the_stream_lengths() {
        let request = AddRequest {
            kind: DownloadKind::Video,
            expected_audio: Some(true),
            ..Default::default()
        };
        let info = MediaInfo::default();
        // 15.0 s: the audio lacks a 5 s stretch, at the end or in the middle (the rest moved up);
        // 18.0 s: a 2 s hole; 25.0 s: a 5 s stretch repeated.
        for audio_seconds in [15.0, 18.0, 25.0] {
            let probe = progressive_mp4_probe(audio_seconds);
            let error = validate_probe(&probe, &request, &info)
                .expect_err(&format!("{audio_seconds} s of audio"));
            assert_eq!(
                crate::error_codes::code_of(&error),
                Some(crate::error_codes::TRF_012),
                "{error:#}"
            );
            assert!(
                error
                    .to_string()
                    .contains(&format!("ses akışı 1: {audio_seconds:.1} sn")),
                "{error:#}"
            );
        }
        // A source with fragment timing is held to that timing.
        let info = MediaInfo {
            duration_tolerance: Some(0.5),
            ..Default::default()
        };
        assert!(validate_probe(&progressive_mp4_probe(19.3), &request, &info).is_err());
    }

    #[test]
    fn audio_from_a_source_without_a_picture_may_not_end_before_the_source_duration() {
        let request = AddRequest {
            kind: DownloadKind::Audio,
            audio_format: Some("mp3".into()),
            ..Default::default()
        };
        let format = |id: &str, video_codec: &str| MediaFormat {
            id: id.into(),
            video_codec: Some(video_codec.into()),
            audio_codec: Some("aac".into()),
            ..Default::default()
        };
        let source = |formats: Vec<MediaFormat>| MediaInfo {
            duration: Some(20.0),
            formats,
            ..Default::default()
        };
        // ffprobe of an MP3 that lasts 19.3 s.
        let mp3 = json!({"streams":[{"index":0,"codec_type":"audio","codec_name":"mp3",
            "time_base":"1/14112000","start_pts":353600,"start_time":"0.025057",
            "duration":"19.300000"}],
          "format":{"format_name":"mp3","start_time":"0.025057","duration":"19.300000"}});

        // Every format of the source lacks a picture: the audio is held to the tolerance.
        let audio_only = source(vec![format("140", "none"), format("251", "none")]);
        let error = validate_probe(&mp3, &request, &audio_only).unwrap_err();
        assert!(
            error.to_string().contains("erken bitiş toleransı 0.500 sn"),
            "{error:#}"
        );
        // One format with a picture, or formats that do not say, keep the allowance.
        validate_probe(
            &mp3,
            &request,
            &source(vec![format("140", "none"), format("137", "avc1.640028")]),
        )
        .unwrap();
        let mut unsaid = format("0", "none");
        unsaid.video_codec = None;
        validate_probe(&mp3, &request, &source(vec![unsaid])).unwrap();
        // The tolerance itself does not move for an audio-only source.
        validate_probe(
            &json!({"streams":[{"index":0,"codec_type":"audio","codec_name":"mp3",
                "time_base":"1/14112000","start_pts":353600,"start_time":"0.025057",
                "duration":"19.700000"}],
              "format":{"format_name":"mp3","start_time":"0.025057","duration":"19.700000"}}),
            &request,
            &audio_only,
        )
        .unwrap();
    }

    #[test]
    fn audio_extracted_from_a_file_with_short_audio_may_end_before_the_source_duration() {
        let request = AddRequest {
            kind: DownloadKind::Audio,
            audio_format: Some("mp3".into()),
            ..Default::default()
        };
        let info = MediaInfo {
            duration: Some(20.0),
            ..Default::default()
        };
        // ffprobe of the MP3 that FFmpeg made from the audio of a 20 s file whose audio lasts
        // 19.3 s: the encoder delay moves the start by 25 ms, the length is the audio's.
        let mp3 = |seconds: f64| {
            json!({"streams":[{"index":0,"codec_type":"audio","codec_name":"mp3",
                "time_base":"1/14112000","start_pts":353600,"start_time":"0.025057",
                "duration":format!("{seconds:.6}")}],
              "format":{"format_name":"mp3","start_time":"0.025057",
                "duration":format!("{seconds:.6}")}})
        };
        validate_probe(&mp3(19.3), &request, &info).unwrap();
        validate_probe(&mp3(18.6), &request, &info).unwrap();
        let error = validate_probe(&mp3(15.0), &request, &info).unwrap_err();
        assert!(
            error.to_string().contains("erken bitiş toleransı 1.500 sn"),
            "{error:#}"
        );
        // The tolerance for a late end does not change.
        assert!(validate_probe(&mp3(22.0), &request, &info).is_err());
    }

    #[test]
    fn declared_lengths_need_every_selected_stream_as_a_finished_pinned_hls_playlist() {
        let finished = "#EXTM3U
#EXTINF:6.0,
a.ts
#EXTINF:4.0,
b.ts
#EXT-X-ENDLIST
";
        let mut source = PinnedMediaSource {
            // A muxed format with unknown codecs counts for both kinds.
            inspection: json!({"formats": [{"format_id": "muxed", "url": "pinned-0"}]}),
            manifests: vec![PinnedManifest {
                marker: "pinned-0".into(),
                body: finished.into(),
            }],
            dash_formats: Vec::new(),
        };
        assert_eq!(
            pinned_hls_declared_durations(&source),
            (vec![10.0], vec![10.0])
        );

        source.dash_formats.push(PinnedDashFormat {
            entry_index: None,
            format_id: "dash-audio".into(),
        });
        assert_eq!(pinned_hls_declared_durations(&source), (vec![], vec![]));
        source.dash_formats.clear();

        source.manifests[0].body = finished.replace(
            "#EXT-X-ENDLIST
",
            "",
        );
        assert_eq!(pinned_hls_declared_durations(&source), (vec![], vec![]));
        source.manifests[0].body = finished.into();

        source.manifests[0].marker = "pinned-1".into();
        assert_eq!(pinned_hls_declared_durations(&source), (vec![], vec![]));
    }

    #[test]
    fn streams_are_held_to_their_own_playlists_when_the_source_declares_different_lengths() {
        let request = AddRequest {
            kind: DownloadKind::Video,
            expected_audio: Some(true),
            ..Default::default()
        };
        let playlist = |length: &str, segments: usize| {
            format!(
                "#EXTM3U
#EXT-X-TARGETDURATION:7
{}#EXT-X-ENDLIST
",
                format!(
                    "#EXTINF:{length},
segment.ts
"
                )
                .repeat(segments)
            )
        };
        let source = |length: &str, video: usize, audio: usize| PinnedMediaSource {
            inspection: json!({"formats": [
                {"format_id": "video", "url": "pinned-0", "vcodec": "avc1.640028", "acodec": "none"},
                {"format_id": "audio", "url": "pinned-1", "vcodec": "none", "acodec": null}
            ]}),
            manifests: vec![
                PinnedManifest {
                    marker: "pinned-0".into(),
                    body: playlist(length, video),
                },
                PinnedManifest {
                    marker: "pinned-1".into(),
                    body: playlist(length, audio),
                },
            ],
            dash_formats: Vec::new(),
        };
        // The audio playlist runs 169 s past the video's, as the source serves it.
        let exact = source("7.04", 999, 1023);
        let mut info = MediaInfo {
            duration: Some(7201.9),
            duration_tolerance: pinned_hls_duration_tolerance(&exact),
            ..Default::default()
        };
        let mut probe = json!({"streams":[
            {"codec_type":"video","codec_name":"h264","start_time":"0","duration":"7032.4"},
            {"codec_type":"audio","codec_name":"aac","start_time":"0","duration":"7201.9"}
        ],"format":{"start_time":"0","duration":"7201.9"}});
        assert!(validate_probe(&probe, &request, &info).is_err());

        (info.declared_video_durations, info.declared_audio_durations) =
            pinned_hls_declared_durations(&exact);
        assert!((info.declared_video_durations[0] - 7032.96).abs() < 1e-6);
        assert!((info.declared_audio_durations[0] - 7201.92).abs() < 1e-6);
        assert!(validate_probe(&probe, &request, &info).is_ok());

        // A lost or repeated fragment still fails against the stream's own playlist.
        probe["streams"][1]["duration"] = json!("7194.9");
        let error = validate_probe(&probe, &request, &info)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("ses akışı 7194.9 sn, kaynak listesi 7201.9 sn"),
            "{error}"
        );
        probe["streams"][1]["duration"] = json!("7201.9");
        probe["streams"][0]["duration"] = json!("7039.9");
        assert!(validate_probe(&probe, &request, &info).is_err());
        // An audio stream cut to the video's length does not pass as the video's playlist.
        probe["streams"][0]["duration"] = json!("7032.4");
        probe["streams"][1]["duration"] = json!("7033.0");
        assert!(validate_probe(&probe, &request, &info).is_err());

        // Whole-second lengths are rounded: an hour of 6.006 s segments listed as 6 passes; a
        // stream one segment short does not, against its counterpart's drift, nor three short
        // against its own playlist.
        let rounded = source("6", 600, 600);
        (info.declared_video_durations, info.declared_audio_durations) =
            pinned_hls_declared_durations(&rounded);
        info.duration_tolerance = pinned_hls_duration_tolerance(&rounded);
        probe["streams"][0]["duration"] = json!("3603.6");
        probe["streams"][1]["duration"] = json!("3603.6");
        assert!(validate_probe(&probe, &request, &info).is_ok());
        probe["streams"][1]["duration"] = json!("3597.6");
        assert!(validate_probe(&probe, &request, &info).is_err());
        probe["streams"][1]["duration"] = json!("3585.6");
        probe["streams"][0]["duration"] = json!("3585.6");
        assert!(validate_probe(&probe, &request, &info).is_err());
    }

    #[test]
    fn a_lone_audio_playlist_does_not_hold_the_audio_to_its_length() {
        let request = AddRequest {
            kind: DownloadKind::Audio,
            ..Default::default()
        };
        // An audio playlist that lists each of its 60 segments as 10 s, the last one of 3 s too;
        // no playlist declares a video.
        let source = PinnedMediaSource {
            inspection: json!({"formats": [
                {"format_id": "audio", "url": "pinned-0", "vcodec": "none", "acodec": "mp4a.40.2"}
            ]}),
            manifests: vec![PinnedManifest {
                marker: "pinned-0".into(),
                body: format!(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:10\n{}#EXT-X-ENDLIST\n",
                    "#EXTINF:10,\nsegment.ts\n".repeat(60)
                ),
            }],
            dash_formats: Vec::new(),
        };
        let mut info = MediaInfo {
            duration: Some(600.0),
            duration_tolerance: pinned_hls_duration_tolerance(&source),
            ..Default::default()
        };
        (info.declared_video_durations, info.declared_audio_durations) =
            pinned_hls_declared_durations(&source);
        assert!(info.declared_video_durations.is_empty());
        let probe = |duration: &str| {
            json!({"streams":[
                {"codec_type":"audio","codec_name":"mp3","start_time":"0","duration":duration}
            ],"format":{"start_time":"0","duration":duration}})
        };
        // The source's duration, here the playlist's, allows a segment's length either way: the
        // 593 s of audio pass, and without one of their segments they do not.
        assert!(validate_probe(&probe("593.0"), &request, &info).is_ok());
        assert!(validate_probe(&probe("583.0"), &request, &info).is_err());
    }

    #[test]
    fn a_lone_video_playlist_does_not_hold_the_video_to_its_length() {
        let request = AddRequest {
            kind: DownloadKind::Video,
            expected_audio: Some(true),
            ..Default::default()
        };
        // The video comes from a finished playlist of 600 segments of 6.006 s, the audio from a
        // format no playlist describes.
        let source = PinnedMediaSource {
            inspection: json!({"formats": [
                {"format_id": "video", "url": "pinned-0", "vcodec": "avc1.640028", "acodec": "none"}
            ]}),
            manifests: vec![PinnedManifest {
                marker: "pinned-0".into(),
                body: format!(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:7\n{}#EXT-X-ENDLIST\n",
                    "#EXTINF:6.006,\nsegment.ts\n".repeat(600)
                ),
            }],
            dash_formats: Vec::new(),
        };
        let mut info = MediaInfo {
            duration: Some(3603.6),
            duration_tolerance: pinned_hls_duration_tolerance(&source),
            ..Default::default()
        };
        (info.declared_video_durations, info.declared_audio_durations) =
            pinned_hls_declared_durations(&source);
        assert!(info.declared_audio_durations.is_empty());
        let probe = |video: &str, audio: &str| {
            json!({"streams":[
                {"codec_type":"video","codec_name":"h264","start_time":"0","duration":video},
                {"codec_type":"audio","codec_name":"aac","start_time":"0","duration":audio}
            ],"format":{"start_time":"0","duration":video}})
        };
        // The audio is held to the video, and both to the source's duration, which allows a
        // segment's length either way.
        assert!(validate_probe(&probe("3603.6", "3603.6"), &request, &info).is_ok());
        assert!(validate_probe(&probe("3603.6", "3590.0"), &request, &info).is_err());
        assert!(validate_probe(&probe("3597.6", "3597.6"), &request, &info).is_ok());
    }

    #[test]
    fn a_stream_without_a_size_is_estimated_from_its_bitrate_and_the_duration() {
        let info = media_info_from_json(&json!({"duration": 1790.0, "formats":[
            {"format_id":"hls-1924","tbr":1924.0,"vcodec":"avc1","acodec":"mp4a"},
            {"format_id":"exact","filesize":5000,"filesize_approx":9000,"tbr":64.0,"vcodec":"none","acodec":"aac"},
            {"format_id":"approx","filesize_approx":7000,"tbr":64.0,"vcodec":"none","acodec":"aac"},
            {"format_id":"audio","vcodec":"none","acodec":"mp4a"}
        ]}))
        .unwrap();
        let size = |id: &str| {
            let format = info.formats.iter().find(|format| format.id == id).unwrap();
            (format.filesize, format.size_estimated)
        };
        assert_eq!(size("hls-1924"), (Some(430_495_000), true));
        assert_eq!(size("exact"), (Some(5000), false));
        assert_eq!(size("approx"), (Some(7000), true));
        assert_eq!(size("audio"), (None, false));
        let unknown_length = media_info_from_json(&json!({"formats":[
            {"format_id":"hls-1924","tbr":1924.0,"vcodec":"avc1","acodec":"mp4a"}
        ]}))
        .unwrap();
        assert_eq!(unknown_length.formats[0].filesize, None);
    }

    #[test]
    fn external_subtitles_are_verified_as_each_container_stores_them() {
        let subtitle = |language: &str| ExternalSubtitle {
            url: "https://cdn.example/sub.vtt".into(),
            language: language.into(),
            kind: "subtitles".into(),
            ..ExternalSubtitle::default()
        };
        let request = |container: &str, subtitles: Vec<ExternalSubtitle>| AddRequest {
            kind: DownloadKind::Video,
            container: Some(container.into()).filter(|value: &String| !value.is_empty()),
            external_subtitles: subtitles,
            ..Default::default()
        };
        let probe_format = |format: &str, subtitles: &[(Option<&str>, i64)]| {
            let mut streams = vec![
                json!({"codec_type":"video","codec_name":"h264","start_time":"0","duration":"60"}),
                json!({"codec_type":"audio","codec_name":"aac","start_time":"0","duration":"60"}),
            ];
            for (language, default) in subtitles {
                let mut stream = json!({"codec_type":"subtitle","codec_name":"mov_text","disposition":{"default": default}});
                if let Some(language) = language {
                    stream["tags"] = json!({"language": language});
                }
                streams.push(stream);
            }
            json!({"streams": streams, "format": {"format_name": format, "start_time":"0","duration":"60"}})
        };
        let probe =
            |subtitles: &[(Option<&str>, i64)]| probe_format("mov,mp4,m4a,3gp,3g2,mj2", subtitles);
        let probe_mkv =
            |subtitles: &[(Option<&str>, i64)]| probe_format("matroska,webm", subtitles);
        let info = MediaInfo::default();
        // ffmpeg's MP4 muxer enables the first subtitle when none is default; it reads back
        // as default (checked with the bundled ffmpeg/ffprobe).
        let mp4 = request("mp4", vec![subtitle("tr"), subtitle("en")]);
        assert!(validate_probe(&probe(&[(Some("tur"), 1), (Some("eng"), 0)]), &mp4, &info).is_ok());
        assert!(
            validate_probe(&probe(&[(Some("tur"), 0), (Some("eng"), 0)]), &mp4, &info).is_err()
        );
        let chosen = request(
            "mp4",
            vec![
                subtitle("tr"),
                ExternalSubtitle {
                    is_default: true,
                    ..subtitle("en")
                },
            ],
        );
        assert!(validate_probe(
            &probe(&[(Some("tur"), 0), (Some("eng"), 1)]),
            &chosen,
            &info
        )
        .is_ok());
        assert!(validate_probe(
            &probe(&[(Some("tur"), 1), (Some("eng"), 1)]),
            &chosen,
            &info
        )
        .is_err());
        // Without a container the source's MP4 is kept, and it enables its first subtitle too.
        let kept = request("", vec![subtitle("tr"), subtitle("en")]);
        assert!(
            validate_probe(&probe(&[(Some("tur"), 1), (Some("eng"), 0)]), &kept, &info).is_ok()
        );
        assert!(
            validate_probe(&probe(&[(Some("tur"), 0), (Some("eng"), 0)]), &kept, &info).is_err()
        );
        // Matroska writes no tag for an undetermined language, and keeps the flag as set.
        let mkv = request("mkv", vec![subtitle("und")]);
        assert!(validate_probe(&probe_mkv(&[(None, 0)]), &mkv, &info).is_ok());
        assert!(validate_probe(&probe_mkv(&[(None, 1)]), &mkv, &info).is_err());
        let turkish = request("mkv", vec![subtitle("tr")]);
        assert!(validate_probe(&probe_mkv(&[(None, 0)]), &turkish, &info).is_err());
        assert!(validate_probe(&probe_mkv(&[(Some("tur"), 0)]), &turkish, &info).is_ok());
    }

    #[test]
    fn subtitle_cues_ffmpeg_cannot_store_are_dropped_or_joined() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\nOne\n\n\
                   2\n00:00:03,50 --> 00:00:03,50\nInvisible\n\n\
                   3\n00:00:04,000 --> 00:00:05,000\nWhere\n\n\
                   4\n00:00:04,000 --> 00:00:06,000\nwhere.\n\n\
                   5\n00:00:04,000 --> 00:00:05,000\nWhere\n\n\
                   6\n00:00:05,500 --> 00:00:07,000\nOverlap\n";
        assert_eq!(
            without_unmuxable_cues(srt).unwrap(),
            "1\n00:00:01,000 --> 00:00:02,000\nOne\n\n\
             3\n00:00:04,000 --> 00:00:06,000\nWhere\nwhere.\n\n\
             6\n00:00:05,500 --> 00:00:07,000\nOverlap\n"
        );
        let vtt =
            "\u{feff}WEBVTT\r\n\r\nintro\r\n00:00:01.000 --> 00:00:02.000 align:start\r\nA\r\n\r\n\
                   00:00:01.000 --> 00:00:03.000 line:0\r\nB\r\n";
        assert_eq!(
            without_unmuxable_cues(vtt).unwrap(),
            "\u{feff}WEBVTT\n\nintro\n00:00:01.000 --> 00:00:03.000 align:start\nA\nB\n"
        );
        let clean =
            "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nA\n\n00:00:02.000 --> 00:00:04.000\nB\n";
        assert_eq!(without_unmuxable_cues(clean), None);
    }

    #[test]
    fn cue_rewrites_read_lines_and_times_as_ffmpeg_does() {
        // A line of spaces stays inside its cue instead of becoming a cue break.
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:01.000\nGone\n\n\
                   00:00:02.000 --> 00:00:03.000\nA\n \nB\n";
        assert_eq!(
            without_unmuxable_cues(vtt).unwrap(),
            "WEBVTT\n\n00:00:02.000 --> 00:00:03.000\nA\n \nB\n"
        );
        // FFmpeg reads `,5` as 5 ms, so both cues start at 2.005 s and become one.
        let srt = "1\n00:00:02,5 --> 00:00:03,000\nA\n\n2\n00:00:02,005 --> 00:00:04,000\nB\n";
        assert_eq!(
            without_unmuxable_cues(srt).unwrap(),
            "1\n00:00:02,5 --> 00:00:04,000\nA\nB\n"
        );
    }

    #[test]
    fn multiple_audio_ids_languages_and_defaults_are_all_exact() {
        let info = media_info_from_json(&json!({"formats":[
            {"format_id":"v","height":720,"vcodec":"h264","acodec":"none"},
            {"format_id":"en-a","vcodec":"none","acodec":"aac","language":"en"},
            {"format_id":"tr-a","vcodec":"none","acodec":"aac","language":"tr"}
        ]}))
        .unwrap();
        let request = AddRequest {
            kind: DownloadKind::Video,
            video_format_id: Some("v".into()),
            audio_tracks: vec![
                AudioSelection {
                    id: "en-a".into(),
                    language: Some("en".into()),
                },
                AudioSelection {
                    id: "tr-a".into(),
                    language: Some("tr".into()),
                },
            ],
            ..Default::default()
        };
        assert_eq!(format_selector(&request, &info).unwrap(), "v+en-a+tr-a");
        let mut probe = json!({"streams":[
            {"codec_type":"video","codec_name":"h264","height":720},
            {"codec_type":"audio","codec_name":"aac","tags":{"language":"eng"},"disposition":{"default":1}},
            {"codec_type":"audio","codec_name":"aac","tags":{"language":"tur"},"disposition":{"default":0}}
        ],"format":{"duration":"2"}});
        assert!(validate_probe(&probe, &request, &info).is_ok());
        probe["streams"][2]["disposition"]["default"] = json!(1);
        assert!(validate_probe(&probe, &request, &info).is_err());
    }

    #[test]
    fn dynamic_range_is_real_metadata_and_mp4_rejects_incompatible_codecs() {
        let info = media_info_from_json(&json!({"formats":[
            {"format_id":"hdr","format_note":"2160p HDR10","height":2160,"fps":24.0,"ext":"webm","vcodec":"vp9.2","acodec":"none"},
            {"format_id":"opus","vcodec":"none","acodec":"opus"}
        ]})).unwrap();
        assert_eq!(info.formats[0].dynamic_range.as_deref(), Some("HDR10"));
        assert!(info.formats[0].label.contains("HDR10"));
        let request = AddRequest {
            url: "https://example.test/master.mpd".into(),
            kind: DownloadKind::Video,
            container: Some("mp4".into()),
            video_format_id: Some("hdr".into()),
            audio_format_id: Some("opus".into()),
            ..Default::default()
        };
        assert!(validate_container_selection(&request, &info).is_err());
    }

    #[test]
    fn non_embeddable_data_is_not_offered_as_subtitles() {
        let info = media_info_from_json(&json!({
            "formats":[{"format_id":"v","vcodec":"h264","acodec":"none"}],
            "subtitles":{
                "live_chat":[{"ext":"json","protocol":"youtube_live_chat_replay"}],
                "tr":[{"ext":"json3"},{"ext":"vtt"}]
            },
            "automatic_captions":{"en":[{"ext":"vtt"}]}
        }))
        .unwrap();
        assert_eq!(info.subtitles, ["en", "tr"]);
        assert_eq!(
            info.subtitle_tracks
                .iter()
                .map(|track| (track.language.as_str(), track.automatic))
                .collect::<Vec<_>>(),
            [("tr", false), ("en", true)]
        );
        let request = AddRequest {
            kind: DownloadKind::Video,
            subtitle_tracks: vec![SubtitleSelection {
                language: "live_chat".into(),
                automatic: false,
            }],
            ..Default::default()
        };
        assert!(validate_track_selection(&request, &info).is_err());
    }

    #[test]
    fn subtitle_verification_accepts_iso_language_equivalence_not_other_languages() {
        let request = AddRequest {
            kind: DownloadKind::Video,
            subtitle_tracks: vec![SubtitleSelection {
                language: "aa".into(),
                automatic: true,
            }],
            ..Default::default()
        };
        let info = MediaInfo {
            duration: Some(5028.0),
            ..Default::default()
        };
        let mut probe = json!({"streams":[
            {"codec_type":"video","codec_name":"h264"},
            {"codec_type":"audio","codec_name":"aac"},
            {"codec_type":"subtitle","codec_name":"mov_text","tags":{"language":"aar"}}
        ],"format":{"duration":"5028.257959"}});
        assert!(validate_probe(&probe, &request, &info).is_ok());
        probe["streams"][2]["tags"]["language"] = json!("abk");
        assert!(validate_probe(&probe, &request, &info).is_err());
        probe["streams"][2]["tags"]["language"] = Value::Null;
        assert!(validate_probe(&probe, &request, &info).is_err());
    }

    #[test]
    fn exact_subtitle_modes_do_not_fall_back_or_collide() {
        let info = media_info_from_json(&json!({
            "formats":[
                {"format_id":"v","height":720,"vcodec":"h264","acodec":"none"},
                {"format_id":"a","vcodec":"none","acodec":"aac","language":"tr"}
            ],
            "subtitles":{"tr":[{"ext":"vtt"}]},
            "automatic_captions":{"tr":[{"ext":"vtt"}],"en":[{"ext":"vtt"}]}
        }))
        .unwrap();
        let mut request = AddRequest {
            kind: DownloadKind::Video,
            subtitle_tracks: vec![SubtitleSelection {
                language: "tr".into(),
                automatic: false,
            }],
            ..Default::default()
        };
        assert!(validate_track_selection(&request, &info).is_ok());
        request.subtitle_tracks.push(SubtitleSelection {
            language: "en".into(),
            automatic: true,
        });
        assert!(validate_track_selection(&request, &info).is_ok());
        request.subtitle_tracks[1].language = "tr".into();
        assert!(validate_track_selection(&request, &info).is_err());
    }

    #[test]
    fn scoped_cookies_keep_store_partition_and_netscape_identity_boundaries() {
        let page = "https://watch.example.test/title";
        let base = ScopedCookie {
            name: "sid".into(),
            value: "private".into(),
            domain: "captions.cdn.test".into(),
            path: "/subtitles/".into(),
            secure: true,
            host_only: true,
            store_id: Some("profile-1".into()),
            partition_key: Some("https://example.test".into()),
            ..Default::default()
        };
        assert!(validate_scoped_cookies(std::slice::from_ref(&base), Some(page)).is_ok());

        let mut other_store = base.clone();
        other_store.name = "other".into();
        other_store.store_id = Some("profile-2".into());
        assert!(validate_scoped_cookies(&[base.clone(), other_store], Some(page)).is_err());

        let mut unpartitioned = base.clone();
        unpartitioned.value = "ordinary".into();
        unpartitioned.partition_key = None;
        assert!(validate_scoped_cookies(&[base, unpartitioned], Some(page)).is_err());
    }

    #[test]
    fn a_partition_with_a_cross_site_ancestor_is_another_one_than_the_sites_own() {
        let own: ScopedCookie = serde_json::from_value(serde_json::json!({
            "name": "sid", "value": "private", "domain": "player.test", "path": "/",
            "store_id": "profile-1", "partition_key": "https://example.test",
        }))
        .unwrap();
        let framed: ScopedCookie = serde_json::from_value(serde_json::json!({
            "name": "framed", "value": "private", "domain": "player.test", "path": "/",
            "store_id": "profile-1", "partition_key": "https://example.test",
            "partition_cross_site": true,
        }))
        .unwrap();
        // The frame is another site's, or the top page's own site inside one.
        for page in ["https://player.test/embed", "https://example.test/inner"] {
            assert!(validate_scoped_cookies(std::slice::from_ref(&framed), Some(page)).is_ok());
        }
        assert!(validate_scoped_cookies(std::slice::from_ref(&framed), None).is_err());
        assert!(validate_scoped_cookies(
            std::slice::from_ref(&own),
            Some("https://player.test/embed")
        )
        .is_err());
        assert!(validate_scoped_cookies(
            &[own.clone(), framed.clone()],
            Some("https://example.test/inner")
        )
        .is_err());

        let with = |cookie: &ScopedCookie| AddRequest {
            session_cookies: vec![cookie.clone()],
            ..Default::default()
        };
        let mut first_party = framed.clone();
        first_party.partition_cross_site = false;
        assert_ne!(
            request_context_fingerprint(&with(&framed)).unwrap(),
            request_context_fingerprint(&with(&first_party)).unwrap()
        );
        // Stored fingerprints were made from exactly these fields.
        assert_eq!(
            request_context_fingerprint(&with(&own)).unwrap(),
            sha256_bytes(
                br#"{"headers":{},"referer":null,"cookies":[{"name":"sid","domain":"player.test","path":"/","secure":false,"host_only":false,"store_id":"profile-1","partition_key":"https://example.test"}]}"#
            )
        );
        assert!(serde_json::to_value(&own)
            .unwrap()
            .get("partition_cross_site")
            .is_none());
    }

    #[test]
    fn fingerprints_separate_access_refresh_from_track_identity() {
        let mut request = AddRequest {
            url: "https://cdn.test/master.m3u8?signature=one".into(),
            kind: DownloadKind::Video,
            container: Some("mkv".into()),
            video_format_id: Some("v720".into()),
            audio_tracks: vec![AudioSelection {
                id: "tr-a".into(),
                language: Some("tr".into()),
            }],
            expected_audio: Some(true),
            request_id: Some("job-1".into()),
            ..Default::default()
        };
        let selection = selection_fingerprint(&request).unwrap();
        let complete = request_fingerprint(&request).unwrap();
        request
            .headers
            .insert("Referer".into(), "https://page.test/new".into());
        request.referer = Some("https://page.test/new".into());
        assert_eq!(selection_fingerprint(&request).unwrap(), selection);
        assert_eq!(request_fingerprint(&request).unwrap(), complete);
        request.url = "https://cdn.test/master.m3u8?signature=two".into();
        assert_eq!(selection_fingerprint(&request).unwrap(), selection);
        assert_ne!(request_fingerprint(&request).unwrap(), complete);
        request.audio_tracks[0].id = "en-a".into();
        assert_ne!(selection_fingerprint(&request).unwrap(), selection);
    }

    #[test]
    fn raw_credentials_cannot_enter_media_configuration() {
        for name in ["Authorization", "Cookie"] {
            let headers = [(name.into(), "private".into())].into();
            assert!(SensitiveInputs::create(
                "https://media.example.test/show/master.m3u8",
                &headers,
                Some("https://media.example.test/watch"),
                None,
                &[],
            )
            .is_err());
        }
    }
}

#[cfg(test)]
mod extractor_error_tests {
    use super::{
        available_qualities, drm_protected, format_unavailable, fragment_loss, iso639_2,
        tag_language, useful_error,
    };

    #[test]
    fn a_fully_drm_protected_video_is_recognized_from_the_extractor_error() {
        // yt-dlp 2026.08.19 raise_no_formats(): no JSON is produced for an all-DRM video.
        assert!(drm_protected(
            "[youtube] Extracting URL: https://example.test/watch\nERROR: [example] abc123: This video is DRM protected"
        ));
        // A warning about skipped formats accompanies videos that still download.
        assert!(!drm_protected(
            "WARNING: [youtube] abc: Some tv client https formats have been skipped as they are DRM protected.\nERROR: [youtube] abc: Sign in to confirm you're not a bot"
        ));
        assert!(!drm_protected(
            "ERROR: Unsupported URL: https://example.test/"
        ));
    }

    #[test]
    fn a_lost_fragment_is_recognized_and_a_clean_run_is_not() {
        assert!(fragment_loss(
            "[download] fragment not found; Skipping fragment 5 ...\n[download] Got error: HTTP Error 429"
        ));
        assert!(fragment_loss("[download] Skipping fragment 12"));
        // With --abort-on-unavailable-fragments the stream is given up instead of skipped.
        assert!(fragment_loss(
            "ERROR: fragment 6 not found, unable to continue
  File \"__main__.py\", line 17"
        ));
        assert!(!fragment_loss(
            "[hlsnative] Total fragments: 10
[download] Destination: media.f1.mp4"
        ));
        // The observed field failure: the fragment temp file vanished under the downloader.
        assert!(fragment_loss(
            "FileNotFoundError: [Errno 2] No such file or directory: '\\\\?\\C:\\Downloads\\SSDownload\\\
             .ssdownload-work\\jobs\\3df08e7f\\media.f2415.mp4.part-Frag146'"
        ));
        assert!(!fragment_loss(
            "[download] 100% of 1.02GiB at 22.8MiB/s ETA 00:00\n[download] Destination: media.mp4"
        ));
    }

    #[test]
    fn a_quiet_transfer_is_recognized_as_stalled_and_activity_clears_it() {
        let mut watch = super::ActivityWatch::new(std::time::Duration::from_millis(50), Vec::new());
        assert!(!watch.stalled());
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert!(watch.stalled());
        watch.touch();
        assert!(!watch.stalled());
    }

    #[test]
    fn a_transfer_under_a_low_speed_limit_has_the_time_its_next_report_takes() {
        let mut watch = super::ActivityWatch::new(std::time::Duration::from_millis(20), Vec::new());
        // The megabyte the tool may hold back takes four seconds at this limit.
        watch.follow_speed_limit(1 << 18);
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert!(!watch.stalled());

        // Without the limit the usual time counts, from the moment the limit is gone.
        watch.follow_speed_limit(0);
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert!(watch.stalled());
    }

    #[test]
    fn a_silent_postprocessor_is_not_a_stalled_transfer() {
        // FFmpeg merging or converting a long file prints nothing and opens no connection; only
        // the post-processing limit applies between yt-dlp's started and finished markers.
        let mut watch = super::ActivityWatch::new(std::time::Duration::from_millis(20), Vec::new());
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert!(watch.stalled());
        watch.observe("SSDOWNLOAD_POSTPROCESS\tstarted");
        assert!(!watch.stalled());
        watch.observe("SSDOWNLOAD_POSTPROCESS\tfinished");
        assert!(watch.stalled());
    }

    #[test]
    fn a_fresh_liveness_ping_overrides_stale_progress() {
        let ping = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
            crate::network::now_epoch_ms(),
        ));
        let watch =
            super::ActivityWatch::new(std::time::Duration::from_millis(50), vec![ping.clone()]);
        std::thread::sleep(std::time::Duration::from_millis(80));
        // Progress is stale, but a just-seen outbound attempt keeps the transfer alive.
        ping.store(
            crate::network::now_epoch_ms(),
            std::sync::atomic::Ordering::Release,
        );
        assert!(!watch.stalled());
        ping.store(0, std::sync::atomic::Ordering::Release);
        assert!(watch.stalled());
    }

    #[test]
    fn language_tags_are_iso_639_2_for_mp4_and_unchanged_for_matroska() {
        // The MP4 muxer drops anything that is not a three-letter code, so "tr" never reached the
        // file; Matroska keeps the original value and must not be rewritten.
        assert_eq!(tag_language("tr", Some("mp4")), "tur");
        assert_eq!(tag_language("tur", Some("mp4")), "tur");
        assert_eq!(tag_language("tr-TR", Some("mp4")), "tur");
        assert_eq!(tag_language("en", Some("mp4")), "eng");
        assert_eq!(tag_language("tr", Some("mkv")), "tr");
        assert_eq!(tag_language("tr", None), "tr");
        assert_eq!(iso639_2("xyz"), "xyz");
    }

    #[test]
    fn mp4_language_tags_survive_the_output_check_for_dubbed_audio_languages() {
        // A two-letter tag never reaches an MP4 file, so the selected language would read back
        // as undetermined and fail output validation after a complete download.
        for code in [
            "ta", "bn-IN", "te", "ml", "mr", "gu", "kn", "pa", "ur", "ca", "af", "sw", "ms", "iw",
            "in", "ji", "jw", "nb", "sq", "eu", "is", "mk",
        ] {
            let tag = tag_language(code, Some("mp4"));
            assert_eq!(tag.len(), 3, "{code} -> {tag}");
            assert_eq!(
                super::language_key(&tag),
                super::language_key(code),
                "{code} -> {tag}"
            );
        }
        assert_eq!(tag_language("ta", Some("mp4")), "tam");
        assert_eq!(tag_language("iw", Some("mp4")), "heb");
    }

    #[test]
    fn every_iso_639_1_language_gets_a_three_letter_mp4_tag_of_the_same_language() {
        let iso_639_1 = "aa ab ae af ak am an ar as av ay az ba be bg bh bi bm bn bo br bs ca \
                         ce ch co cr cs cu cv cy da de dv dz ee el en eo es et eu fa ff fi fj \
                         fo fr fy ga gd gl gn gu gv ha he hi ho hr ht hu hy hz ia id ie ig ii \
                         ik io is it iu ja jv ka kg ki kj kk kl km kn ko kr ks ku kv kw ky la \
                         lb lg li ln lo lt lu lv mg mh mi mk ml mn mr ms mt my na nb nd ne ng \
                         nl nn no nr nv ny oc oj om or os pa pi pl ps pt qu rm rn ro ru rw sa \
                         sc sd se sg si sk sl sm sn so sq sr ss st su sv sw ta te tg th ti tk \
                         tl tn to tr ts tt tw ty ug uk ur uz ve vi vo wa wo xh yi yo za zh zu";
        assert_eq!(iso_639_1.split_ascii_whitespace().count(), 184);
        for code in iso_639_1.split_ascii_whitespace() {
            let tag = tag_language(code, Some("mp4"));
            assert!(
                tag.len() == 3 && tag.bytes().all(|byte| byte.is_ascii_lowercase()),
                "{code} -> {tag}"
            );
            assert_eq!(super::language_key(&tag), code, "{code} -> {tag}");
        }
        for (code, tag) in [
            ("zu", "zul"),
            ("xh", "xho"),
            ("yo", "yor"),
            ("bo", "bod"),
            ("fj", "fij"),
            ("mi", "mri"),
        ] {
            assert_eq!(tag_language(code, Some("mp4")), tag);
        }
    }

    #[test]
    fn a_missing_requested_format_is_recognized_and_lists_what_remains() {
        // The wording yt-dlp used for the reported 800p selection failure.
        assert!(format_unavailable(
            "ERROR: [generic] master.m3u8?t=abc: Requested format is not available. Use --list-formats"
        ));
        assert!(!format_unavailable("ERROR: HTTP Error 403: Forbidden"));
        assert!(!format_unavailable("yt-dlp: name or service not known"));

        let info = media_info_with_heights(&[480, 1080, 480, 0]);
        let list = available_qualities(&info);
        assert!(list.contains("480p") && list.contains("1080p"), "{list}");
        assert_eq!(
            list.matches("480p").count(),
            1,
            "duplicates must collapse: {list}"
        );
        assert!(
            available_qualities(&media_info_with_heights(&[])).contains("çözünürlük bilgisi yok")
        );
    }

    fn media_info_with_heights(heights: &[u32]) -> crate::model::MediaInfo {
        let formats = heights
            .iter()
            .enumerate()
            .map(|(index, height)| crate::model::MediaFormat {
                id: format!("f{index}"),
                height: (*height > 0).then_some(*height),
                ..Default::default()
            })
            .collect();
        crate::model::MediaInfo {
            formats,
            ..Default::default()
        }
    }

    #[test]
    fn generic_error_hides_query_derived_ids_without_losing_the_failure() {
        let error = useful_error("ERROR: [generic] ?expires=123&sig=private&srcIp=192.0.2.1: Unable to download webpage: HTTP Error 400: Bad Request", &[]);
        assert!(error.contains("HTTP Error 400: Bad Request"));
        assert!(!error.contains("private"));
        assert!(!error.contains("192.0.2.1"));
        let opaque = useful_error(
            "ERROR: [generic] opaque-signed-path: HTTP Error 404: Not Found",
            &[],
        );
        assert_eq!(opaque, "ERROR: [generic] HTTP Error 404: Not Found");
        assert_eq!(
            useful_error("ERROR: [generic] HTTP Error 404: Not Found", &[]),
            "ERROR: [generic] HTTP Error 404: Not Found"
        );
        assert_eq!(
            useful_error("ERROR: connection failed", &[]),
            "ERROR: connection failed"
        );
    }
}
