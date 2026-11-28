//! Finds free Steam games and keys announced outside Steam's own free-package feed and claims what
//! needs no person: Steam store promotions (ASF `addlicense`, including F2P base games for free
//! DLCs), DungeonLoot keys when configured, and keys posted as plain text (ASF `redeem`). Offers
//! that need a login or CAPTCHA are classified (including KR region-lock detection) and batched into
//! a Discord notification; avr.pqp.me reads the state file this writes.

mod notify;
mod sites;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const UA: &str = "Mozilla/5.0 (X11; Linux aarch64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Safari/537.36";
// Steam grants at most about 50 free licenses an hour and FreePackages already spends up to 25 of
// them every 90 minutes; at two runs an hour these caps leave it room.
const MAX_LICENSES_PER_RUN: usize = 10;
// Too many failed key activations lock redemption for an hour.
const MAX_KEYS_PER_RUN: usize = 3;
const MAX_THREADS_PER_RUN: usize = 12;
const KEEP_OFFERS: usize = 200;
const CURRENT_SCHEMA_VERSION: u32 = 2;
const ROUTE_CACHE_TTL_SECS: u64 = 14 * 86_400;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Claimed,
    Owned,
    NotFree,
    RegionLocked,
    NotSteam,
    Failed,
    NeedsYou,
    Notified,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Offer {
    id: String,
    source: String,
    title: String,
    url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claim_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ends: Option<String>,
    #[serde(default)]
    licenses: Vec<String>,
    /// Masked; a full key is never written down.
    #[serde(default)]
    keys: Vec<String>,
    status: Status,
    detail: String,
    first_seen: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notified_at: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct CachedRoute {
    url: String,
    checked_at: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct State {
    #[serde(default)]
    schema_version: u32,
    offers: Vec<Offer>,
    #[serde(default)]
    seen_threads: BTreeSet<String>,
    #[serde(default)]
    tried_keys: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    gamerpower_routes: HashMap<String, CachedRoute>,
    #[serde(default)]
    last_run: u64,
    #[serde(default)]
    last_errors: Vec<String>,
}

/// Where an announcement came from, which decides what happens when it has nothing to claim.
enum Origin {
    /// A giveaway list entry: listed for the owner either way.
    Listing,
    /// A forum thread about one offer: listed for the owner either way, read once.
    Thread(String),
    /// A board post: dropped as chatter unless it carries a store link, key, or giveaway URL, read once.
    Post(String),
}

/// One announcement before anything is done about it.
struct Found {
    id: String,
    source: &'static str,
    title: String,
    url: String,
    claim_url: Option<String>,
    ends: Option<String>,
    licenses: Vec<String>,
    keys: Vec<String>,
    offer_type: String,
    description: String,
    instructions: String,
    pre_status: Option<(Status, String)>,
    dungeonloot_claim: bool,
    origin: Origin,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

static STORE_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:store\.steampowered\.com|steamdb\.info)/(app|sub)/(\d{1,10})").unwrap());
static COMMUNITY_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:steamcommunity\.com/app/|steam://(?:install|launch|run)/)(\d{1,10})").unwrap());
static FREE_LIC_CALL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)AddFreeLicense\s*\(\s*(\d{1,10})").unwrap());
static ADDLIC_CMD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)!?addlicense\s+\S+\s+((?:(?:app|sub|a|s)/\d{1,10}[\s,]*)+)").unwrap());
static ADDLIC_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(app|sub|a|s)/(\d{1,10})").unwrap());
static STEAM_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[A-Z0-9]{5}-[A-Z0-9]{5}-[A-Z0-9]{5}(?:-[A-Z0-9]{5}-[A-Z0-9]{5})?\b").unwrap()
});

pub(crate) fn licenses_in(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |l: String| {
        if !out.contains(&l) {
            out.push(l);
        }
    };
    for c in STORE_LINK.captures_iter(text) {
        let prefix = if c[1].eq_ignore_ascii_case("app") { "a" } else { "s" };
        push(format!("{prefix}/{}", &c[2]));
    }
    for c in COMMUNITY_LINK.captures_iter(text) {
        push(format!("a/{}", &c[1]));
    }
    for c in FREE_LIC_CALL.captures_iter(text) {
        push(format!("s/{}", &c[1]));
    }
    for c in ADDLIC_CMD.captures_iter(text) {
        for tok in ADDLIC_TOKEN.captures_iter(&c[1]) {
            let prefix = if tok[1].to_ascii_lowercase().starts_with('a') { "a" } else { "s" };
            push(format!("{prefix}/{}", &tok[2]));
        }
    }
    out
}

pub(crate) fn keys_in(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in STEAM_KEY.find_iter(text) {
        // Placeholders such as AAAAA-BBBBB-CCCCC or XXXXX-XXXXX-XXXXX are examples, not keys.
        let k = m.as_str();
        let distinct: HashSet<char> = k.chars().filter(|c| *c != '-').collect();
        if distinct.len() > 4 && !out.iter().any(|o| o == k) {
            out.push(k.to_string());
        }
    }
    out
}

fn mask(key: &str) -> String {
    format!("{}-•••••", &key[..5])
}

fn key_id(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

// ------------------------------------------------------------------ route cache & dedup

fn prune_route_cache(routes: &mut HashMap<String, CachedRoute>, now_unix: u64) {
    routes.retain(|_, v| !v.url.is_empty() && now_unix.saturating_sub(v.checked_at) < ROUTE_CACHE_TTL_SECS);
}

fn resolve_gamerpower_route<F>(
    routes: &mut HashMap<String, CachedRoute>,
    open_url: &str,
    now_unix: u64,
    fetch: F,
) -> String
where
    F: FnOnce(&str) -> Option<String>,
{
    if let Some(entry) = routes.get(open_url)
        && !entry.url.is_empty()
        && now_unix.saturating_sub(entry.checked_at) < ROUTE_CACHE_TTL_SECS
    {
        return entry.url.clone();
    }
    if let Some(resolved) = fetch(open_url).filter(|s| !s.is_empty()) {
        routes.insert(
            open_url.to_string(),
            CachedRoute {
                url: resolved.clone(),
                checked_at: now_unix,
            },
        );
        return resolved;
    }
    open_url.to_string()
}

static TITLE_BRACKET_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:\s*(?:\[[^\]]+\]|【[^】]+】))+\s*").unwrap());
static TITLE_FREE_ON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s+(?:is\s+)?free\s+on\s+.*$").unwrap());
static TITLE_PAREN_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*(?:\(|\[)(?:steam|pc|dlc|beta|giveaway|free|무료|스팀)(?:\)|\])").unwrap()
});
static TITLE_GIVEAWAY_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s+(?:steam\s+key\s+giveaway|key\s+giveaway|steam\s+giveaway|giveaway)\s*$").unwrap()
});
static TITLE_KO_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s*(?:무료\s*배포|무료|공짜|한정\s*무료)\s*$").unwrap());

fn normalize_offer_title(title: &str) -> Option<String> {
    let mut s = if let Some(start) = title.find('《') {
        let rest = &title[start + '《'.len_utf8()..];
        if let Some(end) = rest.find('》') {
            rest[..end].to_string()
        } else {
            title.to_string()
        }
    } else {
        title.to_string()
    };
    s = TITLE_BRACKET_PREFIX.replace(&s, "").to_string();
    s = TITLE_FREE_ON.replace(&s, "").to_string();
    s = TITLE_PAREN_TAG.replace_all(&s, " ").to_string();
    s = TITLE_GIVEAWAY_SUFFIX.replace(&s, "").to_string();
    s = TITLE_KO_SUFFIX.replace(&s, "").to_string();
    let norm = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == ' ')
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    (norm.len() >= 5).then_some(norm)
}

fn dedup_keys(title: &str, url: &str, claim_url: Option<&str>, licenses: &[String]) -> Vec<String> {
    let mut keys = Vec::new();
    if licenses.len() == 1 {
        keys.push(format!("steam:{}", licenses[0]));
    }
    if let Some(ext) = claim_url
        .and_then(sites::canonical_external_target)
        .or_else(|| sites::canonical_external_target(url))
    {
        keys.push(ext);
    }
    if let Some(norm) = normalize_offer_title(title) {
        keys.push(format!("title:{norm}"));
    }
    keys
}

fn status_priority(s: Status) -> u8 {
    match s {
        Status::Claimed => 80,
        Status::Owned => 70,
        Status::RegionLocked => 60,
        Status::NotSteam => 55,
        Status::NotFree => 50,
        Status::Notified => 30,
        Status::NeedsYou => 20,
        Status::Failed => 10,
    }
}

fn offers_share_key(a: &[String], b: &[String]) -> bool {
    a.iter().any(|k| b.contains(k))
}

fn merge_offer_pair(existing: &mut Offer, mut incoming: Offer) {
    let inc_prio = status_priority(incoming.status);
    let cur_prio = status_priority(existing.status);
    if inc_prio > cur_prio {
        if incoming.claim_url.is_none() {
            incoming.claim_url = existing.claim_url.take();
        }
        if incoming.ends.is_none() {
            incoming.ends = existing.ends.take();
        }
        if incoming.licenses.is_empty() {
            incoming.licenses = std::mem::take(&mut existing.licenses);
        }
        if incoming.keys.is_empty() {
            incoming.keys = std::mem::take(&mut existing.keys);
        }
        if incoming.notified_at.is_none() {
            incoming.notified_at = existing.notified_at;
        }
        incoming.first_seen = incoming.first_seen.max(existing.first_seen);
        *existing = incoming;
    } else {
        if existing.claim_url.is_none() {
            existing.claim_url = incoming.claim_url;
        }
        if existing.ends.is_none() {
            existing.ends = incoming.ends;
        }
        if existing.licenses.is_empty() {
            existing.licenses = incoming.licenses;
        }
        if existing.keys.is_empty() {
            existing.keys = incoming.keys;
        }
        existing.first_seen = existing.first_seen.max(incoming.first_seen);
        if inc_prio == cur_prio
            && (existing.detail.is_empty() || existing.detail.contains("API 403"))
            && !incoming.detail.is_empty()
            && !incoming.detail.contains("API 403")
        {
            existing.detail = incoming.detail;
        }
    }
}

fn upsert_offer(offers: &mut Vec<Offer>, incoming: Offer) {
    let inc_keys = dedup_keys(&incoming.title, &incoming.url, incoming.claim_url.as_deref(), &incoming.licenses);
    if !inc_keys.is_empty()
        && let Some(idx) = offers.iter().position(|cur| {
            let cur_keys = dedup_keys(&cur.title, &cur.url, cur.claim_url.as_deref(), &cur.licenses);
            offers_share_key(&cur_keys, &inc_keys)
        })
    {
        merge_offer_pair(&mut offers[idx], incoming);
        return;
    }
    offers.push(incoming);
}

fn deduplicate_offers(offers: &mut Vec<Offer>) {
    let prev = std::mem::take(offers);
    for offer in prev {
        upsert_offer(offers, offer);
    }
}

// ------------------------------------------------------------------ sources

#[derive(Deserialize, Clone)]
struct GamerPower {
    id: u64,
    title: String,
    #[serde(default, rename = "type")]
    offer_type: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    instructions: String,
    #[serde(default)]
    end_date: String,
    #[serde(default)]
    status: String,
    open_giveaway_url: String,
}

fn fetch_gamerpower_list(http: &reqwest::blocking::Client) -> Result<Vec<GamerPower>> {
    let list: Vec<GamerPower> = http
        .get("https://www.gamerpower.com/api/giveaways?platform=steam")
        .send()?
        .error_for_status()?
        .json()?;
    Ok(list)
}

fn gamerpower(
    http: &reqwest::blocking::Client,
    list: &[GamerPower],
    known: &HashSet<String>,
    routes: &mut HashMap<String, CachedRoute>,
    now_unix: u64,
) -> Vec<Found> {
    let mut out = Vec::new();
    for g in list {
        let id = format!("gamerpower:{}", g.id);
        if known.contains(&id) || !g.status.eq_ignore_ascii_case("active") {
            continue;
        }
        // The open link redirects to the page that hands the game out; cache resolved landing URLs
        // for 14 days so repeated runs avoid hitting GamerPower's redirector unnecessarily.
        let url = resolve_gamerpower_route(routes, &g.open_giveaway_url, now_unix, |u| {
            http.get(u)
                .send()
                .ok()
                .map(|r| r.url().to_string())
                .filter(|s| !s.is_empty())
        });
        let licenses = if url.contains("store.steampowered.com/") {
            licenses_in(&url)
        } else {
            Vec::new()
        };
        let claim_url = sites::extract_external_claim_url(&url);
        out.push(Found {
            id,
            source: "GamerPower",
            title: g.title.clone(),
            url,
            claim_url,
            ends: (!g.end_date.is_empty() && g.end_date != "N/A").then_some(g.end_date.clone()),
            licenses,
            keys: Vec::new(),
            offer_type: g.offer_type.clone(),
            description: g.description.clone(),
            instructions: g.instructions.clone(),
            pre_status: None,
            dungeonloot_claim: false,
            origin: Origin::Listing,
        });
    }
    out
}

static KEYLOL_THREAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"href="(t\d+)-1-1"[^>]*class="s xst"[^>]*>([^<]+)<"#).unwrap());
static KEYLOL_FIRST_POST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<td class="t_f" id="postmessage_\d+">(.*?)</td>"#).unwrap());
static KEYLOL_FREE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)免费|限免|喜加一|\+1|free").unwrap());
static KEYLOL_NOT_STEAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)非\s*steam|\bgog\b|epic|ubisoft|ea app|prime gaming").unwrap());
// A thread named after a store such as 【Fanatical】 or 【Indiegala】 hands out a key on that store's site.
static KEYLOL_OTHER_SITE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^【[^】]*(?:fanatical|indiegala|humble|alienware|awa|gamesplanet|gmg|green man|gleam|freeanywhere)|freeanywhere|完成任务").unwrap()
});

fn is_keylol_permission_denied(html: &str) -> bool {
    html.contains("阅读权限高于") || html.contains("抱歉，本帖要求阅读权限")
}

fn parse_keylol_thread_body(title: &str, body: &str) -> (Vec<String>, Vec<String>, Option<String>, Option<(Status, String)>) {
    if is_keylol_permission_denied(body) {
        return (
            Vec::new(),
            Vec::new(),
            None,
            Some((Status::NotFree, "Keylol 열람 권한(20+) 필요 글".into())),
        );
    }
    let post = KEYLOL_FIRST_POST
        .captures(body)
        .map(|p| p[1].to_string())
        .unwrap_or_default();
    let on_steam = !KEYLOL_OTHER_SITE.is_match(title);
    let licenses = if on_steam { licenses_in(&post) } else { Vec::new() };
    let keys = keys_in(&post);
    let claim_url = sites::extract_external_claim_url(&post);
    (licenses, keys, claim_url, None)
}

fn keylol(http: &reqwest::blocking::Client, seen: &BTreeSet<String>) -> Result<Vec<Found>> {
    let page = http.get("https://keylol.com/f319-1").send()?.error_for_status()?.text()?;
    let mut out = Vec::new();
    for c in KEYLOL_THREAD.captures_iter(&page) {
        let (tid, title) = (c[1].to_string(), c[2].trim().to_string());
        if seen.contains(&tid) || !KEYLOL_FREE.is_match(&title) || KEYLOL_NOT_STEAM.is_match(&title) {
            continue;
        }
        if out.len() >= MAX_THREADS_PER_RUN {
            break;
        }
        let url = format!("https://keylol.com/{tid}-1-1");
        let body = http.get(&url).send()?.error_for_status()?.text()?;
        let (licenses, keys, claim_url, pre_status) = parse_keylol_thread_body(&title, &body);
        out.push(Found {
            id: format!("keylol:{tid}"),
            source: "Keylol",
            title,
            url,
            claim_url,
            ends: None,
            licenses,
            keys,
            offer_type: String::new(),
            description: String::new(),
            instructions: String::new(),
            pre_status,
            dungeonloot_claim: false,
            origin: Origin::Thread(tid),
        });
    }
    Ok(out)
}

/// The PC side of the hunter (catbox-proxy --fetch, reached through a reverse SSH tunnel): boards
/// that refuse the Oracle address, or show its TLS client a bot check, serve the PC's curl.
const PC_FETCH: &str = "http://127.0.0.1:18090/fetch?";

/// A community board where people post free-game news. A post is claimed from its text: Steam
/// store links and posted keys between the two body markers.
struct Board {
    key: &'static str,
    source: &'static str,
    /// Prefix of the post number in `seen_threads`.
    tag: &'static str,
    list: &'static str,
    /// Post address; `{}` is the post number.
    post: &'static str,
    /// One list row: the post number, then the title markup.
    row: Regex,
    /// A title is opened only when every pattern matches it.
    wanted: Vec<Regex>,
    body: (&'static str, &'static str),
    via_pc: bool,
}

const STEAM_WORD: &str = r"(?i)스팀|steam";
// "0원" but not the tail of a price such as 6,900원.
const FREE_WORD: &str = r"(?i)무료|공짜|free|100\s*%|(?:^|[^\d,.])0\s*원";

static BOARDS: LazyLock<Vec<Board>> = LazyLock::new(|| {
    let re = |s: &str| Regex::new(s).unwrap();
    vec![
        Board {
            key: "dcinside",
            source: "디시 스팀 갤러리",
            tag: "dc",
            list: "https://gall.dcinside.com/mgallery/board/lists/?id=steam",
            post: "https://gall.dcinside.com/mgallery/board/view/?id=steam&no={}",
            row: re(r#"href="/mgallery/board/view/\?id=steam&no=(\d+)[^"]*"[^>]*>\s*(?:<em[^>]*></em>)?([^<]{1,120})</a>"#),
            wanted: vec![re(r"나눔|키|무료|선착순|뿌|공짜|배포|증정|free")],
            body: (r#"<div class="write_div""#, "btn_recommend_box"),
            via_pc: false,
        },
        Board {
            key: "ruliweb",
            source: "루리웹 핫딜",
            tag: "ruli",
            // The game software category of the hot-deal board.
            list: "https://bbs.ruliweb.com/market/board/1020?cate=2",
            post: "https://bbs.ruliweb.com/market/board/1020/read/{}",
            row: re(r#"(?s)class="subject_link[^"]*" href="https://bbs\.ruliweb\.com/market/board/1020/read/(\d+)[^"]*"[^>]*>(.*?)</a>"#),
            wanted: vec![re(FREE_WORD)],
            body: (r#"<div class="board_main_view"#, "notice_read_bottom"),
            via_pc: true,
        },
        Board {
            key: "quasarzone",
            source: "퀘이사존 핫딜",
            tag: "qz",
            list: "https://quasarzone.com/bbs/qb_saleinfo",
            post: "https://quasarzone.com/bbs/qb_saleinfo/views/{}",
            row: re(r#"(?s)href="/bbs/qb_saleinfo/views/(\d+)" class="subject-link[^"]*">(.*?)</a>"#),
            wanted: vec![re(STEAM_WORD), re(FREE_WORD)],
            // From the title, past the deal link, to the end of the post.
            body: ("<h1", "v2-view-author"),
            via_pc: true,
        },
        Board {
            key: "arca",
            source: "아카라이브 핫딜",
            tag: "arca",
            list: "https://arca.live/b/hotdeal?category=sw",
            post: "https://arca.live/b/hotdeal/{}",
            // The title and the price after it; the delivery fee, often 무료, is left out.
            row: re(r#"(?s)class="title hybrid-title" href="/b/hotdeal/(\d+)[^"]*">(.*?)<span class="deal-delivery"#),
            wanted: vec![re(FREE_WORD)],
            body: (r#"<div class="article-body""#, r#"<div class="vote-area""#),
            via_pc: true,
        },
        Board {
            key: "clien",
            source: "클리앙 알뜰구매",
            tag: "clien",
            list: "https://www.clien.net/service/board/jirum",
            post: "https://www.clien.net/service/board/jirum/{}",
            row: re(r#"(?s)<a[^>]*href="/service/board/jirum/(\d+)[^"]*"[^>]*data-role="list-title-text"[^>]*>(.*?)</a>"#),
            wanted: vec![re(STEAM_WORD), re(FREE_WORD)],
            body: (r#"class="post_content"#, r#"id="comment-head""#),
            via_pc: false,
        },
    ]
});

static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").unwrap());

pub(crate) fn plain(html: &str) -> String {
    let text = TAG.replace_all(html, " ").replace("&nbsp;", " ").replace("&amp;", "&");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn between<'a>(page: &'a str, start: &str, end: &str) -> &'a str {
    let Some(from) = page.find(start) else { return "" };
    let rest = &page[from..];
    &rest[..rest.find(end).unwrap_or(rest.len())]
}

impl Board {
    fn get(&self, http: &reqwest::blocking::Client, url: &str) -> Result<String> {
        let request = if self.via_pc {
            http.get(format!("{PC_FETCH}{url}"))
        } else {
            http.get(url).header(reqwest::header::REFERER, self.list)
        };
        Ok(request.send()?.error_for_status()?.text()?)
    }

    /// Post numbers and titles on a list page worth opening, each once.
    fn rows(&self, page: &str) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for c in self.row.captures_iter(page) {
            let title = plain(&c[2]);
            if self.wanted.iter().all(|w| w.is_match(&title)) && !out.iter().any(|(no, _)| no == &c[1]) {
                out.push((c[1].to_string(), title));
            }
        }
        out
    }

    fn scan(&self, http: &reqwest::blocking::Client, seen: &BTreeSet<String>) -> Result<Vec<Found>> {
        let page = self.get(http, self.list)?;
        let mut out = Vec::new();
        for (no, title) in self.rows(&page) {
            let thread = format!("{}{no}", self.tag);
            if seen.contains(&thread) {
                continue;
            }
            if out.len() >= MAX_THREADS_PER_RUN {
                break;
            }
            let url = self.post.replace("{}", &no);
            let body = self.get(http, &url)?;
            let post = between(&body, self.body.0, self.body.1);
            out.push(Found {
                id: format!("{}:{thread}", self.key),
                source: self.source,
                title,
                url,
                claim_url: sites::extract_external_claim_url(post),
                ends: None,
                licenses: licenses_in(post),
                keys: keys_in(post),
                offer_type: String::new(),
                description: String::new(),
                instructions: String::new(),
                pre_status: None,
                dungeonloot_claim: false,
                origin: Origin::Post(thread),
            });
        }
        Ok(out)
    }
}

// ------------------------------------------------------------------ ASF

struct Asf {
    http: reqwest::blocking::Client,
    base: String,
    password: String,
    bot: String,
}

#[derive(Deserialize)]
struct Envelope<T> {
    #[serde(rename = "Success")]
    success: bool,
    #[serde(rename = "Message", default)]
    message: String,
    #[serde(rename = "Result")]
    result: Option<T>,
}

impl Asf {
    fn from_config(config: &Path, base: String, bot: String) -> Result<Self> {
        let raw = std::fs::read_to_string(config).with_context(|| format!("reading {}", config.display()))?;
        let doc: serde_json::Value = serde_json::from_str(&raw)?;
        let password = doc["IPCPassword"].as_str().unwrap_or_default().to_string();
        if password.is_empty() {
            bail!("ASF.json has no IPCPassword");
        }
        let http = reqwest::blocking::Client::builder().no_proxy().timeout(Duration::from_secs(120)).build()?;
        Ok(Self { http, base, password, bot })
    }

    fn command(&self, cmd: &str) -> Result<String> {
        let env: Envelope<String> = self
            .http
            .post(format!("{}/Api/Command", self.base))
            .header("Authentication", &self.password)
            .json(&serde_json::json!({ "Command": cmd }))
            .send()?
            .json()?;
        if !env.success {
            bail!("ASF refused the command: {}", env.message);
        }
        Ok(env.result.unwrap_or_default())
    }

    fn owned_apps(&self) -> Result<HashSet<u64>> {
        let env: Envelope<Vec<u64>> = self
            .http
            .get(format!("{}/Api/FreePackages/{}/GetOwnedApps", self.base, self.bot))
            .header("Authentication", &self.password)
            .send()?
            .json()?;
        if !env.success {
            bail!("ASF refused the owned-app list: {}", env.message);
        }
        Ok(env.result.unwrap_or_default().into_iter().collect())
    }
}

static LICENSE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"ID: (app|sub)/(\d+) \| Status: (\w+) \| Items: (.*)").unwrap());
static KEY_STATUS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Status: (\w+)").unwrap());

/// What `addlicense` said about one license.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum Grant {
    Granted,
    NotGranted,
    Retry,
}

fn parse_addlicense(output: &str) -> Vec<(String, Grant, String)> {
    LICENSE_LINE
        .captures_iter(output)
        .map(|c| {
            let license = format!("{}/{}", if &c[1] == "app" { "a" } else { "s" }, &c[2]);
            let grant = match (&c[3], c[4].trim()) {
                ("OK", "No apps or packages granted") => Grant::NotGranted,
                ("OK", _) => Grant::Granted,
                ("RateLimited" | "Timeout" | "ServiceUnavailable" | "Busy", _) => Grant::Retry,
                _ => Grant::NotGranted,
            };
            (license, grant, c[0].to_string())
        })
        .collect()
}

struct LicenseClaimOutcome {
    granted: bool,
    retry: bool,
    owned_any: bool,
    details: Vec<String>,
}

/// Claims Steam licenses through ASF, automatically acquiring any Free-to-Play base game required
/// for a free DLC and skipping DLCs whose paid base game is unowned.
fn claim_licenses_smart(
    http: &reqwest::blocking::Client,
    cache: &mut sites::SteamCache,
    asf: &Asf,
    owned: &mut HashSet<u64>,
    wanted: &[String],
    licenses_left: &mut usize,
    dry_run: bool,
) -> Result<LicenseClaimOutcome> {
    let mut out = LicenseClaimOutcome {
        granted: false,
        retry: false,
        owned_any: false,
        details: Vec::new(),
    };
    for lic in wanted {
        if *licenses_left == 0 {
            out.retry = true;
            break;
        }
        if let Some(appid_str) = lic.strip_prefix("a/")
            && let Ok(appid) = appid_str.parse::<u64>()
            && let Some(info) = cache.fetch_app_info(http, appid)
            && info.app_type == "dlc"
            && let Some(base_id) = info.fullgame_appid
            && !owned.contains(&base_id)
        {
            if let Some(base_info) = cache.fetch_app_info(http, base_id) {
                if !base_info.is_free {
                    out.details.push(format!(
                        "유료 본편({} app/{base_id}) 미보유 DLC",
                        base_info.name
                    ));
                    continue;
                }
                // Free-to-Play base game + free DLC: reserve 2 slots and claim base first.
                if *licenses_left < 2 {
                    out.retry = true;
                    break;
                }
                let base_lic = format!("a/{base_id}");
                *licenses_left -= 1;
                if dry_run {
                    out.details.push(format!("dry run: addlicense {} {base_lic}", asf.bot));
                    out.retry = true;
                } else {
                    let base_res = asf.command(&format!("addlicense {} {base_lic}", asf.bot))?;
                    for (_, grant, line) in parse_addlicense(&base_res) {
                        out.granted |= grant == Grant::Granted;
                        out.retry |= grant == Grant::Retry;
                        if grant == Grant::Granted {
                            owned.insert(base_id);
                        }
                        out.details.push(line);
                    }
                }
            }
        }

        if *licenses_left == 0 {
            out.retry = true;
            break;
        }
        *licenses_left -= 1;
        let cmd = format!("addlicense {} {lic}", asf.bot);
        if dry_run {
            out.details.push(format!("dry run: {cmd}"));
            out.retry = true;
        } else {
            let res = asf.command(&cmd)?;
            for (_, grant, line) in parse_addlicense(&res) {
                out.granted |= grant == Grant::Granted;
                out.retry |= grant == Grant::Retry;
                if grant == Grant::Granted
                    && let Some(id_str) = lic.strip_prefix("a/")
                    && let Ok(id) = id_str.parse::<u64>()
                {
                    owned.insert(id);
                }
                out.details.push(line);
            }
        }
    }
    Ok(out)
}

fn redeem_keys(
    asf: &Asf,
    state: &mut State,
    fresh_keys: &[String],
    keys_left: &mut usize,
    key_rate_limited: &mut bool,
    dry_run: bool,
) -> Result<(bool, bool, bool, Vec<String>)> {
    let mut granted = false;
    let mut owned_any = false;
    let mut retry = false;
    let mut details = Vec::new();
    for key in fresh_keys {
        if *keys_left == 0 || *key_rate_limited {
            retry = true;
            break;
        }
        *keys_left -= 1;
        if dry_run {
            details.push(format!("dry run: redeem {}", mask(key)));
            retry = true;
            continue;
        }
        let out = asf
            .command(&format!("redeem {} {}", asf.bot, key))?
            .replace(key.as_str(), &mask(key));
        let status = KEY_STATUS.captures(&out).map(|c| c[1].to_string()).unwrap_or_default();
        match status.as_str() {
            "OK" => granted = true,
            "AlreadyPurchased" => owned_any = true,
            "RateLimited" => {
                *key_rate_limited = true;
                retry = true;
            }
            _ => {}
        }
        if status != "RateLimited" {
            state.tried_keys.insert(key_id(key));
        }
        details.push(out);
    }
    Ok((granted, owned_any, retry, details))
}

// ------------------------------------------------------------------ run

struct Args {
    state: PathBuf,
    asf_config: PathBuf,
    ipc: String,
    bot: String,
    discord_webhook_file: Option<PathBuf>,
    accounts_file: Option<PathBuf>,
    notify_discord: bool,
    dry_run: bool,
}

fn parse_args_from<I, S>(iter: I) -> Result<Args>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut args = Args {
        state: PathBuf::from("/var/lib/freegames/state.json"),
        asf_config: PathBuf::from("/opt/asf/config/ASF.json"),
        ipc: "http://127.0.0.1:1242".into(),
        bot: "main".into(),
        discord_webhook_file: None,
        accounts_file: None,
        notify_discord: false,
        dry_run: false,
    };
    let mut it = iter.into_iter().map(Into::into);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--state" => args.state = it.next().context("--state needs a path")?.into(),
            "--asf-config" => args.asf_config = it.next().context("--asf-config needs a path")?.into(),
            "--ipc" => args.ipc = it.next().context("--ipc needs a URL")?,
            "--bot" => args.bot = it.next().context("--bot needs a name")?,
            "--discord-webhook-file" => {
                args.discord_webhook_file = Some(it.next().context("--discord-webhook-file needs a path")?.into())
            }
            "--accounts-file" => {
                args.accounts_file = Some(it.next().context("--accounts-file needs a path")?.into())
            }
            "--notify-discord" => args.notify_discord = true,
            "--dry-run" => args.dry_run = true,
            other => bail!("unknown argument {other}"),
        }
    }
    Ok(args)
}

fn parse_args() -> Result<Args> {
    parse_args_from(std::env::args().skip(1))
}

fn load_state(path: &Path) -> Result<State> {
    match std::fs::read_to_string(path) {
        Ok(raw) => Ok(serde_json::from_str(&raw)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(e.into()),
    }
}

fn save_state(path: &Path, state: &State) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(state)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn main() -> Result<()> {
    let args = parse_args()?;
    let mut state = load_state(&args.state)?;
    let accounts = sites::load_accounts(args.accounts_file.as_deref())?;
    let asf = Asf::from_config(&args.asf_config, args.ipc.clone(), args.bot.clone())?;
    let http = reqwest::blocking::Client::builder()
        .user_agent(UA)
        .timeout(Duration::from_secs(30))
        .default_headers({
            let mut h = reqwest::header::HeaderMap::new();
            h.insert(reqwest::header::ACCEPT_LANGUAGE, "ko-KR,ko;q=0.9,en;q=0.8".parse()?);
            h
        })
        .build()?;

    let mut owned = asf.owned_apps()?;
    let mut cache = sites::SteamCache::default();
    let run_now = now();
    prune_route_cache(&mut state.gamerpower_routes, run_now);
    let known: HashSet<String> = state.offers.iter().map(|o| o.id.clone()).collect();
    let mut errors = Vec::new();
    let mut found = Vec::new();

    let gp_list = match fetch_gamerpower_list(&http) {
        Ok(list) => {
            for g in &list {
                if !g.status.eq_ignore_ascii_case("active")
                    || state.gamerpower_routes.contains_key(&g.open_giveaway_url)
                {
                    continue;
                }
                let gp_id = format!("gamerpower:{}", g.id);
                if let Some(existing) = state.offers.iter().find(|o| o.id == gp_id)
                    && !existing.url.is_empty()
                    && !existing.url.contains("gamerpower.com/open/")
                {
                    state.gamerpower_routes.insert(
                        g.open_giveaway_url.clone(),
                        CachedRoute {
                            url: existing.url.clone(),
                            checked_at: run_now,
                        },
                    );
                }
            }
            found.extend(gamerpower(
                &http,
                &list,
                &known,
                &mut state.gamerpower_routes,
                run_now,
            ));
            list
        }
        Err(e) => {
            errors.push(format!("GamerPower: {e:#}"));
            Vec::new()
        }
    };
    let gp_by_id: HashMap<String, &GamerPower> = gp_list
        .iter()
        .map(|g| (format!("gamerpower:{}", g.id), g))
        .collect();

    match keylol(&http, &state.seen_threads) {
        Ok(f) => found.extend(f),
        Err(e) => errors.push(format!("Keylol: {e:#}")),
    }
    for board in BOARDS.iter() {
        match board.scan(&http, &state.seen_threads) {
            Ok(f) => found.extend(f),
            Err(e) => errors.push(format!("{}: {e:#}", board.source)),
        }
    }
    match sites::scan_dungeonloot(&http, &known) {
        Ok(list) => {
            for d in list {
                let pre_status = (d.stock_pct == 0)
                    .then(|| (Status::NotFree, "DungeonLoot 재고 소진 (0%)".to_string()));
                found.push(Found {
                    id: d.id,
                    source: "DungeonLoot",
                    title: d.title,
                    url: d.url,
                    claim_url: None,
                    ends: None,
                    licenses: Vec::new(),
                    keys: Vec::new(),
                    offer_type: String::new(),
                    description: String::new(),
                    instructions: String::new(),
                    pre_status,
                    dungeonloot_claim: d.stock_pct > 0,
                    origin: Origin::Listing,
                });
            }
        }
        Err(e) => errors.push(format!("DungeonLoot: {e:#}")),
    }
    match sites::fetch_steam_specials(&http, &known, &owned) {
        Ok(list) => {
            for (appid, title) in list {
                found.push(Found {
                    id: format!("steam_specials:{appid}"),
                    source: "Steam Store",
                    title,
                    url: format!("https://store.steampowered.com/app/{appid}/"),
                    claim_url: None,
                    ends: None,
                    licenses: vec![format!("a/{appid}")],
                    keys: Vec::new(),
                    offer_type: String::new(),
                    description: String::new(),
                    instructions: String::new(),
                    pre_status: None,
                    dungeonloot_claim: false,
                    origin: Origin::Listing,
                });
            }
        }
        Err(e) => errors.push(format!("Steam Store: {e:#}")),
    }
    match sites::scan_indiegamebundles(&http, &state.seen_threads) {
        Ok(list) => {
            for item in list {
                found.push(Found {
                    id: item.id,
                    source: "IndieGameBundles",
                    title: item.title,
                    url: item.url,
                    claim_url: item.claim_url,
                    ends: None,
                    licenses: item.licenses,
                    keys: item.keys,
                    offer_type: String::new(),
                    description: String::new(),
                    instructions: String::new(),
                    pre_status: None,
                    dungeonloot_claim: false,
                    origin: Origin::Post(item.thread),
                });
            }
        }
        Err(e) => errors.push(format!("IndieGameBundles: {e:#}")),
    }
    match sites::fetch_cheapshark_free(&known, &owned) {
        Ok(list) => {
            for (appid, title) in list {
                found.push(Found {
                    id: format!("cheapshark:{appid}"),
                    source: "CheapShark",
                    title,
                    url: format!("https://store.steampowered.com/app/{appid}/"),
                    claim_url: None,
                    ends: None,
                    licenses: vec![format!("a/{appid}")],
                    keys: Vec::new(),
                    offer_type: String::new(),
                    description: String::new(),
                    instructions: String::new(),
                    pre_status: None,
                    dungeonloot_claim: false,
                    origin: Origin::Listing,
                });
            }
        }
        Err(e) => errors.push(format!("CheapShark: {e:#}")),
    }

    let (mut licenses_left, mut keys_left) = (MAX_LICENSES_PER_RUN, MAX_KEYS_PER_RUN);
    let mut key_rate_limited = false;
    let mut incomplete = false;

    // One-time schema v1 backfill: re-evaluate older NeedsYou/NotFree offers with the new
    // classifiers, KR region-lock checks, and F2P DLC base-game claiming.
    if state.schema_version < 1 {
        let mut pending_redemptions: Vec<(usize, String)> = Vec::new();
        for idx in 0..state.offers.len() {
            let status = state.offers[idx].status;
            if status != Status::NeedsYou && status != Status::NotFree {
                continue;
            }
            if status == Status::NotFree {
                let lics = state.offers[idx].licenses.clone();
                if lics.is_empty() {
                    continue;
                }
                let wanted: Vec<String> = lics
                    .iter()
                    .filter(|l| !(l.starts_with("a/") && l[2..].parse::<u64>().is_ok_and(|id| owned.contains(&id))))
                    .cloned()
                    .collect();
                if wanted.is_empty() {
                    state.offers[idx].status = Status::Owned;
                    continue;
                }
                // Check if any license is a free DLC whose F2P base game can now be claimed.
                let mut has_f2p_dlc = false;
                for l in &wanted {
                    if let Some(aid) = l.strip_prefix("a/").and_then(|s| s.parse::<u64>().ok())
                        && let Some(info) = cache.fetch_app_info(&http, aid)
                        && info.app_type == "dlc"
                        && let Some(base_id) = info.fullgame_appid
                        && let Some(base_info) = cache.fetch_app_info(&http, base_id)
                    {
                        if base_info.is_free {
                            has_f2p_dlc = true;
                        } else {
                            state.offers[idx].detail = format!(
                                "유료 본편({} app/{base_id}) 미보유 DLC",
                                base_info.name
                            );
                        }
                    }
                }
                if has_f2p_dlc {
                    let res = claim_licenses_smart(
                        &http,
                        &mut cache,
                        &asf,
                        &mut owned,
                        &wanted,
                        &mut licenses_left,
                        args.dry_run,
                    )?;
                    if res.retry {
                        incomplete = true;
                        continue;
                    }
                    if res.granted {
                        state.offers[idx].status = Status::Claimed;
                        state.offers[idx].detail = res.details.join("\n");
                        println!("{}: Claimed (F2P+DLC) {}", state.offers[idx].id, state.offers[idx].title);
                    }
                }
                continue;
            }

            // status == Status::NeedsYou
            let id = state.offers[idx].id.clone();
            let title = state.offers[idx].title.clone();
            let url = state.offers[idx].url.clone();
            let mut claim_url = state.offers[idx].claim_url.clone();

            if id.starts_with("keylol:")
                && let Ok(resp) = http.get(&url).send()
                && let Ok(body) = resp.text()
            {
                let (lics, keys, ext, pre) = parse_keylol_thread_body(&title, &body);
                if let Some((st, det)) = pre {
                    state.offers[idx].status = st;
                    state.offers[idx].detail = det;
                    continue;
                }
                if !lics.is_empty() && state.offers[idx].licenses.is_empty() {
                    state.offers[idx].licenses = lics;
                }
                if let Some(ext_url) = ext {
                    claim_url = Some(ext_url);
                    state.offers[idx].claim_url = claim_url.clone();
                }
                if !keys.is_empty() {
                    pending_redemptions.push((idx, keys[0].clone()));
                }
                if state.offers[idx].licenses.is_empty()
                    && keys.is_empty()
                    && claim_url.is_none()
                    && !KEYLOL_OTHER_SITE.is_match(&title)
                {
                    state.offers[idx].status = Status::NotFree;
                    state.offers[idx].detail = "정보/목록 글 (직접 받을 링크·키 없음)".into();
                    continue;
                }
            }

            let (offer_type, desc, inst) = gp_by_id
                .get(&id)
                .map(|g| (g.offer_type.as_str(), g.description.as_str(), g.instructions.as_str()))
                .unwrap_or(("", "", ""));

            let class = sites::classify_external_offer(
                &http,
                &mut cache,
                &owned,
                &title,
                &url,
                claim_url.as_deref(),
                desc,
                inst,
                offer_type,
                run_now,
            );
            state.offers[idx].status = class.status;
            state.offers[idx].detail = class.detail;
            if class.claim_url.is_some() {
                state.offers[idx].claim_url = class.claim_url;
            }
        }
        for (idx, key) in pending_redemptions {
            if !state.tried_keys.contains(&key_id(&key)) {
                let (granted, owned_any, retry, details) = redeem_keys(
                    &asf,
                    &mut state,
                    &[key.clone()],
                    &mut keys_left,
                    &mut key_rate_limited,
                    args.dry_run,
                )?;
                if retry {
                    incomplete = true;
                } else {
                    state.offers[idx].keys = vec![mask(&key)];
                    state.offers[idx].status = if granted {
                        Status::Claimed
                    } else if owned_any {
                        Status::Owned
                    } else {
                        Status::NotFree
                    };
                    state.offers[idx].detail = details.join("\n");
                }
            }
        }
        if state.schema_version < 1 {
            // migrated above; version bumped below after v2 migration
        }
    }

    // Schema v2 migration: retry transient Fanatical API failures and collapse cross-source duplicates.
    if state.schema_version < 2 {
        for idx in 0..state.offers.len() {
            if state.offers[idx].status == Status::NeedsYou
                && state.offers[idx].detail.contains("Fanatical API ")
            {
                let target = state.offers[idx]
                    .claim_url
                    .clone()
                    .unwrap_or_else(|| state.offers[idx].url.clone());
                let class = sites::inspect_fanatical(&http, &target, &owned, run_now);
                state.offers[idx].status = class.status;
                state.offers[idx].detail = class.detail;
                if class.claim_url.is_some() {
                    state.offers[idx].claim_url = class.claim_url;
                }
            }
        }
        deduplicate_offers(&mut state.offers);
    }

    if state.schema_version < CURRENT_SCHEMA_VERSION && !incomplete && !args.dry_run {
        state.schema_version = CURRENT_SCHEMA_VERSION;
    }

    for mut f in found {
        if let Origin::Post(thread) = &f.origin
            && f.licenses.is_empty()
            && f.keys.is_empty()
            && f.claim_url.is_none()
        {
            state.seen_threads.insert(thread.clone());
            continue;
        }

        // Cross-source pre-claim dedup: avoid redundant ASF/API work when the same game or external
        // giveaway URL is already tracked from another feed or board.
        let f_keys = dedup_keys(&f.title, &f.url, f.claim_url.as_deref(), &f.licenses);
        if !f_keys.is_empty()
            && let Some(match_idx) = state.offers.iter().position(|o| {
                let o_keys = dedup_keys(&o.title, &o.url, o.claim_url.as_deref(), &o.licenses);
                offers_share_key(&o_keys, &f_keys)
            })
        {
            let cur_status = state.offers[match_idx].status;
            if matches!(
                cur_status,
                Status::Claimed | Status::Owned | Status::RegionLocked | Status::NotSteam
            ) {
                if let Origin::Thread(thread) | Origin::Post(thread) = &f.origin {
                    state.seen_threads.insert(thread.clone());
                }
                println!(
                    "{}: duplicate of {} ({:?}), skipping",
                    f.id, state.offers[match_idx].id, cur_status
                );
                continue;
            }
            if matches!(cur_status, Status::Notified | Status::NeedsYou)
                && f.licenses.is_empty()
                && f.keys.is_empty()
                && !f.dungeonloot_claim
                && !state.offers[match_idx].detail.contains("API 403")
            {
                if state.offers[match_idx].claim_url.is_none() && f.claim_url.is_some() {
                    state.offers[match_idx].claim_url = f.claim_url.clone();
                }
                if let Origin::Thread(thread) | Origin::Post(thread) = &f.origin {
                    state.seen_threads.insert(thread.clone());
                }
                continue;
            }
        }

        let mut offer = Offer {
            id: f.id.clone(),
            source: f.source.into(),
            title: f.title.clone(),
            url: f.url.clone(),
            claim_url: f.claim_url.clone(),
            ends: f.ends.clone(),
            licenses: f.licenses.clone(),
            keys: f.keys.iter().map(|k| mask(k)).collect(),
            status: Status::NeedsYou,
            detail: String::new(),
            first_seen: run_now,
            notified_at: None,
        };

        if let Some((st, det)) = f.pre_status.take() {
            offer.status = st;
            offer.detail = det;
            if let Origin::Thread(thread) | Origin::Post(thread) = &f.origin {
                state.seen_threads.insert(thread.clone());
            }
            println!("{}: {:?} {}", offer.id, offer.status, offer.title);
            upsert_offer(&mut state.offers, offer);
            continue;
        }

        if f.dungeonloot_claim {
            // Taking a DungeonLoot key spends it; take one only when this run can still redeem it.
            // Left unrecorded, the offer comes back next run.
            if keys_left == 0 || key_rate_limited {
                continue;
            }
            match sites::claim_dungeonloot_key(&accounts, &f.url) {
                Ok(sites::DungeonLootClaim::Key(key)) => {
                    f.keys.push(key);
                    offer.keys = f.keys.iter().map(|k| mask(k)).collect();
                }
                Ok(sites::DungeonLootClaim::OutOfStock) => {
                    offer.status = Status::NotFree;
                    offer.detail = "DungeonLoot 재고 소진 (0%)".into();
                    println!("{}: {:?} {}", offer.id, offer.status, offer.title);
                    upsert_offer(&mut state.offers, offer);
                    continue;
                }
                Ok(sites::DungeonLootClaim::NeedsHuman(reason)) => {
                    offer.status = Status::NeedsYou;
                    offer.detail = reason;
                    println!("{}: {:?} {}", offer.id, offer.status, offer.title);
                    upsert_offer(&mut state.offers, offer);
                    continue;
                }
                Err(e) => {
                    errors.push(format!("DungeonLoot({}): {e:#}", f.id));
                    offer.status = Status::NeedsYou;
                    offer.detail = format!("DungeonLoot 자동 수령 실패 · 직접 확인 필요 ({e})");
                    upsert_offer(&mut state.offers, offer);
                    continue;
                }
            }
        }

        let wanted: Vec<String> = f
            .licenses
            .iter()
            .filter(|l| !(l.starts_with("a/") && l[2..].parse::<u64>().is_ok_and(|id| owned.contains(&id))))
            .cloned()
            .collect();
        let fresh_keys: Vec<String> = f
            .keys
            .iter()
            .filter(|k| !state.tried_keys.contains(&key_id(k)))
            .cloned()
            .collect();

        // An offer the caps cannot finish this run is left unrecorded, so the next run picks it up again.
        if wanted.len() > licenses_left || fresh_keys.len() > keys_left || (!fresh_keys.is_empty() && key_rate_limited) {
            continue;
        }

        let mut retry = false;
        let mut details = Vec::new();
        let mut granted = false;
        let mut owned_any = !f.licenses.is_empty() && wanted.is_empty();

        if !wanted.is_empty() {
            let res = claim_licenses_smart(
                &http,
                &mut cache,
                &asf,
                &mut owned,
                &wanted,
                &mut licenses_left,
                args.dry_run,
            )?;
            granted |= res.granted;
            retry |= res.retry;
            owned_any |= res.owned_any;
            details.extend(res.details);
        }

        if !fresh_keys.is_empty() {
            let (k_granted, k_owned, k_retry, k_details) = redeem_keys(
                &asf,
                &mut state,
                &fresh_keys,
                &mut keys_left,
                &mut key_rate_limited,
                args.dry_run,
            )?;
            granted |= k_granted;
            owned_any |= k_owned;
            retry |= k_retry;
            details.extend(k_details);
        }

        if retry {
            println!("{}: {} (retry next run)", offer.id, details.join(" / "));
            continue;
        }

        if granted {
            offer.status = Status::Claimed;
            offer.detail = details.join("\n");
        } else if owned_any {
            offer.status = Status::Owned;
            offer.detail = details.join("\n");
        } else if !f.licenses.is_empty() || !f.keys.is_empty() {
            offer.status = Status::NotFree;
            offer.detail = details.join("\n");
        } else {
            let class = sites::classify_external_offer(
                &http,
                &mut cache,
                &owned,
                &f.title,
                &f.url,
                f.claim_url.as_deref(),
                &f.description,
                &f.instructions,
                &f.offer_type,
                run_now,
            );
            offer.status = class.status;
            offer.detail = class.detail;
            if class.claim_url.is_some() {
                offer.claim_url = class.claim_url;
            }
        }

        if let Origin::Thread(thread) | Origin::Post(thread) = &f.origin {
            state.seen_threads.insert(thread.clone());
        }
        println!("{}: {:?} {}", offer.id, offer.status, offer.title);
        upsert_offer(&mut state.offers, offer);
    }

    // Retry DungeonLoot waiting offers once accounts.json is configured (bounded by MAX_KEYS_PER_RUN).
    if accounts.dungeonloot.is_some() && !args.dry_run {
        for idx in 0..state.offers.len() {
            if keys_left == 0 || key_rate_limited {
                break;
            }
            if !state.offers[idx].id.starts_with("dungeonloot:")
                || state.offers[idx].status != Status::NeedsYou
                || !state.offers[idx].detail.contains("accounts.json")
            {
                continue;
            }
            let url = state.offers[idx].url.clone();
            match sites::claim_dungeonloot_key(&accounts, &url) {
                Ok(sites::DungeonLootClaim::Key(key)) => {
                    if !state.tried_keys.contains(&key_id(&key)) {
                        let (granted, owned_any, retry, details) = redeem_keys(
                            &asf,
                            &mut state,
                            std::slice::from_ref(&key),
                            &mut keys_left,
                            &mut key_rate_limited,
                            args.dry_run,
                        )?;
                        if !retry {
                            state.offers[idx].keys = vec![mask(&key)];
                            state.offers[idx].status = if granted {
                                Status::Claimed
                            } else if owned_any {
                                Status::Owned
                            } else {
                                Status::NotFree
                            };
                            state.offers[idx].detail = details.join("\n");
                        }
                    }
                }
                Ok(sites::DungeonLootClaim::OutOfStock) => {
                    state.offers[idx].status = Status::NotFree;
                    state.offers[idx].detail = "DungeonLoot 재고 소진 (0%)".into();
                }
                Ok(sites::DungeonLootClaim::NeedsHuman(reason)) => {
                    state.offers[idx].detail = reason;
                }
                Err(e) => {
                    errors.push(format!("DungeonLoot({}): {e:#}", state.offers[idx].id));
                }
            }
        }
    }

    // Batch-notify only when explicitly enabled via --notify-discord.
    let pending_indices: Vec<usize> = state
        .offers
        .iter()
        .enumerate()
        .filter(|(_, o)| o.status == Status::NeedsYou && o.notified_at.is_none())
        .map(|(i, _)| i)
        .collect();
    if args.notify_discord && !pending_indices.is_empty() {
        let notify_items: Vec<notify::NotifyItem> = pending_indices
            .iter()
            .map(|&i| {
                let o = &state.offers[i];
                notify::NotifyItem {
                    title: o.title.clone(),
                    source: o.source.clone(),
                    reason: if o.detail.is_empty() {
                        "로그인 또는 사람 확인 필요".into()
                    } else {
                        o.detail.clone()
                    },
                    url: o.claim_url.clone().unwrap_or_else(|| o.url.clone()),
                }
            })
            .collect();
        if args.dry_run {
            println!("dry run: would notify {} items via Discord", notify_items.len());
        } else if let Some(webhook) = notify::load_discord_webhook(args.discord_webhook_file.as_deref()) {
            match notify::send_human_needed_batch(&http, &webhook, &notify_items) {
                Ok(()) => {
                    let ts = now();
                    for &i in &pending_indices {
                        state.offers[i].status = Status::Notified;
                        state.offers[i].notified_at = Some(ts);
                    }
                    println!("Discord notification sent for {} offer(s)", pending_indices.len());
                }
                Err(e) => {
                    errors.push(format!("Discord 알림 실패: {e:#}"));
                }
            }
        } else {
            errors.push("Discord webhook 미설정 (LOAD_CREDENTIAL discord-webhook 확인 필요)".into());
        }
    }

    state.offers.sort_by(|a, b| b.first_seen.cmp(&a.first_seen));
    state.offers.truncate(KEEP_OFFERS);
    state.last_run = now();
    for e in &errors {
        eprintln!("{e}");
    }
    state.last_errors = errors;
    if !args.dry_run {
        save_state(&args.state, &state)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addlicense_output_separates_granted_from_refused() {
        let out = "<main> ID: app/440 | Status: OK | Items: app/440\n<main> ID: app/4622110 | Status: OK | Items: No apps or packages granted\n<main> ID: sub/9 | Status: RateLimited | Items: ";
        let got: Vec<(String, Grant)> = parse_addlicense(out).into_iter().map(|(l, g, _)| (l, g)).collect();
        assert!(got == vec![("a/440".into(), Grant::Granted), ("a/4622110".into(), Grant::NotGranted), ("s/9".into(), Grant::Retry)]);
    }

    #[test]
    fn posted_keys_are_found_and_placeholders_skipped() {
        let text = "선착순 Q7RZK-4M2PX-9WBTD 예시 XXXXX-XXXXX-XXXXX AAAAA-BBBBB-CCCCC";
        assert_eq!(keys_in(text), vec!["Q7RZK-4M2PX-9WBTD".to_string()]);
        assert_eq!(mask("Q7RZK-4M2PX-9WBTD"), "Q7RZK-•••••");
    }

    #[test]
    fn store_links_become_asf_licenses() {
        let text = r#"<a href="https://store.steampowered.com/app/4622110/x/">x</a> store.steampowered.com/sub/303386 store.steampowered.com/app/4622110 https://steamdb.info/sub/98765/ steam://install/777 AddFreeLicense(555) !addlicense asf a/888,sub/999"#;
        assert_eq!(
            licenses_in(text),
            vec![
                "a/4622110".to_string(),
                "s/303386".to_string(),
                "s/98765".to_string(),
                "a/777".to_string(),
                "s/555".to_string(),
                "a/888".to_string(),
                "s/999".to_string(),
            ]
        );
    }

    #[test]
    fn clien_rows_and_default_no_discord() {
        let cl = r#"<a class="list_subject" href="/service/board/jirum/19299738?od=T31" data-role="list-title-text"> [스팀] 테스트 게임 무료 배포 </a>
            <a class="list_subject" href="/service/board/jirum/19299739?od=T31" data-role="list-title-text"> [스팀] 50% 할인 세일 </a>"#;
        assert_eq!(
            board("clien").rows(cl),
            vec![("19299738".to_string(), "[스팀] 테스트 게임 무료 배포".to_string())]
        );
        let parsed = parse_args_from(["--dry-run"]).unwrap();
        assert!(!parsed.notify_discord);
        assert!(parsed.dry_run);
        let parsed_on = parse_args_from(["--notify-discord"]).unwrap();
        assert!(parsed_on.notify_discord);
    }

    fn board(key: &str) -> &'static Board {
        BOARDS.iter().find(|b| b.key == key).unwrap()
    }

    #[test]
    fn boards_open_only_free_titles() {
        let ruli = r#"<a class="subject_link deco" href="https://bbs.ruliweb.com/market/board/1020/read/109439?"> [스팀] Dead Age 2 (무료) <i class="icon-picture"></i> <span class="num_reply"> (7)</span> </a>
            <a class="subject_link deco" href="https://bbs.ruliweb.com/market/board/1020/read/109446?"> [공홈,스팀] 길드워2 확장팩 세일 / ~35% </a>"#;
        assert_eq!(board("ruliweb").rows(ruli), vec![("109439".to_string(), "[스팀] Dead Age 2 (무료) (7)".to_string())]);

        let qz = r#"<a href="/bbs/qb_saleinfo/views/2005200" class="subject-link "> [11번가] 송병장 대용량 핫팩 30개 (12,780원 / 무배) </a>
            <a href="/bbs/qb_saleinfo/views/2005300" class="subject-link "> [스팀] Foo (0원 / 무료) </a>
            <a href="/bbs/qb_saleinfo/views/2005301" class="subject-link "> [GOG] Bar (무료) </a>"#;
        assert_eq!(board("quasarzone").rows(qz), vec![("2005300".to_string(), "[스팀] Foo (0원 / 무료)".to_string())]);

        let arca = r#"<a class="title hybrid-title" href="/b/hotdeal/1?p=1"> 노티카 양말 <span class="info">[6]</span> </a> <a class="title hybrid-bottom"> <span class="deal-price">6,900원 </span> <span class="deal-delivery">무료 </span>
            <a class="title hybrid-title" href="/b/hotdeal/2?p=1"> 스팀 게임 배포 </a> <a class="title hybrid-bottom"> <span class="deal-price">0원 </span> <span class="deal-delivery">무료 </span>"#;
        assert_eq!(board("arca").rows(arca), vec![("2".to_string(), "스팀 게임 배포 0원".to_string())]);
    }

    #[test]
    fn a_post_is_claimed_from_its_body_and_deal_link_only() {
        let page = r#"<aside><a href="https://store.steampowered.com/app/10/">popular</a></aside>
            <div class="article-body"><table><a href="https://unsafelink.com/https://store.steampowered.com/app/4622110/x/">링크</a></table>
            <div class="fr-view article-content">키 Q7RZK-4M2PX-9WBTD</div></div><div class="vote-area"></div>
            <a href="https://store.steampowered.com/app/20/">next post</a>"#;
        let arca = board("arca");
        let post = between(page, arca.body.0, arca.body.1);
        assert_eq!(licenses_in(post), vec!["a/4622110".to_string()]);
        assert_eq!(keys_in(post), vec!["Q7RZK-4M2PX-9WBTD".to_string()]);
    }

    #[test]
    fn keylol_store_named_threads_are_not_steam_claims() {
        assert!(KEYLOL_OTHER_SITE.is_match("【Fanatical】地區限定限量免費領取《Vertical Drop Heroes HD》"));
        assert!(KEYLOL_OTHER_SITE.is_match("【gleam.io】完成任务免费领取《Dungeon Forge》"));
        assert!(KEYLOL_OTHER_SITE.is_match("【AWA外星人】跨月社区挑战"));
        assert!(!KEYLOL_OTHER_SITE.is_match("【Steam】限时免费领取《X》"));
        assert!(!KEYLOL_OTHER_SITE.is_match("《Ruins To Fortress》将转付费，现在还能直接免费入库"));
    }

    #[test]
    fn keylol_extracts_gleam_and_detects_permission_denied() {
        let gleam_html = r#"<td class="t_f" id="postmessage_1"><a href="https://gleam.io/jV2xh/free-steam-keys-of-dungeon-forge">link</a></td>"#;
        let (lics, keys, ext, pre) = parse_keylol_thread_body("【gleam.io】完成任务免费领取《Dungeon Forge》", gleam_html);
        assert!(lics.is_empty());
        assert!(keys.is_empty());
        assert_eq!(ext.as_deref(), Some("https://gleam.io/jV2xh/free-steam-keys-of-dungeon-forge"));
        assert!(pre.is_none());

        let denied = r#"<div id="messagetext">抱歉，本帖要求阅读权限高于 20 才能浏览</div>"#;
        let (_, _, _, pre2) = parse_keylol_thread_body("【freeanywhere】#222", denied);
        assert_eq!(pre2.unwrap().0, Status::NotFree);
    }

    #[test]
    fn old_state_json_deserializes_cleanly_with_defaults() {
        let old = r#"{
          "offers": [{
            "id": "gamerpower:1",
            "source": "GamerPower",
            "title": "Test",
            "url": "https://example.com",
            "status": "needs_you",
            "detail": "",
            "first_seen": 100
          }],
          "seen_threads": [],
          "tried_keys": [],
          "last_run": 100,
          "last_errors": []
        }"#;
        let st: State = serde_json::from_str(old).unwrap();
        assert_eq!(st.schema_version, 0);
        assert_eq!(st.offers.len(), 1);
        assert_eq!(st.offers[0].status, Status::NeedsYou);
        assert!(st.offers[0].claim_url.is_none());
        assert!(st.offers[0].notified_at.is_none());
    }

    #[test]
    fn non_steam_offers_are_classified_as_not_steam() {
        let http = reqwest::blocking::Client::new();
        let mut cache = sites::SteamCache::default();
        let owned = HashSet::new();

        let bungie = sites::classify_external_offer(
            &http, &mut cache, &owned,
            "Destiny 2: Be True Emblem Code",
            "https://www.bungie.net/7/en/codes/redeem",
            None, "", "", "DLC", 1_700_000_000,
        );
        assert_eq!(bungie.status, Status::NotSteam);

        let ig_freebie = sites::classify_external_offer(
            &http, &mut cache, &owned,
            "My Darkest Witch",
            "https://freebies.indiegala.com/my-darkest-witch",
            None, "", "", "Game", 1_700_000_000,
        );
        assert_eq!(ig_freebie.status, Status::NotSteam);

        let ingame = sites::classify_external_offer(
            &http, &mut cache, &owned,
            "Overstep Skin Key Giveaway",
            "https://www.alienwarearena.com/ucf/show/2100863/x",
            None,
            "Please note you must redeem this key in-game.",
            "Follow instructions (Not a Steam key)",
            "DLC",
            1_700_000_000,
        );
        assert_eq!(ingame.status, Status::NotSteam);
    }

    #[test]
    fn gamerpower_route_cache_hits_within_14_days_and_expires_after() {
        let mut routes = HashMap::new();
        let open = "https://www.gamerpower.com/open/example";
        let t0 = 1_700_000_000;

        // Failed lookup is not cached.
        let miss = resolve_gamerpower_route(&mut routes, open, t0, |_| None);
        assert_eq!(miss, open);
        assert!(routes.is_empty());

        // Successful lookup is cached.
        let resolved = resolve_gamerpower_route(&mut routes, open, t0, |_| {
            Some("https://store.steampowered.com/app/12345/".into())
        });
        assert_eq!(resolved, "https://store.steampowered.com/app/12345/");
        assert_eq!(routes.len(), 1);

        // Within 14 days: closure must not be called.
        let cached = resolve_gamerpower_route(&mut routes, open, t0 + ROUTE_CACHE_TTL_SECS - 1, |_| {
            panic!("cache hit should not call fetch")
        });
        assert_eq!(cached, "https://store.steampowered.com/app/12345/");

        // At 14 days: expired and re-fetched.
        let refreshed = resolve_gamerpower_route(&mut routes, open, t0 + ROUTE_CACHE_TTL_SECS, |_| {
            Some("https://www.fanatical.com/en/game/example".into())
        });
        assert_eq!(refreshed, "https://www.fanatical.com/en/game/example");

        // Prune drops expired entries only.
        routes.insert(
            "https://www.gamerpower.com/open/stale".into(),
            CachedRoute {
                url: "https://example.com".into(),
                checked_at: t0,
            },
        );
        prune_route_cache(&mut routes, t0 + ROUTE_CACHE_TTL_SECS + 10);
        assert_eq!(routes.len(), 1);
        assert!(routes.contains_key(open));
    }

    #[test]
    fn cross_source_dedup_collapses_fanatical_igb_keylol_and_preserves_distinct_dlcs() {
        let igb_offer = Offer {
            id: "igb:vertical-drop-heroes-hd-is-free-on-fanatical".into(),
            source: "IndieGameBundles".into(),
            title: "Vertical Drop Heroes HD is free on Fanatical".into(),
            url: "https://www.indiegamebundles.com/vertical-drop-heroes-hd-is-free-on-fanatical/".into(),
            claim_url: Some("https://www.fanatical.com/en/game/vertical-drop-heroes-hd".into()),
            ends: None,
            licenses: Vec::new(),
            keys: Vec::new(),
            status: Status::NeedsYou,
            detail: "Fanatical API 403 · 직접 확인 필요".into(),
            first_seen: 100,
            notified_at: None,
        };
        let gp_offer = Offer {
            id: "gamerpower:3859".into(),
            source: "GamerPower".into(),
            title: "Vertical Drop Heroes HD Giveaway".into(),
            url: "https://www.fanatical.com/en/game/vertical-drop-heroes-hd".into(),
            claim_url: Some("https://www.fanatical.com/en/game/vertical-drop-heroes-hd".into()),
            ends: None,
            licenses: Vec::new(),
            keys: Vec::new(),
            status: Status::RegionLocked,
            detail: "Fanatical 한국(KR) 활성화 제한".into(),
            first_seen: 90,
            notified_at: None,
        };
        let keylol_offer = Offer {
            id: "keylol:t999".into(),
            source: "Keylol".into(),
            title: "【Fanatical】地區限定限量免費領取《Vertical Drop Heroes HD》".into(),
            url: "https://keylol.com/t999-1-1".into(),
            claim_url: None,
            ends: None,
            licenses: Vec::new(),
            keys: Vec::new(),
            status: Status::NeedsYou,
            detail: "Fanatical 로그인·Turnstile 확인 필요".into(),
            first_seen: 80,
            notified_at: None,
        };
        let mut offers = vec![igb_offer, gp_offer, keylol_offer];
        deduplicate_offers(&mut offers);
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].status, Status::RegionLocked);
        assert_eq!(offers[0].id, "gamerpower:3859");
        assert_eq!(offers[0].first_seen, 100);

        // Distinct DLCs must NOT collapse into one offer.
        let dlc_a = Offer {
            id: "gamerpower:10".into(),
            source: "GamerPower".into(),
            title: "World of Warships — Starter Pack".into(),
            url: "https://store.steampowered.com/app/100001/".into(),
            claim_url: None,
            ends: None,
            licenses: vec!["a/100001".into()],
            keys: Vec::new(),
            status: Status::Claimed,
            detail: "ok".into(),
            first_seen: 100,
            notified_at: None,
        };
        let dlc_b = Offer {
            id: "gamerpower:11".into(),
            source: "GamerPower".into(),
            title: "World of Warships — Holiday Pack".into(),
            url: "https://store.steampowered.com/app/100002/".into(),
            claim_url: None,
            ends: None,
            licenses: vec!["a/100002".into()],
            keys: Vec::new(),
            status: Status::Claimed,
            detail: "ok".into(),
            first_seen: 101,
            notified_at: None,
        };
        let same_steam = Offer {
            id: "igb:starter".into(),
            source: "IndieGameBundles".into(),
            title: "Starter Pack Free".into(),
            url: "https://www.indiegamebundles.com/starter/".into(),
            claim_url: None,
            ends: None,
            licenses: vec!["a/100001".into()],
            keys: Vec::new(),
            status: Status::Owned,
            detail: "owned".into(),
            first_seen: 102,
            notified_at: None,
        };
        let mut dlc_offers = vec![dlc_a, dlc_b, same_steam];
        deduplicate_offers(&mut dlc_offers);
        assert_eq!(dlc_offers.len(), 2);
        assert_eq!(dlc_offers[0].status, Status::Claimed);
    }
}
