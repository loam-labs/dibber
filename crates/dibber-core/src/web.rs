//! Web research with nothing to set up: no API keys, no accounts, no
//! self-hosted search server.
//!
//! - **Search** asks public, keyless result pages in turn (DuckDuckGo HTML,
//!   DuckDuckGo Lite, Bing) and takes the first that gives results. If all
//!   refuse (rate limits, bot checks), the agent is told so plainly: Dibber
//!   doesn't try to get around a site that says no.
//! - **Fetch** downloads a page and keeps its readable part as markdown
//!   (a Readability port), rendering it in the browser first if the page is
//!   built by scripts.
//! - Answers are cached on disk (`~/.dibber/cache/web/`) and requests to each
//!   search engine are spaced out, so parallel agents asking the same
//!   questions stay fast and don't get rate-limited.
//!
//! The tools themselves (`web_search`, `fetch_url`) are in `tools/web.rs`.

use std::collections::HashMap;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use dom_smoothie::dom_query::{Document, Selection};
use dom_smoothie::{Config as ReadConfig, Readability, TextMode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::{Preview as PreviewConfig, WebConfig, dibber_home};

/// A common desktop browser. Says nothing about the user.
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const TIMEOUT: Duration = Duration::from_secs(15);
/// Least time between two requests to the same search engine (all agents).
const ENGINE_GAP: Duration = Duration::from_millis(1100);
/// How long a cached search stays fresh.
pub const SEARCH_TTL: Duration = Duration::from_secs(24 * 3600);
/// How long a cached page stays fresh.
pub const PAGE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
/// Extracted text shorter than this from a page with scripts: render it in the browser.
const THIN_PAGE: usize = 500;
const MAX_REDIRECTS: usize = 5;

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// One search result.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// Results, and which engine gave them.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Found {
    pub engine: String,
    pub hits: Vec<Hit>,
}

/// The keyless engines, in the order they're tried.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Engine {
    DuckDuckGo,
    DuckDuckGoLite,
    Bing,
}

impl Engine {
    pub const ALL: [Engine; 3] = [Engine::DuckDuckGo, Engine::DuckDuckGoLite, Engine::Bing];

    /// The engine's name, for logs.
    pub fn name(self) -> &'static str {
        match self {
            Engine::DuckDuckGo => "duckduckgo",
            Engine::DuckDuckGoLite => "duckduckgo-lite",
            Engine::Bing => "bing",
        }
    }

    /// The results page for `query`, as HTML.
    fn request(self, query: &str) -> Result<String> {
        throttle(self.name());
        let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).user_agent(USER_AGENT).build();
        let resp = match self {
            Engine::DuckDuckGo => agent
                .post("https://html.duckduckgo.com/html/")
                .set("Referer", "https://html.duckduckgo.com/")
                .send_form(&[("q", query)]),
            Engine::DuckDuckGoLite => agent
                .post("https://lite.duckduckgo.com/lite/")
                .set("Referer", "https://lite.duckduckgo.com/")
                .send_form(&[("q", query)]),
            Engine::Bing => agent
                .get("https://www.bing.com/search")
                .query("q", query)
                .query("setlang", "en")
                .set("Accept-Language", "en-US,en;q=0.9")
                .call(),
        };
        let resp = resp.map_err(|e| match e {
            ureq::Error::Status(code, _) => anyhow::anyhow!("{} answered HTTP {code}", self.name()),
            e => anyhow::anyhow!("{}: {e}", self.name()),
        })?;
        Ok(resp.into_string()?)
    }

    /// Results from a results page. Ads and the engine's own links are left out.
    pub fn parse(self, html: &str) -> Vec<Hit> {
        let doc = Document::from(html);
        let mut hits = vec![];
        match self {
            Engine::DuckDuckGo => {
                for r in doc.select("div.result").iter() {
                    let a = r.select("a.result__a").first();
                    push_hit(&mut hits, &a, &text(&r.select(".result__snippet").first()));
                }
            }
            Engine::DuckDuckGoLite => {
                // A table: a row with the link, then a row with its snippet.
                let mut kept = false;
                for row in doc.select("tr").iter() {
                    let a = row.select("a.result-link").first();
                    if a.exists() {
                        kept = push_hit(&mut hits, &a, "");
                    } else if kept && let Some(last) = hits.last_mut() {
                        let snippet = text(&row.select("td.result-snippet").first());
                        if last.snippet.is_empty() && !snippet.is_empty() {
                            last.snippet = snippet;
                        }
                    }
                }
            }
            Engine::Bing => {
                for r in doc.select("li.b_algo").iter() {
                    let a = r.select("h2 a").first();
                    let mut p = r.select(".b_caption p").first();
                    if !p.exists() {
                        p = r.select("p").first();
                    }
                    let snippet = text(&p);
                    let snippet = snippet.trim_end_matches("Read more").trim_end_matches(['…', '\u{fffd}', ' ']);
                    push_hit(&mut hits, &a, snippet);
                }
            }
        }
        hits
    }
}

/// Add the link `a` as a hit, unless it's an ad, a link back to the engine
/// or a repeat. Returns whether it was added.
fn push_hit(hits: &mut Vec<Hit>, a: &Selection, snippet: &str) -> bool {
    let Some(url) = a.attr("href").and_then(|h| result_url(&h)) else { return false };
    let title = text(a);
    if title.is_empty() || hits.iter().any(|h| h.url == url) {
        return false;
    }
    hits.push(Hit { title, url, snippet: snippet.to_string() });
    true
}

/// The real destination of a result link: engines often wrap it in a
/// redirect (DuckDuckGo `/l/?uddg=`, Bing `/ck/a?u=a1<base64>`).
fn result_url(href: &str) -> Option<String> {
    let url = Url::parse(href).or_else(|_| Url::parse("https://duckduckgo.com/")?.join(href)).ok()?;
    let host = url.host_str().unwrap_or("").to_string();
    let param = |k: &str| url.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned());
    let real = if host.ends_with("duckduckgo.com") {
        param("uddg")? // anything else on DuckDuckGo (ads go through /y.js) is skipped
    } else if host.ends_with("bing.com") {
        let u = param("u")?;
        let b64 = u.strip_prefix("a1")?.trim_end_matches('=');
        String::from_utf8(base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b64).ok()?).ok()?
    } else {
        url.to_string()
    };
    let real = Url::parse(&real).ok()?;
    let host = real.host_str()?;
    let engine_page = ["duckduckgo.com", "bing.com", "microsoft.com/bing"].iter().any(|e| host.ends_with(e));
    (matches!(real.scheme(), "http" | "https") && !engine_page).then(|| real.to_string())
}

/// The results that share a word with the query. An engine that is out of its
/// depth answers with popular pages (a search for a package once gave "Root
/// beer"), and an agent can't always tell. Searches in a script without spaces
/// between words are left alone: there is no word to compare.
fn related(query: &str, mut hits: Vec<Hit>) -> Vec<Hit> {
    let query = query.to_lowercase();
    let words: Vec<&str> =
        query.split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2 && !COMMON.contains(w)).collect();
    if words.is_empty() || !query.is_ascii() {
        return hits;
    }
    hits.retain(|h| {
        let text = format!("{} {} {}", h.title, h.url, h.snippet).to_lowercase();
        words.iter().any(|w| text.contains(w))
    });
    hits
}

/// Words that say nothing about what a search is for.
const COMMON: [&str; 16] = [
    "the", "and", "for", "with", "how", "what", "from", "latest", "version", "current", "stable", "release", "new",
    "best", "use", "using",
];

/// An element's text with whitespace collapsed.
fn text(s: &Selection) -> String {
    s.text().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One way to get results, for `first_found`.
pub type Attempt<'a> = (&'a str, Box<dyn FnOnce() -> Result<Vec<Hit>> + 'a>);

/// Try each source in turn; the first with any results wins. An engine
/// that errors or comes back empty (blocked, a captcha) passes to the next.
pub fn first_found(attempts: Vec<Attempt<'_>>, max: usize) -> Result<Found> {
    let mut misses = vec![];
    for (engine, attempt) in attempts {
        match attempt() {
            Ok(hits) if !hits.is_empty() => {
                return Ok(Found { engine: engine.to_string(), hits: hits.into_iter().take(max).collect() });
            }
            Ok(_) => misses.push(format!("{engine}: no results")),
            Err(e) => misses.push(format!("{engine}: {e:#}")),
        }
    }
    bail!("no search engine gave results ({})", misses.join("; "))
}

/// Space out requests to one engine across every agent in this process.
fn throttle(engine: &str) {
    static LAST: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let wait = {
        let mut last = LAST.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let slot = last.get(engine).map_or(now, |t| (*t + ENGINE_GAP).max(now));
        last.insert(engine.to_string(), slot);
        slot - now
    };
    std::thread::sleep(wait);
}

// ---------------------------------------------------------------------------
// Fetch
// ---------------------------------------------------------------------------

/// A page's readable content.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Page {
    /// Where it ended up, after redirects.
    pub url: String,
    pub title: String,
    /// Markdown (HTML pages) or the text as served.
    pub text: String,
    /// `YYYY-MM-DD`.
    pub fetched: String,
    /// Built by scripts, so read from the browser.
    #[serde(default)]
    pub rendered: bool,
}

/// Download `url` and keep what a reader would read. `render` gets a page's
/// HTML from a real browser, for pages built by scripts.
pub fn fetch(url: &str, render: &dyn Fn(&str) -> Result<String>) -> Result<Page> {
    let url = direct_url(url)?;
    let (final_url, content_type, body) = get_public(&url)?;
    let mut page = to_page(&final_url, &content_type, &body)?;
    if content_type.contains("html") && page.text.len() < THIN_PAGE && body.contains("<script") {
        // Built by scripts: worth asking a real browser.
        if let Ok(html) = render(&final_url) {
            let rendered = to_page(&final_url, "text/html", &html)?;
            if rendered.text.len() > page.text.len() {
                page = Page { rendered: true, ..rendered };
            }
        }
    }
    Ok(page)
}

/// Check the URL, and take shortcuts to the plain file where there is one.
fn direct_url(raw: &str) -> Result<Url> {
    let mut url = Url::parse(raw.trim()).with_context(|| format!("not a URL: {raw:?} (give a full https:// URL)"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("only http and https pages can be fetched (use read_file for project files)");
    }
    // github.com/<owner>/<repo>/blob/<ref>/<path> -> the raw file.
    if url.host_str() == Some("github.com") {
        let parts: Vec<String> = url.path_segments().map(|s| s.map(str::to_string).collect()).unwrap_or_default();
        if parts.len() > 4 && parts[2] == "blob" {
            let raw = format!("https://raw.githubusercontent.com/{}/{}/{}", parts[0], parts[1], parts[3..].join("/"));
            url = Url::parse(&raw)?;
        }
    }
    Ok(crate::registry::api_url(&url).unwrap_or(url))
}

/// GET a public page, following redirects only to other public hosts.
/// Returns (final URL, content type, body).
fn get_public(url: &Url) -> Result<(String, String, String)> {
    let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).user_agent(USER_AGENT).redirects(0).build();
    let mut url = url.clone();
    for _ in 0..=MAX_REDIRECTS {
        check_public(&url)?;
        let resp = match agent
            .get(url.as_str())
            .set("Accept", "text/html,application/xhtml+xml,text/markdown,text/plain;q=0.9,*/*;q=0.8")
            .set("Accept-Language", "en-US,en;q=0.9")
            .call()
        {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => bail!("{url} answered HTTP {code}"),
            Err(e) => bail!("couldn't fetch {url}: {e}"),
        };
        if (300..400).contains(&resp.status()) {
            let to = resp.header("Location").with_context(|| format!("{url} redirected nowhere"))?;
            url = url.join(to)?;
            continue;
        }
        let content_type = resp.content_type().to_lowercase();
        return Ok((url.to_string(), content_type, resp.into_string()?));
    }
    bail!("too many redirects from {url}")
}

/// Refuse pages on this machine or the local network: `check_page` is for
/// the project's own app, and agents have no business elsewhere inside.
fn check_public(url: &Url) -> Result<()> {
    let host = url.host_str().context("URL has no host")?;
    let port = url.port_or_known_default().unwrap_or(443);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<IpAddr> =
        (host, port).to_socket_addrs().with_context(|| format!("couldn't find {host}"))?.map(|a| a.ip()).collect();
    if host.eq_ignore_ascii_case("localhost") || addrs.is_empty() || addrs.iter().any(|ip| !is_public(*ip)) {
        bail!(
            "{host} is on this machine or the local network; fetch_url only reads public web pages (use check_page for the project's app)"
        );
    }
    Ok(())
}

/// Is this a public address (not private, loopback or link-local)?
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT
                || a == 0)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback() || v6.is_unspecified() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80)
        }
    }
}

/// Turn a response body into a page.
fn to_page(url: &str, content_type: &str, body: &str) -> Result<Page> {
    let fetched = chrono::Utc::now().format("%Y-%m-%d").to_string();
    if content_type.contains("pdf") || body.starts_with("%PDF") {
        bail!("{url} is a PDF, which fetch_url can't read yet; look for an HTML version of it");
    }
    let is_html = content_type.contains("html") || (content_type.is_empty() && body.trim_start().starts_with('<'));
    if is_html {
        let (title, text) = readable(body, url);
        return Ok(Page { url: url.into(), title, text, fetched, rendered: false });
    }
    let textual = content_type.is_empty()
        || content_type.starts_with("text/")
        || ["json", "xml", "javascript", "yaml", "toml"].iter().any(|t| content_type.contains(t));
    if !textual {
        bail!("{url} is {content_type}, not a page fetch_url can read");
    }
    let text = crate::registry::facts(url, body).unwrap_or_else(|| body.to_string());
    Ok(Page { url: url.into(), title: String::new(), text, fetched, rendered: false })
}

/// (title, markdown) of a page's main content; all of its text if
/// Readability finds no article (link lists, app shells).
pub fn readable(html: &str, url: &str) -> (String, String) {
    let cfg = ReadConfig { text_mode: TextMode::Markdown, ..ReadConfig::default() };
    if let Ok(article) = Readability::new(html, Some(url), Some(cfg)).and_then(|mut r| r.parse()) {
        let text = article.text_content.trim().to_string();
        if !text.is_empty() {
            return (article.title.trim().to_string(), text);
        }
    }
    let doc = Document::from(html);
    doc.select("script, style, noscript, svg").remove();
    let title = text(&doc.select("title").first());
    let body: Vec<String> = doc
        .select("body")
        .text()
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect();
    (title, body.join("\n"))
}

/// Part `page` (from 1) of `text`, cut at paragraph breaks into parts of
/// about `size` chars. Returns (part, number of parts).
pub fn part(text: &str, page: usize, size: usize) -> (String, usize) {
    let mut parts: Vec<String> = vec![String::new()];
    for para in text.split("\n\n") {
        let cur = parts.last_mut().unwrap();
        if !cur.is_empty() && cur.len() + para.len() > size {
            parts.push(String::new());
        }
        let cur = parts.last_mut().unwrap();
        if !cur.is_empty() {
            cur.push_str("\n\n");
        }
        // A paragraph bigger than a part on its own: hard-cut it.
        let mut rest = para;
        while rest.len() > size {
            let mut cut = size;
            while !rest.is_char_boundary(cut) {
                cut -= 1;
            }
            let cur = parts.last_mut().unwrap();
            cur.push_str(&rest[..cut]);
            parts.push(String::new());
            rest = &rest[cut..];
        }
        parts.last_mut().unwrap().push_str(rest);
    }
    parts.retain(|p| !p.trim().is_empty());
    let total = parts.len().max(1);
    let n = page.clamp(1, total);
    (parts.into_iter().nth(n - 1).unwrap_or_default(), total)
}

/// The paragraphs of `text` that mention `phrase` (any case), up to `max` chars.
pub fn find(text: &str, phrase: &str, max: usize) -> Vec<String> {
    let needle = phrase.trim().to_lowercase();
    let mut out = vec![];
    let mut used = 0;
    for para in text.split("\n\n").map(str::trim).filter(|p| p.to_lowercase().contains(&needle)) {
        if used + para.len() > max && !out.is_empty() {
            break;
        }
        used += para.len();
        out.push(para.to_string());
    }
    out
}

// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

/// Answers on disk, shared by every run and project.
#[derive(Clone, Debug)]
pub struct Cache {
    dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Entry<T> {
    /// Seconds since the epoch.
    at: u64,
    key: String,
    value: T,
}

impl Cache {
    /// A cache stored in `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The cache folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{:016x}.json", fnv1a(key.as_bytes())))
    }

    /// The value stored under `key`, if younger than `ttl`.
    pub fn get<T: DeserializeOwned>(&self, key: &str, ttl: Duration) -> Option<T> {
        let entry: Entry<T> = serde_json::from_str(&std::fs::read_to_string(self.file(key)).ok()?).ok()?;
        (entry.key == key && now_secs().saturating_sub(entry.at) < ttl.as_secs()).then_some(entry.value)
    }

    /// Store `value`. Written whole and then moved into place, so agents
    /// reading at the same time never see half a file. Failures are ignored:
    /// the cache is only a speed-up.
    pub fn put<T: Serialize>(&self, key: &str, value: &T) {
        let entry = Entry { at: now_secs(), key: key.to_string(), value };
        let Ok(json) = serde_json::to_string(&entry) else { return };
        let file = self.file(key);
        let tmp = file.with_extension(
            format!("{}-{:?}.tmp", std::process::id(), std::thread::current().id()).replace(['(', ')'], ""),
        );
        if std::fs::create_dir_all(&self.dir).is_ok()
            && std::fs::write(&tmp, json).is_ok()
            && std::fs::rename(&tmp, &file).is_err()
        {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// A small stable hash for cache file names (std's hasher may change between versions).
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

// ---------------------------------------------------------------------------
// One run's web use
// ---------------------------------------------------------------------------

/// What one agent run has used of the web: its budget, the pages it read
/// (they go in its work log) and its browser, if it needed one.
pub struct WebRun {
    pub cache: Cache,
    pub max_searches: u32,
    pub max_fetches: u32,
    searches: AtomicU32,
    fetches: AtomicU32,
    sources: Mutex<Vec<String>>,
    /// Chrome/Edge path from `[preview] browser` (empty = find one).
    browser_path: String,
    browser: Mutex<Option<crate::browser::Session>>,
}

impl Default for WebRun {
    fn default() -> Self {
        Self::new(&WebConfig::default(), "")
    }
}

impl WebRun {
    /// Web tools with these limits, using the browser at `browser_path` as a fallback.
    pub fn new(cfg: &WebConfig, browser_path: &str) -> Self {
        Self {
            cache: Cache::new(dibber_home().join("cache").join("web")),
            max_searches: cfg.max_searches,
            max_fetches: cfg.max_fetches,
            searches: AtomicU32::new(0),
            fetches: AtomicU32::new(0),
            sources: Mutex::new(vec![]),
            browser_path: browser_path.to_string(),
            browser: Mutex::new(None),
        }
    }

    /// Count a search; false once the run's budget is used up.
    pub fn take_search(&self) -> bool {
        self.searches.fetch_add(1, Ordering::Relaxed) < self.max_searches
    }

    /// Count a fetch; false once the run's budget is used up.
    pub fn take_fetch(&self) -> bool {
        self.fetches.fetch_add(1, Ordering::Relaxed) < self.max_fetches
    }

    /// Note a page the agent read.
    pub fn read(&self, url: &str) {
        let mut sources = self.sources.lock().unwrap_or_else(|e| e.into_inner());
        if !sources.iter().any(|s| s == url) {
            sources.push(url.to_string());
        }
    }

    /// Pages read this run, in order.
    pub fn sources(&self) -> Vec<String> {
        self.sources.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Search the web (cached), trying each keyless engine and then the browser.
    pub fn search(&self, query: &str, max: usize, cancel: &dyn Fn() -> bool) -> Result<(Found, bool)> {
        let key = format!("search\0{max}\0{}", query.trim().to_lowercase());
        if let Some(found) = self.cache.get::<Found>(&key, SEARCH_TTL) {
            return Ok((found, true));
        }
        let mut attempts: Vec<Attempt> = vec![];
        for engine in Engine::ALL {
            attempts.push((
                engine.name(),
                Box::new(move || {
                    if cancel() {
                        bail!("stopped");
                    }
                    let hits = engine.parse(&engine.request(query)?);
                    let found = hits.len();
                    let hits = related(query, hits);
                    if hits.is_empty() && found > 0 {
                        bail!("its {found} results had nothing to do with the search");
                    }
                    Ok(hits)
                }),
            ));
        }
        let found = first_found(attempts, max)?;
        self.cache.put(&key, &found);
        Ok((found, false))
    }

    /// Fetch a page (cached).
    pub fn fetch(&self, url: &str) -> Result<(Page, bool)> {
        let key = format!("page\0{}", url.trim());
        if let Some(page) = self.cache.get::<Page>(&key, PAGE_TTL) {
            return Ok((page, true));
        }
        let page = fetch(url, &|u| self.render(u))?;
        self.cache.put(&key, &page);
        Ok((page, false))
    }

    /// A page's HTML after its scripts ran, in this run's browser (started on first use).
    fn render(&self, url: &str) -> Result<String> {
        let mut guard = self.browser.lock().map_err(|_| anyhow::anyhow!("the browser crashed earlier in this run"))?;
        if guard.is_none() {
            let cfg = PreviewConfig { browser: self.browser_path.clone(), ..PreviewConfig::default() };
            *guard = Some(crate::browser::Session::launch(&cfg, None, &std::env::temp_dir())?);
        }
        let session = guard.as_ref().unwrap();
        let html = session.rendered_html(url);
        if session.is_gone() {
            *guard = None; // the next page starts a fresh one
        }
        html
    }

    /// Close the browser, if this run started one.
    pub fn close(&self) {
        let session = self.browser.lock().map(|mut b| b.take());
        drop(session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DDG: &str = include_str!("../tests/fixtures/web/ddg.html");
    const LITE: &str = include_str!("../tests/fixtures/web/ddg-lite.html");
    const BING: &str = include_str!("../tests/fixtures/web/bing.html");
    const ARTICLE: &str = include_str!("../tests/fixtures/web/article.html");

    #[test]
    fn parses_each_engine() {
        for (engine, html) in [(Engine::DuckDuckGo, DDG), (Engine::DuckDuckGoLite, LITE), (Engine::Bing, BING)] {
            let hits = engine.parse(html);
            assert!(hits.len() >= 5, "{engine:?}: {hits:#?}");
            let first = &hits[0];
            assert_eq!(first.url, "https://docs.rs/serde_json/latest/serde_json/", "{engine:?}");
            assert!(first.title.contains("serde_json"), "{engine:?}: {first:?}");
            assert!(first.snippet.contains("JSON"), "{engine:?}: {first:?}");
            assert!(
                hits.iter().all(|h| !h.url.contains("duckduckgo.com") && !h.url.contains("bing.com")),
                "{engine:?}"
            );
        }
    }

    #[test]
    fn unwraps_redirect_links() {
        assert_eq!(
            result_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fserde.rs%2F&rut=abc").as_deref(),
            Some("https://serde.rs/")
        );
        assert_eq!(
            result_url("https://www.bing.com/ck/a?!&&p=x&u=a1aHR0cHM6Ly9kb2NzLnJzL3NlcmRlX2pzb24vbGF0ZXN0L3NlcmRlX2pzb24v&ntb=1")
                .as_deref(),
            Some("https://docs.rs/serde_json/latest/serde_json/")
        );
        assert_eq!(result_url("https://duckduckgo.com/y.js?ad_domain=x"), None, "ads are skipped");
        assert_eq!(result_url("javascript:void(0)"), None);
    }

    #[test]
    fn blocked_pages_have_no_results() {
        let captcha = "<html><body><div class=\"anomaly-modal__title\">Unfortunately, bots use DuckDuckGo too.</div></body></html>";
        for engine in Engine::ALL {
            assert!(engine.parse(captcha).is_empty());
        }
    }

    #[test]
    fn falls_through_to_the_first_engine_with_results() {
        let hit = || Hit { title: "t".into(), url: "https://a.example/".into(), snippet: String::new() };
        let found = first_found(
            vec![
                ("down", Box::new(|| bail!("HTTP 403"))),
                ("empty", Box::new(|| Ok(vec![]))),
                ("works", Box::new(move || Ok(vec![hit(), hit(), hit()]))),
                ("never", Box::new(|| panic!("not tried once one worked"))),
            ],
            2,
        )
        .unwrap();
        assert_eq!((found.engine.as_str(), found.hits.len()), ("works", 2));

        let err = first_found(vec![("down", Box::new(|| bail!("HTTP 403"))), ("empty", Box::new(|| Ok(vec![])))], 5)
            .unwrap_err()
            .to_string();
        assert!(err.contains("down: HTTP 403") && err.contains("empty: no results"), "{err}");
    }

    #[test]
    fn results_that_share_no_word_with_the_search_are_dropped() {
        let hit = |title: &str, url: &str| Hit { title: title.into(), url: url.into(), snippet: String::new() };
        let hits = || {
            vec![
                hit("Root beer", "https://en.wikipedia.org/wiki/Root_beer"),
                hit("Getting started", "https://vitest.dev/guide/"),
                hit("The latest version of everything", "https://news.example/"),
            ]
        };
        let kept = related("vitest latest version", hits());
        assert_eq!(kept.iter().map(|h| h.title.as_str()).collect::<Vec<_>>(), ["Getting started"]);
        assert!(
            related("@vitejs/plugin-react", vec![hit("At sign", "https://en.wikipedia.org/wiki/At_sign")]).is_empty()
        );
        assert_eq!(related("最新の安定版", hits()).len(), 3, "no words to compare");
        assert_eq!(related("latest version", hits()).len(), 3, "nothing specific was asked");
    }

    #[test]
    fn cache_hits_and_expires() {
        let dir = std::env::temp_dir().join(format!("dibber-webcache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Cache::new(&dir);
        assert_eq!(cache.get::<String>("k", SEARCH_TTL), None);
        cache.put("k", &"v".to_string());
        assert_eq!(cache.get::<String>("k", SEARCH_TTL).as_deref(), Some("v"));
        assert_eq!(cache.get::<String>("k", Duration::ZERO), None, "expired");
        assert_eq!(cache.get::<String>("other", SEARCH_TTL), None);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temp files left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_an_article_as_markdown() {
        let (title, text) = readable(ARTICLE, "https://example.com/guide");
        assert_eq!(title, "Migrating to Widgets 3");
        assert!(text.contains("Widgets 3 renames `spin()` to `rotate()`"), "{text}");
        assert!(text.contains("# ") || text.contains("## "), "headings kept: {text}");
        assert!(!text.contains("Subscribe to our newsletter"), "boilerplate dropped: {text}");
        assert!(!text.contains("trackPageView"), "no scripts: {text}");
    }

    #[test]
    fn pages_and_finds() {
        let text = (1..=30).map(|i| format!("Paragraph {i} {}", "x".repeat(90))).collect::<Vec<_>>().join("\n\n");
        let (first, total) = part(&text, 1, 1000);
        assert!(total >= 3 && first.starts_with("Paragraph 1 ") && first.len() <= 1000, "{total}");
        let (last, _) = part(&text, 99, 1000);
        assert!(last.contains("Paragraph 30 "), "past the end = last part");
        let (all, n) = part(&text, 1, 1_000_000);
        assert_eq!((all, n), (text.clone(), 1));
        let (_, n) = part(&"y".repeat(2500), 1, 1000);
        assert_eq!(n, 3, "huge paragraphs are cut");

        assert_eq!(find(&text, "PARAGRAPH 7 ", 10_000).len(), 1);
        assert_eq!(find(&text, "paragraph 1", 250).len(), 2, "stops at the size limit");
        assert!(find(&text, "nowhere", 10_000).is_empty());
    }

    #[test]
    fn only_public_pages() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.0.10",
            "172.16.5.5",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["93.184.216.34", "2606:4700::1111"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for url in ["http://localhost:3000/", "http://127.0.0.1/", "http://[::1]/"] {
            let err = check_public(&Url::parse(url).unwrap()).unwrap_err().to_string();
            assert!(err.contains("local network"), "{url}: {err}");
        }
        assert!(direct_url("file:///etc/passwd").is_err());
        assert!(direct_url("not a url").is_err());
    }

    #[test]
    fn github_files_are_read_raw() {
        assert_eq!(
            direct_url("https://github.com/serde-rs/json/blob/master/README.md").unwrap().as_str(),
            "https://raw.githubusercontent.com/serde-rs/json/master/README.md"
        );
        assert_eq!(
            direct_url("https://github.com/serde-rs/json").unwrap().as_str(),
            "https://github.com/serde-rs/json"
        );
    }

    #[test]
    fn plain_text_passes_through_and_binaries_are_refused() {
        let p = to_page("https://x.example/a.md", "text/markdown", "# Hi\n\nThere").unwrap();
        assert_eq!(p.text, "# Hi\n\nThere");
        assert!(
            to_page("https://x.example/a.pdf", "application/pdf", "%PDF-1.7").unwrap_err().to_string().contains("PDF")
        );
        assert!(to_page("https://x.example/a.png", "image/png", "\u{89}PNG").is_err());
    }

    #[test]
    fn budget_runs_out() {
        let run = WebRun::new(&WebConfig { max_searches: 2, max_fetches: 1, ..WebConfig::default() }, "");
        assert!(run.take_search() && run.take_search() && !run.take_search());
        assert!(run.take_fetch() && !run.take_fetch());
        run.read("https://a.example/");
        run.read("https://a.example/");
        run.read("https://b.example/");
        assert_eq!(run.sources(), vec!["https://a.example/", "https://b.example/"]);
    }

    /// Live: each engine still answers and still parses. Run with
    /// `cargo test -p dibber-core -- --ignored web_live`.
    #[test]
    #[ignore]
    fn web_live() {
        for engine in Engine::ALL {
            let hits = engine.parse(&engine.request("serde json rust").unwrap());
            assert!(!hits.is_empty(), "{engine:?} returned no results");
            println!("{}: {} hits, first {:?}", engine.name(), hits.len(), hits[0]);
        }
        for (url, name) in [
            ("https://www.npmjs.com/package/@vitejs/plugin-react", "@vitejs/plugin-react "),
            ("https://pypi.org/project/ruff/", "ruff "),
            ("https://crates.io/crates/serde", "serde "),
        ] {
            let page = fetch(url, &|_| bail!("no browser")).unwrap();
            println!("==== {url}\n{}", page.text);
            assert!(page.text.starts_with(name) && page.text.len() < 3000, "{}", page.text);
        }
        let page = fetch("https://docs.rs/serde_json/latest/serde_json/", &|_| bail!("no browser")).unwrap();
        assert!(page.text.contains("JSON"), "{}", page.text);
    }

    /// Live: script-built pages render in the browser, and the tools read
    /// real pages. Needs Chrome or Edge.
    /// `cargo test -p dibber-core -- --ignored web_live_tools --nocapture`.
    #[test]
    #[ignore]
    fn web_live_tools() {
        use crate::tools::{ToolCtx, ToolResult, Toolbox};
        let run = WebRun { cache: Cache::new(std::env::temp_dir().join("dibber-weblive")), ..WebRun::default() };
        let html = run
            .render("data:text/html,<div id=x></div><script>document.getElementById('x').textContent='built by script'</script>")
            .unwrap();
        assert!(html.contains("built by script"), "{html}");

        let mut ctx = ToolCtx::new(std::env::temp_dir(), vec![]);
        ctx.web = std::sync::Arc::new(run);
        let tools = Toolbox::default().with(crate::tools::web::WebSearch).with(crate::tools::web::FetchUrl);
        for (name, args) in [
            ("web_search", r#"{"query":"serde_json from_str example"}"#),
            ("fetch_url", r#"{"url":"https://docs.rs/serde_json/latest/serde_json/fn.from_str.html"}"#),
            ("fetch_url", r#"{"url":"https://github.com/serde-rs/json/blob/master/README.md","find":"untyped"}"#),
        ] {
            let call = crate::llm::ToolCall { id: "1".into(), name: name.into(), arguments: args.into() };
            let ToolResult::Output(out) = tools.run(&call, &ctx) else { panic!() };
            println!("==== {name} {args}\n{}\n", crate::tools::truncate(&out, 2500));
            assert!(!out.starts_with("error"), "{out}");
        }
        assert_eq!(ctx.web.sources().len(), 2);
        ctx.close();
    }
}
