//! Store giveaways claimed with the owner's exported browser sign-ins: GOG's weekly giveaway,
//! IndieGala freebies, the keys of completed Fanatical giveaway orders, Alienware Arena Game Vault
//! / assigned Steam keys and AliExpress's daily check-in coins; the Unity Asset Store's weekly gift
//! is found and checked against the account here, while its checkout is left to a browser. Every
//! call goes out through the home address the sessions were made on.

use crate::{Offer, SigninCause, Status, StoreRun, UnitySelection, plain};
use anyhow::{Context, Result, bail};
use md5::{Digest, Md5};
use regex::Regex;
use reqwest::cookie::{CookieStore, Jar};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// The exported sessions come from the owner's Chromium on Windows.
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

/// One cookie as Chrome DevTools exports it; `expires` is Unix seconds, or -1 for a session cookie.
#[derive(Deserialize)]
struct Cookie {
    name: String,
    value: String,
    domain: String,
    #[serde(default = "root")]
    path: String,
    #[serde(default)]
    expires: f64,
    #[serde(default)]
    secure: bool,
}

fn root() -> String {
    "/".into()
}

/// A store sign-in: an HTTP client carrying the exported cookies.
pub struct Session {
    http: reqwest::blocking::Client,
    jar: Arc<Jar>,
    cookies: Vec<Cookie>,
}

impl Session {
    /// Loads `<dir>/<store>.json`; None when the owner has not exported that store.
    pub fn load(dir: &Path, store: &str) -> Result<Option<Self>> {
        let path = dir.join(format!("{store}.json"));
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let cookies: Vec<Cookie> =
            serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
        let jar = Arc::new(Jar::default());
        let now = crate::now() as f64;
        for c in cookies
            .iter()
            .filter(|c| c.expires <= 0.0 || c.expires > now)
        {
            let host = c.domain.trim_start_matches('.');
            let domain = if c.domain.starts_with('.') {
                format!("; Domain={host}")
            } else {
                String::new()
            };
            let secure = if c.secure { "; Secure" } else { "" };
            jar.add_cookie_str(
                &format!("{}={}{domain}; Path={}{secure}", c.name, c.value, c.path),
                &format!("https://{host}{}", c.path).parse()?,
            );
        }
        let http = crate::net::home()
            .cookie_provider(jar.clone())
            .user_agent(BROWSER_UA)
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Some(Self { http, jar, cookies }))
    }

    pub fn get(&self, url: &str) -> Result<String> {
        Ok(self.http.get(url).send()?.error_for_status()?.text()?)
    }

    fn cookie(&self, name: &str) -> Option<&str> {
        self.cookies
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.value.as_str())
    }

    /// A cookie as the jar sends it to `url` now, including any the site set during this pass.
    fn live_cookie(&self, url: &str, name: &str) -> Option<String> {
        let header = self.jar.cookies(&url.parse().ok()?)?;
        header.to_str().ok()?.split("; ").find_map(|pair| {
            pair.strip_prefix(name)?
                .strip_prefix('=')
                .map(str::to_string)
        })
    }
}

fn signin(store: &str, source: &str, url: &str) -> Offer {
    Offer::new(
        format!("signin:{store}"),
        source,
        format!("{source} 로그인 필요"),
        url.into(),
        Status::NeedsYou,
        format!("‘화면 열기’로 {source}에 로그인해 주시면 저장해 두고 이어서 진행할게요."),
    )
}

/// Whether `<dir>/<store>.json` was written after `at` (Unix seconds): the owner pushed it again.
pub fn jar_pushed_after(dir: &Path, store: &str, at: u64) -> bool {
    std::fs::metadata(dir.join(format!("{store}.json")))
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.duration_since(UNIX_EPOCH).is_ok_and(|d| d.as_secs() > at))
}

/// Runs one store pass, turning a failure into an error line for the tab.
fn pass(
    store: &str,
    source: &str,
    login: &str,
    dir: &Path,
    body: impl FnOnce(&Session, &mut StoreRun) -> Result<()>,
) -> StoreRun {
    let mut run = StoreRun::default();
    match Session::load(dir, store) {
        Ok(None) => run.offers.push(signin(store, source, login)),
        Ok(Some(session)) => {
            if let Err(e) = body(&session, &mut run) {
                run.errors.push(format!("{source}: {e:#}"));
            }
        }
        Err(e) => run.errors.push(format!("{source}: {e:#}")),
    }
    run
}

// ------------------------------------------------------------------ GOG

static GOG_GIVEAWAY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"class="giveaway__overlay-link" href="https://www\.gog\.com/(?:[a-z]{2}/)?game/([a-z0-9_]+)""#).unwrap()
});

/// `dead_age_2` -> `Dead Age 2`.
fn title_from_slug(slug: &str, sep: char) -> String {
    slug.split(sep)
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

const GOG: &str = "https://www.gog.com";
pub const GOG_NEWSLETTERS_FILE: &str = "gog-newsletters.json";

static GOG_LISTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)gogData\.subscriptionLists = (\[.*?\]);").unwrap());

#[derive(Serialize, Deserialize)]
struct GogList {
    id: String,
    active: bool,
}

/// The e-mail lists the subscriptions page shows, as the page's own script reads them.
fn parse_gog_lists(html: &str) -> Result<Vec<GogList>> {
    let lists = GOG_LISTS
        .captures(html)
        .context("the GOG subscriptions page carries no list data")?;
    Ok(serde_json::from_str(&lists[1])?)
}

fn gog_lists(s: &Session, base: &str) -> Result<Vec<GogList>> {
    let page = s
        .http
        .get(format!("{base}/en/account/settings/subscriptions"))
        .send()?
        .error_for_status()?
        .text()?;
    parse_gog_lists(&page)
}

/// Lists a claim switched on; the ones the owner had on before stay on.
fn switched_on(before: &[GogList], after: &[GogList]) -> Vec<String> {
    after
        .iter()
        .filter(|a| a.active && !before.iter().any(|b| b.id == a.id && b.active))
        .map(|a| a.id.clone())
        .collect()
}

/// Keeps the lists as they were before a claim until the claim's sign-ups are switched off.
fn save_newsletter_snapshot(path: &Path, before: &[GogList]) -> Result<()> {
    std::fs::write(path, serde_json::to_vec(before)?)
        .with_context(|| format!("writing {}", path.display()))
}

/// Switches off the lists switched on since the kept snapshot, then drops it; a failure keeps it
/// for the next pass. Returns how many lists were switched off.
fn roll_back_newsletters(s: &Session, base: &str, path: &Path) -> Result<usize> {
    let before: Vec<GogList> = match std::fs::read(path) {
        Ok(raw) => {
            serde_json::from_slice(&raw).with_context(|| format!("parsing {}", path.display()))?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let added = switched_on(&before, &gog_lists(s, base)?);
    for id in &added {
        s.http
            .post(format!(
                "{base}/account/save_newsletter_subscription/{id}/0"
            ))
            .send()?
            .error_for_status()?;
    }
    std::fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
    Ok(added.len())
}

/// Whether this account took the running giveaway; None when GOG runs none.
fn gog_claimed(s: &Session) -> Result<Option<bool>> {
    let resp = s.http.get("https://www.gog.com/giveaway/status").send()?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let doc: Value = resp.error_for_status()?.json()?;
    Ok(Some(doc["isClaimed"] == true))
}

/// GOG's homepage giveaway, claimed when the account has not taken it. Claiming signs the account
/// up for GOG's newsletter; `newsletters` keeps the lists from before the claim until the account
/// page's own switch has taken that back.
pub fn gog(dir: &Path, newsletters: &Path, settled: &HashSet<String>) -> StoreRun {
    pass("gog", "GOG", "https://www.gog.com/", dir, |s, run| {
        let account: Value = s
            .http
            .get("https://menu.gog.com/v1/account/basic")
            .send()?
            .error_for_status()?
            .json()?;
        if account["isLoggedIn"] != true {
            run.offers
                .push(signin("gog", "GOG", "https://www.gog.com/"));
            return Ok(());
        }
        if let Err(e) = roll_back_newsletters(s, GOG, newsletters) {
            run.errors.push(format!("GOG 메일 구독 해제: {e:#}"));
        }
        let home = s
            .http
            .get("https://www.gog.com/en")
            .send()?
            .error_for_status()?
            .text()?;
        let Some(slug) = GOG_GIVEAWAY.captures(&home).map(|c| c[1].to_string()) else {
            return Ok(());
        };
        let id = format!("gog:{slug}");
        if settled.contains(&id) {
            return Ok(());
        }
        let (status, detail) = match gog_claimed(s)? {
            None => return Ok(()),
            Some(true) => (Status::Owned, "이미 GOG 라이브러리에 있음".to_string()),
            Some(false) => {
                if !newsletters.exists() {
                    save_newsletter_snapshot(newsletters, &gog_lists(s, GOG)?)?;
                }
                let resp = s.http.post(format!("{GOG}/giveaway/claim")).send()?;
                let answer = format!("{} {}", resp.status(), resp.text()?);
                if gog_claimed(s)? == Some(true) {
                    let undone = match roll_back_newsletters(s, GOG, newsletters) {
                        Ok(n) => format!("받기로 켜진 메일 구독 {n}개 해제"),
                        Err(e) => {
                            run.errors.push(format!("GOG 메일 구독 해제: {e:#}"));
                            "메일 구독 해제는 다음 확인 때 다시 시도".to_string()
                        }
                    };
                    (Status::Claimed, format!("GOG 배포 받기 완료 · {undone}"))
                } else {
                    (
                        Status::Failed,
                        format!(
                            "GOG 받기 응답 {} · 다음 확인 때 다시 시도",
                            answer.chars().take(120).collect::<String>()
                        ),
                    )
                }
            }
        };
        run.offers.push(Offer::new(
            id,
            "GOG",
            title_from_slug(&slug, '_'),
            format!("https://www.gog.com/en/game/{slug}"),
            status,
            detail,
        ));
        Ok(())
    })
}

// ------------------------------------------------------------------ IndieGala

static IG_FREEBIE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"href="https://freebies\.indiegala\.com/([a-z0-9-]+)/?""#).unwrap()
});
static IG_ADD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"/developers/ajax/add-to-library/[0-9a-f-]+/[a-z0-9-]+/freebies").unwrap()
});
static IG_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<h1[^>]*>(.*?)</h1>").unwrap());

/// What IndieGala's add-to-library call answers (the page's own `addToLibrary` reads the same).
fn indiegala_outcome(answer: &str) -> (Status, String) {
    match answer {
        "ok" => (Status::Claimed, "IndieGala 라이브러리에 추가".into()),
        "added" => (Status::Owned, "이미 IndieGala 라이브러리에 있음".into()),
        other => (
            Status::Failed,
            format!("IndieGala 추가 응답 '{other}' · 다음 확인 때 다시 시도"),
        ),
    }
}

fn indiegala_owned(page: &str) -> bool {
    plain(page)
        .to_ascii_lowercase()
        .contains("just go to your library")
}

/// Every freebie on freebies.indiegala.com, added to the IndieGala library.
pub fn indiegala(dir: &Path, settled: &HashSet<String>) -> StoreRun {
    pass(
        "indiegala",
        "IndieGala",
        "https://www.indiegala.com/login",
        dir,
        |s, run| {
            let list = s
                .http
                .get("https://freebies.indiegala.com/")
                .send()?
                .error_for_status()?
                .text()?;
            let mut slugs: Vec<String> = Vec::new();
            for c in IG_FREEBIE.captures_iter(&list) {
                if !slugs.contains(&c[1].to_string()) {
                    slugs.push(c[1].to_string());
                }
            }
            let csrf = s.cookie("csrftoken").unwrap_or_default().to_string();
            for slug in slugs {
                let id = format!("indiegala:{slug}");
                if settled.contains(&id) {
                    continue;
                }
                let url = format!("https://freebies.indiegala.com/{slug}");
                let page = s.http.get(&url).send()?.error_for_status()?.text()?;
                let title = IG_TITLE
                    .captures(&page)
                    .map(|c| plain(&c[1]))
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| title_from_slug(&slug, '-'));
                let Some(add) = IG_ADD.find(&page) else {
                    if indiegala_owned(&page) {
                        run.offers.push(Offer::new(
                            id,
                            "IndieGala",
                            title,
                            url,
                            Status::Owned,
                            "이미 IndieGala 라이브러리에 있음".into(),
                        ));
                    }
                    continue;
                };
                let answer: Value = s
                    .http
                    .post(format!("https://freebies.indiegala.com{}", add.as_str()))
                    .header("X-CSRFToken", &csrf)
                    .header("X-CSRF-Token", &csrf)
                    .header("X-Requested-With", "XMLHttpRequest")
                    .header(reqwest::header::REFERER, &url)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .send()?
                    .error_for_status()?
                    .json()?;
                let answer = answer["status"].as_str().unwrap_or_default();
                if answer == "login" {
                    run.offers.push(signin(
                        "indiegala",
                        "IndieGala",
                        "https://www.indiegala.com/login",
                    ));
                    return Ok(());
                }
                let (status, detail) = indiegala_outcome(answer);
                run.offers
                    .push(Offer::new(id, "IndieGala", title, url, status, detail));
            }
            Ok(())
        },
    )
}

// ------------------------------------------------------------------ AliExpress

const ACS: &str = "https://acs.aliexpress.com";
const COIN_PAGE: &str = "https://m.aliexpress.com/p/coin-index/index.html";
// What the coin page's own script sends with its check-in calls.
const MTOP_APP_KEY: &str = "24815441";
const COIN_ASAC: &str = "2E2280406IM61M8MG1F2FB";
const COIN_PLAY_CODE: &str = "COIN_CHANNEL_2.0";
const SIGN_LIST: &str = "mtop.aliexpress.coin.channel.sign.list";
const SIGN_EXECUTE: &str = "mtop.aliexpress.coin.channel.sign.execute";
// coin-index/2.3.88/index.js reads data.result.manualReceivePrizeList from this query and
// receives an offered prize with prizeRecordId and playCode.
const SIGN_MODEL_QUERY_LIST: &str = "mtop.aliexpress.social.interactive.sign.model.query.list";
const SIGN_RECEIVE_PRIZE: &str = "mtop.aliexpress.social.interactive.sign.user.receive.prize";

#[derive(Debug, PartialEq)]
struct MtopStop {
    reason: String,
    cause: SigninCause,
}

/// How AliExpress's mtop gateway answered one call.
#[derive(Debug, PartialEq)]
enum Mtop {
    Done(Value),
    /// The request token ran out; the answer carries a fresh one in its cookies.
    Token,
    /// Anything else, such as a lost sign-in or a slider; only the owner can clear it.
    Stop(MtopStop),
}

pub(crate) fn classify_mtop_ret<'a>(entries: impl IntoIterator<Item = &'a str>) -> SigninCause {
    let mut cause = SigninCause::Unknown;
    for entry in entries {
        let code = entry.split("::").next().unwrap_or(entry).trim();
        match code {
            "RGV587_ERROR" | "FAIL_BIZ_RISK_CONTROL" | "FAIL_SYS_USER_VALIDATE" => {
                return SigninCause::Risk;
            }
            "FAIL_SYS_SESSION_EXPIRED" => {
                cause = SigninCause::SessionExpired;
            }
            _ => {}
        }
    }
    cause
}

fn mtop_answer(doc: &Value) -> Mtop {
    let entries: Vec<&str> = doc["ret"]
        .as_array()
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let ret = entries.join(",");
    if ret.starts_with("SUCCESS") {
        Mtop::Done(doc["data"].clone())
    } else if ret.contains("FAIL_SYS_TOKEN_EXOIRED") || ret.contains("FAIL_SYS_TOKEN_EMPTY") {
        Mtop::Token
    } else if ret.is_empty() {
        Mtop::Stop(MtopStop {
            reason: "빈 mtop 응답".into(),
            cause: SigninCause::Unknown,
        })
    } else {
        let cause = classify_mtop_ret(entries);
        Mtop::Stop(MtopStop { reason: ret, cause })
    }
}

/// The signature mtop's own client puts on a call: the session's request token, the time, the
/// app key and the data.
fn mtop_sign(token: &str, t: &str, data: &str) -> String {
    hex::encode(Md5::digest(format!("{token}&{t}&{MTOP_APP_KEY}&{data}")))
}

/// One call the way the coin page makes it; a token-expired answer is retried once with the
/// token it set. Ok(Err) carries an answer only the owner can clear; Err is a failed request or a
/// server error.
fn mtop(
    s: &Session,
    acs: &str,
    api: &str,
    data: &Value,
) -> Result<std::result::Result<Value, MtopStop>> {
    let data = data.to_string();
    let call = || -> Result<Mtop> {
        let cookie = s.live_cookie(acs, "_m_h5_tk").unwrap_or_default();
        let token = cookie.split('_').next().unwrap_or_default();
        let t = SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_millis()
            .to_string();
        let sign = mtop_sign(token, &t, &data);
        let url = reqwest::Url::parse_with_params(
            &format!("{acs}/h5/{api}/1.0/"),
            [
                ("jsv", "2.6.1"),
                ("appKey", MTOP_APP_KEY),
                ("t", &t),
                ("sign", &sign),
                ("api", api),
                ("v", "1.0"),
                ("post", "1"),
                ("type", "originaljson"),
                ("dataType", "json"),
                ("isSec", "1"),
                ("ecode", "0"),
                ("asac", COIN_ASAC),
            ],
        )?;
        let resp = s
            .http
            .post(url)
            .header(reqwest::header::REFERER, "https://m.aliexpress.com/")
            .header(reqwest::header::ORIGIN, "https://m.aliexpress.com")
            .header("asac", COIN_ASAC)
            .form(&[("data", &data)])
            .send()
            // The address carries a signature made from the session token.
            .map_err(|e| e.without_url())
            .with_context(|| format!("AliExpress {api}"))?;
        let status = resp.status();
        if status.is_server_error() {
            bail!("AliExpress {api}: {status}");
        }
        let body = resp
            .text()
            .map_err(|e| e.without_url())
            .with_context(|| format!("AliExpress {api}"))?;
        Ok(match serde_json::from_str::<Value>(&body) {
            Ok(doc) if doc["ret"].is_array() => mtop_answer(&doc),
            _ => Mtop::Stop(MtopStop {
                reason: format!("{status}, mtop 응답이 아닌 페이지"),
                cause: SigninCause::Unknown,
            }),
        })
    };
    let answer = match call()? {
        Mtop::Token => call()?,
        answer => answer,
    };
    Ok(match answer {
        Mtop::Done(data) => Ok(data),
        Mtop::Token => Err(MtopStop {
            reason: "요청 토큰을 새로 받은 뒤에도 토큰 만료".into(),
            cause: SigninCause::Unknown,
        }),
        Mtop::Stop(stop) => Err(stop),
    })
}

/// Today's check-in on the coin page, as `sign.list` tells it.
#[derive(Debug, PartialEq)]
struct CoinDay {
    date: u64,
    coins: u64,
    done: bool,
}

/// The extra manual prize the coin page offers after check-in. Its status values are the page's
/// `waitReceive`, `received` and `restrictedReceive`.
#[derive(Debug, PartialEq)]
struct CoinBonus {
    date: u64,
    prize_record_id: String,
}

fn coin_list(data: &Value) -> &Value {
    if data["data"].is_object() {
        &data["data"]
    } else if data["result"].is_object() {
        &data["result"]
    } else {
        data
    }
}

fn coin_today(data: &Value) -> Option<CoinDay> {
    let today = coin_list(data)["signQuerySequenceNodeList"][0]["dailySignNodeList"]
        .as_array()?
        .iter()
        .find(|day| day["calendarDayDistance"] == 0)?;
    let sign = &today["signResultList"][0];
    Some(CoinDay {
        date: sign["signDate"].as_u64()?,
        coins: sign["prizeInfoList"][0]["prizeAmount"]
            .as_u64()
            .unwrap_or(0),
        done: sign["signSuccess"] == true,
    })
}

#[cfg(test)]
fn coin_tomorrow_start(data: &Value) -> Option<u64> {
    coin_list(data)["tomorrowStartMills"].as_u64()
}

fn coin_bonus(data: &Value, date: u64, now_millis: u64) -> Option<CoinBonus> {
    let bonus = data["result"]["manualReceivePrizeList"]
        .as_array()?
        .first()?;
    (bonus["prizeRecordStatus"] == "waitReceive"
        && bonus["useEndTime"]
            .as_u64()
            .is_some_and(|end| end > now_millis))
    .then(|| {
        let prize_record_id = bonus["prizeRecordId"].as_str()?;
        (!prize_record_id.is_empty()).then(|| CoinBonus {
            date,
            prize_record_id: prize_record_id.to_string(),
        })
    })?
}

/// The zone of `deploy/pqpsteam-aliexpress.timer`.
pub const COIN_RESET_ZONE: &str = "America/Los_Angeles";

/// Whether the account's next reset, as the sign model query reports it, is a midnight in the
/// timer's zone on its own date, so daylight saving is taken from that date.
fn coin_reset_matches_la(data: &Value) -> Option<bool> {
    let reset = i64::try_from(coin_list(data)["tomorrowStartMills"].as_u64()?).ok()?;
    let at = jiff::Timestamp::from_millisecond(reset)
        .ok()?
        .in_tz(COIN_RESET_ZONE)
        .ok()?;
    Some(at.time() == jiff::civil::Time::midnight())
}

fn verify_coin_reset(data: &Value) {
    let reset = coin_list(data)["tomorrowStartMills"].as_u64();
    let local = coin_list(data)["useLocalZone"].as_bool();
    match coin_reset_matches_la(data) {
        Some(true) => println!(
            "AliExpress reset: tomorrowStartMills={reset:?}, useLocalZone={local:?} is midnight in {COIN_RESET_ZONE}"
        ),
        Some(false) => eprintln!(
            "AliExpress reset: tomorrowStartMills={reset:?}, useLocalZone={local:?} is not midnight in {COIN_RESET_ZONE}; adjust deploy/pqpsteam-aliexpress.timer"
        ),
        None => eprintln!(
            "AliExpress reset: the sign model query carried no usable tomorrowStartMills ({reset:?}); the {COIN_RESET_ZONE} timer stays unverified"
        ),
    }
}

/// An AliExpress answer only the owner can clear, such as a lost sign-in or a slider, in the
/// browser the jar came from.
fn coin_check(stop: &MtopStop) -> Offer {
    let mut offer = signin("aliexpress", "AliExpress", COIN_PAGE);
    offer.title = "AliExpress 확인 필요".into();
    offer.detail = format!(
        "AliExpress 응답 '{}' · ‘화면 열기’로 로그인이나 확인을 마쳐 주시면 이어서 진행할게요.",
        stop.reason
    );
    offer.signin_cause = Some(stop.cause);
    offer
}

/// AliExpress's daily check-in coins, collected when today's check-in is still open. `claim` is
/// asked right before each request that collects; while it says no, the pass only says what it
/// would collect.
pub fn aliexpress(dir: &Path, settled: &HashSet<String>, claim: &dyn Fn() -> bool) -> StoreRun {
    pass("aliexpress", "AliExpress", COIN_PAGE, dir, |s, run| {
        aliexpress_pass(s, ACS, settled, claim, run)
    })
}

fn aliexpress_pass(
    s: &Session,
    acs: &str,
    settled: &HashSet<String>,
    claim: &dyn Fn() -> bool,
    run: &mut StoreRun,
) -> Result<()> {
    let list = || {
        mtop(
            s,
            acs,
            SIGN_LIST,
            &json!({ "playCode": COIN_PLAY_CODE, "asac": COIN_ASAC, "from": "" }),
        )
    };
    let first = match list()? {
        Ok(data) => data,
        Err(reason) => {
            run.offers.push(coin_check(&reason));
            return Ok(());
        }
    };
    let day = coin_today(&first).context("AliExpress 출석 목록에 오늘이 없음")?;
    let id = format!("aliexpress:{}", day.date);
    if !settled.contains(&id) {
        let (status, detail) = if day.done {
            (Status::Owned, "오늘 출석은 이미 끝남".to_string())
        } else if !claim() {
            println!(
                "AliExpress would check in for {} coins ({}); not claiming in this pass",
                day.coins, day.date
            );
            return Ok(());
        } else {
            let signed_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
            let data = json!({ "playCode": COIN_PLAY_CODE, "signTimeMills": signed_at, "asac": COIN_ASAC });
            if let Err(reason) = mtop(s, acs, SIGN_EXECUTE, &data)? {
                run.offers.push(coin_check(&reason));
                return Ok(());
            }
            // The check-in went through, so the day is settled whatever the list says next: a
            // confirmation that fails must never lead to a second check-in.
            let detail = match list() {
                Ok(Ok(data)) if coin_today(&data).is_some_and(|d| d.date == day.date && d.done) => {
                    "출석 완료".to_string()
                }
                Ok(Ok(_)) => "출석 요청 성공 · 목록에는 아직 출석이 안 보임".to_string(),
                Ok(Err(stop)) => {
                    let reason = stop.reason.clone();
                    run.offers.push(coin_check(&stop));
                    format!("출석 요청 성공 · 목록 확인 응답 '{reason}'")
                }
                Err(e) => format!("출석 요청 성공 · 목록 확인 실패: {e:#}"),
            };
            (Status::Claimed, detail)
        };
        run.offers.push(Offer::new(
            id,
            "AliExpress",
            format!("AliExpress 출석 코인 {}개", day.coins),
            COIN_PAGE.into(),
            status,
            detail,
        ));
    }

    if run
        .offers
        .iter()
        .any(|offer| offer.id == "signin:aliexpress")
    {
        return Ok(());
    }
    let bonus_id = format!("aliexpress:bonus:{}", day.date);
    if settled.contains(&bonus_id) {
        return Ok(());
    }
    let model = mtop(
        s,
        acs,
        SIGN_MODEL_QUERY_LIST,
        &json!({
            "playCode": COIN_PLAY_CODE,
            "currency": "USD",
            "locale": "en_US",
            "aeCurrency": "USD",
            "aeRegion": "US",
            "channelFrom": "unkown",
            "aeLocale": "en_US",
            "_lang": "en_US",
            "_currency": "USD",
            "asac": COIN_ASAC
        }),
    )?;
    let model = match model {
        Ok(data) => data,
        Err(reason) => {
            run.offers.push(coin_check(&reason));
            return Ok(());
        }
    };
    verify_coin_reset(&model);
    let now_millis = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
    let Some(bonus) = coin_bonus(&model, day.date, now_millis) else {
        return Ok(());
    };
    if !claim() {
        println!(
            "AliExpress would receive bonus prize {}; not claiming in this pass",
            bonus.prize_record_id
        );
        return Ok(());
    }
    if let Err(reason) = mtop(
        s,
        acs,
        SIGN_RECEIVE_PRIZE,
        &json!({ "prizeRecordId": bonus.prize_record_id, "playCode": COIN_PLAY_CODE }),
    )? {
        run.offers.push(coin_check(&reason));
        return Ok(());
    }
    run.offers.push(Offer::new(
        bonus_id,
        "AliExpress",
        "AliExpress 추가 출석 보상".into(),
        COIN_PAGE.into(),
        Status::Claimed,
        "추가 출석 보상 요청 성공".into(),
    ));
    Ok(())
}

// ------------------------------------------------------------------ Unity

const UNITY: &str = "https://assetstore.unity.com";

/// The Publisher Sale's gift: free only with this week's coupon at checkout.
#[derive(Debug, PartialEq)]
struct UnityGift {
    title: String,
    package: String,
    coupon: String,
}

static SCRIPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<script\b.*?</script>|<style\b.*?</style>").unwrap());
static UNITY_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)publisher asset giveaway\s+(.+?)\s+add this week").unwrap());
static UNITY_COUPON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)coupon code\s+([A-Z0-9][A-Z0-9_-]{3,24})").unwrap());
static UNITY_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<a\b([^>]*)>(.*?)</a>").unwrap());
static HREF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"href="([^"]*)""#).unwrap());

/// The gift on the Publisher Sale page; without its name, coupon and link there is none.
fn unity_gift(page: &str) -> Option<UnityGift> {
    let page = SCRIPT.replace_all(page, " ");
    let text = plain(&page);
    let title = UNITY_NAME.captures(&text)?[1].to_string();
    let coupon = UNITY_COUPON.captures(&text)?[1].to_string();
    let href = UNITY_LINK.captures_iter(&page).find_map(|a| {
        let href = HREF.captures(&a[1])?[1].to_string();
        (href.contains("/packages/")
            && plain(&format!("{} {}", &a[1], &a[2]))
                .to_ascii_lowercase()
                .contains("free gift"))
        .then_some(href)
    })?;
    let path = href.split(['?', '#']).next()?.trim_end_matches('/');
    let digits = path.len() - path.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let package = path[path.len() - digits..].to_string();
    (!package.is_empty()).then_some(UnityGift {
        title,
        package,
        coupon,
    })
}

/// One query the way the store's own pages send it.
fn unity_query(
    s: &Session,
    base: &str,
    csrf: &str,
    op: &str,
    query: &str,
    variables: Value,
) -> Result<Value> {
    let doc: Value = s
        .http
        .post(format!("{base}/api/graphql/batch"))
        .header("X-Requested-With", "XMLHttpRequest")
        .header("X-Source", "storefront")
        .header("X-Csrf-Token", csrf)
        .header("Operations", op)
        .json(&json!([{ "query": query, "variables": variables, "operationName": op }]))
        .send()?
        .error_for_status()?
        .json()?;
    let answer = &doc[0];
    if !answer["errors"].is_null() {
        bail!("Unity {op}: {}", answer["errors"]);
    }
    Ok(answer["data"].clone())
}

/// The Unity Asset Store's weekly Publisher Sale gift. It is free only through a checkout with
/// the week's coupon, which is left to a browser; this finds the gift and whether the account
/// has it.
pub fn unity(dir: &Path, settled: &HashSet<String>) -> StoreRun {
    pass("unity", "Unity", UNITY, dir, |s, run| {
        unity_pass(s, UNITY, settled, run)
    })
}

fn unity_pass(
    s: &Session,
    base: &str,
    settled: &HashSet<String>,
    run: &mut StoreRun,
) -> Result<()> {
    // Signed out, the store reads every asset as not owned, so the session is checked first,
    // gift or not. Every Unity ID belongs to an organization; a signed-out session sees none.
    let Some(csrf) = s.live_cookie(base, "_csrf") else {
        run.offers.push(signin("unity", "Unity", UNITY));
        return Ok(());
    };
    let orgs = unity_query(
        s,
        base,
        &csrf,
        "Organization",
        "query Organization { organizations { id } }",
        json!({}),
    )?;
    if orgs["organizations"].as_array().is_none_or(Vec::is_empty) {
        run.offers.push(signin("unity", "Unity", UNITY));
        return Ok(());
    }
    let page = s
        .http
        .get(format!("{base}/publisher-sale"))
        .send()?
        .error_for_status()?
        .text()?;
    let Some(gift) = unity_gift(&page) else {
        // Do not expire the owner's job on a challenge, empty response or a half-parsed gift.
        let sale = plain(&page).to_ascii_lowercase();
        if !(sale.contains("publisher sale") && sale.contains("check back soon"))
            || sale.contains("publisher asset giveaway")
        {
            bail!("Unity Publisher Sale availability could not be read");
        }
        println!("Unity: signed in, no Publisher Sale gift running");
        run.unity_selection = Some(UnitySelection::NoGift);
        return Ok(());
    };
    let id = format!("unity:{}", gift.package);
    let url = format!("{UNITY}/packages/package/id/{}", gift.package);
    let claim = format!("{url}?coupon={}", gift.coupon);
    if settled.contains(&id) {
        run.unity_selection = Some(UnitySelection::NoGift);
        return Ok(());
    }
    let product = unity_query(
        s,
        base,
        &csrf,
        "ProductEntitlement",
        "query ProductEntitlement($id: ID!) { product(id: $id) { id userEntitlement { id } } }",
        json!({ "id": gift.package }),
    )?;
    if product["product"].is_null() {
        bail!("Unity has no package {}", gift.package);
    }
    if product["product"]["userEntitlement"].is_object() {
        run.unity_selection = Some(UnitySelection::NoGift);
        run.offers.push(Offer::new(
            id,
            "Unity",
            gift.title,
            url,
            Status::Owned,
            "이미 Unity 내 에셋에 있음".into(),
        ));
        return Ok(());
    }
    run.unity_selection = Some(UnitySelection::Gift(claim.clone()));
    // The store page hands a `coupon` parameter on to the checkout it opens.
    let mut offer = Offer::new(
        id,
        "Unity",
        gift.title,
        url.clone(),
        Status::NeedsYou,
        format!(
            "쿠폰 {} 적용 뒤 결제 금액이 0일 때만 받기 · 결제 단계는 브라우저에서",
            gift.coupon
        ),
    );
    offer.claim_url = Some(claim);
    run.offers.push(offer);
    Ok(())
}

// ------------------------------------------------------------------ Fanatical

/// A completed Fanatical giveaway order's key, as far as the order list tells it.
#[derive(Debug, PartialEq)]
pub enum FanaticalKey {
    /// No completed order holds this product: the free checkout is still the owner's.
    NotOrdered,
    Key(String),
    /// Ordered, and the key is still unrevealed.
    Sealed,
}

/// The owner's Fanatical account: its completed orders, read once per run.
pub struct Fanatical {
    session: Session,
    token: String,
    items: Vec<(String, Value)>,
}

fn steam_key_in(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => crate::keys_in(s).into_iter().next(),
        Value::Array(a) => a.iter().find_map(steam_key_in),
        Value::Object(o) => o.values().find_map(steam_key_in),
        _ => None,
    }
}

impl Fanatical {
    /// Signs in with the exported token; Err(sign-in offer) when it is missing or refused.
    pub fn open(dir: &Path) -> Result<std::result::Result<Self, Offer>> {
        let login = "https://www.fanatical.com/en/";
        let Some(session) = Session::load(dir, "fanatical")? else {
            return Ok(Err(signin("fanatical", "Fanatical", login)));
        };
        // The site keeps its API token in localStorage; the exporter carries it as this cookie.
        let Some(token) = session.cookie("pqpsteam_bsauth_token") else {
            return Ok(Err(signin("fanatical", "Fanatical", login)));
        };
        let token = percent_decode(token);
        let mut me = Self {
            session,
            token,
            items: Vec::new(),
        };
        let resp = me.get("https://www.fanatical.com/api/user/orders")?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Ok(Err(signin("fanatical", "Fanatical", login)));
        }
        let orders: Vec<Value> = resp.error_for_status()?.json()?;
        for order in orders.iter().filter(|o| o["status"] == "COMPLETE") {
            let Some(oid) = order["_id"].as_str() else {
                continue;
            };
            let detail: Value = me
                .get(&format!("https://www.fanatical.com/api/user/orders/{oid}"))?
                .error_for_status()?
                .json()?;
            for item in detail["items"].as_array().into_iter().flatten() {
                me.items.push((oid.to_string(), item.clone()));
            }
        }
        Ok(Ok(me))
    }

    #[cfg(test)]
    pub(crate) fn fake(proxy: &str, items: Vec<(String, Value)>) -> Self {
        Self {
            session: Session {
                http: reqwest::blocking::Client::builder()
                    .proxy(reqwest::Proxy::all(proxy).unwrap())
                    .build()
                    .unwrap(),
                jar: Arc::default(),
                cookies: Vec::new(),
            },
            token: "token".into(),
            items,
        }
    }

    fn get(&self, url: &str) -> Result<reqwest::blocking::Response> {
        Ok(self
            .session
            .http
            .get(url)
            .header("authorization", &self.token)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()?)
    }

    /// The Steam key of this product's completed order, if the order already shows it.
    pub fn key(&self, slug: &str) -> FanaticalKey {
        match self.items.iter().find(|(_, i)| i["slug"] == slug) {
            None => FanaticalKey::NotOrdered,
            Some((_, item)) => {
                steam_key_in(&item["key"]).map_or(FanaticalKey::Sealed, FanaticalKey::Key)
            }
        }
    }

    /// Reveals the Steam key of this product's completed order the way the site's own button
    /// does; Err carries why Fanatical did not hand it over, in its own words.
    pub fn reveal(&self, slug: &str) -> Result<std::result::Result<String, String>> {
        let (oid, item) = self
            .items
            .iter()
            .find(|(_, i)| i["slug"] == slug)
            .with_context(|| format!("no completed Fanatical order holds {slug}"))?;
        let resp = self
            .session
            .http
            .post("https://www.fanatical.com/api/user/orders/redeem")
            .header("authorization", &self.token)
            .json(&json!({ "oid": oid, "bid": Value::Null, "pid": item["_id"], "serialId": item["serialId"], "iid": item["iid"] }))
            .send()?;
        let status = resp.status();
        let body = resp.text()?;
        let answer: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        Ok(match steam_key_in(&answer) {
            Some(key) => Ok(key),
            None if status.is_success() => Err(format!(
                "키 공개 응답에 Steam 키 없음 ({})",
                crate::redact(&body.chars().take(80).collect::<String>())
            )),
            None => Err(format!("키 공개 거부 {status}")),
        })
    }
}

// ------------------------------------------------------------------ Alienware Arena

const AWA: &str = "https://www.alienwarearena.com";
pub const AWA_VAULT_URL: &str = "https://www.alienwarearena.com/marketplace/game-vault";
pub const AWA_REWARDS_URL: &str = "https://www.alienwarearena.com/account/my-rewards/#game-keys";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwaAccount {
    pub arp: u64,
    pub tier: u64,
    pub game_purchased: bool,
    pub purchases: HashSet<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwaVaultGame {
    pub id: u64,
    pub name: String,
    pub price: u64,
    pub tier: u64,
    pub platform: String,
    pub in_stock: bool,
    pub disabled: bool,
    pub keys_left: Option<u64>,
    pub is_blind_auction: bool,
    pub website_url: String,
    pub description: String,
    pub steam_appid: Option<u64>,
    pub is_fanatical: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwaAssignedKey {
    pub id: String,
    pub title: String,
    pub url: String,
    pub key: String,
    pub is_fanatical: bool,
    pub is_not_steam: bool,
}

/// One Community Giveaway of the community list (`/esi/featured-tile-data/CommunityGiveaway`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwaCommunityGiveaway {
    pub id: u64,
    pub title: String,
    pub tier: u64,
    /// Unix seconds; `None` once the giveaway is closed.
    pub closes_at: Option<u64>,
    /// The site's own flag for the signed-in account.
    pub user_has_entered: bool,
}

#[derive(Clone, Debug)]
pub struct Alienware {
    pub account: AwaAccount,
    pub vault: Vec<AwaVaultGame>,
    pub assigned_keys: Vec<AwaAssignedKey>,
    /// The community list, or why it could not be read; a failed read leaves the rest as it is.
    pub community: std::result::Result<Vec<AwaCommunityGiveaway>, String>,
}

/// The list is 15 giveaways a page with the open ones first (2026-12-12: 12 open on page 1, none
/// on page 2), so four pages reach every giveaway still open.
const AWA_COMMUNITY_PAGES: u64 = 4;

static AWA_NOT_FULL_GAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:\d+\s*(?:month|months|day|days)\s+of|new players only|subscription|free trial)\b")
        .unwrap()
});

fn json_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

pub fn parse_awa_user_data(doc: &Value) -> Option<AwaAccount> {
    if doc["loggedOut"] == true || doc["success"] != true {
        return None;
    }
    let arp = json_u64(&doc["arpSummary"]).unwrap_or(0);
    let tier = json_u64(&doc["userArpLevel"]).unwrap_or(1);
    let game_purchased = doc["gamePurchased"].as_bool().unwrap_or(false);
    let purchases = doc["purchases"]
        .as_array()
        .map(|arr| arr.iter().filter_map(json_u64).collect())
        .unwrap_or_default();
    Some(AwaAccount {
        arp,
        tier,
        game_purchased,
        purchases,
    })
}

fn decode_html_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        if let Some(semi) = rest[1..].find(';').filter(|i| *i <= 10) {
            let entity = &rest[1..1 + semi];
            let decoded = match entity {
                "amp" => Some("&"),
                "quot" => Some("\""),
                "apos" | "#039" | "#39" => Some("'"),
                "lt" => Some("<"),
                "gt" => Some(">"),
                "nbsp" => Some(" "),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push_str(ch);
                rest = &rest[2 + semi..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

/// Reads an HTML attribute value (either double- or single-quoted) from an opening tag.
pub fn html_attr(tag: &str, name: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let mut i = 0;
    // Skip leading `<tagname`.
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    while i < bytes.len() {
        while i < bytes.len()
            && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/' || bytes[i] == b'>')
        {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let attr_name = &tag[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                let raw = &tag[val_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                Some(raw)
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                Some(&tag[val_start..i])
            }
        } else {
            None
        };
        if attr_name.eq_ignore_ascii_case(name) {
            return Some(decode_html_entities(value.unwrap_or("")));
        }
    }
    None
}

fn div_opening_tags(html: &str) -> Vec<&str> {
    let mut tags = Vec::new();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1..i + 4].eq_ignore_ascii_case(b"div")
            && bytes[i + 4].is_ascii_whitespace()
        {
            let start = i;
            i += 4;
            let mut quote: Option<u8> = None;
            while i < bytes.len() {
                let b = bytes[i];
                match quote {
                    Some(q) if b == q => quote = None,
                    Some(_) => {}
                    None if b == b'"' || b == b'\'' => quote = Some(b),
                    None if b == b'>' => {
                        i += 1;
                        tags.push(&html[start..i]);
                        break;
                    }
                    None => {}
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    tags
}

pub fn parse_awa_vault(html: &str) -> Vec<AwaVaultGame> {
    let mut out = Vec::new();
    for tag in div_opening_tags(html) {
        let Some(class) = html_attr(tag, "class") else {
            continue;
        };
        if !class
            .split_whitespace()
            .any(|c| c == "gamevault-marketplace-product")
        {
            continue;
        }
        let Some(id) = html_attr(tag, "data-product-id").and_then(|s| s.trim().parse::<u64>().ok())
        else {
            continue;
        };
        let Some(name) = html_attr(tag, "data-product-name")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(price) =
            html_attr(tag, "data-product-price").and_then(|s| s.trim().parse::<u64>().ok())
        else {
            continue;
        };
        let tier = html_attr(tag, "data-arp-tier")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(1);
        let platform = html_attr(tag, "data-product-platform")
            .unwrap_or_else(|| "Steam".into())
            .trim()
            .to_string();
        let in_stock = html_attr(tag, "data-product-in-stock")
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("true"));
        let disabled = html_attr(tag, "data-product-disabled")
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("true"));
        let keys_left = html_attr(tag, "data-keys-left").and_then(|s| s.trim().parse::<u64>().ok());
        let is_blind_auction = html_attr(tag, "data-is-blind-auction")
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("true"));
        let website_url = html_attr(tag, "data-product-website-url")
            .unwrap_or_default()
            .trim()
            .to_string();
        let description = html_attr(tag, "data-product-description").unwrap_or_default();
        let steam_appid = crate::licenses_in(&website_url)
            .into_iter()
            .find_map(|l| l.strip_prefix("a/")?.parse::<u64>().ok());
        let is_fanatical = website_url.to_ascii_lowercase().contains("fanatical.com")
            || description.to_ascii_lowercase().contains("fanatical.com");
        out.push(AwaVaultGame {
            id,
            name,
            price,
            tier,
            platform,
            in_stock,
            disabled,
            keys_left,
            is_blind_auction,
            website_url,
            description,
            steam_appid,
            is_fanatical,
        });
    }
    out
}

pub fn awa_vault_is_direct_steam_game(game: &AwaVaultGame) -> bool {
    if !game.platform.eq_ignore_ascii_case("steam") || game.is_blind_auction || game.is_fanatical {
        return false;
    }
    let combined = format!("{}\n{}", game.name, plain(&game.description));
    !crate::sites::says_not_steam(&combined) && !AWA_NOT_FULL_GAME.is_match(&combined)
}

pub fn pick_awa_vault_game<'a>(
    account: &AwaAccount,
    games: &'a [AwaVaultGame],
    owned: &HashSet<u64>,
    settled: &HashSet<String>,
) -> Option<&'a AwaVaultGame> {
    if account.game_purchased {
        return None;
    }
    games
        .iter()
        .filter(|g| {
            awa_vault_is_direct_steam_game(g)
                && g.in_stock
                && !g.disabled
                && g.keys_left != Some(0)
                && !account.purchases.contains(&g.id)
                && !g.steam_appid.is_some_and(|a| owned.contains(&a))
                && !settled.contains(&format!("awa:vault:{}", g.id))
                && account.arp >= g.price
                && account.tier >= g.tier
        })
        .min_by_key(|g| (g.price, g.id))
}

fn awa_text_field(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

pub fn parse_awa_giveaways_list(doc: &Value) -> Vec<AwaAssignedKey> {
    let Some(items) = doc["giveaways"].as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for g in items {
        if !g["status"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("assigned"))
        {
            continue;
        }
        let raw_val = g["value"]
            .as_str()
            .unwrap_or_default()
            .replace("\\r", "\r")
            .replace("\\n", "\n");
        let Some(key) = crate::keys_in(&raw_val).into_iter().next() else {
            continue;
        };
        let title = g["giveaway_name"]
            .as_str()
            .or_else(|| g["name"].as_str())
            .or_else(|| g["title"].as_str())
            .unwrap_or("Alienware Arena Giveaway")
            .trim()
            .to_string();
        let id = g["giveaway_id"]
            .as_u64()
            .or_else(|| g["id"].as_u64())
            .map(|n| format!("awa:giveaway:{n}"))
            .or_else(|| {
                g["giveaway_id"]
                    .as_str()
                    .or_else(|| g["id"].as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| format!("awa:giveaway:{}", s.trim()))
            })
            .unwrap_or_else(|| format!("awa:giveaway:{}", &crate::key_id(&key)[..12]));
        let url = g["giveaway_url"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|u| {
                if u.starts_with('/') {
                    format!("{AWA}{u}")
                } else {
                    u.to_string()
                }
            })
            .unwrap_or_else(|| AWA_REWARDS_URL.to_string());
        let steps = awa_text_field(&g["giveaway_redemption_steps"]);
        let combined = format!("{title}\n{}", plain(&steps));
        let is_fanatical = combined.to_ascii_lowercase().contains("fanatical.com");
        let is_not_steam = !is_fanatical && crate::sites::says_not_steam(&combined);
        out.push(AwaAssignedKey {
            id,
            title,
            url,
            key,
            is_fanatical,
            is_not_steam,
        });
    }
    out
}

pub fn parse_awa_rewards_list(doc: &Value) -> Vec<AwaAssignedKey> {
    let Some(items) = doc["rewards"].as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for r in items {
        let raw_code = r["keyCode"].as_str().unwrap_or_default();
        let Some(key) = crate::keys_in(raw_code).into_iter().next() else {
            continue;
        };
        let title = r["title"]
            .as_str()
            .unwrap_or("Alienware Arena Reward")
            .trim()
            .to_string();
        let id = r["id"]
            .as_u64()
            .map(|n| format!("awa:reward:{n}"))
            .or_else(|| {
                r["id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| format!("awa:reward:{}", s.trim()))
            })
            .unwrap_or_else(|| format!("awa:reward:{}", &crate::key_id(&key)[..12]));
        let desc = awa_text_field(&r["description"]);
        let inst = awa_text_field(&r["instructions"]);
        let combined = format!("{title}\n{}\n{}", plain(&desc), plain(&inst));
        let is_fanatical = combined.to_ascii_lowercase().contains("fanatical.com");
        let is_not_steam = !is_fanatical && crate::sites::says_not_steam(&combined);
        out.push(AwaAssignedKey {
            id,
            title,
            url: AWA_REWARDS_URL.to_string(),
            key,
            is_fanatical,
            is_not_steam,
        });
    }
    out
}

/// The giveaways of one page of the community list, in the order the site gives them. A row
/// without an id or a tier is left out: it is never listed on a guess.
pub fn parse_awa_community_page(doc: &Value) -> Vec<AwaCommunityGiveaway> {
    let Some(rows) = doc["data"].as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|r| {
            Some(AwaCommunityGiveaway {
                id: json_u64(&r["id"])?,
                title: r["title"].as_str().unwrap_or_default().trim().to_string(),
                tier: json_u64(&r["tier"])?,
                closes_at: r["closesAt"].as_str().and_then(crate::sites::parse_iso_utc),
                user_has_entered: r["userHasEntered"] == true,
            })
        })
        .collect()
}

fn awa_community_giveaways(session: &Session, base: &str) -> Result<Vec<AwaCommunityGiveaway>> {
    let mut out = Vec::new();
    for page in 1..=AWA_COMMUNITY_PAGES {
        let suffix = if page == 1 {
            String::new()
        } else {
            format!("/{page}")
        };
        let doc: Value = session
            .http
            .get(format!(
                "{base}/esi/featured-tile-data/CommunityGiveaway{suffix}"
            ))
            .header("X-Requested-With", "XMLHttpRequest")
            .header(reqwest::header::ACCEPT, "application/json")
            .send()?
            .error_for_status()?
            .json()?;
        let rows = parse_awa_community_page(&doc);
        let any_open = rows.iter().any(|g| g.closes_at.is_some());
        out.extend(rows);
        if !any_open {
            break;
        }
    }
    Ok(out)
}

impl Alienware {
    pub fn open(dir: &Path) -> Result<std::result::Result<Self, Offer>> {
        let login = format!("{AWA}/login");
        let Some(session) = Session::load(dir, "alienware")? else {
            return Ok(Err(signin("alienware", "Alienware Arena", &login)));
        };
        Self::open_at(&session, AWA)
    }

    pub(crate) fn open_at(
        session: &Session,
        base: &str,
    ) -> Result<std::result::Result<Self, Offer>> {
        let login = format!("{base}/login");
        let user_resp = session
            .http
            .get(format!("{base}/ajax/user/marketplace/user-data"))
            .header("X-Requested-With", "XMLHttpRequest")
            .header(reqwest::header::ACCEPT, "application/json")
            .send()?;
        if matches!(
            user_resp.status(),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ) {
            return Ok(Err(signin("alienware", "Alienware Arena", &login)));
        }
        let user_doc: Value = user_resp.error_for_status()?.json()?;
        let Some(account) = parse_awa_user_data(&user_doc) else {
            return Ok(Err(signin("alienware", "Alienware Arena", &login)));
        };

        let vault_html = session
            .http
            .get(format!("{base}/marketplace/game-vault"))
            .send()?
            .error_for_status()?
            .text()?;
        let vault = parse_awa_vault(&vault_html);

        let referer = format!("{base}/account/my-rewards/");
        let gw_doc: Value = session
            .http
            .post(format!("{base}/account/giveaways/list"))
            .header("X-Requested-With", "XMLHttpRequest")
            .header(reqwest::header::REFERER, &referer)
            .json(&json!({ "page": 1, "max": 50 }))
            .send()?
            .error_for_status()?
            .json()?;
        let rew_doc: Value = session
            .http
            .post(format!("{base}/account/rewards/list"))
            .header("X-Requested-With", "XMLHttpRequest")
            .header(reqwest::header::REFERER, &referer)
            .json(&json!({ "page": 1, "max": 50 }))
            .send()?
            .error_for_status()?
            .json()?;

        let mut assigned_keys = parse_awa_giveaways_list(&gw_doc);
        for item in parse_awa_rewards_list(&rew_doc) {
            if !assigned_keys
                .iter()
                .any(|existing| existing.key == item.key)
            {
                assigned_keys.push(item);
            }
        }

        let community =
            awa_community_giveaways(session, base).map_err(|e| format!("{e:#}"));

        Ok(Ok(Self {
            account,
            vault,
            assigned_keys,
            community,
        }))
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn indiegala_answers_map_to_outcomes_the_tab_shows() {
        assert_eq!(indiegala_outcome("ok").0, Status::Claimed);
        assert_eq!(indiegala_outcome("added").0, Status::Owned);
        assert_eq!(indiegala_outcome("").0, Status::Failed);
    }

    #[test]
    fn indiegala_owned_page_is_recognized_across_markup_and_whitespace() {
        assert!(indiegala_owned(
            r#"<div>Just
                    <strong>go to your</strong>   library</div>"#
        ));
        assert!(!indiegala_owned(r#"<button>ADD TO LIBRARY</button>"#));
    }

    #[test]
    fn exported_token_cookie_is_decoded_and_keys_are_found_in_fanatical_answers() {
        assert_eq!(percent_decode("Bearer%20abc%2Edef"), "Bearer abc.def");
        let answer = json!({ "data": { "status": "revealed", "key": "Q7RZK-4M2PX-9WBTD" } });
        assert_eq!(steam_key_in(&answer).as_deref(), Some("Q7RZK-4M2PX-9WBTD"));
        assert_eq!(steam_key_in(&json!({ "key": "email" })), None);
    }

    fn gog_page(marketing: bool) -> String {
        format!(
            r#"gogData.marketingValue = 1; gogData.subscriptionLists = [{{"id":"5353f0f4","name":"cm_marketing_subscription","active":{marketing}}},{{"id":"6c5a3004","name":"wishlist","active":true}}]; gogData.dreamlistConsents = [];"#
        )
    }

    #[test]
    fn only_newsletters_the_claim_switched_on_are_switched_off() {
        let before = parse_gog_lists(&gog_page(false)).unwrap();
        let after = parse_gog_lists(&gog_page(true)).unwrap();
        assert_eq!(switched_on(&before, &after), vec!["5353f0f4".to_string()]);
        assert!(switched_on(&after, &after).is_empty());
    }

    #[test]
    fn the_newsletter_switch_off_outlives_a_failed_pass_and_is_retried() {
        let readable = Arc::new(AtomicBool::new(false));
        let up = readable.clone();
        let (base, requests) =
            crate::fake_http::serve(move |method, target, _| match (method, target) {
                ("GET", "/en/account/settings/subscriptions") if up.load(Ordering::SeqCst) => {
                    (200, gog_page(true))
                }
                ("POST", t) if t.starts_with("/account/save_newsletter_subscription/") => {
                    (200, "{}".into())
                }
                _ => (503, String::new()),
            });
        let s = session(&base, &[]);
        let path =
            std::env::temp_dir().join(format!("gog-newsletters-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        save_newsletter_snapshot(&path, &parse_gog_lists(&gog_page(false)).unwrap()).unwrap();
        let failed = roll_back_newsletters(&s, &base, &path);
        readable.store(true, Ordering::SeqCst);
        let retried = roll_back_newsletters(&s, &base, &path);
        let left = path.exists();
        let _ = std::fs::remove_file(&path);
        assert!(failed.is_err());
        assert_eq!(retried.unwrap(), 1);
        assert!(!left);
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.starts_with("POST /account/save_newsletter_subscription/5353f0f4/0"))
        );
    }

    fn session(base: &str, cookies: &[(&str, &str)]) -> Session {
        let jar = Arc::new(Jar::default());
        let url = base.parse().unwrap();
        for (name, value) in cookies {
            jar.add_cookie_str(&format!("{name}={value}"), &url);
        }
        Session {
            http: reqwest::blocking::Client::builder()
                .no_proxy()
                .cookie_provider(jar.clone())
                .build()
                .unwrap(),
            jar,
            cookies: Vec::new(),
        }
    }

    #[test]
    fn session_get_sends_the_cookie_jar() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            let mut buffer = [0_u8; 1024];
            loop {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.push_str(&String::from_utf8_lossy(&buffer[..read]));
                if request.contains("\r\n\r\n") {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
            request
        });
        let session = session(&base, &[("giveawaysu", "signed")]);
        assert_eq!(session.get(&format!("{base}/view")).unwrap(), "ok");
        let request = server.join().unwrap();
        assert!(
            request
                .to_ascii_lowercase()
                .contains("cookie: giveawaysu=signed")
        );
    }

    #[test]
    fn a_store_whose_jar_was_never_pushed_asks_the_owner_to_sign_in() {
        let dir = std::env::temp_dir().join(format!("pqpsteam-no-jars-{}", std::process::id()));
        let ali = aliexpress(&dir, &HashSet::new(), &|| true);
        let unity = unity(&dir, &HashSet::new());
        for (run, id) in [(ali, "signin:aliexpress"), (unity, "signin:unity")] {
            assert!(run.errors.is_empty(), "{:?}", run.errors);
            assert_eq!(run.offers.len(), 1);
            assert_eq!(run.offers[0].id, id);
            assert_eq!(run.offers[0].status, Status::NeedsYou);
        }
    }

    const MTOP_TOKEN: &str = "4f2a9c0d1e";

    fn param<'a>(query: &'a str, name: &str) -> &'a str {
        query
            .split('&')
            .find_map(|kv| kv.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or_default()
    }

    fn coin_list_shape(today_done: bool) -> String {
        let day = |distance: i64, date: u64, done: bool| {
            json!({ "calendarDayDistance": distance, "signResultList": [{
                "signDate": date, "signSuccess": done, "prizeInfoList": [{ "prizeAmount": 40 }] }] })
        };
        let list = json!({
            "signQuerySequenceNodeList": [{ "dailySignNodeList": [
                day(-1, 20261128, true),
                day(0, 20261129, today_done),
                day(1, 20261130, false),
            ] }]
        });
        json!({ "ret": ["SUCCESS::调用成功"], "data": { "data": list, "success": true } })
            .to_string()
    }

    fn coin_model_shape(bonus_status: Option<&str>, bonus_end: u64) -> String {
        let result = json!({
            "tomorrowStartMills": 1796112000000_u64,
            "useLocalZone": false,
            "manualReceivePrizeList": bonus_status.map(|status| json!([{
                "prizeRecordId": "bonus-record-1", "prizeRecordStatus": status,
                "useEndTime": bonus_end
            }])).unwrap_or_else(|| json!([]))
        });
        json!({ "ret": ["SUCCESS::调用成功"], "data": { "result": result, "success": true } })
            .to_string()
    }

    fn coin_list(today_done: bool) -> String {
        coin_list_shape(today_done)
    }

    /// An mtop gateway for the coin page: it refuses calls not signed with the session's token and
    /// records a check-in on `sign.execute`. `instead` may answer a call in its place; it gets
    /// the call's path and whether a check-in went through.
    fn coin_gateway(
        signed: bool,
        instead: impl Fn(&str, bool) -> Option<(u16, String)> + Send + 'static,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let signed = Arc::new(AtomicBool::new(signed));
        crate::fake_http::serve(move |_, target, body| {
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            let data = percent_decode(body.strip_prefix("data=").unwrap_or_default());
            let expected = hex::encode(Md5::digest(format!(
                "{MTOP_TOKEN}&{}&24815441&{data}",
                param(query, "t")
            )));
            if param(query, "sign") != expected {
                return (
                    200,
                    json!({ "ret": ["FAIL_SYS_ILLEGAL_ACCESS::非法请求"] }).to_string(),
                );
            }
            if let Some(reply) = instead(path, signed.load(Ordering::SeqCst)) {
                return reply;
            }
            if path.contains("sign.execute") {
                signed.store(true, Ordering::SeqCst);
                return (
                    200,
                    json!({ "ret": ["SUCCESS::调用成功"], "data": { "success": true } })
                        .to_string(),
                );
            }
            if path.contains("sign.user.receive.prize") {
                return (
                    200,
                    json!({ "ret": ["SUCCESS::调用成功"], "data": { "success": true } })
                        .to_string(),
                );
            }
            if path.contains("sign.model.query.list") {
                return (200, coin_model_shape(None, 0));
            }
            (200, coin_list(signed.load(Ordering::SeqCst)))
        })
    }

    fn mtop_ret(ret: &str) -> (u16, String) {
        (
            200,
            json!({ "ret": [ret], "data": { "url": "https://punish" } }).to_string(),
        )
    }

    fn coin_run_with(gateway: &str, settled: &HashSet<String>, claim: bool) -> StoreRun {
        let s = session(
            gateway,
            &[("_m_h5_tk", &format!("{MTOP_TOKEN}_1796000000000"))],
        );
        let mut run = StoreRun::default();
        if let Err(e) = aliexpress_pass(&s, gateway, settled, &|| claim, &mut run) {
            run.errors.push(format!("{e:#}"));
        }
        run
    }

    fn coin_run(gateway: &str, claim: bool) -> StoreRun {
        coin_run_with(gateway, &HashSet::new(), claim)
    }

    fn executes(requests: &std::sync::Mutex<Vec<String>>) -> usize {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.contains("sign.execute"))
            .count()
    }

    fn receives(requests: &std::sync::Mutex<Vec<String>>) -> usize {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.contains("sign.user.receive.prize"))
            .count()
    }

    fn model_queries(requests: &std::sync::Mutex<Vec<String>>) -> usize {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.contains("sign.model.query.list"))
            .count()
    }

    fn coin_form_json(request: &str) -> Value {
        let body = request.splitn(3, ' ').nth(2).unwrap_or_default();
        let data = body.strip_prefix("data=").unwrap_or(body);
        serde_json::from_str(&percent_decode(data)).unwrap()
    }

    #[test]
    fn aliexpress_checks_in_once_and_confirms_it_on_the_list() {
        let (gateway, requests) = coin_gateway(false, |_, _| None);
        let run = coin_run(&gateway, true);
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        assert_eq!(run.offers.len(), 1);
        assert_eq!(run.offers[0].id, "aliexpress:20261129");
        assert_eq!(run.offers[0].status, Status::Claimed);
        assert!(run.offers[0].title.contains("40"));
        assert_eq!(executes(&requests), 1);
    }

    #[test]
    fn aliexpress_reads_the_coin_pages_reset_and_manual_prize_shape() {
        let list: Value = serde_json::from_str(&coin_list_shape(true)).unwrap();
        let Mtop::Done(list) = mtop_answer(&list) else {
            panic!("check-in list was not successful");
        };
        assert!(coin_bonus(&list, 20261129, 1_796_000_000_000).is_none());
        let open: Value =
            serde_json::from_str(&coin_model_shape(Some("waitReceive"), 4_000_000_000_000))
                .unwrap();
        let Mtop::Done(open) = mtop_answer(&open) else {
            panic!("sign model query was not successful");
        };
        assert_eq!(coin_tomorrow_start(&open), Some(1796112000000));
        assert_eq!(
            coin_bonus(&open, 20261129, 1_796_000_000_000),
            Some(CoinBonus {
                date: 20261129,
                prize_record_id: "bonus-record-1".into(),
            })
        );
        for (status, end) in [
            ("received", 4_000_000_000_000),
            ("restrictedReceive", 4_000_000_000_000),
            ("waitReceive", 1_796_000_000_000),
        ] {
            let closed: Value = serde_json::from_str(&coin_model_shape(Some(status), end)).unwrap();
            let Mtop::Done(closed) = mtop_answer(&closed) else {
                panic!("check-in list was not successful");
            };
            assert_eq!(coin_bonus(&closed, 20261129, 1_796_000_000_000), None);
        }
    }

    #[test]
    fn aliexpress_reset_is_checked_against_the_account_timestamp() {
        // Instants and their Los Angeles wall times come from .NET's Pacific Standard Time zone.
        for (reset, expected) in [
            // 2026-12-02 08:00 UTC = 00:00 PST
            (1796198400000_u64, true),
            // 2026-07-02 07:00 UTC = 00:00 PDT
            (1782975600000_u64, true),
            // 2026-12-02 07:00 UTC = 23:00 PST the day before
            (1796194800000_u64, false),
            // 2026-07-02 08:00 UTC = 01:00 PDT
            (1782979200000_u64, false),
            // 2026-12-01 06:00 UTC = 22:00 PST the day before
            (1796104800000_u64, false),
        ] {
            let data = json!({ "result": { "tomorrowStartMills": reset, "useLocalZone": false } });
            assert_eq!(
                coin_reset_matches_la(&data),
                Some(expected),
                "reset={reset}"
            );
        }
        assert_eq!(coin_reset_matches_la(&json!({ "result": {} })), None);
    }

    #[test]
    fn aliexpress_asks_for_permission_again_after_each_answer_that_precedes_a_claim() {
        // `crossed` turns on once the gateway has answered `at`: the pass reached the reset while
        // that request was out, so the regular hunt's permission now says no.
        let run_crossing = |at: &'static str| {
            let crossed = Arc::new(AtomicBool::new(false));
            let flag = crossed.clone();
            let (gateway, requests) = coin_gateway(false, move |path, signed| {
                if path.contains(at) {
                    flag.store(true, Ordering::SeqCst);
                }
                if path.contains("sign.list") {
                    Some((200, coin_list_shape(signed)))
                } else if path.contains("sign.model.query.list") {
                    let bonus = signed.then_some("waitReceive");
                    Some((200, coin_model_shape(bonus, 4_000_000_000_000)))
                } else {
                    None
                }
            });
            let s = session(
                &gateway,
                &[("_m_h5_tk", &format!("{MTOP_TOKEN}_1796000000000"))],
            );
            let mut run = StoreRun::default();
            aliexpress_pass(
                &s,
                &gateway,
                &HashSet::new(),
                &|| !crossed.load(Ordering::SeqCst),
                &mut run,
            )
            .unwrap();
            (executes(&requests), receives(&requests))
        };
        assert_eq!(run_crossing("sign.list"), (0, 0));
        assert_eq!(run_crossing("sign.model.query.list"), (1, 0));
    }

    #[test]
    fn aliexpress_receives_the_post_check_in_bonus_once_per_day() {
        let (gateway, requests) = coin_gateway(false, |path, signed| {
            if path.contains("sign.list") {
                Some((200, coin_list_shape(signed)))
            } else if path.contains("sign.model.query.list") {
                let bonus = signed.then_some("waitReceive");
                Some((200, coin_model_shape(bonus, 4_000_000_000_000)))
            } else {
                None
            }
        });
        let first = coin_run(&gateway, true);
        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert_eq!(first.offers.len(), 2);
        assert_eq!(first.offers[0].id, "aliexpress:20261129");
        assert_eq!(first.offers[1].id, "aliexpress:bonus:20261129");
        assert_eq!(first.offers[1].status, Status::Claimed);
        assert_eq!(executes(&requests), 1);
        assert_eq!(model_queries(&requests), 1);
        assert_eq!(receives(&requests), 1);
        assert!(requests.lock().unwrap().iter().any(|r| {
            if !r.contains("sign.model.query.list") {
                return false;
            }
            let request = coin_form_json(r);
            request["playCode"] == "COIN_CHANNEL_2.0"
                && request["asac"] == COIN_ASAC
                && request["channelFrom"] == "unkown"
                && request["aeLocale"] == "en_US"
        }));
        assert!(requests.lock().unwrap().iter().any(|r| {
            if !r.contains("sign.user.receive.prize") {
                return false;
            }
            let request = coin_form_json(r);
            request["prizeRecordId"] == "bonus-record-1"
                && request["playCode"] == "COIN_CHANNEL_2.0"
        }));

        let mut state = crate::State::default();
        for offer in first.offers {
            crate::record(&mut state, offer);
        }
        let later = coin_run_with(&gateway, &crate::settled(&state), true);
        assert!(later.errors.is_empty(), "{:?}", later.errors);
        assert!(later.offers.is_empty());
        assert_eq!(executes(&requests), 1);
        assert_eq!(model_queries(&requests), 1);
        assert_eq!(receives(&requests), 1);
    }

    #[test]
    fn aliexpress_bonus_is_claimed_only_while_wait_receive_and_unexpired() {
        for (status, end, expected) in [
            (Some("waitReceive"), 4_000_000_000_000, 1),
            (Some("received"), 4_000_000_000_000, 0),
            (Some("restrictedReceive"), 4_000_000_000_000, 0),
            (Some("waitReceive"), 1_796_000_000_000, 0),
            (None, 0, 0),
        ] {
            let (gateway, requests) = coin_gateway(true, move |path, _| {
                if path.contains("sign.list") {
                    Some((200, coin_list_shape(true)))
                } else {
                    (path.contains("sign.model.query.list"))
                        .then(|| (200, coin_model_shape(status, end)))
                }
            });
            let run = coin_run(&gateway, true);
            assert!(run.errors.is_empty(), "{status:?}: {:?}", run.errors);
            assert_eq!(receives(&requests), expected, "{status:?}");
            assert_eq!(executes(&requests), 0);
        }
    }

    #[test]
    fn aliexpress_bonus_refusal_waits_for_the_owner() {
        let (gateway, requests) = coin_gateway(true, |path, _| {
            if path.contains("sign.user.receive.prize") {
                Some(mtop_ret("FAIL_BIZ_RISK_CONTROL::风控拦截"))
            } else if path.contains("sign.model.query.list") {
                Some((
                    200,
                    coin_model_shape(Some("waitReceive"), 4_000_000_000_000),
                ))
            } else {
                Some((200, coin_list_shape(true)))
            }
        });
        let run = coin_run(&gateway, true);
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        assert_eq!(run.offers.len(), 2);
        assert_eq!(run.offers[0].id, "aliexpress:20261129");
        assert_eq!(run.offers[0].status, Status::Owned);
        assert_eq!(run.offers[1].id, "signin:aliexpress");
        assert_eq!(run.offers[1].status, Status::NeedsYou);
        assert_eq!(receives(&requests), 1);
    }

    #[test]
    fn aliexpress_confirmation_that_needs_the_owner_stops_before_the_bonus_query() {
        for answer in [
            mtop_ret("FAIL_BIZ_RISK_CONTROL::风控拦截"),
            mtop_ret("FAIL_SYS_SESSION_EXPIRED::Session过期"),
            (200, "<html>Please slide to verify</html>".into()),
        ] {
            let (gateway, requests) = coin_gateway(false, move |path, signed| {
                if path.contains("sign.list") && signed {
                    Some(answer.clone())
                } else if path.contains("sign.model.query.list") {
                    Some((
                        200,
                        coin_model_shape(Some("waitReceive"), 4_000_000_000_000),
                    ))
                } else {
                    None
                }
            });
            let run = coin_run(&gateway, true);
            assert!(run.errors.is_empty(), "{:?}", run.errors);
            assert_eq!(run.offers.len(), 2);
            assert_eq!(run.offers[0].id, "signin:aliexpress");
            assert_eq!(run.offers[0].status, Status::NeedsYou);
            assert_eq!(run.offers[1].id, "aliexpress:20261129");
            assert_eq!(run.offers[1].status, Status::Claimed);
            assert_eq!(executes(&requests), 1);
            assert_eq!(model_queries(&requests), 0);
            assert_eq!(receives(&requests), 0);
        }
    }

    #[test]
    fn aliexpress_leaves_a_finished_day_and_a_dry_run_alone() {
        let (done, done_requests) = coin_gateway(true, |_, _| None);
        let run = coin_run(&done, true);
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        assert_eq!(run.offers[0].id, "aliexpress:20261129");
        assert_eq!(run.offers[0].status, Status::Owned);
        assert_eq!(executes(&done_requests), 0);

        let (open, open_requests) = coin_gateway(false, |_, _| None);
        let run = coin_run(&open, false);
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        assert!(run.offers.is_empty());
        assert_eq!(executes(&open_requests), 0);
    }

    #[test]
    fn every_aliexpress_refusal_waits_for_the_owner_and_only_a_server_failure_is_an_error() {
        let challenge = (
            200,
            "<html><body>Please slide to verify</body></html>".to_string(),
        );
        let denied = (403, "<html><body>Access denied</body></html>".to_string());
        for (reply, reason) in [
            (
                mtop_ret("RGV587_ERROR::SM::哎哟喂,被挤爆啦,请稍后重试"),
                "RGV587_ERROR",
            ),
            (
                mtop_ret("FAIL_SYS_SESSION_EXPIRED::Session过期"),
                "FAIL_SYS_SESSION_EXPIRED",
            ),
            // Still expired after the one renewal.
            (mtop_ret("FAIL_SYS_TOKEN_EXOIRED::令牌过期"), "토큰 만료"),
            (
                mtop_ret("FAIL_BIZ_RISK_CONTROL::风控拦截"),
                "FAIL_BIZ_RISK_CONTROL",
            ),
            (challenge, "200"),
            (denied, "403"),
        ] {
            let (gateway, requests) = coin_gateway(false, move |_, _| Some(reply.clone()));
            let run = coin_run(&gateway, true);
            assert!(run.errors.is_empty(), "{reason}: {:?}", run.errors);
            assert_eq!(run.offers.len(), 1, "{reason}");
            assert_eq!(run.offers[0].id, "signin:aliexpress");
            assert_eq!(run.offers[0].status, Status::NeedsYou);
            assert!(
                run.offers[0].detail.contains(reason),
                "{}",
                run.offers[0].detail
            );
            assert_eq!(executes(&requests), 0);
        }

        let (gateway, _) = coin_gateway(false, |_, _| Some((502, String::new())));
        let run = coin_run(&gateway, true);
        assert!(run.offers.is_empty());
        assert_eq!(run.errors.len(), 1);
    }

    #[test]
    fn a_check_in_that_went_through_settles_the_day_even_when_the_list_does_not_confirm_it() {
        // After the check-in the list first fails, or never shows it.
        let fails_once = Arc::new(AtomicBool::new(true));
        let lagging = move |path: &str, checked_in: bool| {
            (checked_in && path.contains("sign.list")).then(|| {
                match fails_once.swap(false, Ordering::SeqCst) {
                    true => (503, String::new()),
                    false => (200, coin_list(false)),
                }
            })
        };
        let unlisted = |path: &str, checked_in: bool| {
            (checked_in && path.contains("sign.list")).then(|| (200, coin_list(false)))
        };
        let gateways = [coin_gateway(false, lagging), coin_gateway(false, unlisted)];
        for (gateway, requests) in gateways {
            let first = coin_run(&gateway, true);
            assert!(first.errors.is_empty(), "{:?}", first.errors);
            assert_eq!(first.offers.len(), 1);
            assert_eq!(first.offers[0].id, "aliexpress:20261129");
            assert_eq!(first.offers[0].status, Status::Claimed);

            let mut state = crate::State::default();
            for offer in first.offers {
                crate::record(&mut state, offer);
            }
            let later = coin_run_with(&gateway, &crate::settled(&state), true);
            assert!(later.errors.is_empty(), "{:?}", later.errors);
            assert_eq!(executes(&requests), 1);
        }
    }

    // The Publisher Sale page as it ran on 2026-10-22, cut to the giveaway block.
    const UNITY_SALE: &str = r#"<span class="caption mb-5 block text-white">Publisher asset giveaway</span><h2 class="header-large block text-balance text-white">Mushroom Cute Series</h2><span class="body mt-5 block text-white">Add this week&#x27;s featured asset to your cart, then enter the coupon code MESHTINT2026 at checkout to get it for free. No purchase necessary.*</span></div><div class="z-10 col-span-12 mt-10 flex md:col-span-4 md:mt-0 md:justify-center"><a href="/packages/package/id/163194" class="group items-center justify-center font-bold rounded-full px-4 bg-blue" aria-label="Get your free gift"><span class="flex align-middle items-center select-none">Get your free gift</span></a>"#;
    // And between giveaways, as on 2026-11-29.
    const UNITY_SALE_PAUSED: &str = r#"<p>Save 50% on assets get a free gift in this week&#x27;s Publisher Sale.</p><p>Check back soon! Publisher of the Week will return on December 10, 2026!</p>"#;

    #[test]
    fn the_unity_gift_is_read_off_the_publisher_sale_page_only_with_its_coupon() {
        assert_eq!(
            unity_gift(UNITY_SALE),
            Some(UnityGift {
                title: "Mushroom Cute Series".into(),
                package: "163194".into(),
                coupon: "MESHTINT2026".into(),
            })
        );
        assert_eq!(unity_gift(UNITY_SALE_PAUSED), None);
    }

    fn unity_run(signed_in: bool, owned: bool) -> (StoreRun, Vec<String>) {
        unity_run_with_sale(signed_in, owned, UNITY_SALE)
    }

    fn unity_run_with_sale(
        signed_in: bool,
        owned: bool,
        sale: &'static str,
    ) -> (StoreRun, Vec<String>) {
        let (base, requests) = crate::fake_http::serve(move |method, target, body| {
            match (method, target) {
                ("POST", "/api/graphql/batch") if body.contains("ProductEntitlement") => {
                    let have = if owned {
                        json!({ "id": "9" })
                    } else {
                        Value::Null
                    };
                    (200, json!([{ "data": { "product": { "id": "163194", "userEntitlement": have } } }]).to_string())
                }
                ("POST", "/api/graphql/batch") => {
                    let orgs = if signed_in {
                        json!([{ "id": "1" }])
                    } else {
                        json!([])
                    };
                    (
                        200,
                        json!([{ "data": { "organizations": orgs } }]).to_string(),
                    )
                }
                ("GET", "/publisher-sale") => (200, sale.into()),
                _ => (404, String::new()),
            }
        });
        let s = session(&base, &[("_csrf", "c")]);
        let mut run = StoreRun::default();
        if let Err(e) = unity_pass(&s, &base, &HashSet::new(), &mut run) {
            run.errors.push(format!("{e:#}"));
        }
        let requests = requests.lock().unwrap().clone();
        (run, requests)
    }

    #[test]
    fn an_unowned_unity_gift_is_handed_over_with_its_coupon_and_an_owned_one_is_not() {
        let (run, _) = unity_run(true, false);
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        assert_eq!(run.offers.len(), 1);
        assert_eq!(run.offers[0].id, "unity:163194");
        assert_eq!(run.offers[0].status, Status::NeedsYou);
        assert_eq!(
            run.offers[0].claim_url.as_deref(),
            Some("https://assetstore.unity.com/packages/package/id/163194?coupon=MESHTINT2026")
        );

        let (run, _) = unity_run(true, true);
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        assert_eq!(run.offers[0].id, "unity:163194");
        assert_eq!(run.offers[0].status, Status::Owned);
        assert_eq!(run.unity_selection, Some(UnitySelection::NoGift));
    }

    #[test]
    fn only_the_successfully_read_unity_sale_can_end_the_current_gift() {
        let (run, _) = unity_run_with_sale(true, false, UNITY_SALE_PAUSED);
        assert!(run.errors.is_empty());
        assert_eq!(run.unity_selection, Some(UnitySelection::NoGift));
        let (run, _) = unity_run_with_sale(true, false, "<html>Checking your browser</html>");
        assert_eq!(run.errors.len(), 1);
        assert_eq!(run.unity_selection, None);
        let (run, _) = unity_run_with_sale(
            true, false, "<p>Publisher Sale / Publisher asset giveaway: no coupon loaded</p>",
        );
        assert_eq!(run.errors.len(), 1);
        assert_eq!(run.unity_selection, None);
    }

    #[test]
    fn a_signed_out_unity_session_asks_for_a_sign_in_instead_of_reading_ownership() {
        let (run, requests) = unity_run(false, true);
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        assert_eq!(run.offers.len(), 1);
        assert_eq!(run.offers[0].id, "signin:unity");
        assert!(!requests.iter().any(|r| r.contains("ProductEntitlement")));
    }

    #[test]
    fn the_running_gog_giveaway_is_read_from_the_homepage() {
        let home = r#"<a _ngcontent-x="" class="giveaway__overlay-link" href="https://www.gog.com/en/game/dead_age_2" selenium-id="giveawayOverlayLink">"#;
        assert_eq!(&GOG_GIVEAWAY.captures(home).unwrap()[1], "dead_age_2");
        assert_eq!(title_from_slug("dead_age_2", '_'), "Dead Age 2");
    }

    #[test]
    fn alienware_vault_parses_single_and_double_quoted_attrs_and_filters_trials_auctions_fanatical_owned()
     {
        let html = r#"
        <div class="gamevault-marketplace-product marketplace-game-product" id="marketplace-product-id-1262"
          data-product-id="1262" data-product-name="GeoGuessr Steam Edition - 1 month of Unlimited - New Players Only"
          data-product-price="250" data-arp-tier="1" data-product-platform="Steam"
          data-product-website-url="https://store.steampowered.com/app/3478870/GeoGuessr_Steam_Edition/"
          data-product-in-stock="true" data-product-disabled="false" data-is-blind-auction="false"
          data-product-description='<p style="text-align:center;"><u><strong>* This code is for one month of GeoGuessr Unlimited. <em>Only vaild for new players*</em></strong></u></p>'></div>
        <div class="gamevault-marketplace-product marketplace-game-product" id="marketplace-product-id-1249"
          data-product-id="1249" data-product-name="FatalZone"
          data-product-price="1000" data-arp-tier="1" data-product-platform="Steam"
          data-product-website-url="https://www.fanatical.com/en/game/fatalzone"
          data-product-in-stock="true" data-product-disabled="false" data-is-blind-auction="false"
          data-product-description="&lt;p&gt;This is a code for Fanatical.com.&lt;/p&gt;"></div>
        <div class="gamevault-marketplace-product marketplace-game-product" id="marketplace-product-id-1248"
          data-product-id="1248" data-product-name="Snow Ash"
          data-product-price="2000" data-arp-tier="2" data-product-platform="Steam"
          data-product-website-url="https://store.steampowered.com/app/3367030/Snow_Ash/"
          data-product-in-stock="true" data-product-disabled="false" data-is-blind-auction="false"
          data-product-description="&lt;p&gt;Full game &amp; deckbuilder.&lt;/p&gt;"></div>
        <div class="gamevault-marketplace-product marketplace-game-product" id="marketplace-product-id-1245"
          data-product-id="1245" data-product-name="Crown of Hispania"
          data-product-price="2750" data-arp-tier="2" data-product-platform="Steam"
          data-product-website-url="https://store.steampowered.com/app/3374640/Crown_Of_Hispania/"
          data-product-in-stock="true" data-product-disabled="false" data-is-blind-auction="false"
          data-product-description="&lt;p&gt;Grand strategy.&lt;/p&gt;"></div>
        <div class="gamevault-marketplace-product marketplace-game-product" id="marketplace-product-id-1299"
          data-product-id="1299" data-product-name="Auction Game"
          data-product-price="500" data-arp-tier="1" data-product-platform="Steam"
          data-product-website-url="https://store.steampowered.com/app/999999/"
          data-product-in-stock="true" data-product-disabled="false" data-is-blind-auction="true"
          data-product-description="<p>Auction</p>"></div>"#;

        let games = parse_awa_vault(html);
        assert_eq!(games.len(), 5);
        assert!(!awa_vault_is_direct_steam_game(&games[0])); // GeoGuessr 1-month trial
        assert!(games[1].is_fanatical && !awa_vault_is_direct_steam_game(&games[1]));
        assert!(awa_vault_is_direct_steam_game(&games[2]) && games[2].steam_appid == Some(3367030));
        assert!(awa_vault_is_direct_steam_game(&games[3]) && games[3].steam_appid == Some(3374640));
        assert!(!awa_vault_is_direct_steam_game(&games[4])); // Blind auction

        let account = AwaAccount {
            arp: 3000,
            tier: 2,
            game_purchased: false,
            purchases: HashSet::new(),
        };
        let picked =
            pick_awa_vault_game(&account, &games, &HashSet::from([3367030]), &HashSet::new());
        assert_eq!(picked.map(|g| g.id), Some(1245));
    }

    #[test]
    fn alienware_vault_respects_monthly_limit_tier_and_arp_and_picks_cheapest_eligible() {
        let games = vec![
            AwaVaultGame {
                id: 2,
                name: "Expensive".into(),
                price: 2500,
                tier: 1,
                platform: "Steam".into(),
                in_stock: true,
                disabled: false,
                keys_left: None,
                is_blind_auction: false,
                website_url: "https://store.steampowered.com/app/20/".into(),
                description: "<p>Game</p>".into(),
                steam_appid: Some(20),
                is_fanatical: false,
            },
            AwaVaultGame {
                id: 3,
                name: "Tier 3 Only".into(),
                price: 500,
                tier: 3,
                platform: "Steam".into(),
                in_stock: true,
                disabled: false,
                keys_left: None,
                is_blind_auction: false,
                website_url: "https://store.steampowered.com/app/30/".into(),
                description: "<p>Game</p>".into(),
                steam_appid: Some(30),
                is_fanatical: false,
            },
            AwaVaultGame {
                id: 1,
                name: "Cheapest Eligible".into(),
                price: 1500,
                tier: 2,
                platform: "Steam".into(),
                in_stock: true,
                disabled: false,
                keys_left: None,
                is_blind_auction: false,
                website_url: "https://store.steampowered.com/app/10/".into(),
                description: "<p>Game</p>".into(),
                steam_appid: Some(10),
                is_fanatical: false,
            },
        ];
        let mut account = AwaAccount {
            arp: 3000,
            tier: 2,
            game_purchased: false,
            purchases: HashSet::new(),
        };
        assert_eq!(
            pick_awa_vault_game(&account, &games, &HashSet::new(), &HashSet::new()).map(|g| g.id),
            Some(1)
        );
        account.game_purchased = true;
        assert_eq!(
            pick_awa_vault_game(&account, &games, &HashSet::new(), &HashSet::new()),
            None
        );
        account.game_purchased = false;
        account.arp = 1000;
        assert_eq!(
            pick_awa_vault_game(&account, &games, &HashSet::new(), &HashSet::new()),
            None
        );
    }

    #[test]
    fn alienware_account_keys_parse_giveaways_and_rewards_and_flag_fanatical() {
        let gw_doc = json!({
            "success": true,
            "giveaways": [
                {
                    "giveaway_id": 2171259,
                    "giveaway_name": "EVERSPACE 2 Decal",
                    "giveaway_url": "/ucf/show/2171259/x",
                    "status": "assigned",
                    "value": "Q7RZK-4M2PX-9WBTD",
                    "giveaway_redemption_steps": "1. Open Steam"
                },
                {
                    "giveaway_id": 1249,
                    "giveaway_name": "FatalZone",
                    "giveaway_url": "https://www.alienwarearena.com/marketplace/game-vault",
                    "status": "assigned",
                    "value": "M3QPX-7RZ2K-W9TBD",
                    "giveaway_redemption_steps": ["Redeem on Fanatical.com"]
                }
            ]
        });
        let gw = parse_awa_giveaways_list(&gw_doc);
        assert_eq!(gw.len(), 2);
        assert_eq!(gw[0].id, "awa:giveaway:2171259");
        assert_eq!(gw[0].key, "Q7RZK-4M2PX-9WBTD");
        assert!(!gw[0].is_fanatical);
        assert!(gw[1].is_fanatical);

        let rew_doc = json!({
            "success": true,
            "rewards": [
                { "id": 9246245, "title": "Cranberry Border", "keyCode": null },
                { "id": 999, "title": "Snow Ash", "keyCode": "ABCDE-FGHIJ-KLMNO", "description": "Steam key" }
            ]
        });
        let rew = parse_awa_rewards_list(&rew_doc);
        assert_eq!(rew.len(), 1);
        assert_eq!(rew[0].id, "awa:reward:999");
        assert_eq!(rew[0].key, "ABCDE-FGHIJ-KLMNO");
        assert!(!rew[0].is_fanatical);
    }

    const AWA_TILES_1: &str = include_str!("../tests/fixtures/awa-community/tiles-page1.json");
    const AWA_TILES_2: &str = include_str!("../tests/fixtures/awa-community/tiles-page2.json");

    #[test]
    fn the_community_list_gives_each_giveaways_tier_close_time_and_the_accounts_flag() {
        let page = parse_awa_community_page(&serde_json::from_str(AWA_TILES_1).unwrap());
        let closes = crate::sites::parse_iso_utc("2026-12-14T20:00:00").unwrap();
        assert_eq!(
            page.iter()
                .map(|g| (g.id, g.tier, g.closes_at, g.user_has_entered))
                .collect::<Vec<_>>(),
            [
                (2176900, 1, Some(closes), false),
                (2176922, 4, crate::sites::parse_iso_utc("2026-12-18T13:00:00"), false),
                (2176893, 1, None, false),
            ]
        );
        assert_eq!(page[0].title, "Woodle Tree 2: Deluxe+");
        let entered = parse_awa_community_page(&json!({ "data": [
            { "id": 7, "title": "T", "tier": 1, "closesAt": "2026-12-14 20:00:00", "userHasEntered": true },
            { "id": 8, "title": "no tier", "closesAt": "2026-12-14 20:00:00" },
            { "title": "no id", "tier": 1 },
        ]}));
        assert_eq!(entered.len(), 1);
        assert!(entered[0].user_has_entered);
    }

    #[test]
    fn the_community_list_is_read_page_by_page_until_a_page_has_no_open_giveaway() {
        let (base, requests) = crate::fake_http::serve(|method, target, _| match (method, target) {
            ("GET", "/esi/featured-tile-data/CommunityGiveaway") => (200, AWA_TILES_1.to_string()),
            ("GET", "/esi/featured-tile-data/CommunityGiveaway/2") => (200, AWA_TILES_2.to_string()),
            _ => (404, String::new()),
        });
        let giveaways = awa_community_giveaways(&session(&base, &[]), &base).unwrap();
        assert_eq!(giveaways.len(), 5);
        assert_eq!(
            requests.lock().unwrap().iter().map(|r| r.split(' ').nth(1).unwrap().to_string()).collect::<Vec<_>>(),
            [
                "/esi/featured-tile-data/CommunityGiveaway",
                "/esi/featured-tile-data/CommunityGiveaway/2"
            ]
        );
    }

    #[test]
    fn alienware_open_at_handles_logged_out_and_signed_in_responses() {
        let logged_out = Arc::new(AtomicBool::new(true));
        let out_flag = logged_out.clone();
        let (base, _) = crate::fake_http::serve(move |method, target, _| {
            match (method, target) {
            ("GET", "/ajax/user/marketplace/user-data") if out_flag.load(Ordering::SeqCst) => (
                200,
                json!({ "success": true, "loggedOut": true }).to_string(),
            ),
            ("GET", "/ajax/user/marketplace/user-data") => (
                200,
                json!({
                    "success": true,
                    "loggedOut": false,
                    "arpSummary": 2500,
                    "userArpLevel": 2,
                    "gamePurchased": false,
                    "purchases": []
                })
                .to_string(),
            ),
            ("GET", "/marketplace/game-vault") => (
                200,
                r#"<div class="gamevault-marketplace-product" data-product-id="1248" data-product-name="Snow Ash" data-product-price="2000" data-arp-tier="2" data-product-platform="Steam" data-product-in-stock="true" data-product-disabled="false" data-is-blind-auction="false" data-product-website-url="https://store.steampowered.com/app/3367030/Snow_Ash/" data-product-description="<p>Game</p>"></div>"#
                    .to_string(),
            ),
            ("POST", "/account/giveaways/list") => (
                200,
                json!({ "success": true, "giveaways": [{ "giveaway_id": 77, "giveaway_name": "Snow Ash", "status": "assigned", "value": "Q7RZK-4M2PX-9WBTD" }] })
                    .to_string(),
            ),
            ("POST", "/account/rewards/list") => (
                200,
                json!({ "success": true, "rewards": [] }).to_string(),
            ),
            _ => (404, String::new()),
        }
        });

        let s = session(&base, &[]);
        let res_out = Alienware::open_at(&s, &base).unwrap();
        assert!(matches!(res_out, Err(o) if o.id == "signin:alienware"));

        logged_out.store(false, Ordering::SeqCst);
        let awa = Alienware::open_at(&s, &base).unwrap().ok().unwrap();
        assert_eq!((awa.account.arp, awa.account.tier), (2500, 2));
        assert_eq!(awa.vault.len(), 1);
        assert_eq!(awa.assigned_keys.len(), 1);
        assert_eq!(awa.assigned_keys[0].key, "Q7RZK-4M2PX-9WBTD");
        assert!(
            awa.community.is_err(),
            "an unreadable community list leaves the vault and keys as read"
        );
    }

    #[test]
    fn aliexpress_signin_cause_classifies_expiry_risk_mixed_and_unknown() {
        let cases = [
            (
                vec!["FAIL_SYS_SESSION_EXPIRED::Session过期"],
                crate::SigninCause::SessionExpired,
            ),
            (
                vec!["RGV587_ERROR::SM::哎哟喂,被挤爆啦,请稍后休息"],
                crate::SigninCause::Risk,
            ),
            (
                vec!["FAIL_BIZ_RISK_CONTROL::风控拦截"],
                crate::SigninCause::Risk,
            ),
            (
                vec!["FAIL_SYS_USER_VALIDATE::需要验证"],
                crate::SigninCause::Risk,
            ),
            (
                vec![
                    "FAIL_SYS_SESSION_EXPIRED::Session过期",
                    "RGV587_ERROR::SM::被挤爆啦",
                ],
                crate::SigninCause::Risk,
            ),
            (
                vec!["FAIL_SYS_ILLEGAL_ACCESS::非法请求"],
                crate::SigninCause::Unknown,
            ),
        ];
        for (ret, expected) in cases {
            let payload = json!({ "ret": ret, "data": { "url": "https://punish" } }).to_string();
            let (gateway, _) = coin_gateway(false, move |_, _| Some((200, payload.clone())));
            let run = coin_run(&gateway, true);
            assert_eq!(run.offers.len(), 1);
            assert_eq!(run.offers[0].id, "signin:aliexpress");
            assert_eq!(run.offers[0].signin_cause, Some(expected), "ret={ret:?}");
        }

        for body in [
            json!({ "ret": [] }).to_string(),
            "<html>captcha</html>".to_string(),
        ] {
            let (gateway, _) = coin_gateway(false, move |_, _| Some((200, body.clone())));
            let run = coin_run(&gateway, true);
            assert_eq!(run.offers.len(), 1);
            assert_eq!(run.offers[0].signin_cause, Some(crate::SigninCause::Unknown));
        }

        let dir =
            std::env::temp_dir().join(format!("pqpsteam-other-store-{}", std::process::id()));
        let unity_run = unity(&dir, &HashSet::new());
        assert_eq!(unity_run.offers[0].id, "signin:unity");
        assert_eq!(unity_run.offers[0].signin_cause, None);
    }
}
