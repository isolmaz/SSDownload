//! Tool processes: capture runs, the running download monitor and bounded output readers.

use super::*;

pub(super) struct Captured {
    pub(super) status: ExitStatus,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: String,
}
pub(super) fn run_capture(
    executable: &Path,
    args: &[String],
    input: &[u8],
    timeout: Duration,
    control: &TransferControl,
) -> Result<Captured> {
    run_capture_with_proxy(executable, args, input, timeout, control, None, None)
}

/// `run_capture` for FFmpeg started with `-progress pipe:1`, whose stdout then carries only that
/// report: `progress` gets each output time FFmpeg reports, while it runs.
pub(super) fn run_ffmpeg_reporting(
    ffmpeg: &Path,
    args: &[String],
    timeout: Duration,
    control: &TransferControl,
    progress: &mut dyn FnMut(Duration),
) -> Result<Captured> {
    run_capture_with_proxy(ffmpeg, args, b"", timeout, control, None, Some(progress))
}

/// The output time of one line of FFmpeg's `-progress` report.
pub(super) fn reported_time(line: &str) -> Option<Duration> {
    line.strip_prefix("out_time_us=")?
        .trim()
        .parse()
        .ok()
        .map(Duration::from_micros)
}

pub(super) fn run_ytdlp_capture(
    executable: &Path,
    args: &[String],
    input: &mut Vec<u8>,
    redactions: &mut Vec<String>,
    timeout: Duration,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Result<Captured> {
    let proxy = ExternalProxy::spawn_for_inspection(network.clone(), control.clone())?;
    redactions.push(proxy.proxy_url().to_string());
    let input_len = input.len();
    let configured = proxy.append_ytdlp_configuration(input);
    if let Err(error) = configured {
        input.truncate(input_len);
        return Err(error);
    }
    let result = run_capture_with_proxy(
        executable,
        args,
        input,
        timeout,
        control,
        Some(&proxy),
        None,
    );
    input.truncate(input_len);
    result
}

/// Starts a suspended tool process and puts it under an owned job object before it runs.
/// Failure to start or to own the process carries the stable tool-start code.
fn spawn_owned(command: &mut Command, executable: &Path) -> Result<(Child, ProcessJob)> {
    let mut child = command.spawn().map_err(|error| {
        crate::error_codes::coded(
            crate::error_codes::TOL_003,
            crate::i18n::ui_format!(
                "{0} başlatılamadı: {error}",
                "{0} could not be started: {error}",
                executable.display(),
                error = error
            ),
        )
    })?;
    match ProcessJob::assign(&child) {
        Ok(job) => Ok((child, job)),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(crate::error_codes::coded(
                crate::error_codes::TOL_003,
                format!("{error:#}"),
            ))
        }
    }
}

/// The formats a downloaded file may have for FFmpeg and ffprobe. They hold what they play, while a
/// DASH manifest, an HLS playlist or a concat list only names other files. FFmpeg would open those,
/// a share of any computer included.
pub(super) const MEDIA_FORMATS: &str =
    "mov,matroska,mpegts,mp3,aac,ogg,flac,wav,w64,flv,live_flv,avi,asf,mpeg,\
    mpegvideo,m4v,h261,h263,h264,hevc,vvc,av1,obu,ivf,vc1,mjpeg,dv,mxf,gxf,nut,rm,wtv,pva,dhav,\
    ac3,ac4,eac3,truehd,mlp,dts,dtshd,spdif,aiff,caf,au,amr,amrnb,amrwb,ape,tta,tak,wv,mpc,mpc8,\
    shn,dsf,iff,loas,oma,voc,qcp,xwma,sbc,webvtt,srt,ass,sami,microdvd,subviewer,lrc,scc,image2,\
    jpeg_pipe,png_pipe,webp_pipe,webp_anim,gif,gif_pipe,apng,bmp_pipe,tiff_pipe,jpegxl_pipe,\
    jpegxl_anim";

/// The options that hold every FFmpeg and ffprobe that yt-dlp starts to addresses on the web, the
/// files of the download and `MEDIA_FORMATS`. Of all other files, yt-dlp and they open only those
/// in the folder `given`, which the app gives yt-dlp by their address. The options name a plugin
/// of the app, and yt-dlp does not start without it.
pub(super) fn tool_format_options(given: Option<&Path>) -> [String; 2] {
    let mut options = format!("formats={MEDIA_FORMATS}");
    if let Some(folder) = given.and_then(|folder| Url::from_directory_path(folder).ok()) {
        // A `;` would end the option.
        options.push_str(&format!(";manifests={}", hex::encode(folder.as_str())));
    }
    [
        "--use-postprocessor".into(),
        // It acts from its creation on; its own turn comes where it does nothing.
        format!("SSDownloadFormats:when=playlist;{options}"),
    ]
}

/// `args` with the formats every input may have where `executable` is FFmpeg or ffprobe. A format
/// that the app itself names for an input with `-f` is one of them, and an input that has a list of
/// its own keeps it.
fn with_allowed_formats(executable: &Path, args: &[String]) -> Vec<String> {
    let allowed = |named: Option<&String>| {
        let formats = named.map_or(MEDIA_FORMATS.to_owned(), |named| {
            format!("{named},{MEDIA_FORMATS}")
        });
        ["-format_whitelist".to_owned(), formats]
    };
    let mut guarded = Vec::with_capacity(args.len() + 4);
    match executable.file_stem().and_then(std::ffi::OsStr::to_str) {
        Some("ffprobe") => guarded.extend(allowed(None)),
        Some("ffmpeg") => {
            let (mut named, mut limited) = (None, false);
            for (index, arg) in args.iter().enumerate() {
                match arg.as_str() {
                    // The options belong to the input behind them.
                    "-i" => {
                        let named = named.take();
                        if !std::mem::take(&mut limited) {
                            guarded.extend(allowed(named));
                        }
                    }
                    "-f" => named = args.get(index + 1),
                    "-format_whitelist" => limited = true,
                    _ => {}
                }
                guarded.push(arg.clone());
            }
            return guarded;
        }
        _ => {}
    }
    guarded.extend_from_slice(args);
    guarded
}

pub(super) fn run_capture_with_proxy(
    executable: &Path,
    args: &[String],
    input: &[u8],
    timeout: Duration,
    control: &TransferControl,
    proxy: Option<&ExternalProxy>,
    mut progress: Option<&mut dyn FnMut(Duration)>,
) -> Result<Captured> {
    let mut command = Command::new(executable);
    if let Some(proxy) = proxy.as_ref() {
        proxy.apply_environment(&mut command);
    }
    command
        .args(with_allowed_formats(executable, args))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    let (mut child, job) = spawn_owned(&mut command, executable)?;
    let input_thread = write_input(&mut child, input)?;
    let stdout = child.stdout.take().ok_or_else(|| {
        anyhow!(crate::i18n::ui(
            "Medya bileşeninin çıktısı alınamadı",
            "Could not capture the media component's output"
        ))
    })?;
    let mut stderr = child.stderr.take().ok_or_else(|| {
        anyhow!(crate::i18n::ui(
            "Medya bileşeninin hata çıktısı alınamadı",
            "Could not capture the media component's error output"
        ))
    })?;
    // The latest reported output time in microseconds, `u64::MAX` once it has been passed on.
    let reported = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
    let latest = Arc::clone(&reported);
    let reporting = progress.is_some();
    let out_thread = thread::spawn(move || {
        let mut bytes = Vec::new();
        if reporting {
            for (line, _) in cut_lines(stdout, MAX_ERROR_BYTES).map_while(Result::ok) {
                if let Some(time) = reported_time(&line) {
                    latest.store(
                        time.as_micros() as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
            }
        } else {
            let _ = stdout
                .take((MAX_INSPECT_OUTPUT + 1) as u64)
                .read_to_end(&mut bytes);
        }
        bytes
    });
    let err_thread = thread::spawn(move || read_bounded(&mut stderr, MAX_ERROR_BYTES));
    let mut pass_on = || {
        let time = reported.swap(u64::MAX, std::sync::atomic::Ordering::Relaxed);
        if let Some(report) = progress.as_mut().filter(|_| time != u64::MAX) {
            report(Duration::from_micros(time));
        }
    };
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        pass_on();
        if started.elapsed() >= timeout || control.stop_requested() {
            job.terminate();
            let _ = child.wait();
            let _ = out_thread.join();
            let _ = err_thread.join();
            let _ = input_thread.join();
            if control.stop_requested() {
                bail!(crate::i18n::ui(
                    "Kaynak hazırlığı durduruldu",
                    "Source preparation was stopped"
                ));
            }
            crate::bail_code!(
                crate::error_codes::MED_011,
                "{}",
                crate::i18n::ui_format!(
                    "Medya analizi {0} saniye içinde tamamlanmadı",
                    "The media analysis did not finish within {0} seconds",
                    timeout.as_secs()
                )
            );
        }
        thread::sleep(Duration::from_millis(50));
    };
    // Whatever still runs now is an orphan holding the pipes; the readers would wait on it.
    job.terminate();
    let input_result = input_thread.join().unwrap_or_else(|_| {
        Err(std::io::Error::other(crate::i18n::ui(
            "Medya girdi işçisi durdu",
            "The media input worker stopped",
        )))
    });
    if status.success() {
        input_result.context(crate::i18n::ui(
            "Medya isteği gönderilemedi",
            "Could not send the media request",
        ))?;
    }
    let stdout = out_thread.join().unwrap_or_default();
    pass_on();
    let stderr = err_thread.join().unwrap_or_default();
    Ok(Captured {
        status,
        stdout,
        stderr,
    })
}

pub(super) struct RunningDownload {
    pub(super) overflow: Arc<std::sync::atomic::AtomicBool>,
    pub(super) child: Child,
    pub(super) job: ProcessJob,
    pub(super) lines: mpsc::Receiver<String>,
    pub(super) stdin_thread: Option<thread::JoinHandle<std::io::Result<()>>>,
    pub(super) input_error: Option<std::io::Error>,
    pub(super) stdout_thread: Option<thread::JoinHandle<()>>,
    pub(super) stderr: Arc<Mutex<BoundedLines>>,
    /// Last time the child said anything on stderr, shared with the stall watchdog.
    pub(super) stderr_alive: Arc<std::sync::atomic::AtomicU64>,
    pub(super) stderr_thread: Option<thread::JoinHandle<()>>,
    /// How long the tool may stay silent while it transfers, and while a post-processor works.
    pub(super) stall_limit: Duration,
    pub(super) postprocess_stall_limit: Duration,
    /// The record of what the tool's unfinished streams hold.
    pub(super) fragments: Option<FragmentRecord>,
    /// The playlist entries that the numbers in the names of the files stand for.
    pub(super) entries: EntryIds,
    // Drops after the owned process job and child so its loopback sockets remain
    // governed until every owned descendant has stopped.
    pub(super) _proxy: Option<ExternalProxy>,
}
impl RunningDownload {
    pub(super) fn spawn_ytdlp(
        executable: &Path,
        args: &[String],
        input: &mut Vec<u8>,
        redactions: &mut Vec<String>,
        control: &TransferControl,
        network: &NetworkGovernor,
        live: bool,
    ) -> Result<Self> {
        let proxy = if live {
            ExternalProxy::spawn_for_live_recording(network.clone(), control.clone())?
        } else {
            ExternalProxy::spawn(network.clone(), control.clone())?
        };
        redactions.push(proxy.proxy_url().to_string());
        let input_len = input.len();
        let configured = proxy.append_ytdlp_configuration(input);
        if let Err(error) = configured {
            input.truncate(input_len);
            return Err(error);
        }
        let result = Self::spawn_with_proxy(executable, args, input, Some(proxy));
        input.truncate(input_len);
        result
    }

    pub(super) fn spawn_with_proxy(
        executable: &Path,
        args: &[String],
        input: &[u8],
        proxy: Option<ExternalProxy>,
    ) -> Result<Self> {
        let mut command = Command::new(executable);
        if let Some(proxy) = proxy.as_ref() {
            proxy.apply_environment(&mut command);
        }
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        let (mut child, job) = spawn_owned(&mut command, executable)?;
        let stdin_thread = Some(write_input(&mut child, input)?);
        let stdout = child.stdout.take().ok_or_else(|| {
            anyhow!(crate::i18n::ui(
                "Medya bileşeninin çıktısı alınamadı",
                "Could not capture the media component's output"
            ))
        })?;
        let stderr_pipe = child.stderr.take().ok_or_else(|| {
            anyhow!(crate::i18n::ui(
                "Medya bileşeninin hata çıktısı alınamadı",
                "Could not capture the media component's error output"
            ))
        })?;
        let (sender, lines) = mpsc::sync_channel(256);
        let marker_sender = sender.clone();
        let overflow = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_overflow = overflow.clone();
        let stdout_thread = thread::spawn(move || {
            for line in cut_lines(stdout, MAX_ERROR_BYTES) {
                match line {
                    Ok((line, truncated)) => {
                        if truncated {
                            reader_overflow.store(true, std::sync::atomic::Ordering::Relaxed);
                            continue;
                        }
                        if line.starts_with(FILE_PREFIX) {
                            if sender.try_send(line).is_err() {
                                reader_overflow.store(true, std::sync::atomic::Ordering::Release);
                            }
                        } else {
                            let _ = sender.try_send(line);
                        }
                    }
                    Err(_) => {
                        reader_overflow.store(true, std::sync::atomic::Ordering::Release);
                        break;
                    }
                }
            }
        });
        let stderr = Arc::new(Mutex::new(BoundedLines::new(MAX_ERROR_BYTES)));
        let stderr_for_thread = Arc::clone(&stderr);
        let stderr_alive = Arc::new(std::sync::atomic::AtomicU64::new(
            crate::network::now_epoch_ms(),
        ));
        let alive_for_thread = Arc::clone(&stderr_alive);
        let stderr_thread = thread::spawn(move || {
            for line in bounded_lines(stderr_pipe, MAX_ERROR_BYTES).map_while(Result::ok) {
                alive_for_thread.store(
                    crate::network::now_epoch_ms(),
                    std::sync::atomic::Ordering::Release,
                );
                // With --print holding stdout, yt-dlp writes the post-processor markers here.
                if line.starts_with(POSTPROCESS_PREFIX) {
                    let _ = marker_sender.try_send(line.clone());
                }
                let mut log = stderr_for_thread.lock().unwrap_or_else(|e| e.into_inner());
                log.push(line);
            }
        });
        Ok(Self {
            overflow,
            child,
            job,
            lines,
            stdin_thread,
            input_error: None,
            stdout_thread: Some(stdout_thread),
            stderr,
            stderr_alive,
            stderr_thread: Some(stderr_thread),
            stall_limit: STALL_LIMIT,
            postprocess_stall_limit: POSTPROCESS_STALL_LIMIT,
            fragments: None,
            entries: EntryIds::new(),
            _proxy: proxy,
        })
    }
    pub(super) fn terminate(&mut self) {
        self.job.terminate();
        let _ = self.child.wait();
        self.join_readers();
        self.record_fragments();
    }
    /// Records what the streams of the ended tool hold.
    fn record_fragments(&mut self) {
        if let Some(Err(error)) = self.fragments.as_mut().map(FragmentRecord::check) {
            crate::logging::record(
                crate::logging::Event::warn("media.fragments").detail(format!("{error:#}")),
            );
        }
    }
    pub(super) fn join_readers(&mut self) {
        if let Some(thread) = self.stdin_thread.take() {
            self.input_error = thread
                .join()
                .unwrap_or_else(|_| {
                    Err(std::io::Error::other(crate::i18n::ui(
                        "Medya girdi işçisi durdu",
                        "The media input worker stopped",
                    )))
                })
                .err();
        }
        if let Some(thread) = self.stdout_thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.stderr_thread.take() {
            let _ = thread.join();
        }
    }
    pub(super) fn stderr_text(&self) -> String {
        self.stderr.lock().map(|v| v.text()).unwrap_or_default()
    }
}
impl Drop for RunningDownload {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.job.terminate();
            let _ = self.child.wait();
        }
        self.join_readers();
    }
}

/// Tracks whether a transfer still produces output. A tunnel that died mid-stream leaves the
/// downloader sleeping between its own retries with no lines and no bytes for minutes.
/// Progress-template mode can suppress yt-dlp's retry chatter, so liveness is "any signal":
/// stdout lines, the child's stderr, or a fresh outbound connection attempt through the
/// per-child proxy. A healthy fragment-retry backoff must never look like a dead tunnel.
pub(super) struct ActivityWatch {
    pub(super) last: Instant,
    pub(super) limit: Duration,
    pub(super) postprocess_limit: Duration,
    pub(super) pings: Vec<Arc<std::sync::atomic::AtomicU64>>,
    /// The bytes per second the transfer keeps to; 0 is no limit.
    speed_limit: u64,
    /// A yt-dlp post-processor (FFmpeg merge, remux or audio conversion) is running.
    pub(super) postprocessing: bool,
    pub(super) post_processing_started: bool,
}

impl ActivityWatch {
    /// What the tool or FFmpeg can receive before it says so: they report by the block and write
    /// by the buffer.
    const UNREPORTED_BYTES: u64 = 1 << 20;

    pub(super) fn new(limit: Duration, pings: Vec<Arc<std::sync::atomic::AtomicU64>>) -> Self {
        Self {
            last: Instant::now(),
            limit,
            postprocess_limit: POSTPROCESS_STALL_LIMIT,
            pings,
            speed_limit: 0,
            postprocessing: false,
            post_processing_started: false,
        }
    }

    pub(super) fn touch(&mut self) {
        self.last = Instant::now();
    }

    /// The time without a sign of life counts afresh from a change of the speed limit.
    pub(super) fn follow_speed_limit(&mut self, speed_limit: u64) {
        if speed_limit != self.speed_limit {
            self.speed_limit = speed_limit;
            self.touch();
        }
    }

    /// yt-dlp reports a post-processor only at its start and end. FFmpeg runs silently and
    /// opens no connection for as long as the local work takes, so it gets the longer
    /// post-processing limit instead of the transfer limit.
    pub(super) fn observe(&mut self, line: &str) {
        if let Some(status) = line.strip_prefix(POSTPROCESS_PREFIX) {
            self.postprocessing = matches!(status.trim(), "started" | "processing");
            self.post_processing_started = true;
        }
    }

    pub(super) fn stalled(&self) -> bool {
        let limit = if self.postprocessing {
            self.postprocess_limit
        } else {
            // Under a low speed limit the bytes of one report take longer than the usual time.
            let seconds = Self::UNREPORTED_BYTES.checked_div(self.speed_limit);
            self.limit.max(Duration::from_secs(seconds.unwrap_or(0)))
        };
        if self.last.elapsed() < limit {
            return false;
        }
        let now = crate::network::now_epoch_ms();
        let limit_ms = limit.as_millis() as u64;
        self.pings.iter().all(|ping| {
            now.saturating_sub(ping.load(std::sync::atomic::Ordering::Acquire)) >= limit_ms
        })
    }
}

/// yt-dlp hands a live stream to FFmpeg, which reports no progress, so the size of the growing
/// `.part` files in the workspace is the only measure of what has been recorded.
pub(super) struct LiveRecordingGauge {
    workspace: PathBuf,
    sampled_at: Option<Instant>,
    /// The size each time it changed, with when the change was first seen.
    steps: VecDeque<(u64, Instant)>,
    /// When the recording was first and last seen to hold more.
    growth: Option<(Instant, Instant)>,
}

impl LiveRecordingGauge {
    const INTERVAL: Duration = Duration::from_secs(1);
    /// How far back the speed averages the size changes.
    const SPEED_WINDOW: Duration = Duration::from_secs(5);

    pub(super) fn new(workspace: &Path) -> Self {
        Self {
            workspace: workspace.to_path_buf(),
            sampled_at: None,
            steps: VecDeque::new(),
            growth: None,
        }
    }

    /// How long the recording kept growing.
    pub(super) fn recorded_for(&self) -> Duration {
        self.growth
            .map_or(Duration::ZERO, |(first, last)| last.duration_since(first))
    }

    pub(super) fn is_recording(&self) -> bool {
        part_file_bytes(&self.workspace) > 0
    }

    /// At most once per interval: the recorded size on top of `base` and the speed between
    /// its recent changes. The file grows in steps, a segment or a write buffer at a time,
    /// up to many seconds apart at a low bitrate; the speed holds between two steps, falls
    /// once the next step is later than the last gap and is zero once it is far overdue.
    pub(super) fn sample(&mut self, base: u64, now: Instant) -> Option<TransferProgress> {
        if self
            .sampled_at
            .is_some_and(|at| now.duration_since(at) < Self::INTERVAL)
        {
            return None;
        }
        self.sampled_at = Some(now);
        let bytes = part_file_bytes(&self.workspace);
        if self.steps.back().is_none_or(|(last, _)| *last != bytes) {
            self.steps.push_back((bytes, now));
            if bytes > 0 {
                self.growth = Some((self.growth.map_or(now, |(first, _)| first), now));
            }
        }
        while self.steps.len() > 2 && now.duration_since(self.steps[1].1) >= Self::SPEED_WINDOW {
            self.steps.pop_front();
        }
        let (first, from) = self.steps[0];
        let (last, to) = self.steps[self.steps.len() - 1];
        let gap = to.duration_since(from);
        let quiet = now.duration_since(to);
        let seconds = gap.max(quiet).as_secs_f64();
        let speed = if seconds > 0.0 && quiet <= gap.max(Self::SPEED_WINDOW) * 2 {
            (last.saturating_sub(first) as f64 / seconds) as u64
        } else {
            0
        };
        Some(TransferProgress {
            ranges: None,
            resumable: None,
            processing: false,
            downloaded: base.saturating_add(bytes),
            total: None,
            speed,
            eta: None,
            phase_name: "downloading media",
            phase: crate::i18n::ui("Medya indiriliyor", "Downloading media").into(),
        })
    }
}

fn part_file_bytes(directory: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(directory) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("part"))
                && !is_set_aside(path)
        })
        // fs::metadata opens the file; the directory entry (DirEntry::metadata) keeps the size
        // from when FFmpeg opened it until FFmpeg closes it.
        .filter_map(|path| fs::metadata(path).ok())
        .map(|metadata| metadata.len())
        .fold(0u64, u64::saturating_add)
}

/// Speed and time left of a yt-dlp download, measured from the byte counts the tool reports.
/// The tool's own figures cover the last 3 s and read 0 and unknown after any 3 s without a
/// byte, which is what a source that answers 429 and makes the tool wait out its retries
/// does to every fragment download.
///
/// The count it reports is the whole job's: the files finished before the run, the streams the
/// run has finished and the stream it is downloading, which only ever rises unless a stream
/// starts over. The tool counts each stream from zero and its threads report out of order.
pub(super) struct DownloadGauge {
    /// The size of the files finished before this run of the tool.
    base: u64,
    /// The bytes of the streams this run has finished.
    done: u64,
    /// When the total grew after at least 250 ms without an entry, and the total then, oldest
    /// first.
    steps: VecDeque<(Instant, u64)>,
    /// The highest total of the current stream reported and when it was reached.
    newest: u64,
    newest_at: Instant,
    /// The last report of a running download, repeated while the tool is silent.
    latest: Option<TransferProgress>,
    reported_at: Instant,
}

impl DownloadGauge {
    const STEP: Duration = Duration::from_millis(250);
    /// The speed averages over four times the longest silence of the last minute, so that a
    /// source that sends in bursts seconds apart still reads a speed between the bursts.
    const MIN_WINDOW: Duration = Duration::from_secs(5);
    const MAX_WINDOW: Duration = Duration::from_secs(60);
    /// A shorter measurement is too noisy to be a speed.
    const MIN_SPAN: Duration = Duration::from_secs(1);
    /// A recorded run left a stream's count at most 247 KB behind an earlier one because of the
    /// tool's unordered threads; this is four times that, while a stream that starts over
    /// counts from nearly zero.
    const RESTART_DROP: u64 = 1 << 20;
    const REPORT_INTERVAL: Duration = Duration::from_secs(1);

    pub(super) fn new(base: u64) -> Self {
        Self {
            base,
            done: 0,
            steps: VecDeque::new(),
            newest: 0,
            newest_at: Instant::now(),
            latest: None,
            reported_at: Instant::now(),
        }
    }

    /// The tool counts across its download threads, so a report can carry a total a few blocks
    /// behind an earlier one; a lower count is ignored. A count that has fallen by half and by
    /// `RESTART_DROP` is the stream starting over inside one run, which measures afresh. The
    /// counts are the current stream's own: the size of the files finished before it must not
    /// raise the highest count the drop is compared with.
    fn record(&mut self, bytes: u64, now: Instant) {
        let drop = self.newest.saturating_sub(bytes);
        if drop >= Self::RESTART_DROP && drop > self.newest / 2 {
            self.steps.clear();
            self.newest = 0;
        }
        let first = self.steps.is_empty();
        let grew = bytes > self.newest;
        let due = self
            .steps
            .back()
            .is_some_and(|(at, _)| now.duration_since(*at) >= Self::STEP);
        if first || (grew && due) {
            self.steps.push_back((now, bytes));
        }
        if first || grew {
            self.newest = bytes.max(self.newest);
            self.newest_at = now;
        }
        while self.steps.len() > 2 && now.duration_since(self.steps[1].0) >= Self::MAX_WINDOW {
            self.steps.pop_front();
        }
    }

    fn speed(&self, now: Instant) -> u64 {
        let Some(&first) = self.steps.front() else {
            return 0;
        };
        let silence = self
            .steps
            .iter()
            .zip(self.steps.iter().skip(1))
            .map(|(before, after)| after.0.duration_since(before.0))
            .chain([now.duration_since(self.newest_at)])
            .max()
            .unwrap_or_default();
        let edge = now.checked_sub((silence * 4).clamp(Self::MIN_WINDOW, Self::MAX_WINDOW));
        if edge.is_some_and(|edge| self.newest_at <= edge) {
            return 0;
        }
        let (since, base) = edge
            .and_then(|edge| self.steps.iter().rev().find(|(at, _)| *at <= edge))
            .copied()
            .unwrap_or(first);
        let span = now.duration_since(since);
        if span < Self::MIN_SPAN {
            return 0;
        }
        (self.newest.saturating_sub(base) as f64 / span.as_secs_f64()) as u64
    }

    /// The bytes of the job the tool has counted: the files and streams finished before the
    /// stream it is downloading, and the highest count of that one.
    pub(super) fn count(&self) -> u64 {
        self.base
            .saturating_add(self.done)
            .saturating_add(self.newest)
    }

    /// `current` and `total` are the byte count and the size of the stream the tool is
    /// downloading.
    fn report(
        &mut self,
        current: u64,
        total: Option<u64>,
        processing: bool,
        now: Instant,
    ) -> TransferProgress {
        self.record(current, now);
        let downloaded = self.count();
        let total = total.map(|total| total.saturating_add(self.base).saturating_add(self.done));
        let speed = self.speed(now);
        let update = TransferProgress {
            ranges: None,
            resumable: None,
            downloaded,
            total,
            speed,
            eta: remaining_seconds(total, downloaded, speed),
            phase_name: if processing {
                "processing media"
            } else {
                "downloading media"
            },
            phase: if processing {
                crate::model::processing_phase()
            } else {
                crate::i18n::ui("Medya indiriliyor", "Downloading media")
            }
            .into(),
            processing,
        };
        self.latest = (!processing).then(|| update.clone());
        self.reported_at = now;
        // A finished stream is followed by the next one, which counts from zero.
        if processing {
            self.done = self.done.saturating_add(self.newest);
            self.steps.clear();
            self.newest = 0;
        }
        update
    }

    /// The last report of a running download with the speed and time left of `now`, once a
    /// second without any other report, so that a silent tool does not freeze the display.
    pub(super) fn repeat(&mut self, now: Instant) -> Option<TransferProgress> {
        if now.duration_since(self.reported_at) < Self::REPORT_INTERVAL {
            return None;
        }
        let speed = self.speed(now);
        let latest = self.latest.as_mut()?;
        latest.speed = speed;
        latest.eta = remaining_seconds(latest.total, latest.downloaded, speed);
        self.reported_at = now;
        Some(latest.clone())
    }
}

fn remaining_seconds(total: Option<u64>, downloaded: u64, speed: u64) -> Option<u64> {
    total
        .filter(|total| *total >= downloaded)
        .and_then(|total| (total - downloaded).checked_div(speed))
}

pub(super) enum MonitorOutcome {
    Stalled,
    Paused,
    Cancelled,
    /// A live recording was ended by the user to keep what it has recorded.
    Finished,
    /// The playlist has changed since its analysis: another entry has one of the numbers.
    Relisted,
    Exited(ExitStatus),
}
/// Whether the tool's line `<number>\t<extractor>\t<id>` names another entry than the one that has
/// the number in `entries`.
fn is_another_entry(entries: &EntryIds, line: &str) -> bool {
    let mut fields = line.splitn(3, '\t');
    let expected = fields.next().and_then(|number| entries.get(number));
    let mut text = || serde_json::from_str::<String>(fields.next()?).ok();
    let (site, id) = (text(), text());
    match (expected, site.zip(id)) {
        (Some(expected), Some((site, id))) => *expected != format!("{site} {id}"),
        _ => false,
    }
}

pub(super) fn monitor_download(
    running: &mut RunningDownload,
    control: &TransferControl,
    progress: &mut dyn FnMut(TransferProgress),
    completed_files: &mut HashSet<PathBuf>,
    last_path: &mut Option<PathBuf>,
    mut live: Option<&mut LiveRecordingGauge>,
) -> Result<MonitorOutcome> {
    let mut gauge = DownloadGauge::new(completed_file_bytes(completed_files));
    let mut pings = vec![Arc::clone(&running.stderr_alive)];
    if let Some(proxy) = running._proxy.as_ref() {
        pings.push(proxy.outbound_ping());
    }
    let mut activity = ActivityWatch::new(running.stall_limit, pings);
    activity.postprocess_limit = running.postprocess_stall_limit;
    let mut live_bytes = None;
    // A live recording's size comes from the recording gauge alone; the tool's own counter
    // covers one stream and would alternate with it.
    let is_live = live.is_some();
    // The tool lists a playlist anew, and what it writes under a number is taken for the entry
    // that had it in the analysis.
    let entries = std::mem::take(&mut running.entries);
    let relisted = std::cell::Cell::new(false);
    let ignored = |line: &str| {
        if let Some(entry) = line.strip_prefix(ENTRY_PREFIX) {
            relisted.set(relisted.get() || is_another_entry(&entries, entry));
            return true;
        }
        is_live && line.starts_with(PROGRESS_PREFIX)
    };
    loop {
        let mut active = false;
        while let Ok(line) = running.lines.try_recv() {
            active = true;
            activity.observe(&line);
            if ignored(&line) {
                continue;
            }
            handle_machine_line(
                &line,
                Instant::now(),
                progress,
                completed_files,
                last_path,
                &mut gauge,
            );
        }
        if active {
            activity.touch();
        }
        if relisted.get() {
            running.terminate();
            return Ok(MonitorOutcome::Relisted);
        }
        if let Some(update) = gauge.repeat(Instant::now()) {
            progress(update);
        }
        if let Some(fragments) = running.fragments.as_mut() {
            fragments.check_when_due();
        }
        // Once the tool post-processes the recording it no longer grows, and the markers report it
        // as processing.
        if let Some(recording) = live.as_deref_mut().filter(|_| !activity.postprocessing) {
            if let Some(update) =
                recording.sample(completed_file_bytes(completed_files), Instant::now())
            {
                if live_bytes != Some(update.downloaded) {
                    live_bytes = Some(update.downloaded);
                    activity.touch();
                }
                progress(update);
            }
        }
        if control.is_cancelled() {
            running.terminate();
            return Ok(MonitorOutcome::Cancelled);
        }
        // Once the tool post-processes, the stream has ended and its `.part` files are already
        // renamed into the file it is finishing: that file is the recording to keep. The tool
        // post-processes every playlist entry, so a later entry that is still recording shows
        // by its own `.part` file.
        if control.finish_requested()
            && (!activity.post_processing_started
                || live
                    .as_deref()
                    .is_some_and(LiveRecordingGauge::is_recording))
        {
            running.terminate();
            return Ok(MonitorOutcome::Finished);
        }
        if control.is_paused() {
            running.terminate();
            return Ok(MonitorOutcome::Paused);
        }
        // The proxy of the tool keeps to the limit.
        activity.follow_speed_limit(control.speed_limit());
        // A tunnel that died mid-stream leaves yt-dlp sleeping between retries with no bytes
        // moving for minutes; reconnect the transfer instead of waiting it out.
        if activity.stalled() {
            running.terminate();
            return Ok(MonitorOutcome::Stalled);
        }
        if let Some(status) = running.child.try_wait()? {
            while let Ok(line) = running.lines.try_recv() {
                if !ignored(&line) {
                    handle_machine_line(
                        &line,
                        Instant::now(),
                        progress,
                        completed_files,
                        last_path,
                        &mut gauge,
                    );
                }
            }
            // The tool has exited: anything still alive is an orphan holding the output pipes.
            running.job.terminate();
            running.join_readers();
            running.record_fragments();
            while let Ok(line) = running.lines.try_recv() {
                if !ignored(&line) {
                    handle_machine_line(
                        &line,
                        Instant::now(),
                        progress,
                        completed_files,
                        last_path,
                        &mut gauge,
                    );
                }
            }
            if running.overflow.load(std::sync::atomic::Ordering::Acquire) {
                bail!(crate::i18n::ui("Medya çıktı kuyruğu sınırı aşıldı; eksik playlist yayınlanmadı", "The media output queue limit was exceeded; the incomplete playlist was not published"))
            }
            return Ok(match relisted.get() {
                true => MonitorOutcome::Relisted,
                false => MonitorOutcome::Exited(status),
            });
        }
        match running.lines.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                activity.observe(&line);
                if !ignored(&line) {
                    handle_machine_line(
                        &line,
                        Instant::now(),
                        progress,
                        completed_files,
                        last_path,
                        &mut gauge,
                    );
                }
                activity.touch();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

pub(super) fn handle_machine_line(
    line: &str,
    now: Instant,
    progress: &mut dyn FnMut(TransferProgress),
    completed_files: &mut HashSet<PathBuf>,
    last_path: &mut Option<PathBuf>,
    gauge: &mut DownloadGauge,
) {
    if let Some(fields) = line.strip_prefix(PROGRESS_PREFIX) {
        let values: Vec<_> = fields.split('\t').collect();
        if values.len() >= 3 {
            let current = parse_number(values[1]).unwrap_or(0);
            let total = parse_number(values[2]);
            progress(gauge.report(current, total, values[0] == "finished", now));
        }
    } else if line.starts_with(POSTPROCESS_PREFIX) {
        gauge.latest = None;
        progress(TransferProgress {
            ranges: None,
            resumable: None,
            downloaded: gauge.count(),
            total: None,
            speed: 0,
            eta: None,
            phase_name: "processing with ffmpeg",
            phase: crate::model::processing_phase().into(),
            processing: true,
        });
    } else if let Some(json_path) = line.strip_prefix(FILE_PREFIX) {
        if let Ok(path) = serde_json::from_str::<String>(json_path) {
            let path = PathBuf::from(path);
            if path.is_file() {
                completed_files.insert(path.clone());
            }
            *last_path = Some(path);
        }
    }
}

pub(super) fn parse_number(value: &str) -> Option<u64> {
    let value = value.trim();
    if matches!(value, "" | "NA" | "None" | "null" | "unknown") {
        return None;
    }
    value
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v as u64)
}
pub(super) fn completed_file_bytes(files: &HashSet<PathBuf>) -> u64 {
    files
        .iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
        .fold(0u64, u64::saturating_add)
}
/// The NTSTATUS codes with which Windows ends a program that went wrong itself, as a tool can over a
/// damaged file: an access violation, a division by zero, a full stack, a corrupt heap and a failed
/// check of its own. An illegal instruction speaks of the processor.
const CRASHES: [u32; 5] = [
    0xc000_0005,
    0xc000_0094,
    0xc000_00fd,
    0xc000_0374,
    0xc000_0409,
];

/// What stopped a tool where that was this computer and not the file: the tool says that it was
/// refused memory, space or access, or Windows ended it with an NTSTATUS that is none of `CRASHES`,
/// for want of memory or because it could not be started.
pub(super) fn machine_failure(result: &Captured) -> Option<String> {
    const REFUSALS: [&str; 4] = [
        "Cannot allocate memory",
        "Permission denied",
        "Input/output error",
        "No space left on device",
    ];
    let refused = |line: &&str| REFUSALS.iter().any(|refusal| line.contains(*refusal));
    if let Some(line) = result.stderr.lines().find(refused) {
        return Some(line.trim().to_owned());
    }
    let status = result.status.code().unwrap_or_default() as u32;
    ((0xc000_0000..=0xc000_ffff).contains(&status) && !CRASHES.contains(&status))
        .then(|| format!("NTSTATUS 0x{status:08x}"))
}

/// The error of a check that this computer did not let a tool finish, which says nothing of the
/// file.
pub(super) fn unchecked(reason: &str) -> anyhow::Error {
    let error = anyhow!(crate::i18n::ui_format!(
        "Dosya bu bilgisayardaki bir sorun yüzünden denetlenemedi: {0}",
        "The file could not be checked because of a problem on this computer: {0}",
        reason
    ));
    machine_error(reason, error)
}

/// `error` as one of this computer, for what `machine_failure` gave as the `reason`.
pub(super) fn machine_error(reason: &str, error: anyhow::Error) -> anyhow::Error {
    let kind = match reason.contains("No space left on device") {
        true => std::io::ErrorKind::StorageFull,
        false => std::io::ErrorKind::Other,
    };
    std::io::Error::new(kind, error).into()
}

/// `crate::output::require_space` with an error that `disk_is_full` knows where the space is known
/// and too little.
pub(super) fn require_space(output: &Path, required: u64) -> Result<()> {
    crate::output::require_space(output, required).map_err(|error| {
        if error.is::<std::io::Error>() {
            return error;
        }
        std::io::Error::new(std::io::ErrorKind::StorageFull, error).into()
    })
}

pub(super) fn disk_is_full(error: &anyhow::Error) -> bool {
    let mut errors = error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>());
    errors.any(|error| error.kind() == std::io::ErrorKind::StorageFull)
}

/// Reads `path` from its start to its end. A tool that is refused a part of a file can call the
/// file damaged, or take it for a shorter one.
pub(super) fn read_through(path: &Path) -> std::io::Result<()> {
    let mut file = std::io::BufReader::with_capacity(1 << 20, fs::File::open(path)?);
    std::io::copy(&mut file, &mut std::io::sink())?;
    Ok(())
}

pub(super) fn path_bytes(path: &Path) -> Result<u64> {
    let metadata = fs::metadata(path).with_context(|| {
        crate::i18n::ui_format!(
            "Tamamlanan medya bulunamadı: {0}",
            "The completed media was not found: {0}",
            path.display()
        )
    })?;
    if metadata.is_file() {
        return Ok(metadata.len());
    }
    let mut total = 0u64;
    let mut pending = vec![path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            if ty.is_dir() {
                pending.push(entry.path());
            } else if ty.is_file() {
                total = total.saturating_add(entry.metadata()?.len());
            }
        }
    }
    Ok(total)
}

pub(super) struct BoundedLines {
    pub(super) lines: VecDeque<String>,
    pub(super) bytes: usize,
    pub(super) limit: usize,
}
impl BoundedLines {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            bytes: 0,
            limit,
        }
    }
    pub(super) fn push(&mut self, line: String) {
        let line = bounded_tail(&line, self.limit.saturating_sub(1));
        self.bytes = self.bytes.saturating_add(line.len() + 1);
        self.lines.push_back(line);
        while self.bytes > self.limit && self.lines.len() > 1 {
            if let Some(line) = self.lines.pop_front() {
                self.bytes = self.bytes.saturating_sub(line.len() + 1);
            }
        }
    }
    pub(super) fn text(&self) -> String {
        self.lines
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}
pub(super) fn read_bounded(reader: &mut dyn Read, limit: usize) -> String {
    let mut log = BoundedLines::new(limit);
    for line in bounded_lines(reader, limit).map_while(Result::ok) {
        log.push(line);
    }
    log.text()
}

pub(super) fn useful_error(stderr: &str, secrets: &[String]) -> String {
    let mut result = stderr
        .replace("Reading options from STDIN - EOF (Ctrl+Z) to end:", "")
        .trim()
        .to_string();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        result = result.replace(secret, crate::i18n::ui("[gizlendi]", "[redacted]"));
    }
    // Generic extractor IDs may be a signed URL query or an opaque CDN path.
    // The actual failure after the ID is useful; repeating that ID can expose tokens.
    result = result
        .lines()
        .map(|line| {
            if let Some(detail) = line.trim_start().strip_prefix("ERROR: [generic] ") {
                if let Some((identifier, failure)) = detail.split_once(": ") {
                    if !identifier.is_empty() && !identifier.chars().any(char::is_whitespace) {
                        return format!("ERROR: [generic] {failure}");
                    }
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    result = redact_url_credentials(&result);
    if result.is_empty() {
        crate::i18n::ui(
            "Medya bileşeni ayrıntı vermeden başarısız oldu",
            "The media component failed without giving details",
        )
        .into()
    } else {
        bounded_tail(&result, MAX_ERROR_BYTES)
    }
}
pub(super) fn redact_url_credentials(text: &str) -> String {
    text.split_whitespace()
        .map(|token| {
            let trimmed =
                token.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ','));
            if let Ok(mut url) = Url::parse(trimmed) {
                if matches!(url.scheme(), "http" | "https") {
                    if !url.username().is_empty() {
                        let _ = url.set_username("redacted");
                    }
                    if url.password().is_some() {
                        let _ = url.set_password(Some("redacted"));
                    }
                    let keys: Vec<_> = url.query_pairs().map(|(key, _)| key.into_owned()).collect();
                    if !keys.is_empty() {
                        url.query_pairs_mut()
                            .clear()
                            .extend_pairs(keys.into_iter().map(|key| (key, "redacted")));
                    }
                    url.set_fragment(None);
                    return token.replace(trimmed, url.as_str());
                }
            }
            token.to_string()
        })
        .collect::<Vec<_>>()
        .join(" ")
}
pub(super) fn bounded_tail(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    if max < '…'.len_utf8() {
        return String::new();
    }
    let keep = max - '…'.len_utf8();
    let mut start = value.len().saturating_sub(keep);
    while !value.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &value[start..])
}

/// Lines of `reader` for error text: a line cut at its byte limit ends with a marker.
pub(super) fn bounded_lines<R: Read>(
    reader: R,
    limit: usize,
) -> impl Iterator<Item = std::io::Result<String>> {
    cut_lines(reader, limit).map(|line| {
        line.map(|(text, truncated)| {
            if truncated {
                text + crate::i18n::ui(" [satır kesildi]", " [line truncated]")
            } else {
                text
            }
        })
    })
}

/// Lines of `reader`, each kept to `limit` bytes, with whether the line was cut.
pub(super) fn cut_lines<R: Read>(
    reader: R,
    limit: usize,
) -> impl Iterator<Item = std::io::Result<(String, bool)>> {
    let mut reader = BufReader::new(reader);
    std::iter::from_fn(move || {
        let mut line = Vec::new();
        let mut seen = false;
        let mut truncated = false;
        loop {
            let buffer = match reader.fill_buf() {
                Ok(b) => b,
                Err(e) => return Some(Err(e)),
            };
            if buffer.is_empty() {
                return seen.then(|| Ok((String::from_utf8_lossy(&line).into_owned(), truncated)));
            }
            seen = true;
            let end = buffer
                .iter()
                .position(|b| *b == b'\n')
                .map(|i| i + 1)
                .unwrap_or(buffer.len());
            let newline = buffer[end - 1] == b'\n';
            let keep = end.min(limit.saturating_sub(line.len()));
            truncated |= keep < end;
            line.extend_from_slice(&buffer[..keep]);
            reader.consume(end);
            if newline {
                return Some(Ok((
                    String::from_utf8_lossy(&line)
                        .trim_end_matches(['\r', '\n'])
                        .to_string(),
                    truncated,
                )));
            }
        }
    })
}
