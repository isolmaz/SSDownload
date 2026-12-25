//! Outbound proxy selection shared by every transfer.
//!
//! `Settings.proxy` picks `system` (the Windows static proxy of the current user),
//! `none` or `manual` (`http://` / `socks5://` with optional credentials). The resolved
//! choice is process-wide: libcurl handles apply it when they are created, and the media
//! tools' loopback proxy opens its outbound tunnels through it. `system` is read from
//! Windows for every connection, so a proxy that changes with the network applies at once.
//! PAC scripts are not evaluated; a `system` profile that only has an automatic-configuration
//! script connects directly.

use crate::model::ProxySettings;
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::{
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs},
    sync::{
        mpsc::{self, RecvTimeoutError},
        Arc, RwLock,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Upstream {
    Direct,
    Http {
        host: String,
        port: u16,
        credentials: Option<(String, String)>,
    },
    Socks5 {
        host: String,
        port: u16,
        credentials: Option<(String, String)>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProxyConfig {
    upstream: Upstream,
    /// Host patterns reached directly (`<local>`, `*.corp.example`, `10.*`).
    bypass: Vec<String>,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            upstream: Upstream::Direct,
            bypass: Vec::new(),
        }
    }
}

enum Selection {
    System,
    Fixed(Arc<ProxyConfig>),
}

static CURRENT: RwLock<Option<Selection>> = RwLock::new(None);

/// Resolves and installs the proxy selected by `settings`. An unusable selection (an
/// unreadable password, a malformed system entry) falls back to a direct connection and
/// is reported through the returned error so the caller can surface it.
pub(crate) fn configure(settings: &ProxySettings) -> Result<()> {
    let (config, result) = match resolve(settings) {
        Ok(config) => (config, Ok(())),
        Err(error) => (ProxyConfig::default(), Err(error)),
    };
    let selection = match settings.mode.as_str() {
        "none" | "manual" => Selection::Fixed(Arc::new(config)),
        _ => Selection::System,
    };
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(selection);
    result
}

pub(crate) fn current() -> Arc<ProxyConfig> {
    match &*CURRENT.read().unwrap_or_else(|e| e.into_inner()) {
        Some(Selection::System) => Arc::new(system_proxy().unwrap_or_default()),
        Some(Selection::Fixed(config)) => Arc::clone(config),
        None => Arc::default(),
    }
}

fn resolve(settings: &ProxySettings) -> Result<ProxyConfig> {
    match settings.mode.as_str() {
        "none" => Ok(ProxyConfig::default()),
        "manual" => {
            let credentials = credentials(&settings.username, &settings.password)?;
            let url = url::Url::parse(settings.url.trim()).context(crate::i18n::ui(
                "Proxy adresi geçersiz",
                "The proxy address is not valid",
            ))?;
            let host = url
                .host_str()
                .context(crate::i18n::ui(
                    "Proxy sunucusu eksik",
                    "The proxy address has no host name",
                ))?
                .trim_matches(['[', ']'])
                .to_owned();
            let port = url.port_or_known_default().context(crate::i18n::ui(
                "Proxy portu eksik",
                "The proxy address has no port",
            ))?;
            let upstream = match url.scheme() {
                "http" => Upstream::Http {
                    host,
                    port,
                    credentials,
                },
                "socks5" | "socks5h" => Upstream::Socks5 {
                    host,
                    port,
                    credentials,
                },
                _ => bail!(
                    "{}",
                    crate::i18n::ui("Desteklenmeyen proxy türü", "Unsupported proxy type")
                ),
            };
            Ok(ProxyConfig {
                upstream,
                bypass: vec!["<local>".into()],
            })
        }
        _ => system_proxy(),
    }
}

fn credentials(username: &str, sealed: &str) -> Result<Option<(String, String)>> {
    if username.is_empty() {
        return Ok(None);
    }
    let password = if sealed.is_empty() {
        String::new()
    } else {
        crate::secure::unseal(sealed).context(crate::i18n::ui(
            "Proxy parolası açılamadı",
            "The proxy password could not be decrypted",
        ))?
    };
    Ok(Some((username.to_owned(), password)))
}

/// The current user's WinINET static proxy. An entry without an HTTP proxy, a SOCKS-only one
/// for example, is an error.
fn system_proxy() -> Result<ProxyConfig> {
    let Some((server, bypass)) = system_entry() else {
        return Ok(ProxyConfig::default());
    };
    let (host, port) = parse_system_server(&server).context(crate::i18n::ui(
        "Windows proxy ayarında kullanılabilir bir HTTP proxy yok",
        "The Windows proxy setting names no HTTP proxy that can be used",
    ))?;
    Ok(ProxyConfig {
        upstream: Upstream::Http {
            host,
            port,
            credentials: None,
        },
        bypass: bypass
            .split(';')
            .map(|entry| entry.trim().to_ascii_lowercase())
            .filter(|entry| !entry.is_empty())
            .collect(),
    })
}

/// `ProxyServer` and `ProxyOverride` while the proxy is switched on and has a server.
fn system_entry() -> Option<(String, String)> {
    #[cfg(test)]
    if let Some(entry) = tests::SYSTEM_ENTRY.with_borrow(Clone::clone) {
        return Some(entry);
    }
    let key = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .ok()?;
    let enabled: u32 = key.get_value("ProxyEnable").unwrap_or(0);
    let server: String = key.get_value("ProxyServer").unwrap_or_default();
    if enabled == 0 || server.trim().is_empty() {
        return None;
    }
    Some((server, key.get_value("ProxyOverride").unwrap_or_default()))
}

/// `host:port`, or the `https=` (then `http=`) entry of a per-protocol list. An entry without a
/// port means port 80. One with another scheme than `http://` names no HTTP proxy: Windows
/// connects to an `https://` one with TLS.
fn parse_system_server(value: &str) -> Option<(String, u16)> {
    let value = value.trim();
    let entry = if value.contains('=') {
        let entries = value
            .split(';')
            .filter_map(|part| part.split_once('='))
            .map(|(scheme, target)| (scheme.trim().to_ascii_lowercase(), target.trim()))
            .collect::<Vec<_>>();
        ["https", "http"]
            .iter()
            .find_map(|wanted| {
                entries
                    .iter()
                    .find(|(scheme, _)| scheme == wanted)
                    .map(|(_, target)| *target)
            })?
            .to_owned()
    } else {
        value.to_owned()
    };
    let entry = entry
        .strip_prefix("http://")
        .unwrap_or(&entry)
        .trim_end_matches('/');
    if entry.contains("://") {
        return None;
    }
    let (host, port) = match entry.rsplit_once(':') {
        // The colon before `]` belongs to an IPv6 address.
        Some((host, port)) if !port.ends_with(']') => (host, port.parse().ok()?),
        _ => (entry, 80),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (!host.is_empty()).then(|| (host.to_owned(), port))
}

impl ProxyConfig {
    /// The upstream for `host`, honouring the bypass list.
    pub(crate) fn upstream_for(&self, host: &str) -> &Upstream {
        if self.bypasses(host) {
            &Upstream::Direct
        } else {
            &self.upstream
        }
    }

    fn bypasses(&self, host: &str) -> bool {
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        if host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
        {
            return true;
        }
        self.bypass.iter().any(|pattern| {
            if pattern == "<local>" {
                !host.contains('.') && !host.contains(':')
            } else {
                wildcard_match(pattern, &host)
            }
        })
    }

    /// The server a connection for `host` is made to: the proxy, or `host` itself.
    pub(crate) fn peer_for<'a>(&'a self, host: &'a str) -> &'a str {
        match self.upstream_for(host) {
            Upstream::Direct => host,
            Upstream::Http { host, .. } | Upstream::Socks5 { host, .. } => host,
        }
    }

    /// Applies the proxy to a libcurl handle about to fetch from `host`.
    pub(crate) fn apply(&self, easy: &mut curl::easy::Easy, host: &str, ftp: bool) {
        apply_upstream(easy, self.upstream_for(host), ftp);
        // The choice is made. A handle without a list takes the one of the environment
        // (`NO_PROXY`), and that wins over the proxy.
        let _ = easy.noproxy("");
    }

    /// Applies the proxy to a libcurl handle that starts at `host` and follows redirects on its
    /// own: libcurl then decides for every host whether it is reached directly.
    pub(crate) fn apply_with_redirects(&self, easy: &mut curl::easy::Easy, host: &str) {
        apply_upstream(easy, &self.upstream, false);
        let _ = easy.noproxy(&self.no_proxy_list(host));
    }

    /// The bypass list for libcurl's `CURLOPT_NOPROXY`. For `first`, the host a handle starts
    /// at, it holds exactly what `bypasses` says. For a host that a redirect leads to it is as
    /// close as libcurl comes: a name also covers its subdomains, and `<local>` and a `*` inside
    /// a name cover nothing.
    fn no_proxy_list(&self, first: &str) -> String {
        if self.bypass.iter().any(|pattern| pattern == "*") {
            return "*".into();
        }
        let bypassed = self.bypasses(first);
        let mut list = String::from("localhost,127.0.0.0/8,::1");
        if bypassed {
            list.push(',');
            list.push_str(first);
        }
        for pattern in &self.bypass {
            let Some(entry) = no_proxy_entry(pattern) else {
                continue;
            };
            let covers_first = first
                .strip_suffix(&entry)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'));
            if bypassed || !covers_first {
                list.push(',');
                list.push_str(&entry);
            }
        }
        list
    }

    /// Opens a TCP tunnel to `host:port` through the configured upstream, unless `stop` ends
    /// the attempt.
    pub(crate) fn connect(
        &self,
        host: &str,
        port: u16,
        timeout: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<TcpStream> {
        match self.upstream_for(host) {
            Upstream::Direct => connect_direct(host, port, timeout, stop),
            Upstream::Http {
                host: proxy_host,
                port: proxy_port,
                credentials,
            } => {
                let mut stream = connect_direct(proxy_host, *proxy_port, timeout, stop)?;
                let mut proxy = Handshake::new(&mut stream, timeout, stop);
                http_connect(&mut proxy, host, port, credentials.as_ref())?;
                Ok(stream)
            }
            Upstream::Socks5 {
                host: proxy_host,
                port: proxy_port,
                credentials,
            } => {
                let mut stream = connect_direct(proxy_host, *proxy_port, timeout, stop)?;
                let mut proxy = Handshake::new(&mut stream, timeout, stop);
                socks5_connect(&mut proxy, host, port, credentials.as_ref())?;
                Ok(stream)
            }
        }
    }
}

/// A connection to a proxy while the proxy opens the tunnel: a read waits until `deadline` at
/// most, and only while there is no `stop`.
struct Handshake<'a> {
    stream: &'a mut TcpStream,
    deadline: Instant,
    stop: &'a dyn Fn() -> bool,
}

impl<'a> Handshake<'a> {
    fn new(stream: &'a mut TcpStream, timeout: Duration, stop: &'a dyn Fn() -> bool) -> Self {
        Self {
            stream,
            deadline: Instant::now() + timeout,
            stop,
        }
    }
}

impl Read for Handshake<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        crate::network::wait_readable(self.stream, self.deadline, self.stop)?;
        self.stream.read(buffer)
    }
}

impl Write for Handshake<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Sets `upstream` as the proxy of a libcurl handle. A direct choice sets an explicit empty
/// proxy so libcurl never picks one up from the environment.
fn apply_upstream(easy: &mut curl::easy::Easy, upstream: &Upstream, ftp: bool) {
    let _ = match upstream {
        Upstream::Direct => easy.proxy(""),
        // libcurl would translate FTP into HTTP requests through an HTTP proxy;
        // FTP stays direct there and only uses a SOCKS tunnel.
        Upstream::Http { .. } if ftp => easy.proxy(""),
        Upstream::Http {
            host,
            port,
            credentials,
        } => easy
            .proxy(&format!("http://{}:{port}", bracket(host)))
            .and_then(|_| apply_credentials(easy, credentials.as_ref())),
        Upstream::Socks5 {
            host,
            port,
            credentials,
        } => easy
            .proxy(&format!("socks5h://{}:{port}", bracket(host)))
            .and_then(|_| apply_credentials(easy, credentials.as_ref())),
    };
}

/// A bypass pattern as an entry of libcurl's `CURLOPT_NOPROXY`, which has networks instead of
/// `10.*` and takes every name for a domain. `None` for a pattern it cannot express.
fn no_proxy_entry(pattern: &str) -> Option<String> {
    let network = pattern.trim_end_matches(".*");
    let octets = network.split('.').count();
    let numeric = network.split('.').all(|octet| octet.parse::<u8>().is_ok());
    if network != pattern && numeric && octets < 4 {
        let rest = ".0".repeat(4 - octets);
        return Some(format!("{network}{rest}/{}", octets * 8));
    }
    let name = pattern.strip_prefix('*').unwrap_or(pattern);
    let name = name.trim_start_matches('.').trim_matches(['[', ']']);
    (!name.is_empty() && !name.contains(['*', '<', ',', ' '])).then(|| name.to_owned())
}

fn bracket(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

fn apply_credentials(
    easy: &mut curl::easy::Easy,
    credentials: Option<&(String, String)>,
) -> std::result::Result<(), curl::Error> {
    if let Some((username, password)) = credentials {
        easy.proxy_username(username)?;
        easy.proxy_password(password)?;
    }
    Ok(())
}

fn wildcard_match(pattern: &str, value: &str) -> bool {
    let parts = pattern.split('*').collect::<Vec<_>>();
    if parts.len() == 1 {
        return pattern == value;
    }
    let mut rest = value;
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if index == 0 {
            let Some(tail) = rest.strip_prefix(part) else {
                return false;
            };
            rest = tail;
        } else if index == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            let Some(found) = rest.find(part) else {
                return false;
            };
            rest = &rest[found + part.len()..];
        }
    }
    true
}

/// The addresses of `host`. Windows can take many seconds to give a lookup up and cannot be
/// interrupted, so a name is looked up on a thread of its own, which `stop` leaves behind.
pub(crate) fn lookup(host: &str, port: u16, stop: &dyn Fn() -> bool) -> Result<Vec<SocketAddr>> {
    #[cfg(test)]
    tests::LOOKED_UP.with_borrow_mut(|names| names.push(host.to_owned()));
    if let Ok(address) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(address, port)]);
    }
    let (sender, answer) = mpsc::channel();
    let name = host.to_owned();
    thread::Builder::new()
        .name("ssdownload-lookup".into())
        .spawn(move || {
            let found = (name.as_str(), port).to_socket_addrs();
            let _ = sender.send(found.map(|found| found.collect::<Vec<_>>()));
        })?;
    loop {
        match answer.recv_timeout(Duration::from_millis(50)) {
            Ok(found) => {
                return found.context(crate::i18n::ui(
                    "Uzak sunucu adı çözümlenemedi",
                    "The remote host name could not be resolved",
                ));
            }
            Err(RecvTimeoutError::Timeout) if !stop() => {}
            Err(_) => bail!(
                "{}",
                crate::i18n::ui(
                    "Uzak ağ bağlantısı durduruldu",
                    "The remote network connection was stopped"
                )
            ),
        }
    }
}

/// Connects to the first address of `host` that answers. All of them together get `timeout`,
/// each one that has others after it only a share of what is left.
fn connect_direct(
    host: &str,
    port: u16,
    timeout: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<TcpStream> {
    let addresses = lookup(host, port, stop)?;
    let started = Instant::now();
    let mut last = None;
    for (index, address) in addresses.iter().enumerate() {
        let left = timeout.saturating_sub(started.elapsed());
        let limit = if index + 1 < addresses.len() {
            crate::network::address_share(left)
        } else {
            left
        };
        match crate::network::connect_address(address, limit, stop) {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error),
        }
    }
    Err(last.map(anyhow::Error::from).unwrap_or_else(|| {
        anyhow::anyhow!(
            "{}",
            crate::i18n::ui("Uzak sunucu adresi yok", "The remote host has no address")
        )
    }))
}

fn http_connect(
    stream: &mut Handshake<'_>,
    host: &str,
    port: u16,
    credentials: Option<&(String, String)>,
) -> Result<()> {
    let authority = format!("{}:{port}", bracket(host));
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some((username, password)) = credentials {
        let token = STANDARD.encode(format!("{username}:{password}"));
        request.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes())?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Proxy yanıt başlığı çok büyük",
                    "The proxy response header is too large",
                )
            );
        }
        if stream.read(&mut byte)? == 0 {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Proxy bağlantıyı kapattı",
                    "The proxy closed the connection"
                )
            );
        }
        head.push(byte[0]);
    }
    let status = std::str::from_utf8(&head)
        .ok()
        .and_then(|text| text.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    match status {
        200..=299 => Ok(()),
        407 => bail!(
            "{}",
            crate::i18n::ui(
                "Proxy kimlik doğrulaması reddedildi (HTTP 407)",
                "Proxy authentication was rejected (HTTP 407)",
            )
        ),
        other => bail!(
            "{}",
            crate::i18n::ui_format!(
                "Proxy tüneli açılamadı (HTTP {other})",
                "The proxy tunnel could not be opened (HTTP {other})",
                other = other
            )
        ),
    }
}

fn socks5_connect(
    stream: &mut Handshake<'_>,
    host: &str,
    port: u16,
    credentials: Option<&(String, String)>,
) -> Result<()> {
    let methods: &[u8] = if credentials.is_some() {
        &[0x00, 0x02]
    } else {
        &[0x00]
    };
    let mut greeting = vec![0x05, methods.len() as u8];
    greeting.extend_from_slice(methods);
    stream.write_all(&greeting)?;
    let mut choice = [0u8; 2];
    stream.read_exact(&mut choice)?;
    if choice[0] != 0x05 {
        bail!(
            "{}",
            crate::i18n::ui(
                "SOCKS5 sunucusu geçersiz yanıt verdi",
                "The SOCKS5 server sent an invalid reply",
            )
        );
    }
    match (choice[1], credentials) {
        (0x00, _) => {}
        (0x02, Some((username, password))) => {
            if username.len() > 255 || password.len() > 255 {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "SOCKS5 kimlik bilgileri çok uzun",
                        "The SOCKS5 credentials are too long",
                    )
                );
            }
            let mut auth = vec![0x01, username.len() as u8];
            auth.extend_from_slice(username.as_bytes());
            auth.push(password.len() as u8);
            auth.extend_from_slice(password.as_bytes());
            stream.write_all(&auth)?;
            let mut status = [0u8; 2];
            stream.read_exact(&mut status)?;
            if status[1] != 0x00 {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "SOCKS5 kimlik doğrulaması reddedildi",
                        "SOCKS5 authentication was rejected",
                    )
                );
            }
        }
        _ => bail!(
            "{}",
            crate::i18n::ui(
                "SOCKS5 sunucusu desteklenen bir kimlik doğrulama yöntemi sunmadı",
                "The SOCKS5 server offered no supported authentication method",
            )
        ),
    }
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let mut request = vec![0x05, 0x01, 0x00];
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(address)) => {
            request.push(0x01);
            request.extend_from_slice(&address.octets());
        }
        Ok(std::net::IpAddr::V6(address)) => {
            request.push(0x04);
            request.extend_from_slice(&address.octets());
        }
        Err(_) => {
            if host.len() > 255 {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "SOCKS5 hedef adı çok uzun",
                        "The SOCKS5 target host name is too long",
                    )
                );
            }
            request.push(0x03);
            request.push(host.len() as u8);
            request.extend_from_slice(host.as_bytes());
        }
    }
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request)?;
    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply)?;
    if reply[1] != 0x00 {
        bail!(
            "{}",
            crate::i18n::ui_format!(
                "SOCKS5 bağlantısı reddedildi (kod {0})",
                "The SOCKS5 connection was refused (code {0})",
                reply[1]
            )
        );
    }
    let skip = match reply[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut length = [0u8; 1];
            stream.read_exact(&mut length)?;
            usize::from(length[0])
        }
        _ => bail!(
            "{}",
            crate::i18n::ui("SOCKS5 yanıtı geçersiz", "The SOCKS5 reply is invalid")
        ),
    };
    let mut bound = vec![0u8; skip + 2];
    stream.read_exact(&mut bound)?;
    Ok(())
}

static SITE_LOGINS: RwLock<Vec<crate::model::SiteLogin>> = RwLock::new(Vec::new());

/// Installs the per-host HTTP Basic credentials used by file transfers. The answer is a warning
/// that names the logins whose password this Windows account cannot decrypt, as in a profile that
/// came from another computer: their servers get no credentials.
pub(crate) fn configure_site_logins(logins: &[crate::model::SiteLogin]) -> Option<String> {
    *SITE_LOGINS.write().unwrap_or_else(|e| e.into_inner()) = logins.to_vec();
    let unreadable = logins
        .iter()
        .filter(|login| login_password(login).is_err())
        .map(|login| login.host.trim())
        .collect::<Vec<_>>();
    (!unreadable.is_empty()).then(|| {
        crate::i18n::ui_format!(
            "Şu site girişlerinin parolası çözülemedi: {hosts}. Site girişleri penceresinden yeniden girin.",
            "The password of these site logins could not be decrypted: {hosts}. Enter it again under Site logins.",
            hosts = unreadable.join(", ")
        )
    })
}

fn login_password(login: &crate::model::SiteLogin) -> Result<String> {
    if login.password.is_empty() {
        return Ok(String::new());
    }
    crate::secure::unseal(&login.password)
}

/// The credentials for exactly this URL's host: HTTPS always, plain HTTP only when the
/// entry allows it. Another host, even a redirect target, never receives them.
pub(crate) fn site_login(url: &url::Url) -> Option<(String, String)> {
    let logins = SITE_LOGINS.read().unwrap_or_else(|e| e.into_inner());
    let login = matching_login(&logins, url)?;
    Some((login.username.clone(), login_password(login).ok()?))
}

fn matching_login<'a>(
    logins: &'a [crate::model::SiteLogin],
    url: &url::Url,
) -> Option<&'a crate::model::SiteLogin> {
    let host = url.host_str()?;
    let login = logins.iter().find(|login| same_host(&login.host, host))?;
    let allowed = match url.scheme() {
        "https" => true,
        "http" => login.allow_http,
        _ => false,
    };
    allowed.then_some(login)
}

/// Compares hosts in their canonical form: `bücher.example` as typed in the settings and
/// `xn--bcher-kva.example` as `Url::host_str` reports it are the same server, and so are
/// `files.example.com` and `Files.Example.com.`.
pub(crate) fn same_host(left: &str, right: &str) -> bool {
    match (
        crate::network::canonical_host_name(left),
        crate::network::canonical_host_name(right),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn system_proxy_entries_and_bypass_rules_resolve() {
        assert_eq!(
            parse_system_server("proxy.example:8080"),
            Some(("proxy.example".into(), 8080))
        );
        assert_eq!(
            parse_system_server("ftp=f.example:21;http=h.example:3128;https=s.example:3129"),
            Some(("s.example".into(), 3129))
        );
        assert_eq!(parse_system_server("socks=s.example:1080"), None);
        assert_eq!(parse_system_server("proxy.example:web"), None);
        assert_eq!(parse_system_server("https://proxy.example:8080"), None);
        assert_eq!(parse_system_server("https=https://s.example"), None);
        // An entry without a port means port 80.
        for (entry, host, port) in [
            ("proxy.example", "proxy.example", 80),
            ("http://proxy.example/", "proxy.example", 80),
            ("http=h.example;https=s.example", "s.example", 80),
            ("[::1]", "::1", 80),
            ("[::1]:3128", "::1", 3128),
        ] {
            assert_eq!(
                parse_system_server(entry),
                Some((host.into(), port)),
                "{entry}"
            );
        }
        let config = ProxyConfig {
            upstream: Upstream::Http {
                host: "proxy.example".into(),
                port: 8080,
                credentials: None,
            },
            bypass: vec!["<local>".into(), "*.corp.example".into(), "10.*".into()],
        };
        assert_eq!(config.upstream_for("intranet"), &Upstream::Direct);
        assert_eq!(config.upstream_for("files.corp.example"), &Upstream::Direct);
        assert_eq!(config.upstream_for("10.1.2.3"), &Upstream::Direct);
        assert_eq!(config.upstream_for("127.0.0.1"), &Upstream::Direct);
        assert_ne!(config.upstream_for("cdn.example"), &Upstream::Direct);
    }

    thread_local! {
        /// `ProxyServer` and `ProxyOverride` as the code under test finds them in Windows.
        pub(crate) static SYSTEM_ENTRY: std::cell::RefCell<Option<(String, String)>> =
            const { std::cell::RefCell::new(None) };
        /// The names and addresses this thread asked `lookup` for.
        pub(crate) static LOOKED_UP: std::cell::RefCell<Vec<String>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn http_proxy(host: &str, port: u16) -> Upstream {
        Upstream::Http {
            host: host.into(),
            port,
            credentials: None,
        }
    }

    #[test]
    fn a_windows_proxy_that_changes_applies_to_the_next_connection() {
        let windows_has = |server: &str| {
            SYSTEM_ENTRY.set(Some((server.into(), "<local>;*.corp.example".into())));
        };
        windows_has("one.example:8080");
        configure(&ProxySettings::default()).unwrap();
        assert_eq!(
            current().upstream_for("cdn.example"),
            &http_proxy("one.example", 8080)
        );

        windows_has("https=two.example:3128");
        assert_eq!(
            current().upstream_for("cdn.example"),
            &http_proxy("two.example", 3128)
        );
        assert_eq!(
            current().upstream_for("files.corp.example"),
            &Upstream::Direct
        );

        // Only an entry that cannot be used is reported; connections go direct meanwhile.
        windows_has("socks=s.example:1080");
        assert!(configure(&ProxySettings::default()).is_err());
        assert_eq!(current().upstream_for("cdn.example"), &Upstream::Direct);
    }

    /// What a handle fetches that starts at `url` and follows redirects while the proxy is
    /// `config`; the test hosts are all on this computer.
    fn fetch_with_redirects(config: &ProxyConfig, url: &str, servers: &[(&str, u16)]) {
        fetch(url, servers, |easy, host| {
            easy.follow_location(true).unwrap();
            config.apply_with_redirects(easy, host);
        });
    }

    /// Fetches `url` with a handle that `set_up` prepares for its host.
    fn fetch(url: &str, servers: &[(&str, u16)], set_up: impl FnOnce(&mut curl::easy::Easy, &str)) {
        let mut hosts = curl::easy::List::new();
        for (host, port) in servers {
            hosts.append(&format!("{host}:{port}:127.0.0.1")).unwrap();
        }
        let mut easy = curl::easy::Easy::new();
        easy.url(url).unwrap();
        easy.resolve(hosts).unwrap();
        easy.timeout(Duration::from_secs(15)).unwrap();
        let url = url::Url::parse(url).unwrap();
        set_up(&mut easy, url.host_str().unwrap());
        easy.perform().unwrap();
        assert_eq!(easy.response_code().unwrap(), 200);
    }

    fn bind() -> (std::net::TcpListener, u16) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    #[test]
    fn the_proxy_variables_of_the_environment_change_nothing() {
        // The tests share the environment of their process, so a child gets the variables.
        if std::env::var("NO_PROXY").as_deref() != Ok("cdn.example") {
            let name = "proxy::tests::the_proxy_variables_of_the_environment_change_nothing";
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env("NO_PROXY", "cdn.example")
                .env("http_proxy", "http://127.0.0.1:9")
                .output()
                .unwrap();
            let report = String::from_utf8_lossy(&child.stdout);
            assert!(report.contains("1 passed"), "{report}");
            return;
        }

        let (proxy, port) = bind();
        let config = ProxyConfig {
            upstream: http_proxy("127.0.0.1", port),
            bypass: vec!["*.corp.example".into()],
        };
        let request = answer_one(proxy, EMPTY_ANSWER);
        fetch(
            "http://cdn.example/a",
            &[("cdn.example", 80)],
            |easy, host| config.apply(easy, host, false),
        );
        let request = request.join().unwrap();
        assert!(
            request.starts_with("GET http://cdn.example/a "),
            "{request}"
        );

        // A bypassed host and the choice of no proxy stay direct.
        for (config, host) in [
            (&config, "files.corp.example"),
            (&ProxyConfig::default(), "files.example"),
        ] {
            let (server, port) = bind();
            let request = answer_one(server, EMPTY_ANSWER);
            let url = format!("http://{host}:{port}/a");
            fetch(&url, &[(host, port)], |easy, host| {
                config.apply(easy, host, false)
            });
            let request = request.join().unwrap();
            assert!(request.starts_with("GET /a "), "{host}: {request}");
        }
    }

    #[test]
    fn a_handle_that_follows_redirects_keeps_to_the_bypass_list() {
        let redirect = |to: &str| {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {to}\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
        };
        let config = |port: u16| ProxyConfig {
            upstream: http_proxy("127.0.0.1", port),
            bypass: vec!["<local>".into(), "*.corp.example".into()],
        };

        // A dotless host is reached directly.
        let ((server, port), (_proxy, proxy_port)) = (bind(), bind());
        let request = answer_one(server, EMPTY_ANSWER);
        let url = format!("http://nas:{port}/a");
        fetch_with_redirects(&config(proxy_port), &url, &[("nas", port)]);
        assert!(request.join().unwrap().starts_with("GET /a "));

        // From a host behind the proxy to a listed one, and the other way round.
        let ((server, port), (proxy, proxy_port)) = (bind(), bind());
        let listed = format!("http://files.corp.example:{port}/b");
        let through_proxy = answer_one(proxy, redirect(&listed));
        let direct = answer_one(server, EMPTY_ANSWER);
        let hosts = [("files.corp.example", port)];
        fetch_with_redirects(&config(proxy_port), "http://cdn.example/a", &hosts);
        assert!(through_proxy
            .join()
            .unwrap()
            .starts_with("GET http://cdn.example/a "));
        assert!(direct.join().unwrap().starts_with("GET /b "));

        let ((server, port), (proxy, proxy_port)) = (bind(), bind());
        let direct = answer_one(server, redirect("http://cdn.example/b"));
        let through_proxy = answer_one(proxy, EMPTY_ANSWER);
        let url = format!("http://files.corp.example:{port}/a");
        let hosts = [("files.corp.example", port)];
        fetch_with_redirects(&config(proxy_port), &url, &hosts);
        assert!(direct.join().unwrap().starts_with("GET /a "));
        assert!(through_proxy
            .join()
            .unwrap()
            .starts_with("GET http://cdn.example/b "));
    }

    #[test]
    fn bypass_patterns_translate_to_what_libcurl_understands() {
        for (pattern, entry) in [
            ("nas.example", Some("nas.example")),
            ("*.corp.example", Some("corp.example")),
            ("10.*", Some("10.0.0.0/8")),
            ("192.168.1.*", Some("192.168.1.0/24")),
            ("172.16.*.*", Some("172.16.0.0/16")),
            ("[fe80::1]", Some("fe80::1")),
            ("<local>", None),
            ("files.*.example", None),
        ] {
            assert_eq!(no_proxy_entry(pattern).as_deref(), entry, "{pattern}");
        }
    }

    #[test]
    fn a_stop_ends_the_wait_for_a_proxy_that_never_answers() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for scheme in ["http", "socks5"] {
            let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let config = resolve(&ProxySettings {
                mode: "manual".into(),
                url: format!("{scheme}://{}", silent.local_addr().unwrap()),
                ..Default::default()
            })
            .unwrap();
            let stopped = AtomicBool::new(false);
            thread::scope(|scope| {
                scope.spawn(|| {
                    thread::sleep(Duration::from_millis(300));
                    stopped.store(true, Ordering::Release);
                });
                let started = Instant::now();
                let stop = || stopped.load(Ordering::Acquire);
                let limit = Duration::from_secs(20);
                assert!(config.connect("files.example", 443, limit, &stop).is_err());
                assert!(started.elapsed() < Duration::from_secs(5), "{scheme}");
            });
        }
    }

    /// Reads one request head and answers it with `reply`; the head is the thread's result.
    fn answer_one(
        server: std::net::TcpListener,
        reply: impl Into<String>,
    ) -> std::thread::JoinHandle<String> {
        let reply = reply.into();
        std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() > 0 {
                head.push(byte[0]);
            }
            stream.write_all(reply.as_bytes()).unwrap();
            String::from_utf8(head).unwrap()
        })
    }

    const EMPTY_ANSWER: &str = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    #[test]
    fn a_manual_proxy_at_an_ipv6_address_carries_downloads() {
        let server = std::net::TcpListener::bind("[::1]:0").unwrap();
        let config = resolve(&ProxySettings {
            mode: "manual".into(),
            url: format!("http://[::1]:{}", server.local_addr().unwrap().port()),
            ..Default::default()
        })
        .unwrap();
        let request = answer_one(server, EMPTY_ANSWER);
        let mut easy = curl::easy::Easy::new();
        easy.url("http://files.example/a.bin").unwrap();
        easy.timeout(Duration::from_secs(15)).unwrap();
        config.apply(&mut easy, "files.example", false);
        easy.perform().unwrap();
        let request = request.join().unwrap();
        assert!(
            request.starts_with("GET http://files.example/a.bin "),
            "{request}"
        );
    }

    #[test]
    fn site_logins_match_hosts_in_their_canonical_form() {
        let login = |host: &str, allow_http: bool| crate::model::SiteLogin {
            host: host.into(),
            username: "user".into(),
            password: String::new(),
            allow_http,
        };
        let logins = [
            login("bücher.example", false),
            login("Files.Example.COM", true),
        ];
        let host_for = |url: &str| {
            matching_login(&logins, &url::Url::parse(url).unwrap()).map(|login| login.host.as_str())
        };

        // Typed with non-ASCII letters, the login still answers the punycode host of the URL.
        assert_eq!(
            host_for("https://xn--bcher-kva.example/a"),
            Some("bücher.example")
        );
        assert_eq!(host_for("https://bücher.example/a"), Some("bücher.example"));
        assert_eq!(
            host_for("https://files.example.com/a"),
            Some("Files.Example.COM")
        );

        // Other hosts, including lookalikes, never receive it; plain HTTP needs the opt-in.
        assert_eq!(host_for("https://other.example/a"), None);
        assert_eq!(host_for("https://xn--bcher-kva.example.evil/a"), None);
        assert_eq!(host_for("https://sub.files.example.com/a"), None);
        assert_eq!(host_for("http://xn--bcher-kva.example/a"), None);
        assert_eq!(
            host_for("http://files.example.com/a"),
            Some("Files.Example.COM")
        );
        assert_eq!(host_for("ftp://files.example.com/a"), None);
    }

    #[test]
    fn a_login_saved_with_a_trailing_dot_matches_the_same_server() {
        let logins = [crate::model::SiteLogin {
            host: "files.example.com.".into(),
            username: "user".into(),
            password: String::new(),
            allow_http: false,
        }];
        let matches = |url: &str| matching_login(&logins, &url::Url::parse(url).unwrap()).is_some();

        assert!(matches("https://files.example.com/a"));
        assert!(matches("https://FILES.example.com./a"));
        assert!(!matches("https://sub.files.example.com/a"));
    }

    #[test]
    fn spellings_of_one_server_are_the_same_host() {
        assert!(same_host("bücher.example", "xn--bcher-kva.example"));
        assert!(same_host("BÜCHER.example", "xn--bcher-kva.example."));
        assert!(same_host(" Files.Example.COM. ", "files.example.com"));
        assert!(same_host("[::1]", "[0:0:0:0:0:0:0:1]"));
        assert!(!same_host("files.example.com", "files.example.org"));
        assert!(!same_host("files.example.com", "not a host"));
        assert!(!same_host("not a host", "not a host"));
    }
    #[test]
    fn a_profile_that_came_from_another_computer_names_the_logins_it_cannot_use() {
        use crate::{engine::Engine, model::SiteLogin, paths::AppPaths};
        let root =
            std::env::temp_dir().join(format!("ssdownload-site-logins-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::new(root.clone()).unwrap();
        let engine = Engine::open(paths.clone()).unwrap();
        let login = |host: &str, password: String| SiteLogin {
            host: host.into(),
            username: "user".into(),
            password,
            allow_http: false,
        };
        let mut settings = engine.snapshot().settings;
        let sealed = crate::secure::seal("secret".into()).unwrap();
        let foreign = sealed[..sealed.len() / 2].to_owned();
        settings.site_logins = vec![
            login("readable.example", sealed),
            login("foreign.example", foreign),
        ];
        engine.update_settings(settings).unwrap();
        engine.shutdown();

        let engine = Engine::open(paths).unwrap();
        let warning = engine.snapshot().warning.unwrap_or_default();
        assert!(warning.contains("foreign.example"), "{warning}");
        assert!(!warning.contains("readable.example"), "{warning}");
        engine.shutdown();
        std::fs::remove_dir_all(root).unwrap();
    }
}
