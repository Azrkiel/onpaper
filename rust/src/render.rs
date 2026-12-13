//! Optional JavaScript rendering. Nothing here runs unless asked for, or a
//! renderer is installed: a local Obscura or Lightpanda binary, or Firecrawl's
//! hosted fetcher behind an explicit flag and the FIRECRAWL_API_KEY
//! environment variable. Local renderers send onpaper's User-Agent (Lightpanda
//! adds it to its own), and Lightpanda's telemetry is switched off.

use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::json;

use crate::extract::run_with_timeout;
use crate::net::{check_url, miss, Client, Miss, MAX_BYTES, R};

#[derive(Default, Clone, Debug)]
pub enum Engine {
    #[default]
    None,
    /// Path to a local Obscura executable.
    Obscura(String),
    /// Path to a local Lightpanda executable.
    Lightpanda(String),
    /// Firecrawl API key; the page URL is sent to Firecrawl.
    Firecrawl(String),
}

impl Engine {
    pub fn name(&self) -> &'static str {
        match self {
            Engine::None => "none",
            Engine::Obscura(_) => "Obscura (local)",
            Engine::Lightpanda(_) => "Lightpanda (local)",
            Engine::Firecrawl(_) => "Firecrawl (third-party fetch)",
        }
    }

    /// `--render obscura|lightpanda|firecrawl|none`, plus the Python-compatible
    /// `--obscura PATH`. Lightpanda is found through ONPAPER_LIGHTPANDA or PATH.
    pub fn from_flags(render: Option<&str>, obscura: Option<&str>) -> R<Engine> {
        let lightpanda = || std::env::var("ONPAPER_LIGHTPANDA").ok().filter(|p| !p.trim().is_empty()).or_else(|| which("lightpanda"));
        match render.map(|s| s.to_lowercase()).as_deref() {
            Some("none") => Ok(Engine::None),
            Some("firecrawl") => match std::env::var("FIRECRAWL_API_KEY") {
                Ok(k) if !k.trim().is_empty() => Ok(Engine::Firecrawl(k.trim().to_string())),
                _ => miss("--render firecrawl needs FIRECRAWL_API_KEY in the environment"),
            },
            Some("obscura") => match obscura.map(String::from).or_else(|| which("obscura")) {
                Some(p) => Ok(Engine::Obscura(p)),
                None => miss("--render obscura: no obscura executable found (use --obscura PATH)"),
            },
            Some("lightpanda") => match lightpanda() {
                Some(p) => Ok(Engine::Lightpanda(p)),
                None => miss("--render lightpanda: no lightpanda executable found (put it on PATH or set ONPAPER_LIGHTPANDA)"),
            },
            Some(other) => miss(format!("unknown renderer {other}; use lightpanda, obscura, firecrawl or none")),
            None => Ok(obscura
                .map(String::from)
                .or_else(|| which("obscura"))
                .map(Engine::Obscura)
                .or_else(|| lightpanda().map(Engine::Lightpanda))
                .unwrap_or_default()),
        }
    }
}

pub fn which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file()).map(|p| p.to_string_lossy().into_owned())
}

pub fn render(c: &Client, url: &str, engine: &Engine) -> R<Vec<u8>> {
    check_url(url)?;
    match engine {
        Engine::None => miss("no renderer configured"),
        Engine::Obscura(bin) => {
            let dir = std::env::temp_dir().join(format!("onpaper-render-{}-{}", std::process::id(), crate::text::now_iso().replace(':', "")));
            std::fs::create_dir_all(&dir).map_err(|e| Miss(e.to_string()))?;
            let out = dir.join("page.html");
            let mut cmd = Command::new(bin);
            cmd.args(["fetch", url, "--timeout", "15", "--dump", "html", "--user-agent", crate::net::UA, "--output"])
                .arg(&out)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let ok = run_with_timeout(&mut cmd, Duration::from_secs(25));
            let data = std::fs::read(&out).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&dir);
            match ok {
                Ok(true) if !data.is_empty() && data.len() as u64 <= MAX_BYTES => Ok(data),
                Ok(_) => miss("renderer produced no page"),
                Err(e) => Err(e),
            }
        }
        Engine::Lightpanda(bin) => {
            let dir = std::env::temp_dir().join(format!("onpaper-render-{}-{}", std::process::id(), crate::text::now_iso().replace(':', "")));
            std::fs::create_dir_all(&dir).map_err(|e| Miss(e.to_string()))?;
            let out = dir.join("page.html");
            let file = std::fs::File::create(&out).map_err(|e| Miss(e.to_string()))?;
            let mut cmd = Command::new(bin);
            cmd.args(["fetch", "--dump", "html", "--wait-until", "networkidle", "--wait-ms", "10000", "--terminate-ms", "20000"])
                .args(["--user-agent-suffix", crate::net::UA])
                .env("LIGHTPANDA_DISABLE_TELEMETRY", "true");
            // Lightpanda reads no proxy or CA settings from the environment.
            if let Some(p) = ["HTTPS_PROXY", "https_proxy"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())) {
                cmd.args(["--http-proxy", &p]);
            }
            if let Some(ca) = std::env::var("SSL_CERT_FILE").ok().filter(|v| !v.is_empty()) {
                cmd.args(["--ca-cert", &ca]);
            }
            cmd.arg(url).stdin(Stdio::null()).stdout(Stdio::from(file)).stderr(Stdio::null());
            let ok = run_with_timeout(&mut cmd, Duration::from_secs(30));
            let data = std::fs::read(&out).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&dir);
            match ok {
                Ok(true) if !data.is_empty() && data.len() as u64 <= MAX_BYTES => Ok(data),
                Ok(_) => miss("renderer produced no page"),
                Err(e) => Err(e),
            }
        }
        Engine::Firecrawl(key) => {
            let v = c.post_json(
                "https://api.firecrawl.dev/v2/scrape",
                key,
                &json!({"url": url, "formats": ["rawHtml"], "onlyMainContent": false, "timeout": 30000}),
            )?;
            if v["success"].as_bool() == Some(false) {
                return miss(format!("Firecrawl: {}", v["error"].as_str().unwrap_or("failed")));
            }
            let html = v["data"]["rawHtml"].as_str().or(v["data"]["html"].as_str()).unwrap_or("");
            if html.is_empty() {
                return miss("Firecrawl returned no HTML");
            }
            Ok(html.as_bytes().to_vec())
        }
    }
}
