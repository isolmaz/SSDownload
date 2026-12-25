//! Summary of the recorded event log: what happened, what failed and whose fault it was.
//!
//! The summary reads the `logs/events-*.jsonl` files and never touches the log itself, so it
//! works while the desktop is running and after a crash. It answers the question the log
//! exists for: which sites failed, with which codes, in the last N hours.

use crate::paths::AppPaths;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Count {
    pub name: String,
    pub count: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Summary {
    pub hours: i64,
    pub files: usize,
    pub events: u64,
    pub failures: u64,
    pub dropped: u64,
    pub first_ts: Option<String>,
    pub last_ts: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_outcome: BTreeMap<String, u64>,
    /// `app`, `site`, `drm` or `observation`: who can resolve the failures.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_owner: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_codes: Vec<Count>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_hosts: Vec<Count>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_events: Vec<Count>,
}

const TOP: usize = 10;

/// Reads the session log files and aggregates the last `hours` of activity.
pub fn summary(paths: &AppPaths, hours: i64) -> Result<Summary> {
    summarize(paths, hours, None)
}

/// `summary`, without what `may_leave` keeps out of a package about the `sites` when they are
/// given.
fn summarize(paths: &AppPaths, hours: i64, sites: Option<&BTreeSet<String>>) -> Result<Summary> {
    let logs = paths.base_dir.join("logs");
    let cutoff = chrono::Local::now() - chrono::Duration::hours(hours);
    let mut summary = Summary {
        hours,
        ..Summary::default()
    };
    let mut codes: BTreeMap<String, u64> = BTreeMap::new();
    let mut hosts: BTreeMap<String, u64> = BTreeMap::new();
    let mut events: BTreeMap<String, u64> = BTreeMap::new();
    // A file is named after the local day it was written on, which a change of the time zone
    // moves by one at most.
    let first_day = (cutoff - chrono::Duration::days(1))
        .format("%Y%m%d")
        .to_string();
    let mut files = Vec::new();
    if logs.is_dir() {
        for entry in std::fs::read_dir(&logs).context(crate::i18n::ui(
            "Günlük klasörü okunamadı",
            "The log folder could not be read",
        ))? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if part_of_log(&name, EVENT_LOG).is_some_and(|(day, _)| day >= first_day.as_str()) {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    // The window can span a UTC-offset change (a session recorded in another time zone, or
    // a daylight-saving switch elsewhere), so the bounds are tracked as instants and only
    // formatted once at the end: formatted text compared as a string can invert the order.
    let mut first: Option<chrono::DateTime<chrono::FixedOffset>> = None;
    let mut last: Option<chrono::DateTime<chrono::FixedOffset>> = None;
    for path in &files {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        summary.files += 1;
        for line in text.lines() {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let Some(stamp) = value
                .get("ts")
                .and_then(|value| value.as_str())
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            else {
                continue;
            };
            if stamp.with_timezone(&chrono::Local) < cutoff {
                continue;
            }
            if sites.is_some_and(|sites| !event_may_leave(&value, sites)) {
                continue;
            }
            summary.events += 1;
            first = Some(first.map_or(stamp, |value| value.min(stamp)));
            last = Some(last.map_or(stamp, |value| value.max(stamp)));
            if let Some(name) = value.get("event").and_then(|value| value.as_str()) {
                *events.entry(name.to_owned()).or_default() += 1;
            }
            if let Some(outcome) = value.get("outcome").and_then(|value| value.as_str()) {
                *summary.by_outcome.entry(outcome.to_owned()).or_default() += 1;
                if outcome == "failed" {
                    summary.failures += 1;
                }
            }
            if let Some(code) = value.get("code").and_then(|value| value.as_str()) {
                *codes.entry(code.to_owned()).or_default() += 1;
            }
            if let Some(owner) = value.get("owner").and_then(|value| value.as_str()) {
                *summary.by_owner.entry(owner.to_owned()).or_default() += 1;
            }
            if let Some(host) = value.get("host").and_then(|value| value.as_str()) {
                *hosts.entry(host.to_owned()).or_default() += 1;
            }
            if value.get("event").and_then(|value| value.as_str()) == Some("log.dropped") {
                if let Some(detail) = value.get("detail").and_then(|value| value.as_str()) {
                    if let Some(number) = detail.split_whitespace().next() {
                        summary.dropped += number.parse::<u64>().unwrap_or(0);
                    }
                }
            }
        }
    }
    summary.dropped = summary.dropped.max(crate::logging::dropped_events());
    summary.first_ts = first.map(|value| value.to_rfc3339());
    summary.last_ts = last.map(|value| value.to_rfc3339());
    summary.top_codes = top(codes);
    summary.top_hosts = top(hosts);
    summary.top_events = top(events);
    Ok(summary)
}

/// The names of the two session logs: what stands before the day and after the rotation index.
const EVENT_LOG: (&str, &str) = ("events-", ".jsonl");
const TEXT_LOG: (&str, &str) = ("ssdownload-", ".log");

/// The day (`YYYYMMDD`) and the rotation index of a file of `log`: 0 for the file that is written
/// to, then 1 for the newest archive.
fn part_of_log<'a>(name: &'a str, log: (&str, &str)) -> Option<(&'a str, usize)> {
    let part = name.strip_prefix(log.0)?.strip_suffix(log.1)?;
    match part.split_once('.') {
        Some((day, index)) => Some((day, index.parse().ok()?)),
        None => Some((part, 0)),
    }
}

/// Whether an event may enter a package about downloads from `sites`. The browser extension
/// reports the site of a page, so its events that name another one and no job stay behind.
fn may_leave(event: &str, host: Option<&str>, job: Option<&str>, sites: &BTreeSet<String>) -> bool {
    !event.starts_with("ext.") || job.is_some() || host.is_none_or(|host| sites.contains(host))
}

fn event_may_leave(event: &serde_json::Value, sites: &BTreeSet<String>) -> bool {
    let field = |name: &str| event.get(name).and_then(|value| value.as_str());
    may_leave(
        field("event").unwrap_or_default(),
        field("host"),
        field("job"),
        sites,
    )
}

/// `event_may_leave` for a line of the text log: `<time> <level> <channel> | <event> | <fields>`.
fn line_may_leave(line: &str, sites: &BTreeSet<String>) -> bool {
    let mut fields = line.split(" | ").skip(1);
    let event = fields.next().unwrap_or_default();
    let host = fields.find_map(|field| field.strip_prefix("site="));
    // The job stands right behind the site; the detail after them can hold a text of a page.
    let job = fields.next().and_then(|field| field.strip_prefix("job="));
    may_leave(event, host, job, sites)
}

fn top(values: BTreeMap<String, u64>) -> Vec<Count> {
    let mut counts: Vec<Count> = values
        .into_iter()
        .map(|(name, count)| Count { name, count })
        .collect();
    counts.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then(left.name.cmp(&right.name))
    });
    counts.truncate(TOP);
    counts
}

/// Builds one shareable ZIP with the job metadata, the session summary and the recent logs.
///
/// There is no delete step: every package is a new timestamped file, and the per-day log files
/// it copies stay where they are.
/// A written diagnostics package: readable files in a folder plus the same snapshot as one ZIP.
#[derive(Debug, Clone)]
pub struct Package {
    pub folder: std::path::PathBuf,
    pub zip: std::path::PathBuf,
}

/// Writes the job metadata, the session summary, the recent logs and the job timelines into
/// `SSDownload-teshis-<version>-<stamp>/` and the same entries into `…-<stamp>.zip`.
///
/// The files are copies, so the evidence cannot change while the package is read; there is no
/// delete step and a second package in the same minute gets a `-2` suffix. `sites` are the hosts
/// the downloads are about (see `may_leave`).
pub fn package(
    paths: &AppPaths,
    jobs: &[serde_json::Value],
    sites: &BTreeSet<String>,
    hours: i64,
) -> Result<Package> {
    let entries = collect_entries(paths, jobs, sites, hours)?;
    write_package(paths, "SSDownload-teshis", entries)
}

/// Everything a report carries besides the failure itself. The page HTML is the
/// one field that can hold site-bound markup, so it is written as its own file
/// and never uploaded: the whole report stays under the profile.
#[derive(Debug, Clone, Default)]
pub struct ReportContext {
    /// Stable registry code the failure was classified with, when it has one.
    pub code: Option<String>,
    /// The user-facing failure text as the window showed it. Stored without the credentials and
    /// the query of the addresses in it.
    pub message: String,
    pub job_id: Option<String>,
    pub job_name: Option<String>,
    /// Page the attempt came from. Stored redacted (no query, no fragment).
    pub site_url: Option<String>,
    pub page_title: Option<String>,
    /// Bounded page markup captured at handoff time, when the browser supplied it.
    pub page_html: Option<String>,
    /// Where that markup came from: `handoff` (the browser captured the page the
    /// user clicked in) or `desktop` (this process read the page itself because
    /// the browser supplied nothing). `None` when the report carries no markup.
    pub page_html_source: Option<&'static str>,
    /// Response status the desktop read answered with; the browser handoff does
    /// not record one.
    pub page_html_status: Option<u16>,
}

/// Longest page markup a report carries. The browser bounds its own capture with
/// the same number, so a desktop read is truncated to the same size.
pub const PAGE_MARKUP_LIMIT: usize = 192 * 1024;

/// Largest response body the desktop reads while filling in a report. It is a
/// read bound only: page markup is evidence, never a rendering input.
const PAGE_FETCH_LIMIT: usize = 512 * 1024;

/// Page markup read by the desktop when the browser handed none over, with the
/// response status that carried it. A failing page's own error body is exactly
/// the evidence a report wants, so no status is filtered out.
pub(crate) struct PageMarkup {
    pub html: String,
    pub status: u16,
}

/// Reads the page a failure came from, so a report carries markup the browser
/// did not hand over. The address is the redacted one the report stores (query
/// and fragment are gone), the request carries no credentials, no cookies and no
/// referer, and the transfer is restricted to http(s). The report itself still
/// uploads nothing, and a failure to read the page only means the report has no
/// `sayfa.html`.
pub(crate) fn fetch_page_markup(
    network: &crate::network::NetworkGovernor,
    url: &str,
) -> Option<PageMarkup> {
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return None;
    }
    let mut easy = network
        .wildcard_easy(parsed.as_str(), &Default::default())
        .ok()?;
    restrict_to_http(&mut easy).ok()?;
    easy.url(parsed.as_str()).ok()?;
    easy.useragent(crate::tools::USER_AGENT).ok()?;
    easy.follow_location(true).ok()?;
    easy.max_redirections(5).ok()?;
    easy.fail_on_error(false).ok()?;
    easy.connect_timeout(std::time::Duration::from_secs(8))
        .ok()?;
    easy.timeout(std::time::Duration::from_secs(15)).ok()?;
    easy.ssl_verify_peer(true).ok()?;
    easy.ssl_verify_host(true).ok()?;
    let mut body: Vec<u8> = Vec::new();
    let read = {
        let mut transfer = easy.transfer();
        transfer
            .write_function(|chunk| {
                let kept = chunk.len().min(PAGE_FETCH_LIMIT - body.len());
                body.extend_from_slice(&chunk[..kept]);
                Ok(kept)
            })
            .ok()?;
        transfer.perform()
    };
    // At the limit the short count above ends the transfer with an error; the head of the page is
    // the useful part.
    if read.is_err() && body.len() < PAGE_FETCH_LIMIT {
        return None;
    }
    let status = easy.response_code().ok()?;
    let text = String::from_utf8_lossy(&body);
    Some(PageMarkup {
        html: bounded_markup(&strip_active_content(&text)),
        status: u16::try_from(status).unwrap_or_default(),
    })
}

/// Restricts one transfer to http and https, so a page address can never select
/// another protocol.
fn restrict_to_http(easy: &mut crate::network::GovernedEasy) -> Result<()> {
    let protocol = (curl_sys::CURLPROTO_HTTP | curl_sys::CURLPROTO_HTTPS) as std::os::raw::c_long;
    for option in [
        curl_sys::CURLOPT_PROTOCOLS,
        curl_sys::CURLOPT_REDIR_PROTOCOLS,
    ] {
        let code = unsafe { curl_sys::curl_easy_setopt(easy.raw(), option, protocol) };
        if code != curl_sys::CURLE_OK {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Sayfa okuması için aktarım protokol sınırı uygulanamadı",
                    "The transfer protocol limit for reading the page could not be applied"
                )
            );
        }
    }
    Ok(())
}

/// Escapes one string for text content. The report carries page markup as
/// evidence, never as a document the browser may execute.
fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Renders the captured markup as inert text inside a fixed, script-free
/// document. `default-src 'none'` (and the escaped `<pre>` body) means a
/// remote page cannot make the report execute or fetch anything, even if the
/// user opens `sayfa.html` from the folder the app reveals.
fn render_page_markup(html: &str) -> Vec<u8> {
    let title = crate::i18n::ui("SSDownload sayfa işaretlemesi", "SSDownload page markup");
    format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'\"><title>{}</title></head><body><pre style=\"white-space:pre-wrap;word-break:break-word\">{}</pre></body></html>\n",
        escape_html(title),
        escape_html(html)
    )
    .into_bytes()
}

/// Drops what a report never needs and would rather not carry: script bodies,
/// style sheets and comments. Page markup is evidence, so the rest is kept
/// verbatim.
fn strip_active_content(html: &str) -> String {
    const BLOCKS: [(&str, &str); 2] = [("<script", "</script>"), ("<style", "</style>")];
    let mut out = String::with_capacity(html.len().min(PAGE_MARKUP_LIMIT));
    let mut cursor = 0;
    while cursor < html.len() {
        let next = BLOCKS
            .iter()
            .filter_map(|(open, close)| {
                find_ignore_ascii_case(html, open, cursor).map(|start| {
                    (
                        start,
                        find_ignore_ascii_case(html, close, start).map(|end| end + close.len()),
                    )
                })
            })
            .chain(find_ignore_ascii_case(html, "<!--", cursor).map(|start| {
                (
                    start,
                    find_ignore_ascii_case(html, "-->", start).map(|end| end + 3),
                )
            }))
            .min_by_key(|(start, _)| *start);
        let Some((start, end)) = next else {
            break;
        };
        out.push_str(&html[cursor..start]);
        cursor = end.unwrap_or(html.len());
    }
    out.push_str(&html[cursor.min(html.len())..]);
    out
}

/// Truncates to [`PAGE_MARKUP_LIMIT`] on a character boundary, marking the cut.
fn bounded_markup(html: &str) -> String {
    if html.len() <= PAGE_MARKUP_LIMIT {
        return html.to_owned();
    }
    let mut end = PAGE_MARKUP_LIMIT;
    while end > 0 && !html.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = html[..end].to_owned();
    out.push_str(crate::i18n::ui(
        "\n<!-- sayfa işaretlemesi kısaltıldı -->",
        "\n<!-- page markup truncated -->",
    ));
    out
}

/// Byte offset of `needle` in `haystack` at or after `from`, ignoring ASCII case.
fn find_ignore_ascii_case(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    let hay = haystack.as_bytes();
    let pin = needle.as_bytes();
    if pin.is_empty() || hay.len() < pin.len() || from > hay.len() - pin.len() {
        return None;
    }
    (from..=hay.len() - pin.len())
        .find(|&index| hay[index..index + pin.len()].eq_ignore_ascii_case(pin))
}

/// Writes a failure report: the diagnostics package plus `hata.json` (what the
/// user was doing) and, when the browser handed one over, `sayfa.html` as inert
/// escaped text in a script-free document.
///
/// Nothing here leaves the machine; the report exists so the user can attach it
/// to a bug report by hand.
pub fn report(
    paths: &AppPaths,
    jobs: &[serde_json::Value],
    sites: &BTreeSet<String>,
    hours: i64,
    context: &ReportContext,
) -> Result<Package> {
    let mut entries = collect_entries(paths, jobs, sites, hours)?;
    let markup_bytes = context.page_html.as_ref().map(|html| html.len());
    let rendered_html = context.page_html.as_deref().map(render_page_markup);
    entries.push((
        "hata.json".to_owned(),
        serde_json::to_vec_pretty(&serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "reported_at": chrono::Local::now().to_rfc3339(),
            "code": context.code,
            // Cut to its length only once the folder is gone, or half of the name can stay.
            "message": crate::logging::sanitize(&without_user_folder(&context.message, &user_folders())),
            "job_id": context.job_id,
            "job_name": context.job_name,
            "site_url": context.site_url,
            "page_title": context.page_title,
            "page_html": markup_bytes.map(|markup_bytes| serde_json::json!({
                "file": "sayfa.html",
                "bytes": rendered_html.as_ref().map(Vec::len),
                "markup_bytes": markup_bytes,
                "encoding": "escaped-html",
                "source": context.page_html_source,
                "status": context.page_html_status,
                "note": crate::i18n::ui(
                    "Sayfa işaretlemesi oturuma bağlı veri içerebilir; rapor yalnız bu klasörde durur.",
                    "The page markup may contain session-bound data; the report stays only in this folder.",
                ),
            })),
        }))?,
    ));
    if let Some(rendered) = rendered_html {
        entries.push(("sayfa.html".to_owned(), rendered));
    }
    write_package(paths, "SSDownload-hata", entries)
}

/// Files of each session log, and job timelines, that a package holds at most.
const LOG_FILES: usize = 4;
const JOB_TIMELINES: usize = 50;

/// The names of the files in `folder`; none when it cannot be read.
fn file_names(folder: &std::path::Path) -> impl Iterator<Item = String> {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
}

/// The shared payload: job metadata, the session summary, the system block and
/// the newest logs and job timelines.
fn collect_entries(
    paths: &AppPaths,
    jobs: &[serde_json::Value],
    sites: &BTreeSet<String>,
    hours: i64,
) -> Result<Vec<(String, Vec<u8>)>> {
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    entries.push((
        "diagnostics.json".to_owned(),
        serde_json::to_vec_pretty(jobs)?,
    ));
    entries.push((
        "session.json".to_owned(),
        serde_json::to_vec_pretty(&summarize(paths, hours, Some(sites))?)?,
    ));
    entries.push((
        "system.json".to_owned(),
        serde_json::to_vec_pretty(&serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "session": crate::logging::session_id(),
            "level": crate::logging::level().map(|level| level.as_str()),
            "dropped_events": crate::logging::dropped_events(),
        }))?,
    ));
    // Only the newest files enter the package, so a long history cannot push the interesting days
    // out: of each session log by the day and the rotation index in the name, of the job
    // timelines, whose names tell no order, by the modification time.
    let logs = paths.base_dir.join("logs");
    for log in [EVENT_LOG, TEXT_LOG] {
        let mut parts: Vec<(String, usize, String)> = file_names(&logs)
            .filter_map(|name| {
                let (day, index) = part_of_log(&name, log)?;
                Some((day.to_owned(), index, name))
            })
            .collect();
        parts.sort_unstable_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
        for (_, _, name) in parts.into_iter().take(LOG_FILES) {
            let Ok(bytes) = std::fs::read(logs.join(&name)) else {
                continue;
            };
            let mut kept = String::with_capacity(bytes.len());
            for line in String::from_utf8_lossy(&bytes).lines() {
                let leaves = if log == EVENT_LOG {
                    serde_json::from_str(line).is_ok_and(|event| event_may_leave(&event, sites))
                } else {
                    line_may_leave(line, sites)
                };
                if leaves {
                    kept.push_str(line);
                    kept.push('\n');
                }
            }
            entries.push((format!("logs/{name}"), kept.into_bytes()));
        }
    }
    let timelines = logs.join("jobs");
    // A file whose modification time cannot be read sorts last; the name settles equal times.
    let mut recent: Vec<(Option<std::time::SystemTime>, String)> = file_names(&timelines)
        .map(|name| {
            let modified =
                std::fs::metadata(timelines.join(&name)).and_then(|meta| meta.modified());
            (modified.ok(), name)
        })
        .collect();
    recent.sort_unstable_by(|left, right| right.cmp(left));
    for (_, name) in recent.into_iter().take(JOB_TIMELINES) {
        if let Ok(bytes) = std::fs::read(timelines.join(&name)) {
            entries.push((format!("logs/jobs/{name}"), bytes));
        }
    }

    Ok(entries)
}

/// The names of the user's own folder in Windows: the full one and, for an account name that is
/// longer than 8 letters or has a blank, the short (8.3) one, which `%TEMP%` has.
fn user_folders() -> Vec<String> {
    let full = std::env::var("USERPROFILE").unwrap_or_default();
    let short = short_form(&full);
    let mut folders = vec![full];
    folders.extend(short);
    folders.retain(|folder| !folder.is_empty());
    folders
}

/// The short (8.3) form of the path of an existing `folder`, `None` when it has no other one.
fn short_form(folder: &str) -> Option<String> {
    let path: Vec<u16> = folder.encode_utf16().chain(Some(0)).collect();
    let mut short = vec![0u16; path.len().max(260)];
    let length = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(
            path.as_ptr(),
            short.as_mut_ptr(),
            short.len() as u32,
        )
    };
    let short = String::from_utf16_lossy(short.get(..length as usize)?);
    (!short.is_empty() && !short.eq_ignore_ascii_case(folder)).then_some(short)
}

/// `text` with each of `folders`, the names of the user's own one in Windows, written as
/// `%USERPROFILE%`, because they are made of the name of the account.
fn without_user_folder(text: &str, folders: &[impl AsRef<str>]) -> String {
    let mut hidden = String::with_capacity(text.len());
    let mut from = 0;
    let mut last = None;
    for (at, letter) in text.char_indices() {
        let before = last.replace(letter);
        // `after_letter` passes over a run of these at once, so no letter of the run finds what
        // its first one did not.
        let in_run = before == Some(letter) && matches!(letter, '\\' | COMBINING_DOT);
        if at < from || in_run {
            continue;
        }
        let after_slash = matches!(before, Some('/' | '\\'));
        let found = folders
            .iter()
            .find_map(|folder| after_folder(&text[at..], folder.as_ref(), after_slash));
        if let Some(rest) = found {
            hidden.push_str(&text[from..at]);
            hidden.push_str("%USERPROFILE%");
            from = text.len() - rest.len();
        }
    }
    hidden.push_str(&text[from..]);
    hidden
}

/// The dot that full case mapping leaves behind the `i` of an `İ`.
const COMBINING_DOT: char = '\u{307}';

/// What follows `folder` in a `text` that starts with it, in any case and however often it is
/// escaped: each round doubles the backslashes, so any number of slashes parts two names, and
/// those before the name of a server are not part of the match. `after_slash`, behind a slash, the
/// drive can be without its colon: Git Bash writes `/c/Users` and WSL `/mnt/c/Users`.
fn after_folder<'a>(text: &'a str, folder: &str, after_slash: bool) -> Option<&'a str> {
    let mut rest = text;
    let letters = folder.trim_start_matches('\\').chars();
    for wanted in letters.filter(|letter| *letter != COMBINING_DOT) {
        if wanted != '\\' {
            rest = match after_letter(rest, wanted) {
                None if wanted == ':' && after_slash => rest,
                found => found?,
            };
            continue;
        }
        let slash = |text: &'a str| after_letter(text, '\\').or_else(|| after_letter(text, '/'));
        rest = slash(rest)?;
        while let Some(next) = slash(rest) {
            rest = next;
        }
    }
    Some(rest)
}

/// What follows `wanted` in a `text` that starts with it: as it is, percent-encoded or as an
/// escape of Python or JSON.
fn after_letter(text: &str, wanted: char) -> Option<&str> {
    let text = text.trim_start_matches(COMBINING_DOT);
    let first = text.chars().next()?;
    if same_letter(first, wanted) {
        return Some(&text[first.len_utf8()..]);
    }
    let (letter, rest) = match first {
        '%' => percent_encoded(text)?,
        '\\' | 'x' | 'u' | 'U' => escaped(text)?,
        _ => return None,
    };
    same_letter(letter, wanted).then_some(rest)
}

fn same_letter(left: char, right: char) -> bool {
    if left.is_ascii() && right.is_ascii() {
        return left.eq_ignore_ascii_case(&right);
    }
    // `ı` meets `I` only in upper case.
    let folded = |letter: char| {
        letter
            .to_lowercase()
            .flat_map(char::to_uppercase)
            .filter(|part| *part != COMBINING_DOT)
    };
    folded(left).eq(folded(right))
}

/// The letter whose UTF-8 bytes `text` starts with as `%C4%B1`, and what follows it.
fn percent_encoded(text: &str) -> Option<(char, &str)> {
    let mut bytes = [0u8; 4];
    let mut rest = text;
    for length in 1..=bytes.len() {
        let mut code;
        (code, rest) = hex_number(rest.strip_prefix('%')?, 2)?;
        // `%25` is the percent sign of the round of encoding before.
        while let Some((inner, next)) = hex_number(rest, 2).filter(|_| code == 0x25) {
            (code, rest) = (inner, next);
        }
        bytes[length - 1] = code as u8;
        if let Ok(letter) = std::str::from_utf8(&bytes[..length]) {
            return Some((letter.chars().next()?, rest));
        }
    }
    None
}

/// The letter `text` starts with as `\xfc`, `\u0131`, `\U00000131` or, for one above U+FFFF in JSON,
/// `\ud83d\ude00`, and what follows it. The slashes before a name can have taken the backslash.
fn escaped(text: &str) -> Option<(char, &str)> {
    let code = text.trim_start_matches('\\');
    let digits = match code.chars().next()? {
        'x' => 2,
        'u' => 4,
        'U' => 8,
        _ => return None,
    };
    let (code, rest) = hex_number(&code[1..], digits)?;
    if let Some(letter) = char::from_u32(code) {
        return Some((letter, rest));
    }
    let low = rest.trim_start_matches('\\').strip_prefix('u')?;
    let (low, rest) = hex_number(low, 4)?;
    let halves = [u16::try_from(code).ok()?, low as u16];
    let letter = char::decode_utf16(halves).next()?.ok()?;
    Some((letter, rest))
}

fn hex_number(text: &str, digits: usize) -> Option<(u32, &str)> {
    let (number, rest) = text.split_at_checked(digits)?;
    Some((u32::from_str_radix(number, 16).ok()?, rest))
}

/// Writes one folder plus the same contents as a ZIP under a shared stem. The files can be handed
/// on, so none names the Windows account in a path.
fn write_package(
    paths: &AppPaths,
    prefix: &str,
    mut entries: Vec<(String, Vec<u8>)>,
) -> Result<Package> {
    let folders = user_folders();
    for (_, bytes) in &mut entries {
        *bytes = without_user_folder(&String::from_utf8_lossy(bytes), &folders).into_bytes();
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M").to_string();
    let stem = format!("{prefix}-{}-{stamp}", env!("CARGO_PKG_VERSION"));
    let (folder, zip_path) = free_names(&paths.base_dir, &stem);
    for (name, bytes) in &entries {
        let target = folder.join(name);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, bytes).with_context(|| {
            crate::i18n::ui_format!(
                "Teşhis paketi yazılamadı: {0}",
                "The diagnostics package could not be written: {0}",
                target.display()
            )
        })?;
    }
    let file = std::fs::File::create(&zip_path).with_context(|| {
        crate::i18n::ui_format!(
            "Teşhis paketi oluşturulamadı: {0}",
            "The diagnostics package could not be created: {0}",
            zip_path.display()
        )
    })?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in &entries {
        zip.start_file(name.as_str(), options)?;
        std::io::Write::write_all(&mut zip, bytes)?;
    }
    zip.finish().context(crate::i18n::ui(
        "Teşhis paketi tamamlanamadı",
        "The diagnostics package could not be completed",
    ))?;
    Ok(Package {
        folder,
        zip: zip_path,
    })
}

/// The folder and the ZIP share one stem; a name already in use gets `-2`, `-3`, ...
fn free_names(base: &std::path::Path, stem: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    for suffix in 1..1000 {
        let candidate = if suffix == 1 {
            stem.to_owned()
        } else {
            format!("{stem}-{suffix}")
        };
        let folder = base.join(&candidate);
        let zip = base.join(format!("{candidate}.zip"));
        if !folder.exists() && !zip.exists() {
            return (folder, zip);
        }
    }
    let folder = base.join(format!("{stem}-{}", uuid::Uuid::new_v4()));
    let zip = folder.with_extension("zip");
    (folder, zip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_report_carries_the_context_markup_and_the_diagnostics_payload() {
        let base = std::env::temp_dir().join(format!("ssdownload-report-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(base.join("logs")).unwrap();
        let paths = AppPaths::new(base.clone()).unwrap();
        let html = "<html><body onload=\"alert(1)\"><script>alert(2)</script><img src=x onerror=\"alert(3)\">oynatıcı</body></html>";
        let context = ReportContext {
            code: Some("SSD-MED-015".into()),
            message: "Seçilen çözünürlük artık yok".into(),
            job_id: Some("job-1".into()),
            job_name: Some("klip".into()),
            site_url: Some("https://site.example".into()),
            page_title: None,
            page_html: Some(html.into()),
            page_html_source: Some("handoff"),
            page_html_status: None,
        };
        let written = report(
            &paths,
            &[serde_json::json!({"error_code": "SSD-MED-015"})],
            &BTreeSet::new(),
            24,
            &context,
        )
        .unwrap();

        let name = written
            .folder
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            name.starts_with(&format!("SSDownload-hata-{}-", env!("CARGO_PKG_VERSION"))),
            "{name}"
        );
        // The failure itself is readable without opening the archive.
        let meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(written.folder.join("hata.json")).unwrap())
                .unwrap();
        assert_eq!(meta["code"], "SSD-MED-015");
        assert_eq!(meta["job_id"], "job-1");
        assert_eq!(meta["site_url"], "https://site.example");
        assert_eq!(meta["page_html"]["file"], "sayfa.html");
        assert_eq!(meta["page_html"]["markup_bytes"], html.len());
        assert_eq!(meta["page_html"]["encoding"], "escaped-html");
        assert_eq!(meta["page_html"]["source"], "handoff");
        let rendered = std::fs::read(written.folder.join("sayfa.html")).unwrap();
        let rendered = String::from_utf8(rendered).unwrap();
        assert_eq!(meta["page_html"]["bytes"], rendered.len());
        assert!(rendered.contains("default-src 'none'"));
        assert!(rendered.contains("&lt;html&gt;"));
        assert!(rendered.contains("&lt;script&gt;"));
        assert!(!rendered.contains("<body onload"));
        assert!(!rendered.contains("<script>"));
        assert!(!rendered.contains("<img src=x"));
        // The diagnostics payload travels with it, and the ZIP mirrors the folder.
        assert!(written.folder.join("session.json").is_file());
        assert!(written.folder.join("diagnostics.json").is_file());
        let archive_file = std::fs::File::open(&written.zip).unwrap();
        let mut archive = zip::ZipArchive::new(archive_file).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|index| {
                archive
                    .by_index(index)
                    .unwrap()
                    .name()
                    .unwrap()
                    .into_owned()
            })
            .collect();
        for expected in [
            "hata.json",
            "sayfa.html",
            "session.json",
            "diagnostics.json",
        ] {
            assert!(
                names.iter().any(|name| name == expected),
                "{expected} eksik: {names:?}"
            );
        }

        // A report without browser markup still carries the failure, and never
        // invents an empty page file.
        let bare = report(
            &paths,
            &[],
            &BTreeSet::new(),
            24,
            &ReportContext {
                message: "Analiz başarısız".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(bare.folder.join("hata.json").is_file());
        assert!(!bare.folder.join("sayfa.html").exists());

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn the_package_carries_the_summary_logs_and_job_timelines() {
        let base =
            std::env::temp_dir().join(format!("ssdownload-package-{}", uuid::Uuid::new_v4()));
        let logs = base.join("logs");
        let jobs = logs.join("jobs");
        std::fs::create_dir_all(&jobs).unwrap();
        std::fs::write(
            logs.join("events-20260101.jsonl"),
            "{\"ts\":\"2026-01-01T00:00:00.000+00:00\",\"event\":\"job.done\"}\n",
        )
        .unwrap();
        std::fs::write(logs.join("ssdownload-20260101.log"), "satır\n").unwrap();
        std::fs::write(jobs.join("job-abc.jsonl"), "{\"event\":\"job.stage\"}\n").unwrap();

        let paths = AppPaths::new(base.clone()).unwrap();
        let written = package(
            &paths,
            &[serde_json::json!({"error_code": null})],
            &BTreeSet::new(),
            24,
        )
        .unwrap();

        let name = written
            .folder
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            name.starts_with(&format!("SSDownload-teshis-{}-", env!("CARGO_PKG_VERSION"))),
            "{name}"
        );
        assert_eq!(
            written.zip.file_stem().unwrap(),
            written.folder.file_name().unwrap()
        );

        // The folder is the readable copy: the same entries are present as plain files.
        let expected = [
            "diagnostics.json",
            "session.json",
            "system.json",
            "logs/events-20260101.jsonl",
            "logs/jobs/job-abc.jsonl",
        ];
        for relative in expected {
            let file = written.folder.join(relative);
            assert!(file.is_file(), "{} eksik", file.display());
        }

        let archive_file = std::fs::File::open(&written.zip).unwrap();
        let mut archive = zip::ZipArchive::new(archive_file).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|index| {
                archive
                    .by_index(index)
                    .unwrap()
                    .name()
                    .unwrap()
                    .into_owned()
            })
            .collect();
        for relative in expected {
            assert!(
                names.iter().any(|name| name == relative),
                "{relative} eksik: {names:?}"
            );
        }

        // A second package in the same minute never overwrites the first one.
        let second = package(&paths, &[], &BTreeSet::new(), 24).unwrap();
        assert_ne!(second.folder, written.folder);

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn the_summary_counts_codes_hosts_and_owners_within_the_window() {
        let base =
            std::env::temp_dir().join(format!("ssdownload-diagnose-{}", uuid::Uuid::new_v4()));
        let logs = base.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let now = chrono::Local::now();
        let stamp = |offset_minutes: i64| {
            (now - chrono::Duration::minutes(offset_minutes))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, false)
        };
        let lines = [
            format!(
                "{{\"ts\":\"{}\",\"session\":\"a\",\"channel\":\"app\",\"event\":\"job.fail\",\"level\":\"error\",\"code\":\"SSD-MED-007\",\"owner\":\"site\",\"outcome\":\"failed\",\"host\":\"site.example\"}}",
                stamp(5)
            ),
            format!(
                "{{\"ts\":\"{}\",\"session\":\"a\",\"channel\":\"app\",\"event\":\"job.fail\",\"level\":\"error\",\"code\":\"SSD-MED-007\",\"owner\":\"site\",\"outcome\":\"failed\",\"host\":\"site.example\"}}",
                stamp(6)
            ),
            format!(
                "{{\"ts\":\"{}\",\"session\":\"a\",\"channel\":\"app\",\"event\":\"job.done\",\"level\":\"info\",\"outcome\":\"ok\",\"host\":\"cdn.example\"}}",
                stamp(7)
            ),
            // outside the window
            format!(
                "{{\"ts\":\"{}\",\"session\":\"a\",\"channel\":\"app\",\"event\":\"job.fail\",\"level\":\"error\",\"code\":\"SSD-TRF-003\",\"owner\":\"app\",\"outcome\":\"failed\"}}",
                stamp(60 * 30)
            ),
        ];
        let file = format!("events-{}.jsonl", now.format("%Y%m%d"));
        std::fs::write(logs.join(file), lines.join("\n")).unwrap();

        let summary = summary(&AppPaths::new(base.clone()).unwrap(), 24).unwrap();
        assert_eq!(summary.events, 3, "{summary:?}");
        assert_eq!(summary.failures, 2);
        assert_eq!(summary.by_outcome.get("ok"), Some(&1));
        assert_eq!(summary.by_owner.get("site"), Some(&2));
        assert_eq!(
            summary.top_codes.first().map(|entry| entry.name.as_str()),
            Some("SSD-MED-007")
        );
        assert_eq!(summary.top_codes.first().map(|entry| entry.count), Some(2));
        assert_eq!(
            summary.top_hosts.first().map(|entry| entry.name.as_str()),
            Some("site.example")
        );
        assert!(summary
            .top_codes
            .iter()
            .all(|entry| entry.name != "SSD-TRF-003"));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn the_package_keeps_the_newest_job_timelines() {
        let base = std::env::temp_dir().join(format!("ssdownload-recent-{}", uuid::Uuid::new_v4()));
        let jobs = base.join("logs").join("jobs");
        std::fs::create_dir_all(&jobs).unwrap();
        // Timeline names carry a random uuid, so the newest one deliberately sorts last by
        // name: only its modification time can select it.
        let now = std::time::SystemTime::now();
        for index in 0..60u64 {
            let name = format!("job-{index:04}.jsonl");
            let file = jobs.join(&name);
            std::fs::write(
                &file,
                format!("{{\"event\":\"job.stage\",\"index\":{index}}}\n"),
            )
            .unwrap();
            let age = if index == 0 { 0 } else { 3600 + index * 60 };
            let stamp = now - std::time::Duration::from_secs(age);
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(stamp)
                .unwrap();
        }

        let paths = AppPaths::new(base.clone()).unwrap();
        let written = package(&paths, &[], &BTreeSet::new(), 24).unwrap();
        assert!(
            written.folder.join("logs/jobs/job-0000.jsonl").is_file(),
            "the newest timeline must be in the package"
        );
        let kept = std::fs::read_dir(written.folder.join("logs/jobs"))
            .unwrap()
            .count();
        assert_eq!(kept, 50, "the package keeps the newest 50 timelines");

        // A burst of timelines inside one second: the whole-second part is identical, so the
        // sub-second modification time has to decide which 50 are kept. Name order would keep
        // the wrong one, because the newest file is named last.
        let base_second = std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(
                now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 2,
            );
        std::fs::remove_dir_all(&jobs).unwrap();
        std::fs::create_dir_all(&jobs).unwrap();
        for index in 0..51u64 {
            let file = jobs.join(format!("job-9{index:03}.jsonl"));
            std::fs::write(&file, b"{\"event\":\"job.stage\"}\n").unwrap();
            let stamp = base_second + std::time::Duration::from_millis(500 - index * 10);
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(stamp)
                .unwrap();
        }
        let second = package(&paths, &[], &BTreeSet::new(), 24).unwrap();
        assert!(
            second.folder.join("logs/jobs/job-9000.jsonl").is_file(),
            "sub-second recency picks the newest timeline of a one-second burst"
        );
        assert!(
            !second.folder.join("logs/jobs/job-9050.jsonl").is_file(),
            "the oldest timeline of the burst is the one left out"
        );

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn the_summary_reports_first_and_last_instant_across_offsets() {
        let base = std::env::temp_dir().join(format!("ssdownload-offset-{}", uuid::Uuid::new_v4()));
        let logs = base.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        // Both instants are recent, so the ordinary 24 h window covers them. They are shown in
        // different UTC offsets, which gives them the opposite text order: the earlier instant
        // renders as a later wall clock.
        let now = chrono::Utc::now();
        let east = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
        let earlier = (now - chrono::Duration::hours(2)).with_timezone(&east);
        let later = (now - chrono::Duration::hours(1)).with_timezone(&chrono::Utc);
        let expected_first = earlier.to_rfc3339();
        let expected_last = later.to_rfc3339();
        assert!(
            expected_first.as_str() > expected_last.as_str(),
            "the fixture must invert the text order: {expected_first} > {expected_last}"
        );
        let lines = [
            format!(
                "{{\"ts\":\"{expected_first}\",\"event\":\"job.fail\",\"outcome\":\"failed\"}}"
            ),
            format!("{{\"ts\":\"{expected_last}\",\"event\":\"job.done\",\"outcome\":\"ok\"}}"),
        ];
        let file = format!("events-{}.jsonl", now.format("%Y%m%d"));
        std::fs::write(logs.join(file), lines.join("\n")).unwrap();

        let summary = summary(&AppPaths::new(base.clone()).unwrap(), 24).unwrap();
        assert_eq!(summary.events, 2, "{summary:?}");
        assert_eq!(
            summary.first_ts.as_deref(),
            Some(expected_first.as_str()),
            "the earliest instant belongs to first_ts"
        );
        assert_eq!(
            summary.last_ts.as_deref(),
            Some(expected_last.as_str()),
            "the latest instant belongs to last_ts"
        );

        std::fs::remove_dir_all(&base).ok();
    }

    /// A report that has to read the page itself must not carry script bodies or
    /// style sheets, and must not be able to select another protocol.
    #[test]
    fn desktop_page_markup_is_read_bounded_and_without_active_content() {
        use std::io::{Read as _, Write as _};
        use std::time::Duration;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut served = 0;
            while served < 3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut buffer = [0u8; 2048];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                if !request.starts_with("GET ") {
                    // A reserved connection that has not asked for anything yet.
                    continue;
                }
                served += 1;
                let (status, body) = if request.starts_with("GET /page") {
                    (
                        "200 OK",
                        "<html><head><style>body{color:red}</style></head><body>oynatıcı\
                         <script src=\"tracker.js\"></script><!-- gizli -->son</body></html>"
                            .to_owned(),
                    )
                } else if request.starts_with("GET /large") {
                    let rest = "x".repeat(2 * PAGE_FETCH_LIMIT);
                    ("200 OK", format!("<html>baş{rest}"))
                } else {
                    ("404 Not Found", "yok".to_owned())
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.flush();
            }
        });

        let governor = crate::network::NetworkGovernor::new(4);
        let base = format!("http://{address}");
        let page = fetch_page_markup(&governor, &format!("{base}/page")).expect("sayfa okunmalı");
        assert_eq!(page.status, 200);
        let markup = page.html;
        assert!(
            markup.contains("oynatıcı") && markup.contains("son"),
            "{markup}"
        );
        assert!(!markup.contains("tracker"), "{markup}");
        assert!(!markup.contains("color:red"), "{markup}");
        assert!(!markup.contains("gizli"), "{markup}");

        // A failing page's own body is the evidence a report wants, so it is
        // carried with the status instead of being dropped; an address that is
        // not a page at all leaves the report without markup.
        let missing = fetch_page_markup(&governor, &format!("{base}/missing")).expect("gövde");
        assert_eq!(missing.status, 404);
        assert_eq!(missing.html, "yok");
        // The head of a page that is larger than what is read.
        let large = fetch_page_markup(&governor, &format!("{base}/large")).expect("sayfanın başı");
        assert_eq!(large.status, 200);
        assert!(large.html.starts_with("<html>başx"));
        assert!(fetch_page_markup(&governor, "file:///C:/gizli.html").is_none());
        assert!(fetch_page_markup(&governor, "ftp://127.0.0.1/gizli.html").is_none());
        server.join().unwrap();
    }

    #[test]
    fn desktop_page_markup_is_truncated_on_a_character_boundary() {
        let long = format!("{}son", "ı".repeat(PAGE_MARKUP_LIMIT));
        let bounded = bounded_markup(&long);
        assert!(bounded.len() < long.len());
        assert!(bounded.starts_with('ı'));
        assert!(bounded.ends_with("kısaltıldı -->"));
        assert!(bounded.is_char_boundary(bounded.len()));
        // Markup that fits is carried verbatim.
        assert_eq!(bounded_markup("<p>kısa</p>"), "<p>kısa</p>");
    }

    #[test]
    fn the_package_holds_the_newest_logs_of_both_kinds() {
        let base = std::env::temp_dir().join(format!("ssdownload-kinds-{}", uuid::Uuid::new_v4()));
        let logs = base.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        // Five days, and the last one was rotated: its archive with the lowest number is the
        // newest.
        let days = (22..=26).map(|day| format!("202612{day}"));
        let archives = (1..=4).map(|index| format!("20261226.{index}"));
        for part in days.chain(archives) {
            std::fs::write(logs.join(format!("events-{part}.jsonl")), "{}\n").unwrap();
            std::fs::write(logs.join(format!("ssdownload-{part}.log")), "line\n").unwrap();
        }

        let paths = AppPaths::new(base.clone()).unwrap();
        let written = package(&paths, &[], &BTreeSet::new(), 24).unwrap();
        let holds = |name: &str| written.folder.join("logs").join(name).is_file();
        for name in [
            "events-20261226.jsonl",
            "events-20261226.1.jsonl",
            "ssdownload-20261226.log",
            "ssdownload-20261226.1.log",
        ] {
            assert!(holds(name), "{name} is missing");
        }
        for name in ["events-20261222.jsonl", "ssdownload-20261222.log"] {
            assert!(!holds(name), "{name} is older than what fits");
        }
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn a_package_writes_the_users_folder_without_the_name_of_the_account() {
        let user = std::env::var("USERPROFILE").unwrap();
        let base = std::env::temp_dir().join(format!("ssdownload-user-{}", uuid::Uuid::new_v4()));
        let logs = base.join("logs");
        std::fs::create_dir_all(logs.join("jobs")).unwrap();
        let path = format!(r"{}\Downloads\film.mp4", user.to_ascii_uppercase());
        // yt-dlp names a file it cannot write to as Python shows the path.
        let shown_by_python = format!("'{}'", path.replace('\\', r"\\"));
        let event = serde_json::json!({"event": "shell.open", "detail": format!("path={path}")});
        let failure = serde_json::json!({"event": "job.fail", "detail": shown_by_python});
        let short = short_form(&user).unwrap_or_else(|| user.clone());
        let temporary = serde_json::json!({"event": "job.fail", "detail": format!(r"{short}\x")});
        let events = format!("{event}\n{failure}\n{temporary}\n");
        for (name, text) in [
            ("events-20261226.jsonl", events.clone()),
            (
                "ssdownload-20261226.log",
                format!("line | shell.open | path={path}\nline | job.fail | {shown_by_python}\n"),
            ),
            ("jobs/job-a.jsonl", events),
        ] {
            std::fs::write(logs.join(name), text).unwrap();
        }
        let paths = AppPaths::new(base.clone()).unwrap();
        let context = ReportContext {
            message: format!(
                "file:///{}/film.mp4 {path} {shown_by_python}",
                user.replace('\\', "/")
            ),
            ..Default::default()
        };
        let written = report(&paths, &[], &BTreeSet::new(), 24, &context).unwrap();
        let archive = std::fs::File::open(&written.zip).unwrap();
        let mut archive = zip::ZipArchive::new(archive).unwrap();
        let bare = |text: &str| text.replace(['\\', '/'], "").to_lowercase();
        for index in 0..archive.len() {
            let mut file = archive.by_index(index).unwrap();
            let mut text = String::new();
            std::io::Read::read_to_string(&mut file, &mut text).unwrap();
            for folder in [&user, &short] {
                assert!(!bare(&text).contains(&bare(folder)), "{text}");
            }
        }
        for (name, shown) in [
            (
                "logs/events-20261226.jsonl",
                r"%USERPROFILE%\\Downloads\\film.mp4",
            ),
            (
                "logs/ssdownload-20261226.log",
                r"%USERPROFILE%\Downloads\film.mp4",
            ),
            (
                "logs/jobs/job-a.jsonl",
                r"%USERPROFILE%\\Downloads\\film.mp4",
            ),
            ("hata.json", "file:///%USERPROFILE%/film.mp4 %USERPROFILE%"),
        ] {
            let text = std::fs::read_to_string(written.folder.join(name)).unwrap();
            assert!(text.contains(shown), "{name}: {text}");
        }
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn the_users_folder_is_found_in_every_spelling() {
        let hidden = |text: &str| without_user_folder(text, &[r"C:\Users\Işık"]);
        assert_eq!(hidden(r"path=c:\users\IŞIK\x"), r"path=%USERPROFILE%\x");
        for backslashes in 1..=9 {
            let slash = "\\".repeat(backslashes);
            assert_eq!(
                hidden(&format!(
                    "İ '{0}'",
                    ["C:", "Users", "Işık", "x"].join(&slash)
                )),
                format!("İ '%USERPROFILE%{slash}x'")
            );
        }
        for folder in [
            "C:/Users/Işık",
            "c:/users/işik",
            "C:/Users/I%C5%9F%C4%B1k",
            "c%3a%5cusers%5ci%c5%9e%49k",
            "C%253A%255CUsers%255CI%25C5%259F%25C4%25B1k",
            r"C:\\Users\\I\u015f\u0131k",
            r"C:\\\\Users\\\\I\\U0000015F\\u0131k",
            r"C:\/Users\/Işık",
        ] {
            assert_eq!(hidden(&format!("a {folder}/b")), "a %USERPROFILE%/b");
        }
        // Git Bash and WSL write the drive as a folder.
        for (path, shown) in [
            ("/c/Users/Işık/b", "/%USERPROFILE%/b"),
            ("/mnt/c/users/işik/b", "/mnt/%USERPROFILE%/b"),
            (r"\/c\/Users\/I\u015f\u0131k\/b", r"\/%USERPROFILE%\/b"),
        ] {
            assert_eq!(hidden(path), shown);
        }
        for other in [
            r"C:\Users\Isik",
            r"C:\Users",
            "C:UsersIşık",
            "%",
            "%C5",
            r"C:\Users\I\u01",
            "/cUsers/Işık",
            "/music/Users/Işık",
        ] {
            assert_eq!(hidden(other), other);
        }
        assert_eq!(
            without_user_folder(
                r"C:\\Users\\Ay\ud83d\uDE00\\x C:\\Users\\Ay\ud83d",
                &[r"C:\Users\Ay😀"]
            ),
            r"%USERPROFILE%\\x C:\\Users\\Ay\ud83d"
        );
        assert_eq!(
            without_user_folder(
                r"\\home.example\Işık\x file://home.example/I%C5%9F%C4%B1k/x",
                &[r"\\home.example\Işık"]
            ),
            r"\\%USERPROFILE%\x file://%USERPROFILE%/x"
        );

        // The small and the capital letter take a different number of bytes.
        let hidden = |text: &str| without_user_folder(text, &[r"C:\Users\İsmail"]);
        for name in ["İsmail", "ismail", "i\u{307}smail", "İSMAİL", "%C4%B0smail"] {
            assert_eq!(
                hidden(&format!(r"İİ C:\Users\{name}\İ")),
                r"İİ %USERPROFILE%\İ"
            );
        }
        assert_eq!(
            without_user_folder(
                r"\\Users\\\xfcnal\\x D:\\Users\\\xfcnal\\x",
                &[r"D:\Users\Ünal"]
            ),
            r"\\Users\\\xfcnal\\x %USERPROFILE%\\x"
        );
    }

    /// A page's markup in the package can hold any run of letters. Where every letter of a run has
    /// the rest of it read again, one of these takes minutes instead of a second.
    #[test]
    fn a_long_run_of_one_spelling_is_read_once() {
        for unit in [
            "\\",
            "/",
            "\u{307}",
            "%5c",
            "%25",
            r"\x5c",
            r"\u005c",
            r"\ud83d",
            "/c",
            "\\\u{307}",
        ] {
            let (sender, done) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let folders = [r"C:\Users\İsmail", r"\\home.example\İsmail"];
                let hidden = |text: &str| without_user_folder(text, &folders);
                let run = unit.repeat(128 * 1024 / unit.len());
                let unchanged = ["", "C", "C:", "/c"].iter().all(|start| {
                    let text = format!("{start}{run}");
                    hidden(&text) == text
                });
                let found = hidden(&format!(r"{run} C:\Users\İsmail\x"));
                let _ = sender.send(unchanged && found == format!(r"{run} %USERPROFILE%\x"));
            });
            let right = done.recv_timeout(std::time::Duration::from_secs(60));
            assert_eq!(right, Ok(true), "{unit}");
        }
    }

    #[test]
    fn a_message_that_is_cut_inside_the_users_folder_keeps_nothing_of_the_name() {
        let base = std::env::temp_dir().join(format!("ssdownload-cut-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::new(base.clone()).unwrap();
        let user = std::env::var("USERPROFILE").unwrap();
        // The message ends one letter before the end of the name.
        let mut name = user.clone();
        name.pop();
        let context = ReportContext {
            message: format!(
                "{} {user}\\film.mp4",
                "+".repeat(4095 - name.chars().count())
            ),
            ..Default::default()
        };
        let written = report(&paths, &[], &BTreeSet::new(), 24, &context).unwrap();
        let text = std::fs::read_to_string(written.folder.join("hata.json")).unwrap();
        assert!(text.contains("%USER"), "{text}");
        assert!(!text.contains(&name.replace('\\', r"\\")), "{text}");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn the_short_form_of_the_users_folder_is_hidden_as_the_full_one() {
        let folders = [r"C:\Users\İsmail Can", r"C:\Users\ISMAIL~1"];
        let hidden = |text: &str| without_user_folder(text, &folders);
        for folder in [
            r"C:\Users\İsmail Can",
            r"C:\Users\ISMAIL~1",
            r"c:\\\\users\\\\ismail~1",
            "C:/Users/ISMAIL~1",
            "c%3A%5Cusers%5CISMAIL%7E1",
        ] {
            assert_eq!(
                hidden(&format!(r"a {folder}\AppData\x")),
                r"a %USERPROFILE%\AppData\x"
            );
        }
        for other in [
            r"ISMAIL~1\x",
            r"D:\Users\ISMAIL~1\x",
            r"C:\Users\OTHER~1\x",
            r"C:\PROGRA~1\x",
        ] {
            assert_eq!(hidden(other), other);
        }
    }

    /// A disk without short names has none for any folder.
    #[test]
    fn the_short_form_names_the_same_folder_or_there_is_none() {
        let base = std::env::temp_dir().join(format!("ssdownload short {}", uuid::Uuid::new_v4()));
        let folder = base.to_str().unwrap();
        assert_eq!(short_form(folder), None, "the folder does not exist");
        std::fs::create_dir_all(&base).unwrap();
        if let Some(short) = short_form(folder) {
            assert_ne!(short, folder);
            assert_eq!(
                std::fs::canonicalize(short).unwrap(),
                base.canonicalize().unwrap()
            );
        }
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn a_failure_report_names_no_login_and_no_token_of_an_address() {
        let base = std::env::temp_dir().join(format!("ssdownload-login-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::new(base.clone()).unwrap();
        let context = ReportContext {
            message: "ERROR: url=https://u:pw@cdn.example/a?sig=SECRET refused".into(),
            ..Default::default()
        };
        let written = report(&paths, &[], &BTreeSet::new(), 24, &context).unwrap();
        let text = std::fs::read_to_string(written.folder.join("hata.json")).unwrap();
        assert!(text.contains("cdn.example/a"), "{text}");
        assert!(!text.contains("pw@") && !text.contains("SECRET"), "{text}");
        std::fs::remove_dir_all(&base).ok();
    }

    /// The detail of an event can hold a text of a page, such as the language of a subtitle.
    #[test]
    fn only_the_job_field_of_a_text_line_names_a_job() {
        let sites = BTreeSet::from(["files.example".to_owned()]);
        let line = |fields: &str| {
            line_may_leave(
                &format!("2026-12-26 10:00:00 INFO  app | ext.submit | ok | {fields}"),
                &sites,
            )
        };
        assert!(line("site=files.example | mp4"));
        assert!(line("site=cdn.example | job=1 | mp4"));
        assert!(line("job=1 | mp4"));
        assert!(!line("site=visited.example | mp4"));
        assert!(!line("site=visited.example | mp4 subtitle=en | job=1"));
    }

    #[test]
    fn the_summary_reads_only_the_days_its_window_covers() {
        let base = std::env::temp_dir().join(format!("ssdownload-days-{}", uuid::Uuid::new_v4()));
        let logs = base.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let now = chrono::Local::now();
        for age in [0, 10] {
            let written_at = now - chrono::Duration::days(age);
            std::fs::write(
                logs.join(format!("events-{}.jsonl", written_at.format("%Y%m%d"))),
                format!(
                    "{{\"ts\":\"{}\",\"event\":\"job.done\"}}\n",
                    written_at.to_rfc3339()
                ),
            )
            .unwrap();
        }
        let paths = AppPaths::new(base.clone()).unwrap();
        let day = summary(&paths, 24).unwrap();
        assert_eq!((day.files, day.events), (1, 1));
        let month = summary(&paths, 24 * 30).unwrap();
        assert_eq!((month.files, month.events), (2, 2));
        std::fs::remove_dir_all(&base).ok();
    }
}
