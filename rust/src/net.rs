//! HTTPS client: https-only redirects checked hop by hop, exact-host cookie
//! scoping for library sessions, size limits, retry on transient failures.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use url::Url;

pub const MAX_BYTES: u64 = 40 * 1024 * 1024;
pub const UA: &str = "onpaper/0.2 (research paper retrieval; +https://github.com/Azrkiel/onpaper)";

/// A source could not supply usable data. The message is user-facing.
#[derive(Debug, Clone)]
pub struct Miss(pub String);

impl std::fmt::Display for Miss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Miss {}

pub type R<T> = Result<T, Miss>;

pub fn miss<T>(msg: impl Into<String>) -> R<T> {
    Err(Miss(msg.into()))
}

static CONTACT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// A contact address sent to Crossref as `mailto`, which moves requests into
/// its "polite" pool (higher rate limits). Set once, from `--email`,
/// `ONPAPER_EMAIL` or `UNPAYWALL_EMAIL`.
pub fn set_contact(email: Option<&str>) {
    if let Some(e) = email.map(str::trim).filter(|e| e.contains('@')) {
        let _ = CONTACT.set(e.to_string());
    }
}

/// Add `mailto` to Crossref API URLs when a contact address is set.
pub fn with_contact(url: &str) -> String {
    match CONTACT.get() {
        Some(e) if url.starts_with("https://api.crossref.org/") && !url.contains("mailto=") => {
            let sep = if url.contains('?') { '&' } else { '?' };
            format!("{url}{sep}mailto={}", enc(e))
        }
        _ => url.to_string(),
    }
}

pub fn check_url(raw: &str) -> R<Url> {
    let u = Url::parse(raw).map_err(|_| Miss(format!("invalid URL: {raw}")))?;
    if u.scheme() != "https" || u.host_str().is_none() || !u.username().is_empty() || u.password().is_some() {
        return miss("expected an HTTPS URL without embedded credentials");
    }
    Ok(u)
}

pub struct Resp {
    pub data: Vec<u8>,
    pub final_url: String,
    pub content_type: String,
    pub status: u16,
}

#[derive(Clone, Debug)]
struct Cookie {
    domain: String,
    subdomains: bool,
    path: String,
    secure: bool,
    expires: i64,
    name: String,
    value: String,
}

/// A Netscape cookie file, applied only to an exact list of hosts.
struct Jar {
    cookies: Vec<Cookie>,
    hosts: HashSet<String>,
}

impl Jar {
    fn load(path: &str, hosts: &[String]) -> R<Jar> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path)
                .map_err(|e| Miss(format!("cookie file: {e}")))?
                .permissions()
                .mode();
            if mode & 0o077 != 0 {
                return miss("set the cookie file to owner-only permissions (chmod 600)");
            }
        }
        let text = std::fs::read_to_string(path).map_err(|e| Miss(format!("cookie file: {e}")))?;
        let mut cookies = Vec::new();
        for line in text.lines() {
            let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 7 {
                continue;
            }
            cookies.push(Cookie {
                domain: f[0].trim_start_matches('.').to_ascii_lowercase(),
                subdomains: f[1].eq_ignore_ascii_case("TRUE"),
                path: f[2].to_string(),
                secure: f[3].eq_ignore_ascii_case("TRUE"),
                expires: f[4].parse().unwrap_or(0),
                name: f[5].to_string(),
                value: f[6].to_string(),
            });
        }
        Ok(Jar {
            cookies,
            hosts: hosts.iter().map(|h| h.to_ascii_lowercase()).collect(),
        })
    }

    fn header(&self, u: &Url) -> Option<String> {
        let host = u.host_str()?.to_ascii_lowercase();
        if !self.hosts.contains(&host) {
            return None;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let pairs: Vec<String> = self
            .cookies
            .iter()
            .filter(|c| {
                let dom = host == c.domain || (c.subdomains && host.ends_with(&format!(".{}", c.domain)));
                dom && u.path().starts_with(&c.path)
                    && (c.expires == 0 || c.expires > now)
                    && (!c.secure || u.scheme() == "https")
            })
            .map(|c| format!("{}={}", c.name, c.value))
            .collect();
        (!pairs.is_empty()).then(|| pairs.join("; "))
    }

    fn absorb(&mut self, u: &Url, set_cookie: &str) {
        let Some(host) = u.host_str().map(|h| h.to_ascii_lowercase()) else { return };
        if !self.hosts.contains(&host) {
            return;
        }
        let mut parts = set_cookie.split(';');
        let Some((name, value)) = parts.next().and_then(|kv| kv.split_once('=')) else { return };
        let mut path = "/".to_string();
        for p in parts {
            if let Some(v) = p.trim().strip_prefix("Path=").or_else(|| p.trim().strip_prefix("path=")) {
                path = v.to_string();
            }
        }
        self.cookies.retain(|c| !(c.domain == host && c.name == name.trim()));
        self.cookies.push(Cookie {
            domain: host,
            subdomains: false,
            path,
            secure: true,
            expires: 0,
            name: name.trim().into(),
            value: value.trim().into(),
        });
    }
}

pub struct Client {
    agent: ureq::Agent,
    jar: Option<RefCell<Jar>>,
    pub notes: RefCell<Vec<String>>,
    #[cfg(feature = "replay")]
    replay: Option<std::path::PathBuf>,
}

fn tls() -> ureq::tls::TlsConfig {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut b = ureq::tls::TlsConfig::builder().unversioned_rustls_crypto_provider(provider);
    // A corporate or sandbox proxy may need its own CA bundle.
    if let Ok(path) = std::env::var("SSL_CERT_FILE") {
        if let Ok(pem) = std::fs::read(&path) {
            let certs: Vec<_> = ureq::tls::parse_pem(&pem)
                .filter_map(|i| match i {
                    Ok(ureq::tls::PemItem::Certificate(c)) => Some(c),
                    _ => None,
                })
                .collect();
            if !certs.is_empty() {
                b = b.root_certs(ureq::tls::RootCerts::new_with_certs(&certs));
            }
        }
    }
    b.build()
}

impl Client {
    pub fn new(cookies: Option<&str>, cookie_hosts: &[String]) -> R<Client> {
        let jar = match cookies {
            Some(path) => {
                if cookie_hosts.is_empty() {
                    return miss("--cookies requires at least one exact --cookie-host");
                }
                Some(RefCell::new(Jar::load(path, cookie_hosts)?))
            }
            None => None,
        };
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .timeout_connect(Some(Duration::from_secs(10)))
            .max_redirects(0)
            .http_status_as_error(false)
            .user_agent(UA)
            .tls_config(tls())
            .build()
            .into();
        Ok(Client {
            agent,
            jar,
            notes: RefCell::new(Vec::new()),
            #[cfg(feature = "replay")]
            replay: std::env::var_os("ONPAPER_REPLAY").map(Into::into),
        })
    }

    pub fn note(&self, url: &str, reason: &str) {
        let host = Url::parse(url).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default();
        self.notes.borrow_mut().push(format!("{host}: {reason}"));
    }

    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut *self.notes.borrow_mut())
    }

    pub fn get(&self, url: &str, school: bool) -> R<Resp> {
        self.get_limited(url, school, MAX_BYTES)
    }

    pub fn get_limited(&self, url: &str, school: bool, limit: u64) -> R<Resp> {
        let url = &with_contact(url);
        let mut last = Miss("no attempt".into());
        // Rate limits (429) get a longer, growing wait than other transient errors.
        let tries = 3;
        for attempt in 0..tries {
            // CORE's key, when set, goes to api.core.ac.uk only.
            let auth: Vec<(&str, String)> = url::Url::parse(url)
                .ok()
                .and_then(|u| crate::core_ac::auth_header(u.host_str().unwrap_or("")))
                .into_iter()
                .collect();
            match self.get_once_h(url, school, limit, &auth) {
                Ok(r) => return Ok(r),
                Err(e) => {
                    let limited = e.0 == "HTTP 429";
                    let transient = limited || matches!(e.0.as_str(), "timeout" | "HTTP 502" | "HTTP 503" | "HTTP 504");
                    if attempt + 1 == tries || !transient || (!limited && attempt == 1) {
                        return Err(e);
                    }
                    std::thread::sleep(Duration::from_millis(if limited { 1500 << attempt } else { 800 }));
                    last = e;
                }
            }
        }
        Err(last)
    }

    #[cfg(feature = "replay")]
    fn replayed(&self, dir: &std::path::Path, url: &str) -> R<Resp> {
        let index: serde_json::Value = std::fs::read(dir.join("index.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let Some(e) = index.get(url) else {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("missing.txt")) {
                let _ = writeln!(f, "{url}");
            }
            return miss("HTTP 599 (not captured)");
        };
        let status = e["status"].as_u64().unwrap_or(200) as u16;
        if status >= 400 {
            return miss(format!("HTTP {status}"));
        }
        let data = std::fs::read(dir.join(e["file"].as_str().unwrap_or(""))).map_err(|_| Miss("replay file missing".into()))?;
        Ok(Resp {
            data,
            final_url: e["final"].as_str().unwrap_or(url).to_string(),
            content_type: e["type"].as_str().unwrap_or("").to_string(),
            status,
        })
    }

    /// GET with extra request headers (an API key or an Accept type). The
    /// headers go only to the first host: a redirect elsewhere drops them.
    pub fn get_with(&self, url: &str, headers: &[(&str, String)], limit: u64) -> R<Resp> {
        let mut last = Miss("no attempt".into());
        for attempt in 0..2 {
            match self.get_once_h(url, false, limit, headers) {
                Ok(r) => return Ok(r),
                Err(e) => {
                    let transient = matches!(e.0.as_str(), "timeout" | "HTTP 502" | "HTTP 503" | "HTTP 504");
                    if attempt == 1 || !transient {
                        return Err(e);
                    }
                    std::thread::sleep(Duration::from_millis(800));
                    last = e;
                }
            }
        }
        Err(last)
    }

    /// JSON API call with headers; failures become notes and an empty value.
    pub fn api_with(&self, url: &str, headers: &[(&str, String)]) -> serde_json::Value {
        match self.get_with(url, headers, 8 * 1024 * 1024) {
            Ok(r) => serde_json::from_slice(&r.data).unwrap_or_else(|_| {
                self.note(url, "invalid JSON");
                serde_json::Value::Null
            }),
            Err(e) => {
                self.note(url, &e.0);
                serde_json::Value::Null
            }
        }
    }

    /// Stream a large file (a registry data dump) to `path` without holding it
    /// in memory. Returns the number of bytes written.
    pub fn download(&self, url: &str, path: &std::path::Path, limit: u64) -> R<u64> {
        let tmp = path.with_extension("part");
        #[cfg(feature = "replay")]
        if let Some(dir) = &self.replay {
            check_url(url)?;
            let r = self.replayed(dir, url)?;
            std::fs::write(&tmp, &r.data).map_err(|e| Miss(e.to_string()))?;
            std::fs::rename(&tmp, path).map_err(|e| Miss(e.to_string()))?;
            return Ok(r.data.len() as u64);
        }
        let u = check_url(url)?;
        let mut resp = self.agent.get(u.as_str()).call().map_err(|e| Miss(short_err(&e)))?;
        let status = resp.status().as_u16();
        if status >= 400 || (300..400).contains(&status) {
            return miss(format!("HTTP {status}"));
        }
        let mut f = std::fs::File::create(&tmp).map_err(|e| Miss(e.to_string()))?;
        let n = std::io::copy(&mut resp.body_mut().with_config().limit(limit).reader(), &mut f).map_err(|e| Miss(format!("download failed: {e}")))?;
        std::fs::rename(&tmp, path).map_err(|e| Miss(e.to_string()))?;
        Ok(n)
    }

    /// POST a form with HTTP Basic credentials (an OAuth client-credentials
    /// token request). Returns the JSON answer.
    pub fn post_form(&self, url: &str, user: &str, secret: &str, body: &str) -> R<serde_json::Value> {
        check_url(url)?;
        #[cfg(feature = "replay")]
        if let Some(dir) = &self.replay {
            let r = self.replayed(dir, &format!("post:{url}"))?;
            return serde_json::from_slice(&r.data).map_err(|_| Miss("invalid JSON".into()));
        }
        let auth = format!("Basic {}", b64_encode(format!("{user}:{secret}").as_bytes()));
        let mut resp = self
            .agent
            .post(url)
            .header("Authorization", &auth)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .send(body.to_string())
            .map_err(|e| Miss(short_err(&e)))?;
        let status = resp.status().as_u16();
        let text = resp.body_mut().with_config().limit(1 << 20).read_to_string().map_err(|e| Miss(short_err(&e)))?;
        if status >= 400 {
            return miss(format!("HTTP {status}"));
        }
        serde_json::from_str(&text).map_err(|_| Miss("invalid JSON".into()))
    }

    fn get_once_h(&self, start: &str, school: bool, limit: u64, headers: &[(&str, String)]) -> R<Resp> {
        #[cfg(feature = "replay")]
        if let Some(dir) = &self.replay {
            check_url(start)?;
            return self.replayed(dir, start);
        }
        let mut url = check_url(start)?;
        let first_host = url.host_str().unwrap_or("").to_string();
        for _hop in 0..10 {
            let mut req = self.agent.get(url.as_str()).header("Accept-Encoding", "gzip");
            if url.host_str() == Some(first_host.as_str()) {
                for (k, v) in headers {
                    req = req.header(*k, v.as_str());
                }
            }
            if school {
                if let Some(jar) = &self.jar {
                    if let Some(h) = jar.borrow().header(&url) {
                        req = req.header("Cookie", h);
                    }
                }
            }
            let mut resp = req.call().map_err(|e| match e {
                ureq::Error::Timeout(_) => Miss("timeout".into()),
                other => Miss(format!("{}", short_err(&other))),
            })?;
            if school {
                if let Some(jar) = &self.jar {
                    for v in resp.headers().get_all("set-cookie") {
                        if let Ok(s) = v.to_str() {
                            jar.borrow_mut().absorb(&url, s);
                        }
                    }
                }
            }
            let status = resp.status().as_u16();
            if (300..400).contains(&status) {
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| Miss(format!("HTTP {status} without location")))?;
                let next = url.join(loc).map_err(|_| Miss("bad redirect".into()))?;
                url = check_url(next.as_str())?;
                continue;
            }
            if status >= 400 {
                return miss(format!("HTTP {status}"));
            }
            let content_type = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let mut data = Vec::new();
            resp.body_mut()
                .as_reader()
                .take(limit + 1)
                .read_to_end(&mut data)
                .map_err(|e| Miss(format!("read failed: {e}")))?;
            if data.len() as u64 > limit {
                return miss("response exceeds size limit");
            }
            return Ok(Resp { data, final_url: url.to_string(), content_type, status });
        }
        miss("too many redirects")
    }

    /// JSON API call; failures become notes and an empty value.
    pub fn api(&self, url: &str) -> serde_json::Value {
        match self.get_limited(url, false, 8 * 1024 * 1024) {
            Ok(r) => match serde_json::from_slice(&r.data) {
                Ok(v) => v,
                Err(_) => {
                    self.note(url, "invalid JSON");
                    serde_json::Value::Null
                }
            },
            Err(e) => {
                self.note(url, &e.0);
                serde_json::Value::Null
            }
        }
    }

    /// POST JSON: the opt-in Firecrawl renderer (with a bearer token) and
    /// IEC's catalogue search (none).
    pub fn post_json(&self, url: &str, bearer: &str, body: &serde_json::Value) -> R<serde_json::Value> {
        check_url(url)?;
        // Benchmark replay: a rendered page is stored under "render:<page url>".
        #[cfg(feature = "replay")]
        if let Some(dir) = &self.replay {
            let page = body["url"].as_str().unwrap_or("");
            let r = self.replayed(dir, &format!("render:{page}"))?;
            return Ok(serde_json::json!({"success": true, "data": {"rawHtml": String::from_utf8_lossy(&r.data)}}));
        }
        let mut req = self.agent.post(url).header("Content-Type", "application/json");
        if !bearer.is_empty() {
            req = req.header("Authorization", &format!("Bearer {bearer}"));
        }
        let mut resp = req.send(body.to_string()).map_err(|e| Miss(short_err(&e)))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .with_config()
            .limit(MAX_BYTES)
            .read_to_string()
            .map_err(|e| Miss(short_err(&e)))?;
        if status >= 400 {
            return miss(format!("HTTP {status}"));
        }
        serde_json::from_str(&text).map_err(|_| Miss("invalid JSON".into()))
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Decode standard base64, ignoring line breaks (GitHub wraps its content).
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace()) {
        if c == b'=' {
            break;
        }
        let v = B64.iter().position(|x| *x == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn short_err(e: &ureq::Error) -> String {
    let s = e.to_string();
    s.chars().take(120).collect()
}

/// Query parameters that carry sessions, signatures or tracking. Everything
/// else identifies the resource and must stay in a citation.
fn sensitive_param(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    k.starts_with("x-amz-")
        || k.starts_with("utm_")
        || matches!(
            k.as_str(),
            "token" | "access_token" | "auth" | "authkey" | "sig" | "signature" | "expires" | "expire"
                | "key" | "api_key" | "apikey" | "session" | "sessionid" | "sid" | "jsessionid"
                | "ticket" | "policy" | "key-pair-id" | "hmac" | "fbclid" | "gclid" | "casa_token"
                | "download" | "dl"
        )
}

/// A URL suitable for a permanent citation: https, no fragment, and no
/// session or signature parameters, but identifying parameters kept.
pub fn citable_url(raw: &str) -> String {
    let Ok(mut u) = Url::parse(raw) else { return raw.to_string() };
    u.set_fragment(None);
    let kept: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| !sensitive_param(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        u.set_query(None);
    } else {
        u.query_pairs_mut().clear().extend_pairs(kept);
    }
    u.to_string()
}

pub fn enc(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

/// Percent-encode a DOI for a URL path, keeping "/" readable.
pub fn doi_path(doi: &str) -> String {
    const SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'/')
        .remove(b'.')
        .remove(b'-')
        .remove(b'_')
        .remove(b'(')
        .remove(b')')
        .remove(b':');
    percent_encoding::utf8_percent_encode(doi, SET).to_string()
}

pub fn doi_link(doi: &str) -> String {
    format!("https://doi.org/{}", doi_path(doi))
}

pub fn host_of(u: &str) -> String {
    Url::parse(u)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default()
}

/// Last two labels of a host ("www.nature.com" -> "nature.com").
pub fn site_of(u: &str) -> String {
    let h = host_of(u);
    let parts: Vec<&str> = h.split('.').collect();
    if parts.len() >= 3 && matches!(parts[parts.len() - 2], "ac" | "co" | "com" | "edu" | "gov" | "org") && parts[parts.len() - 1].len() == 2 {
        parts[parts.len() - 3..].join(".")
    } else if parts.len() >= 2 {
        parts[parts.len() - 2..].join(".")
    } else {
        h
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn crossref_gets_contact() {
        set_contact(Some("someone@example.org"));
        assert_eq!(with_contact("https://api.crossref.org/works?rows=1"), "https://api.crossref.org/works?rows=1&mailto=someone%40example%2Eorg");
        assert_eq!(with_contact("https://api.crossref.org/works/10.1/x"), "https://api.crossref.org/works/10.1/x?mailto=someone%40example%2Eorg");
        assert_eq!(with_contact("https://api.openalex.org/works"), "https://api.openalex.org/works");
    }

    use super::*;

    #[test]
    fn citations_keep_identity() {
        assert_eq!(
            citable_url("https://journals.plos.org/plosmedicine/article?id=10.1371/journal.pmed.0020124#abstract0"),
            "https://journals.plos.org/plosmedicine/article?id=10.1371%2Fjournal.pmed.0020124"
        );
        assert_eq!(citable_url("https://openreview.net/forum?id=abc123&utm_source=x"), "https://openreview.net/forum?id=abc123");
        assert_eq!(citable_url("https://cdn.example/a.pdf?X-Amz-Signature=1&Expires=2"), "https://cdn.example/a.pdf");
        assert_eq!(doi_link("10.1016/S0140-6736(97)11096-0"), "https://doi.org/10.1016/S0140-6736(97)11096-0");
        assert_eq!(doi_link("10.1002/(SICI)1097-0258(19980430)17:8<857::AID-SIM777>3.0.CO;2-E"),
            "https://doi.org/10.1002/(SICI)1097-0258(19980430)17:8%3C857::AID-SIM777%3E3.0.CO%3B2-E");
        assert_eq!(site_of("https://www.nature.com/x"), "nature.com");
        assert_eq!(site_of("https://www.ox.ac.uk/x"), "ox.ac.uk");
        assert!(check_url("http://x.org").is_err());
    }

    #[test]
    fn base64_round_trip() {
        assert_eq!(b64_encode(b"user:secret"), "dXNlcjpzZWNyZXQ=");
        assert_eq!(b64_decode("aGVs\nbG8=").unwrap(), b"hello");
        for s in ["", "a", "ab", "abc", "abcd"] {
            assert_eq!(b64_decode(&b64_encode(s.as_bytes())).unwrap(), s.as_bytes());
        }
    }

    #[test]
    fn cookie_scope() {
        let dir = std::env::temp_dir().join(format!("onp-ck-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("c.txt");
        std::fs::write(&p, ".example.edu\tTRUE\t/\tTRUE\t0\tsession\ttest\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let jar = Jar::load(p.to_str().unwrap(), &["lib.example.edu".into()]).unwrap();
        assert_eq!(jar.header(&Url::parse("https://lib.example.edu/p").unwrap()).as_deref(), Some("session=test"));
        assert_eq!(jar.header(&Url::parse("https://other.example.edu/p").unwrap()), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
