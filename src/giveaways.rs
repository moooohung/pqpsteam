//! Giveaway sites the taskbot browser runner claims on. pqpsteam only finds their running giveaway
//! pages and lists each as a needs_you offer; the runner opens the page, does its tasks and
//! reports the key back through results.json.

use crate::net::Browser;
use crate::settings::Sites;
use crate::sites::{RSS_ITEM, RSS_LINK, RSS_TITLE, parse_iso_utc};
use crate::{Status, plain};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::LazyLock;

/// A giveaway page on a runner site, the address it is listed under, and the site's own pages that
/// share its form. The runner matches hosts exactly, so `indiedb.com` becomes `www.indiedb.com`,
/// and each page gets one form.
static PAGES: LazyLock<Vec<(Regex, &'static str, &'static [&'static str])>> = LazyLock::new(|| {
    [
        (
            r"https?://(?:www\.)?indiedb\.com/giveaways/([a-z0-9-]+)",
            "https://www.indiedb.com/giveaways/",
            &["prizes", "developers", "feed"][..],
        ),
        (
            r"https?://(?:www\.)?key-hub\.eu/giveaway/(\d+)",
            "https://key-hub.eu/giveaway/",
            &[],
        ),
        (
            r"https?://(?:www\.)?giveaway\.su/giveaway/view/(\d+)",
            "https://giveaway.su/giveaway/view/",
            &[],
        ),
        (
            r"https?://(?:www\.)?givee\.club/(?:[a-z]{2}/)?event/(\d+)",
            "https://givee.club/en/event/",
            &[],
        ),
        (
            r"https?://(?:www\.)?opiumpulses\.com/giveaways/([a-z0-9]{5}(?:/[a-z0-9-]+)?)\b",
            "https://www.opiumpulses.com/giveaways/",
            &[],
        ),
        (
            r"https?://(?:www\.)?opquests\.com/quests/(\d+)",
            "https://opquests.com/quests/",
            &[],
        ),
        (
            r"https?://(?:www\.)?freeru\.cc/(?:[a-z]{2}/)?games/giveaways/games/([a-z0-9-]+)",
            "https://freeru.cc/en/games/giveaways/games/",
            &[],
        ),
        // The taskbot bridge runs only on `view/`; `c/` and the directory's `giveaways/` name the
        // same giveaway.
        (
            r"https?://(?:www\.)?sweepwidget\.com/(?:c|view|giveaways)/(\d+-[a-z0-9]+)",
            "https://sweepwidget.com/view/",
            &[],
        ),
        (
            r"https?://(?:www\.)?giveawayhopper\.com/c/([a-z0-9_-]+)",
            "https://giveawayhopper.com/c/",
            &[],
        ),
        (
            r"https?://(?:www\.)?grabfreegame\.com/giveaway/([a-z0-9-]+-\d+)/?",
            "https://www.grabfreegame.com/giveaway/",
            &[],
        ),
        (
            r"https?://(?:www\.)?bananatic\.com/(?:[a-z]{2}/)?giveaway/(\d+)/?",
            "https://www.bananatic.com/eu/giveaway/",
            &[],
        ),
        (
            r"https?://(?:www\.)?keyjoker\.com/giveaways/([a-z0-9-]+)/?",
            "https://www.keyjoker.com/giveaways/",
            &[],
        ),
        (
            r"https?://give\.gamesforfarm\.com/game\?n=(\d+)",
            "https://give.gamesforfarm.com/game?n=",
            &[],
        ),
        (
            r"https?://(?:www\.)?prys\.revadike\.com/giveaway/?\?id=(\d+)",
            "https://prys.revadike.com/giveaway/?id=",
            &[],
        ),
        (
            r"https?://(?:www\.)?humblebundle\.com/store/([a-z0-9_-]+)",
            "https://www.humblebundle.com/store/",
            &["search", "api"],
        ),
    ]
    .into_iter()
    .map(|(re, page, site_pages)| (Regex::new(&format!("(?i){re}")).unwrap(), page, site_pages))
    .collect()
});

/// The first runner giveaway page in `text`: where it starts, and its listed address.
pub fn runner_page(text: &str) -> Option<(usize, String)> {
    PAGES
        .iter()
        .filter_map(|(re, page, site_pages)| {
            re.captures_iter(text)
                .find(|c| !site_pages.iter().any(|p| c[1].eq_ignore_ascii_case(p)))
                .map(|c| (c.get(0).unwrap().start(), format!("{page}{}", &c[1])))
        })
        .min_by_key(|(at, _)| *at)
}

/// The listed address of `url` when `url` itself is a runner giveaway page.
pub fn page_of(url: &str) -> Option<String> {
    runner_page(url.trim())
        .filter(|(at, _)| *at == 0)
        .map(|(_, page)| page)
}

pub fn is_runner_page(url: &str) -> bool {
    page_of(url).is_some()
}

/// Sites auto-task runs on whose pages come only from posts, as no site list here reads them.
const POSTED_AUTO_TASK_SITES: [&str; 1] = ["https://gleam.io/"];

/// A page where auto-task's tasks lead to a key: a runner page but a Humble store product, which
/// the runner claims into the Humble library, or a posted Gleam page.
pub fn is_key_giveaway(url: &str) -> bool {
    unfinishable(url).is_none()
        && (page_of(url).is_some_and(|page| !page.starts_with(HUMBLE_STORE))
            || POSTED_AUTO_TASK_SITES
                .iter()
                .any(|site| url.starts_with(site)))
}

const HUMBLE_STORE: &str = "https://www.humblebundle.com/store/";
const FREERU: &str = "https://freeru.cc/en/games/giveaways/games/";
const FREEANYWHERE: &str = "https://freeanywhere.net/";

/// The runner pages no runner can finish, with the status and the reason to record. FreeRu no
/// longer carries auto-task, and FreeAnyWhere now redirects to GamesForFarm.
pub fn unfinishable(url: &str) -> Option<(Status, &'static str)> {
    let page = page_of(url).unwrap_or_else(|| url.to_string());
    if page.starts_with(FREEANYWHERE) {
        Some((
            Status::Failed,
            "FreeAnyWhere: the browser runner cannot finish its giveaways because the site redirects to GamesForFarm",
        ))
    } else if page.starts_with(FREERU) {
        Some((
            Status::Failed,
            "FreeRu: the browser runner cannot finish its giveaways because the pages no longer carry the auto-task integration",
        ))
    } else {
        None
    }
}

static STEAM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)steam|스팀").unwrap());
// Steam and key within one phrase: GrabFreeGame's own cards read "STEAM game Gorky 17 Key GLOBAL".
static STEAM_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\bsteam\b|스팀)(?:[ \t:\-]+[\w'.]+){0,4}?[ \t:\-]*(?:\bkeys?\b|키)")
        .unwrap()
});
static NEGATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:no|not|without|never)\b").unwrap());
static NO_STEAM_KEY_BEFORE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:no|not|without|never)\s+(?:an?\s+|any\s+)?$").unwrap());
static NO_STEAM_KEY_AFTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?:is\s+|are\s+)?not\s+(?:required|needed|necessary)\b").unwrap()
});

/// Whether `text` names a Steam key as something given, not one it says is not needed.
fn names_steam_key(text: &str) -> bool {
    STEAM_KEY.find_iter(text).any(|m| {
        !NEGATION.is_match(m.as_str())
            && !NO_STEAM_KEY_BEFORE.is_match(&text[..m.start()])
            && !NO_STEAM_KEY_AFTER.is_match(&text[m.end()..])
    })
}
static FREE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)free|giveaway|免费|限免|喜加一|무료|공짜|나눔|100\s*%").unwrap()
});

pub const NOT_CONFIRMED_STEAM: &str =
    "Steam 게임·DLC 키 배포로 확인되지 않음 · 브라우저 러너 대상 아님";

/// Whether an announcement (`title` and `text`) names Steam and says nothing of another platform.
pub fn names_steam(title: &str, text: &str) -> bool {
    (STEAM.is_match(title) || STEAM.is_match(text))
        && !crate::sites::says_not_steam(title)
        && !crate::sites::says_not_steam(text)
}

/// Whether runner page `page` may go to the runner: only a free Steam game or DLC key on a page a
/// runner can finish does. Its announcement (`title` and `text`) names Steam and says nothing of
/// another platform. GrabFreeGame also lists codes redeemed inside other games, so there Steam
/// must name the prize as a key. It is no GamerPower "Other" giveaway (`kind`), and a Humble store
/// page, which sells as much as it gives, is announced as free in `title` or comes from a giveaway
/// list. A refusal is the status and the reason to record.
pub fn for_runner(
    page: &str,
    title: &str,
    text: &str,
    kind: &str,
    from_giveaway_list: bool,
) -> std::result::Result<(), (Status, &'static str)> {
    if let Some(refusal) = unfinishable(page) {
        return Err(refusal);
    }
    if !names_steam(title, text)
        || (page.starts_with("https://www.grabfreegame.com/")
            && !names_steam_key(&format!("{title}\n{text}")))
        || kind.eq_ignore_ascii_case("other")
    {
        return Err((Status::NotSteam, NOT_CONFIRMED_STEAM));
    }
    if page.starts_with(HUMBLE_STORE) && !from_giveaway_list && !FREE.is_match(title) {
        return Err((
            Status::NotFree,
            "무료 배포로 확인되지 않은 Humble 상점 페이지 · 브라우저 러너 대상 아님",
        ));
    }
    Ok(())
}

/// A running giveaway found on a site's own list.
pub struct Giveaway {
    /// `<site>:<giveaway>`: the offer id, and the `seen_threads` entry once listed.
    pub id: String,
    pub source: &'static str,
    /// Empty when the list shows only the game's picture.
    pub title: String,
    pub url: String,
    pub appid: Option<u64>,
    pub license_appid: Option<u64>,
    /// What the list says of it, its section heading and its card, for `for_runner`.
    pub text: String,
}

/// A runner site's own list of its giveaways.
struct List {
    key: &'static str,
    source: &'static str,
    url: &'static str,
    /// A separate page listing only running giveaways, when the main list also carries old ones.
    active: Option<&'static str>,
    /// The running giveaways: from the first marker to the second, or to the page's end.
    running: (&'static str, &'static str),
    /// Starts each giveaway's card.
    card: Regex,
    /// The giveaway's id in its card.
    id: Regex,
    /// Its page; `{}` is the id.
    page: &'static str,
    title: Option<Regex>,
    /// A card is taken only when this matches it.
    wanted: Option<Regex>,
}

impl List {
    fn running_url(&self) -> &'static str {
        self.active.unwrap_or(self.url)
    }
}

/// Opium Pulses shows signed-out visitors an empty list, GiveawayHopper and SweepWidget's own
/// pages list no game giveaways of their own, and Humble's store answers Oracle with Cloudflare;
/// their pages come only from Keylol and GamerPower.
static LISTS: LazyLock<Vec<List>> = LazyLock::new(|| {
    let re = |s: &str| Regex::new(s).unwrap();
    vec![
        List {
            key: "keyhub",
            source: "KeyHub",
            url: "https://key-hub.eu/",
            active: None,
            running: ("Active giveaways", "Finished Giveaways"),
            card: re(r#"class="card""#),
            id: re(r#"href="/giveaway/(\d+)""#),
            page: "https://key-hub.eu/giveaway/{}",
            title: None,
            wanted: None,
        },
        List {
            key: "giveawaysu",
            source: "GiveAway.su",
            url: "https://giveaway.su/",
            active: None,
            running: ("All active Steam key giveaways", "<footer"),
            card: re(r#"href="/giveaway/view/"#),
            id: re(r"^(\d+)"),
            page: "https://giveaway.su/giveaway/view/{}",
            title: Some(re(r#"vertical-align-middle"[^>]*>\s*([^<]+?)\s*<"#)),
            wanted: None,
        },
        List {
            key: "givee",
            source: "Givee.Club",
            url: "https://givee.club/en",
            active: None,
            running: ("All active giveaways", "<footer"),
            card: re(r#"href="/event/"#),
            id: re(r"^(\d+)"),
            page: "https://givee.club/en/event/{}",
            title: Some(re(r#"vertical-align-middle">([^<]+)<"#)),
            wanted: Some(re("event-platform-steam")),
        },
        List {
            key: "opquests",
            source: "OPQuests",
            url: "https://opquests.com/",
            active: None,
            running: ("Steam Game Quests", "<footer"),
            card: re("data-quest-card"),
            id: re(r#"opquests\.com/quests/(\d+)""#),
            page: "https://opquests.com/quests/{}",
            title: Some(re(r#"<div class="py-4">([^<]+)<"#)),
            // A quest above the lowest rank stays closed to a new account; one without keys is spent.
            wanted: Some(re(
                r"(?s)Required Rank</div>\s*<div[^>]*>\s*New\s*</div>.*?Available Keys</div>\s*<div[^>]*>\s*[1-9][\d,]*\s+of",
            )),
        },
        List {
            key: "grabfreegame",
            source: "GrabFreeGame",
            url: "https://www.grabfreegame.com/",
            active: Some("https://www.grabfreegame.com/active/"),
            running: ("<ul class=\"giveaways\">", "<footer"),
            card: re(r#"<li(?:\s[^>]*)?>"#),
            id: re(r#"href="https://www\.grabfreegame\.com/giveaway/([a-z0-9-]+-\d+)/""#),
            page: "https://www.grabfreegame.com/giveaway/{}",
            title: Some(re(r#"<span class="name">([^<]+)</span>"#)),
            wanted: Some(re("keys left")),
        },
        List {
            key: "bananatic",
            source: "Bananatic",
            url: "https://www.bananatic.com/eu/giveaway/",
            active: None,
            running: ("<ul class=\"giveaways\">", "<footer"),
            card: re(r#"<li(?:\s[^>]*)?>"#),
            id: re(r#"href="https://www\.bananatic\.com/eu/giveaway/(\d+)/""#),
            page: "https://www.bananatic.com/eu/giveaway/{}",
            title: Some(re(r#"<span class="name">([^<]+)</span>"#)),
            wanted: Some(re("keys left")),
        },
        List {
            key: "gamesforfarm",
            source: "GamesForFarm",
            url: "https://give.gamesforfarm.com/",
            active: None,
            running: ("Active giveaways", "<footer"),
            card: re(r#"class="razdachi__card"#),
            id: re(r#"href="/game\?n=(\d+)""#),
            page: "https://give.gamesforfarm.com/game?n={}",
            title: Some(re(r#"class="card-content__title">([^<]+)</a>"#)),
            wanted: Some(re(r#"alt="steam""#)),
        },
        List {
            key: "keyjoker",
            source: "KeyJoker",
            url: "https://www.keyjoker.com/",
            active: None,
            running: ("Instant Steam Key Giveaways", "<footer"),
            card: re(r#"class="card game-card mb-4""#),
            id: re(r#"href="https://www\.keyjoker\.com/giveaways/([a-z0-9-]+)""#),
            page: "https://www.keyjoker.com/giveaways/{}",
            title: Some(re(r#"class="card-header">([^<]+)</h5>"#)),
            wanted: None,
        },
        List {
            key: "freeru",
            source: "FreeRu",
            url: "https://freeru.cc/en/games/giveaways/games",
            active: None,
            running: (r#"class="giveaway-card""#, "<footer"),
            card: re(r#"class="giveaway-card""#),
            id: re(r#"href="/en/games/giveaways/games/([a-z0-9-]+)""#),
            page: "https://freeru.cc/en/games/giveaways/games/{}",
            title: Some(re(r#"giveaway-card__title"[^>]*>([^<]+)<"#)),
            wanted: Some(re(r"giveaway-card__badge[^>]*>\s*Active\s*<")),
        },
        List {
            key: "sweepwidget",
            source: "SweepWidget",
            url: "https://sweepwidget.com/giveaways/",
            active: None,
            running: ("giveaway-grid", "<footer"),
            card: re(r#"class="card-title(?:\s[^"]*)?""#),
            id: re(r#"sweepwidget\.com/giveaways/(\d+-[a-z0-9]+)""#),
            page: "https://sweepwidget.com/view/{}",
            title: Some(re(r#"giveaways/\d+-[a-z0-9]+">([^<]+)<"#)),
            // The directory lists every kind of prize; a Steam key is named in the title.
            wanted: Some(re(r"(?i)^[^<]*<a [^>]*>[^<]*\bsteam\b")),
        },
        List {
            key: "prys",
            source: "Prys",
            url: "https://prys.revadike.com/",
            active: None,
            running: ("Ongoing Giveaways", "</table>"),
            card: re(r"<tr(?:\s[^>]*)?>"),
            id: re(r#"href="/giveaway/\?id=(\d+)""#),
            page: "https://prys.revadike.com/giveaway/?id={}",
            title: Some(re(r#"href="/giveaway/\?id=\d+"[^>]*>([^<]+)<"#)),
            // Steam-ness must come from the list row's title or description, not giveaway step text.
            wanted: Some(re(
                r#"(?is)href="/giveaway/\?id=\d+"[^>]*>(?:[^<]*\bsteam\b|[^<]*</a>\s*(?:</td>\s*)?<td[^>]*>(?:[^<]|<(?:/(?:[^tT]|[tT][^dD])|[^/tT]))*?\bsteam\b)"#,
            )),
        },
    ]
});

pub fn list_url(key: &str) -> Option<&'static str> {
    LISTS
        .iter()
        .find(|list| list.key == key)
        .map(List::running_url)
}

pub fn list_source(key: &str) -> Option<&'static str> {
    LISTS
        .iter()
        .find(|list| list.key == key)
        .map(|list| list.source)
}

pub fn list_key(page: &str) -> Option<&'static str> {
    LISTS
        .iter()
        .find(|list| page.starts_with(list.url.trim_end_matches('/')))
        .map(|list| list.key)
}

/// The list whose giveaway pages are on `url`'s host.
pub fn list_of_page(url: &str) -> Option<&'static str> {
    let host = host_of(url)?;
    LISTS
        .iter()
        .find(|list| host_of(list.page).as_deref() == Some(host.as_str()))
        .map(|list| list.key)
}

fn host_of(page: &str) -> Option<String> {
    reqwest::Url::parse(page)
        .ok()?
        .host_str()
        .map(|host| host.trim_start_matches("www.").to_ascii_lowercase())
}

/// The giveaways the list `key` shows as running, or none when the page is no such list: it lacks
/// the running section's start or end marker. An empty section, or one whose cards all fail the
/// list's filter (OPQuests' rank and keys), is read and runs none.
pub fn running_urls(key: &str, page: &str) -> Option<BTreeSet<String>> {
    let list = LISTS.iter().find(|list| list.key == key)?;
    let start = page.find(list.running.0)?;
    page[start..].find(list.running.1)?;
    Some(parse(list, page).into_iter().map(|g| g.url).collect())
}

/// A link without its scheme, `www.`, query, fragment and trailing slash, lowercased.
fn bare(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    rest.trim_start_matches("www.")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

/// The list pages `scan` reads (IndieDB's list stands for its feed), and the pages such a site keeps
/// beside its giveaways (IndieDB's prizes).
static LISTED_PAGES: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let lists: HashSet<String> = LISTS
        .iter()
        .flat_map(|l| [l.url, l.running_url()])
        .map(bare)
        .chain([bare("https://www.indiedb.com/giveaways")])
        .collect();
    let beside = PAGES.iter().flat_map(|(_, page, site_pages)| {
        let list = bare(page);
        let listed = lists.contains(&list);
        site_pages
            .iter()
            .filter(move |_| listed)
            .map(move |p| format!("{list}/{p}"))
    });
    lists.clone().into_iter().chain(beside).collect()
});

/// Whether `url` is a runner site's list page `scan` reads, or a page of that site beside its
/// giveaways; neither is a giveaway, and the list brings in the site's giveaways by itself.
pub fn is_listed_site_page(url: &str) -> bool {
    LISTED_PAGES.contains(&bare(url))
}

const INDIEDB_RSS: &str = "https://rss.indiedb.com/giveaways/feed/rss.xml";
/// A feed item carries the giveaway's start; the giveaway ends the next day, so it is open until two days after its start.
/// IndieDB also gives away itch.io keys, so an item counts only when its text names Steam.
const INDIEDB_OPEN: u64 = 2 * 86400;
static RSS_DESCRIPTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<description>(.*?)</description>").unwrap());

static STEAM_APP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"steam/apps/(\d+)/").unwrap());
static STEAM_STORE_APP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"store\.steampowered\.com/app/(\d+)").unwrap());
static STEAM_INSTALL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\bhref="steam://install/([1-9][0-9]*)""#).unwrap());
static GIVEE_GUIDE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"howto/steam/(?:install-game|play-free|add-to-account)/").unwrap()
});

fn givee_license(body: &str) -> Option<u64> {
    if body.contains("Get cdkey") || body.contains("Register entry") {
        return None;
    }
    if let Some(captures) = STEAM_INSTALL.captures(body) {
        return captures[1].parse().ok();
    }
    if !GIVEE_GUIDE.is_match(body) {
        return None;
    }
    STEAM_STORE_APP.captures(body)?[1].parse().ok()
}

fn is_givee_promo(g: &Giveaway) -> bool {
    g.id.starts_with("givee:")
        && g.text.contains("event-type-icon-giveaway")
        && plain(&g.text).contains("Promo instant reward")
}

pub fn givee_promo_pages(html: &str) -> HashSet<String> {
    let list = LISTS.iter().find(|list| list.key == "givee").unwrap();
    parse(list, html)
        .into_iter()
        .filter(is_givee_promo)
        .map(|g| g.url)
        .collect()
}

pub fn givee_promo_license(
    url: &str,
    event: impl FnOnce(&str) -> anyhow::Result<String>,
) -> anyhow::Result<Option<u64>> {
    Ok(givee_license(&event(url)?))
}

fn resolve_givee_promo(
    g: &mut Giveaway,
    event: impl FnOnce(&str) -> anyhow::Result<String>,
) -> anyhow::Result<()> {
    if is_givee_promo(g) {
        g.license_appid = givee_promo_license(&g.url, event)?;
    }
    Ok(())
}

static GIVEAWAYSU_DESCRIPTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<div class="giveaway-description">(.*?)</div>"#).unwrap());
static GIVEAWAYSU_TASK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\btasks?\b|\bcomplete\b|\byou need\b|\bneed (?:discord|twitter|instagram|facebook|youtube|twitch)\b")
        .unwrap()
});

fn giveawaysu_license(id: &str, body: &str) -> Option<u64> {
    let captures = GIVEAWAYSU_DESCRIPTION.captures(body);
    let description = captures.as_ref().map_or(body, |captures| &captures[1]);
    if body.contains(r#"id="actions""#)
        || body.contains(r#"id="getKey""#)
        || GIVEAWAYSU_TASK.is_match(description)
    {
        return None;
    }
    if let Some(captures) = STEAM_INSTALL.captures(body) {
        return captures[1].parse().ok();
    }
    let account_guide = body.contains("Game page on Steam:")
        && (body.contains("Game will be added to your account")
            || body.contains("Game will be connected to your account"))
        || body.contains("will be granted to your account");
    if account_guide {
        return STEAM_STORE_APP
            .captures(body)
            .and_then(|captures| captures[1].parse().ok());
    }
    // The production guest page has no Steam link; SteamDB names this DLC app/1788140.
    if id == "giveawaysu:1948"
        && body.contains("10th Anniversary Jester Mask")
        && body.contains("Gleam")
    {
        return Some(1788140);
    }
    None
}

pub fn giveawaysu_giveaways(html: &str) -> Vec<Giveaway> {
    let list = LISTS.iter().find(|list| list.key == "giveawaysu").unwrap();
    parse(list, html)
}

pub fn giveawaysu_promo_license(
    id: &str,
    url: &str,
    event: impl FnOnce(&str) -> anyhow::Result<String>,
) -> anyhow::Result<Option<u64>> {
    let body = event(url)?;
    // Signed out, the page hides the guide's install link and instructions, so it proves nothing.
    if !body.to_ascii_lowercase().contains("logout") {
        anyhow::bail!("GiveAway.su showed the page signed out; push the giveawaysu jar");
    }
    Ok(giveawaysu_license(id, &body))
}

fn resolve_giveawaysu_promo(
    g: &mut Giveaway,
    event: impl FnOnce(&str) -> anyhow::Result<String>,
) -> anyhow::Result<()> {
    if !g.id.starts_with("giveawaysu:") {
        return Ok(());
    }
    g.license_appid = giveawaysu_promo_license(&g.id, &g.url, event)?;
    Ok(())
}

static RSS_DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<pubDate>\w{3}, (\d{1,2}) (\w{3}) (\d{4}) (\d{2}:\d{2}:\d{2}) \+0000").unwrap()
});
static ENTITY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"&#(\d+);").unwrap());

fn title_text(html: &str) -> String {
    ENTITY
        .replace_all(&plain(html), |c: &regex::Captures| {
            c[1].parse()
                .ok()
                .and_then(char::from_u32)
                .map_or_else(|| c[0].to_string(), String::from)
        })
        .into_owned()
}

fn parse(list: &List, page: &str) -> Vec<Giveaway> {
    let running = crate::between(page, list.running.0, list.running.1);
    list.card
        .split(running)
        .skip(1)
        .filter(|card| list.wanted.as_ref().is_none_or(|w| w.is_match(card)))
        .filter_map(|card| {
            let id = list.id.captures(card)?[1].to_string();
            Some(Giveaway {
                id: format!("{}:{id}", list.key),
                source: list.source,
                title: list
                    .title
                    .as_ref()
                    .and_then(|t| t.captures(card))
                    .map(|c| title_text(&c[1]))
                    .unwrap_or_default(),
                url: list.page.replace("{}", &id),
                appid: STEAM_APP.captures(card).and_then(|c| c[1].parse().ok()),
                license_appid: None,
                text: format!("{}\n{card}", list.running.0),
            })
        })
        .collect()
}

fn rss_start(item: &str) -> Option<u64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let c = RSS_DATE.captures(item)?;
    let month = MONTHS.iter().position(|m| *m == &c[2])? + 1;
    let day: u32 = c[1].parse().ok()?;
    parse_iso_utc(&format!("{}-{month:02}-{day:02}T{}", &c[3], &c[4]))
}

fn parse_indiedb(xml: &str, now: u64) -> Vec<Giveaway> {
    RSS_ITEM
        .captures_iter(xml)
        .filter_map(|item| {
            let item = &item[1];
            let start = rss_start(item)?;
            if now < start || now >= start + INDIEDB_OPEN {
                return None;
            }
            let title = RSS_TITLE
                .captures(item)
                .map(|t| title_text(&t[1]))
                .unwrap_or_default();
            let url = page_of(&RSS_LINK.captures(item)?[1])?;
            Some(Giveaway {
                id: format!("indiedb:{}", url.rsplit('/').next()?),
                source: "IndieDB",
                title,
                url,
                appid: None,
                license_appid: None,
                text: RSS_DESCRIPTION
                    .captures(item)
                    .map(|d| title_text(&d[1]))
                    .unwrap_or_default(),
            })
        })
        .collect()
}

/// The giveaways one list hands on this pass: not listed before and at most a few. Owned games
/// stay eligible because their keys can still be given away. Free licenses are filtered later.
/// The runner opens every link in a full browser, and the site sees each of those visits, so a
/// pass takes at most `per_site` new giveaways of a site.
fn pick(
    found: Vec<Giveaway>,
    seen: &BTreeSet<String>,
    per_site: usize,
) -> impl Iterator<Item = Giveaway> {
    found
        .into_iter()
        .filter(move |g| !seen.contains(&g.id))
        .take(per_site)
}

fn keyjoker_appid(page: &str) -> Option<u64> {
    STEAM_STORE_APP.captures(page)?[1].parse().ok()
}

fn keyjoker_pick(mut found: Vec<Giveaway>, owned: &HashSet<u64>, per_site: usize) -> Vec<Giveaway> {
    found.sort_by_key(|g| g.appid.is_some_and(|appid| owned.contains(&appid)));
    found.truncate(per_site);
    found
}

fn scan_keyjoker(
    found: Vec<Giveaway>,
    browser: &Browser,
    list: &List,
    seen: &BTreeSet<String>,
    owned: &HashSet<u64>,
    per_site: usize,
    errors: &mut Vec<String>,
) -> Vec<Giveaway> {
    let mut out = Vec::new();
    if per_site == 0 {
        return out;
    }
    for mut g in found {
        if seen.contains(&g.id) {
            continue;
        }
        match browser.get(&g.url, Some(list.url)) {
            Ok(page) => match keyjoker_appid(&page) {
                Some(appid) => g.appid = Some(appid),
                None => {
                    errors.push(format!("{}: the giveaway page named no Steam app", g.id));
                    continue;
                }
            },
            Err(e) => {
                errors.push(format!("{}: {e:#}", g.id));
                continue;
            }
        }
        out.push(g);
    }
    keyjoker_pick(out, owned, per_site)
}

/// Reads once the list of each site switched on in `sites`; also gives every running section read,
/// by list key.
pub fn scan(
    browser: &Browser,
    seen: &BTreeSet<String>,
    owned: &HashSet<u64>,
    now: u64,
    per_site: usize,
    sites: &Sites,
    giveawaysu: Option<&crate::stores::Session>,
) -> (
    Vec<Giveaway>,
    Vec<String>,
    BTreeMap<&'static str, BTreeSet<String>>,
) {
    let (mut out, mut errors, mut running) = (Vec::new(), Vec::new(), BTreeMap::new());
    for list in LISTS.iter().filter(|l| sites.get(l.key)) {
        match browser.get(list.running_url(), None) {
            Ok(page) => {
                if let Some(urls) = running_urls(list.key, &page) {
                    running.insert(list.key, urls);
                }
                let found = parse(list, &page);
                let found = if list.key == "keyjoker" {
                    scan_keyjoker(found, browser, list, seen, owned, per_site, &mut errors)
                } else {
                    pick(found, seen, per_site).collect()
                };
                for mut g in found {
                    if let Err(e) = resolve_givee_promo(&mut g, |url| {
                        browser.get(url, Some(list.running_url()))
                    }) {
                        errors.push(format!("{}: {e:#}", g.id));
                        continue;
                    }
                    if list.key == "giveawaysu"
                        && let Err(e) = resolve_giveawaysu_promo(&mut g, |url| match giveawaysu {
                            Some(session) => session.get(url),
                            None => browser.get(url, Some(list.running_url())),
                        })
                    {
                        errors.push(format!("{}: {e:#}", g.id));
                        continue;
                    }
                    out.push(g);
                }
            }
            Err(e) => errors.push(format!("{}: {e:#}", list.source)),
        }
    }
    if sites.indiedb {
        match browser.get(INDIEDB_RSS, None) {
            Ok(xml) => out.extend(pick(parse_indiedb(&xml, now), seen, per_site)),
            Err(e) => errors.push(format!("IndieDB: {e:#}")),
        }
    }
    (out, errors, running)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(text: &str) -> Option<String> {
        runner_page(text).map(|(_, url)| url)
    }

    fn list(key: &str) -> &'static List {
        LISTS.iter().find(|l| l.key == key).unwrap()
    }

    fn ids(found: &[Giveaway]) -> Vec<&str> {
        found.iter().map(|g| g.id.as_str()).collect()
    }

    #[test]
    fn runner_pages_are_listed_under_the_host_the_runner_matches() {
        assert_eq!(
            page("indiedb完成任务 https://indiedb.com/giveaways/hellward-pilgrimage 抽取")
                .as_deref(),
            Some("https://www.indiedb.com/giveaways/hellward-pilgrimage")
        );
        assert_eq!(
            page(r#"<a href="https://givee.club/ru/event/1515">"#).as_deref(),
            Some("https://givee.club/en/event/1515")
        );
        assert_eq!(
            page("https://www.opiumpulses.com/giveaways/VNePe/reveal").as_deref(),
            Some("https://www.opiumpulses.com/giveaways/VNePe/reveal")
        );
        assert_eq!(
            page("https://www.humblebundle.com/store/x-game?hmb_source=gamerpower").as_deref(),
            Some("https://www.humblebundle.com/store/x-game")
        );
        assert_eq!(
            page("https://www.grabfreegame.com/giveaway/my-memory-of-us-steam-free-287/")
                .as_deref(),
            Some("https://www.grabfreegame.com/giveaway/my-memory-of-us-steam-free-287")
        );
        assert_eq!(
            page("https://www.bananatic.com/de/giveaway/28/").as_deref(),
            Some("https://www.bananatic.com/eu/giveaway/28")
        );
        assert_eq!(
            page("https://www.keyjoker.com/giveaways/assassin-of-dombardos").as_deref(),
            Some("https://www.keyjoker.com/giveaways/assassin-of-dombardos")
        );
        assert_eq!(
            page("https://give.gamesforfarm.com/game?n=209").as_deref(),
            Some("https://give.gamesforfarm.com/game?n=209")
        );
        for not_a_giveaway in [
            "https://www.humblebundle.com/store/search?sort=discount",
            "https://www.humblebundle.com/store/api/search",
            "https://www.opiumpulses.com/giveaways",
            // A Keylol post about an IndieDB giveaway that links only the site's own pages.
            "https://www.indiedb.com/giveaways https://www.indiedb.com/giveaways/prizes",
            "https://givekey.ru/giveaway/1",
        ] {
            assert_eq!(page(not_a_giveaway), None, "{not_a_giveaway}");
        }
        assert_eq!(
            page("https://www.indiedb.com/giveaways/prizes https://www.indiedb.com/giveaways/mossback")
                .as_deref(),
            Some("https://www.indiedb.com/giveaways/mossback")
        );
        // The first claim link in a post wins: a Humble store page after a Gleam link is its game's shop.
        assert_eq!(
            crate::sites::extract_external_claim_url(
                "https://gleam.io/jV2xh/dungeon-forge https://www.humblebundle.com/store/dungeon-forge"
            )
            .as_deref(),
            Some("https://gleam.io/jV2xh/dungeon-forge")
        );
    }

    #[test]
    fn each_list_yields_only_its_running_giveaways() {
        let keyhub = r#"<h2>Active giveaways</h2><div class="card"><a href="/giveaway/128"><img src="https://steamcdn-a.akamaihd.net/steam/apps/255690/header.jpg"></a></div>
            <h2>Finished Giveaways</h2><div class="card"><a href="/giveaway/127"><img src="https://steamcdn-a.akamaihd.net/steam/apps/10/header.jpg"></a></div>"#;
        let got = parse(list("keyhub"), keyhub);
        assert_eq!(ids(&got), ["keyhub:128"]);
        assert_eq!(
            (got[0].url.as_str(), got[0].appid),
            ("https://key-hub.eu/giveaway/128", Some(255690))
        );

        let giveawaysu = r#"<h1>All active Steam key giveaways</h1>
            <a href="/giveaway/view/2115" class="giveaway-item">
              <div class="giveaway-title"><div class="vertical-align"><div class="vertical-align-middle"> Volcanic Blocks </div></div></div>
              <img src="https://steamcdn-a.akamaihd.net/steam/apps/912760/header.jpg?t=1"></a><footer>"#;
        let got = parse(list("giveawaysu"), giveawaysu);
        assert_eq!(
            (got[0].title.as_str(), got[0].appid),
            ("Volcanic Blocks", Some(912760))
        );

        let givee = r#"<h1>All active giveaways</h1>
            <a href="/event/1515" class="event-card"><i class="spritesheet event-platform event-platform-steam"></i><div class="vertical-align-middle"> Cinema Tycoon </div></a>
            <a href="/event/1516" class="event-card"><i class="spritesheet event-platform event-platform-gog"></i><div class="vertical-align-middle"> Other </div></a>"#;
        let got = parse(list("givee"), givee);
        assert_eq!(ids(&got), ["givee:1515"]);
        assert_eq!(got[0].url, "https://givee.club/en/event/1515");

        let quest = |id: u32, rank: &str, keys: &str| {
            format!(
                r#"<div data-quest-card><a href="https://opquests.com/quests/{id}"><div class="py-4">Q{id}</div>
                <div class="text-gray-400">Required Rank</div><div class=""> {rank} </div>
                <div class="text-gray-400">Available Keys</div><div class="">
                    {keys}
                    of
                    4,313</div></a></div>"#
            )
        };
        let opquests = format!(
            "Steam Game Quests{}{}{}",
            quest(411, "New", "95"),
            quest(866, "Bronze", "1,130"),
            quest(12, "New", "0")
        );
        assert_eq!(ids(&parse(list("opquests"), &opquests)), ["opquests:411"]);

        let freeru = r#"<div class="giveaway-card"><span class="giveaway-card__badge badge badge-blue" data-v-1>Active</span>
            <h5 class="giveaway-card__title" data-v-1>Random Steam Key Giveaway</h5><a href="/en/games/giveaways/games/bigrandomsteam">Go over</a></div>
            <div class="giveaway-card"><span class="giveaway-card__badge badge badge-red" data-v-1>Ended</span>
            <h5 class="giveaway-card__title" data-v-1>Shiro</h5><a href="/en/games/giveaways/games/shirogiveaway">Go over</a></div>"#;
        assert_eq!(
            ids(&parse(list("freeru"), freeru)),
            ["freeru:bigrandomsteam"]
        );

        let sweepwidget = r#"<div class="giveaway-grid">
            <h3 class="card-title text-lg font-semibold mb-2"> <a href="https://sweepwidget.com/giveaways/102434-wfvkh3e9"> 10 Steam keys Giveaway </a></h3>
            <h3 class="card-title-extra"> <a href="https://sweepwidget.com/giveaways/103276-abcdefgh"> Not a Steam card title </a></h3>
            <h3 class="card-title text-lg"> <a href="https://sweepwidget.com/giveaways/103277-vtmslewf"> Win a Dyson Airsmooth </a></h3>"#;
        assert_eq!(
            ids(&parse(list("sweepwidget"), sweepwidget)),
            ["sweepwidget:102434-wfvkh3e9"]
        );

        let grabfreegame = r#"<ul class="giveaways"><li><span class="name">My Memory of Us STEAM FREE</span><p>Pick up STEAM game My Memory of Us GLOBAL</p><span class="left">keys left <b>12</b></span><a href="https://www.grabfreegame.com/giveaway/my-memory-of-us-steam-free-287/">Enter</a></li><li class="complete"><span class="name">Old Steam game</span><span class="left">Ended</span><a href="https://www.grabfreegame.com/giveaway/old-steam-game-1/">Enter</a></li></ul><footer>"#;
        let got = parse(list("grabfreegame"), grabfreegame);
        assert_eq!(ids(&got), ["grabfreegame:my-memory-of-us-steam-free-287"]);
        assert_eq!(got[0].title, "My Memory of Us STEAM FREE");

        let bananatic = r#"<ul class="giveaways"><li><span class="name">Deponia: The Complete Journey</span><p>Finish 3 simple quests and get Deponia: The Complete Journey - Steam Key</p><span class="left">keys left <b>97</b></span><a href="https://www.bananatic.com/eu/giveaway/28/">Enter</a></li><li class="complete"><span class="name">Old game</span><span class="left">Ended</span><a href="https://www.bananatic.com/eu/giveaway/27/">Enter</a></li></ul><footer>"#;
        let got = parse(list("bananatic"), bananatic);
        assert_eq!(ids(&got), ["bananatic:28"]);
        assert_eq!(got[0].url, "https://www.bananatic.com/eu/giveaway/28");

        let gamesforfarm = r#"<h2>Active giveaways</h2><div class="razdachi__card "><div class="razdachi__card-content"><a href="/game?n=209" class="card-content__title">Puzzles Raccoons</a><div class="card-content__platforms"><img src="/assets/images/icons-2/steam.png" alt="steam"></div></div></div><div class="razdachi__card "><a href="/game?n=208" class="card-content__title">Browser game</a><img src="/assets/images/icons-2/site.png" alt="site"></div><footer>"#;
        let got = parse(list("gamesforfarm"), gamesforfarm);
        assert_eq!(ids(&got), ["gamesforfarm:209"]);
        assert_eq!(got[0].url, "https://give.gamesforfarm.com/game?n=209");

        let keyjoker = r#"<h1>Instant Steam Key Giveaways</h1><div class="card game-card mb-4"><h5 class="card-header">Assassin Of Dombardos</h5><div class="card-body"><a href="https://www.keyjoker.com/giveaways/assassin-of-dombardos"><img src="game.jpg"></a></div></div><footer>"#;
        let got = parse(list("keyjoker"), keyjoker);
        assert_eq!(ids(&got), ["keyjoker:assassin-of-dombardos"]);
        assert_eq!(
            got[0].url,
            "https://www.keyjoker.com/giveaways/assassin-of-dombardos"
        );
    }

    #[test]
    fn grabfreegame_reads_the_active_list_and_only_steam_key_cards_reach_the_runner() {
        let active = "https://www.grabfreegame.com/active/";
        assert_eq!(list_url("grabfreegame"), Some(active));
        assert!(is_listed_site_page("https://www.grabfreegame.com/"));
        assert!(is_listed_site_page(active));
        let html = r#"<ul class="giveaways">
            <li><span class="name">Active Steam Key Game</span><p>Pick up a Steam key</p><span class="left">keys left <b>12</b></span><a href="https://www.grabfreegame.com/giveaway/active-steam-key-game-278/">Enter</a></li>
            <li><span class="name">Free DLC Codes For Clash Mutants Vs Pirates</span><p>An in-game code</p><span class="left">keys left <b>1398</b></span><a href="https://www.grabfreegame.com/giveaway/free-dlc-codes-for-clash-mutants-vs-pirates-279/">Enter</a></li></ul><footer>"#;
        let got = parse(list("grabfreegame"), html);
        assert_eq!(
            ids(&got),
            [
                "grabfreegame:active-steam-key-game-278",
                "grabfreegame:free-dlc-codes-for-clash-mutants-vs-pirates-279",
            ]
        );
        let verdicts: Vec<_> = got
            .iter()
            .map(|g| for_runner(&g.url, &g.title, &g.text, "", true))
            .collect();
        assert!(verdicts[0].is_ok());
        assert_eq!(verdicts[1].unwrap_err().0, Status::NotSteam);
        let running = running_urls("grabfreegame", html).unwrap();
        assert!(!running.contains(
            "https://www.grabfreegame.com/giveaway/used-keys-included-no-replacements-free-god-vs-zombies-steam-keys-162"
        ));

        // https://www.grabfreegame.com/active/ and the linked card, fetched 2026-12-04.
        let live_card = r#"<ul class="giveaways">
            <li><span class="name">Free DLC Codes For Clash Mutants Vs Pirates</span><p>Free Clash Mutants Vs Pirates DLC Codes

Download and open the game and click the redeem code button, put your gift code, and enjoy!
Clash: Mutants vs Pirates - Third-Person MOBA Blending Sci-fi and
Fantasy announced Today!

Each key will give you:
1- Cute Soldier Avatar
2-50 Orbs
3- 300 Gold
4- &quot;Pro noob&quot; Title</p><span class="left">keys left <b>1398</b></span><a href="https://www.grabfreegame.com/giveaway/free-dlc-codes-for-clash-mutants-vs-pirates-279/">Enter</a></li></ul><footer>"#;
        let got = parse(list("grabfreegame"), live_card);
        assert_eq!(
            ids(&got),
            ["grabfreegame:free-dlc-codes-for-clash-mutants-vs-pirates-279"]
        );
        let verdict = for_runner(&got[0].url, &got[0].title, &got[0].text, "", true);
        assert_eq!(verdict.unwrap_err().0, Status::NotSteam);
        let steam_mention = format!("{}\n<p>Available on Steam</p>", got[0].text);
        let verdict = for_runner(&got[0].url, &got[0].title, &steam_mention, "", true);
        assert_eq!(verdict.unwrap_err().0, Status::NotSteam);

        // GrabFreeGame's own card wording for a Steam key (its ended "Gorky 17" giveaway).
        let card = "https://www.grabfreegame.com/giveaway/free-gorky-17-steam-key-100/";
        assert!(for_runner(card, "STEAM game Gorky 17 Key GLOBAL", "", "", true).is_ok());
        assert!(for_runner(card, "Free Steam Key", "", "", true).is_ok());
        for negated in [
            "Free skin for Steam players, no Steam key required",
            "Free skin for Steam players no Steam key required",
            "Mobile gift code, Steam key not required",
        ] {
            assert_eq!(
                for_runner(card, negated, "", "", true).unwrap_err().0,
                Status::NotSteam,
                "{negated}"
            );
        }
    }

    #[test]
    fn a_keyjoker_page_names_the_steam_app_the_account_must_not_own() {
        assert_eq!(
            keyjoker_appid(
                r#"<a href="https://store.steampowered.com/app/4546240/">View this game on Steam</a>"#
            ),
            Some(4546240)
        );
        assert_eq!(keyjoker_appid("<h1>No Steam link</h1>"), None);
    }

    #[test]
    fn a_keyhub_card_shows_the_gate_whether_its_game_is_on_steam() {
        let keyhub = r#"<h2>Active giveaways</h2>
            <div class="card"><a href="/giveaway/128"><img src="https://steamcdn-a.akamaihd.net/steam/apps/255690/header.jpg"></a></div>
            <div class="card"><a href="/giveaway/1"><img src="https://i.imgur.com/57UQszP.jpg"></a></div>
            <h2>Finished Giveaways</h2>"#;
        let passed: Vec<bool> = parse(list("keyhub"), keyhub)
            .iter()
            .map(|g| for_runner(&g.url, &g.title, &g.text, "", true).is_ok())
            .collect();
        assert_eq!(passed, [true, false]);
    }

    #[test]
    fn sweepwidget_giveaways_are_emitted_on_the_view_page_the_bridge_runs_on() {
        for link in [
            "https://sweepwidget.com/c/103277-vtmslewf",
            "https://sweepwidget.com/view/103277-vtmslewf",
            "https://sweepwidget.com/giveaways/103277-vtmslewf",
        ] {
            assert_eq!(
                page(link).as_deref(),
                Some("https://sweepwidget.com/view/103277-vtmslewf"),
                "{link}"
            );
        }
        let directory = r#"<div class="giveaway-grid">
            <h3 class="card-title text-lg"> <a href="https://sweepwidget.com/giveaways/102434-wfvkh3e9"> 10 Steam keys Giveaway </a></h3>"#;
        assert_eq!(
            parse(list("sweepwidget"), directory)[0].url,
            "https://sweepwidget.com/view/102434-wfvkh3e9"
        );
    }

    #[test]
    fn only_a_free_steam_key_goes_to_the_runner() {
        let keyhub = "https://key-hub.eu/giveaway/128";
        let steam_post =
            r#"《X》 <a href="https://store.steampowered.com/app/10/">Steam key</a> key-hub.eu"#;
        let refusal = |verdict: std::result::Result<(), (Status, &str)>| verdict.err().map(|r| r.0);
        assert_eq!(
            refusal(for_runner(keyhub, "KeyHub送X", steam_post, "", false)),
            None
        );
        // Nothing says the key is for Steam, or something says it is not.
        assert_eq!(
            refusal(for_runner(keyhub, "KeyHub送X", "X key", "", false)),
            Some(Status::NotSteam)
        );
        for not_steam in [
            "非steam 的 X",
            "X (not a Steam key)",
            "X keys on itch.io, Steam page soon",
            "DRM-free X, Steam later",
        ] {
            assert_eq!(
                refusal(for_runner(keyhub, "X", not_steam, "", false)),
                Some(Status::NotSteam),
                "{not_steam}"
            );
        }
        // GamerPower's "Other" giveaways are no game or DLC.
        assert_eq!(
            refusal(for_runner(keyhub, "X", "PC, Steam", "Other", true)),
            Some(Status::NotSteam)
        );
        // A Humble store page also sells: it goes only when announced as free.
        let humble = "https://www.humblebundle.com/store/x-game";
        assert_eq!(
            refusal(for_runner(
                humble,
                "【Humble】X 史低",
                steam_post,
                "",
                false
            )),
            Some(Status::NotFree)
        );
        assert_eq!(
            refusal(for_runner(
                humble,
                "【Humble】限时免费领取《X》",
                steam_post,
                "",
                false
            )),
            None
        );
        assert_eq!(
            refusal(for_runner(humble, "X", "PC, Steam", "Game", true)),
            None
        );
        for runner_page in [
            "https://www.grabfreegame.com/giveaway/my-memory-of-us-steam-free-287/",
            "https://www.bananatic.com/eu/giveaway/28/",
            "https://give.gamesforfarm.com/game?n=209",
            "https://www.keyjoker.com/giveaways/assassin-of-dombardos",
        ] {
            assert_eq!(
                refusal(for_runner(
                    runner_page,
                    "Steam game",
                    steam_post,
                    "Game",
                    true
                )),
                None,
                "{runner_page}"
            );
        }
        // No runner finishes these giveaways, however Steam they are.
        for unfinishable in ["https://freeru.cc/en/games/giveaways/games/bigrandomsteam"] {
            assert_eq!(
                refusal(for_runner(
                    unfinishable,
                    "Puzzles Raccoons",
                    steam_post,
                    "Game",
                    true
                )),
                Some(Status::Failed)
            );
        }
        assert!(is_key_giveaway("https://give.gamesforfarm.com/game?n=209"));
        assert!(!is_key_giveaway("https://freeanywhere.net/222"));
        assert!(!is_key_giveaway(
            "https://freeru.cc/en/games/giveaways/games/bigrandomsteam"
        ));
        assert!(unfinishable("https://freeanywhere.net/222").is_some());
    }

    #[test]
    fn an_indiedb_giveaway_is_listed_from_its_start_until_two_days_later_when_it_gives_steam_keys()
    {
        let item = |slug: &str, date: &str, description: &str| {
            format!(
                "<item><title>{slug}</title><link>https://www.indiedb.com/giveaways/{slug}</link><pubDate>{date} 00:00:00 +0000</pubDate>
                <description><![CDATA[<img src=\"https://media.indiedb.com/x.png\" alt=\"{slug}\" /><br />{description}]]></description></item>"
            )
        };
        let xml = format!(
            "<rss><channel>{}{}{}{}</channel></rss>",
            item("not-yet", "Tue, 01 Dec 2026", "Win a Steam key"),
            item(
                "running",
                "Sat, 28 Nov 2026",
                "Win a Steam key for the full game"
            ),
            item(
                "itch-keys",
                "Sat, 28 Nov 2026",
                "Claim your key for this visual novel"
            ),
            item("over", "Thu, 26 Nov 2026", "Win a Steam key")
        );
        let now = parse_iso_utc("2026-11-29T12:00:00").unwrap();
        let got = parse_indiedb(&xml, now);
        assert_eq!(ids(&got), ["indiedb:running", "indiedb:itch-keys"]);
        assert_eq!(got[0].title, "running");
        assert_eq!(got[0].url, "https://www.indiedb.com/giveaways/running");
        let gate = |g: &Giveaway| for_runner(&g.url, &g.title, &g.text, "", true).is_ok();
        assert_eq!(got.iter().map(gate).collect::<Vec<_>>(), [true, false]);
    }

    #[test]
    fn a_pass_hands_on_new_key_giveaways_including_owned_games_but_skips_owned_free_licenses() {
        let giveaway = |n: u32, appid: Option<u64>| Giveaway {
            id: format!("keyhub:{n}"),
            source: "KeyHub",
            title: String::new(),
            url: format!("https://key-hub.eu/giveaway/{n}"),
            appid,
            license_appid: None,
            text: String::new(),
        };
        let found = || {
            vec![
                giveaway(1, None),
                giveaway(2, None),
                giveaway(3, Some(440)),
                giveaway(4, None),
                giveaway(5, None),
                giveaway(6, None),
                giveaway(7, None),
            ]
        };
        let seen = BTreeSet::from(["keyhub:1".to_string()]);
        let owned = HashSet::from([440]);
        let got: Vec<Giveaway> = pick(found(), &seen, 3).collect();
        assert_eq!(ids(&got), ["keyhub:2", "keyhub:3", "keyhub:4"]);
        // `pqpsteam.limits.new_giveaways_per_site` sets the count; 0 lists none.
        let got: Vec<Giveaway> = pick(found(), &seen, 4).collect();
        assert_eq!(ids(&got), ["keyhub:2", "keyhub:3", "keyhub:4", "keyhub:5"]);
        assert_eq!(pick(found(), &seen, 0).count(), 0);
        let mut free_license = giveaway(8, Some(440));
        free_license.license_appid = Some(440);
        let listed = crate::listed(free_license, "Owned free game".into());
        assert!(crate::unowned(&listed.licenses, &owned).is_empty());
        let key_giveaway = giveaway(9, Some(440));
        let listed = crate::listed(key_giveaway, "Owned game key".into());
        assert!(listed.licenses.is_empty());
    }

    #[test]
    fn keyjoker_spends_its_limited_slots_on_unowned_games_before_owned_key_giveaways() {
        let giveaway = |n, appid| Giveaway {
            id: format!("keyjoker:{n}"),
            source: "KeyJoker",
            title: String::new(),
            url: format!("https://www.keyjoker.com/giveaways/{n}"),
            appid: Some(appid),
            license_appid: None,
            text: String::new(),
        };
        let found = vec![giveaway(1, 440), giveaway(2, 20), giveaway(3, 30)];
        let got = keyjoker_pick(found, &HashSet::from([440]), 2);
        assert_eq!(ids(&got), ["keyjoker:2", "keyjoker:3"]);
        let got = keyjoker_pick(
            vec![giveaway(1, 440), giveaway(2, 20)],
            &HashSet::from([440]),
            2,
        );
        assert_eq!(ids(&got), ["keyjoker:2", "keyjoker:1"]);
    }

    #[test]
    fn givee_install_promos_are_licenses_but_key_giveaways_and_raffles_are_not() {
        let html = r#"All active giveaways
            <a href="/event/38" class="event-card"><i class="event-platform-steam"></i>
              <i class="event-type-icon-giveaway"></i>Promo <span>instant reward</span></a>
            <a href="/event/1138" class="event-card"><i class="event-platform-steam"></i>
              <i class="event-type-icon-giveaway"></i>Promo <span>instant reward</span></a>
            <a href="/event/1515" class="event-card"><i class="event-platform-steam"></i>
              <i class="event-type-icon-raffle"></i>Raffle <span>chance to win</span></a>"#;
        let mut cards = parse(list("givee"), html);
        for card in &mut cards {
            resolve_givee_promo(card, |url| match url.rsplit('/').next() {
                Some("38") => {
                    Ok(r#"<a href="steam://install/1444570">Press this button</a>"#.into())
                }
                Some("1138") => Ok("<button>Get cdkey</button>".into()),
                _ => panic!("raffles must not be fetched to look for an install button"),
            })
            .unwrap();
        }
        let routes: Vec<_> = cards
            .into_iter()
            .map(|g| {
                let found = crate::listed(g, "Steam game".into());
                (found.id, found.licenses, found.claim_url)
            })
            .collect();
        assert_eq!(
            routes,
            [
                ("givee:38".into(), vec!["a/1444570".into()], None),
                (
                    "givee:1138".into(),
                    vec![],
                    Some("https://givee.club/en/event/1138".into())
                ),
                (
                    "givee:1515".into(),
                    vec![],
                    Some("https://givee.club/en/event/1515".into())
                ),
            ]
        );
    }

    #[test]
    fn givee_guide_promos_are_licenses_but_task_events_stay_runner_jobs() {
        let html = r#"All active giveaways
            <a href="/event/1" class="event-card"><i class="event-platform-steam"></i>
              <i class="event-type-icon-giveaway"></i>Promo <span>instant reward</span></a>
            <a href="/event/492" class="event-card"><i class="event-platform-steam"></i>
              <i class="event-type-icon-giveaway"></i>Promo <span>instant reward</span></a>
            <a href="/event/1014" class="event-card"><i class="event-platform-steam"></i>
              <i class="event-type-icon-giveaway"></i>Promo <span>instant reward</span></a>
            <a href="/event/1529" class="event-card"><i class="event-platform-steam"></i>
              <i class="event-type-icon-giveaway"></i>Promo <span>instant reward</span></a>
            <a href="/event/38" class="event-card"><i class="event-platform-steam"></i>
              <i class="event-type-icon-giveaway"></i>Promo <span>instant reward</span></a>"#;
        let mut cards = parse(list("givee"), html);
        for card in &mut cards {
            resolve_givee_promo(card, |url| {
                Ok(match url.rsplit('/').next() {
                    Some("1") => include_str!("../tests/fixtures/givee/install-game.html"),
                    Some("492") => include_str!("../tests/fixtures/givee/play-free.html"),
                    Some("1014") => include_str!("../tests/fixtures/givee/add-to-account.html"),
                    Some("1529") => include_str!("../tests/fixtures/givee/task.html"),
                    Some("38") => include_str!("../tests/fixtures/givee/steam-install.html"),
                    _ => panic!("unexpected Givee event {url}"),
                }
                .into())
            })
            .unwrap();
        }
        let routes: Vec<_> = cards
            .into_iter()
            .map(|g| {
                let found = crate::listed(g, "Steam game".into());
                (found.id, found.licenses, found.claim_url)
            })
            .collect();
        assert_eq!(
            routes,
            [
                ("givee:1".into(), vec!["a/351940".into()], None),
                ("givee:492".into(), vec!["a/2225070".into()], None),
                ("givee:1014".into(), vec!["a/1180660".into()], None),
                (
                    "givee:1529".into(),
                    vec![],
                    Some("https://givee.club/en/event/1529".into())
                ),
                ("givee:38".into(), vec!["a/1444570".into()], None),
            ]
        );
    }

    #[test]
    fn giveawaysu_task_table_stays_a_runner_job_even_with_install_prize_text() {
        let body = r#"<article class="giveaway-info-block">
            <div class="giveaway-description">Complete the tasks to get the key.</div>
            <table id="actions"><tbody><tr><td>Wishlist this game</td></tr></tbody></table>
            <div id="getKey"><a href="steam://install/726120">Prize</a></div>
        </article>"#;
        assert_eq!(giveawaysu_license("giveawaysu:2096", body), None);
    }

    #[test]
    fn giveawaysu_generic_description_without_license_instructions_is_not_a_license() {
        let body = r#"<article class="giveaway-info-block">
            <div class="giveaway-description">Another Steam game you can get for free.</div>
            <a href="http://store.steampowered.com/app/393390">View the game on Steam</a>
        </article>"#;
        assert_eq!(giveawaysu_license("giveawaysu:1", body), None);
    }

    #[test]
    fn giveawaysu_signed_out_page_is_deferred_not_classified() {
        let guest = r#"<a href="/login">Log in</a>
            <div class="giveaway-description">Attention! Get a free Steam copy.</div>
            <a href="https://store.steampowered.com/app/393390">Game page</a>"#;
        assert!(
            giveawaysu_promo_license(
                "giveawaysu:1568",
                "https://giveaway.su/giveaway/view/1568",
                |_| Ok(guest.into())
            )
            .is_err()
        );
    }

    #[test]
    fn giveawaysu_connected_forever_wording_is_a_license() {
        let body = r#"<a href="/logout">Logout</a>
            <div class="giveaway-description">
                <p>Game page on Steam:</p>
                <p><a href="https://store.steampowered.com/app/393390">Game page</a></p>
                <ul><li>Game will be connected to your account forever.</li></ul>
            </div>"#;
        assert_eq!(giveawaysu_license("giveawaysu:1977", body), Some(393390));
    }

    #[test]
    fn giveawaysu_license_instructions_are_positive_evidence() {
        let body = r#"<article class="giveaway-info-block">
            <div class="giveaway-description">Attention! Get a free Steam copy.</div>
            <div class="giveaway-description">
                <p>Game page on Steam:</p>
                <p><a href="https://store.steampowered.com/app/393390">Game page</a></p>
                <ul><li>Press <code>Play</code>.</li><li>Game will be added to your account.</li></ul>
            </div>
        </article>"#;
        assert_eq!(giveawaysu_license("giveawaysu:1568", body), Some(393390));
    }

    #[test]
    fn giveawaysu_signed_pages_use_positive_license_evidence_and_keep_tasks() {
        let html = r#"<h1>All active Steam key giveaways</h1>
            <a href="/giveaway/view/1568" class="giveaway-item">
              <div class="giveaway-title"><div class="vertical-align"><div class="vertical-align-middle">Cat Simulator</div></div></div>
              <img src="https://steamcdn-a.akamaihd.net/steam/apps/393390/header.jpg"></a>
            <a href="/giveaway/view/1552" class="giveaway-item">
              <div class="giveaway-title"><div class="vertical-align"><div class="vertical-align-middle">POSTAL</div></div></div>
              <img src="https://steamcdn-a.akamaihd.net/steam/apps/232770/header.jpg"></a>
            <a href="/giveaway/view/1763" class="giveaway-item">
              <div class="giveaway-title"><div class="vertical-align"><div class="vertical-align-middle">NiGHTS Into Dreams</div></div></div>
              <img src="https://steamcdn-a.akamaihd.net/steam/apps/219950/header.jpg"></a>
            <a href="/giveaway/view/1962" class="giveaway-item">
              <div class="giveaway-title"><div class="vertical-align"><div class="vertical-align-middle">Fantasy Royal VR</div></div></div>
              <img src="https://steamcdn-a.akamaihd.net/steam/apps/1444570/header.jpg"></a>
            <a href="/giveaway/view/1948" class="giveaway-item">
              <div class="giveaway-title"><div class="vertical-align"><div class="vertical-align-middle">PAYDAY 2 - 10th Anniversary Jester Mask (DLC)</div></div></div>
              <img src="/assets/images/placeholder-game-en.png"></a>
            <a href="/giveaway/view/2096" class="giveaway-item">
              <div class="giveaway-title"><div class="vertical-align"><div class="vertical-align-middle">Beyond The Wall</div></div></div>
              <img src="https://steamcdn-a.akamaihd.net/steam/apps/726120/header.jpg"></a><footer>"#;
        let mut cards = parse(list("giveawaysu"), html);
        for card in &mut cards {
            resolve_giveawaysu_promo(card, |url| {
                Ok(match url.rsplit('/').next() {
                    Some("1568") => include_str!("../tests/fixtures/giveawaysu/guide-store.html"),
                    Some("1552") => {
                        include_str!("../tests/fixtures/giveawaysu/guide-install-game.html")
                    }
                    Some("1763") => include_str!("../tests/fixtures/giveawaysu/external-sega.html"),
                    Some("1962") => include_str!("../tests/fixtures/giveawaysu/guide-removed.html"),
                    Some("1948") => include_str!("../tests/fixtures/giveawaysu/guide-gleam.html"),
                    Some("2096") => include_str!("../tests/fixtures/giveawaysu/task.html"),
                    _ => panic!("unexpected GiveAway.su event {url}"),
                }
                .into())
            })
            .unwrap();
        }
        let routes: Vec<_> = cards
            .into_iter()
            .map(|g| {
                let found = crate::listed(g, "Steam game".into());
                (found.id, found.licenses, found.claim_url)
            })
            .collect();
        assert_eq!(
            routes,
            [
                ("giveawaysu:1568".into(), vec!["a/393390".into()], None),
                ("giveawaysu:1552".into(), vec!["a/232770".into()], None),
                ("giveawaysu:1763".into(), vec!["a/219950".into()], None),
                ("giveawaysu:1962".into(), vec!["a/1444570".into()], None),
                ("giveawaysu:1948".into(), vec!["a/1788140".into()], None),
                (
                    "giveawaysu:2096".into(),
                    vec![],
                    Some("https://giveaway.su/giveaway/view/2096".into())
                ),
            ]
        );
    }

    #[test]
    fn prys_list_takes_only_steam_giveaways_and_skips_itch_and_mobile_rows() {
        assert_eq!(
            page("https://prys.revadike.com/giveaway/?id=131").as_deref(),
            Some("https://prys.revadike.com/giveaway/?id=131")
        );
        let row = |id: u32, title: &str, description: &str, creator: &str, steps: &str| {
            format!(
                r#"<tr><td><i class="fa fa-times text-danger"></i></td><td><a href="/giveaway/?id={id}">{title}</a><td>{description}</td><td>{creator}</td><td>{steps}</td></tr>"#
            )
        };
        let html = format!(
            "<h2>Ongoing Giveaways</h2><table><tbody>{}{}{}{}{}{}{}{}{}{}</tbody></table>",
            row(177, "AnyWay! - 1,000 crystals - 500 KEYS", "Redeem 1,000 crystals in AnyWay!", "Revadike", "4"),
            row(175, "Tap Adventure: Time Travel - Beginner's Pack", "In-game starter pack", "Revadike", "5"),
            row(174, "Mobile Arena Starter Pack", "In-game currency bundle", "Revadike", "4"),
            row(160, "[ITCH]Anti Mosquito", "Free itch.io key", "Revadike", "3"),
            row(159, "[ITCH]Space Runner", "Itch.io download key", "Revadike", "3"),
            row(131, "3x Bullet Life 2010 (Steam)", "Enter to get a free steam key for Bullet Life 2010 & DLC", "Revadike", "6"),
            row(128, "Random Itch.io Keys", "Claim a random itch.io key", "Revadike", "4"),
            row(125, "Pocket Heroes Gems Pack", "Mobile game gem code", "Revadike", "4"),
            row(122, "Itch Indie Bundle", "Key for itch.io", "Revadike", "3"),
            row(107, "Galaxy Raid Gold Pack", "Mobile starter pack", "SteamFan", "3"),
        );
        let got = parse(list("prys"), &html);
        assert_eq!(ids(&got), ["prys:131"]);
        assert_eq!(got[0].title, "3x Bullet Life 2010 (Steam)");
        assert_eq!(got[0].url, "https://prys.revadike.com/giveaway/?id=131");
        assert!(for_runner(&got[0].url, &got[0].title, &got[0].text, "", true).is_ok());
        assert_eq!(
            running_urls("prys", &html).unwrap(),
            BTreeSet::from(["https://prys.revadike.com/giveaway/?id=131".to_string()])
        );
        assert!(is_listed_site_page("https://prys.revadike.com/"));
        assert!(is_key_giveaway("https://prys.revadike.com/giveaway/?id=131"));
        assert_eq!(
            for_runner(
                "https://prys.revadike.com/giveaway/?id=160",
                "[ITCH]Anti Mosquito",
                "Ongoing Giveaways\nFree itch.io key",
                "",
                true,
            )
            .unwrap_err()
            .0,
            Status::NotSteam
        );
    }
}
