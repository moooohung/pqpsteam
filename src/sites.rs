use crate::{Status, keys_in, licenses_in, plain};
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

#[derive(Deserialize, Default, Clone)]
pub struct AccountsConfig {
    #[serde(default)]
    pub dungeonloot: Option<DungeonLootCreds>,
}

#[derive(Deserialize, Clone)]
pub struct DungeonLootCreds {
    pub username: String,
    pub password: String,
}

/// Loads optional site credentials from a CLI override or systemd `$CREDENTIALS_DIRECTORY/accounts`.
pub fn load_accounts(cli_override: Option<&Path>) -> Result<AccountsConfig> {
    let path: PathBuf = match cli_override {
        Some(p) => p.to_path_buf(),
        None => match std::env::var_os("CREDENTIALS_DIRECTORY") {
            Some(dir) => PathBuf::from(dir).join("accounts"),
            None => return Ok(AccountsConfig::default()),
        },
    };
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(AccountsConfig::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if raw.trim().is_empty() {
        return Ok(AccountsConfig::default());
    }
    let mut cfg: AccountsConfig =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    if cfg
        .dungeonloot
        .as_ref()
        .is_some_and(|c| c.username.trim().is_empty() || c.password.is_empty())
    {
        cfg.dungeonloot = None;
    }
    Ok(cfg)
}

#[derive(Clone, Debug)]
pub struct SteamAppInfo {
    pub name: String,
    pub app_type: String,
    pub is_free: bool,
    pub fullgame_appid: Option<u64>,
}

#[derive(Default)]
pub struct SteamCache {
    apps: HashMap<u64, Option<SteamAppInfo>>,
    searches: HashMap<String, Option<u64>>,
}

impl SteamCache {
    #[cfg(test)]
    pub fn knows(&mut self, appid: u64, info: SteamAppInfo) {
        self.apps.insert(appid, Some(info));
    }

    #[cfg(test)]
    pub fn knows_appdetails(&mut self, appid: u64, doc: &serde_json::Value) {
        self.apps.insert(appid, parse_steam_appdetails(doc, appid));
    }

    #[cfg(test)]
    pub fn knows_search(&mut self, term: &str, appid: Option<u64>) {
        self.searches.insert(normalize_name(term), appid);
    }

    pub fn fetch_app_info(
        &mut self,
        http: &reqwest::blocking::Client,
        appid: u64,
    ) -> Option<SteamAppInfo> {
        if let Some(cached) = self.apps.get(&appid) {
            return cached.clone();
        }
        let url =
            format!("https://store.steampowered.com/api/appdetails?appids={appid}&cc=kr&l=english");
        let parsed = http
            .get(url)
            .send()
            .ok()
            .and_then(|r| r.error_for_status().ok())
            .and_then(|r| r.json::<serde_json::Value>().ok())
            .and_then(|doc| parse_steam_appdetails(&doc, appid));
        self.apps.insert(appid, parsed.clone());
        parsed
    }

    pub fn search_base_game_appid(
        &mut self,
        http: &reqwest::blocking::Client,
        term: &str,
    ) -> Option<u64> {
        let key = normalize_name(term);
        if key.len() < 3 {
            return None;
        }
        if let Some(cached) = self.searches.get(&key) {
            return *cached;
        }
        let encoded: String = url_encode(term);
        let url = format!(
            "https://store.steampowered.com/api/storesearch/?term={encoded}&cc=kr&l=english"
        );
        let found = http
            .get(url)
            .send()
            .ok()
            .and_then(|r| r.error_for_status().ok())
            .and_then(|r| r.json::<serde_json::Value>().ok())
            .and_then(|doc| parse_storesearch_match(&doc, term));
        self.searches.insert(key, found);
        found
    }
}

pub fn parse_steam_appdetails(doc: &serde_json::Value, appid: u64) -> Option<SteamAppInfo> {
    let entry = doc.get(appid.to_string())?;
    if !entry
        .get("success")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return None;
    }
    let data = entry.get("data")?;
    let name = data
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let app_type = data
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    let is_free = data
        .get("is_free")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let fullgame = data.get("fullgame");
    let fullgame_appid = fullgame.and_then(|fg| {
        fg.get("appid").and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
    });
    Some(SteamAppInfo {
        name,
        app_type,
        is_free,
        fullgame_appid,
    })
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            b' ' => "+".to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn encode_form(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn normalize_name(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == ' ')
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn parse_storesearch_match(doc: &serde_json::Value, term: &str) -> Option<u64> {
    let target = normalize_name(term);
    let items = doc.get("items")?.as_array()?;
    for item in items.iter().take(3) {
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let norm = normalize_name(name);
        if norm == target {
            return item.get("id").and_then(|v| v.as_u64());
        }
    }
    None
}

/// Extracts candidate base-game name from DLC giveaway titles such as `EVERSPACE 2 Decal DLC Steam Key Giveaway`.
pub fn guess_base_game_name(title: &str) -> Option<String> {
    let clean = title
        .replace("(Steam)", "")
        .replace("(DLC)", "")
        .replace("Giveaway", "")
        .replace("Steam Key", "")
        .replace("Key", "")
        .trim()
        .to_string();
    if let Some((left, _)) = clean.split_once(':') {
        let left = left.trim();
        if left.len() >= 3 {
            return Some(left.to_string());
        }
    }
    if let Some((left, _)) = clean.split_once(" - ") {
        let left = left.trim();
        if left.len() >= 3 {
            return Some(left.to_string());
        }
    }
    let words: Vec<&str> = clean.split_whitespace().collect();
    for (i, w) in words.iter().enumerate() {
        let lw = w.to_lowercase();
        if matches!(
            lw.as_str(),
            "decal"
                | "dlc"
                | "pack"
                | "bundle"
                | "skin"
                | "skins"
                | "weapons"
                | "welcome"
                | "special"
                | "untold"
        ) && i >= 1
        {
            return Some(words[..i].join(" "));
        }
    }
    None
}

// ------------------------------------------------------------------ Fanatical

static FANATICAL_SLUG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)fanatical\.com/(?:[a-z]{2}/)?(?:game|bundle|dlc)/([a-z0-9-]+)").unwrap()
});

pub fn extract_fanatical_slug(url: &str) -> Option<String> {
    FANATICAL_SLUG.captures(url).map(|c| c[1].to_lowercase())
}

/// Parses an ISO-8601 UTC prefix (`YYYY-MM-DDTHH:MM:SS`) into Unix epoch seconds.
pub fn parse_iso_utc(ts: &str) -> Option<u64> {
    let b = ts.as_bytes();
    if b.len() < 19
        || b[4] != b'-'
        || b[7] != b'-'
        || (b[10] != b'T' && b[10] != b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let y: i64 = ts[0..4].parse().ok()?;
    let m: u32 = ts[5..7].parse().ok()?;
    let d: u32 = ts[8..10].parse().ok()?;
    let hh: u64 = ts[11..13].parse().ok()?;
    let mm: u64 = ts[14..16].parse().ok()?;
    let ss: u64 = ts[17..19].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 59 {
        return None;
    }
    // Howard Hinnant's civil-to-days algorithm.
    let y_adj = y - i64::from(m <= 2);
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400) as u64;
    let m_adj = (if m > 2 { m - 3 } else { m + 9 }) as u64;
    let doy = (153 * m_adj + 2) / 5 + (d as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + (doe as i64) - 719468;
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86400 + hh * 3600 + mm * 60 + ss)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteClassification {
    pub status: Status,
    pub detail: String,
    pub claim_url: Option<String>,
}

pub fn parse_fanatical_product(
    doc: &serde_json::Value,
    owned: &HashSet<u64>,
    now_unix: u64,
    claim_url: String,
) -> SiteClassification {
    if doc
        .get("drm")
        .and_then(|d| d.get("steam"))
        .and_then(|v| v.as_bool())
        == Some(false)
    {
        return SiteClassification {
            status: Status::NotSteam,
            detail: "Fanatical 비-Steam 배포".into(),
            claim_url: Some(claim_url),
        };
    }

    if let Some(excluded) = doc.get("regions_excluded").and_then(|v| v.as_array())
        && excluded.iter().any(|r| {
            r.get("code")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c.eq_ignore_ascii_case("KR"))
        })
    {
        return SiteClassification {
            status: Status::RegionLocked,
            detail: "Fanatical 한국(KR) 활성화 제한".into(),
            claim_url: Some(claim_url),
        };
    }

    if let Some(included) = doc.get("regions_included").and_then(|v| v.as_array())
        && !included.is_empty()
        && !included.iter().any(|r| {
            r.get("code")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c.eq_ignore_ascii_case("KR"))
        })
    {
        return SiteClassification {
            status: Status::RegionLocked,
            detail: "Fanatical 한국(KR) 미포함 지역 제한".into(),
            claim_url: Some(claim_url),
        };
    }

    if let Some(until) = doc
        .get("availability")
        .and_then(|a| a.get("valid_until"))
        .and_then(|v| v.as_str())
        && let Some(until_unix) = parse_iso_utc(until)
        && until_unix < now_unix
    {
        return SiteClassification {
            status: Status::NotFree,
            detail: "Fanatical 무료 배포 기간 종료".into(),
            claim_url: Some(claim_url),
        };
    }

    if let Some(prices) = doc.get("currentPrice").and_then(|v| v.as_object())
        && !prices.is_empty()
        && prices.values().all(|v| v.as_u64().is_some_and(|n| n > 0))
    {
        return SiteClassification {
            status: Status::NotFree,
            detail: "Fanatical 유료 전환 (무료 아님)".into(),
            claim_url: Some(claim_url),
        };
    }

    // Only a zero price in every listed currency shows the offer is free; a missing, empty or
    // unrecognized price never leads to a free-checkout prompt.
    let free = doc
        .get("currentPrice")
        .and_then(|v| v.as_object())
        .is_some_and(|prices| !prices.is_empty() && prices.values().all(|v| v.as_u64() == Some(0)));
    if !free {
        return SiteClassification {
            status: Status::Tracking,
            detail: "Fanatical 가격 확인 불가 · 무료 여부 다시 확인".into(),
            claim_url: Some(claim_url),
        };
    }

    if let Some(app_id) = doc
        .get("steam")
        .and_then(|s| s.get("id"))
        .and_then(|v| v.as_u64())
        && owned.contains(&app_id)
    {
        return SiteClassification {
            status: Status::NeedsYou,
            detail: format!("이미 보유 중(app/{app_id}) · 키 수령 확인"),
            claim_url: Some(claim_url),
        };
    }

    SiteClassification {
        status: Status::NeedsYou,
        detail: "Fanatical 한국 활성화 가능 · Turnstile/Steam 연동 확인 필요".into(),
        claim_url: Some(claim_url),
    }
}

pub fn inspect_fanatical(
    http: &reqwest::blocking::Client,
    url: &str,
    owned: &HashSet<u64>,
    now_unix: u64,
) -> SiteClassification {
    match fanatical_product(http, url) {
        Ok(doc) => parse_fanatical_product(&doc, owned, now_unix, url.to_string()),
        Err(detail) => SiteClassification {
            status: Status::NeedsYou,
            detail,
            claim_url: Some(url.to_string()),
        },
    }
}

/// Fanatical's product record for `url`, or the owner-facing reason it could not be read.
pub fn fanatical_product(
    http: &reqwest::blocking::Client,
    url: &str,
) -> std::result::Result<serde_json::Value, String> {
    let Some(slug) = extract_fanatical_slug(url) else {
        return Err("Fanatical 로그인·Turnstile 확인 필요".into());
    };
    let api_url = format!("https://www.fanatical.com/api/products-group/{slug}/en");
    let mut last_status: Option<u16> = None;
    let mut resp_ok = None;

    for attempt in 0..2 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(800));
        }
        // Fanatical's bot wall answers 403 to an API call that carries no product page as referer.
        match http
            .get(&api_url)
            .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
            .header(reqwest::header::REFERER, url)
            .send()
        {
            Ok(resp) if resp.status().is_success() => {
                resp_ok = Some(resp);
                break;
            }
            Ok(resp) => {
                let code = resp.status().as_u16();
                last_status = Some(code);
                if attempt == 0 && (code == 403 || code == 429 || resp.status().is_server_error()) {
                    continue;
                }
                break;
            }
            Err(_) if attempt == 0 => continue,
            Err(_) => break,
        }
    }

    let Some(resp) = resp_ok else {
        return Err(match last_status {
            Some(code) => format!("Fanatical API {code} · 직접 확인 필요"),
            None => "Fanatical API 조회 실패 · 직접 확인 필요".into(),
        });
    };
    resp.json::<serde_json::Value>()
        .map_err(|_| "Fanatical 응답 파싱 실패 · 직접 확인 필요".into())
}

// ------------------------------------------------------------------ DungeonLoot

static DL_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"href="(/([a-z0-9-]+))""#).unwrap());
static DL_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<h1[^>]*>(.*?)</h1>").unwrap());
static DL_STOCK_BAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<div[^>]*class="[^"]*progress-bar[^"]*"[^>]*aria-valuenow="(\d+)"[^>]*>\s*\d+%\s*</div>"#).unwrap()
});
static DL_STOCK_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<h4[^>]*>\s*(\d+)%\s*Available\s*</h4>").unwrap());
static DL_DFORMTOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"name="_DFORMTOKEN"[^>]*value="([^"]+)""#).unwrap());
static CAPTCHA_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)g-recaptcha|h-captcha|cf-turnstile|challenges\.cloudflare\.com/turnstile|cf-challenge").unwrap()
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DungeonLootPage {
    pub title: String,
    pub is_steam: bool,
    pub stock_pct: Option<u32>,
    pub has_captcha: bool,
    pub form_token: Option<String>,
}

pub fn parse_dungeonloot_giveaway_links(html: &str) -> Vec<String> {
    const SKIP: &[&str] = &[
        "giveaways",
        "login",
        "register",
        "rss",
        "terms-of-use",
        "privacy-policy",
        "contact",
        "about",
        "faq",
        "account",
        "logout",
    ];
    let mut out = Vec::new();
    for c in DL_LINK.captures_iter(html) {
        let path = &c[1];
        let slug = &c[2];
        if SKIP.contains(&slug) || !slug.contains('-') {
            continue;
        }
        let full = format!("https://www.dungeonloot.com{path}");
        if !out.contains(&full) {
            out.push(full);
        }
    }
    out
}

pub fn parse_dungeonloot_page(html: &str) -> DungeonLootPage {
    let title = DL_TITLE
        .captures(html)
        .map(|c| plain(&c[1]))
        .unwrap_or_default();
    let platforms = crate::between(html, "Available Platforms:", "</p>");
    let is_steam = platforms.to_ascii_lowercase().contains("steam")
        && (html.contains("store.steampowered.com/account/registerkey")
            || html.to_ascii_lowercase().contains("steam key"));
    let stock_pct = if html.contains("No Keys Left") {
        Some(0)
    } else if let Some(c) = DL_STOCK_HEADER.captures(html) {
        c[1].parse::<u32>().ok()
    } else {
        DL_STOCK_BAR
            .captures(html)
            .and_then(|c| c[1].parse::<u32>().ok())
    };
    let has_captcha = CAPTCHA_MARKER.is_match(html);
    let form_token = DL_DFORMTOKEN.captures(html).map(|c| c[1].to_string());
    DungeonLootPage {
        title,
        is_steam,
        stock_pct,
        has_captcha,
        form_token,
    }
}

#[derive(Clone, Debug)]
pub struct DungeonLootListing {
    pub id: String,
    pub title: String,
    pub url: String,
    pub stock_pct: u32,
}

pub fn scan_dungeonloot(
    http: &reqwest::blocking::Client,
    known: &HashSet<String>,
) -> Result<Vec<DungeonLootListing>> {
    let list_html = http
        .get("https://www.dungeonloot.com/giveaways")
        .send()?
        .error_for_status()?
        .text()?;
    let mut out = Vec::new();
    for url in parse_dungeonloot_giveaway_links(&list_html)
        .into_iter()
        .take(12)
    {
        let slug = url.rsplit('/').next().unwrap_or_default();
        let id = format!("dungeonloot:{slug}");
        if known.contains(&id) {
            continue;
        }
        let Ok(resp) = http.get(&url).send() else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(html) = resp.text() else { continue };
        let page = parse_dungeonloot_page(&html);
        if !page.is_steam || page.title.is_empty() {
            continue;
        }
        out.push(DungeonLootListing {
            id,
            title: page.title,
            url,
            stock_pct: page.stock_pct.unwrap_or(0),
        });
    }
    Ok(out)
}

pub enum DungeonLootClaim {
    Key(String),
    NeedsHuman(String),
    OutOfStock,
}

pub fn claim_dungeonloot_key(
    accounts: &AccountsConfig,
    giveaway_url: &str,
) -> Result<DungeonLootClaim> {
    let Some(creds) = &accounts.dungeonloot else {
        return Ok(DungeonLootClaim::NeedsHuman(
            "DungeonLoot 재고 있음 · 별도 계정(/etc/pqpsteam/accounts.json) 설정 시 자동 수령"
                .into(),
        ));
    };

    let client = crate::net::home()
        .cookie_store(true)
        .user_agent(crate::UA)
        .timeout(Duration::from_secs(30))
        .build()?;

    let login_html = client
        .get("https://www.dungeonloot.com/login")
        .send()?
        .error_for_status()?
        .text()?;
    if CAPTCHA_MARKER.is_match(&login_html) {
        return Ok(DungeonLootClaim::NeedsHuman(
            "DungeonLoot 로그인 캡차 감지 · 직접 수령 필요".into(),
        ));
    }
    let token = DL_DFORMTOKEN
        .captures(&login_html)
        .map(|c| c[1].to_string())
        .context("DungeonLoot login form token missing")?;

    let login_body = encode_form(&[
        ("username", creds.username.as_str()),
        ("password", creds.password.as_str()),
        ("_DFORMTOKEN", token.as_str()),
        ("submitButton", "Log in"),
    ]);
    let post_resp = client
        .post("https://www.dungeonloot.com/login")
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(login_body)
        .send()?
        .error_for_status()?;
    let after_login_url = post_resp.url().to_string();
    let after_login_html = post_resp.text()?;
    if after_login_url.ends_with("/login") && after_login_html.contains("name=\"password\"") {
        bail!("DungeonLoot login rejected for configured account");
    }

    let page_html = client
        .get(giveaway_url)
        .send()?
        .error_for_status()?
        .text()?;
    let parsed = parse_dungeonloot_page(&page_html);
    if parsed.has_captcha {
        return Ok(DungeonLootClaim::NeedsHuman(
            "DungeonLoot 배포 페이지 캡차 감지 · 직접 수령 필요".into(),
        ));
    }
    if parsed.stock_pct == Some(0) {
        return Ok(DungeonLootClaim::OutOfStock);
    }

    if let Some(key) = keys_in(&page_html).into_iter().next() {
        return Ok(DungeonLootClaim::Key(key));
    }

    if let Some(claim_token) = parsed.form_token {
        let claim_body = encode_form(&[("_DFORMTOKEN", claim_token.as_str())]);
        let claim_resp = client
            .post(giveaway_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(claim_body)
            .send()?
            .error_for_status()?
            .text()?;
        if CAPTCHA_MARKER.is_match(&claim_resp) {
            return Ok(DungeonLootClaim::NeedsHuman(
                "DungeonLoot 수령 단계 캡차 감지 · 직접 수령 필요".into(),
            ));
        }
        if let Some(key) = keys_in(&claim_resp).into_iter().next() {
            return Ok(DungeonLootClaim::Key(key));
        }
    }

    Ok(DungeonLootClaim::NeedsHuman(
        "DungeonLoot 자동 수령 버튼을 찾지 못함 · 직접 확인 필요".into(),
    ))
}

// ------------------------------------------------------------------ External URLs & Classifiers

static EXTERNAL_CLAIM_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)https?://(?:www\.|na\.|eu\.)?(?:gleam\.io/[a-z0-9]+(?:/[^\s"'<>)]*)?|fanatical\.com/(?:[a-z]{2}/)?(?:game|bundle|dlc)/[a-z0-9-]+|alienwarearena\.com/ucf/show/\d+[^\s"'<>)]*|freebies\.indiegala\.com/[a-z0-9-]+|indiegala\.com/(?:giveaways|store/game)/[^\s"'<>)]*|dungeonloot\.com/[a-z0-9-]+-[a-z0-9-]+|paradoxinteractive\.com/games/[^\s"'<>)]*|community\.amplitude-studios\.com[^\s"'<>)]*|paydaythegame\.com/static/payday2/social-safe[^\s"'<>)]*)"#).unwrap()
});
static CANON_GLEAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)gleam\.io/([A-Za-z0-9]{4,12})(?:/|\?|$)").unwrap());
static CANON_AWA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)alienwarearena\.com/ucf/show/(\d+)").unwrap());
static CANON_DUNGEONLOOT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)dungeonloot\.com/([a-z0-9]+-[a-z0-9-]+)").unwrap());
static CANON_IGFREE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)freebies\.indiegala\.com/([a-z0-9-]+)").unwrap());

/// Maps known external giveaway URLs to a canonical `<provider>:<id>` key for cross-source dedup.
pub fn canonical_external_target(url: &str) -> Option<String> {
    if let Some(slug) = extract_fanatical_slug(url) {
        return Some(format!("fanatical:{slug}"));
    }
    if let Some(c) = CANON_GLEAM.captures(url) {
        return Some(format!("gleam:{}", &c[1]));
    }
    if let Some(c) = CANON_AWA.captures(url) {
        return Some(format!("awa:{}", &c[1]));
    }
    if let Some(c) = CANON_DUNGEONLOOT.captures(url) {
        let slug = c[1].to_ascii_lowercase();
        if !matches!(
            slug.as_str(),
            "giveaways" | "terms-of-use" | "privacy-policy"
        ) {
            return Some(format!("dungeonloot:{slug}"));
        }
    }
    if let Some(c) = CANON_IGFREE.captures(url) {
        return Some(format!("igfree:{}", c[1].to_ascii_lowercase()));
    }
    if url
        .to_ascii_lowercase()
        .contains("paydaythegame.com/static/payday2/social-safe")
    {
        return Some("payday2:social-safe".to_string());
    }
    None
}

static NOT_STEAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)not\s+(?:a\s+|via\s+)steam|redeem (?:your|this) key in-game|in-game shop|非\s*steam|drm[-\s]?free|itch\.io").unwrap()
});

/// Whether an announcement says its key is for something other than Steam.
pub fn says_not_steam(text: &str) -> bool {
    NOT_STEAM.is_match(text)
}

/// An Alienware Arena key giveaway: it answers on the home route, and its GET KEY shows an hCaptcha,
/// so it waits for the owner on the runner's screen.
pub const AWA_GIVEAWAY_DETAIL: &str = "hCaptcha at GET KEY on Alienware Arena: open the screen; the server browser presses GET KEY and waits for you";

/// Whether `url` is an Alienware Arena key giveaway page.
pub fn is_awa_giveaway(url: &str) -> bool {
    CANON_AWA.is_match(url)
}

/// An Alienware Arena Community Giveaway's page, the link the browser runner works on.
pub fn awa_community_url(id: u64) -> String {
    format!("https://www.alienwarearena.com/community-giveaways/{id}")
}

static CANON_AWA_COMMUNITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https://www\.alienwarearena\.com/community-giveaways/\d+/?$").unwrap()
});

/// Whether `url` is an Alienware Arena Community Giveaway page: a free sweepstakes the runner
/// enters while it is open and reads the winner's key of after its draw.
pub fn is_awa_community_giveaway(url: &str) -> bool {
    CANON_AWA_COMMUNITY.is_match(url)
}

static AWA_COMMUNITY_EVENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https://(?:(?:www|na|eu)\.)?alienwarearena\.com/(?:ajax/user/steam/community-event/start|steam/community-event)/[a-z0-9-]+/?$").unwrap()
});

/// Whether `url` is an Alienware Arena Steam community event, or the link that joins one, which
/// AWA-Helper joins and plays on its own.
pub fn is_awa_community_event(url: &str) -> bool {
    AWA_COMMUNITY_EVENT.is_match(url)
}

/// The first claim link in `text`, a runner giveaway page as much as any other.
pub fn extract_external_claim_url(text: &str) -> Option<String> {
    let other = EXTERNAL_CLAIM_URL.find(text).map(|m| {
        (
            m.start(),
            m.as_str()
                .trim_end_matches(&['.', ',', ')', '"', '\''][..])
                .to_string(),
        )
    });
    [crate::giveaways::runner_page(text), other]
        .into_iter()
        .flatten()
        .min_by_key(|(at, _)| *at)
        .map(|(_, url)| url)
}

#[allow(clippy::too_many_arguments)]
pub fn classify_external_offer(
    http: &reqwest::blocking::Client,
    cache: &mut SteamCache,
    owned: &HashSet<u64>,
    title: &str,
    url: &str,
    claim_url: Option<&str>,
    description: &str,
    instructions: &str,
    offer_type: &str,
    now_unix: u64,
) -> SiteClassification {
    let target = claim_url.unwrap_or(url);
    let target_l = target.to_ascii_lowercase();
    let combined_l = format!("{title}\n{description}\n{instructions}").to_ascii_lowercase();

    // 1. Non-Steam in-game / DRM-Free distributions
    if target_l.contains("bungie.net/") {
        return SiteClassification {
            status: Status::NotSteam,
            detail: "Destiny 2 인게임 엠블럼 코드 (Steam 키 아님)".into(),
            claim_url: Some(target.to_string()),
        };
    }
    if says_not_steam(&combined_l) {
        return SiteClassification {
            status: Status::NotSteam,
            detail: "Steam 키가 아닌 배포 (게임 내 코드·DRM-Free 등)".into(),
            claim_url: Some(target.to_string()),
        };
    }
    if target_l.contains("freebies.indiegala.com") {
        return SiteClassification {
            status: Status::NotSteam,
            detail: "IndieGala DRM-Free 배포 (Steam 키 아님)".into(),
            claim_url: Some(target.to_string()),
        };
    }
    if target_l == "https://www.dungeonloot.com/" || target_l == "https://www.dungeonloot.com" {
        return SiteClassification {
            status: Status::NotSteam,
            detail: "DungeonLoot 사이트 안내 글 (개별 배포는 직접 수집)".into(),
            claim_url: Some("https://www.dungeonloot.com/giveaways".into()),
        };
    }

    // A giveaway page the browser runner claims; `queue_runner_pages` let only free Steam keys
    // through.
    if crate::giveaways::is_runner_page(target) {
        return SiteClassification {
            status: Status::NeedsYou,
            detail: "브라우저 러너가 처리할 배포".into(),
            claim_url: Some(target.to_string()),
        };
    }

    // 2. Fanatical (KR region check via official JSON API)
    if target_l.contains("fanatical.com/") {
        return inspect_fanatical(http, target, owned, now_unix);
    }

    // 3. Gleam.io
    if target_l.contains("gleam.io/") {
        return SiteClassification {
            status: Status::NeedsYou,
            detail: "Gleam.io Cloudflare·캡차·미션 확인 필요".into(),
            claim_url: Some(target.to_string()),
        };
    }

    // 4. Payday 2 Social Safe (Payday 2 appid = 218620)
    if target_l.contains("paydaythegame.com/static/payday2/social-safe") {
        let mut resolved = target.to_string();
        if let Ok(resp) = http.get(target).send()
            && let Ok(body) = resp.text()
            && let Some(gleam) = extract_external_claim_url(&body)
            && gleam.contains("gleam.io/")
        {
            resolved = gleam;
        }
        return if owned.contains(&218620) {
            SiteClassification {
                status: Status::NeedsYou,
                detail: "Payday 2 보유 중 · Gleam/Steam 로그인 확인 필요".into(),
                claim_url: Some(resolved),
            }
        } else {
            SiteClassification {
                status: Status::NotFree,
                detail: "Payday 2 본편(app/218620) 미보유".into(),
                claim_url: Some(resolved),
            }
        };
    }

    // 5. Paradox Interactive
    if target_l.contains("paradoxinteractive.com/") {
        let mut base_appid = target_l.contains("age-of-wonders-4").then_some(1669000u64);
        if base_appid.is_none()
            && let Ok(resp) = http.get(target).send()
            && let Ok(body) = resp.text()
        {
            base_appid = licenses_in(&body)
                .into_iter()
                .find_map(|l| l.strip_prefix("a/")?.parse::<u64>().ok());
        }
        if let Some(appid) = base_appid
            && !owned.contains(&appid)
            && cache
                .fetch_app_info(http, appid)
                .is_some_and(|info| !info.is_free)
        {
            return SiteClassification {
                status: Status::NotFree,
                detail: format!("유료 본편(app/{appid}) 미보유 DLC"),
                claim_url: Some(target.to_string()),
            };
        }
        return SiteClassification {
            status: Status::NeedsYou,
            detail: "Paradox 로그인 봇 확인(Client Challenge) 필요".into(),
            claim_url: Some(target.to_string()),
        };
    }

    // 6. Amplitude / Games2Gether
    if target_l.contains("amplitude-studios.com") || target_l.contains("games2gether.com") {
        let base_appid = if combined_l.contains("endless space 2") {
            Some(392110u64)
        } else {
            guess_base_game_name(title).and_then(|g| cache.search_base_game_appid(http, &g))
        };
        if let Some(appid) = base_appid
            && !owned.contains(&appid)
            && cache
                .fetch_app_info(http, appid)
                .is_some_and(|info| !info.is_free)
        {
            return SiteClassification {
                status: Status::NotFree,
                detail: format!("유료 본편(app/{appid}) 미보유 DLC"),
                claim_url: Some(target.to_string()),
            };
        }
        return SiteClassification {
            status: Status::NeedsYou,
            detail: "Amplitude 계정·Steam 연동 확인 필요".into(),
            claim_url: Some(target.to_string()),
        };
    }

    // 7. IndieGala Steam offers
    if target_l.contains("indiegala.com") {
        return SiteClassification {
            status: Status::NeedsYou,
            detail: "IndieGala 로그인 reCAPTCHA 확인 필요".into(),
            claim_url: Some(target.to_string()),
        };
    }

    // 8. Alienware Arena
    if target_l.contains("alienwarearena.com") {
        let is_dlc = offer_type.eq_ignore_ascii_case("dlc")
            || combined_l.contains("base game is required")
            || combined_l.contains("base game") && combined_l.contains("required");
        if is_dlc
            && let Some(base_name) = guess_base_game_name(title)
            && let Some(base_appid) = cache.search_base_game_appid(http, &base_name)
            && !owned.contains(&base_appid)
            && let Some(info) = cache.fetch_app_info(http, base_appid)
            && !info.is_free
        {
            return SiteClassification {
                status: Status::NotFree,
                detail: format!("유료 본편({} app/{base_appid}) 미보유 DLC", info.name),
                claim_url: Some(target.to_string()),
            };
        }
        // Its GET KEY gives whatever the sponsor hands out; only an announced Steam key is wanted.
        if !crate::giveaways::names_steam(title, &format!("{description}\n{instructions}")) {
            return SiteClassification {
                status: Status::NotSteam,
                detail: crate::giveaways::NOT_CONFIRMED_STEAM.into(),
                claim_url: Some(target.to_string()),
            };
        }
        return SiteClassification {
            status: Status::NeedsYou,
            detail: AWA_GIVEAWAY_DETAIL.into(),
            claim_url: Some(target.to_string()),
        };
    }

    SiteClassification {
        status: Status::NeedsYou,
        detail: EXTERNAL_DETAIL.into(),
        claim_url: Some(target.to_string()),
    }
}

/// A page on a site no check knows: it may need a sign-in there, and nothing shows it holds a key.
pub const EXTERNAL_DETAIL: &str = "외부 사이트 로그인 또는 사람 확인 필요";

// ------------------------------------------------------------------ Steam Store 100%-Off Direct Feed

static STEAM_RESULT_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)data-ds-appid="(\d+)"[^>]*>.*?<span class="title">(.*?)</span>"#).unwrap()
});

#[derive(Deserialize)]
struct SteamSearchResponse {
    #[serde(default)]
    results_html: String,
}

pub fn parse_steam_specials_html(html: &str) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    for c in STEAM_RESULT_ROW.captures_iter(html) {
        if let Ok(appid) = c[1].parse::<u64>() {
            let title = plain(&c[2]);
            if !title.is_empty() && !out.iter().any(|(id, _)| *id == appid) {
                out.push((appid, title));
            }
        }
    }
    out
}

pub fn fetch_steam_specials(
    http: &reqwest::blocking::Client,
    known: &HashSet<String>,
    owned: &HashSet<u64>,
) -> Result<Vec<(u64, String)>> {
    let resp: SteamSearchResponse = http
        .get("https://store.steampowered.com/search/results/?query&start=0&count=50&maxprice=free&specials=1&infinite=1&cc=kr")
        .send()?
        .error_for_status()?
        .json()?;
    let mut out = Vec::new();
    for (appid, title) in parse_steam_specials_html(&resp.results_html) {
        let id = format!("steam_specials:{appid}");
        if known.contains(&id) || owned.contains(&appid) {
            continue;
        }
        out.push((appid, title));
    }
    Ok(out)
}

// ------------------------------------------------------------------ IndieGameBundles RSS

pub(crate) static RSS_ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<item>(.*?)</item>").unwrap());
pub(crate) static RSS_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<title>(?:<!\[CDATA\[)?(.*?)(?:\]\]>)?</title>").unwrap());
pub(crate) static RSS_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<link>(?:<!\[CDATA\[)?\s*(https?://[^\s<]+?)\s*(?:\]\]>)?</link>").unwrap()
});
static IGB_NON_STEAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bon\s+gog\b|\bepic\s+games\b|\bprime\s+gaming\b|\bubisoft\b|\bea\s+app\b|\bxbox\b|\bplaystation\b|\bitch\.io\b|\bandroid\b|\bios\b").unwrap()
});
static IGB_OTHER_SITE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:fanatical|indiegala|gleam|alienware|humble)\b").unwrap()
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndieBundleItem {
    pub id: String,
    pub thread: String,
    pub title: String,
    pub url: String,
    pub licenses: Vec<String>,
    pub keys: Vec<String>,
    pub claim_url: Option<String>,
    /// The article's body, which `giveaways::for_runner` reads.
    pub text: String,
}

pub fn parse_indiegamebundles_rss(xml: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for c in RSS_ITEM.captures_iter(xml) {
        let block = &c[1];
        let Some(t) = RSS_TITLE.captures(block) else {
            continue;
        };
        let Some(l) = RSS_LINK.captures(block) else {
            continue;
        };
        let title = plain(&t[1]).replace("&#038;", "&").replace("&#8217;", "'");
        let link = l[1].trim().to_string();
        let slug = link
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string();
        if !slug.is_empty() && !title.is_empty() {
            out.push((slug, title, link));
        }
    }
    out
}

/// The article's licenses, keys, claim link and body.
pub fn parse_indiegamebundles_article(
    title: &str,
    html: &str,
) -> (Vec<String>, Vec<String>, Option<String>, String) {
    let mut body = crate::between(html, "td-post-content", "td_block_related_posts");
    if body.is_empty() {
        body = crate::between(html, "tdb_single_content", "</article>");
    }
    if body.is_empty() {
        body = html;
    }
    let licenses = if IGB_OTHER_SITE.is_match(title) {
        Vec::new()
    } else {
        licenses_in(body)
    };
    let keys = keys_in(body);
    let claim_url = extract_external_claim_url(body);
    (licenses, keys, claim_url, body.to_string())
}

pub fn scan_indiegamebundles(
    http: &reqwest::blocking::Client,
    seen: &BTreeSet<String>,
    max_threads: usize,
) -> Result<Vec<IndieBundleItem>> {
    let xml = http
        .get("https://www.indiegamebundles.com/category/free/feed/")
        .send()?
        .error_for_status()?
        .text()?;
    let mut out = Vec::new();
    for (slug, title, url) in parse_indiegamebundles_rss(&xml) {
        let thread = format!("igb:{slug}");
        if seen.contains(&thread) || IGB_NON_STEAM.is_match(&title) {
            continue;
        }
        if out.len() >= max_threads {
            break;
        }
        let Ok(resp) = http.get(&url).send() else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(html) = resp.text() else { continue };
        let (licenses, keys, claim_url, text) = parse_indiegamebundles_article(&title, &html);
        out.push(IndieBundleItem {
            id: thread.clone(),
            thread,
            title,
            url,
            licenses,
            keys,
            claim_url,
            text,
        });
    }
    Ok(out)
}

// ------------------------------------------------------------------ CheapShark Free Steam Deals

pub fn parse_cheapshark_deals(
    doc: &serde_json::Value,
    known: &HashSet<String>,
    owned: &HashSet<u64>,
) -> Vec<(u64, String)> {
    let Some(items) = doc.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let price = item
            .get("salePrice")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(1.0);
        if price > 0.0 {
            continue;
        }
        let Some(appid) = item
            .get("steamAppID")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        let id = format!("cheapshark:{appid}");
        if known.contains(&id) || owned.contains(&appid) || out.iter().any(|(a, _)| *a == appid) {
            continue;
        }
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if !title.is_empty() {
            out.push((appid, title));
        }
    }
    out
}

pub fn fetch_cheapshark_free(
    known: &HashSet<String>,
    owned: &HashSet<u64>,
) -> Result<Vec<(u64, String)>> {
    let client = crate::net::home()
        .user_agent("pqpsteam/0.2")
        .timeout(Duration::from_secs(20))
        .build()?;
    let doc: serde_json::Value = client
        .get("https://www.cheapshark.com/api/1.0/deals?storeID=1&upperPrice=0&pageSize=20")
        .send()?
        .error_for_status()?
        .json()?;
    Ok(parse_cheapshark_deals(&doc, known, owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fanatical_kr_region_lock_and_ownership() {
        let excluded: serde_json::Value = serde_json::from_str(
            r#"{
              "drm": {"steam": true},
              "steam": {"id": 311480},
              "region_locked": false,
              "regions_excluded": [{"code": "KR", "name": "Korea, Republic of"}],
              "regions_included": [],
              "currentPrice": {"USD": 0, "GBP": 0},
              "availability": {"valid_until": "2099-12-31T23:59:00.000Z"}
            }"#,
        )
        .unwrap();
        let owned = HashSet::new();
        let res = parse_fanatical_product(
            &excluded,
            &owned,
            1_700_000_000,
            "https://www.fanatical.com/en/game/x".into(),
        );
        assert_eq!(res.status, Status::RegionLocked);

        let included_no_kr: serde_json::Value = serde_json::from_str(
            r#"{
              "drm": {"steam": true},
              "steam": {"id": 999},
              "regions_excluded": [],
              "regions_included": [{"code": "US"}],
              "currentPrice": {"USD": 0}
            }"#,
        )
        .unwrap();
        let res2 = parse_fanatical_product(
            &included_no_kr,
            &owned,
            1_700_000_000,
            "https://www.fanatical.com/en/game/x".into(),
        );
        assert_eq!(res2.status, Status::RegionLocked);

        let allowed: serde_json::Value = serde_json::from_str(
            r#"{
              "drm": {"steam": true},
              "steam": {"id": 999},
              "regions_excluded": [{"code": "RU"}],
              "regions_included": [],
              "currentPrice": {"USD": 0},
              "availability": {"valid_until": "2099-12-31T23:59:00.000Z"}
            }"#,
        )
        .unwrap();
        let res3 = parse_fanatical_product(
            &allowed,
            &owned,
            1_700_000_000,
            "https://www.fanatical.com/en/game/x".into(),
        );
        assert_eq!(res3.status, Status::NeedsYou);

        let mut owned_yes = HashSet::new();
        owned_yes.insert(999);
        let res4 = parse_fanatical_product(
            &allowed,
            &owned_yes,
            1_700_000_000,
            "https://www.fanatical.com/en/game/x".into(),
        );
        assert_eq!(res4.status, Status::NeedsYou);
        assert!(res4.detail.contains("키 수령 확인"));

        let expired: serde_json::Value = serde_json::from_str(
            r#"{
              "drm": {"steam": true},
              "steam": {"id": 999},
              "regions_excluded": [],
              "regions_included": [],
              "currentPrice": {"USD": 0},
              "availability": {"valid_until": "2020-01-01T00:00:00.000Z"}
            }"#,
        )
        .unwrap();
        let res5 = parse_fanatical_product(
            &expired,
            &owned,
            1_700_000_000,
            "https://www.fanatical.com/en/game/x".into(),
        );
        assert_eq!(res5.status, Status::NotFree);
    }

    #[test]
    fn owned_fanatical_game_never_prompts_checkout_before_eligibility_checks() {
        let base = r#"{"drm":{"steam":true},"steam":{"id":999},"regions_excluded":[],"regions_included":[],"currentPrice":{"USD":0},"availability":{"valid_until":"2099-12-31T23:59:00.000Z"}}"#;
        let owned = HashSet::from([999]);
        let url = "https://www.fanatical.com/en/game/x".to_string();
        for (patch, expected) in [
            (r#""currentPrice":{"USD":100}"#, Status::NotFree),
            // No positive evidence of a zero price: never the free-checkout prompt.
            (r#""currentPrice":{}"#, Status::Tracking),
            (r#""currentPrice":{"USD":"0"}"#, Status::Tracking),
            (r#""currentPrice":{"USD":0,"EUR":null}"#, Status::Tracking),
            (r#""listPrice":{"USD":0}"#, Status::Tracking),
            (
                r#""availability":{"valid_until":"2020-01-01T00:00:00.000Z"}"#,
                Status::NotFree,
            ),
            (
                r#""regions_excluded":[{"code":"KR"}]"#,
                Status::RegionLocked,
            ),
            (
                r#""regions_included":[{"code":"US"}]"#,
                Status::RegionLocked,
            ),
        ] {
            let raw = base.replacen(r#""currentPrice":{"USD":0}"#, patch, 1);
            let raw = if patch.starts_with("\"availability") {
                base.replacen(
                    r#""availability":{"valid_until":"2099-12-31T23:59:00.000Z"}"#,
                    patch,
                    1,
                )
            } else {
                raw
            };
            let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let result = parse_fanatical_product(&doc, &owned, 1_700_000_000, url.clone());
            assert_eq!(result.status, expected, "{patch}");
        }
    }

    #[test]
    fn steam_appdetails_parses_f2p_and_paid_dlc_fullgame() {
        let doc: serde_json::Value = serde_json::from_str(
            r#"{"3530620":{"success":true,"data":{"type":"dlc","name":"3on3 FreeStyle -Starter","is_free":true,"fullgame":{"appid":"1292630","name":"3on3 FreeStyle: Rebound"}}}}"#,
        )
        .unwrap();
        let info = parse_steam_appdetails(&doc, 3530620).unwrap();
        assert_eq!(info.app_type, "dlc");
        assert!(info.is_free);
        assert_eq!(info.fullgame_appid, Some(1292630));
    }

    #[test]
    fn dungeonloot_parses_stock_bar_and_not_xp_bar() {
        let html_zero = r#"
            <h1>Heart Electric PlayTest Steam Key Giveaway</h1>
            <div class="progress" style="width: 200px;"><div class="progress-bar" aria-valuenow="10" aria-valuemax="123"></div></div>
            <h4 class="text-danger">No Keys Left</h4>
            <div class="progress" style="height: 20px; width: 200px;"><div class="progress-bar bg-success" aria-valuenow="0" aria-valuemax="100">0%</div></div>
            <h2>Available Platforms:</h2><p>PC, Steam</p>
            <input name="_DFORMTOKEN" type="hidden" value="tok_abc">
        "#;
        let p0 = parse_dungeonloot_page(html_zero);
        assert!(p0.is_steam);
        assert_eq!(p0.stock_pct, Some(0));
        assert!(!p0.has_captcha);
        assert_eq!(p0.form_token.as_deref(), Some("tok_abc"));

        let html_live = r#"
            <h1>Project Zeta Steam Key Giveaway</h1>
            <div class="progress" style="width: 200px;"><div class="progress-bar" aria-valuenow="10" aria-valuemax="123"></div></div>
            <h4 class="mb-2">57% Available</h4>
            <div class="progress" style="height: 20px; width: 200px;"><div class="progress-bar bg-success" aria-valuenow="57" aria-valuemax="100">57%</div></div>
            <h2>Available Platforms:</h2><p>PC, Steam</p>
        "#;
        let p57 = parse_dungeonloot_page(html_live);
        assert!(p57.is_steam);
        assert_eq!(p57.stock_pct, Some(57));

        let html_cap = format!("{html_live}<div class=\"g-recaptcha\" data-sitekey=\"xyz\"></div>");
        assert!(parse_dungeonloot_page(&html_cap).has_captcha);
    }

    #[test]
    fn extracts_external_claim_urls_and_base_names() {
        let post = r#"<a href="https://gleam.io/jV2xh/free-steam-keys-of-dungeon-forge">link</a>"#;
        assert_eq!(
            extract_external_claim_url(post).as_deref(),
            Some("https://gleam.io/jV2xh/free-steam-keys-of-dungeon-forge")
        );
        assert_eq!(
            guess_base_game_name("EVERSPACE 2 Decal DLC Steam Key Giveaway").as_deref(),
            Some("EVERSPACE 2")
        );
        assert_eq!(
            guess_base_game_name("RIDE 6 Welcome Bikes Pack Steam Key Giveaway").as_deref(),
            Some("RIDE 6")
        );
    }

    #[test]
    fn parses_steam_specials_rows() {
        let html = r#"<a data-ds-appid="12345" href="https://store.steampowered.com/app/12345/"><span class="title">Free Game</span></a>"#;
        assert_eq!(
            parse_steam_specials_html(html),
            vec![(12345, "Free Game".into())]
        );
    }

    #[test]
    fn parses_indiegamebundles_rss_and_article() {
        let rss = r#"<rss><channel>
            <item><title>Demon Sighting is free on Steam</title><link>https://www.indiegamebundles.com/demon-sighting-is-free-on-steam/</link></item>
            <item><title>Vertical Drop Heroes HD is free on Fanatical</title><link>https://www.indiegamebundles.com/vertical-drop-fanatical/</link></item>
        </channel></rss>"#;
        let rows = parse_indiegamebundles_rss(rss);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "demon-sighting-is-free-on-steam");

        let html = r#"<div class="td-post-content"><a href="https://store.steampowered.com/app/1697310/Demon_Sighting/">Get</a></div><div class="td_block_related_posts"></div>"#;
        let (lics, keys, ext, _) =
            parse_indiegamebundles_article("Demon Sighting is free on Steam", html);
        assert_eq!(lics, vec!["a/1697310".to_string()]);
        assert!(keys.is_empty());
        assert!(ext.is_none());

        let fan_html = r#"<div class="td-post-content"><a href="https://store.steampowered.com/app/311480/">Info</a><a href="https://www.fanatical.com/en/game/vertical-drop-heroes-hd">Claim</a></div><div class="td_block_related_posts"></div>"#;
        let (lics2, _, ext2, _) = parse_indiegamebundles_article(
            "Vertical Drop Heroes HD is free on Fanatical",
            fan_html,
        );
        assert!(lics2.is_empty());
        assert_eq!(
            ext2.as_deref(),
            Some("https://www.fanatical.com/en/game/vertical-drop-heroes-hd")
        );
    }

    #[test]
    fn parses_cheapshark_free_deals() {
        let doc: serde_json::Value = serde_json::from_str(
            r#"[
              {"title":"Free Game","steamAppID":"1111","salePrice":"0.00"},
              {"title":"Paid Game","steamAppID":"2222","salePrice":"1.99"},
              {"title":"Owned Game","steamAppID":"3333","salePrice":"0.00"}
            ]"#,
        )
        .unwrap();
        let known = HashSet::new();
        let mut owned = HashSet::new();
        owned.insert(3333);
        assert_eq!(
            parse_cheapshark_deals(&doc, &known, &owned),
            vec![(1111, "Free Game".into())]
        );
    }
}
