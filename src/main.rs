//! Finds free Steam games and keys announced outside Steam's own free-package feed and claims what
//! needs no person: Steam store promotions (ASF `addlicense`) and keys posted as plain text (ASF
//! `redeem`). Offers that need a site login or a human check are listed for the owner with a link.
//! The avr dashboard reads the state file this writes.

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const UA: &str = "Mozilla/5.0 (X11; Linux aarch64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Safari/537.36";
// Steam grants at most about 50 free licenses an hour and FreePackages already spends up to 25 of
// them every 90 minutes; at two runs an hour these caps leave it room.
const MAX_LICENSES_PER_RUN: usize = 10;
// Too many failed key activations lock redemption for an hour.
const MAX_KEYS_PER_RUN: usize = 3;
const MAX_THREADS_PER_RUN: usize = 12;
const KEEP_OFFERS: usize = 200;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum Status {
    Claimed,
    Owned,
    NotFree,
    Failed,
    NeedsYou,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Offer {
    id: String,
    source: String,
    title: String,
    url: String,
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
}

#[derive(Serialize, Deserialize, Default)]
struct State {
    offers: Vec<Offer>,
    #[serde(default)]
    seen_threads: BTreeSet<String>,
    #[serde(default)]
    tried_keys: BTreeSet<String>,
    #[serde(default)]
    last_run: u64,
    #[serde(default)]
    last_errors: Vec<String>,
}

/// One announcement before anything is done about it.
struct Found {
    id: String,
    source: &'static str,
    title: String,
    url: String,
    ends: Option<String>,
    licenses: Vec<String>,
    keys: Vec<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

static STORE_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"store\.steampowered\.com/(app|sub)/(\d{1,10})").unwrap());
static STEAM_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[A-Z0-9]{5}-[A-Z0-9]{5}-[A-Z0-9]{5}(?:-[A-Z0-9]{5}-[A-Z0-9]{5})?\b").unwrap()
});

fn licenses_in(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in STORE_LINK.captures_iter(text) {
        let l = format!("{}/{}", if &c[1] == "app" { "a" } else { "s" }, &c[2]);
        if !out.contains(&l) {
            out.push(l);
        }
    }
    out
}

fn keys_in(text: &str) -> Vec<String> {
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

// ------------------------------------------------------------------ sources

#[derive(Deserialize)]
struct GamerPower {
    id: u64,
    title: String,
    #[serde(default)]
    end_date: String,
    #[serde(default)]
    status: String,
    open_giveaway_url: String,
}

fn gamerpower(http: &reqwest::blocking::Client, known: &HashSet<String>) -> Result<Vec<Found>> {
    let list: Vec<GamerPower> = http
        .get("https://www.gamerpower.com/api/giveaways?platform=steam")
        .send()?
        .error_for_status()?
        .json()?;
    let mut out = Vec::new();
    for g in list {
        let id = format!("gamerpower:{}", g.id);
        if known.contains(&id) || !g.status.eq_ignore_ascii_case("active") {
            continue;
        }
        // The open link redirects to the page that hands the game out; only a Steam store page can be
        // claimed here.
        let landing = http.get(&g.open_giveaway_url).send().map(|r| r.url().to_string()).unwrap_or_default();
        let licenses = if landing.contains("store.steampowered.com/") { licenses_in(&landing) } else { Vec::new() };
        out.push(Found {
            id,
            source: "GamerPower",
            title: g.title,
            url: if landing.is_empty() { g.open_giveaway_url } else { landing },
            ends: (!g.end_date.is_empty() && g.end_date != "N/A").then_some(g.end_date),
            licenses,
            keys: Vec::new(),
        });
    }
    Ok(out)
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
        let post = KEYLOL_FIRST_POST.captures(&body).map(|p| p[1].to_string()).unwrap_or_default();
        // Titles often name only the game; a thread that names no other site points at the Steam store.
        let on_steam = !KEYLOL_OTHER_SITE.is_match(&title);
        out.push(Found {
            id: format!("keylol:{tid}"),
            source: "Keylol",
            title,
            url,
            ends: None,
            licenses: if on_steam { licenses_in(&post) } else { Vec::new() },
            keys: keys_in(&post),
        });
    }
    Ok(out)
}

static DC_POST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"href="/mgallery/board/view/\?id=steam&no=(\d+)[^"]*"[^>]*>\s*(?:<em[^>]*></em>)?([^<]{1,120})</a>"#).unwrap()
});
static DC_GIVEAWAY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"나눔|키|무료|선착순|뿌|공짜|배포|증정|free").unwrap());
static DC_BODY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<div class="write_div"[^>]*>(.*?)<div class="btn_recommend_box"#).unwrap());

/// Steam minor gallery on DC Inside: people post keys and store links in giveaway threads.
fn dcinside(http: &reqwest::blocking::Client, seen: &BTreeSet<String>) -> Result<Vec<Found>> {
    let page = http.get("https://gall.dcinside.com/mgallery/board/lists/?id=steam").send()?.error_for_status()?.text()?;
    let mut out = Vec::new();
    for c in DC_POST.captures_iter(&page) {
        let (no, title) = (format!("dc{}", &c[1]), c[2].trim().to_string());
        if seen.contains(&no) || !DC_GIVEAWAY.is_match(&title) || out.iter().any(|f: &Found| f.id.ends_with(&no)) {
            continue;
        }
        if out.len() >= MAX_THREADS_PER_RUN {
            break;
        }
        let url = format!("https://gall.dcinside.com/mgallery/board/view/?id=steam&no={}", &c[1]);
        let body = http.get(&url).header(reqwest::header::REFERER, "https://gall.dcinside.com/").send()?.error_for_status()?.text()?;
        let post = DC_BODY.captures(&body).map(|p| p[1].to_string()).unwrap_or_default();
        out.push(Found { id: format!("dcinside:{no}"), source: "디시 스팀 갤러리", title, url, ends: None, licenses: licenses_in(&post), keys: keys_in(&post) });
    }
    Ok(out)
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
#[derive(PartialEq, Eq, Clone, Copy)]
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

// ------------------------------------------------------------------ run

struct Args {
    state: PathBuf,
    asf_config: PathBuf,
    ipc: String,
    bot: String,
    dry_run: bool,
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        state: PathBuf::from("/var/lib/freegames/state.json"),
        asf_config: PathBuf::from("/opt/asf/config/ASF.json"),
        ipc: "http://127.0.0.1:1242".into(),
        bot: "main".into(),
        dry_run: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--state" => args.state = it.next().context("--state needs a path")?.into(),
            "--asf-config" => args.asf_config = it.next().context("--asf-config needs a path")?.into(),
            "--ipc" => args.ipc = it.next().context("--ipc needs a URL")?,
            "--bot" => args.bot = it.next().context("--bot needs a name")?,
            "--dry-run" => args.dry_run = true,
            other => bail!("unknown argument {other}"),
        }
    }
    Ok(args)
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

    let known: HashSet<String> = state.offers.iter().map(|o| o.id.clone()).collect();
    let mut errors = Vec::new();
    let mut found = Vec::new();
    match gamerpower(&http, &known) {
        Ok(f) => found.extend(f),
        Err(e) => errors.push(format!("GamerPower: {e:#}")),
    }
    match keylol(&http, &state.seen_threads) {
        Ok(f) => found.extend(f),
        Err(e) => errors.push(format!("Keylol: {e:#}")),
    }
    match dcinside(&http, &state.seen_threads) {
        Ok(f) => found.extend(f),
        Err(e) => errors.push(format!("DC Inside: {e:#}")),
    }

    let owned = asf.owned_apps()?;
    let (mut licenses_left, mut keys_left) = (MAX_LICENSES_PER_RUN, MAX_KEYS_PER_RUN);
    let mut key_rate_limited = false;
    for f in found {
        // A board post with nothing to claim is chatter, not an offer worth listing.
        if let Some(no) = f.id.strip_prefix("dcinside:") {
            if f.licenses.is_empty() && f.keys.is_empty() {
                state.seen_threads.insert(no.to_string());
                continue;
            }
        }
        let wanted: Vec<String> = f
            .licenses
            .iter()
            .filter(|l| !(l.starts_with("a/") && l[2..].parse::<u64>().is_ok_and(|id| owned.contains(&id))))
            .cloned()
            .collect();
        let fresh_keys: Vec<String> = f.keys.iter().filter(|k| !state.tried_keys.contains(&key_id(k))).cloned().collect();
        // An offer the caps cannot finish this run is left unrecorded, so the next run picks it up again.
        if wanted.len() > licenses_left || (fresh_keys.len() > keys_left) || (!fresh_keys.is_empty() && key_rate_limited) {
            continue;
        }
        let mut offer = Offer {
            id: f.id.clone(),
            source: f.source.into(),
            title: f.title,
            url: f.url,
            ends: f.ends,
            licenses: f.licenses.clone(),
            keys: f.keys.iter().map(|k| mask(k)).collect(),
            status: Status::NeedsYou,
            detail: String::new(),
            first_seen: now(),
        };
        let mut retry = false;
        let mut details = Vec::new();
        let mut granted = false;
        let mut owned_any = !f.licenses.is_empty() && wanted.is_empty();
        if !wanted.is_empty() {
            licenses_left -= wanted.len();
            let cmd = format!("addlicense {} {}", asf.bot, wanted.join(","));
            if args.dry_run {
                details.push(format!("dry run: {cmd}"));
                retry = true;
            } else {
                let out = asf.command(&cmd)?;
                for (_, grant, line) in parse_addlicense(&out) {
                    granted |= grant == Grant::Granted;
                    retry |= grant == Grant::Retry;
                    details.push(line);
                }
            }
        }
        for key in &fresh_keys {
            keys_left -= 1;
            if args.dry_run {
                details.push(format!("dry run: redeem {}", mask(key)));
                retry = true;
                continue;
            }
            let out = asf.command(&format!("redeem {} {}", asf.bot, key))?.replace(key.as_str(), &mask(key));
            let status = KEY_STATUS.captures(&out).map(|c| c[1].to_string()).unwrap_or_default();
            match status.as_str() {
                "OK" => granted = true,
                "AlreadyPurchased" => owned_any = true,
                "RateLimited" => {
                    key_rate_limited = true;
                    retry = true;
                }
                _ => {}
            }
            if status != "RateLimited" {
                state.tried_keys.insert(key_id(key));
            }
            details.push(out);
        }
        if retry {
            println!("{}: {} (retry next run)", offer.id, details.join(" / "));
            continue;
        }
        offer.status = if granted {
            Status::Claimed
        } else if owned_any {
            Status::Owned
        } else if !f.licenses.is_empty() || !f.keys.is_empty() {
            Status::NotFree
        } else {
            Status::NeedsYou
        };
        offer.detail = details.join("\n");
        if let Some(thread) = f.id.strip_prefix("keylol:").or_else(|| f.id.strip_prefix("dcinside:")) {
            state.seen_threads.insert(thread.to_string());
        }
        println!("{}: {:?} {}", offer.id, offer.status, offer.title);
        state.offers.push(offer);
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
        let text = r#"<a href="https://store.steampowered.com/app/4622110/x/">x</a> store.steampowered.com/sub/303386 store.steampowered.com/app/4622110"#;
        assert_eq!(licenses_in(text), vec!["a/4622110".to_string(), "s/303386".to_string()]);
    }

    #[test]
    fn keylol_store_named_threads_are_not_steam_claims() {
        assert!(KEYLOL_OTHER_SITE.is_match("【Fanatical】地區限定限量免費領取《Vertical Drop Heroes HD》"));
        assert!(KEYLOL_OTHER_SITE.is_match("【gleam.io】完成任务免费领取《Dungeon Forge》"));
        assert!(KEYLOL_OTHER_SITE.is_match("【AWA外星人】跨月社区挑战"));
        assert!(!KEYLOL_OTHER_SITE.is_match("【Steam】限时免费领取《X》"));
        assert!(!KEYLOL_OTHER_SITE.is_match("《Ruins To Fortress》将转付费，现在还能直接免费入库"));
    }
}
