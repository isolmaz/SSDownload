//! Session material for the tools: sealed inputs, scoped cookies, cookie jars and config quoting.

use super::*;

pub(super) struct SensitiveInputs {
    pub(super) config: Vec<u8>,
    pub(super) redactions: Vec<String>,
    pub(super) cookie_jar: Option<PathBuf>,
}
impl Drop for SensitiveInputs {
    fn drop(&mut self) {
        self.config.fill(0);
        if let Some(path) = &self.cookie_jar {
            let _ = fs::remove_file(path);
        }
    }
}
impl SensitiveInputs {
    /// Keeps the cookies in the jar out of logs and errors. A run writes those the site set back
    /// into it, so this comes after each run and before its output is used.
    pub(super) fn redact_jar(&mut self) {
        let Some(Ok(jar)) = self.cookie_jar.as_ref().map(fs::read_to_string) else {
            return;
        };
        for value in jar.lines().filter_map(|line| line.split('\t').nth(6)) {
            if value.len() >= 4 && !self.redactions.iter().any(|known| known == value) {
                self.redactions.push(value.to_owned());
            }
        }
    }

    /// Makes the inputs fit a run with `--impersonate`. Without the observed `User-Agent` the
    /// tool sends the one that belongs to the connection of the client it impersonates. The
    /// cookie jar stays the same file, with what the site set in it.
    pub(super) fn impersonate(&mut self) {
        let mut config = Vec::with_capacity(self.config.len());
        let mut lines = self.config.split_inclusive(|byte| *byte == b'\n');
        while let Some(line) = lines.next() {
            if line != b"--add-headers\n" {
                config.extend_from_slice(line);
                continue;
            }
            let header = lines.next().unwrap_or_default();
            let name = header.split(|byte| *byte == b':').next();
            if !name.is_some_and(|name| name.eq_ignore_ascii_case(b"\"user-agent")) {
                config.extend_from_slice(line);
                config.extend_from_slice(header);
            }
        }
        self.config.fill(0);
        self.config = config;
    }

    pub(super) fn create(
        url: &str,
        headers: &std::collections::BTreeMap<String, String>,
        referer: Option<&str>,
        page_url: Option<&str>,
        cookies: &[ScopedCookie],
    ) -> Result<Self> {
        Self::create_for_download(url, headers, referer, page_url, cookies, true)
    }

    pub(super) fn create_for_download(
        url: &str,
        headers: &std::collections::BTreeMap<String, String>,
        referer: Option<&str>,
        page_url: Option<&str>,
        cookies: &[ScopedCookie],
        include_url: bool,
    ) -> Result<Self> {
        crate::validation::validate_headers(headers)?;
        reject_unsafe_media_headers(headers)?;
        validate_web_url(url)?;
        if let Some(referer) = referer {
            validate_web_url(referer)?;
        }
        // The page the cookies were collected on is source context only: it authorizes
        // partitioned cookies and never reaches the child as a Referer.
        validate_scoped_cookies(cookies, page_url)?;

        let mut inputs = Self {
            config: Vec::new(),
            redactions: vec![url.to_string()],
            cookie_jar: None,
        };
        for (name, value) in headers {
            writeln!(inputs.config, "--add-headers")?;
            writeln!(
                inputs.config,
                "{}",
                config_quote(&format!("{name}: {value}"))
            )?;
            inputs.redactions.push(format!("{name}: {value}"));
            if value.len() >= 4 {
                inputs.redactions.push(value.clone());
            }
        }
        if !cookies.is_empty() {
            let jar = write_cookie_jar(cookies)?;
            writeln!(inputs.config, "--cookies")?;
            writeln!(inputs.config, "{}", config_quote(&jar.to_string_lossy()))?;
            inputs.cookie_jar = Some(jar);
            inputs.redactions.extend(
                cookies
                    .iter()
                    .filter(|cookie| cookie.value.len() >= 4)
                    .map(|cookie| cookie.value.clone()),
            );
        }
        if let Some(referer) = referer {
            writeln!(inputs.config, "--referer")?;
            // Preserve the observed request; path-sensitive hotlink checks need the full Referer.
            writeln!(inputs.config, "{}", config_quote(referer))?;
            inputs.redactions.push(referer.to_string());
        }
        if include_url {
            writeln!(inputs.config, "{}", config_quote(url))?;
        }
        Ok(inputs)
    }
}

/// The page a request's cookies were observed on. Source context, never an HTTP Referer: it
/// only authorizes the partitioned cookies that were collected with it.
pub(super) fn page_context(value: &str) -> Result<Url> {
    if value.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
        bail!(crate::i18n::ui(
            "Kaynak sayfa bağlamı geçersiz satır karakteri içeriyor",
            "The source page context contains an invalid line character"
        ));
    }
    let parsed = Url::parse(value).context(crate::i18n::ui(
        "Kaynak sayfa bağlamı tam bir kaynak adresi değil",
        "The source page context is not a complete URL",
    ))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        bail!(crate::i18n::ui(
            "Kaynak sayfa bağlamı geçerli bir web adresi değil",
            "The source page context is not a valid web address"
        ));
    }
    Ok(parsed)
}

pub(super) fn validate_scoped_cookies(
    cookies: &[ScopedCookie],
    page_url: Option<&str>,
) -> Result<()> {
    if cookies.len() > 500 {
        bail!(crate::i18n::ui(
            "Seçili kaynak zincirinin çerez sınırı aşıldı",
            "The cookie limit for the selected source chain was exceeded"
        ));
    }
    // An empty page is the same as no page: only a partitioned cookie needs it, and a
    // supplied page is validated before it authorizes one. The network Referer is a
    // different observation and never stands in.
    let page_url = page_url.filter(|value| !value.is_empty());
    let page = page_url
        .filter(|_| cookies.iter().any(|cookie| cookie.partition_key.is_some()))
        .map(page_context)
        .transpose()?;
    let mut store: Option<Option<&str>> = None;
    let mut partition: Option<(&str, bool)> = None;
    let mut netscape_identities = std::collections::BTreeMap::new();
    // A cookie without a name is sent nowhere and says nothing of the others.
    for cookie in cookies.iter().filter(|cookie| !cookie.name.is_empty()) {
        if cookie
            .name
            .bytes()
            .any(|byte| byte <= b' ' || matches!(byte, b';' | b',' | b'=' | 0x7f))
            || cookie
                .value
                .bytes()
                .any(|byte| matches!(byte, 0 | b'\r' | b'\n' | b'\t' | b';'))
            || cookie
                .domain
                .bytes()
                .any(|byte| matches!(byte, 0 | b'\r' | b'\n' | b'\t'))
            || cookie
                .path
                .bytes()
                .any(|byte| matches!(byte, 0 | b'\r' | b'\n' | b'\t'))
        {
            bail!(crate::i18n::ui(
                "Oturum çerezi güvenli Netscape dosyasına dönüştürülemedi",
                "The session cookie could not be converted to a safe Netscape file"
            ));
        }
        let domain = cookie.domain.trim_start_matches('.').to_ascii_lowercase();
        let parsed_domain = Url::parse(&format!("https://{domain}/")).context(crate::i18n::ui(
            "Oturum çerezi sunucu kapsamı geçersiz",
            "The session cookie's host scope is invalid",
        ))?;
        if domain.is_empty()
            || parsed_domain.host_str() != Some(domain.as_str())
            || parsed_domain.port().is_some()
        {
            bail!(crate::i18n::ui(
                "Oturum çerezi sunucu kapsamı geçersiz",
                "The session cookie's host scope is invalid"
            ));
        }
        if !cookie.path.starts_with('/') {
            bail!(crate::i18n::ui(
                "Oturum çerezi yol kapsamı geçersiz",
                "The session cookie's path scope is invalid"
            ));
        }

        let store_id = cookie.store_id.as_deref();
        if store_id.is_some_and(str::is_empty) {
            bail!(crate::i18n::ui(
                "Oturum çerezi depo kapsamı geçersiz",
                "The session cookie's store scope is invalid"
            ));
        }
        match store {
            None => store = Some(store_id),
            Some(previous) if previous != store_id => {
                bail!(crate::i18n::ui("Farklı tarayıcı çerez depoları tek medya isteğinde birleştirilemez", "Cookies from different browser cookie stores cannot be combined in one media request"))
            }
            Some(_) => {}
        }

        let partition_key = cookie.partition_key.as_deref();
        if let Some(key) = partition_key {
            let own = (key, cookie.partition_cross_site);
            if partition.is_some_and(|previous| previous != own) {
                bail!(crate::i18n::ui(
                    "Bir medya isteğinde farklı partition çerezleri birleştirilemez",
                    "Cookies from different partitions cannot be combined in one media request"
                ));
            }
            let top = Url::parse(key).context(crate::i18n::ui(
                "Çerez partition anahtarı tam bir kaynak adresi değil",
                "The cookie partition key is not a complete URL",
            ))?;
            if !matches!(top.scheme(), "http" | "https")
                || top.host_str().is_none()
                || top.username() != ""
                || top.password().is_some()
                || top.path() != "/"
                || top.query().is_some()
                || top.fragment().is_some()
            {
                bail!(crate::i18n::ui(
                    "Çerez partition anahtarı tam bir kaynak adresi değil",
                    "The cookie partition key is not a complete URL"
                ));
            }
            let page = page.as_ref().context(crate::i18n::ui(
                "Partition çerezi için kaynak sayfa bağlamı eksik",
                "The source page context is missing for the partitioned cookie",
            ))?;
            let top_host = top.host_str().unwrap_or_default();
            let page_host = page.host_str().unwrap_or_default();
            // A frame with a cross-site ancestor can be a page of any site.
            if !cookie.partition_cross_site
                && (top.scheme() != page.scheme()
                    || !(page_host.eq_ignore_ascii_case(top_host)
                        || page_host
                            .to_ascii_lowercase()
                            .ends_with(&format!(".{}", top_host.to_ascii_lowercase()))))
            {
                bail!(crate::i18n::ui(
                    "Çerez partition anahtarı kaynak sayfa bağlamıyla eşleşmiyor",
                    "The cookie partition key does not match the source page context"
                ));
            }
            partition = Some(own);
        }

        let identity = (domain, cookie.path.as_str(), cookie.name.as_str());
        if netscape_identities
            .insert(identity, partition_key)
            .is_some_and(|previous| previous != partition_key)
        {
            bail!(crate::i18n::ui("Aynı çerez için partition ve partitionsız değerler güvenle birleştirilemiyor", "Partitioned and unpartitioned values for the same cookie cannot be combined safely"));
        }
    }
    Ok(())
}

/// Whether `cookie` is sent to `target`. One without a name never is: neither the media tool nor
/// its cookie file can carry it.
pub(crate) fn scoped_cookie_applies(cookie: &ScopedCookie, target: &Url) -> bool {
    if cookie.name.is_empty() {
        return false;
    }
    if cookie.secure && target.scheme() != "https" {
        return false;
    }
    if cookie.expires.is_some_and(|expires| {
        !expires.is_finite() || expires <= chrono::Utc::now().timestamp() as f64
    }) {
        return false;
    }
    let Some(host) = target.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    let domain = cookie.domain.trim_start_matches('.').to_ascii_lowercase();
    if if cookie.host_only {
        host != domain
    } else {
        host != domain && !host.ends_with(&format!(".{domain}"))
    } {
        return false;
    }
    let request_path = target.path();
    let cookie_path = cookie.path.as_str();
    request_path == cookie_path
        || (request_path.starts_with(cookie_path)
            && (cookie_path.ends_with('/')
                || request_path.as_bytes().get(cookie_path.len()) == Some(&b'/')))
}

/// Removes cookie jars left behind by a hard kill. Called once at engine start,
/// before any job can create a live jar; per-job creation never sweeps, so
/// concurrent media jobs keep their own jars.
pub(crate) fn sweep_stale_cookie_jars() {
    // The tests of a process share one jar folder, and each engine they open would sweep the jars
    // and leases of the tests that run beside it.
    if cfg!(test) {
        return;
    }
    if let Ok(dir) = crate::paths::cookie_jar_dir() {
        sweep_stale_session_files(&dir);
    }
}

/// Cookie jars, the per-download extractor-document leases (`workspace.rs`) and the plugin leases
/// of a yt-dlp run (`plugin.rs`) are session material that is deleted when its download or run
/// ends; only a hard kill leaves them behind.
pub(super) fn sweep_stale_session_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("ssdownload-cookie-") && name.ends_with(".txt") {
            let _ = fs::remove_file(entry.path());
        } else if [INFO_LEASE_PREFIX, PINNED_LEASE_PREFIX, PLUGIN_LEASE_PREFIX]
            .iter()
            .any(|prefix| name.starts_with(prefix))
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

pub(super) fn write_cookie_jar<'a>(
    cookies: impl IntoIterator<Item = &'a ScopedCookie>,
) -> Result<PathBuf> {
    let path = crate::paths::cookie_jar_dir()?
        .join(format!("ssdownload-cookie-{}.txt", uuid::Uuid::new_v4()));
    let mut guard = TemporaryCookieJar(path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&guard.0)?;
    writeln!(file, "# Netscape HTTP Cookie File")?;
    for cookie in cookies {
        if cookie.name.is_empty() {
            crate::logging::record(
                crate::logging::Event::warn("media.nameless_cookie").host(cookie.domain.clone()),
            );
            continue;
        }
        let domain = cookie.domain.trim_start_matches('.').to_ascii_lowercase();
        let domain = if cookie.host_only {
            domain
        } else {
            format!(".{domain}")
        };
        let domain = if cookie.http_only {
            format!("#HttpOnly_{domain}")
        } else {
            domain
        };
        let expires = cookie
            .expires
            .filter(|value| value.is_finite() && *value > 0.0)
            .map(|value| value.floor() as i64)
            .unwrap_or(0);
        writeln!(
            file,
            "{domain}\t{}\t{}\t{}\t{expires}\t{}\t{}",
            if cookie.host_only { "FALSE" } else { "TRUE" },
            cookie.path,
            if cookie.secure { "TRUE" } else { "FALSE" },
            cookie.name,
            cookie.value
        )?;
    }
    file.flush()?;
    Ok(std::mem::take(&mut guard.0))
}

pub(super) struct TemporaryCookieJar(pub(super) PathBuf);

impl Drop for TemporaryCookieJar {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) fn write_input(
    child: &mut Child,
    input: &[u8],
) -> Result<thread::JoinHandle<std::io::Result<()>>> {
    let mut stdin = child.stdin.take().context(crate::i18n::ui(
        "Medya standart girdisi açılamadı",
        "Could not open the media standard input",
    ))?;
    let input = input.to_vec();
    Ok(thread::Builder::new()
        .name("media-input".into())
        .spawn(move || stdin.write_all(&input))?)
}

pub(super) fn validate_web_url(value: &str) -> Result<()> {
    if value.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
        bail!(crate::i18n::ui(
            "URL geçersiz satır karakteri içeriyor",
            "The URL contains an invalid line character"
        ));
    }
    let parsed = Url::parse(value).context(crate::i18n::ui(
        "Geçerli bir medya URL'si girin",
        "Enter a valid media URL",
    ))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        bail!(crate::i18n::ui(
            "Yalnızca HTTP/HTTPS medya adresleri destekleniyor",
            "Only HTTP/HTTPS media addresses are supported"
        ));
    }
    Ok(())
}
/// How the tool's `random_user_agent` starts: the browser it names where neither the app nor the
/// site's extractor gives one. The version behind it is picked anew in every run.
const TOOL_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                               (KHTML, like Gecko) Chrome/";

/// Leaves the browser an analysis was made with out of the document a run loads, because the tool
/// sends a loaded `User-Agent` in place of the one of the client it impersonates. One that an
/// extractor chose for its site stays.
pub(super) fn forget_analysis_browser(
    info_path: &Path,
    observed: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    fn forget(document: &mut Value, browser: &dyn Fn(&str) -> bool) {
        match document {
            Value::Object(fields) => {
                if let Some(Value::Object(headers)) = fields.get_mut("http_headers") {
                    headers.retain(|name, value| {
                        !name.eq_ignore_ascii_case("user-agent")
                            || !value.as_str().is_some_and(browser)
                    });
                }
                for field in fields.values_mut() {
                    forget(field, browser);
                }
            }
            Value::Array(items) => {
                for item in items {
                    forget(item, browser);
                }
            }
            _ => {}
        }
    }
    let mut document = serde_json::from_slice(&fs::read(info_path)?)?;
    forget(&mut document, &|agent| {
        agent.starts_with(TOOL_USER_AGENT)
            || observed
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("user-agent") && value == agent)
    });
    fs::write(info_path, serde_json::to_vec(&document)?)?;
    Ok(())
}

pub(super) fn config_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}
