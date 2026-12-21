//! Finds free Steam games and keys announced outside Steam's own free-package feed and claims what
//! needs no person: Steam store promotions (ASF `addlicense`, including F2P base games for free
//! DLCs), DungeonLoot keys when configured, and keys posted as plain text (ASF `redeem`). A store
//! pass claims Epic's free PC and mobile games, GOG's giveaway, IndieGala freebies, Alienware
//! Arena assigned Steam keys and AliExpress's daily check-in coins, leaves the Unity Asset Store's
//! weekly coupon gift and eligible Alienware Arena Game Vault Steam games to a browser checkout
//! unless the account has them, and redeems the keys of completed Fanatical giveaway orders on
//! Steam. Offers that need a login or CAPTCHA
//! are classified (including KR region-lock detection) and batched into a Discord notification;
//! giveaway pages on the sites the taskbot browser runner claims on are left to it as needs_you.
//! avr.pqp.me reads the state file this writes.

mod cleanup;
mod epic;
mod fgc;
mod giveaways;
mod groups;
mod key_stash;
mod net;
mod notify;
mod owner_keys;
mod settings;
mod sites;
mod steamgifts;
mod stores;

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const UA: &str = "Mozilla/5.0 (X11; Linux aarch64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Safari/537.36";
// 10: Givee and GiveAway.su guide pages become licenses; paid unowned DLC giveaways become not_free.
const CURRENT_SCHEMA_VERSION: u32 = 11;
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
    /// A raffle the runner entered (givee.club); the runner checks it again after the draw.
    Entered,
    /// A raffle the draw did not pick the account for.
    Lost,
    /// Waiting on the browser runner, with no step for the owner: it stays off the to-do list.
    Tracking,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SigninCause {
    SessionExpired,
    Risk,
    Unknown,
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
    /// An offer waiting only on a site sign-in: the cookie jar (`/etc/pqpsteam/cookies/<name>.json`)
    /// to push again. The ASF dashboard counts the waiting offers per jar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signin_site: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signin_cause: Option<SigninCause>,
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
    #[serde(default)]
    stores_checked: u64,
    /// Last conclusive unclaimed Unity offer. Null/absent means never checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unity_selection: Option<UnitySelection>,
    /// When the runner sites' own giveaway lists were last read.
    #[serde(default)]
    lists_checked: u64,
    /// Each runner site's running section at its last successful read, by list key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    running_lists: BTreeMap<String, RunningList>,
    /// Hashes of browser-runner results already applied, so a re-read never overwrites newer state.
    #[serde(default)]
    taskbot_applied: BTreeSet<String>,
    /// SteamGifts orphan-thread comments already read, by public permalink id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    steamgifts_comments: BTreeMap<String, steamgifts::CommentSeen>,
    /// SHA-256 of every SteamGifts key sent to ASF, including failed and rate-limited attempts.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    steamgifts_attempted_keys: BTreeSet<String>,
    /// Offer links taskbot must visit once more after the schema-8 migration, as the runner reads
    /// them from the offer, with when the visit was asked for: only a runner row newer than that
    /// answers it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    runner_retries: BTreeMap<String, u64>,
    /// Offers a store switch holds (`hold_offer`), by offer id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    held: BTreeMap<String, Held>,
    /// Owner-list state temporarily hidden because the offer's site is switched off.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    paused_offers: BTreeMap<String, PausedOffer>,
    /// Steam group ids by lowercased `/groups/<name>`, looked up once (`groups::leave_finished`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    group_ids: BTreeMap<String, u64>,
    /// Proofs and curator sweeps consumed by an undo, by action kind and target.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    steam_undos: BTreeMap<String, u64>,
    /// Free-to-play bases Steam did not grant for a free DLC; their DLCs are asked for directly.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    refused_f2p_bases: BTreeSet<u64>,
    /// Owner-only keys, excluded from every serialization of this dashboard state.
    #[serde(skip)]
    stash: key_stash::Stash,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct RunningList {
    read_at: u64,
    pages: BTreeSet<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct PausedOffer {
    status: Status,
    signin_site: Option<String>,
    #[serde(default)]
    runner_at: Option<u64>,
}

/// A held offer's parts: whether its licenses still wait (its keys wait in the vault), and what
/// the parts already settled answered, so the offer closes only once both are done.
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
struct Held {
    licenses: bool,
    /// Licenses ASF already answered, so a run whose allowance ended mid-offer goes on from there.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    answered: BTreeSet<String>,
    granted: bool,
    owned: bool,
    failed: bool,
    details: Vec<String>,
}

impl Offer {
    fn new(
        id: String,
        source: &str,
        title: String,
        url: String,
        status: Status,
        detail: String,
    ) -> Self {
        Self {
            id,
            source: source.into(),
            title,
            url,
            claim_url: None,
            ends: None,
            licenses: Vec::new(),
            keys: Vec::new(),
            status,
            detail,
            first_seen: now(),
            notified_at: None,
            signin_site: None,
            signin_cause: None,
        }
    }
}

/// What one store pass hands back: offers to record, including `signin:<store>` items the owner
/// must act on, and errors for the tab.
#[derive(Default)]
struct StoreRun {
    offers: Vec<Offer>,
    errors: Vec<String>,
    unity_selection: Option<UnitySelection>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum UnitySelection {
    NoGift,
    Gift(String),
}

/// A store's pass, or nothing while its switch in the settings is off.
fn store_pass(on: bool, pass: impl FnOnce() -> StoreRun) -> StoreRun {
    if on { pass() } else { StoreRun::default() }
}

// The dedicated pass starts 2 to 5 minutes after the reset (RandomizedDelaySec in
// deploy/pqpsteam-aliexpress.timer) and may then wait up to 10 minutes for the state lock
// (deploy/pqpsteam-aliexpress-daily.sh), so regular hunts leave AliExpress to it for 15 minutes.
const ALIEXPRESS_DEDICATED_WINDOW_SECS: i64 = 15 * 60;

/// Whether `now` (Unix seconds) falls in the dedicated pass's window after the coin page's
/// midnight reset. A time the zone database cannot place counts as inside it.
fn aliexpress_dedicated_window(now: u64) -> bool {
    let since_midnight = || -> Result<i64, jiff::Error> {
        let at = jiff::Timestamp::from_second(now as i64)?.in_tz(stores::COIN_RESET_ZONE)?;
        Ok(at.duration_since(&at.start_of_day()?).as_secs())
    };
    !matches!(since_midnight(), Ok(secs) if secs >= ALIEXPRESS_DEDICATED_WINDOW_SECS)
}

/// Whether a regular hunt asks AliExpress, in its store pass or between passes. Its own list says
/// whether today is open, and settled state prevents a second claim after a successful run.
fn regular_aliexpress(enabled: bool, owner_waits: bool, now: u64) -> bool {
    enabled && !owner_waits && !aliexpress_dedicated_window(now)
}

/// A new request to AliExpress starts its check afresh, so a check it raises again dates from now
/// and waits for another jar push.
fn reask_aliexpress(state: &mut State) {
    state.offers.retain(|o| o.id != ALIEXPRESS_CHECK);
}

/// Offers a store pass leaves alone: they are already in the library.
fn settled(state: &State) -> HashSet<String> {
    state
        .offers
        .iter()
        .filter(|o| matches!(o.status, Status::Claimed | Status::Owned))
        .map(|o| o.id.clone())
        .collect()
}

const ALIEXPRESS_CHECK: &str = "signin:aliexpress";

/// AliExpress is asked again only once the owner has pushed its jar after the check it raised, so
/// a sign-in or risk check is never met with another request on the store-pass timer.
fn aliexpress_waits(state: &State, cookies: &Path) -> bool {
    state.offers.iter().any(|o| {
        o.id == ALIEXPRESS_CHECK
            && matches!(
                o.status,
                Status::NeedsYou | Status::Notified | Status::Tracking
            )
            && !stores::jar_pushed_after(cookies, "aliexpress", o.first_seen)
    })
}

/// A store whose sign-in was made again (on a handoff's screen or by cookie-push) after its waiting
/// sign-in item appeared; its pass runs now rather than at the next interval.
/// A switched-off store's item waits for its switch.
fn signed_in_again(state: &State, stores: &settings::Stores, cookies: &Path) -> bool {
    state.offers.iter().any(|o| {
        matches!(
            o.status,
            Status::NeedsYou | Status::Notified | Status::Tracking
        ) && o.id.strip_prefix("signin:").is_some_and(|store| {
            stores.signs_in(store) && stores::jar_pushed_after(cookies, store, o.first_seen)
        })
    })
}

/// The store pass about to run asks each switched-on store again, so their sign-in items go; a
/// switched-off store's item stays, and so does AliExpress's while this pass does not ask it.
fn clear_signins(state: &mut State, stores: &settings::Stores, ali_skipped: bool) {
    state.offers.retain(|o| match o.id.strip_prefix("signin:") {
        Some(store) => !stores.signs_in(store) || (ali_skipped && o.id == ALIEXPRESS_CHECK),
        None => true,
    });
}

/// A store's latest word on an offer replaces the earlier one; its first sighting stays, and so
/// does a notice the owner already got for a step that still waits on them.
fn record(state: &mut State, mut offer: Offer) {
    println!("{}: {:?} {}", offer.id, offer.status, offer.title);
    match state.offers.iter_mut().find(|o| o.id == offer.id) {
        Some(old) => {
            offer.first_seen = old.first_seen;
            if offer.status == Status::NeedsYou && old.notified_at.is_some() {
                offer.notified_at = old.notified_at;
                offer.status = Status::Notified;
            }
            *old = offer;
        }
        None => state.offers.push(offer),
    }
}

const UNITY_BILLING_REASON: &str = "Unity billing address not saved: ";
const UNITY_EXPIRED: &str = "Unity Publisher Sale gift ended";
const UNITY_EXPIRED_PREFIX: &str = "unity-expired:";

fn unity_offer_link(o: &Offer) -> &str {
    o.claim_url.as_deref().unwrap_or(&o.url)
}

/// Match only the weekly checkout jobs emitted by the Unity store pass.
fn unity_weekly_link(link: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(link) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str() == Some("assetstore.unity.com")
        && url
            .path()
            .strip_prefix("/packages/package/id/")
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        && url
            .query_pairs()
            .any(|(k, v)| k == "coupon" && !v.is_empty())
}

fn unity_billing_detail(detail: &str) -> Option<&str> {
    let detail = detail.strip_prefix("브라우저 러너: ").unwrap_or(detail);
    if detail
        .strip_prefix(UNITY_BILLING_REASON)
        .is_some_and(|fields| !fields.is_empty())
    {
        return Some(detail);
    }
    // A pre-upgrade runner may already have stopped retrying this exact billing gate.
    let (visits, reason) = detail
        .strip_prefix("gave up after ")?
        .split_once(" visits: ")?;
    if visits.parse::<u64>().is_ok() {
        return reason
            .strip_prefix(UNITY_BILLING_REASON)
            .filter(|fields| !fields.is_empty())
            .map(|_| reason);
    }
    None
}

fn unity_billing_row(r: &TaskbotResult) -> Option<&str> {
    (r.status == Status::NeedsYou && r.signin.is_none() && unity_weekly_link(&r.url))
        .then(|| unity_billing_detail(&r.detail))
        .flatten()
}

fn unity_is_current(selection: &UnitySelection, link: &str) -> bool {
    matches!(selection, UnitySelection::Gift(current) if runner_key(current) == runner_key(link))
}

fn unity_retire(o: &mut Offer) {
    o.status = Status::Lost;
    o.detail = UNITY_EXPIRED.into();
    o.signin_site = None;
    o.signin_cause = None;
}

fn record_store_run(state: &mut State, run: StoreRun, errors: &mut Vec<String>) {
    errors.extend(run.errors);
    let Some(selection) = run.unity_selection else {
        for offer in run.offers {
            record(state, offer);
        }
        return;
    };
    // An address belongs to the same account across coupons. Carry the visible stop and its
    // notification only straight to a new unowned gift, never through a no-gift observation.
    let carry = state.offers.iter().find_map(|o| {
        (o.id.starts_with("unity:") && matches!(o.status, Status::NeedsYou | Status::Notified))
            .then(|| unity_billing_detail(&o.detail))
            .flatten()
            .map(|detail| (detail.to_owned(), o.notified_at))
    });
    let mut retired = Vec::new();
    for old in &mut state.offers {
        if old.id.starts_with("unity:")
            && unity_weekly_link(unity_offer_link(old))
            && !unity_is_current(&selection, unity_offer_link(old))
            && !matches!(old.status, Status::Claimed | Status::Owned)
        {
            unity_retire(old);
            // A package can return with a different coupon. Keep the old URL paired even if
            // recording the new coupon replaces the offer with the same package ID.
            if run.offers.iter().any(|new| new.id == old.id) {
                retired.push(unity_expired_marker(unity_offer_link(old)));
            }
        }
    }
    state.offers.retain(|o| {
        !o.id.starts_with(UNITY_EXPIRED_PREFIX)
            || !unity_is_current(&selection, unity_offer_link(o))
    });
    for old in retired {
        record(state, old);
    }
    for mut offer in run.offers {
        if offer.id.starts_with("unity:") && offer.status == Status::NeedsYou {
            let same_job = state.offers.iter().find(|old| {
                old.id == offer.id
                    && runner_key(unity_offer_link(old)) == runner_key(unity_offer_link(&offer))
                    && old.detail != UNITY_EXPIRED
            });
            if let Some(old) = same_job {
                offer.notified_at = old.notified_at;
                if matches!(old.status, Status::NeedsYou | Status::Notified)
                    && unity_billing_detail(&old.detail).is_some()
                {
                    offer.status = old.status;
                    offer.detail.clone_from(&old.detail);
                }
            } else if let Some((detail, notified_at)) = &carry {
                offer.detail.clone_from(detail);
                offer.notified_at = *notified_at;
                if notified_at.is_some() {
                    offer.status = Status::Notified;
                }
            }
        }
        record(state, offer);
    }
    state.unity_selection = Some(selection);
}

fn unity_expired_marker(link: &str) -> Offer {
    let mut marker = Offer::new(
        format!("{UNITY_EXPIRED_PREFIX}{}", key_id(link)),
        "Unity",
        "Unity Publisher Sale".into(),
        link.into(),
        Status::Lost,
        UNITY_EXPIRED.into(),
    );
    marker.first_seen = 0;
    marker
}

/// avr shows an unmatched runner-only billing row. Keep a non-queued companion offer for
/// past links, including rows from before the upgrade, so the owner cannot reopen an old gift.
fn mask_retired_unity_rows(state: &mut State, runner: &HashMap<String, TaskbotResult>) {
    let Some(selection) = &state.unity_selection else {
        return;
    };
    let missing: Vec<_> = runner
        .values()
        .filter(|r| {
            unity_billing_row(r).is_some()
                && !unity_is_current(selection, &r.url)
                && !state.offers.iter().any(|o| {
                    runner_key(unity_offer_link(o)) == runner_key(&r.url)
                        || runner_key(&o.url) == runner_key(&r.url)
                })
        })
        .map(|r| unity_expired_marker(&r.url))
        .collect();
    state.offers.extend(missing);
    // A hidden companion is needed only as long as its raw stop can appear in avr.
    state.offers.retain(|o| {
        !o.id.starts_with(UNITY_EXPIRED_PREFIX)
            || runner
                .get(&runner_key(unity_offer_link(o)))
                .and_then(unity_billing_row)
                .is_some()
    });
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
    /// The announcement's own words about its giveaway (post body, list card, GamerPower's
    /// platforms and notes), which `giveaways::for_runner` reads.
    text: String,
    /// A giveaway list announced it, which vouches that it is free.
    from_giveaway_list: bool,
    pre_status: Option<(Status, String)>,
    dungeonloot_claim: bool,
    origin: Origin,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

static STORE_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:store\.steampowered\.com|steamdb\.info)/(app|sub)/(\d{1,10})").unwrap()
});
static COMMUNITY_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:steamcommunity\.com/app/|steam://(?:install|launch|run)/)(\d{1,10})")
        .unwrap()
});
static FREE_LIC_CALL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)AddFreeLicense\s*\(\s*(\d{1,10})").unwrap());
static ADDLIC_CMD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)!?addlicense\s+\S+\s+((?:(?:app|sub|a|s)/\d{1,10}[\s,]*)+)").unwrap()
});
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
        let prefix = if c[1].eq_ignore_ascii_case("app") {
            "a"
        } else {
            "s"
        };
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
            let prefix = if tok[1].to_ascii_lowercase().starts_with('a') {
                "a"
            } else {
                "s"
            };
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

pub(crate) fn key_id(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

// ------------------------------------------------------------------ route cache & dedup

fn prune_route_cache(routes: &mut HashMap<String, CachedRoute>, now_unix: u64) {
    routes.retain(|_, v| {
        !v.url.is_empty() && now_unix.saturating_sub(v.checked_at) < ROUTE_CACHE_TTL_SECS
    });
}

fn cached_route<'a>(
    routes: &'a HashMap<String, CachedRoute>,
    open_url: &str,
    now_unix: u64,
) -> Option<&'a str> {
    routes
        .get(open_url)
        .filter(|e| {
            !e.url.is_empty() && now_unix.saturating_sub(e.checked_at) < ROUTE_CACHE_TTL_SECS
        })
        .map(|e| e.url.as_str())
}

/// The landing page of a GamerPower open link: a fresh cached one, or `fetch`'s answer, cached
/// when it resolves. A failed fetch caches nothing, so the link is tried again next run.
fn resolve_gamerpower_route(
    routes: &mut HashMap<String, CachedRoute>,
    open_url: &str,
    now_unix: u64,
    fetch: impl FnOnce(&str) -> Result<String>,
) -> Result<String> {
    if let Some(url) = cached_route(routes, open_url, now_unix) {
        return Ok(url.to_string());
    }
    let resolved = fetch(open_url)?;
    routes.insert(
        open_url.to_string(),
        CachedRoute {
            url: resolved.clone(),
            checked_at: now_unix,
        },
    );
    Ok(resolved)
}

static TITLE_BRACKET_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:\s*(?:\[[^\]]+\]|【[^】]+】))+\s*").unwrap());
static TITLE_FREE_ON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s+(?:is\s+)?free\s+on\s+.*$").unwrap());
static TITLE_PAREN_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*(?:\(|\[)(?:steam|pc|dlc|beta|giveaway|free|무료|스팀)(?:\)|\])").unwrap()
});
static TITLE_GIVEAWAY_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s+(?:steam\s+key\s+giveaway|key\s+giveaway|steam\s+giveaway|giveaway)\s*$")
        .unwrap()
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

/// What names one giveaway across sources: its single Steam license, the page it is claimed on,
/// and its title.
struct DedupKeys {
    steam: Option<String>,
    target: Option<String>,
    title: Option<String>,
    licensed: bool,
}

fn canonical_offer_target(link: &str) -> Option<String> {
    epic_product_slug(link)
        .map(|slug| format!("epic:{slug}"))
        .or_else(|| sites::canonical_external_target(link))
}

impl DedupKeys {
    fn of(title: &str, url: &str, claim_url: Option<&str>, licenses: &[String]) -> Self {
        Self {
            steam: (licenses.len() == 1).then(|| licenses[0].clone()),
            target: claim_url
                .map(|c| canonical_offer_target(c).unwrap_or_else(|| runner_key(c)))
                .or_else(|| canonical_offer_target(url)),
            title: normalize_offer_title(title),
            licensed: !licenses.is_empty(),
        }
    }

    fn of_offer(o: &Offer) -> Self {
        Self::of(&o.title, &o.url, o.claim_url.as_deref(), &o.licenses)
    }

    /// Two offers claimed on different pages are different giveaways, even under one title.
    /// A title alone never joins a Steam license to a giveaway that hands out a key, whether or not
    /// its key is known yet: owning the license does not make the key giveaway the same offer.
    fn shared_with(&self, other: &Self) -> bool {
        let same = |a: &Option<String>, b: &Option<String>| a.is_some() && a == b;
        same(&self.steam, &other.steam)
            || same(&self.target, &other.target)
            || (same(&self.title, &other.title)
                && self.licensed == other.licensed
                && (self.target.is_none() || other.target.is_none()))
    }
}

/// A DungeonLoot offer waiting for accounts.json. The retry finds it by its own id, so dedup never
/// merges it into another offer.
fn awaits_dungeonloot_account(o: &Offer) -> bool {
    o.id.starts_with("dungeonloot:")
        && o.status == Status::NeedsYou
        && o.detail.contains("accounts.json")
}

fn status_priority(s: Status) -> u8 {
    match s {
        Status::Claimed => 80,
        Status::Owned => 70,
        Status::RegionLocked => 60,
        Status::NotSteam => 55,
        Status::NotFree => 50,
        Status::Lost => 45,
        Status::Entered => 40,
        Status::Notified => 30,
        Status::Tracking => 25,
        Status::NeedsYou => 20,
        Status::Failed => 10,
    }
}

fn merge_offer_pair(existing: &mut Offer, mut incoming: Offer) {
    let inc_prio = status_priority(incoming.status);
    let cur_prio = status_priority(existing.status);
    // An offer's key decides its outcome: a keyless listing that only waits never replaces it, and
    // a keyed offer replaces a keyless one that only waits, whichever source came first. Any other
    // pair goes by rank, so a keyless claim still beats a refused key.
    let waiting = |s: Status| matches!(s, Status::NeedsYou | Status::Notified | Status::Tracking);
    let take_incoming = match (!existing.keys.is_empty(), !incoming.keys.is_empty()) {
        (true, false) if waiting(incoming.status) => false,
        (false, true) if waiting(existing.status) => true,
        _ => inc_prio > cur_prio,
    };
    if take_incoming {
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

fn dedup_compatible(existing: &Offer, incoming: &Offer) -> bool {
    DedupKeys::of_offer(existing).shared_with(&DedupKeys::of_offer(incoming))
}

fn upsert_offer(offers: &mut Vec<Offer>, incoming: Offer) {
    if !awaits_dungeonloot_account(&incoming)
        && let Some(idx) = offers
            .iter()
            .position(|cur| !awaits_dungeonloot_account(cur) && dedup_compatible(cur, &incoming))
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
    #[serde(default)]
    platforms: String,
    open_giveaway_url: String,
}

/// GOG has its own pass; the owner does not collect itch.io or DRM-free copies.
const GAMERPOWER_NOT_STEAM: [&str; 3] = ["GOG", "Itch.io", "DRM-Free"];

/// The weekly pass and GamerPower must hand the runner the same desktop product link.
fn epic_product_slug(link: &str) -> Option<String> {
    let url = reqwest::Url::parse(link).ok()?;
    if url.scheme() != "https"
        || url.host_str() != Some("store.epicgames.com")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let parts: Vec<_> = url
        .path()
        .trim_end_matches('/')
        .strip_prefix('/')?
        .split('/')
        .collect();
    let slug = match parts.as_slice() {
        ["p", slug] => *slug,
        [locale, "p", slug] => {
            let (lang, region) = locale.split_once('-')?;
            if lang.len() != 2
                || region.len() != 2
                || !lang
                    .bytes()
                    .chain(region.bytes())
                    .all(|c| c.is_ascii_alphabetic())
            {
                return None;
            }
            *slug
        }
        _ => return None,
    };
    (!slug.is_empty() && slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then(|| slug.to_ascii_lowercase())
}
/// Redirects an open link may take before it names its page; reqwest's own default.
const MAX_REDIRECTS: usize = 10;

fn fetch_gamerpower_list(http: &reqwest::blocking::Client) -> Result<Vec<GamerPower>> {
    let list: Vec<GamerPower> = http
        .get("https://www.gamerpower.com/api/giveaways")
        .send()?
        .error_for_status()?
        .json()?;
    Ok(list)
}

fn is_steam_store(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| u.host_str() == Some("store.steampowered.com"))
}

/// Where a GamerPower open link leads. Its redirects are followed one at a time to the page that
/// answers, except that a Steam store page or a runner giveaway page ends the chain unrequested. A
/// failed request, a server error or rate limit on the way, or an open link that does not redirect
/// is an error, so the giveaway is tried again next run.
fn gamerpower_landing(http: &reqwest::blocking::Client, open: &str, epic: bool) -> Result<String> {
    let mut url = reqwest::Url::parse(open)?;
    let origin = url.origin();
    for hop in 0..=MAX_REDIRECTS {
        let reply = http.get(url.clone()).send()?;
        let status = reply.status();
        if !status.is_redirection() {
            if hop == 0
                || status.is_server_error()
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                bail!("{url}: {status}");
            }
            return Ok(url.into());
        }
        let to = reply
            .headers()
            .get(reqwest::header::LOCATION)
            .with_context(|| format!("{url}: {status} without Location"))?
            .to_str()?;
        url = url.join(to)?;
        // Do not fetch a third-party destination when classifying an Epic feed entry.
        if (epic && url.origin() != origin)
            || is_steam_store(url.as_str())
            || giveaways::is_runner_page(url.as_str())
        {
            return Ok(url.into());
        }
    }
    bail!("{open}: more than {MAX_REDIRECTS} redirects")
}

struct GamerPowerPass {
    now_unix: u64,
    max_threads: usize,
    epic_enabled: bool,
}

/// GamerPower's new giveaways and the errors met opening them. Every Steam giveaway is opened;
/// the others, listed only when they lead to a runner page, share a budget of `max_threads` opens
/// a run. A landing page is cached in `routes` for `ROUTE_CACHE_TTL_SECS`, and a cached one opens
/// nothing. Epic product pages are listed only while the Epic store is switched on. `http` must
/// not follow redirects.
fn gamerpower(
    http: &reqwest::blocking::Client,
    list: &[GamerPower],
    known: &HashSet<String>,
    seen: &BTreeSet<String>,
    routes: &mut HashMap<String, CachedRoute>,
    pass: GamerPowerPass,
) -> (Vec<Found>, Vec<String>) {
    let GamerPowerPass {
        now_unix,
        max_threads,
        epic_enabled,
    } = pass;
    let (mut out, mut errors) = (Vec::new(), Vec::new());
    let mut off_steam_opened = 0;
    for g in list {
        let id = format!("gamerpower:{}", g.id);
        if known.contains(&id) || seen.contains(&id) || !g.status.eq_ignore_ascii_case("active") {
            continue;
        }
        let platforms: Vec<&str> = g.platforms.split(',').map(str::trim).collect();
        let on_steam = platforms.contains(&"Steam");
        let epic = !on_steam && platforms.contains(&"Epic Games Store");
        if epic
            && (!epic_enabled
                || !g.offer_type.eq_ignore_ascii_case("game")
                || !platforms.contains(&"PC")
                || sites::parse_iso_utc(&g.end_date).is_some_and(|end| end <= now_unix))
        {
            continue;
        }
        if !on_steam {
            if !platforms.contains(&"PC")
                || platforms.iter().any(|p| GAMERPOWER_NOT_STEAM.contains(p))
            {
                continue;
            }
            if cached_route(routes, &g.open_giveaway_url, now_unix).is_none() {
                if off_steam_opened == max_threads {
                    continue;
                }
                off_steam_opened += 1;
            }
        }
        let url = match resolve_gamerpower_route(routes, &g.open_giveaway_url, now_unix, |open| {
            gamerpower_landing(http, open, epic)
        }) {
            Ok(url) => url,
            Err(e) => {
                errors.push(format!("GamerPower {}: {e:#}", g.id));
                continue;
            }
        };
        if epic {
            let Some(slug) = epic_product_slug(&url) else {
                continue;
            };
            let epic_id = format!("epic:{slug}");
            if known.contains(&epic_id) || out.iter().any(|f: &Found| f.id == epic_id) {
                continue;
            }
            let page = format!("https://store.epicgames.com/en-US/p/{slug}");
            out.push(Found {
                id: epic_id,
                source: "GamerPower",
                title: g.title.clone(),
                url: page.clone(),
                claim_url: Some(page),
                ends: (!g.end_date.is_empty() && g.end_date != "N/A").then_some(g.end_date.clone()),
                licenses: Vec::new(),
                keys: Vec::new(),
                offer_type: g.offer_type.clone(),
                description: g.description.clone(),
                instructions: g.instructions.clone(),
                text: String::new(),
                from_giveaway_list: true,
                pre_status: Some((
                    Status::Tracking,
                    "Epic 무료 경품 · 브라우저 러너 대기".into(),
                )),
                dungeonloot_claim: false,
                origin: Origin::Post(id),
            });
            continue;
        }
        // Only a Steam store page can be claimed directly here.
        let licenses = if is_steam_store(&url) {
            licenses_in(&url)
        } else {
            Vec::new()
        };
        let (claim_url, origin) = if on_steam {
            (sites::extract_external_claim_url(&url), Origin::Listing)
        } else {
            // Off Steam only a runner page is listed; the rest is remembered as read.
            (giveaways::page_of(&url), Origin::Post(id.clone()))
        };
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
            text: format!("{}\n{}\n{}", g.platforms, g.description, g.instructions),
            from_giveaway_list: true,
            pre_status: None,
            dungeonloot_claim: false,
            origin,
        });
    }
    (out, errors)
}

static KEYLOL_THREAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"href="(t\d+)-1-1"[^>]*class="s xst"[^>]*>([^<]+)<"#).unwrap());
static KEYLOL_FIRST_POST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<td class="t_f" id="postmessage_\d+">(.*?)</td>"#).unwrap());
static KEYLOL_FREE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)免费|限免|喜加一|\+1|free").unwrap());
static KEYLOL_NOT_STEAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)非\s*steam|\bgog\b|epic|ubisoft|ea app|prime gaming").unwrap()
});
// A thread named after a store such as 【Fanatical】 or 【Indiegala】 hands out a key on that store's site.
static KEYLOL_OTHER_SITE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^【[^】]*(?:fanatical|indiegala|humble|alienware|awa|gamesplanet|gmg|green man|gleam|freeanywhere)|freeanywhere|完成任务").unwrap()
});
// A thread named after a site the browser runner claims on links a giveaway there, often with no
// free word in its title.
static KEYLOL_RUNNER_SITE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)indie\s*db|key-?hub|giveaway\.su|givee|opium\s*pulses|opquests|freeru|sweepwidget|giveaway\s*hopper|gamesforfarm").unwrap()
});

fn keylol_wanted(title: &str) -> bool {
    (KEYLOL_FREE.is_match(title) || KEYLOL_RUNNER_SITE.is_match(title))
        && !KEYLOL_NOT_STEAM.is_match(title)
}

fn is_keylol_permission_denied(html: &str) -> bool {
    html.contains("阅读权限高于") || html.contains("抱歉，本帖要求阅读权限")
}

/// What a Keylol thread's first post offers.
struct KeylolPost {
    licenses: Vec<String>,
    keys: Vec<String>,
    claim_url: Option<String>,
    /// The post itself, which `giveaways::for_runner` reads.
    text: String,
    pre_status: Option<(Status, String)>,
}

fn parse_keylol_thread_body(title: &str, body: &str) -> KeylolPost {
    if is_keylol_permission_denied(body) {
        return KeylolPost {
            licenses: Vec::new(),
            keys: Vec::new(),
            claim_url: None,
            text: String::new(),
            pre_status: Some((Status::NotFree, "Keylol 열람 권한(20+) 필요 글".into())),
        };
    }
    let post = KEYLOL_FIRST_POST
        .captures(body)
        .map(|p| p[1].to_string())
        .unwrap_or_default();
    let claim_url = sites::extract_external_claim_url(&post);
    // Steam links in a post about a runner giveaway name its prize; the giveaway page is the claim.
    let on_steam = !KEYLOL_OTHER_SITE.is_match(title)
        && !claim_url.as_deref().is_some_and(giveaways::is_runner_page);
    KeylolPost {
        licenses: if on_steam {
            licenses_in(&post)
        } else {
            Vec::new()
        },
        keys: keys_in(&post),
        claim_url,
        text: post,
        pre_status: None,
    }
}

static HREF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)href="(https?://[^"]+)""#).unwrap());
/// Hosts of the game card Keylol puts in a post about a Steam game (store, SteamDB, AStats, Barter,
/// SCE) and of Keylol's own pages; they name the prize, not where it is given away.
const KEYLOL_CARD_HOSTS: [&str; 6] = [
    "keylol.com",
    "store.steampowered.com",
    "steamdb.info",
    "astats.astats.nl",
    "barter.vg",
    "www.steamcardexchange.net",
];

/// An announcement with nothing of its own to claim, all of whose links lead where others do the
/// work: AWA Steam community events, which AWA-Helper joins, and the list pages of runner sites
/// whose lists bring in their giveaways. A post with any other link stays for the owner.
fn left_to_others(
    licenses: &[String],
    keys: &[String],
    claim_url: Option<&str>,
    text: &str,
) -> bool {
    let links: Vec<&str> = HREF
        .captures_iter(text)
        .map(|c| c.get(1).unwrap().as_str())
        .filter(|l| {
            !reqwest::Url::parse(l)
                .is_ok_and(|u| u.host_str().is_some_and(|h| KEYLOL_CARD_HOSTS.contains(&h)))
        })
        .collect();
    licenses.is_empty()
        && keys.is_empty()
        && claim_url.is_none()
        && !links.is_empty()
        && links
            .iter()
            .all(|l| sites::is_awa_community_event(l) || giveaways::is_listed_site_page(l))
}

fn keylol(
    http: &reqwest::blocking::Client,
    seen: &BTreeSet<String>,
    max_threads: usize,
) -> Result<Vec<Found>> {
    let page = http
        .get("https://keylol.com/f319-1")
        .send()?
        .error_for_status()?
        .text()?;
    let mut out = Vec::new();
    for c in KEYLOL_THREAD.captures_iter(&page) {
        let (tid, title) = (c[1].to_string(), c[2].trim().to_string());
        if seen.contains(&tid) || !keylol_wanted(&title) {
            continue;
        }
        if out.len() >= max_threads {
            break;
        }
        let url = format!("https://keylol.com/{tid}-1-1");
        let body = http.get(&url).send()?.error_for_status()?.text()?;
        let post = parse_keylol_thread_body(&title, &body);
        out.push(Found {
            id: format!("keylol:{tid}"),
            source: "Keylol",
            title,
            url,
            claim_url: post.claim_url,
            ends: None,
            licenses: post.licenses,
            keys: post.keys,
            offer_type: String::new(),
            description: String::new(),
            instructions: String::new(),
            text: post.text,
            from_giveaway_list: false,
            pre_status: post.pre_status,
            dungeonloot_claim: false,
            origin: Origin::Thread(tid),
        });
    }
    Ok(out)
}

/// A community board where people post free-game news, read as a browser reads it: Quasarzone
/// refuses other TLS clients. A post is claimed from its text: Steam store links and posted keys
/// between the two body markers.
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
            row: re(
                r#"href="/mgallery/board/view/\?id=steam&no=(\d+)[^"]*"[^>]*>\s*(?:<em[^>]*></em>)?([^<]{1,120})</a>"#,
            ),
            wanted: vec![re(r"나눔|키|무료|선착순|뿌|공짜|배포|증정|free")],
            body: (r#"<div class="write_div""#, "btn_recommend_box"),
        },
        Board {
            key: "ruliweb",
            source: "루리웹 핫딜",
            tag: "ruli",
            // The game software category of the hot-deal board.
            list: "https://bbs.ruliweb.com/market/board/1020?cate=2",
            post: "https://bbs.ruliweb.com/market/board/1020/read/{}",
            row: re(
                r#"(?s)class="subject_link[^"]*" href="https://bbs\.ruliweb\.com/market/board/1020/read/(\d+)[^"]*"[^>]*>(.*?)</a>"#,
            ),
            wanted: vec![re(FREE_WORD)],
            body: (r#"<div class="board_main_view"#, "notice_read_bottom"),
        },
        Board {
            key: "quasarzone",
            source: "퀘이사존 핫딜",
            tag: "qz",
            list: "https://quasarzone.com/bbs/qb_saleinfo",
            post: "https://quasarzone.com/bbs/qb_saleinfo/views/{}",
            row: re(
                r#"(?s)href="/bbs/qb_saleinfo/views/(\d+)"\s+class="subject-link[^"]*"\s*>(.*?)</a>"#,
            ),
            wanted: vec![re(STEAM_WORD), re(FREE_WORD)],
            // From the title, past the deal link, to the end of the post.
            body: ("<h1", "v2-view-author"),
        },
        Board {
            key: "arca",
            source: "아카라이브 핫딜",
            tag: "arca",
            list: "https://arca.live/b/hotdeal?category=sw",
            post: "https://arca.live/b/hotdeal/{}",
            // The title and the price after it; the delivery fee, often 무료, is left out.
            row: re(
                r#"(?s)class="title hybrid-title" href="/b/hotdeal/(\d+)[^"]*">(.*?)<span class="deal-delivery"#,
            ),
            wanted: vec![re(FREE_WORD)],
            body: (r#"<div class="article-body""#, r#"<div class="vote-area""#),
        },
        Board {
            key: "clien",
            source: "클리앙 알뜰구매",
            tag: "clien",
            list: "https://www.clien.net/service/board/jirum",
            post: "https://www.clien.net/service/board/jirum/{}",
            row: re(
                r#"(?s)<a[^>]*href="/service/board/jirum/(\d+)[^"]*"[^>]*data-role="list-title-text"[^>]*>(.*?)</a>"#,
            ),
            wanted: vec![re(STEAM_WORD), re(FREE_WORD)],
            body: (r#"class="post_content"#, r#"id="comment-head""#),
        },
    ]
});

static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").unwrap());

pub(crate) fn plain(html: &str) -> String {
    let text = TAG
        .replace_all(html, " ")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn between<'a>(page: &'a str, start: &str, end: &str) -> &'a str {
    let Some(from) = page.find(start) else {
        return "";
    };
    let rest = &page[from..];
    &rest[..rest.find(end).unwrap_or(rest.len())]
}

impl Board {
    /// Post numbers and titles on a list page worth opening, each once.
    fn rows(&self, page: &str) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for c in self.row.captures_iter(page) {
            let title = plain(&c[2]);
            if self.wanted.iter().all(|w| w.is_match(&title))
                && !out.iter().any(|(no, _)| no == &c[1])
            {
                out.push((c[1].to_string(), title));
            }
        }
        out
    }

    fn scan(
        &self,
        browser: &net::Browser,
        seen: &BTreeSet<String>,
        max_threads: usize,
    ) -> Result<Vec<Found>> {
        self.scan_with(|url| browser.get(url, Some(self.list)), seen, max_threads)
    }

    fn scan_with(
        &self,
        mut get: impl FnMut(&str) -> Result<String>,
        seen: &BTreeSet<String>,
        max_threads: usize,
    ) -> Result<Vec<Found>> {
        let page = get(self.list)?;
        let mut out = Vec::new();
        for (no, title) in self.rows(&page) {
            let thread = format!("{}{no}", self.tag);
            if seen.contains(&thread) {
                continue;
            }
            if out.len() >= max_threads {
                break;
            }
            let url = self.post.replace("{}", &no);
            let body = get(&url)?;
            out.push(self.found(&no, title, between(&body, self.body.0, self.body.1)));
        }
        Ok(out)
    }

    fn found(&self, no: &str, title: String, post: &str) -> Found {
        let thread = format!("{}{no}", self.tag);
        Found {
            id: format!("{}:{thread}", self.key),
            source: self.source,
            title,
            url: self.post.replace("{}", no),
            claim_url: sites::extract_external_claim_url(post),
            ends: None,
            licenses: licenses_in(post),
            keys: keys_in(post),
            offer_type: String::new(),
            description: String::new(),
            instructions: String::new(),
            text: post.to_string(),
            from_giveaway_list: false,
            pre_status: None,
            dungeonloot_claim: false,
            origin: Origin::Post(thread),
        }
    }
}

#[derive(Deserialize)]
struct QuasarzoneSnapshot {
    schema_version: u32,
    source: String,
    list_url: String,
    written_at: u64,
    complete: bool,
    posts: Vec<QuasarzoneSnapshotPost>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct QuasarzoneSnapshotPost {
    number: String,
    title: String,
    url: String,
    body: String,
}

// Two 30-minute producer periods plus the timer's 30-second randomized delay.
const QUASARZONE_MAX_AGE_SECS: u64 = 2 * 30 * 60 + 30;

fn quasarzone_board() -> &'static Board {
    BOARDS
        .iter()
        .find(|board| board.key == "quasarzone")
        .unwrap()
}

/// Why the producer's last run wrote no snapshot, from the attempt file taskbot writes beside it
/// (`quasarzone_attempt_path`); empty when that run succeeded or the file cannot be read.
fn quasarzone_last_attempt(path: &Path) -> String {
    #[derive(Deserialize)]
    struct Attempt {
        error: Option<String>,
    }
    std::fs::read(path.with_extension("attempt.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Attempt>(&raw).ok())
        .and_then(|a| a.error)
        .filter(|e| e.len() <= 64 && e.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .map(|e| format!(" (last attempt: {e})"))
        .unwrap_or_default()
}

fn scan_quasarzone_snapshot(
    path: &Path,
    seen: &BTreeSet<String>,
    max_threads: usize,
) -> Result<Vec<Found>> {
    let raw = std::fs::read(path).with_context(|| {
        format!(
            "{}: cannot read taskbot snapshot{}",
            quasarzone_board().source,
            quasarzone_last_attempt(path)
        )
    })?;
    // Read after the file, so a snapshot replaced just before is never later than this.
    let read_at = now();
    let snapshot: QuasarzoneSnapshot = serde_json::from_slice(&raw)
        .with_context(|| format!("{}: invalid taskbot snapshot", quasarzone_board().source))?;
    let board = quasarzone_board();
    if snapshot.schema_version != 1
        || snapshot.source != board.key
        || snapshot.list_url != board.list
    {
        bail!("{}: unsupported taskbot snapshot", board.source);
    }
    if !snapshot.complete {
        bail!(
            "{}: taskbot snapshot incomplete ({})",
            board.source,
            snapshot.error.as_deref().unwrap_or("unknown")
        );
    }
    if snapshot.error.is_some() {
        bail!("{}: taskbot snapshot reported an error", board.source);
    }
    if snapshot.written_at > read_at {
        bail!("{}: taskbot snapshot is future-dated", board.source);
    }
    if read_at.saturating_sub(snapshot.written_at) > QUASARZONE_MAX_AGE_SECS {
        bail!(
            "{}: taskbot snapshot is stale{}",
            board.source,
            quasarzone_last_attempt(path)
        );
    }
    let mut out = Vec::new();
    let mut numbers = BTreeSet::new();
    for post in snapshot.posts {
        if !post.number.bytes().all(|b| b.is_ascii_digit())
            || post.number.is_empty()
            || post.url != board.post.replace("{}", &post.number)
            || !post.body.contains("<h1")
            || post.body.contains("v2-view-author")
            || !numbers.insert(post.number.clone())
            || !board
                .wanted
                .iter()
                .all(|wanted| wanted.is_match(&post.title))
        {
            bail!("{}: invalid post in taskbot snapshot", board.source);
        }
        let thread = format!("{}{}", board.tag, post.number);
        if seen.contains(&thread) {
            continue;
        }
        if out.len() >= max_threads {
            break;
        }
        out.push(board.found(&post.number, post.title, &post.body));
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

/// ASF's own answer that it did not run a command; any other error may follow a command it ran.
#[derive(Debug)]
pub(crate) struct AsfRefused(String);

impl std::fmt::Display for AsfRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ASF refused the command: {}", self.0)
    }
}

impl std::error::Error for AsfRefused {}

impl Asf {
    fn from_config(config: &Path, base: String, bot: String) -> Result<Self> {
        let raw = std::fs::read_to_string(config)
            .with_context(|| format!("reading {}", config.display()))?;
        let doc: serde_json::Value = serde_json::from_str(&raw)?;
        let password = doc["IPCPassword"].as_str().unwrap_or_default().to_string();
        if password.is_empty() {
            bail!("ASF.json has no IPCPassword");
        }
        let http = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            http,
            base,
            password,
            bot,
        })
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
            return Err(AsfRefused(env.message).into());
        }
        Ok(env.result.unwrap_or_default())
    }

    fn package_product_info(&self, package_id: u32, with_token: bool) -> Result<serde_json::Value> {
        let path = if with_token {
            format!(
                "Api/ActivationToken/{bot}/GetPackageInfo/{package_id}",
                bot = self.bot
            )
        } else {
            format!(
                "Api/FreePackages/{bot}/GetProductInfo?packageIDs={package_id}",
                bot = self.bot
            )
        };
        let response: serde_json::Value = self
            .http
            .get(format!("{}/{path}", self.base))
            .header("Authentication", &self.password)
            .send()?
            .json()?;
        if response.get("Success").and_then(|value| value.as_bool()) != Some(true) {
            let message = response
                .get("Message")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown error");
            bail!("ASF refused package {package_id}: {message}");
        }
        response
            .get("Result")
            .cloned()
            .map(|result| serde_json::json!({"Success": true, "Result": result}))
            .context("ASF returned no package product info")
    }

    fn owned_apps(&self) -> Result<HashSet<u64>> {
        let env: Envelope<Vec<u64>> = self
            .http
            .get(format!(
                "{}/Api/FreePackages/{}/GetOwnedApps",
                self.base, self.bot
            ))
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

#[derive(Debug, PartialEq, Eq)]
enum DlcBase {
    Ready,
    FreeUnowned(u64),
    PaidUnowned(String),
    Unknown,
}

enum PaidDlcCheck {
    Ready,
    NotFree(String),
}

fn dlc_base(
    http: &reqwest::blocking::Client,
    cache: &mut sites::SteamCache,
    owned: &HashSet<u64>,
    appid: u64,
) -> DlcBase {
    let Some(info) = cache.fetch_app_info(http, appid) else {
        return DlcBase::Unknown;
    };
    if info.app_type != "dlc" {
        return DlcBase::Ready;
    }
    let Some(base_id) = info.fullgame_appid else {
        return DlcBase::Unknown;
    };
    if owned.contains(&base_id) {
        return DlcBase::Ready;
    }
    let Some(base_info) = cache.fetch_app_info(http, base_id) else {
        return DlcBase::Unknown;
    };
    if base_info.is_free {
        DlcBase::FreeUnowned(base_id)
    } else {
        DlcBase::PaidUnowned(format!(
            "유료 본편({} app/{base_id}) 미보유 DLC",
            base_info.name
        ))
    }
}

fn paid_unowned_dlc_check(
    http: &reqwest::blocking::Client,
    cache: &mut sites::SteamCache,
    owned: &HashSet<u64>,
    appid: Option<u64>,
    title: &str,
) -> PaidDlcCheck {
    if let Some(appid) = appid {
        match dlc_base(http, cache, owned, appid) {
            DlcBase::PaidUnowned(detail) => return PaidDlcCheck::NotFree(detail),
            DlcBase::Ready | DlcBase::FreeUnowned(_) => return PaidDlcCheck::Ready,
            // Steam answers success:false for some live apps; the title may still name the base.
            DlcBase::Unknown => {}
        }
    }
    // Without evidence of a paid base the giveaway is listed as before; redeeming decides.
    if !title.to_ascii_lowercase().contains("dlc") {
        return PaidDlcCheck::Ready;
    }
    let Some(base_name) = sites::guess_base_game_name(title) else {
        return PaidDlcCheck::Ready;
    };
    let Some(base_id) = cache.search_base_game_appid(http, &base_name) else {
        return PaidDlcCheck::Ready;
    };
    if owned.contains(&base_id) {
        return PaidDlcCheck::Ready;
    }
    let Some(base_info) = cache.fetch_app_info(http, base_id) else {
        return PaidDlcCheck::Ready;
    };
    if base_info.is_free {
        PaidDlcCheck::Ready
    } else {
        PaidDlcCheck::NotFree(format!(
            "유료 본편({} app/{base_id}) 미보유 DLC",
            base_info.name
        ))
    }
}

/// Claims Steam licenses through ASF, automatically acquiring any Free-to-Play base game required
/// for a free DLC and skipping DLCs whose paid base game is unowned. A base Steam refused
/// (`refused_bases`) is not asked for again; its DLC is.
#[allow(clippy::too_many_arguments)]
fn claim_licenses_smart(
    http: &reqwest::blocking::Client,
    cache: &mut sites::SteamCache,
    asf: &Asf,
    owned: &mut HashSet<u64>,
    refused_bases: &mut BTreeSet<u64>,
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
        {
            let base_id = match dlc_base(http, cache, owned, appid) {
                DlcBase::PaidUnowned(detail) => {
                    out.details.push(detail);
                    continue;
                }
                DlcBase::FreeUnowned(base_id) => Some(base_id),
                // Steam answers success:false for some live apps (770990, 1788140); ASF's answer
                // to the license request decides.
                DlcBase::Ready | DlcBase::Unknown => None,
            };
            // Free-to-Play base game + free DLC: the base first. With no slot left after it, the
            // DLC waits for a later run, which finds the base owned or refused.
            if let Some(base_id) = base_id
                && !refused_bases.contains(&base_id)
            {
                let base_lic = format!("a/{base_id}");
                *licenses_left -= 1;
                if dry_run {
                    out.details
                        .push(format!("dry run: addlicense {} {base_lic}", asf.bot));
                    out.retry = true;
                } else {
                    let base_res = asf.command(&format!("addlicense {} {base_lic}", asf.bot))?;
                    for (_, grant, line) in parse_addlicense(&base_res) {
                        out.granted |= grant == Grant::Granted;
                        out.retry |= grant == Grant::Retry;
                        match grant {
                            Grant::Granted => {
                                owned.insert(base_id);
                            }
                            Grant::NotGranted => {
                                refused_bases.insert(base_id);
                            }
                            Grant::Retry => {}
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

/// What ASF answered for a batch of keys; `details` are its masked answers.
#[derive(Default)]
struct Redeemed {
    granted: bool,
    owned: bool,
    retry: bool,
    failed: bool,
    details: Vec<String>,
}

impl Redeemed {
    fn status(&self) -> Status {
        if self.granted {
            Status::Claimed
        } else if self.owned {
            Status::Owned
        } else {
            Status::Failed
        }
    }
}

/// Redeems keys through ASF. Only a key Steam took (OK) or already had (AlreadyPurchased) is
/// remembered as tried; any other answer leaves it failed with ASF's reason.
fn redeem_keys(
    asf: &Asf,
    state: &mut State,
    offer: &Offer,
    fresh_keys: &[String],
    keys_left: &mut usize,
    key_rate_limited: &mut bool,
    dry_run: bool,
) -> Result<Redeemed> {
    let mut out = Redeemed::default();
    for key in fresh_keys {
        if *keys_left == 0 || *key_rate_limited {
            out.retry = true;
            break;
        }
        *keys_left -= 1;
        if dry_run {
            out.details.push(format!("dry run: redeem {}", mask(key)));
            out.retry = true;
            continue;
        }
        let answer = asf
            .command(&format!("redeem {} {}", asf.bot, key))
            .map_err(|e| anyhow!("{}", format!("{e:#}").replace(key.as_str(), &mask(key))))?
            .replace(key.as_str(), &mask(key));
        let status = KEY_STATUS
            .captures(&answer)
            .map(|c| c[1].to_string())
            .unwrap_or_default();
        match status.as_str() {
            "OK" => out.granted = true,
            "AlreadyPurchased" => {
                out.owned = true;
                state.stash.record(offer, key, &answer, now())?;
            }
            "RateLimited" => {
                *key_rate_limited = true;
                out.retry = true;
            }
            _ => out.failed = true,
        }
        if matches!(status.as_str(), "OK" | "AlreadyPurchased") {
            state.tried_keys.insert(key_id(key));
        }
        out.details.push(answer);
    }
    Ok(out)
}

/// The names Steam gave for the items a redeemed key granted (`Items: [1263745, SQUASER 6]`).
static REDEEMED_ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Status: OK\S* \| Items: \[\d+, ([^\]\n]+)\]").unwrap());

/// givee.club's mystery events are all titled "Random Game"; once Steam has taken the key, the
/// title names the game the key granted, so the received list says what arrived.
fn name_mystery_prizes(state: &mut State) {
    for o in &mut state.offers {
        if !o.id.starts_with("givee:") || o.title != "Random Game" || o.status != Status::Claimed {
            continue;
        }
        let names: Vec<&str> = REDEEMED_ITEM
            .captures_iter(&o.detail)
            .map(|c| c.get(1).unwrap().as_str().trim())
            .collect();
        if !names.is_empty() {
            o.title = format!("Random Game: {}", names.join(", "));
        }
    }
}

const REVEALED_KEYS_FILE: &str = "revealed-keys.json";

/// One key pqpsteam took, with the offer it belongs to, so it is redeemed even after its giveaway
/// is no longer listed.
#[derive(Serialize, Deserialize, Clone)]
struct KeptKey {
    key: String,
    #[serde(default)]
    owner_kind: Option<owner_keys::Kind>,
    source: String,
    title: String,
    url: String,
    /// Steam refused it: it stays only for the owner and is never sent again.
    #[serde(default)]
    refused: bool,
}

impl KeptKey {
    fn of(offer: &Offer, key: &str) -> Self {
        Self {
            key: key.into(),
            owner_kind: None,
            source: offer.source.clone(),
            title: offer.title.clone(),
            url: offer.url.clone(),
            refused: false,
        }
    }
}

/// Full keys revealed for redemption, by offer id. Only the dedicated owner-key view exposes them.
struct KeyVault {
    path: PathBuf,
    keys: BTreeMap<String, KeptKey>,
}

impl KeyVault {
    fn keep(&mut self, id: &str, kept: KeptKey) -> Result<()> {
        self.keys.insert(id.into(), kept);
        self.save()
    }

    fn forget(&mut self, id: &str) -> Result<()> {
        if self.keys.remove(id).is_some() {
            self.save()?;
        }
        Ok(())
    }

    fn keep_owned(&mut self, id: &str) -> Result<()> {
        if let Some(kept) = self.keys.get_mut(id) {
            kept.refused = true;
            kept.owner_kind = Some(owner_keys::Kind::SteamAlreadyOwned);
            self.save()?;
        }
        Ok(())
    }

    fn refuse(&mut self, id: &str) -> Result<()> {
        if let Some(kept) = self.keys.get_mut(id) {
            kept.refused = true;
            if kept.owner_kind.is_none() {
                kept.owner_kind = Some(owner_keys::Kind::SteamManual);
            }
            self.save()?;
        }
        Ok(())
    }

    pub(crate) fn owner_used_hashes(&self, ids: &BTreeSet<String>) -> BTreeSet<String> {
        self.keys
            .iter()
            .filter(|(id, kept)| {
                ids.contains(*id) || ids.contains(&format!("key-stash:{}", key_id(&kept.key)))
            })
            .map(|(_, kept)| key_id(&kept.key))
            .collect()
    }

    pub(crate) fn has_hash(&self, hash: &str) -> bool {
        self.keys.values().any(|kept| key_id(&kept.key) == hash)
    }

    pub(crate) fn apply_owner_used(&mut self, hashes: &BTreeSet<String>) -> Result<()> {
        let mut changed = false;
        for (id, kept) in std::mem::take(&mut self.keys) {
            if hashes.contains(&key_id(&kept.key)) {
                changed = true;
            } else {
                self.keys.insert(id, kept);
            }
        }
        if changed {
            self.save()?;
        }
        Ok(())
    }

    pub(crate) fn owner_keys(&self) -> Vec<owner_keys::OwnerKey> {
        self.keys
            .iter()
            .filter(|(_, kept)| kept.refused)
            .map(|(id, kept)| owner_keys::OwnerKey {
                id: id.clone(),
                key: kept.key.clone(),
                title: kept.title.clone(),
                site: kept.source.clone(),
                source_url: kept.url.clone(),
                kind: kept.owner_kind.unwrap_or(owner_keys::Kind::SteamManual),
                stashed_at: 0,
                giveaway: owner_keys::Giveaway {
                    state: owner_keys::GiveawayState::Unsupported,
                    reason: None,
                    url: None,
                    manual_allowed: false,
                },
            })
            .collect()
    }

    fn load(path: &Path) -> Result<Self> {
        let keys = match std::fs::read_to_string(path) {
            Ok(raw) => {
                serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self {
            path: path.into(),
            keys,
        })
    }

    fn save(&self) -> Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        let mut open = std::fs::OpenOptions::new();
        open.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        open.open(&tmp)?
            .write_all(&serde_json::to_vec(&self.keys)?)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

/// The detail of an offer whose Steam licenses or keys wait for their store switch in the
/// settings (`pqpsteam.stores.steam_licenses`, `steam_keys`).
const HELD_DETAIL: &str = "waiting: Steam licenses or keys are switched off in the settings";

/// The licenses of `licenses` not already in the library.
fn unowned(licenses: &[String], owned: &HashSet<u64>) -> Vec<String> {
    licenses
        .iter()
        .filter(|l| {
            !(l.starts_with("a/") && l[2..].parse::<u64>().is_ok_and(|id| owned.contains(&id)))
        })
        .cloned()
        .collect()
}

/// Records a found offer whose licenses or keys a store switch holds back: it stays in the state,
/// tracked, and each key goes to the vault. `claim_held_licenses` claims its licenses while
/// `steam_licenses` is on, `settle_kept_keys` redeems its keys while `steam_keys` is on, and the
/// offer closes once both are done. A dry run keeps no key.
fn hold_offer(
    offer: &mut Offer,
    held: Held,
    keys: &[String],
    vault: &mut KeyVault,
    holds: &mut BTreeMap<String, Held>,
    dry_run: bool,
) -> Result<()> {
    holds.insert(offer.id.clone(), held);
    for (i, key) in keys.iter().enumerate() {
        let id = match i {
            0 => offer.id.clone(),
            _ => format!("{}#{i}", offer.id),
        };
        if dry_run {
            println!("{id}: dry run: key not kept");
        } else {
            vault.keep(&id, KeptKey::of(offer, key))?;
        }
    }
    offer.status = Status::Tracking;
    offer.detail = HELD_DETAIL.into();
    Ok(())
}

/// The offer a vault entry belongs to: an offer's second and later keys are kept as `<id>#<n>`.
fn vault_offer(id: &str) -> &str {
    id.split_once('#').map_or(id, |(offer, _)| offer)
}

/// Closes held offer `id` once its licenses are done and none of its keys waits in the vault,
/// with the status its parts add up to.
fn close_held(state: &mut State, vault: &KeyVault, id: &str) {
    let keys_wait = vault
        .keys
        .iter()
        .any(|(k, kept)| !kept.refused && vault_offer(k) == id);
    if keys_wait || state.held.get(id).is_none_or(|h| h.licenses) {
        return;
    }
    let held = state.held.remove(id).unwrap_or_default();
    if let Some(o) = state.offers.iter_mut().find(|o| o.id == id) {
        o.status = if held.granted {
            Status::Claimed
        } else if held.owned {
            Status::Owned
        } else if held.failed {
            Status::Failed
        } else {
            Status::NotFree
        };
        o.detail = held.details.join("\n");
        println!("{id}: {:?} {} (held parts done)", o.status, o.title);
    }
}

/// Claims the licenses of held offers once `steam_licenses` is on, as many as the run's cap allows,
/// the rest on later runs. `claim` is `claim_licenses_smart` for the given licenses and cap.
fn claim_held_licenses(
    state: &mut State,
    vault: &KeyVault,
    owned: &HashSet<u64>,
    licenses_left: &mut usize,
    mut claim: impl FnMut(&[String], &mut usize) -> Result<LicenseClaimOutcome>,
) -> Result<()> {
    let waiting: Vec<String> = state
        .held
        .iter()
        .filter(|(_, h)| h.licenses)
        .map(|(id, _)| id.clone())
        .collect();
    for id in waiting {
        let Some(o) = state.offers.iter().find(|o| o.id == id) else {
            continue;
        };
        let mut wanted = unowned(&o.licenses, owned);
        let held = state.held.get_mut(&id).expect("listed above");
        held.owned |= wanted.is_empty();
        wanted.retain(|l| !held.answered.contains(l));
        let mut done = true;
        for license in &wanted {
            if *licenses_left == 0 {
                done = false;
                break;
            }
            let res = claim(std::slice::from_ref(license), licenses_left)?;
            if res.retry {
                done = false;
                break;
            }
            held.answered.insert(license.clone());
            held.granted |= res.granted;
            held.owned |= res.owned_any;
            held.details.extend(res.details);
        }
        if !done {
            continue;
        }
        held.licenses = false;
        println!("{id}: held licenses done");
        close_held(state, vault, &id);
    }
    Ok(())
}

/// Schema v11: a waiting offer whose key the vault keeps as refused is one a keyless re-listing
/// pulled back from the Failed outcome ASF gave that key (`merge_offer_pair` before v11). It goes
/// back to Failed with the vault's note. A key still pending or held is not refused and stays. A
/// paused entry saved for the offer would bring the waiting status back, so it goes too.
fn settle_waiting_keyed_offers(state: &mut State, vault: &KeyVault) {
    let refused: Vec<String> = vault
        .keys
        .values()
        .filter(|kept| kept.refused)
        .map(|kept| mask(&kept.key))
        .collect();
    for o in &mut state.offers {
        let waiting = matches!(
            o.status,
            Status::NeedsYou | Status::Notified | Status::Tracking
        );
        if !waiting || !o.keys.iter().any(|k| refused.contains(k)) {
            continue;
        }
        state.paused_offers.remove(&o.id);
        o.status = Status::Failed;
        o.detail = kept_key_note();
        println!(
            "{}: Failed {} (schema v11: its key was refused)",
            o.id, o.title
        );
    }
}

fn kept_key_note() -> String {
    format!("전체 키는 서버 {REVEALED_KEYS_FILE}(서비스 계정만 읽음)에 보관")
}

/// The DungeonLoot key an earlier run took, or a newly taken one kept in the vault before anything
/// redeems it. A dry run takes none (None): taking spends real stock and cannot be undone.
fn take_dungeonloot_key(
    vault: &mut KeyVault,
    offer: &Offer,
    dry_run: bool,
    claim: impl FnOnce() -> Result<sites::DungeonLootClaim>,
) -> Result<Option<sites::DungeonLootClaim>> {
    if let Some(kept) = vault.keys.get(&offer.id) {
        return Ok(Some(if kept.refused {
            sites::DungeonLootClaim::NeedsHuman(format!(
                "Steam이 거절한 DungeonLoot 키 · {}",
                kept_key_note()
            ))
        } else {
            sites::DungeonLootClaim::Key(kept.key.clone())
        }));
    }
    if dry_run {
        return Ok(None);
    }
    let taken = claim()?;
    if let sites::DungeonLootClaim::Key(key) = &taken {
        vault.keep(&offer.id, KeptKey::of(offer, key))?;
    }
    Ok(Some(taken))
}

/// Keys taken earlier and not yet answered by Steam are redeemed on every run, whether or not their
/// giveaway is still listed; a key Steam refused stays kept for the owner and is never sent again.
fn settle_kept_keys(
    asf: &Asf,
    state: &mut State,
    vault: &mut KeyVault,
    keys_left: &mut usize,
    key_rate_limited: &mut bool,
    dry_run: bool,
) -> Result<()> {
    let pending: Vec<(String, KeptKey)> = vault
        .keys
        .iter()
        .filter(|(_, kept)| !kept.refused)
        .map(|(id, kept)| (id.clone(), kept.clone()))
        .collect();
    for (id, kept) in pending {
        let (status, detail) = if state.tried_keys.contains(&key_id(&kept.key)) {
            (Status::Owned, "보관한 키는 이미 Steam에 등록함".to_string())
        } else {
            let source = Offer::new(
                id.clone(),
                &kept.source,
                kept.title.clone(),
                kept.url.clone(),
                Status::NeedsYou,
                String::new(),
            );
            let redeemed = redeem_keys(
                asf,
                state,
                &source,
                std::slice::from_ref(&kept.key),
                keys_left,
                key_rate_limited,
                dry_run,
            )?;
            if redeemed.retry {
                continue;
            }
            (redeemed.status(), redeemed.details.join("\n"))
        };
        let detail = if status == Status::Failed {
            vault.refuse(&id)?;
            format!("{detail}\n{}", kept_key_note())
        } else {
            if status == Status::Owned {
                vault.keep_owned(&id)?;
            } else {
                vault.forget(&id)?;
            }
            detail
        };
        let owner = vault_offer(&id);
        if let Some(held) = state.held.get_mut(owner) {
            held.granted |= status == Status::Claimed;
            held.owned |= status == Status::Owned;
            held.failed |= status == Status::Failed;
            held.details.push(detail);
            println!("{id}: {status:?} {} (held key)", kept.title);
            close_held(state, vault, owner);
            continue;
        }
        let keys = vec![mask(&kept.key)];
        match state.offers.iter_mut().find(|o| o.id == id) {
            Some(o) => {
                o.status = status;
                o.detail = detail;
                o.keys = keys;
            }
            None => {
                let mut o = Offer::new(
                    id.clone(),
                    &kept.source,
                    kept.title.clone(),
                    kept.url,
                    status,
                    detail,
                );
                o.keys = keys;
                state.offers.push(o);
            }
        }
        println!("{id}: {status:?} {} (kept key)", kept.title);
    }
    Ok(())
}

/// Fanatical giveaways waiting on the owner: once a completed order holds the key, it goes to
/// Steam through ASF; until then the product is inspected again for region locks and stock.
#[allow(clippy::too_many_arguments)]
fn settle_fanatical(
    fanatical: &stores::Fanatical,
    asf: &Asf,
    http: &reqwest::blocking::Client,
    owned: &HashSet<u64>,
    state: &mut State,
    vault: &mut KeyVault,
    keys_left: &mut usize,
    key_rate_limited: &mut bool,
    run_now: u64,
) -> Result<()> {
    let waiting: Vec<(usize, String, String, String)> = state
        .offers
        .iter()
        .enumerate()
        .filter(|(_, o)| {
            matches!(
                o.status,
                Status::NeedsYou | Status::Notified | Status::Tracking
            )
        })
        .filter_map(|(i, o)| {
            let url = o.claim_url.clone().unwrap_or_else(|| o.url.clone());
            sites::extract_fanatical_slug(&url).map(|slug| (i, o.id.clone(), url, slug))
        })
        .collect();
    for (i, id, url, slug) in waiting {
        let found = match vault.keys.get(&id) {
            Some(kept) if kept.refused => continue,
            Some(kept) => stores::FanaticalKey::Key(kept.key.clone()),
            None => fanatical.key(&slug),
        };
        let key = match found {
            stores::FanaticalKey::NotOrdered => None,
            stores::FanaticalKey::Key(key) => Some(Ok(key)),
            stores::FanaticalKey::Sealed if *keys_left == 0 || *key_rate_limited => continue,
            stores::FanaticalKey::Sealed => Some(fanatical.reveal(&slug)?),
        };
        let (status, detail, keys) = match key {
            None => {
                let product = sites::fanatical_product(http, &url);
                let (status, detail) = fanatical_unordered(product, owned, run_now, &url);
                (status, detail, Vec::new())
            }
            Some(Err(why)) => (
                Status::NeedsYou,
                format!("Fanatical 주문 완료 · {why} · 사이트에서 키 공개 필요"),
                Vec::new(),
            ),
            Some(Ok(key)) => {
                if !vault.keys.contains_key(&id) {
                    vault.keep(&id, KeptKey::of(&state.offers[i], &key))?;
                }
                let (status, detail) = if state.tried_keys.contains(&key_id(&key)) {
                    (
                        Status::Owned,
                        "같은 Fanatical 키를 이미 Steam에 등록함".to_string(),
                    )
                } else {
                    let source = state.offers[i].clone();
                    let redeemed = redeem_keys(
                        asf,
                        state,
                        &source,
                        std::slice::from_ref(&key),
                        keys_left,
                        key_rate_limited,
                        false,
                    )?;
                    if redeemed.retry {
                        continue;
                    }
                    (redeemed.status(), redeemed.details.join("\n"))
                };
                let detail = if status == Status::Failed {
                    vault.refuse(&id)?;
                    format!("{detail}\n{}", kept_key_note())
                } else {
                    if status == Status::Owned {
                        vault.keep_owned(&id)?;
                    } else {
                        vault.forget(&id)?;
                    }
                    detail
                };
                (status, detail, vec![mask(&key)])
            }
        };
        let offer = &mut state.offers[i];
        offer.status = status;
        offer.detail = detail;
        if !keys.is_empty() {
            offer.keys = keys;
        }
        println!("{}: {:?} {}", offer.id, offer.status, offer.title);
    }
    Ok(())
}

/// Redeems any newly assigned Steam keys on Alienware Arena (`My Game Keys` / `My Rewards`),
/// reconciles open Game Vault entries, and queues at most one eligible Game Vault direct Steam game
/// for the Chromium runner when ARP and Tier meet its requirement.
#[allow(clippy::too_many_arguments)]
fn settle_alienware(
    awa: &stores::Alienware,
    asf: &Asf,
    owned: &HashSet<u64>,
    state: &mut State,
    vault: &mut KeyVault,
    keys_left: &mut usize,
    key_rate_limited: &mut bool,
    dry_run: bool,
    switches: &settings::Stores,
) -> Result<()> {
    for item in &awa.assigned_keys {
        if item.is_not_steam {
            continue;
        }
        if item.is_fanatical {
            let already_settled = state
                .offers
                .iter()
                .any(|o| o.id == item.id && matches!(o.status, Status::Claimed | Status::Owned));
            if !already_settled {
                record(
                    state,
                    Offer::new(
                        item.id.clone(),
                        "Alienware Arena",
                        item.title.clone(),
                        stores::AWA_REWARDS_URL.into(),
                        Status::NeedsYou,
                        "Alienware Arena Fanatical 교환 코드 지급됨 · Fanatical에서 교환 후 주문 완료되면 Steam 키 자동 등록"
                            .into(),
                    ),
                );
            }
            continue;
        }
        // Switched off, an assigned key stays on Alienware Arena for a later run.
        if !switches.alienware_keys {
            continue;
        }

        let community_id = item
            .id
            .strip_prefix("awa:giveaway:")
            .map(|gid| format!("awa-community:{gid}"));
        let norm_url = normalize_url(&item.url);
        let match_idx = state.offers.iter().position(|o| {
            o.id == item.id
                || community_id.as_deref() == Some(o.id.as_str())
                || (item.url != stores::AWA_REWARDS_URL
                    && (o.claim_url.as_deref().map(normalize_url).as_ref() == Some(&norm_url)
                        || normalize_url(&o.url) == norm_url))
                || (o.id.starts_with("awa:vault:")
                    && matches!(
                        o.status,
                        Status::NeedsYou | Status::Notified | Status::Tracking
                    )
                    && o.title.eq_ignore_ascii_case(&item.title))
        });
        if let Some(i) = match_idx
            && matches!(state.offers[i].status, Status::Claimed | Status::Owned)
            && state.tried_keys.contains(&key_id(&item.key))
        {
            continue;
        }

        let id = match_idx
            .map(|i| state.offers[i].id.clone())
            .unwrap_or_else(|| item.id.clone());
        if vault.keys.get(&id).is_some_and(|k| k.refused) {
            continue;
        }

        let (status, detail) = if state.tried_keys.contains(&key_id(&item.key)) {
            (
                Status::Owned,
                "같은 Alienware Arena 키를 이미 Steam에 등록함".to_string(),
            )
        } else if dry_run {
            println!(
                "dry run: would redeem Alienware Arena key {} ({})",
                mask(&item.key),
                item.title
            );
            continue;
        } else {
            let base_offer = match_idx
                .map(|i| state.offers[i].clone())
                .unwrap_or_else(|| {
                    Offer::new(
                        id.clone(),
                        "Alienware Arena",
                        item.title.clone(),
                        item.url.clone(),
                        Status::NeedsYou,
                        String::new(),
                    )
                });
            if !vault.keys.contains_key(&id) {
                vault.keep(&id, KeptKey::of(&base_offer, &item.key))?;
            }
            if *keys_left == 0 || *key_rate_limited {
                continue;
            }
            let redeemed = redeem_keys(
                asf,
                state,
                &base_offer,
                std::slice::from_ref(&item.key),
                keys_left,
                key_rate_limited,
                false,
            )?;
            if redeemed.retry {
                continue;
            }
            let st = redeemed.status();
            let det = if st == Status::Failed {
                vault.refuse(&id)?;
                format!("{}\n{}", redeemed.details.join("\n"), kept_key_note())
            } else {
                if st == Status::Owned {
                    vault.keep_owned(&id)?;
                } else {
                    vault.forget(&id)?;
                }
                redeemed.details.join("\n")
            };
            (st, det)
        };

        let masked = vec![mask(&item.key)];
        if let Some(i) = match_idx {
            let o = &mut state.offers[i];
            o.status = status;
            o.detail = detail;
            o.keys = masked;
            println!("{}: {:?} {}", o.id, o.status, o.title);
        } else {
            let mut o = Offer::new(
                id,
                "Alienware Arena",
                item.title.clone(),
                item.url.clone(),
                status,
                detail,
            );
            o.keys = masked;
            record(state, o);
        }
    }

    for o in &mut state.offers {
        let Some(pid_str) = o.id.strip_prefix("awa:vault:") else {
            continue;
        };
        if !matches!(
            o.status,
            Status::NeedsYou | Status::Notified | Status::Tracking
        ) {
            continue;
        }
        let Ok(pid) = pid_str.parse::<u64>() else {
            continue;
        };
        match awa.vault.iter().find(|g| g.id == pid) {
            Some(g) if g.steam_appid.is_some_and(|a| owned.contains(&a)) => {
                o.status = Status::Owned;
                o.detail = "이미 Steam 라이브러리에 있음".into();
                println!("{}: {:?} {}", o.id, o.status, o.title);
            }
            Some(g) if !g.in_stock || g.keys_left == Some(0) => {
                o.status = Status::NotFree;
                o.detail = "Alienware Arena Game Vault 재고 소진".into();
                println!("{}: {:?} {}", o.id, o.status, o.title);
            }
            None => {
                o.status = Status::NotFree;
                o.detail = "Alienware Arena Game Vault 목록에서 내려감".into();
                println!("{}: {:?} {}", o.id, o.status, o.title);
            }
            Some(_) => {}
        }
    }

    let has_open_vault = state.offers.iter().any(|o| {
        o.id.starts_with("awa:vault:")
            && matches!(
                o.status,
                Status::NeedsYou | Status::Notified | Status::Tracking
            )
    });
    if !has_open_vault && switches.alienware_vault {
        let done = settled(state);
        if let Some(game) = stores::pick_awa_vault_game(&awa.account, &awa.vault, owned, &done) {
            let mut offer = Offer::new(
                format!("awa:vault:{}", game.id),
                "Alienware Arena",
                game.name.clone(),
                stores::AWA_VAULT_URL.into(),
                Status::NeedsYou,
                format!(
                    "Alienware Arena Game Vault 수령 가능 ({} ARP · Tier {}) · 브라우저 러너가 수령 후 Steam 자동 등록",
                    game.price, game.tier
                ),
            );
            offer.claim_url = Some(format!("{}?claim={}", stores::AWA_VAULT_URL, game.id));
            record(state, offer);
        } else {
            let next_game = awa
                .vault
                .iter()
                .filter(|g| {
                    stores::awa_vault_is_direct_steam_game(g)
                        && g.in_stock
                        && !g.disabled
                        && g.keys_left != Some(0)
                        && !g.steam_appid.is_some_and(|a| owned.contains(&a))
                })
                .min_by_key(|g| (g.price, g.id));
            match next_game {
                Some(g) => println!(
                    "Alienware Arena: {} ARP (Tier {}, monthly={}); next Game Vault target '{}' ({} ARP, Tier {})",
                    awa.account.arp,
                    awa.account.tier,
                    awa.account.game_purchased,
                    g.name,
                    g.price,
                    g.tier
                ),
                None => println!(
                    "Alienware Arena: {} ARP (Tier {}, monthly={}); no direct Steam Game Vault targets right now",
                    awa.account.arp, awa.account.tier, awa.account.game_purchased
                ),
            }
        }
    }
    Ok(())
}

/// The event number of a givee.club event page, as the runner's page list reads it.
fn givee_event(url: &str) -> Option<String> {
    giveaways::page_of(url)?
        .strip_prefix("https://givee.club/en/event/")
        .map(str::to_string)
}

/// The giveaway code of a SteamGifts giveaway link (`/giveaway/<code>/<slug>`).
fn steamgifts_code(url: &str) -> Option<&str> {
    let code = url
        .strip_prefix("https://www.steamgifts.com/giveaway/")?
        .split(['/', '?', '#'])
        .next()?;
    (code.len() == 5 && code.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(code)
}

/// One outcome the Chromium runner (`pqpsteam-browser`) wrote for a link it worked on; `status`
/// uses this file's status names.
#[derive(Deserialize)]
struct TaskbotResult {
    url: String,
    status: Status,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    detail: String,
    /// When the runner visits the link again; none once it waits on the owner or has given up.
    #[serde(default)]
    retry_at: Option<u64>,
    /// The cookie jar whose sign-in the page asked for; a cookie-push of it lets the runner on.
    #[serde(default)]
    signin: Option<String>,
    /// When the runner wrote the row.
    #[serde(default)]
    at: u64,
}

/// Whether a runner retry is still waiting for the runner's visit to `link`.
fn retry_pending(retries: &BTreeMap<String, u64>, link: &str) -> Option<u64> {
    retries
        .iter()
        .find(|(url, _)| runner_key(url) == link)
        .map(|(_, asked)| *asked)
}

/// The runner's latest row for each link it has visited, by `runner_key`; of two rows under one
/// key (an old query link and its listed page), the newer.
fn parse_runner_rows(raw: &str) -> Result<HashMap<String, TaskbotResult>> {
    let rows: Vec<TaskbotResult> = serde_json::from_str(raw)?;
    let mut latest: HashMap<String, TaskbotResult> = HashMap::new();
    for r in rows {
        let key = runner_key(&r.url);
        if latest.get(&key).is_none_or(|old| old.at <= r.at) {
            latest.insert(key, r);
        }
    }
    Ok(latest)
}

/// None while the runner has written no results file.
fn runner_rows(path: &Path) -> Result<Option<HashMap<String, TaskbotResult>>> {
    match std::fs::read_to_string(path) {
        Ok(raw) => parse_runner_rows(&raw)
            .map(Some)
            .with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// What a Community Giveaway offer says until the runner's first word on it.
const AWA_COMMUNITY_QUEUED: &str =
    "Alienware Arena 커뮤니티 추첨 · 브라우저 러너가 무료 응모 후 당첨 시 Steam 자동 등록";

/// Queues each open Community Giveaway the account's tier reaches that has no offer yet; the
/// browser runner enters it and later reads the winner's key. The offer is `Tracking`, so it stays
/// off the owner's list: only the runner's own sign-in or check report ever brings a step to it.
/// A giveaway with an offer, closed or above the tier is left as it is.
fn list_awa_community(state: &mut State, awa: &stores::Alienware, now: u64, errors: &mut Vec<String>) {
    let giveaways = match &awa.community {
        Ok(giveaways) => giveaways,
        Err(why) => {
            errors.push(format!("Alienware Arena community giveaways: {why}"));
            return;
        }
    };
    for g in giveaways {
        let id = format!("awa-community:{}", g.id);
        if g.closes_at.is_none_or(|closes| closes <= now)
            || g.tier > awa.account.tier
            || state.offers.iter().any(|o| o.id == id)
        {
            continue;
        }
        record(
            state,
            Offer::new(
                id,
                "Alienware Arena",
                g.title.clone(),
                sites::awa_community_url(g.id),
                Status::Tracking,
                AWA_COMMUNITY_QUEUED.into(),
            ),
        );
    }
}

/// Shows the runner's outcome on the offer whose link it worked on; a Steam key it got is
/// redeemed through ASF like a posted key. Settled offers stay as they are; an entered raffle
/// takes the runner's word after its draw.
fn merge_taskbot(
    path: &Path,
    asf: &Asf,
    state: &mut State,
    vault: &mut KeyVault,
    keys_left: &mut usize,
    key_rate_limited: &mut bool,
    dry_run: bool,
) -> Result<()> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let results: Vec<serde_json::Value> =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    let marks: Vec<String> = results.iter().map(|r| key_id(&r.to_string())).collect();
    let mut newest: HashMap<String, u64> = HashMap::new();
    for r in &results {
        let at = r["at"].as_u64().unwrap_or(0);
        let last = newest
            .entry(runner_key(r["url"].as_str().unwrap_or_default()))
            .or_insert(at);
        *last = (*last).max(at);
    }
    // The runner rewrites the whole file; marks of results gone from it are dropped.
    state.taskbot_applied.retain(|m| marks.contains(m));
    for (raw, mark) in results.into_iter().zip(marks) {
        if state.taskbot_applied.contains(&mark) {
            continue;
        }
        let r: TaskbotResult = serde_json::from_value(raw)
            .with_context(|| format!("parsing a result in {}", path.display()))?;
        // A SteamGifts win has no offer until the runner reads its key; its row's detail is the title.
        if let (Some(_), Some(code)) = (&r.key, steamgifts_code(&r.url)) {
            let id = format!("steamgifts:{code}");
            if !state.offers.iter().any(|o| o.id == id) {
                state.offers.push(Offer::new(
                    id,
                    "SteamGifts",
                    redact(&r.detail),
                    r.url.clone(),
                    Status::NeedsYou,
                    "SteamGifts 당첨 키".into(),
                ));
            }
        }
        // A givee raffle is drawn after its event leaves the list, which drops its offer, so the
        // won key comes back to an offer of its own.
        let won_key = r.key.as_deref().is_some_and(|k| !keys_in(k).is_empty());
        if let (true, Some(event)) = (won_key, givee_event(&r.url)) {
            let id = format!("givee:{event}");
            let link = runner_key(&r.url);
            let held = state.offers.iter().any(|o| {
                o.id == id
                    || runner_key(&o.url) == link
                    || o.claim_url.as_deref().map(runner_key).as_ref() == Some(&link)
            });
            if !held {
                state.offers.push(Offer::new(
                    id,
                    "Givee.Club",
                    format!("Givee event {event}"),
                    r.url.clone(),
                    Status::NeedsYou,
                    String::new(),
                ));
            }
        }
        let link = runner_key(&r.url);
        // A keyless row older than another row for its page (an old query link beside the listed
        // page), or no newer than the retry's ask, is outdated; a key is always redeemed.
        if r.key.is_none()
            && (newest.get(&link).is_some_and(|last| r.at < *last)
                || retry_pending(&state.runner_retries, &link).is_some_and(|asked| r.at <= asked))
        {
            state.taskbot_applied.insert(mark);
            continue;
        }
        let targets: Vec<usize> = state
            .offers
            .iter()
            .enumerate()
            .filter(|(_, o)| {
                matches!(
                    o.status,
                    Status::NeedsYou
                        | Status::Notified
                        | Status::Tracking
                        | Status::Failed
                        | Status::Entered
                ) && (o.claim_url.as_deref().map(runner_key).as_ref() == Some(&link)
                    || runner_key(&o.url) == link)
            })
            .map(|(i, _)| i)
            .collect();
        if !targets.is_empty() {
            let key = r.key.as_deref().and_then(|k| keys_in(k).into_iter().next());
            let (status, detail, keys) = match key {
                Some(key) if state.tried_keys.contains(&key_id(&key)) => (
                    Status::Owned,
                    "브라우저 러너가 받은 키는 이미 Steam에 등록함".to_string(),
                    vec![mask(&key)],
                ),
                Some(key) => {
                    let source = state.offers[targets[0]].clone();
                    let redeemed = redeem_keys(
                        asf,
                        state,
                        &source,
                        std::slice::from_ref(&key),
                        keys_left,
                        key_rate_limited,
                        dry_run,
                    )?;
                    if redeemed.retry {
                        continue;
                    }
                    let mut detail = redeemed.details.join("\n");
                    // The runner's file is rewritten on its next pass, so a key Steam refused
                    // stays only in the vault, for the owner, beside any key its offer keeps.
                    if redeemed.status() == Status::Failed {
                        let id = (0..)
                            .map(|n| match n {
                                0 => source.id.clone(),
                                _ => format!("{}#{n}", source.id),
                            })
                            .find(|id| vault.keys.get(id).is_none_or(|kept| kept.key == key))
                            .expect("a vault id free for this key");
                        if !vault.keys.contains_key(&id) {
                            vault.keep(&id, KeptKey::of(&source, &key))?;
                        }
                        vault.refuse(&id)?;
                        detail = format!("{detail}\n{}", kept_key_note());
                    }
                    (redeemed.status(), detail, vec![mask(&key)])
                }
                // This detail is pqpsteam's own owner-step wording, not runner narration.
                None if r.detail == sites::AWA_GIVEAWAY_DETAIL => {
                    (r.status, r.detail.clone(), Vec::new())
                }
                None => (
                    r.status,
                    format!(
                        "브라우저 러너: {}",
                        if keyjoker_page(&link) && KEYJOKER_DISCORD_VERIFICATION.is_match(&r.detail) {
                            KEYJOKER_DISCORD_VERIFY_NOTE.into()
                        } else if keyjoker_page(&link) && r.detail == KEYJOKER_OWNER_STEPS[1] {
                            KEYJOKER_DISCORD_SIGNIN_NOTE.into()
                        } else {
                            redact(&r.detail)
                        }
                    ),
                    Vec::new(),
                ),
            };
            state
                .runner_retries
                .retain(|url, _| runner_key(url) != link);
            for i in targets {
                let offer = &mut state.offers[i];
                offer.status = status;
                offer.detail = detail.clone();
                if !keys.is_empty() {
                    offer.keys = keys.clone();
                }
                println!(
                    "{}: {:?} {} (browser runner)",
                    offer.id, offer.status, offer.title
                );
            }
        }
        state.taskbot_applied.insert(mark);
    }
    Ok(())
}

/// The runner's reports of a giveaway's last step, a captcha whose answer shows the Steam key or
/// enters the Steam game's raffle. "<captcha> on the page" is that step only with no failed
/// auto-task step after it and no revisit; a captcha before auto-task starts comes with a revisit.
static LAST_OWNER_STEP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:captcha at Grab key on giveaway\.su|hCaptcha at Register entry on givee\.club|(?:reCAPTCHA|hCaptcha|Cloudflare(?: Turnstile| check)?|Arkose FunCaptcha|Arkose|Epic Talon|GeeTest|AWS WAF CAPTCHA|DataDome|MTCaptcha|Friendly Captcha|ALTCHA|PerimeterX|Imperva|Kasada|Yandex SmartCaptcha|Tencent Captcha|Alibaba Captcha|Image CAPTCHA|CAPTCHA|captcha|human check) on the page)$").unwrap()
});

/// Whether the offer's current step is the owner's check right before a Steam game, as the runner
/// saw it on the page: its row stops there with no revisit. The prize was checked to be a Steam
/// key or a Steam game's raffle before the offer went to the runner (`giveaways::for_runner`,
/// `sites::classify_external_offer`).
fn owner_step(o: &Offer, row: Option<&TaskbotResult>) -> bool {
    let link = o.claim_url.as_deref().unwrap_or(&o.url);
    let step = |r: &TaskbotResult| r.status == Status::NeedsYou && r.retry_at.is_none();
    if sites::is_awa_giveaway(link) {
        return row.is_some_and(|r| step(r) && r.detail == sites::AWA_GIVEAWAY_DETAIL);
    }
    // The owner finishes a free Epic order the browser runner stopped at a human check, while the
    // giveaway runs.
    if epic_store_page(link) {
        let running = o
            .ends
            .as_deref()
            .and_then(sites::parse_iso_utc)
            .is_none_or(|ends| now() < ends);
        return running
            && row.is_some_and(|r| {
                step(r)
                    && r.signin.is_none()
                    && (EPIC_OWNER_STEPS.contains(&r.detail.as_str())
                        || LAST_OWNER_STEP.is_match(&r.detail))
            });
    }
    giveaways::is_key_giveaway(link)
        && row.is_some_and(|r| {
            step(r)
                && (LAST_OWNER_STEP.is_match(&r.detail)
                    || r.detail == DISCORD_LINK_EXPIRED
                    || RUNNER_OWNER_STEPS.contains(&r.detail.as_str())
                    || (keyjoker_page(&runner_key(link))
                        && (KEYJOKER_OWNER_STEPS.contains(&r.detail.as_str())
                            || KEYJOKER_DISCORD_VERIFICATION.is_match(&r.detail)
                            || KEYJOKER_ACCOUNT_LINK.is_match(&r.detail)
                            || KEYJOKER_X_WALLS.contains(&r.detail.as_str()))))
        })
}

const DISCORD_LINK_EXPIRED: &str =
    "Discord link expired, sign-in needed: [KO_DISCORD_LINK_EXPIRED]";
/// The bridge's stops on a key giveaway that only the owner can pass: a sign-in or subscription on
/// an account the server has no session for, a linked giveaway to enter first, or a prize to read
/// from mail or the site after the runner could not.
const RUNNER_OWNER_STEPS: [&str; 11] = [
    "Twitch sign-in needed to finish the giveaway.su task",
    "GamesForFarm requires a Telegram subscription",
    "Gleam: enter the linked giveaway in the browser, then verify the entry in the original campaign",
    "Gleam linked entry not confirmed",
    "Gleam delivered the reward by email; check your inbox",
    "Gleam entries complete; check the reward in the browser",
    "Gleam did not display a code after reveal; check the reward in the browser",
    "IndieDB draw closed; prize issuance unconfirmed. Check the prize list or email.",
    "IndieDB draw closed; prizes page unavailable",
    "IndieDB draw closed; check the prize email or prize list for this giveaway",
    "raffle won; account reward list unavailable",
];
const KEYJOKER_OWNER_STEPS: [&str; 2] = [
    "hCaptcha at Accept Invite on Discord (KeyJoker task)",
    "‘화면 열기’로 Discord에 로그인해 주시면 저장해 두고 이어서 진행할게요.",
];
/// What the owner reads for those two Discord steps (text by Writer): the handle stays out of the
/// first, and the second also covers a server browser signed in to another Discord account.
const KEYJOKER_DISCORD_VERIFY_NOTE: &str = "Discord 계정 인증(전화번호나 이메일 확인, 오류 40002)이 필요해 서버 가입을 마치지 못했으니, 인증을 마쳐 주시면 KeyJoker 과제를 다시 시도할게요.";
const KEYJOKER_DISCORD_SIGNIN_NOTE: &str = "Discord가 로그아웃됐거나 다른 계정으로 로그인돼 있으니, ‘화면 열기’로 KeyJoker에 연결된 Discord 계정에 로그인해 주시면 저장해 두고 이어서 진행할게요.";
/// The walls a KeyJoker X follow card meets on x.com (taskbot bridge.user.js, `follow-x`).
const KEYJOKER_X_WALLS: [&str; 3] = [
    "X sign-in wall at Follow (KeyJoker task)",
    "X captcha at Follow (KeyJoker task)",
    "X account locked at Follow (KeyJoker task)",
];
static KEYJOKER_DISCORD_VERIFICATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\ADiscord account verification needed for [^\s]+ \(code 40002\)\z").unwrap()
});
static KEYJOKER_ACCOUNT_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\AKeyJoker \S+(?: \S+)* account not linked\z").unwrap());

fn keyjoker_page(canonical: &str) -> bool {
    canonical.starts_with("https://www.keyjoker.com/giveaways/")
}

/// The bridge's own words for an Epic order stopped at a check only a person passes.
const EPIC_OWNER_STEPS: [&str; 2] = ["checkout captcha", "Epic showed a bot check"];

fn epic_store_page(link: &str) -> bool {
    epic_product_slug(link).is_some()
}

/// Pages taskbot visits on its timer, as its `site` names them.
fn runner_visits(o: &Offer, link: &str) -> bool {
    giveaways::is_runner_page(link)
        || giveaways::is_key_giveaway(link)
        || sites::is_awa_giveaway(link)
        || sites::is_awa_community_giveaway(link)
        || o.id.starts_with("awa:vault:")
        || epic_store_page(link)
        || link
            .strip_prefix("https://assetstore.unity.com/packages/")
            .is_some_and(|p| !p.is_empty())
}

/// Whether something comes back to a waiting offer without the owner: the store pass for its own
/// items (Fanatical, Alienware Arena rewards), or the runner for a page it visits that it has not
/// reached yet, will revisit, has entered, or holds a key for. A store's sign-in comes back only
/// once its jar is pushed again (`signin_site`).
fn revisited(o: &Offer, link: &str, row: Option<&TaskbotResult>) -> bool {
    if sites::extract_fanatical_slug(link).is_some()
        || o.url == stores::AWA_REWARDS_URL
        || o.detail == HELD_DETAIL
    {
        return true;
    }
    runner_visits(o, link)
        && row
            .is_none_or(|r| r.retry_at.is_some() || r.status == Status::Entered || r.key.is_some())
}

/// Keeps the to-do list to the owner's last check before a Steam game. Any other waiting offer is
/// `Tracking` while something revisits it, and is closed as `Failed` otherwise, so no hidden offer
/// waits on nothing; a runner failure the runner will retry is such a waiting offer. A store's
/// sign-in stays `Tracking` with `signin_site` naming the jar to push. A runner row that reaches
/// the owner's check lists a tracked offer again. Offers holding a key are left to redemption.
fn sort_owner_list(state: &mut State, runner: &HashMap<String, TaskbotResult>) {
    for o in &mut state.offers {
        let link = runner_key(o.claim_url.as_deref().unwrap_or(&o.url));
        if o.source == "GamerPower"
            && o.id.starts_with("epic:")
            && epic_store_page(&link)
            && o.ends
                .as_deref()
                .and_then(sites::parse_iso_utc)
                .is_some_and(|end| end <= now())
        {
            if in_play(o.status) {
                o.status = Status::Failed;
                o.signin_site = None;
            }
            continue;
        }
        if retry_pending(&state.runner_retries, &link).is_some() {
            continue;
        }
        let row = runner.get(&link);
        if o.id.starts_with("unity:") && unity_weekly_link(unity_offer_link(o)) {
            if state.unity_selection.as_ref().is_some_and(|sale| !unity_is_current(sale, &link))
                && !matches!(o.status, Status::Owned | Status::Claimed)
            {
                unity_retire(o);
                continue;
            }
            // Returned by the store as an owned/claimed offer, or retired on a later sale read.
            if matches!(o.status, Status::Owned | Status::Claimed | Status::Lost) {
                continue;
            }
            if let Some(detail) = row.and_then(unity_billing_row) {
                o.detail = detail.to_owned();
                o.status = if o.notified_at.is_some() {
                    Status::Notified
                } else {
                    Status::NeedsYou
                };
                o.signin_site = None;
                continue;
            }
            // On rollover, keep the proven account-level stop until the new coupon has its
            // own result. A non-billing result follows the existing owner-list rules below.
            if row.is_none()
                && matches!(o.status, Status::NeedsYou | Status::Notified)
                && unity_billing_detail(&o.detail).is_some()
            {
                continue;
            }
        }
        let retrying = o.status == Status::Failed
            && row.is_some_and(|r| r.status == Status::Failed && r.retry_at.is_some());
        // An Epic order closed before such stops reached the owner comes back while it runs. An
        // offer closed at an account step stays closed: listed offers carry no end time to tell an
        // ended giveaway, and the next job that meets the same account step lists a new offer.
        let epic_stop = o.status == Status::Failed
            && epic_store_page(o.claim_url.as_deref().unwrap_or(&o.url))
            && owner_step(o, row);
        if !(retrying
            || epic_stop
            || matches!(
                o.status,
                Status::NeedsYou | Status::Notified | Status::Tracking
            ))
            || !o.keys.is_empty()
        {
            continue;
        }
        if let Some(store) = o.id.strip_prefix("signin:") {
            o.signin_site = Some(store.to_string());
            o.status = Status::Tracking;
            continue;
        }
        let status = if owner_step(o, row) {
            if matches!(o.status, Status::Tracking | Status::Failed) {
                Status::NeedsYou
            } else {
                o.status
            }
        } else if revisited(o, &link, row) {
            Status::Tracking
        } else {
            Status::Failed
        };
        o.signin_site = row
            .and_then(|r| r.signin.clone())
            .filter(|_| status == Status::Tracking);
        if status != o.status {
            o.status = status;
            println!("{}: {:?} {}", o.id, o.status, o.title);
        }
    }
}

/// A switched-off site keeps its offers and runner rows, but leaves the owner's to-do list. When
/// switched on again, the saved runner row can put the offer back on that list.
fn sort_owner_list_with_sites(
    state: &mut State,
    runner: &HashMap<String, TaskbotResult>,
    sites: &settings::Sites,
) {
    mask_retired_unity_rows(state, runner);
    let offers = std::mem::take(&mut state.offers);
    let (enabled, mut disabled): (Vec<_>, Vec<_>) = offers
        .into_iter()
        .partition(|o| sites.allows(o.claim_url.as_deref().unwrap_or(&o.url)));
    state.offers = enabled;
    sort_owner_list(state, runner);
    for o in &mut state.offers {
        if let Some(paused) = state.paused_offers.remove(&o.id) {
            let row = runner.get(&runner_key(o.claim_url.as_deref().unwrap_or(&o.url)));
            if row.is_some_and(|row| paused.runner_at.is_some_and(|at| row.at > at)) {
                continue;
            }
            if o.status == Status::Tracking
                || (o.status == Status::Failed
                    && row.is_some_and(|row| row.status == Status::NeedsYou))
            {
                o.status = paused.status;
                o.signin_site = paused.signin_site;
            }
        }
    }
    for o in &mut disabled {
        if matches!(
            o.status,
            Status::NeedsYou | Status::Notified | Status::Tracking
        ) {
            state
                .paused_offers
                .entry(o.id.clone())
                .or_insert(PausedOffer {
                    status: o.status,
                    signin_site: o.signin_site.clone(),
                    runner_at: Some(
                        runner
                            .get(&runner_key(o.claim_url.as_deref().unwrap_or(&o.url)))
                            .map_or(0, |row| row.at),
                    ),
                });
            o.status = Status::Tracking;
            o.signin_site = None;
        }
    }
    state.offers.extend(disabled);
}

/// Offers still in play: waiting, tracked, or an entered raffle before its draw.
fn in_play(status: Status) -> bool {
    matches!(
        status,
        Status::NeedsYou | Status::Notified | Status::Tracking | Status::Entered
    )
}

/// Keeps the newest `keep` offers, dropping settled ones first: an offer still in play, or whose
/// giveaway its site's list still runs, leaves only once neither holds. A dropped page stays in
/// `seen_threads`, so a running giveaway dropped here could never be listed or retried again.
fn keep_recent(offers: &mut Vec<Offer>, keep: usize, running: &BTreeMap<String, RunningList>) {
    let running: HashSet<String> = running
        .values()
        .flat_map(|list| &list.pages)
        .filter_map(|page| giveaways::page_of(page))
        .collect();
    let held = |o: &Offer| {
        in_play(o.status)
            || o.id.starts_with(UNITY_EXPIRED_PREFIX)
            || giveaways::page_of(o.claim_url.as_deref().unwrap_or(&o.url))
                .is_some_and(|page| running.contains(&page))
    };
    offers.sort_by_key(|o| std::cmp::Reverse(o.first_seen));
    let mut room = keep.saturating_sub(offers.iter().filter(|o| held(o)).count());
    offers.retain(|o| {
        if held(o) {
            return true;
        }
        let keep = room > 0;
        room = room.saturating_sub(1);
        keep
    });
}

/// The state as schema-4 pqpsteam and taskbot read it: a `tracking` offer goes back to
/// `needs_you`, schema 4's status for an offer waiting on the runner or the owner; every other
/// field, keys included, stays as it is.
fn downgrade_state(raw: &str) -> Result<String> {
    let mut state: serde_json::Value = serde_json::from_str(raw)?;
    for offer in state["offers"]
        .as_array_mut()
        .context("the state has no offers")?
    {
        if offer["status"] == "tracking" {
            offer["status"] = "needs_you".into();
        }
    }
    state["schema_version"] = 4.into();
    Ok(serde_json::to_string_pretty(&state)?)
}

/// A link as the runner and the state may both write it: no fragment, no trailing slash.
fn normalize_url(url: &str) -> String {
    match reqwest::Url::parse(url.trim()) {
        Ok(mut u) => {
            u.set_fragment(None);
            u.as_str().trim_end_matches('/').to_string()
        }
        Err(_) => url.trim().trim_end_matches('/').to_string(),
    }
}

/// The key a runner row and an offer share: a runner giveaway page in its listed form (no `www.`,
/// no query, SweepWidget's `/c/` as `/view/`), any other link normalized.
fn runner_key(url: &str) -> String {
    if let Some(slug) = epic_product_slug(url) {
        return format!("https://store.epicgames.com/en-US/p/{slug}");
    }
    giveaways::page_of(url).map_or_else(|| normalize_url(url), |page| normalize_url(&page))
}

/// What a Fanatical giveaway with no order yet waits on. The free checkout is asked for only after
/// the product read confirmed it free; a failed read keeps its own reason.
fn fanatical_unordered(
    product: std::result::Result<serde_json::Value, String>,
    owned: &HashSet<u64>,
    now: u64,
    url: &str,
) -> (Status, String) {
    match product {
        Err(why) => (Status::NeedsYou, why),
        Ok(doc) => {
            let class = sites::parse_fanatical_product(&doc, owned, now, url.to_string());
            if class.status == Status::NeedsYou {
                (
                    Status::NeedsYou,
                    "Fanatical 무료 결제(장바구니)는 직접 · 주문이 끝나면 키를 Steam에 자동 등록"
                        .into(),
                )
            } else {
                (class.status, class.detail)
            }
        }
    }
}

/// A giveaway from a runner site's own list, under `title`.
fn listed(g: giveaways::Giveaway, title: String) -> Found {
    let (url, claim_url, licenses) = match (g.license_appid, g.appid) {
        (_, Some(appid)) if g.id.starts_with("keyjoker:") => (
            format!("https://store.steampowered.com/app/{appid}/"),
            Some(g.url.clone()),
            Vec::new(),
        ),
        (Some(appid), _) => (
            format!("https://store.steampowered.com/app/{appid}/"),
            None,
            vec![format!("a/{appid}")],
        ),
        (None, _) => (g.url.clone(), Some(g.url), Vec::new()),
    };
    Found {
        id: g.id.clone(),
        source: g.source,
        title,
        url,
        claim_url,
        ends: None,
        licenses,
        keys: Vec::new(),
        offer_type: String::new(),
        description: String::new(),
        instructions: String::new(),
        text: g.text,
        from_giveaway_list: true,
        pre_status: None,
        dungeonloot_claim: false,
        origin: Origin::Thread(g.id),
    }
}

fn listed_checked(
    g: giveaways::Giveaway,
    title: String,
    http: &reqwest::blocking::Client,
    cache: &mut sites::SteamCache,
    owned: &HashSet<u64>,
) -> Found {
    let appid = g.appid.or(g.license_appid);
    let mut found = listed(g, title.clone());
    if let PaidDlcCheck::NotFree(detail) = paid_unowned_dlc_check(http, cache, owned, appid, &title)
    {
        found.pre_status = Some((Status::NotFree, detail));
    }
    found
}

/// False while a page it needed could not be read, so a later run migrates again; only a page gone
/// for good (404, 410) does not hold the migration open.
fn migrate_givee_promos(
    state: &mut State,
    mut fetch: impl FnMut(&str) -> Result<String>,
    errors: &mut Vec<String>,
) -> bool {
    let mut done = true;
    let mut pages = None;
    for offer in &mut state.offers {
        if !offer.licenses.is_empty()
            || !offer.keys.is_empty()
            || !matches!(
                offer.status,
                Status::Tracking | Status::Failed | Status::NeedsYou | Status::Notified
            )
        {
            continue;
        }
        let Some(page) = giveaways::page_of(offer.claim_url.as_deref().unwrap_or(&offer.url))
            .filter(|page| page.starts_with("https://givee.club/en/event/"))
        else {
            continue;
        };
        let confirmed = match &pages {
            Some(pages) => pages,
            None => match fetch_migration_page(&mut fetch, "https://givee.club/en") {
                Ok(html) => pages.insert(giveaways::givee_promo_pages(&html)),
                Err(e) => {
                    errors.push(format!("Givee.Club: {e:#}"));
                    return gone(&e);
                }
            },
        };
        if !confirmed.contains(&page) {
            continue;
        }
        match giveaways::givee_promo_license(&page, |url| fetch_migration_page(&mut fetch, url)) {
            Ok(Some(appid)) => {
                offer.url = format!("https://store.steampowered.com/app/{appid}/");
                offer.claim_url = None;
                offer.licenses = vec![format!("a/{appid}")];
                offer.signin_site = None;
                offer.status = Status::Tracking;
                offer.detail = HELD_DETAIL.into();
                state.held.entry(offer.id.clone()).or_default().licenses = true;
            }
            Ok(None) => {}
            Err(e) => {
                done &= gone(&e);
                errors.push(format!("{}: {e:#}", offer.id));
            }
        }
    }
    done
}

fn migrate_giveawaysu_promos(
    state: &mut State,
    http: &reqwest::blocking::Client,
    cache: &mut sites::SteamCache,
    owned: &HashSet<u64>,
    mut fetch: impl FnMut(&str) -> Result<String>,
    errors: &mut Vec<String>,
) -> bool {
    let candidate = |offer: &Offer| {
        offer.id.starts_with("giveawaysu:")
            && matches!(
                offer.status,
                Status::Tracking | Status::Failed | Status::NeedsYou | Status::Notified
            )
    };
    if !state.offers.iter().any(candidate) {
        return true;
    }
    let html = match fetch_migration_page(&mut fetch, "https://giveaway.su/") {
        Ok(html) => html,
        Err(e) => {
            errors.push(format!("GiveAway.su: {e:#}"));
            return gone(&e);
        }
    };
    let cards: HashMap<String, Option<u64>> = giveaways::giveawaysu_giveaways(&html)
        .into_iter()
        .map(|giveaway| (giveaway.id, giveaway.appid))
        .collect();
    let mut done = true;
    for offer in &mut state.offers {
        if !candidate(offer) {
            continue;
        }
        let Some(appid) = cards.get(&offer.id).copied() else {
            continue;
        };
        if let PaidDlcCheck::NotFree(detail) =
            paid_unowned_dlc_check(http, cache, owned, appid, &offer.title)
        {
            offer.status = Status::NotFree;
            offer.detail = detail;
            offer.signin_site = None;
            continue;
        }
        if !offer.licenses.is_empty() || !offer.keys.is_empty() {
            continue;
        }
        let Some(page) = giveaways::page_of(offer.claim_url.as_deref().unwrap_or(&offer.url))
            .filter(|page| page.starts_with("https://giveaway.su/giveaway/view/"))
        else {
            continue;
        };
        let license = match giveaways::giveawaysu_promo_license(&offer.id, &page, |url| {
            fetch_migration_page(&mut fetch, url)
        }) {
            Ok(appid) => appid,
            Err(e) => {
                done &= gone(&e);
                errors.push(format!("{}: {e:#}", offer.id));
                continue;
            }
        };
        if let Some(appid) = license {
            offer.url = format!("https://store.steampowered.com/app/{appid}/");
            offer.claim_url = None;
            offer.licenses = vec![format!("a/{appid}")];
            offer.signin_site = None;
            offer.status = Status::Tracking;
            offer.detail = HELD_DETAIL.into();
            state.held.entry(offer.id.clone()).or_default().licenses = true;
        }
    }
    done
}

fn gone(e: &anyhow::Error) -> bool {
    let status = e
        .downcast_ref::<wreq::Error>()
        .and_then(wreq::Error::status)
        .or_else(|| {
            e.downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
        });
    status.is_some_and(|status| matches!(status.as_u16(), 404 | 410))
}

fn transient(e: &anyhow::Error) -> bool {
    let wreq_transient = e.downcast_ref::<wreq::Error>().is_some_and(|error| {
        error.is_timeout()
            || error.is_connect()
            || error
                .status()
                .is_some_and(|status| status.is_server_error() || status.as_u16() == 429)
    });
    let reqwest_transient = e.downcast_ref::<reqwest::Error>().is_some_and(|error| {
        error.is_timeout()
            || error.is_connect()
            || error
                .status()
                .is_some_and(|status| status.is_server_error() || status.as_u16() == 429)
    });
    wreq_transient || reqwest_transient
}

fn fetch_migration_page(
    mut fetch: impl FnMut(&str) -> Result<String>,
    url: &str,
) -> Result<String> {
    match fetch(url) {
        Err(e) if transient(&e) => fetch(url),
        result => result,
    }
}

/// Schema v4: classifies every waiting Alienware Arena giveaway again, since they were listed as
/// blocked from Oracle behind a reCAPTCHA. A notified one stays notified while it still waits.
fn reclassify_awa_giveaways(
    state: &mut State,
    http: &reqwest::blocking::Client,
    cache: &mut sites::SteamCache,
    owned: &HashSet<u64>,
    gp_by_id: &HashMap<String, &GamerPower>,
    now: u64,
) {
    for o in state.offers.iter_mut().filter(|o| {
        matches!(o.status, Status::NeedsYou | Status::Notified)
            && sites::is_awa_giveaway(o.claim_url.as_deref().unwrap_or(&o.url))
    }) {
        let (offer_type, desc, inst) = gp_by_id.get(&o.id).map_or(("", "", ""), |g| {
            (
                g.offer_type.as_str(),
                g.description.as_str(),
                g.instructions.as_str(),
            )
        });
        let class = sites::classify_external_offer(
            http,
            cache,
            owned,
            &o.title,
            &o.url,
            o.claim_url.as_deref(),
            desc,
            inst,
            offer_type,
            now,
        );
        if !(class.status == Status::NeedsYou && o.status == Status::Notified) {
            o.status = class.status;
        }
        o.detail = class.detail;
        if class.claim_url.is_some() {
            o.claim_url = class.claim_url;
        }
    }
}

/// Schema v4: a waiting offer on a page no runner can finish gets the refusal `queue_runner_pages`
/// now records for it, so it leaves the runner's queue and the to-do list.
fn settle_unfinishable_runner_pages(state: &mut State) {
    for o in state.offers.iter_mut() {
        if !matches!(
            o.status,
            Status::NeedsYou | Status::Notified | Status::Tracking
        ) || !o.keys.is_empty()
            || state.held.contains_key(&o.id)
        {
            continue;
        }
        let link = o.claim_url.as_deref().unwrap_or(&o.url);
        if let Some((status, why)) = giveaways::unfinishable(link) {
            o.status = status;
            o.detail = why.into();
            o.signin_site = None;
            let link = runner_key(link);
            state
                .runner_retries
                .retain(|url, _| runner_key(url) != link);
        }
    }
}

const RETRY_RUNNER_SITES: [&str; 5] = ["keyhub", "opquests", "giveawaysu", "givee", "gamesforfarm"];

fn retryable_runner_offer(offer: &Offer) -> bool {
    offer.status == Status::Failed && offer.keys.is_empty() && offer.licenses.is_empty()
}

/// Gives each failed runner offer still running on its site one more visit, once: only a pass that
/// read every needed list makes the retries, and that pass completes the migration.
fn migrate_failed_runner_offers(
    state: &mut State,
    mut fetch: impl FnMut(&str) -> Result<String>,
    errors: &mut Vec<String>,
    now: u64,
) -> bool {
    let needed: BTreeSet<&str> = state
        .offers
        .iter()
        .filter(|o| retryable_runner_offer(o))
        .filter_map(|o| giveaways::page_of(o.claim_url.as_deref().unwrap_or(&o.url)))
        .filter_map(|page| giveaways::list_key(&page))
        .filter(|key| RETRY_RUNNER_SITES.contains(key))
        .collect();
    let mut running = BTreeSet::new();
    let mut complete = true;
    for key in needed {
        let url = giveaways::list_url(key).unwrap();
        match fetch(url) {
            Ok(page) => match giveaways::running_urls(key, &page) {
                Some(urls) => running.extend(urls),
                None => {
                    complete = false;
                    errors.push(format!(
                        "{}: the giveaway list did not parse",
                        giveaways::list_source(key).unwrap()
                    ));
                }
            },
            Err(e) => {
                complete = false;
                errors.push(format!("{}: {e:#}", giveaways::list_source(key).unwrap()));
            }
        }
    }
    if complete {
        retry_failed_runner_offers(state, &running, now);
    }
    complete
}

fn retry_failed_runner_offers(state: &mut State, running: &BTreeSet<String>, now: u64) {
    for offer in state
        .offers
        .iter_mut()
        .filter(|o| retryable_runner_offer(o))
    {
        let link = offer.claim_url.as_deref().unwrap_or(&offer.url);
        let Some(page) = giveaways::page_of(link) else {
            continue;
        };
        if !running.contains(&page) {
            continue;
        }
        // The runner works on the list's own page form (no `www.`, no query).
        offer.claim_url = Some(page.clone());
        state.runner_retries.insert(page, now);
        offer.status = Status::Tracking;
        offer.detail.clear();
        offer.signin_site = None;
        state.seen_threads.remove(&offer.id);
        if let Some(thread) = offer.id.strip_prefix("keylol:") {
            state.seen_threads.remove(thread);
        }
    }
}

/// The one way into the browser runner. An announcement whose link is a runner page goes on as
/// needs_you only when `giveaways::for_runner` takes it, and only once: a page already recorded,
/// or announced earlier in this run, is dropped and its announcement remembered as read. A refused
/// page is recorded with the refusal. The Steam links beside a runner page name its prize and are
/// never claimed. A page of a site switched off in `sites` is dropped and its announcement
/// remembered as read.
fn queue_runner_pages(state: &mut State, found: Vec<Found>, sites: &settings::Sites) -> Vec<Found> {
    let mut linked: HashSet<String> = state
        .offers
        .iter()
        .map(|o| runner_key(o.claim_url.as_deref().unwrap_or(&o.url)))
        .collect();
    let mut out = Vec::new();
    for mut f in found {
        let link = f.claim_url.as_deref().unwrap_or(&f.url);
        let page = giveaways::page_of(link);
        if !sites.allows(page.as_deref().unwrap_or(link)) {
            println!("{}: its site is switched off in the settings", f.id);
            state.seen_threads.insert(match f.origin {
                Origin::Thread(read) | Origin::Post(read) => read,
                Origin::Listing => f.id,
            });
            continue;
        }
        let Some(page) = page else {
            out.push(f);
            continue;
        };
        f.licenses.clear();
        match giveaways::for_runner(
            &page,
            &f.title,
            &f.text,
            &f.offer_type,
            f.from_giveaway_list,
        ) {
            Err((status, why)) => {
                if f.keys.is_empty() {
                    f.pre_status = Some((status, why.into()));
                }
            }
            Ok(()) if !linked.insert(runner_key(&page)) => {
                println!("{}: {page} already listed", f.id);
                state.seen_threads.insert(match f.origin {
                    Origin::Thread(read) | Origin::Post(read) => read,
                    Origin::Listing => f.id,
                });
                continue;
            }
            Ok(()) => {}
        }
        f.claim_url = Some(page);
        out.push(f);
    }
    out
}

const HIDDEN: &str = "•••••";
static JWT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)?").unwrap()
});
static LABELLED_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\bbearer\s+|(?:token|secret|password|passwd|session|cookie|auth|api_?key)\s*[:=]\s*)[^\s,;&]+").unwrap()
});
static KEY_SHAPED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Z0-9]{4,6}(?:-[A-Z0-9]{4,6}){2,4}\b").unwrap());
static LONG_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9+=]{20,}").unwrap());

/// Text from outside with anything key- or token-shaped hidden.
pub(crate) fn redact(text: &str) -> String {
    let text = JWT.replace_all(text, HIDDEN);
    let text =
        LABELLED_SECRET.replace_all(&text, |c: &regex::Captures| format!("{}{HIDDEN}", &c[1]));
    let text = KEY_SHAPED.replace_all(&text, HIDDEN);
    LONG_RUN
        .replace_all(&text, |c: &regex::Captures| {
            let run = &c[0];
            let digits = run.chars().filter(char::is_ascii_digit).count();
            let letters = run.chars().filter(char::is_ascii_alphabetic).count();
            if digits >= 2 && letters >= 2 {
                HIDDEN.to_string()
            } else {
                run.to_string()
            }
        })
        .into_owned()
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
    cookies: PathBuf,
    taskbot_results: PathBuf,
    steamgifts_snapshot: PathBuf,
    quasarzone_snapshot: PathBuf,
    steamgifts_stdin: bool,
    steam_groups: PathBuf,
    settings: PathBuf,
    owner_keys_dir: PathBuf,
    command: Command,
}

enum Command {
    Hunt,
    /// Prints the Quasarzone snapshot records without contacting ASF or changing state.
    QuasarzoneSnapshot,
    /// Prints the finished-giveaway curator sweep without contacting ASF or changing state.
    ClassifyCurators,
    AliExpressDaily,
    /// Consumes only the SteamGifts orphan-key snapshot, for the dedicated near-real-time timer.
    SteamGiftsKeys,
    ImportFgc(PathBuf),
    EpicLogin,
    /// Claims the free offer on one Epic store page, such as a free-to-play game.
    EpicClaim(String),
    /// Writes the state as schema-4 binaries read it to this path, for a rollback.
    DowngradeState(PathBuf),
}

fn parse_args_from<I, S>(iter: I) -> Result<Args>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut args = Args {
        state: PathBuf::from("/var/lib/pqpsteam/state.json"),
        asf_config: PathBuf::from("/opt/asf/config/ASF.json"),
        ipc: "http://127.0.0.1:1242".into(),
        bot: "main".into(),
        discord_webhook_file: None,
        accounts_file: None,
        notify_discord: false,
        dry_run: false,
        cookies: PathBuf::from("/etc/pqpsteam/cookies"),
        taskbot_results: PathBuf::from("/var/lib/taskbot/results.json"),
        steamgifts_snapshot: PathBuf::from(steamgifts::DEFAULT_SNAPSHOT),
        quasarzone_snapshot: PathBuf::from("/var/lib/taskbot/quasarzone-snapshot.json"),
        steamgifts_stdin: false,
        steam_groups: PathBuf::from("/var/lib/taskbot/steam-groups.json"),
        settings: PathBuf::from(settings::PATH),
        owner_keys_dir: PathBuf::from("/var/lib/pqpsteam-owner-keys"),
        command: Command::Hunt,
    };
    let mut it = iter.into_iter().map(Into::into);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--state" => args.state = it.next().context("--state needs a path")?.into(),
            "--asf-config" => {
                args.asf_config = it.next().context("--asf-config needs a path")?.into()
            }
            "--ipc" => args.ipc = it.next().context("--ipc needs a URL")?,
            "--bot" => args.bot = it.next().context("--bot needs a name")?,
            "--discord-webhook-file" => {
                args.discord_webhook_file = Some(
                    it.next()
                        .context("--discord-webhook-file needs a path")?
                        .into(),
                )
            }
            "--accounts-file" => {
                args.accounts_file = Some(it.next().context("--accounts-file needs a path")?.into())
            }
            "--notify-discord" => args.notify_discord = true,
            "--dry-run" => args.dry_run = true,
            "quasarzone-snapshot" => args.command = Command::QuasarzoneSnapshot,
            "classify-curators" => args.command = Command::ClassifyCurators,
            "--import-fgc" => {
                args.command =
                    Command::ImportFgc(it.next().context("--import-fgc needs a path")?.into())
            }
            "--cookies" => args.cookies = it.next().context("--cookies needs a directory")?.into(),
            "--taskbot-results" => {
                args.taskbot_results = it.next().context("--taskbot-results needs a path")?.into()
            }
            "--steamgifts-snapshot" => {
                args.steamgifts_snapshot = it
                    .next()
                    .context("--steamgifts-snapshot needs a path")?
                    .into()
            }
            "--quasarzone-snapshot" => {
                args.quasarzone_snapshot = it
                    .next()
                    .context("--quasarzone-snapshot needs a path")?
                    .into()
            }
            "--steamgifts-stdin" => args.steamgifts_stdin = true,
            "steamgifts-keys" => args.command = Command::SteamGiftsKeys,
            "--steam-groups" => {
                args.steam_groups = it.next().context("--steam-groups needs a path")?.into()
            }
            "--settings" => args.settings = it.next().context("--settings needs a path")?.into(),
            "--owner-keys-dir" => {
                args.owner_keys_dir = it.next().context("--owner-keys-dir needs a path")?.into()
            }
            "aliexpress-daily" => args.command = Command::AliExpressDaily,
            "epic-login" => args.command = Command::EpicLogin,
            "epic-claim" => {
                args.command =
                    Command::EpicClaim(it.next().context("epic-claim needs a store page slug")?)
            }
            "downgrade-state" => {
                args.command = Command::DowngradeState(
                    it.next()
                        .context("downgrade-state needs an output path")?
                        .into(),
                )
            }
            other => bail!("unknown argument {other}"),
        }
    }
    Ok(args)
}

fn parse_args() -> Result<Args> {
    parse_args_from(std::env::args().skip(1))
}

fn derive_aliexpress_signin_cause(detail: &str) -> SigninCause {
    let reason = detail
        .strip_prefix("AliExpress 응답 '")
        .and_then(|rest| rest.split_once("' · "))
        .map(|(raw, _)| raw)
        .unwrap_or(detail);
    stores::classify_mtop_ret(reason.split(','))
}

fn migrate_aliexpress_signin_cause(state: &mut State) {
    for offer in &mut state.offers {
        if offer.id == ALIEXPRESS_CHECK && offer.signin_cause.is_none() {
            offer.signin_cause = Some(derive_aliexpress_signin_cause(&offer.detail));
        }
    }
}

fn load_state(path: &Path) -> Result<State> {
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            let mut state: State = serde_json::from_str(&raw)?;
            migrate_aliexpress_signin_cause(&mut state);
            Ok(state)
        }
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

fn run_aliexpress_daily(args: Args) -> Result<()> {
    let settings = settings::Settings::load(&args.settings);
    if !settings.enabled || !settings.stores.aliexpress {
        println!("AliExpress daily pass disabled in settings");
        return Ok(());
    }
    let mut state = load_state(&args.state)?;
    if aliexpress_waits(&state, &args.cookies) {
        println!("AliExpress: waiting for the owner to clear the check and push the jar again");
        return Ok(());
    }
    reask_aliexpress(&mut state);
    let done = settled(&state);
    let run = stores::aliexpress(&args.cookies, &done, &|| !args.dry_run);
    for error in &run.errors {
        eprintln!("{error}");
    }
    state
        .last_errors
        .retain(|error| !error.starts_with("AliExpress:"));
    state.last_errors.extend(run.errors);
    for offer in run.offers {
        record(&mut state, offer);
    }
    if !args.dry_run {
        save_state(&args.state, &state)?;
    }
    Ok(())
}

fn publish_owner_keys(
    dir: &Path,
    stash: &key_stash::Stash,
    vault: &KeyVault,
    steamgifts_vault: &steamgifts::Vault,
    offers: &[Offer],
    ledger: &owner_keys::Ledger,
) -> Result<()> {
    let mut items = stash.owner_keys();
    items.extend(vault.owner_keys());
    items.extend(steamgifts_vault.owner_keys(offers));
    let mut seen = BTreeSet::new();
    items.retain(|item| {
        let hash = key_id(&item.key);
        !ledger.used_hashes.contains(&hash) && seen.insert(hash)
    });
    items.sort_by(|a, b| {
        b.stashed_at
            .cmp(&a.stashed_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    owner_keys::publish(dir, items, ledger.states())
}

/// Applies the owner's requests from avr. avr writes each request as its own file and removes it
/// only after the published view reports it done; this side only reads those files and keeps its
/// own ledger, so neither side ever rewrites the other's file.
fn apply_owner_key_commands(
    state_dir: &Path,
    owner_dir: &Path,
    state_path: &Path,
    runner_dir: &Path,
) -> Result<()> {
    use owner_keys::{CommandKind, CommandState};
    let commands = owner_keys::read_commands(owner_dir)?;
    let mut ledger = owner_keys::Ledger::load(owner_dir)?;
    let mut stash = key_stash::Stash::load(&state_dir.join(key_stash::FILE))?;
    let mut vault = KeyVault::load(&state_dir.join(REVEALED_KEYS_FILE))?;
    let mut steamgifts_vault = steamgifts::Vault::load(&state_dir.join(steamgifts::KEYS_FILE))?;
    let live: BTreeSet<String> = commands.iter().map(|command| command.id.clone()).collect();
    ledger.commands.retain(|id, _| live.contains(id));
    for command in commands {
        if ledger.commands.contains_key(&command.id) {
            continue;
        }
        let hashes = match command.kind {
            CommandKind::Used => {
                let mut hashes = stash.keys_ids_for_used(&command.ids);
                hashes.extend(vault.owner_used_hashes(&command.ids));
                hashes.extend(steamgifts_vault.owner_used_hashes(&command.ids));
                hashes
            }
            CommandKind::Giveaway => BTreeSet::new(),
        };
        ledger.used_hashes.extend(hashes.iter().cloned());
        ledger.commands.insert(
            command.id,
            owner_keys::LedgerEntry {
                kind: command.kind,
                ids: command.ids,
                hashes,
                state: CommandState::Pending,
            },
        );
    }
    ledger.save(owner_dir)?;
    let requested: BTreeSet<String> = ledger
        .commands
        .values()
        .filter(|entry| entry.kind == CommandKind::Giveaway && entry.state == CommandState::Pending)
        .flat_map(|entry| entry.ids.iter().cloned())
        .collect();
    stash.request_giveaways(&requested)?;
    stash.apply_owner_used(&ledger.used_hashes, runner_dir)?;
    vault.apply_owner_used(&ledger.used_hashes)?;
    steamgifts_vault.apply_owner_used(&ledger.used_hashes)?;
    for entry in ledger.commands.values_mut() {
        let settled = match entry.kind {
            CommandKind::Giveaway => true,
            CommandKind::Used => entry.hashes.iter().all(|hash| {
                !stash.has(hash) && !vault.has_hash(hash) && !steamgifts_vault.has_hash(hash)
            }),
        };
        if settled {
            entry.state = CommandState::Done;
        }
    }
    ledger.save(owner_dir)?;
    let offers = load_state(state_path)
        .map(|state| state.offers)
        .unwrap_or_default();
    publish_owner_keys(
        owner_dir,
        &stash,
        &vault,
        &steamgifts_vault,
        &offers,
        &ledger,
    )
}

fn main() -> Result<()> {
    let args = parse_args()?;
    if matches!(&args.command, Command::QuasarzoneSnapshot) {
        let limits = settings::Settings::load(&args.settings).limits;
        let found = scan_quasarzone_snapshot(
            &args.quasarzone_snapshot,
            &BTreeSet::new(),
            limits.max_threads_per_run,
        )?;
        let records: Vec<_> = found
            .into_iter()
            .map(|found| {
                let thread = match &found.origin {
                    Origin::Post(thread) => thread.clone(),
                    _ => String::new(),
                };
                serde_json::json!({
                    "id": found.id,
                    "source": found.source,
                    "title": found.title,
                    "url": found.url,
                    "claim_url": found.claim_url,
                    "licenses": found.licenses,
                    "keys": found.keys,
                    "text": found.text,
                    "seen_thread": thread,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&records)?);
        return Ok(());
    }
    if matches!(&args.command, Command::ClassifyCurators) {
        let state = load_state(&args.state)?;
        let runner = runner_rows(&args.taskbot_results)?.unwrap_or_default();
        let classification = cleanup::classify_curator_file(
            &args.steam_groups,
            &args.taskbot_results,
            &state,
            &runner,
            now(),
        )?;
        println!(
            "{}",
            serde_json::json!({
                "counts": classification.counts(),
                "unknown_running": classification.unknown_running,
                "sweep_block_reason": classification.sweep_blocked,
                "unknown_running_records": classification.unknown_running_records,
                "curators": classification.curators,
            })
        );
        return Ok(());
    }
    let state_dir = args
        .state
        .parent()
        .context("--state needs a parent directory")?;
    if !args.dry_run {
        if key_stash::migrate_legacy_jobs(state_dir, Path::new(key_stash::RUNNER_DIR))? {
            println!(
                "migrated legacy SteamGifts key jobs; outstanding creates require reconciliation"
            );
        }
        apply_owner_key_commands(
            state_dir,
            &args.owner_keys_dir,
            &args.state,
            Path::new(key_stash::RUNNER_DIR),
        )?;
    }
    match &args.command {
        Command::Hunt => {}
        Command::QuasarzoneSnapshot | Command::ClassifyCurators => unreachable!(),
        Command::AliExpressDaily => return run_aliexpress_daily(args),
        Command::SteamGiftsKeys => {
            let settings = settings::Settings::load(&args.settings);
            if !settings.enabled {
                println!("disabled in settings");
                return Ok(());
            }
            let mut state = load_state(&args.state)?;
            let asf = Asf::from_config(&args.asf_config, args.ipc.clone(), args.bot.clone())?;
            let mut vault = steamgifts::Vault::load(&state_dir.join(steamgifts::KEYS_FILE))?;
            let mut keys_left = if settings.stores.steam_keys {
                settings.limits.max_keys_per_run
            } else {
                0
            };
            let mut key_rate_limited = false;
            let report = if args.steamgifts_stdin {
                steamgifts::consume_stdin(
                    &asf,
                    &mut state,
                    &args.state,
                    &mut vault,
                    &mut keys_left,
                    &mut key_rate_limited,
                    args.dry_run,
                )?
            } else {
                steamgifts::consume(
                    &args.steamgifts_snapshot,
                    &asf,
                    &mut state,
                    &args.state,
                    &mut vault,
                    &mut keys_left,
                    &mut key_rate_limited,
                    args.dry_run,
                )?
            };
            if !args.dry_run {
                save_state(&args.state, &state)?;
                let stash = key_stash::Stash::load(&state_dir.join(key_stash::FILE))?;
                let revealed = KeyVault::load(&state_dir.join(REVEALED_KEYS_FILE))?;
                let ledger = owner_keys::Ledger::load(&args.owner_keys_dir)?;
                publish_owner_keys(
                    &args.owner_keys_dir,
                    &stash,
                    &revealed,
                    &vault,
                    &state.offers,
                    &ledger,
                )?;
            }
            println!(
                "SteamGifts orphan keys: {} comments, {} changed, {} queued, {} attempted{}",
                report.comments,
                report.changed,
                report.queued,
                report.attempted,
                if report.rate_limited {
                    " (rate limited)"
                } else {
                    ""
                }
            );
            return Ok(());
        }
        Command::DowngradeState(out) => {
            let raw = std::fs::read_to_string(&args.state)
                .with_context(|| format!("reading {}", args.state.display()))?;
            return std::fs::write(out, downgrade_state(&raw)?)
                .with_context(|| format!("writing {}", out.display()));
        }
        Command::EpicLogin => {
            return epic::Epic::new()?.login(&state_dir.join(epic::DEVICE_AUTH_FILE));
        }
        Command::EpicClaim(slug) => {
            let mut state = load_state(&args.state)?;
            let offer =
                epic::claim_page(&state_dir.join(epic::DEVICE_AUTH_FILE), slug, args.dry_run)?;
            record(&mut state, offer);
            if !args.dry_run {
                save_state(&args.state, &state)?;
            }
            return Ok(());
        }
        Command::ImportFgc(db) => {
            let mut state = load_state(&args.state)?;
            let added = fgc::import(&mut state, db)?;
            println!("imported {added} row(s) from {}", db.display());
            if !args.dry_run {
                save_state(&args.state, &state)?;
            }
            return Ok(());
        }
    }
    let settings = settings::Settings::load(&args.settings);
    // Before any early exit: with a switch off, no job may wait for the runner.
    if !settings.stores.steam_keys && !args.dry_run {
        key_stash::withdraw_jobs(Path::new(key_stash::RUNNER_DIR))?;
    }
    if !settings.enabled {
        println!("disabled in settings");
        return Ok(());
    }
    let mut state = load_state(&args.state)?;
    state.stash = key_stash::Stash::load(&state_dir.join(key_stash::FILE))?;
    if settings.hunt_too_soon(state.last_run, now()) {
        println!(
            "hunt interval {} min in settings: not due yet",
            settings.hunt_interval_minutes
        );
        return Ok(());
    }
    let limits = settings.limits;
    let mut vault = KeyVault::load(&state_dir.join(REVEALED_KEYS_FILE))?;
    let mut steamgifts_vault = steamgifts::Vault::load(&state_dir.join(steamgifts::KEYS_FILE))?;
    let accounts = sites::load_accounts(args.accounts_file.as_deref())?;
    let asf = Asf::from_config(&args.asf_config, args.ipc.clone(), args.bot.clone())?;
    let http = net::home()
        .user_agent(UA)
        .timeout(Duration::from_secs(30))
        .default_headers({
            let mut h = reqwest::header::HeaderMap::new();
            h.insert(
                reqwest::header::ACCEPT_LANGUAGE,
                "ko-KR,ko;q=0.9,en;q=0.8".parse()?,
            );
            h
        })
        .build()?;
    let gamerpower_http = net::home()
        .user_agent(UA)
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let browser = net::Browser::new()?;
    let giveawaysu_session = stores::Session::load(&args.cookies, "giveawaysu")?;

    let mut owned = asf.owned_apps()?;
    let mut cache = sites::SteamCache::default();
    let run_now = now();
    prune_route_cache(&mut state.gamerpower_routes, run_now);
    let mut errors = Vec::new();
    let givee_migrated = state.schema_version >= CURRENT_SCHEMA_VERSION
        || migrate_givee_promos(&mut state, |url| browser.get(url, None), &mut errors);
    let giveawaysu_migrated = state.schema_version >= CURRENT_SCHEMA_VERSION
        || migrate_giveawaysu_promos(
            &mut state,
            &http,
            &mut cache,
            &owned,
            |url| match &giveawaysu_session {
                Some(session) => session.get(url),
                None => browser.get(url, None),
            },
            &mut errors,
        );
    if state.schema_version < 8 {
        settle_unfinishable_runner_pages(&mut state);
    }
    if state.schema_version < 9 {
        for offer in &mut state.offers {
            if offer.source == "Fanatical" && offer.status == Status::Owned {
                offer.status = Status::NeedsYou;
                offer.detail = "이미 보유 중 · 키 수령 확인".into();
            }
        }
    }
    if state.schema_version < 11 {
        settle_waiting_keyed_offers(&mut state, &vault);
    }
    let runner_retries_migrated = state.schema_version >= 8
        || migrate_failed_runner_offers(
            &mut state,
            |url| browser.get(url, None),
            &mut errors,
            run_now,
        );
    // A store switched off claims nothing; its offers are held (`hold_offer`) until it is on again.
    let mut licenses_left = if settings.stores.steam_licenses {
        limits.max_licenses_per_run
    } else {
        0
    };
    let mut keys_left = if settings.stores.steam_keys {
        limits.max_keys_per_run
    } else {
        0
    };
    let mut key_rate_limited = false;
    if let Err(e) = steamgifts::consume(
        &args.steamgifts_snapshot,
        &asf,
        &mut state,
        &args.state,
        &mut steamgifts_vault,
        &mut keys_left,
        &mut key_rate_limited,
        args.dry_run,
    ) {
        errors.push(format!("SteamGifts orphan keys: {e:#}"));
    }
    // Other kept keys follow; their stock is already spent.
    if let Err(e) = settle_kept_keys(
        &asf,
        &mut state,
        &mut vault,
        &mut keys_left,
        &mut key_rate_limited,
        args.dry_run,
    ) {
        errors.push(format!("보관한 키: {e:#}"));
    }
    let owned_now = owned.clone();
    let mut refused_bases = std::mem::take(&mut state.refused_f2p_bases);
    let held_claimed = if settings.stores.steam_licenses {
        claim_held_licenses(
            &mut state,
            &vault,
            &owned_now,
            &mut licenses_left,
            |wanted, left| {
                claim_licenses_smart(
                    &http,
                    &mut cache,
                    &asf,
                    &mut owned,
                    &mut refused_bases,
                    wanted,
                    left,
                    args.dry_run,
                )
            },
        )
    } else {
        Ok(())
    };
    state.refused_f2p_bases = refused_bases;
    if let Err(e) = held_claimed {
        errors.push(format!("Steam licenses held by the settings: {e:#}"));
    }
    let known: HashSet<String> = state.offers.iter().map(|o| o.id.clone()).collect();
    let mut found = Vec::new();

    let gp_list = match settings
        .sources
        .gamerpower
        .then(|| fetch_gamerpower_list(&http))
    {
        None => Vec::new(),
        Some(Ok(list)) => {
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
            let (gp_found, gp_errors) = gamerpower(
                &gamerpower_http,
                &list,
                &known,
                &state.seen_threads,
                &mut state.gamerpower_routes,
                GamerPowerPass {
                    now_unix: run_now,
                    max_threads: limits.max_threads_per_run,
                    epic_enabled: settings.stores.epic,
                },
            );
            found.extend(gp_found);
            errors.extend(gp_errors);
            list
        }
        Some(Err(e)) => {
            errors.push(format!("GamerPower: {e:#}"));
            Vec::new()
        }
    };
    let gp_by_id: HashMap<String, &GamerPower> = gp_list
        .iter()
        .map(|g| (format!("gamerpower:{}", g.id), g))
        .collect();

    if settings.sources.keylol {
        match keylol(&http, &state.seen_threads, limits.max_threads_per_run) {
            Ok(f) => found.extend(f),
            Err(e) => errors.push(format!("Keylol: {e:#}")),
        }
    }
    for board in BOARDS.iter().filter(|b| settings.sources.board(b.key)) {
        let scanned = if board.key == "quasarzone" {
            scan_quasarzone_snapshot(
                &args.quasarzone_snapshot,
                &state.seen_threads,
                limits.max_threads_per_run,
            )
        } else {
            board.scan(&browser, &state.seen_threads, limits.max_threads_per_run)
        };
        match scanned {
            Ok(f) => found.extend(f),
            Err(e) => {
                if board.key == "quasarzone" {
                    errors.push(format!("{e:#}"));
                } else {
                    errors.push(format!("{}: {e:#}", board.source));
                }
            }
        }
    }
    match settings
        .sources
        .dungeonloot
        .then(|| sites::scan_dungeonloot(&http, &known))
    {
        None => {}
        Some(Ok(list)) => {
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
                    text: String::new(),
                    from_giveaway_list: false,
                    pre_status,
                    dungeonloot_claim: d.stock_pct > 0,
                    origin: Origin::Listing,
                });
            }
        }
        Some(Err(e)) => errors.push(format!("DungeonLoot: {e:#}")),
    }
    match settings
        .sources
        .steam_specials
        .then(|| sites::fetch_steam_specials(&http, &known, &owned))
    {
        None => {}
        Some(Ok(list)) => {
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
                    text: String::new(),
                    from_giveaway_list: false,
                    pre_status: None,
                    dungeonloot_claim: false,
                    origin: Origin::Listing,
                });
            }
        }
        Some(Err(e)) => errors.push(format!("Steam Store: {e:#}")),
    }
    match settings.sources.indiegamebundles.then(|| {
        sites::scan_indiegamebundles(&http, &state.seen_threads, limits.max_threads_per_run)
    }) {
        None => {}
        Some(Ok(list)) => {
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
                    text: item.text,
                    from_giveaway_list: false,
                    pre_status: None,
                    dungeonloot_claim: false,
                    origin: Origin::Post(item.thread),
                });
            }
        }
        Some(Err(e)) => errors.push(format!("IndieGameBundles: {e:#}")),
    }
    match settings
        .sources
        .cheapshark
        .then(|| sites::fetch_cheapshark_free(&known, &owned))
    {
        None => {}
        Some(Ok(list)) => {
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
                    text: String::new(),
                    from_giveaway_list: false,
                    pre_status: None,
                    dungeonloot_claim: false,
                    origin: Origin::Listing,
                });
            }
        }
        Some(Err(e)) => errors.push(format!("CheapShark: {e:#}")),
    }

    let mut incomplete = !givee_migrated || !giveawaysu_migrated || !runner_retries_migrated;

    if run_now.saturating_sub(state.lists_checked) >= limits.list_interval_hours * 3600 {
        let (list, list_errors, running) = giveaways::scan(
            &browser,
            &state.seen_threads,
            &owned,
            run_now,
            limits.new_giveaways_per_site,
            &settings.sites,
            giveawaysu_session.as_ref(),
        );
        errors.extend(list_errors);
        for (key, pages) in running {
            state.running_lists.insert(
                key.into(),
                RunningList {
                    read_at: run_now,
                    pages,
                },
            );
        }
        for g in list {
            let title = if g.title.is_empty() {
                g.appid
                    .and_then(|appid| cache.fetch_app_info(&http, appid))
                    .map_or_else(|| g.id.clone(), |info| info.name)
            } else {
                g.title.clone()
            };
            found.push(listed_checked(g, title, &http, &mut cache, &owned));
        }
        state.lists_checked = run_now;
    }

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
                    .filter(|l| {
                        !(l.starts_with("a/")
                            && l[2..].parse::<u64>().is_ok_and(|id| owned.contains(&id)))
                    })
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
                            state.offers[idx].detail =
                                format!("유료 본편({} app/{base_id}) 미보유 DLC", base_info.name);
                        }
                    }
                }
                if has_f2p_dlc {
                    let res = claim_licenses_smart(
                        &http,
                        &mut cache,
                        &asf,
                        &mut owned,
                        &mut state.refused_f2p_bases,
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
                        println!(
                            "{}: Claimed (F2P+DLC) {}",
                            state.offers[idx].id, state.offers[idx].title
                        );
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
                let KeylolPost {
                    licenses: lics,
                    keys,
                    claim_url: ext,
                    pre_status: pre,
                    ..
                } = parse_keylol_thread_body(&title, &body);
                if let Some((st, det)) = pre {
                    state.offers[idx].status = st;
                    state.offers[idx].detail = det;
                    continue;
                }
                // A runner page reaches the runner only through `queue_runner_pages`.
                if ext.as_deref().is_some_and(giveaways::is_runner_page) {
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
                .map(|g| {
                    (
                        g.offer_type.as_str(),
                        g.description.as_str(),
                        g.instructions.as_str(),
                    )
                })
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
                let source = state.offers[idx].clone();
                let redeemed = redeem_keys(
                    &asf,
                    &mut state,
                    &source,
                    std::slice::from_ref(&key),
                    &mut keys_left,
                    &mut key_rate_limited,
                    args.dry_run,
                )?;
                if redeemed.retry {
                    incomplete = true;
                } else {
                    state.offers[idx].keys = vec![mask(&key)];
                    state.offers[idx].status = redeemed.status();
                    state.offers[idx].detail = redeemed.details.join("\n");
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

    // Schema v3 migration: waiting Keylol threads that `left_to_others` now passes over leave the state.
    if state.schema_version < 3 {
        let mut left = HashSet::new();
        for o in state.offers.iter().filter(|o| {
            o.id.starts_with("keylol:") && matches!(o.status, Status::NeedsYou | Status::Notified)
        }) {
            match http
                .get(&o.url)
                .send()
                .and_then(|r| r.error_for_status())
                .and_then(|r| r.text())
            {
                Ok(body) => {
                    let post = parse_keylol_thread_body(&o.title, &body);
                    if post.pre_status.is_none()
                        && left_to_others(
                            &post.licenses,
                            &post.keys,
                            post.claim_url.as_deref(),
                            &post.text,
                        )
                    {
                        println!("{}: left to AWA-Helper or a runner site's list", o.id);
                        left.insert(o.id.clone());
                    }
                }
                Err(e) => {
                    errors.push(format!("Keylol: {e:#}"));
                    incomplete = true;
                }
            }
        }
        state.offers.retain(|o| !left.contains(&o.id));
    }

    if state.schema_version < 4 {
        reclassify_awa_giveaways(&mut state, &http, &mut cache, &owned, &gp_by_id, run_now);
        settle_unfinishable_runner_pages(&mut state);
    }

    if state.schema_version < CURRENT_SCHEMA_VERSION && !incomplete && !args.dry_run {
        state.schema_version = CURRENT_SCHEMA_VERSION;
    }

    for mut f in queue_runner_pages(&mut state, found, &settings.sites) {
        if let Origin::Post(thread) = &f.origin
            && f.licenses.is_empty()
            && f.keys.is_empty()
            && f.claim_url.is_none()
        {
            state.seen_threads.insert(thread.clone());
            continue;
        }
        if left_to_others(&f.licenses, &f.keys, f.claim_url.as_deref(), &f.text) {
            println!("{}: left to AWA-Helper or a runner site's list", f.id);
            state.seen_threads.insert(match f.origin {
                Origin::Thread(read) | Origin::Post(read) => read,
                Origin::Listing => f.id,
            });
            continue;
        }

        // Cross-source pre-claim dedup: avoid redundant ASF/API work when the same game or external
        // giveaway URL is already tracked from another feed or board.
        let incoming = Offer {
            id: f.id.clone(),
            source: f.source.into(),
            title: f.title.clone(),
            url: f.url.clone(),
            claim_url: f.claim_url.clone(),
            ends: f.ends.clone(),
            licenses: f.licenses.clone(),
            keys: f.keys.iter().map(|key| mask(key)).collect(),
            status: Status::NeedsYou,
            detail: String::new(),
            first_seen: run_now,
            notified_at: None,
            signin_site: None,
            signin_cause: None,
        };
        if let Some(match_idx) = state
            .offers
            .iter()
            .position(|o| dedup_compatible(o, &incoming))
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
            if matches!(
                cur_status,
                Status::Notified | Status::NeedsYou | Status::Tracking
            ) && f.licenses.is_empty()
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

        let mut offer = incoming;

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
            // Left unrecorded, the offer comes back next run, and a key already taken is redeemed
            // from the vault instead of taking another.
            if keys_left == 0 || key_rate_limited {
                continue;
            }
            match take_dungeonloot_key(&mut vault, &offer, args.dry_run, || {
                sites::claim_dungeonloot_key(&accounts, &f.url)
            }) {
                Ok(None) => {
                    println!("{}: dry run: DungeonLoot 키를 받지 않음", offer.id);
                    continue;
                }
                Ok(Some(sites::DungeonLootClaim::Key(key))) => {
                    f.keys.push(key);
                    offer.keys = f.keys.iter().map(|k| mask(k)).collect();
                }
                Ok(Some(sites::DungeonLootClaim::OutOfStock)) => {
                    offer.status = Status::NotFree;
                    offer.detail = "DungeonLoot 재고 소진 (0%)".into();
                    println!("{}: {:?} {}", offer.id, offer.status, offer.title);
                    upsert_offer(&mut state.offers, offer);
                    continue;
                }
                Ok(Some(sites::DungeonLootClaim::NeedsHuman(reason))) => {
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

        let wanted = unowned(&f.licenses, &owned);
        let fresh_keys: Vec<String> = f
            .keys
            .iter()
            .filter(|k| !state.tried_keys.contains(&key_id(k)))
            .cloned()
            .collect();

        if (!wanted.is_empty() && !settings.stores.steam_licenses)
            || (!fresh_keys.is_empty() && !settings.stores.steam_keys)
        {
            let held = Held {
                licenses: !wanted.is_empty(),
                owned: !f.licenses.is_empty() && wanted.is_empty(),
                ..Held::default()
            };
            hold_offer(
                &mut offer,
                held,
                &fresh_keys,
                &mut vault,
                &mut state.held,
                args.dry_run,
            )?;
            if let Origin::Thread(thread) | Origin::Post(thread) = &f.origin {
                state.seen_threads.insert(thread.clone());
            }
            println!(
                "{}: {:?} {} (held by the settings)",
                offer.id, offer.status, offer.title
            );
            upsert_offer(&mut state.offers, offer);
            continue;
        }

        // An offer the caps cannot finish this run is left unrecorded, so the next run picks it up again.
        if wanted.len() > licenses_left
            || fresh_keys.len() > keys_left
            || (!fresh_keys.is_empty() && key_rate_limited)
        {
            continue;
        }

        let mut retry = false;
        let mut details = Vec::new();
        let mut granted = false;
        let mut owned_any = !f.licenses.is_empty() && wanted.is_empty();
        let mut key_failed = false;

        if !wanted.is_empty() {
            let res = claim_licenses_smart(
                &http,
                &mut cache,
                &asf,
                &mut owned,
                &mut state.refused_f2p_bases,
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
            let redeemed = redeem_keys(
                &asf,
                &mut state,
                &offer,
                &fresh_keys,
                &mut keys_left,
                &mut key_rate_limited,
                args.dry_run,
            )?;
            granted |= redeemed.granted;
            owned_any |= redeemed.owned;
            retry |= redeemed.retry;
            key_failed = redeemed.failed;
            details.extend(redeemed.details);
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
        } else if key_failed {
            offer.status = Status::Failed;
            offer.detail = details.join("\n");
            if vault.keys.contains_key(&offer.id) {
                vault.refuse(&offer.id)?;
                offer.detail = format!("{}\n{}", offer.detail, kept_key_note());
            }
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

        if f.dungeonloot_claim && offer.status != Status::Failed {
            vault.forget(&offer.id)?;
        }
        if let Origin::Thread(thread) | Origin::Post(thread) = &f.origin {
            state.seen_threads.insert(thread.clone());
        }
        println!("{}: {:?} {}", offer.id, offer.status, offer.title);
        upsert_offer(&mut state.offers, offer);
    }

    // Retry DungeonLoot waiting offers once accounts.json is configured (bounded by the key cap).
    // A taken key goes to the vault first, and settle_kept_keys redeems it.
    if accounts.dungeonloot.is_some() && settings.sources.dungeonloot && !args.dry_run {
        let mut taken = 0;
        for idx in 0..state.offers.len() {
            if taken == keys_left || key_rate_limited {
                break;
            }
            if !awaits_dungeonloot_account(&state.offers[idx]) {
                continue;
            }
            let offer = state.offers[idx].clone();
            match take_dungeonloot_key(&mut vault, &offer, args.dry_run, || {
                sites::claim_dungeonloot_key(&accounts, &offer.url)
            }) {
                Ok(Some(sites::DungeonLootClaim::Key(_))) => taken += 1,
                Ok(Some(sites::DungeonLootClaim::OutOfStock)) => {
                    state.offers[idx].status = Status::NotFree;
                    state.offers[idx].detail = "DungeonLoot 재고 소진 (0%)".into();
                }
                Ok(Some(sites::DungeonLootClaim::NeedsHuman(reason))) => {
                    state.offers[idx].detail = reason;
                }
                Ok(None) => {}
                Err(e) => {
                    errors.push(format!("DungeonLoot({}): {e:#}", offer.id));
                }
            }
        }
        if taken > 0
            && let Err(e) = settle_kept_keys(
                &asf,
                &mut state,
                &mut vault,
                &mut keys_left,
                &mut key_rate_limited,
                args.dry_run,
            )
        {
            errors.push(format!("보관한 키: {e:#}"));
        }
    }

    if let Err(e) = merge_taskbot(
        &args.taskbot_results,
        &asf,
        &mut state,
        &mut vault,
        &mut keys_left,
        &mut key_rate_limited,
        args.dry_run,
    ) {
        errors.push(format!("브라우저 러너 결과: {e:#}"));
    }
    state.stash.sync_public(&mut state.offers);
    if settings.stores.steam_keys && !args.dry_run {
        if let Err(e) = key_stash::watch(
            &mut state.stash,
            &mut state.offers,
            Path::new(key_stash::RUNNER_DIR),
            Some(&asf),
            now(),
            settings.create_owned_key_giveaways,
        ) {
            errors.push(format!("SteamGifts key jobs: {e:#}"));
        }
    }

    if args.dry_run {
        println!(
            "dry run: store pass skipped but for the AliExpress, Unity and Alienware checks, which claim nothing"
        );
        let done = settled(&state);
        let stores = settings.stores;
        for run in [
            store_pass(stores.aliexpress, || {
                stores::aliexpress(&args.cookies, &done, &|| false)
            }),
            store_pass(stores.unity, || stores::unity(&args.cookies, &done)),
        ] {
            record_store_run(&mut state, run, &mut errors);
        }
        match stores::Alienware::open(&args.cookies) {
            Ok(Ok(awa)) => {
                if let Err(e) = settle_alienware(
                    &awa,
                    &asf,
                    &owned,
                    &mut state,
                    &mut vault,
                    &mut keys_left,
                    &mut key_rate_limited,
                    true,
                    &stores,
                ) {
                    errors.push(format!("Alienware Arena: {e:#}"));
                }
            }
            Ok(Err(signin)) => record(&mut state, signin),
            Err(e) => errors.push(format!("Alienware Arena: {e:#}")),
        }
    } else {
        let ali_waits = aliexpress_waits(&state, &args.cookies);
        // Read at the request itself: the stores before it can carry a hunt past midnight.
        let ali_enabled = settings.stores.aliexpress;
        let ali_asked = || regular_aliexpress(ali_enabled, ali_waits, now());
        if run_now.saturating_sub(state.stores_checked) >= limits.store_interval_hours * 3600
            || signed_in_again(&state, &settings.stores, &args.cookies)
        {
            clear_signins(&mut state, &settings.stores, ali_waits);
            let done = settled(&state);
            let stores = settings.stores;
            let runs = [
                store_pass(stores.epic, || {
                    epic::hunt(
                        &state_dir.join(epic::DEVICE_AUTH_FILE),
                        &done,
                        stores.epic_mobile,
                    )
                }),
                store_pass(stores.gog, || {
                    stores::gog(
                        &args.cookies,
                        &state_dir.join(stores::GOG_NEWSLETTERS_FILE),
                        &done,
                    )
                }),
                store_pass(stores.indiegala, || stores::indiegala(&args.cookies, &done)),
                if ali_asked() {
                    stores::aliexpress(&args.cookies, &done, &ali_asked)
                } else {
                    if ali_waits {
                        println!(
                            "AliExpress: waiting for the owner to clear the check and push the jar again"
                        );
                    } else if stores.aliexpress {
                        println!("AliExpress: left to the dedicated pass after the reset");
                    }
                    StoreRun::default()
                },
                store_pass(stores.unity, || stores::unity(&args.cookies, &done)),
            ];
            for run in runs {
                record_store_run(&mut state, run, &mut errors);
            }
            match stores
                .fanatical
                .then(|| stores::Fanatical::open(&args.cookies))
            {
                None => {}
                Some(Ok(Ok(fanatical))) => {
                    if let Err(e) = settle_fanatical(
                        &fanatical,
                        &asf,
                        &http,
                        &owned,
                        &mut state,
                        &mut vault,
                        &mut keys_left,
                        &mut key_rate_limited,
                        run_now,
                    ) {
                        errors.push(format!("Fanatical: {e:#}"));
                    }
                }
                Some(Ok(Err(signin))) => record(&mut state, signin),
                Some(Err(e)) => errors.push(format!("Fanatical: {e:#}")),
            }
            match stores::Alienware::open(&args.cookies) {
                Ok(Ok(awa)) => {
                    if let Err(e) = settle_alienware(
                        &awa,
                        &asf,
                        &owned,
                        &mut state,
                        &mut vault,
                        &mut keys_left,
                        &mut key_rate_limited,
                        false,
                        &stores,
                    ) {
                        errors.push(format!("Alienware Arena: {e:#}"));
                    }
                    if settings
                        .sites
                        .allows(&sites::awa_community_url(0))
                    {
                        list_awa_community(&mut state, &awa, run_now, &mut errors);
                    }
                }
                Ok(Err(signin)) => record(&mut state, signin),
                Err(e) => errors.push(format!("Alienware Arena: {e:#}")),
            }
            state.stores_checked = run_now;
        } else if ali_asked() {
            reask_aliexpress(&mut state);
            let run = stores::aliexpress(&args.cookies, &settled(&state), &ali_asked);
            errors.extend(run.errors);
            for offer in run.offers {
                record(&mut state, offer);
            }
        }
    }

    name_mystery_prizes(&mut state);
    let runner = runner_rows(&args.taskbot_results);
    match &runner {
        Ok(runner) => {
            sort_owner_list_with_sites(
                &mut state,
                runner.as_ref().unwrap_or(&HashMap::new()),
                &settings.sites,
            );
            if let Err(e) = cleanup::cleanup_finished(
                &args.steam_groups,
                &args.taskbot_results,
                &args.state,
                &asf,
                &mut state,
                runner.as_ref(),
                now(),
                args.dry_run,
            ) {
                errors.push(format!("Giveaway action cleanup: {e:#}"));
            }
        }
        Err(e) => errors.push(format!("브라우저 러너 결과: {e:#}")),
    }

    // Batch-notify only when explicitly enabled via --notify-discord.
    let pending_indices: Vec<usize> = state
        .offers
        .iter()
        .enumerate()
        .filter(|(_, o)| o.status == Status::NeedsYou && o.notified_at.is_none())
        .map(|(i, _)| i)
        .collect();
    if (args.notify_discord || settings.notify_discord) && !pending_indices.is_empty() {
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
            println!(
                "dry run: would notify {} items via Discord",
                notify_items.len()
            );
        } else if let Some(webhook) =
            notify::load_discord_webhook(args.discord_webhook_file.as_deref())
        {
            match notify::send_human_needed_batch(&http, &webhook, &notify_items) {
                Ok(()) => {
                    let ts = now();
                    for &i in &pending_indices {
                        state.offers[i].status = Status::Notified;
                        state.offers[i].notified_at = Some(ts);
                    }
                    println!(
                        "Discord notification sent for {} offer(s)",
                        pending_indices.len()
                    );
                }
                Err(e) => {
                    errors.push(format!("Discord 알림 실패: {e:#}"));
                }
            }
        } else {
            errors
                .push("Discord webhook 미설정 (LOAD_CREDENTIAL discord-webhook 확인 필요)".into());
        }
    }

    keep_recent(&mut state.offers, limits.keep_offers, &state.running_lists);
    if let Ok(Some(runner)) = &runner {
        mask_retired_unity_rows(&mut state, runner);
    }
    state.last_run = now();
    for e in &errors {
        eprintln!("{e}");
    }
    state.last_errors = errors;
    if !args.dry_run {
        save_state(&args.state, &state)?;
        let ledger = owner_keys::Ledger::load(&args.owner_keys_dir)?;
        publish_owner_keys(
            &args.owner_keys_dir,
            &state.stash,
            &vault,
            &steamgifts_vault,
            &state.offers,
            &ledger,
        )?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod fake_http {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A local HTTP server (or proxy) that logs every request as `METHOD target body` and answers
    /// with what `answer` returns for (method, target, body).
    pub(crate) fn serve(
        answer: impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let (method, target) = (
                    parts.next().unwrap_or("").to_string(),
                    parts.next().unwrap_or("").to_string(),
                );
                let mut len = 0usize;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 {
                        break;
                    }
                    let Some((name, value)) = header.trim_end().split_once(':') else {
                        break;
                    };
                    if name.eq_ignore_ascii_case("content-length") {
                        len = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                let body = String::from_utf8_lossy(&body).into_owned();
                seen.lock()
                    .unwrap()
                    .push(format!("{method} {target} {body}"));
                let (status, reply) = answer(&method, &target, &body);
                // A redirect's reply is where it points.
                let (location, reply) = if (300..400).contains(&status) {
                    (format!("Location: {reply}\r\n"), String::new())
                } else {
                    (String::new(), reply)
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\n{location}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        (base, log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_store_asking_again_for_a_step_the_owner_was_told_about_sends_no_second_notice() {
        let waiting = || {
            Offer::new(
                "epic:graveyard-keeper-fa5116".into(),
                "Epic Games",
                "Graveyard Keeper".into(),
                "https://store.epicgames.com/en-US/p/graveyard-keeper-fa5116".into(),
                Status::NeedsYou,
                "checkout".into(),
            )
        };
        let mut state = State::default();
        record(&mut state, waiting());
        assert_eq!(state.offers[0].status, Status::NeedsYou);
        state.offers[0].status = Status::Notified;
        state.offers[0].notified_at = Some(100);

        record(&mut state, waiting());
        assert_eq!(state.offers.len(), 1);
        assert_eq!(state.offers[0].status, Status::Notified);
        assert_eq!(state.offers[0].notified_at, Some(100));

        let mut claimed = waiting();
        claimed.status = Status::Claimed;
        record(&mut state, claimed);
        assert_eq!(state.offers[0].status, Status::Claimed);
    }

    fn limits() -> settings::Limits {
        settings::Settings::default().limits
    }

    fn asf_at(base: &str) -> Asf {
        Asf {
            http: reqwest::blocking::Client::builder()
                .no_proxy()
                .build()
                .unwrap(),
            base: base.into(),
            password: "x".into(),
            bot: "main".into(),
        }
    }

    fn fake_asf(status: Option<&'static str>) -> Asf {
        fake_asf_logged(status).0
    }

    /// An ASF answering every redeem with `status`, or refusing the command (echoing it) on None,
    /// with the log of requests it got.
    fn fake_asf_logged(
        status: Option<&'static str>,
    ) -> (Asf, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let (base, log) = fake_http::serve(move |_, _, body| {
            let doc: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
            let cmd = doc["Command"].as_str().unwrap_or_default().to_string();
            let reply = match status {
                Some(status) => json!({ "Success": true, "Message": "", "Result": format!(
                    "<main> Key: {} | Status: {status}", cmd.rsplit(' ').next().unwrap_or_default()) }),
                None => json!({ "Success": false, "Message": format!("could not run: {cmd}") }),
            };
            (200, reply.to_string())
        });
        (asf_at(&base), log)
    }

    #[test]
    fn a_redeemed_givee_mystery_prize_is_listed_by_the_game_steam_granted() {
        let mut won = Offer::new(
            "givee:996".into(),
            "Givee.Club",
            "Random Game".into(),
            "https://givee.club/en/event/996".into(),
            Status::Claimed,
            "\n<main> Key: 9GC3B-••••• | Status: OK/NoDetail | Items: [1263745, SQUASER 6]\n"
                .into(),
        );
        let refused = Offer::new(
            "givee:997".into(),
            "Givee.Club",
            "Random Game".into(),
            "https://givee.club/en/event/997".into(),
            Status::Failed,
            "<main> Key: ABCDE-••••• | Status: DuplicateActivationCode/NoDetail | Items: [1, Other]".into(),
        );
        let waiting = Offer::new(
            "givee:1138".into(),
            "Givee.Club",
            "Random Game".into(),
            "https://givee.club/en/event/1138".into(),
            Status::NeedsYou,
            String::new(),
        );
        won.keys = vec!["9GC3B-•••••".into()];
        let mut state = State {
            offers: vec![won, refused, waiting],
            ..State::default()
        };
        name_mystery_prizes(&mut state);
        name_mystery_prizes(&mut state);
        let titles: Vec<_> = state.offers.iter().map(|o| o.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Random Game: SQUASER 6", "Random Game", "Random Game"]
        );
    }

    fn runner_offer(id: &str, url: &str, status: Status) -> Offer {
        let mut o = Offer::new(
            id.into(),
            "GamerPower",
            id.into(),
            format!("https://www.gamerpower.com/{id}"),
            status,
            String::new(),
        );
        o.claim_url = Some(url.into());
        o
    }

    #[test]
    fn failed_runner_offers_still_running_get_one_fresh_visit() {
        let keyhub = "https://key-hub.eu/giveaway/128";
        let givee = "https://givee.club/en/event/1515";
        let mut with_key = runner_offer(
            "opquests:411",
            "https://opquests.com/quests/411",
            Status::Failed,
        );
        with_key.keys.push("•••••".into());
        let mut state = State {
            offers: vec![
                runner_offer("keyhub:128", keyhub, Status::Failed),
                runner_offer(
                    "keyhub:13",
                    "https://key-hub.eu/giveaway/13",
                    Status::Failed,
                ),
                runner_offer(
                    "giveawaysu:2115",
                    "https://giveaway.su/giveaway/view/2115",
                    Status::Failed,
                ),
                runner_offer("givee:1515", givee, Status::Failed),
                with_key,
            ],
            seen_threads: BTreeSet::from([
                "keyhub:128".into(),
                "keyhub:13".into(),
                "giveawaysu:2115".into(),
                "givee:1515".into(),
                "opquests:411".into(),
            ]),
            ..State::default()
        };
        let mut errors = Vec::new();
        let complete = migrate_failed_runner_offers(
            &mut state,
            |url| {
                Ok(match url {
                    "https://key-hub.eu/" => r#"<h2>Active giveaways</h2><div class="card"><a href="/giveaway/128"></a></div><h2>Finished Giveaways</h2><div class="card"><a href="/giveaway/13"></a></div>"#.into(),
                    "https://opquests.com/" => r#"Steam Game Quests<div data-quest-card><a href="https://opquests.com/quests/411"><div class="py-4">Q411</div><div>Required Rank</div><div>New</div><div>Available Keys</div><div>1 of 4,313</div></a></div>"#.into(),
                    "https://giveaway.su/" => r#"<h1>All active Steam key giveaways</h1><a href="/giveaway/view/2115" class="giveaway-item"><div class="giveaway-title"><div class="vertical-align-middle">Volcanic Blocks</div></div></a><footer>"#.into(),
                    "https://givee.club/en" => r#"All active giveaways<a href="/event/1515" class="event-card"><i class="event-platform-steam"></i><div class="vertical-align-middle">Cinema Tycoon</div></a><footer>"#.into(),
                    _ => panic!("unexpected list {url}"),
                })
            },
            &mut errors,
            5_000,
        );
        assert!(complete, "{errors:?}");
        assert!(errors.is_empty());
        assert_eq!(
            state.offers.iter().map(|o| o.status).collect::<Vec<_>>(),
            [
                Status::Tracking,
                Status::Failed,
                Status::Tracking,
                Status::Tracking,
                Status::Failed,
            ]
        );
        assert_eq!(
            state.runner_retries,
            BTreeMap::from([
                (keyhub.into(), 5_000),
                ("https://giveaway.su/giveaway/view/2115".into(), 5_000),
                (givee.into(), 5_000),
            ])
        );
        for id in ["keyhub:128", "giveawaysu:2115", "givee:1515"] {
            assert!(!state.seen_threads.contains(id), "{id}");
        }
        assert!(state.seen_threads.contains("keyhub:13"));
        assert!(state.seen_threads.contains("opquests:411"));

        let old_rows = parse_runner_rows(&format!(
            r#"[{{"url":"{keyhub}","status":"failed","detail":"gave up after 6 visits"}}]"#
        ))
        .unwrap();
        sort_owner_list(&mut state, &old_rows);
        assert_eq!(state.offers[0].status, Status::Tracking);

        // The row the retry was asked for is older than the ask; it does not settle the offer again.
        merge_results(
            "runner-retry-old",
            &format!(
                r#"[{{"url":"{keyhub}","status":"failed","detail":"gave up after 6 visits","at":4000}}]"#
            ),
            &asf_at("http://127.0.0.1:9"),
            &mut state,
        );
        assert_eq!(state.offers[0].status, Status::Tracking);
        assert!(state.runner_retries.contains_key(keyhub));

        merge_results(
            "runner-retry",
            &format!(r#"[{{"url":"{keyhub}","status":"claimed","detail":"claimed","at":6000}}]"#),
            &asf_at("http://127.0.0.1:9"),
            &mut state,
        );
        assert_eq!(state.offers[0].status, Status::Claimed);
        assert!(!state.runner_retries.contains_key(keyhub));
        assert_eq!(state.runner_retries.len(), 2);
    }

    #[test]
    fn still_running_failed_gamesforfarm_offers_get_the_schema_eight_retry() {
        let page = "https://give.gamesforfarm.com/game?n=209";
        let mut state = State {
            offers: vec![runner_offer("gamesforfarm:209", page, Status::Failed)],
            seen_threads: BTreeSet::from(["gamesforfarm:209".into()]),
            ..State::default()
        };
        let mut errors = Vec::new();
        let complete = migrate_failed_runner_offers(
            &mut state,
            |url| {
                assert_eq!(url, "https://give.gamesforfarm.com/");
                Ok(r#"<h2>Active giveaways</h2><div class="razdachi__card"><a class="card-content__title" href="/game?n=209">Puzzles Raccoons</a><img alt="steam"></div><footer>"#.into())
            },
            &mut errors,
            5_000,
        );
        assert!(complete, "{errors:?}");
        assert_eq!(state.offers[0].status, Status::Tracking);
        assert_eq!(state.runner_retries.get(page), Some(&5_000));
        assert!(!state.seen_threads.contains("gamesforfarm:209"));
    }

    #[test]
    fn runner_retries_are_made_only_by_the_pass_that_reads_every_list() {
        let keyhub = "https://key-hub.eu/giveaway/128";
        let mut state = State {
            offers: vec![
                runner_offer("keyhub:128", keyhub, Status::Failed),
                runner_offer(
                    "opquests:411",
                    "https://opquests.com/quests/411",
                    Status::Failed,
                ),
            ],
            ..State::default()
        };
        let keyhub_list = r#"<h2>Active giveaways</h2><div class="card"><a href="/giveaway/128"></a></div><h2>Finished Giveaways</h2>"#;
        let mut errors = Vec::new();
        let complete = migrate_failed_runner_offers(
            &mut state,
            |url| match url {
                "https://key-hub.eu/" => Ok(keyhub_list.into()),
                _ => Ok("<html>Maintenance</html>".into()),
            },
            &mut errors,
            5_000,
        );
        assert!(!complete);
        assert_eq!(state.offers[0].status, Status::Failed);
        assert!(state.runner_retries.is_empty());

        // OPQuests is read, with no quest the account can take: the migration completes.
        let complete = migrate_failed_runner_offers(
            &mut state,
            |url| {
                match url {
                "https://key-hub.eu/" => Ok(keyhub_list.into()),
                _ => Ok(r#"Steam Game Quests<div data-quest-card><a href="https://opquests.com/quests/411"><div class="py-4">Q411</div><div>Required Rank</div><div>Legend</div><div>Available Keys</div><div>0 of 4,313</div></a></div><footer>"#.into()),
            }
            },
            &mut errors,
            6_000,
        );
        assert!(complete);
        assert_eq!(state.offers[0].status, Status::Tracking);
        assert_eq!(state.offers[1].status, Status::Failed);
        assert_eq!(
            state.runner_retries,
            BTreeMap::from([(keyhub.into(), 6_000)])
        );
    }

    #[test]
    fn an_empty_running_list_does_not_hold_back_the_other_sites_retries() {
        let givee = "https://givee.club/en/event/1515";
        let mut state = State {
            offers: vec![
                runner_offer(
                    "keyhub:13",
                    "https://key-hub.eu/giveaway/13",
                    Status::Failed,
                ),
                runner_offer("givee:1515", givee, Status::Failed),
            ],
            ..State::default()
        };
        let mut errors = Vec::new();
        let complete = migrate_failed_runner_offers(
            &mut state,
            |url| {
                Ok(match url {
                    "https://key-hub.eu/" => "<h2>Active giveaways</h2><h2>Finished Giveaways</h2>".into(),
                    _ => r#"All active giveaways<a href="/event/1515" class="event-card"><i class="event-platform-steam"></i><div class="vertical-align-middle">Cinema Tycoon</div></a><footer>"#.into(),
                })
            },
            &mut errors,
            5_000,
        );
        assert!(complete, "{errors:?}");
        assert_eq!(state.offers[0].status, Status::Failed);
        assert_eq!(state.offers[1].status, Status::Tracking);
        assert_eq!(
            state.runner_retries,
            BTreeMap::from([(givee.into(), 5_000)])
        );
    }

    #[test]
    fn a_retried_www_link_is_asked_in_the_form_the_runner_visits() {
        let mut state = State {
            offers: vec![runner_offer(
                "keylol:7",
                "https://www.key-hub.eu/giveaway/128?ref=keylol",
                Status::Failed,
            )],
            ..State::default()
        };
        retry_failed_runner_offers(
            &mut state,
            &BTreeSet::from(["https://key-hub.eu/giveaway/128".to_string()]),
            5_000,
        );
        let page = "https://key-hub.eu/giveaway/128";
        assert_eq!(state.offers[0].claim_url.as_deref(), Some(page));
        assert_eq!(state.runner_retries, BTreeMap::from([(page.into(), 5_000)]));
    }

    #[test]
    fn keyjoker_discord_steps_read_as_the_owner_instruction_without_the_handle() {
        let page = "https://www.keyjoker.com/giveaways/example";
        for (detail, shown) in [
            ("Discord account verification needed for example-user (code 40002)", KEYJOKER_DISCORD_VERIFY_NOTE),
            ("‘화면 열기’로 Discord에 로그인해 주시면 저장해 두고 이어서 진행할게요.", KEYJOKER_DISCORD_SIGNIN_NOTE),
        ] {
            let mut state = State {
                offers: vec![runner_offer("keyjoker:example", page, Status::Tracking)],
                ..State::default()
            };
            let row = serde_json::json!([{ "url": page, "status": "needs_you", "detail": detail, "at": 1 }]);
            merge_results("kj-discord-note", &row.to_string(), &fake_asf(Some("OK")), &mut state);
            assert_eq!(state.offers[0].detail, format!("브라우저 러너: {shown}"));
            assert!(!state.offers[0].detail.contains("example-user"));
        }
    }

    #[test]
    fn a_runner_key_written_before_the_retry_ask_is_still_redeemed() {
        let page = "https://key-hub.eu/giveaway/128";
        let mut state = State {
            offers: vec![runner_offer("keyhub:128", page, Status::Tracking)],
            runner_retries: BTreeMap::from([(page.into(), 5_000)]),
            ..State::default()
        };
        merge_results(
            "retry-key",
            &format!(
                r#"[{{"url":"{page}","status":"claimed","key":"Q7RZK-4M2PX-9WBTD","detail":"key","at":4000}}]"#
            ),
            &fake_asf(Some("OK")),
            &mut state,
        );
        assert_eq!(state.offers[0].status, Status::Claimed);
        assert!(state.tried_keys.contains(&key_id("Q7RZK-4M2PX-9WBTD")));
        assert!(state.runner_retries.is_empty());

        // A keyless row from the ask's own second is the one being retried.
        let mut state = State {
            offers: vec![runner_offer("keyhub:128", page, Status::Tracking)],
            runner_retries: BTreeMap::from([(page.into(), 5_000)]),
            ..State::default()
        };
        merge_results(
            "retry-same-second",
            &format!(
                r#"[{{"url":"{page}","status":"failed","detail":"gave up after 6 visits","at":5000}}]"#
            ),
            &asf_at("http://127.0.0.1:9"),
            &mut state,
        );
        assert_eq!(state.offers[0].status, Status::Tracking);
        assert!(state.runner_retries.contains_key(page));
    }

    #[test]
    fn a_sweepwidget_c_link_with_a_query_takes_the_runners_view_row() {
        let mut state = State {
            offers: vec![runner_offer(
                "keylol:5",
                "https://sweepwidget.com/c/98765-abc12?ref=keylol",
                Status::NeedsYou,
            )],
            ..State::default()
        };
        merge_results(
            "sweepwidget-alias",
            r#"[{"url":"https://sweepwidget.com/view/98765-abc12","status":"claimed","key":"Q7RZK-4M2PX-9WBTD","detail":"key","at":4000}]"#,
            &fake_asf(Some("OK")),
            &mut state,
        );
        assert_eq!(state.offers[0].status, Status::Claimed);
        assert_ne!(
            runner_key("https://sweepwidget.com/c/98765-abc12"),
            runner_key("https://sweepwidget.com/view/98765-abc13")
        );
    }

    #[test]
    fn a_key_written_under_the_old_query_link_reaches_the_retried_offer() {
        let mut state = State {
            offers: vec![runner_offer(
                "keylol:7",
                "https://www.key-hub.eu/giveaway/128?ref=keylol",
                Status::Failed,
            )],
            ..State::default()
        };
        retry_failed_runner_offers(
            &mut state,
            &BTreeSet::from(["https://key-hub.eu/giveaway/128".to_string()]),
            5_000,
        );
        merge_results(
            "retry-old-link-key",
            r#"[{"url":"https://www.key-hub.eu/giveaway/128?ref=keylol","status":"claimed","key":"Q7RZK-4M2PX-9WBTD","detail":"key","at":4000}]"#,
            &fake_asf(Some("OK")),
            &mut state,
        );
        assert_eq!(state.offers[0].status, Status::Claimed);
        assert!(state.tried_keys.contains(&key_id("Q7RZK-4M2PX-9WBTD")));
    }

    #[test]
    fn every_captcha_the_runner_hands_over_stays_on_the_owner_list() {
        for detail in [
            "reCAPTCHA on the page",
            "Cloudflare check on the page",
            "Arkose FunCaptcha on the page",
            "Image CAPTCHA on the page",
            "GeeTest on the page",
            "CAPTCHA on the page",
            "AWS WAF CAPTCHA on the page",
        ] {
            assert!(LAST_OWNER_STEP.is_match(detail), "{detail}");
        }
        assert!(!LAST_OWNER_STEP.is_match("reCAPTCHA on the page; auto-task: Error(603)"));
    }

    #[test]
    fn failed_runner_retry_matches_the_claim_url_across_sources() {
        let keyhub = "https://key-hub.eu/giveaway/128";
        let mut state = State {
            offers: vec![runner_offer("keylol:999", keyhub, Status::Failed)],
            seen_threads: BTreeSet::from(["999".into()]),
            ..State::default()
        };
        let mut errors = Vec::new();
        let complete = migrate_failed_runner_offers(
            &mut state,
            |url| {
                Ok(match url {
                    "https://key-hub.eu/" => r#"<h2>Active giveaways</h2><div class="card"><a href="/giveaway/128"></a></div><h2>Finished Giveaways</h2>"#.into(),
                    "https://opquests.com/" => "Steam Game Quests<footer>".into(),
                    "https://giveaway.su/" => "All active Steam key giveaways<footer>".into(),
                    "https://givee.club/en" => "All active giveaways<footer>".into(),
                    _ => panic!("unexpected list {url}"),
                })
            },
            &mut errors,
            5_000,
        );
        assert!(complete, "{errors:?}");
        assert_eq!(state.offers[0].status, Status::Tracking);
        assert_eq!(
            state.runner_retries,
            BTreeMap::from([(keyhub.into(), 5_000)])
        );
        assert!(!state.seen_threads.contains("999"));
    }

    #[test]
    fn runner_retry_migration_stays_open_on_an_unparsed_list() {
        for page in [
            "<html><body>Maintenance</body></html>",
            "<h2>Active giveaways</h2><div class=\"card\"><a href=\"/giveaway/128\"></a></div>",
        ] {
            let mut state = State {
                offers: vec![runner_offer(
                    "keyhub:128",
                    "https://key-hub.eu/giveaway/128",
                    Status::Failed,
                )],
                ..State::default()
            };
            let mut errors = Vec::new();
            let complete =
                migrate_failed_runner_offers(&mut state, |_| Ok(page.into()), &mut errors, 5_000);
            assert!(!complete, "{page}");
            assert_eq!(state.offers[0].status, Status::Failed, "{page}");
            assert!(state.runner_retries.is_empty(), "{page}");
            assert!(!errors.is_empty(), "{page}");
        }
    }

    #[test]
    fn switched_off_site_offers_leave_the_owner_list_and_return_when_enabled() {
        let offers = [
            ("bananatic:22", "https://www.bananatic.com/eu/giveaway/22"),
            ("bananatic:23", "https://www.bananatic.com/eu/giveaway/23"),
            ("bananatic:26", "https://www.bananatic.com/eu/giveaway/26"),
            ("bananatic:28", "https://www.bananatic.com/eu/giveaway/28"),
        ];
        let urls = offers.map(|(_, url)| url);
        let rows = parse_runner_rows(
            &serde_json::to_string(&urls.iter().map(|url| json!({
                "url": url, "status": "needs_you", "detail": "sign in", "signin": "bananatic"
            })).collect::<Vec<_>>()).unwrap(),
        ).unwrap();
        let mut state = State {
            offers: offers
                .into_iter()
                .map(|(id, url)| {
                    let mut o = runner_offer(id, url, Status::Tracking);
                    o.detail = "sign in".into();
                    o.signin_site = Some("bananatic".into());
                    o
                })
                .collect(),
            ..State::default()
        };
        let mut sites = all_sites();
        sites.bananatic = false;
        sort_owner_list_with_sites(&mut state, &rows, &sites);
        assert!(
            state
                .offers
                .iter()
                .all(|o| o.status == Status::Tracking && o.signin_site.is_none())
        );
        let saved = serde_json::to_string(&state).unwrap();
        let mut state: State = serde_json::from_str(&saved).unwrap();
        assert_eq!(state.paused_offers.len(), 4);
        sites.bananatic = true;
        sort_owner_list_with_sites(&mut state, &rows, &sites);
        assert!(
            state
                .offers
                .iter()
                .all(|o| o.status == Status::Tracking
                    && o.signin_site.as_deref() == Some("bananatic"))
        );
        assert!(state.paused_offers.is_empty());

        state.offers[0].status = Status::Claimed;
        state.paused_offers.insert(
            state.offers[0].id.clone(),
            PausedOffer {
                status: Status::NeedsYou,
                signin_site: None,
                runner_at: None,
            },
        );
        sort_owner_list_with_sites(&mut state, &rows, &sites);
        assert_eq!(state.offers[0].status, Status::Claimed);
        assert!(state.paused_offers.is_empty());
    }

    #[test]
    fn a_paused_owner_wait_survives_existing_keys_licenses_and_holds() {
        let page = "https://www.bananatic.com/eu/giveaway/22";
        let rows = parse_runner_rows(&format!(
            r#"[{{"url":"{page}","status":"needs_you","detail":"sign in","signin":"bananatic","at":10}}]"#
        ))
        .unwrap();
        let mut offer = runner_offer("bananatic:22", page, Status::Tracking);
        offer.detail = "sign in".into();
        offer.signin_site = Some("bananatic".into());
        offer.keys = vec!["AAAAA-*****".into()];
        offer.licenses = vec!["app/22".into()];
        offer.notified_at = Some(9);
        let mut state = State {
            offers: vec![offer],
            held: [("bananatic:22".into(), Held::default())].into(),
            paused_offers: [(
                "bananatic:22".into(),
                serde_json::from_value(json!({
                    "status": "needs_you", "signin_site": "bananatic"
                }))
                .unwrap(),
            )]
            .into(),
            ..State::default()
        };
        sort_owner_list_with_sites(&mut state, &rows, &all_sites());
        let offer = &state.offers[0];
        assert_eq!(offer.status, Status::NeedsYou);
        assert_eq!(offer.signin_site.as_deref(), Some("bananatic"));
        assert_eq!(offer.notified_at, Some(9));
        assert!(state.paused_offers.is_empty());
    }

    #[test]
    fn a_newer_runner_outcome_supersedes_a_paused_owner_wait() {
        let page = "https://key-hub.eu/giveaway/22";
        for row in [
            json!({ "url": page, "status": "failed", "detail": "auto-task did not load", "at": 11, "retry_at": 4_000_000_000u64 }),
            json!({ "url": page, "status": "needs_you", "detail": "sign in", "signin": "keyhub", "retry_at": 4_000_000_000u64, "at": 11 }),
        ] {
            let mut state = State {
                offers: vec![runner_offer("keyhub:22", page, Status::Notified)],
                ..State::default()
            };
            let mut sites = all_sites();
            sites.keyhub = false;
            sort_owner_list_with_sites(&mut state, &HashMap::new(), &sites);
            let rows = parse_runner_rows(&json!([row]).to_string()).unwrap();
            sites.keyhub = true;
            sort_owner_list_with_sites(&mut state, &rows, &sites);
            assert_eq!(state.offers[0].status, Status::Tracking);
            assert!(state.paused_offers.is_empty());
        }
    }

    #[test]
    fn old_givee_promo_becomes_an_asf_claim_despite_a_stale_runner_row() {
        let promo = "https://givee.club/en/event/38";
        let key = "https://givee.club/en/event/1138";
        let mut state = State {
            offers: vec![
                runner_offer("givee:38", promo, Status::NeedsYou),
                runner_offer("givee:1138", key, Status::NeedsYou),
            ],
            ..State::default()
        };
        let mut errors = Vec::new();
        migrate_givee_promos(
            &mut state,
            |url| {
                Ok(if url == promo {
                    r#"<a href="steam://install/1444570">Press this button</a>"#.into()
                } else {
                    assert_eq!(url, "https://givee.club/en");
                    r#"All active giveaways
                    <a href="/event/38"><i class="event-platform-steam event-type-icon-giveaway"></i>Promo <span>instant reward</span></a>
                    <a href="/event/1138"><i class="event-platform-steam event-type-icon-raffle"></i>Raffle <span>chance to win</span></a>"#.into()
                })
            },
            &mut errors,
        );
        assert!(errors.is_empty());
        let rows = parse_runner_rows(&format!(
            r#"[{{"url":"{promo}","status":"needs_you","detail":"hCaptcha at Register entry on givee.club"}}]"#
        ))
        .unwrap();
        sort_owner_list(&mut state, &rows);
        let offer = &state.offers[0];
        assert_eq!(offer.status, Status::Tracking);
        assert_eq!(offer.url, "https://store.steampowered.com/app/1444570/");
        assert!(offer.claim_url.is_none());
        assert_eq!(state.offers[1].claim_url.as_deref(), Some(key));
        let mut left = 1;
        let vault = KeyVault {
            path: PathBuf::new(),
            keys: BTreeMap::new(),
        };
        claim_held_licenses(
            &mut state,
            &vault,
            &HashSet::new(),
            &mut left,
            |wanted, _| {
                assert_eq!(wanted, ["a/1444570"]);
                Ok(LicenseClaimOutcome {
                    granted: true,
                    retry: false,
                    owned_any: false,
                    details: Vec::new(),
                })
            },
        )
        .unwrap();
        assert_eq!(state.offers[0].status, Status::Claimed);
    }

    #[test]
    fn old_givee_guide_becomes_an_asf_claim_but_a_task_event_stays_a_runner_job() {
        let guide = "https://givee.club/en/event/1";
        let task = "https://givee.club/en/event/1529";
        let mut state = State {
            offers: vec![
                runner_offer("givee:1", guide, Status::Failed),
                runner_offer("givee:1529", task, Status::Failed),
            ],
            ..State::default()
        };
        let mut errors = Vec::new();
        migrate_givee_promos(
            &mut state,
            |url| {
                Ok(match url {
                    "https://givee.club/en" => r#"All active giveaways
                        <a href="/event/1"><i class="event-platform-steam event-type-icon-giveaway"></i>Promo <span>instant reward</span></a>
                        <a href="/event/1529"><i class="event-platform-steam event-type-icon-giveaway"></i>Promo <span>instant reward</span></a>"#.into(),
                    "https://givee.club/en/event/1" => {
                        include_str!("../tests/fixtures/givee/install-game.html").into()
                    }
                    "https://givee.club/en/event/1529" => {
                        include_str!("../tests/fixtures/givee/task.html").into()
                    }
                    _ => panic!("unexpected Givee page {url}"),
                })
            },
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(state.offers[0].status, Status::Tracking);
        assert_eq!(
            state.offers[0].url,
            "https://store.steampowered.com/app/351940/"
        );
        assert!(state.offers[0].claim_url.is_none());
        assert_eq!(state.offers[0].licenses, ["a/351940"]);
        assert!(state.held["givee:1"].licenses);
        assert_eq!(state.offers[1].status, Status::Failed);
        assert_eq!(state.offers[1].claim_url.as_deref(), Some(task));
        assert!(state.offers[1].licenses.is_empty());
        assert!(!state.held.contains_key("givee:1529"));
    }

    #[test]
    fn old_giveawaysu_signed_guides_become_licenses_but_tasks_and_paid_dlc_do_not() {
        let guide = "https://giveaway.su/giveaway/view/1568";
        let special = "https://giveaway.su/giveaway/view/1948";
        let task = "https://giveaway.su/giveaway/view/2096";
        let dlc = "https://giveaway.su/giveaway/view/1273";
        let mut state = State {
            offers: vec![
                runner_offer("giveawaysu:1568", guide, Status::Failed),
                runner_offer("giveawaysu:1948", special, Status::Failed),
                runner_offer("giveawaysu:2096", task, Status::Failed),
                runner_offer("giveawaysu:1273", dlc, Status::Failed),
            ],
            ..State::default()
        };
        let http = net::home().build().unwrap();
        let mut cache = sites::SteamCache::default();
        for (appid, name) in [(393390, "Cat Simulator"), (726120, "Beyond The Wall")] {
            cache.knows(
                appid,
                sites::SteamAppInfo {
                    name: name.into(),
                    app_type: "game".into(),
                    is_free: false,
                    fullgame_appid: None,
                },
            );
        }
        cache.knows_search("PAYDAY 2", Some(218620));
        cache.knows(
            218620,
            sites::SteamAppInfo {
                name: "PAYDAY 2".into(),
                app_type: "game".into(),
                is_free: false,
                fullgame_appid: None,
            },
        );
        cache.knows(
            196431,
            sites::SteamAppInfo {
                name: "Fable Rush OST".into(),
                app_type: "dlc".into(),
                is_free: true,
                fullgame_appid: Some(196430),
            },
        );
        cache.knows(
            196430,
            sites::SteamAppInfo {
                name: "Base Game".into(),
                app_type: "game".into(),
                is_free: false,
                fullgame_appid: None,
            },
        );
        let mut errors = Vec::new();
        migrate_giveawaysu_promos(
            &mut state,
            &http,
            &mut cache,
            &HashSet::from([218620]),
            |url| {
                Ok(match url {
                    "https://giveaway.su/" => r#"<h1>All active Steam key giveaways</h1>
                        <a href="/giveaway/view/1568" class="giveaway-item"><div class="vertical-align-middle">Cat Simulator</div><img src="https://steamcdn-a.akamaihd.net/steam/apps/393390/header.jpg"></a>
                        <a href="/giveaway/view/1948" class="giveaway-item"><div class="vertical-align-middle">PAYDAY 2 - 10th Anniversary Jester Mask (DLC)</div><img src="/assets/images/placeholder-game-en.png"></a>
                        <a href="/giveaway/view/2096" class="giveaway-item"><div class="vertical-align-middle">Beyond The Wall</div><img src="https://steamcdn-a.akamaihd.net/steam/apps/726120/header.jpg"></a>
                        <a href="/giveaway/view/1273" class="giveaway-item"><div class="vertical-align-middle">Fable Rush OST</div><img src="https://steamcdn-a.akamaihd.net/steam/apps/196431/header.jpg"></a><footer>"#.into(),
                    "https://giveaway.su/giveaway/view/1568" => {
                        include_str!("../tests/fixtures/giveawaysu/guide-store.html").into()
                    }
                    "https://giveaway.su/giveaway/view/1948" => {
                        include_str!("../tests/fixtures/giveawaysu/guide-gleam.html").into()
                    }
                    "https://giveaway.su/giveaway/view/2096" => {
                        include_str!("../tests/fixtures/giveawaysu/task.html").into()
                    }
                    _ => panic!("unexpected GiveAway.su page {url}"),
                })
            },
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(state.offers[0].status, Status::Tracking);
        assert_eq!(
            state.offers[0].url,
            "https://store.steampowered.com/app/393390/"
        );
        assert!(state.offers[0].claim_url.is_none());
        assert_eq!(state.offers[0].licenses, ["a/393390"]);
        assert!(state.held["giveawaysu:1568"].licenses);
        assert_eq!(state.offers[1].status, Status::Tracking);
        assert_eq!(
            state.offers[1].url,
            "https://store.steampowered.com/app/1788140/"
        );
        assert!(state.offers[1].claim_url.is_none());
        assert_eq!(state.offers[1].licenses, ["a/1788140"]);
        assert!(state.held["giveawaysu:1948"].licenses);
        assert_eq!(state.offers[2].status, Status::Failed);
        assert_eq!(state.offers[2].claim_url.as_deref(), Some(task));
        assert!(state.offers[2].licenses.is_empty());
        assert_eq!(state.offers[3].status, Status::NotFree);
        assert_eq!(
            state.offers[3].detail,
            "유료 본편(Base Game app/196430) 미보유 DLC"
        );
        assert_eq!(state.offers[3].claim_url.as_deref(), Some(dlc));
        assert!(state.offers[3].licenses.is_empty());
    }

    #[test]
    fn a_paid_unowned_dlc_is_not_free_before_it_reaches_the_runner_queue() {
        let http = net::home().build().unwrap();
        let mut cache = sites::SteamCache::default();
        cache.knows(
            196431,
            sites::SteamAppInfo {
                name: "Fable Rush OST".into(),
                app_type: "dlc".into(),
                is_free: true,
                fullgame_appid: Some(196430),
            },
        );
        cache.knows(
            196430,
            sites::SteamAppInfo {
                name: "Base Game".into(),
                app_type: "game".into(),
                is_free: false,
                fullgame_appid: None,
            },
        );
        let giveaway = giveaways::Giveaway {
            id: "giveawaysu:1273".into(),
            source: "GiveAway.su",
            title: "Fable Rush OST".into(),
            url: "https://giveaway.su/giveaway/view/1273".into(),
            appid: Some(196431),
            license_appid: None,
            text: String::new(),
        };
        let found = listed_checked(
            giveaway,
            "Fable Rush OST".into(),
            &http,
            &mut cache,
            &HashSet::new(),
        );
        assert_eq!(
            found.pre_status,
            Some((
                Status::NotFree,
                "유료 본편(Base Game app/196430) 미보유 DLC".into()
            ))
        );
        assert!(found.licenses.is_empty());
        assert_eq!(
            found.claim_url.as_deref(),
            Some("https://giveaway.su/giveaway/view/1273")
        );
    }

    #[test]
    fn unavailable_appdetails_fall_back_to_the_dlc_title_and_never_hold_the_offer() {
        let http = net::home().build().unwrap();
        let mut cache = sites::SteamCache::default();
        cache.knows_appdetails(686210, &serde_json::json!({"686210": {"success": false}}));
        assert!(matches!(
            dlc_base(&http, &mut cache, &HashSet::new(), 686210),
            DlcBase::Unknown
        ));
        let title = "Fable Rush - Soundtrack (DLC)";
        cache.knows_search(&sites::guess_base_game_name(title).unwrap(), Some(196430));
        cache.knows(
            196430,
            sites::SteamAppInfo {
                name: "Base Game".into(),
                app_type: "game".into(),
                is_free: false,
                fullgame_appid: None,
            },
        );
        let giveaway = |title: &str| giveaways::Giveaway {
            id: "giveawaysu:1273".into(),
            source: "GiveAway.su",
            title: title.into(),
            url: "https://giveaway.su/giveaway/view/1273".into(),
            appid: Some(686210),
            license_appid: None,
            text: String::new(),
        };
        let dlc = listed_checked(
            giveaway(title),
            title.into(),
            &http,
            &mut cache,
            &HashSet::new(),
        );
        assert_eq!(
            dlc.pre_status,
            Some((
                Status::NotFree,
                "유료 본편(Base Game app/196430) 미보유 DLC".into()
            ))
        );
        let game = listed_checked(
            giveaway("Some Game"),
            "Some Game".into(),
            &http,
            &mut cache,
            &HashSet::new(),
        );
        assert_eq!(game.pre_status, None);
        assert_eq!(
            game.claim_url.as_deref(),
            Some("https://giveaway.su/giveaway/view/1273")
        );
    }

    #[test]
    fn a_license_whose_appdetails_are_unavailable_is_still_asked_of_asf() {
        let (base, requests) = fake_http::serve(|_, _, _| {
            (
                200,
                serde_json::json!({"Success": true, "Message": "", "Result": ""}).to_string(),
            )
        });
        let asf = asf_at(&base);
        let http = reqwest::blocking::Client::new();
        let mut cache = sites::SteamCache::default();
        cache.knows_appdetails(1788140, &serde_json::json!({"1788140": {"success": false}}));
        let mut owned = HashSet::new();
        let mut refused = BTreeSet::new();
        let mut left = 1;
        claim_licenses_smart(
            &http,
            &mut cache,
            &asf,
            &mut owned,
            &mut refused,
            &["a/1788140".into()],
            &mut left,
            false,
        )
        .unwrap();
        assert_eq!(left, 0);
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn givee_migration_does_not_fetch_an_ended_raffle_with_install_prize_text() {
        let raffle = "https://givee.club/en/event/1515";
        let mut state = State {
            offers: vec![runner_offer("givee:1515", raffle, Status::Tracking)],
            ..State::default()
        };
        let mut fetched = Vec::new();
        migrate_givee_promos(
            &mut state,
            |url| {
                fetched.push(url.to_owned());
                Ok(if url == raffle {
                    r#"<a href="steam://install/1444570">Prize</a>"#.into()
                } else {
                    "All active giveaways".into()
                })
            },
            &mut Vec::new(),
        );
        assert_eq!(fetched, ["https://givee.club/en"]);
        assert_eq!(state.offers[0].claim_url.as_deref(), Some(raffle));
        assert!(state.held.is_empty());
    }

    #[test]
    fn givee_migration_retries_transient_http_errors_once_but_not_missing_pages() {
        let (base, requests) = fake_http::serve(|_, target, _| match target {
            "/gone" => (404, String::new()),
            _ => (503, String::new()),
        });
        let browser = net::Browser::bound_to(std::net::Ipv4Addr::LOCALHOST.into()).unwrap();
        for path in ["/gone", "/unavailable"] {
            assert!(
                fetch_migration_page(|url| browser.get(url, None), &format!("{base}{path}"))
                    .is_err()
            );
        }
        assert_eq!(requests.lock().unwrap().len(), 3);
    }

    #[test]
    fn givee_migration_stays_open_after_a_transient_failure_but_not_after_a_removed_event() {
        let promo = "https://givee.club/en/event/38";
        let list = r#"All active giveaways
            <a href="/event/38"><i class="event-platform-steam event-type-icon-giveaway"></i>Promo <span>instant reward</span></a>"#;
        let (base, _) = fake_http::serve(move |_, target, _| match target {
            "/list" => (200, list.to_string()),
            "/gone" => (404, String::new()),
            _ => (503, String::new()),
        });
        let browser = net::Browser::bound_to(std::net::Ipv4Addr::LOCALHOST.into()).unwrap();
        let run = |list_path: &str, event_path: &str| {
            let mut state = State {
                offers: vec![runner_offer("givee:38", promo, Status::Tracking)],
                ..State::default()
            };
            let done = migrate_givee_promos(
                &mut state,
                |url| {
                    let path = if url == promo { event_path } else { list_path };
                    if path == "/challenge" {
                        anyhow::bail!("{url} answered with a bot challenge instead of the page");
                    }
                    browser.get(&format!("{base}{path}"), None)
                },
                &mut Vec::new(),
            );
            (done, state.offers[0].claim_url.clone())
        };
        let kept = Some(promo.to_string());
        assert_eq!(
            run("/unavailable", "/gone"),
            (false, kept.clone()),
            "list down"
        );
        assert_eq!(
            run("/list", "/unavailable"),
            (false, kept.clone()),
            "event down"
        );
        assert_eq!(
            run("/challenge", "/gone"),
            (false, kept.clone()),
            "list challenged"
        );
        assert_eq!(
            run("/list", "/challenge"),
            (false, kept.clone()),
            "event challenged"
        );
        assert_eq!(run("/list", "/gone"), (true, kept), "event removed");
    }

    /// A vault on a fresh file of its own.
    fn fresh_vault(name: &str) -> KeyVault {
        let path =
            std::env::temp_dir().join(format!("taskbot-{name}-vault-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        KeyVault::load(&path).unwrap()
    }

    /// Merges `results` as the runner's file, with a fresh vault it returns.
    fn merge_results(name: &str, results: &str, asf: &Asf, state: &mut State) -> KeyVault {
        let mut vault = fresh_vault(name);
        merge_results_into(name, results, asf, state, &mut vault);
        vault
    }

    fn merge_results_into(
        name: &str,
        results: &str,
        asf: &Asf,
        state: &mut State,
        vault: &mut KeyVault,
    ) {
        let path = std::env::temp_dir().join(format!("taskbot-{name}-{}.json", std::process::id()));
        std::fs::write(&path, results).unwrap();
        let (mut keys_left, mut limited) = (limits().max_keys_per_run, false);
        let merged = merge_taskbot(
            &path,
            asf,
            state,
            vault,
            &mut keys_left,
            &mut limited,
            false,
        );
        std::fs::remove_file(&path).unwrap();
        let _ = std::fs::remove_file(&vault.path);
        merged.unwrap();
    }

    #[test]
    fn a_runner_key_steam_refuses_is_kept_for_the_owner_and_a_taken_one_is_not() {
        let results = r#"[{"url":"https://opquests.com/quests/411","status":"claimed","key":"Q7RZK-4M2PX-9WBTD","detail":"","at":1}]"#;
        let open = || State {
            offers: vec![runner_offer("opquests:411", "https://opquests.com/quests/411", Status::Tracking)],
            ..State::default()
        };
        let mut refused = open();
        let vault = merge_results(
            "dlc",
            results,
            &fake_asf(Some("Fail/DoesNotOwnRequiredApp")),
            &mut refused,
        );
        assert_eq!(refused.offers[0].status, Status::Failed);
        let kept: Vec<_> = vault
            .owner_keys()
            .into_iter()
            .map(|k| (k.id, k.key, k.kind))
            .collect();
        assert_eq!(
            kept,
            [(
                "opquests:411".to_string(),
                "Q7RZK-4M2PX-9WBTD".to_string(),
                owner_keys::Kind::SteamManual
            )]
        );

        let mut taken = open();
        let vault = merge_results("dlc-taken", results, &fake_asf(Some("OK")), &mut taken);
        assert_eq!(taken.offers[0].status, Status::Claimed);
        assert!(vault.owner_keys().is_empty());
    }

    #[test]
    fn a_refused_runner_key_is_kept_beside_a_key_its_offer_already_keeps() {
        let results = r#"[{"url":"https://opquests.com/quests/411","status":"claimed","key":"Q7RZK-4M2PX-9WBTD","detail":"","at":1}]"#;
        let mut state = State {
            offers: vec![runner_offer("opquests:411", "https://opquests.com/quests/411", Status::Failed)],
            ..State::default()
        };
        let mut vault = fresh_vault("dlc-beside");
        vault
            .keep("opquests:411", KeptKey::of(&state.offers[0], "AAAAA-BBBBB-CCCCC"))
            .unwrap();
        vault.refuse("opquests:411").unwrap();
        merge_results_into(
            "dlc-beside",
            results,
            &fake_asf(Some("Fail/DoesNotOwnRequiredApp")),
            &mut state,
            &mut vault,
        );
        let mut kept: Vec<_> = vault.owner_keys().into_iter().map(|k| (k.id, k.key)).collect();
        kept.sort();
        assert_eq!(
            kept,
            [
                ("opquests:411".to_string(), "AAAAA-BBBBB-CCCCC".to_string()),
                ("opquests:411#1".to_string(), "Q7RZK-4M2PX-9WBTD".to_string()),
            ]
        );
    }

    #[test]
    fn only_a_key_steam_took_counts_as_owned_and_a_refused_one_fails_with_asfs_reason() {
        let results = r#"[{"url":"https://gleam.io/abc/x","status":"claimed","key":"Q7RZK-4M2PX-9WBTD","detail":"","at":1}]"#;
        let mut refused = State {
            offers: vec![runner_offer(
                "open",
                "https://gleam.io/abc/x",
                Status::NeedsYou,
            )],
            ..State::default()
        };
        merge_results(
            "refused",
            results,
            &fake_asf(Some("InvalidKey")),
            &mut refused,
        );
        assert_eq!(refused.offers[0].status, Status::Failed);
        assert!(refused.offers[0].detail.contains("InvalidKey"));
        assert!(refused.tried_keys.is_empty());

        let mut taken = State {
            offers: vec![runner_offer(
                "open",
                "https://gleam.io/abc/x",
                Status::NeedsYou,
            )],
            ..State::default()
        };
        merge_results("taken", results, &fake_asf(Some("OK")), &mut taken);
        assert_eq!(taken.offers[0].status, Status::Claimed);
        assert!(taken.tried_keys.contains(&key_id("Q7RZK-4M2PX-9WBTD")));
    }

    #[test]
    fn already_purchased_is_owned_and_stashed_without_exposing_the_key_in_state() {
        let path =
            std::env::temp_dir().join(format!("already-purchased-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let source = runner_offer(
            "keylol:owned-key",
            "https://keylol.com/t9-1-1",
            Status::NeedsYou,
        );
        let mut state = State::default();
        state.stash = key_stash::Stash::load(&path).unwrap();
        let (mut left, mut limited) = (1, false);
        let redeemed = redeem_keys(
            &fake_asf(Some("AlreadyPurchased")),
            &mut state,
            &source,
            &["Q7RZK-4M2PX-9WBTD".into()],
            &mut left,
            &mut limited,
            false,
        )
        .unwrap();
        assert!(redeemed.owned);
        assert_eq!(redeemed.status(), Status::Owned);
        assert!(state.tried_keys.contains(&key_id("Q7RZK-4M2PX-9WBTD")));
        state.stash.sync_public(&mut state.offers);
        let public = serde_json::to_string(&state).unwrap();
        assert!(!public.contains("Q7RZK-4M2PX-9WBTD"));
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("Q7RZK-4M2PX-9WBTD")
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn owner_view_contains_all_kept_sources_but_state_contains_no_full_key() {
        let dir = std::env::temp_dir().join(format!("owner-view-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stash_path = dir.join("stashed-keys.json");
        let mut state = State::default();
        state.stash = key_stash::Stash::load(&stash_path).unwrap();
        let offer = runner_offer(
            "fanatical:owned",
            "https://www.fanatical.com/en/game/example",
            Status::NeedsYou,
        );
        state
            .stash
            .record(
                &offer,
                "ABCDE-FGHIJ-KLMNO",
                "<main> Status: AlreadyPurchased | Items: [1, Example Game]",
                100,
            )
            .unwrap();
        let mut vault = KeyVault::load(&dir.join(REVEALED_KEYS_FILE)).unwrap();
        let mut kept = KeptKey::of(&offer, "PQRST-UVWXY-ZABCD");
        kept.owner_kind = Some(owner_keys::Kind::SteamAlreadyOwned);
        kept.refused = true;
        vault.keys.insert("fanatical:owned".into(), kept);
        let mut sg = steamgifts::Vault::load(&dir.join(steamgifts::KEYS_FILE)).unwrap();
        let mut gog = KeptKey::of(&offer, "VWXYZ-ABCDE-FGHIJ");
        gog.owner_kind = Some(owner_keys::Kind::Gog);
        gog.refused = true;
        sg.keys.insert("steamgifts-orphan:c1:12345678".into(), gog);
        publish_owner_keys(
            &dir,
            &state.stash,
            &vault,
            &sg,
            &state.offers,
            &owner_keys::Ledger::default(),
        )
        .unwrap();
        let raw = std::fs::read_to_string(dir.join(owner_keys::VIEW_FILE)).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(doc["items"].as_array().unwrap().len(), 3);
        assert!(raw.contains("steam_already_owned"));
        assert!(raw.contains("gog"));
        let public = serde_json::to_string(&state).unwrap();
        for key in [
            "ABCDE-FGHIJ-KLMNO",
            "PQRST-UVWXY-ZABCD",
            "VWXYZ-ABCDE-FGHIJ",
        ] {
            assert!(!public.contains(key));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A request in the shape avr's handler writes: one file per request, never rewritten.
    fn owner_command(dir: &Path, id: &str, kind: &str, target: &str) {
        std::fs::write(
            dir.join(format!("commands/{id}.json")),
            format!(r#"{{"schema_version":2,"id":"{id}","kind":"{kind}","ids":["{target}"]}}"#),
        )
        .unwrap();
    }

    fn owner_view(dir: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(dir.join(owner_keys::VIEW_FILE)).unwrap())
            .unwrap()
    }

    #[test]
    fn owner_giveaway_command_marks_only_the_requested_kept_key() {
        let dir =
            std::env::temp_dir().join(format!("owner-giveaway-command-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("commands")).unwrap();
        std::fs::create_dir_all(dir.join("jobs")).unwrap();
        std::fs::create_dir_all(dir.join("results")).unwrap();
        let stash_path = dir.join(key_stash::FILE);
        let offer = runner_offer(
            "keylol:manual",
            "https://keylol.com/t9-1-1",
            Status::NeedsYou,
        );
        let mut stash = key_stash::Stash::load(&stash_path).unwrap();
        assert!(
            stash
                .record(
                    &offer,
                    "ABCDE-FGHIJ-KLMNO",
                    "<main> Status: AlreadyPurchased | Items: [113572, Conclusion]",
                    100
                )
                .unwrap()
        );
        let mut saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&stash_path).unwrap()).unwrap();
        let hash = saved["keys"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        saved["keys"][&hash]["region"] = serde_json::json!("Global");
        saved["keys"][&hash]["cv"] = serde_json::json!("full");
        saved["keys"][&hash]["app_ids"] = serde_json::json!([440]);
        saved["region_evidence"][&hash] = serde_json::json!({"package_id":113572,"source":"pics_run_countries","raw_codes":[],"read_at":1});
        std::fs::write(&stash_path, serde_json::to_vec(&saved).unwrap()).unwrap();
        owner_command(&dir, "giveaway-1", "giveaway", &format!("key-stash:{hash}"));
        apply_owner_key_commands(&dir, &dir, &dir.join("state.json"), &dir).unwrap();
        assert_eq!(owner_view(&dir)["commands"]["giveaway-1"], "done");
        let loaded = key_stash::Stash::load(&stash_path).unwrap();
        let listed = loaded.owner_keys();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, format!("key-stash:{hash}"));
        assert!(listed[0].giveaway.manual_allowed);
        let persisted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&stash_path).unwrap()).unwrap();
        assert_eq!(persisted["keys"][&hash]["owner_requested"], true);
        let view: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(owner_keys::VIEW_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(view["items"][0]["giveaway"]["state"], "waiting");
        assert_eq!(view["items"][0]["giveaway"]["manual_allowed"], true);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mark_used_removes_every_vault_copy_and_withdraws_an_inflight_create() {
        let dir =
            std::env::temp_dir().join(format!("owner-used-all-copies-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("commands")).unwrap();
        std::fs::create_dir_all(dir.join("jobs")).unwrap();
        std::fs::create_dir_all(dir.join("results")).unwrap();
        let offer = runner_offer("keylol:9", "https://keylol.com/t9-1-1", Status::NeedsYou);
        let key = "ABCDE-FGHIJ-KLMNO";
        let stash_path = dir.join(key_stash::FILE);
        let mut stash = key_stash::Stash::load(&stash_path).unwrap();
        stash
            .record(
                &offer,
                key,
                "<main> Status: AlreadyPurchased | Items: [113572, Conclusion]",
                100,
            )
            .unwrap();
        let mut saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&stash_path).unwrap()).unwrap();
        let hash = saved["keys"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        saved["keys"][&hash]["state"] = serde_json::json!("creating");
        saved["keys"][&hash]["job"] = serde_json::json!("create");
        saved["keys"][&hash]["create_attempt"] = serde_json::json!(1);
        saved["keys"][&hash]["owner_requested"] = serde_json::json!(true);
        std::fs::write(&stash_path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let mut kept = KeptKey::of(&offer, key);
        kept.refused = true;
        kept.owner_kind = Some(owner_keys::Kind::SteamAlreadyOwned);
        let mut revealed = KeyVault::load(&dir.join(REVEALED_KEYS_FILE)).unwrap();
        revealed.keys.insert("keylol:9".into(), kept.clone());
        revealed.save().unwrap();
        let mut sg = steamgifts::Vault::load(&dir.join(steamgifts::KEYS_FILE)).unwrap();
        sg.keys.insert("steamgifts-orphan:c1:12345678".into(), kept);
        std::fs::write(
            dir.join(steamgifts::KEYS_FILE),
            serde_json::to_vec(&sg).unwrap(),
        )
        .unwrap();
        std::fs::write(key_stash::jobs_path(&dir), format!(r#"{{"version":2,"jobs":[{{"id":"{hash}","action":"create","attempt":1,"app_id":440,"name":"Conclusion","region":"Global","key":"{key}"}}]}}"#)).unwrap();
        std::fs::write(key_stash::results_path(&dir), format!(r#"[{{"id":"{hash}","action":"reconcile","attempt":1,"ok":true,"outcome":"not_created"}}]"#)).unwrap();
        owner_command(&dir, "used-1", "used", "keylol:9");
        apply_owner_key_commands(&dir, &dir, &dir.join("state.json"), &dir).unwrap();
        assert_eq!(owner_view(&dir)["commands"]["used-1"], "done");
        let stash = key_stash::Stash::load(&stash_path).unwrap();
        assert!(stash.owner_keys().is_empty());
        assert!(
            KeyVault::load(&dir.join(REVEALED_KEYS_FILE))
                .unwrap()
                .keys
                .is_empty()
        );
        assert!(
            steamgifts::Vault::load(&dir.join(steamgifts::KEYS_FILE))
                .unwrap()
                .keys
                .is_empty()
        );
        let jobs: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(key_stash::jobs_path(&dir)).unwrap())
                .unwrap();
        assert_eq!(jobs["jobs"], serde_json::json!([]));
        let view: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(owner_keys::VIEW_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(view["items"], serde_json::json!([]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mark_used_keeps_the_command_until_an_indeterminate_create_is_reconciled() {
        let dir = std::env::temp_dir().join(format!("owner-used-reconcile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("commands")).unwrap();
        std::fs::create_dir_all(dir.join("jobs")).unwrap();
        std::fs::create_dir_all(dir.join("results")).unwrap();
        let offer = runner_offer("keylol:9", "https://keylol.com/t9-1-1", Status::NeedsYou);
        let stash_path = dir.join(key_stash::FILE);
        let mut stash = key_stash::Stash::load(&stash_path).unwrap();
        stash
            .record(
                &offer,
                "ABCDE-FGHIJ-KLMNO",
                "<main> Status: AlreadyPurchased | Items: [113572, Conclusion]",
                100,
            )
            .unwrap();
        let mut saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&stash_path).unwrap()).unwrap();
        let hash = saved["keys"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        saved["keys"][&hash]["state"] = serde_json::json!("creating");
        saved["keys"][&hash]["job"] = serde_json::json!("create");
        saved["keys"][&hash]["create_attempt"] = serde_json::json!(1);
        std::fs::write(&stash_path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let mut kept = KeptKey::of(&offer, "ABCDE-FGHIJ-KLMNO");
        kept.refused = true;
        kept.owner_kind = Some(owner_keys::Kind::SteamAlreadyOwned);
        let mut revealed = KeyVault::load(&dir.join(REVEALED_KEYS_FILE)).unwrap();
        revealed.keys.insert("keylol:9".into(), kept);
        revealed.save().unwrap();
        owner_command(&dir, "used-1", "used", "keylol:9");
        apply_owner_key_commands(&dir, &dir, &dir.join("state.json"), &dir).unwrap();
        assert_eq!(
            key_stash::Stash::load(&stash_path)
                .unwrap()
                .owner_keys()
                .len(),
            1
        );
        let jobs: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(key_stash::jobs_path(&dir)).unwrap())
                .unwrap();
        assert_eq!(jobs["jobs"][0]["action"], "reconcile");
        let view = owner_view(&dir);
        assert_eq!(
            view["commands"]["used-1"], "pending",
            "removal is not reported until reconciled"
        );
        assert_eq!(
            view["items"],
            serde_json::json!([]),
            "the used key is never listed again"
        );
        std::fs::write(key_stash::results_path(&dir), format!(r#"[{{"id":"{hash}","action":"reconcile","attempt":1,"ok":true,"outcome":"not_created"}}]"#)).unwrap();
        apply_owner_key_commands(&dir, &dir, &dir.join("state.json"), &dir).unwrap();
        assert!(
            key_stash::Stash::load(&stash_path)
                .unwrap()
                .owner_keys()
                .is_empty()
        );
        assert_eq!(owner_view(&dir)["commands"]["used-1"], "done");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_used_key_that_comes_back_in_another_vault_is_removed_again() {
        let dir = std::env::temp_dir().join(format!("owner-used-returns-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("commands")).unwrap();
        std::fs::create_dir_all(dir.join("jobs")).unwrap();
        std::fs::create_dir_all(dir.join("results")).unwrap();
        let offer = runner_offer("keylol:9", "https://keylol.com/t9-1-1", Status::NeedsYou);
        let mut kept = KeptKey::of(&offer, "ABCDE-FGHIJ-KLMNO");
        kept.refused = true;
        kept.owner_kind = Some(owner_keys::Kind::SteamAlreadyOwned);
        let mut revealed = KeyVault::load(&dir.join(REVEALED_KEYS_FILE)).unwrap();
        revealed.keys.insert("keylol:9".into(), kept.clone());
        revealed.save().unwrap();
        owner_command(&dir, "used-1", "used", "keylol:9");
        apply_owner_key_commands(&dir, &dir, &dir.join("state.json"), &dir).unwrap();
        assert!(
            KeyVault::load(&dir.join(REVEALED_KEYS_FILE))
                .unwrap()
                .keys
                .is_empty()
        );
        let mut sg = steamgifts::Vault::load(&dir.join(steamgifts::KEYS_FILE)).unwrap();
        sg.keys.insert("steamgifts-orphan:c9:abcdef12".into(), kept);
        std::fs::write(
            dir.join(steamgifts::KEYS_FILE),
            serde_json::to_vec(&sg).unwrap(),
        )
        .unwrap();
        apply_owner_key_commands(&dir, &dir, &dir.join("state.json"), &dir).unwrap();
        assert!(
            steamgifts::Vault::load(&dir.join(steamgifts::KEYS_FILE))
                .unwrap()
                .keys
                .is_empty()
        );
        assert_eq!(owner_view(&dir)["items"], serde_json::json!([]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_consumed_giveaway_request_is_not_reapplied_after_reconciliation() {
        let dir = std::env::temp_dir().join(format!("owner-command-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("commands")).unwrap();
        std::fs::create_dir_all(dir.join("jobs")).unwrap();
        std::fs::create_dir_all(dir.join("results")).unwrap();
        let stash_path = dir.join(key_stash::FILE);
        let mut stash = key_stash::Stash::load(&stash_path).unwrap();
        let offer = runner_offer(
            "keylol:manual",
            "https://keylol.com/t9-1-1",
            Status::NeedsYou,
        );
        stash
            .record(
                &offer,
                "ABCDE-FGHIJ-KLMNO",
                "<main> Status: AlreadyPurchased | Items: [113572, Conclusion]",
                100,
            )
            .unwrap();
        let mut saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&stash_path).unwrap()).unwrap();
        let hash = saved["keys"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        owner_command(&dir, "giveaway-1", "giveaway", &format!("key-stash:{hash}"));
        apply_owner_key_commands(&dir, &dir, &dir.join("state.json"), &dir).unwrap();
        saved["keys"][&hash]["owner_requested"] = serde_json::json!(false);
        std::fs::write(&stash_path, serde_json::to_vec(&saved).unwrap()).unwrap();
        apply_owner_key_commands(&dir, &dir, &dir.join("state.json"), &dir).unwrap();
        let loaded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&stash_path).unwrap()).unwrap();
        assert_eq!(
            loaded["keys"][&hash]["owner_requested"], false,
            "a done request is not applied again"
        );
        owner_command(&dir, "giveaway-2", "giveaway", &format!("key-stash:{hash}"));
        apply_owner_key_commands(&dir, &dir, &dir.join("state.json"), &dir).unwrap();
        let loaded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&stash_path).unwrap()).unwrap();
        assert_eq!(loaded["keys"][&hash]["owner_requested"], true);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_steamgifts_win_becomes_one_offer_whose_key_steam_takes() {
        let won = |at| {
            json!([{ "url": "https://www.steamgifts.com/giveaway/AbC12/game", "status": "claimed", "key": "Q7RZK-4M2PX-9WBTD", "detail": "Game", "at": at }])
                .to_string()
        };
        let mut state = State::default();
        merge_results("sg", &won(1), &fake_asf(Some("OK")), &mut state);
        merge_results("sg-again", &won(2), &fake_asf(Some("OK")), &mut state);
        assert_eq!(state.offers.len(), 1);
        let o = &state.offers[0];
        assert_eq!(
            (o.id.as_str(), o.source.as_str(), o.title.as_str(), o.status),
            ("steamgifts:AbC12", "SteamGifts", "Game", Status::Claimed)
        );
        assert_eq!(o.keys, [mask("Q7RZK-4M2PX-9WBTD")]);

        let pass = r#"[{"url":"https://www.steamgifts.com/giveaways/won","status":"claimed","detail":"entered 3","at":1}]"#;
        let mut quiet = State::default();
        merge_results("sg-pass", pass, &asf_at("http://127.0.0.1:9"), &mut quiet);
        assert!(quiet.offers.is_empty());
    }

    #[test]
    fn a_givee_key_won_after_its_event_left_the_list_is_redeemed() {
        // givee events 1531 and 1533 (2026-12-21): drawn after the list dropped their offers.
        let won = json!([{ "url": "https://givee.club/en/event/1531", "status": "claimed", "key": "Q7RZK-4M2PX-9WBTD", "detail": "raffle won", "at": 1 }]).to_string();
        let mut state = State::default();
        merge_results("givee", &won, &fake_asf(Some("OK")), &mut state);
        merge_results("givee-again", &won, &fake_asf(Some("OK")), &mut state);
        assert_eq!(state.offers.len(), 1);
        let o = &state.offers[0];
        assert_eq!(
            (o.id.as_str(), o.source.as_str(), o.status),
            ("givee:1531", "Givee.Club", Status::Claimed)
        );
        assert_eq!(o.keys, [mask("Q7RZK-4M2PX-9WBTD")]);

        // No offer from a row without a real key.
        for row in [
            r#"[{"url":"https://givee.club/en/event/1549","status":"entered","detail":"entered","at":1}]"#,
            r#"[{"url":"https://givee.club/en/event/1550","status":"claimed","key":"","detail":"raffle won","at":1}]"#,
        ] {
            let mut quiet = State::default();
            merge_results("givee-keyless", row, &asf_at("http://127.0.0.1:9"), &mut quiet);
            assert!(quiet.offers.is_empty(), "{row}");
        }
        assert_eq!(givee_event("https://givee.club/event/1533").as_deref(), Some("1533"));
        assert_eq!(givee_event("https://www.givee.club/ru/event/1533?x=1").as_deref(), Some("1533"));
        for url in [
            "https://evil.example/givee.club/en/event/1",
            "https://givee.club/en/profile?next=/event/1234",
        ] {
            assert_eq!(givee_event(url), None, "{url}");
        }
    }

    #[test]
    fn a_runner_result_reaches_every_offer_on_its_link_and_never_overwrites_a_newer_word() {
        let asf = asf_at("http://127.0.0.1:9");
        let mut state = State {
            offers: vec![
                runner_offer("a", "https://gleam.io/abc/x", Status::NeedsYou),
                runner_offer("b", "https://Gleam.io/abc/x/#enter", Status::Notified),
            ],
            ..State::default()
        };
        let results = r#"[{"url":"https://gleam.io/abc/x","status":"failed","key":null,"detail":"gone","at":1}]"#;
        merge_results("every", results, &asf, &mut state);
        for o in &state.offers {
            assert_eq!(
                (o.status, o.detail.as_str()),
                (Status::Failed, "브라우저 러너: gone")
            );
        }
        state.offers[0].status = Status::NeedsYou;
        state.offers[0].detail = "newer".into();
        merge_results("again", results, &asf, &mut state);
        assert_eq!(
            (state.offers[0].status, state.offers[0].detail.as_str()),
            (Status::NeedsYou, "newer")
        );
    }

    #[test]
    fn an_entered_raffle_waits_for_its_draw_then_takes_the_win_or_the_loss() {
        const EVENT: &str = "https://givee.club/en/event/1525";
        let row = |status: &str, key: Option<&str>, detail: &str, at: u64| {
            json!([{ "url": EVENT, "status": status, "key": key, "detail": detail, "at": at }])
                .to_string()
        };
        let asf = fake_asf(Some("OK"));
        let mut lost = State {
            offers: vec![runner_offer("givee:1525", EVENT, Status::NeedsYou)],
            ..State::default()
        };
        merge_results(
            "entered",
            &row("entered", None, "entered", 1),
            &asf,
            &mut lost,
        );
        assert_eq!(lost.offers[0].status, Status::Entered);
        merge_results("lost", &row("lost", None, "no win", 2), &asf, &mut lost);
        assert_eq!(lost.offers[0].status, Status::Lost);
        merge_results(
            "after",
            &row("claimed", Some("Q7RZK-4M2PX-9WBTD"), "", 3),
            &asf,
            &mut lost,
        );
        assert_eq!(lost.offers[0].status, Status::Lost);

        let mut won = State {
            offers: vec![runner_offer("givee:1525", EVENT, Status::Entered)],
            ..State::default()
        };
        merge_results(
            "won",
            &row("claimed", Some("Q7RZK-4M2PX-9WBTD"), "won", 4),
            &asf,
            &mut won,
        );
        assert_eq!(won.offers[0].status, Status::Claimed);
        assert!(won.tried_keys.contains(&key_id("Q7RZK-4M2PX-9WBTD")));
    }

    fn community_tiles() -> Vec<stores::AwaCommunityGiveaway> {
        let page = |raw: &str| stores::parse_awa_community_page(&serde_json::from_str(raw).unwrap());
        let mut all = page(include_str!("../tests/fixtures/awa-community/tiles-page1.json"));
        all.extend(page(include_str!("../tests/fixtures/awa-community/tiles-page2.json")));
        all
    }

    fn awa_with(tier: u64, community: Result<Vec<stores::AwaCommunityGiveaway>, String>) -> stores::Alienware {
        stores::Alienware {
            account: stores::AwaAccount {
                arp: 0,
                tier,
                game_purchased: false,
                purchases: HashSet::new(),
            },
            vault: Vec::new(),
            assigned_keys: Vec::new(),
            community,
        }
    }

    const COMMUNITY: &str = "https://www.alienwarearena.com/community-giveaways/2176900";

    #[test]
    fn open_community_giveaways_within_the_tier_are_queued_once_and_stay_off_the_owner_list() {
        let at = sites::parse_iso_utc("2026-12-12T12:00:00").unwrap();
        let mut errors = Vec::new();
        let mut state = State::default();
        let awa = awa_with(1, Ok(community_tiles()));
        list_awa_community(&mut state, &awa, at, &mut errors);
        assert_eq!(
            state
                .offers
                .iter()
                .map(|o| (o.id.as_str(), o.url.as_str(), o.status))
                .collect::<Vec<_>>(),
            [("awa-community:2176900", COMMUNITY, Status::Tracking)],
            "tier 4 and closed giveaways are not queued"
        );
        assert!(errors.is_empty());

        // The runner's word is never overwritten by another listing.
        state.offers[0].status = Status::Lost;
        list_awa_community(&mut state, &awa, at, &mut errors);
        assert_eq!(state.offers.len(), 1);
        assert_eq!(state.offers[0].status, Status::Lost);

        let mut high = State::default();
        list_awa_community(&mut high, &awa_with(4, Ok(community_tiles())), at, &mut errors);
        assert_eq!(high.offers.len(), 2);

        let mut late = State::default();
        let after_close = sites::parse_iso_utc("2026-12-14T20:00:00").unwrap();
        list_awa_community(&mut late, &awa, after_close, &mut errors);
        assert!(late.offers.is_empty(), "an ended giveaway is not queued");

        let mut unread = State::default();
        list_awa_community(&mut unread, &awa_with(1, Err("503".into())), at, &mut errors);
        assert!(unread.offers.is_empty());
        assert_eq!(errors.len(), 1);

        // With no runner row yet, and with rows that wait on the runner, the offer is not a to-do.
        let mut fresh = State::default();
        list_awa_community(&mut fresh, &awa, at, &mut errors);
        sort_owner_list(&mut fresh, &HashMap::new());
        assert_eq!(status_of(&fresh, "awa-community:2176900"), Status::Tracking);
        for (status, retry, signin) in [
            ("tracking", true, None),
            ("failed", true, None),
            ("needs_you", true, None),
            ("needs_you", true, Some("alienware")),
        ] {
            let mut state = fresh_state();
            let rows = json!([{ "url": COMMUNITY, "status": status, "key": null,
                "detail": "x", "at": 1, "retry_at": retry.then_some(4_000_000_000u64), "signin": signin }])
            .to_string();
            merge_results("awacg-wait", &rows, &asf_at("http://127.0.0.1:9"), &mut state);
            sort_owner_list(&mut state, &parse_runner_rows(&rows).unwrap());
            assert_eq!(status_of(&state, "awa-community:2176900"), Status::Tracking, "{status} {signin:?}");
        }
    }

    fn fresh_state() -> State {
        let mut state = State::default();
        list_awa_community(
            &mut state,
            &awa_with(1, Ok(community_tiles())),
            sites::parse_iso_utc("2026-12-12T12:00:00").unwrap(),
            &mut Vec::new(),
        );
        state
    }

    #[test]
    fn an_entered_community_giveaway_waits_for_its_draw_then_takes_the_win_or_the_loss() {
        let row = |status: &str, key: Option<&str>, at: u64| {
            json!([{ "url": COMMUNITY, "status": status, "key": key, "detail": "d", "at": at }]).to_string()
        };
        let asf = fake_asf(Some("OK"));
        let mut state = fresh_state();
        merge_results("awacg-entered", &row("entered", None, 1), &asf, &mut state);
        assert_eq!(status_of(&state, "awa-community:2176900"), Status::Entered);
        sort_owner_list(&mut state, &HashMap::new());
        assert_eq!(status_of(&state, "awa-community:2176900"), Status::Entered);
        merge_results("awacg-lost", &row("lost", None, 2), &asf, &mut state);
        assert_eq!(status_of(&state, "awa-community:2176900"), Status::Lost);

        let mut won = fresh_state();
        merge_results("awacg-entered-won", &row("entered", None, 1), &asf, &mut won);
        merge_results("awacg-won", &row("claimed", Some("Q7RZK-4M2PX-9WBTD"), 3), &asf, &mut won);
        assert_eq!(status_of(&won, "awa-community:2176900"), Status::Claimed);
        assert!(won.tried_keys.contains(&key_id("Q7RZK-4M2PX-9WBTD")));
        assert_eq!(won.offers[0].keys, [mask("Q7RZK-4M2PX-9WBTD")]);

        let mut code = fresh_state();
        merge_results("awacg-entered-code", &row("entered", None, 1), &asf, &mut code);
        merge_results("awacg-code", &row("not_steam", None, 3), &asf, &mut code);
        assert_eq!(status_of(&code, "awa-community:2176900"), Status::NotSteam);
    }

    /// The runner's rows for `pages` (id, link, detail, revisit) applied to their offers, then the
    /// to-do list sorted with those rows.
    fn run_owner_list(state: &mut State, name: &str, pages: &[(&str, &str, &str, bool)]) {
        let rows: Vec<_> = pages
            .iter()
            .map(|(_, url, detail, revisit)| {
                json!({ "url": url, "status": "needs_you", "key": null, "detail": detail, "at": 1,
                        "retry_at": revisit.then_some(4_000_000_000u64) })
            })
            .collect();
        let rows = json!(rows).to_string();
        merge_results(name, &rows, &asf_at("http://127.0.0.1:9"), state);
        sort_owner_list(state, &parse_runner_rows(&rows).unwrap());
    }

    fn status_of(state: &State, id: &str) -> Status {
        state.offers.iter().find(|o| o.id == id).unwrap().status
    }

    fn waiting_offer(id: &str, url: &str, detail: &str) -> Offer {
        let mut o = runner_offer(id, url, Status::NeedsYou);
        o.detail = detail.into();
        o
    }

    #[test]
    fn the_to_do_list_keeps_only_the_last_check_before_a_steam_key_or_raffle_entry() {
        let pages = [
            (
                "su-key",
                "https://giveaway.su/giveaway/view/1",
                "captcha at Grab key on giveaway.su",
                false,
            ),
            (
                "givee-entry",
                "https://givee.club/en/event/2",
                "hCaptcha at Register entry on givee.club",
                false,
            ),
            (
                "keyhub-key",
                "https://key-hub.eu/giveaway/3",
                "reCAPTCHA on the page",
                false,
            ),
            (
                "gleam-key",
                "https://gleam.io/abc/some-game",
                "reCAPTCHA on the page",
                false,
            ),
            (
                "keyhub-early",
                "https://key-hub.eu/giveaway/4",
                "reCAPTCHA on the page",
                true,
            ),
            (
                "keyhub-failed",
                "https://key-hub.eu/giveaway/5",
                "reCAPTCHA on the page; auto-task: Error(603)",
                true,
            ),
            (
                "su-tasks",
                "https://giveaway.su/giveaway/view/6",
                "tasks open: Follow Steam curator",
                true,
            ),
            (
                "cloudflare",
                "https://opquests.com/quests/7",
                "Cloudflare check did not clear",
                true,
            ),
            (
                "humble",
                "https://www.humblebundle.com/store/some-game",
                "reCAPTCHA on the page",
                true,
            ),
            (
                "epic",
                "https://store.epicgames.com/en-US/p/some-game",
                "Epic Talon on the page",
                false,
            ),
            (
                "awa",
                "https://www.alienwarearena.com/ucf/show/2873521",
                sites::AWA_GIVEAWAY_DETAIL,
                false,
            ),
        ];
        let mut state = State {
            offers: pages
                .iter()
                .map(|(id, url, _, _)| runner_offer(id, url, Status::NeedsYou))
                .collect(),
            ..State::default()
        };
        let mut awa_unseen = waiting_offer(
            "awa-unseen",
            "https://www.alienwarearena.com/ucf/show/2873522",
            sites::AWA_GIVEAWAY_DETAIL,
        );
        awa_unseen.status = Status::Notified;
        state.offers.extend([
            awa_unseen,
            waiting_offer(
                "signin:epic",
                "https://store.epicgames.com/",
                "Epic sign-in needed",
            ),
            waiting_offer(
                "fanatical:x",
                "https://www.fanatical.com/en/game/some-game",
                "Fanatical 무료 결제(장바구니)는 직접 · 주문이 끝나면 키를 Steam에 자동 등록",
            ),
        ]);
        run_owner_list(&mut state, "owner-list", &pages);

        let listed: Vec<&str> = state
            .offers
            .iter()
            .filter(|o| matches!(o.status, Status::NeedsYou | Status::Notified))
            .map(|o| o.id.as_str())
            .collect();
        assert_eq!(
            listed,
            [
                "su-key",
                "givee-entry",
                "keyhub-key",
                "gleam-key",
                "epic",
                "awa"
            ]
        );
        for id in [
            "keyhub-early",
            "keyhub-failed",
            "su-tasks",
            "cloudflare",
            "humble",
            "awa-unseen",
            "signin:epic",
            "fanatical:x",
        ] {
            assert_eq!(status_of(&state, id), Status::Tracking, "{id}");
        }
        let detail = |id: &str| &state.offers.iter().find(|o| o.id == id).unwrap().detail;
        assert_eq!(detail("awa"), sites::AWA_GIVEAWAY_DETAIL);

        run_owner_list(
            &mut state,
            "owner-list-later",
            &[(
                "su-tasks",
                "https://giveaway.su/giveaway/view/6",
                "captcha at Grab key on giveaway.su",
                false,
            )],
        );
        assert_eq!(status_of(&state, "su-tasks"), Status::NeedsYou);
    }

    #[test]
    fn a_hidden_offer_nothing_revisits_is_closed_and_one_the_runner_revisits_stays_tracked() {
        let pages = [
            (
                "indiedb",
                "https://www.indiedb.com/giveaways/x",
                "gave up after 6 visits: tasks run, no key shown yet",
                false,
            ),
            (
                "keyhub-stuck",
                "https://key-hub.eu/giveaway/3",
                "reCAPTCHA on the page; auto-task: Key was not found",
                false,
            ),
            (
                "givee-email",
                "https://givee.club/en/event/5",
                "tasks open: Confirm account email | Wishlist this game on Steam store",
                true,
            ),
            (
                "gleam-entries",
                "https://gleam.io/cOVQx/some-steam-keys",
                "2/2 entries open: Complete This Action",
                true,
            ),
        ];
        let mut state = State {
            offers: pages
                .iter()
                .map(|(id, url, _, _)| runner_offer(id, url, Status::Tracking))
                .collect(),
            ..State::default()
        };
        state.offers.extend([
            waiting_offer(
                "opquests",
                "https://opquests.com/quests/11",
                "브라우저 러너가 처리할 배포",
            ),
            waiting_offer(
                "amd",
                "https://www.amd.com/en/gaming/promo",
                sites::EXTERNAL_DETAIL,
            ),
            runner_offer(
                "givee-entered",
                "https://givee.club/en/event/9",
                Status::Entered,
            ),
        ]);
        run_owner_list(&mut state, "stranded", &pages);

        for (id, want) in [
            ("indiedb", Status::Failed),
            ("keyhub-stuck", Status::Failed),
            ("amd", Status::Failed),
            ("givee-email", Status::Tracking),
            ("gleam-entries", Status::Tracking),
            ("opquests", Status::Tracking),
            ("givee-entered", Status::Entered),
        ] {
            assert_eq!(status_of(&state, id), want, "{id}");
        }
    }

    #[test]
    fn a_runner_failure_with_a_retry_stays_queued_until_its_retries_are_used_up() {
        const PAGE: &str = "https://freeru.cc/en/games/giveaways/games/bigrandomsteam";
        let failed = |retry_at: Option<u64>| {
            json!([{ "url": PAGE, "status": "failed", "key": null, "detail": "auto-task did not load on the page",
                     "at": 1, "retry_at": retry_at }])
            .to_string()
        };
        let mut state = State {
            offers: vec![runner_offer("freeru:x", PAGE, Status::Tracking)],
            ..State::default()
        };
        for (name, rows, want) in [
            ("retry", failed(Some(4_000_000_000)), Status::Tracking),
            ("given-up", failed(None), Status::Failed),
        ] {
            merge_results(name, &rows, &asf_at("http://127.0.0.1:9"), &mut state);
            sort_owner_list(&mut state, &parse_runner_rows(&rows).unwrap());
            assert_eq!(status_of(&state, "freeru:x"), want, "{name}");
        }
    }

    #[test]
    fn a_store_sign_in_stays_off_the_list_naming_the_jar_to_push() {
        let mut state = State {
            offers: vec![
                waiting_offer("signin:gog", "https://www.gog.com/", "GOG sign-in needed"),
                waiting_offer(
                    "keyhub:1",
                    "https://key-hub.eu/giveaway/1",
                    "브라우저 러너가 처리할 배포",
                ),
            ],
            ..State::default()
        };
        sort_owner_list(&mut state, &HashMap::new());
        let flags: Vec<_> = state
            .offers
            .iter()
            .map(|o| (o.id.as_str(), o.status, o.signin_site.as_deref()))
            .collect();
        assert_eq!(
            flags,
            [
                ("signin:gog", Status::Tracking, Some("gog")),
                ("keyhub:1", Status::Tracking, None),
            ]
        );
        let saved = serde_json::to_value(&state.offers[0]).unwrap();
        assert_eq!(saved["signin_site"], "gog");
    }

    #[test]
    fn a_runner_page_waiting_on_its_site_sign_in_stays_tracked_naming_the_jar() {
        let page = "https://key-hub.eu/giveaway/1";
        let mut state = State {
            offers: vec![waiting_offer(
                "keyhub:1",
                page,
                "브라우저 러너가 처리할 배포",
            )],
            ..State::default()
        };
        let signed_out = format!(
            r#"[{{"url":"{page}","status":"needs_you","detail":"sign in","retry_at":4000000000,"signin":"keyhub"}}]"#
        );
        sort_owner_list(&mut state, &parse_runner_rows(&signed_out).unwrap());
        let o = &state.offers[0];
        assert_eq!(
            (o.status, o.signin_site.as_deref()),
            (Status::Tracking, Some("keyhub"))
        );
        assert_eq!(serde_json::to_value(o).unwrap()["signin_site"], "keyhub");

        // Once a pushed jar lets the runner on, the flag goes.
        let on_its_way = format!(
            r#"[{{"url":"{page}","status":"failed","detail":"tasks open","retry_at":4000000000}}]"#
        );
        sort_owner_list(&mut state, &parse_runner_rows(&on_its_way).unwrap());
        let o = &state.offers[0];
        assert_eq!(
            (o.status, o.signin_site.as_deref()),
            (Status::Tracking, None)
        );

        // Gleam and Epic store pages signed out, as bridge 1.16.0 reports them.
        for (page, jar) in [
            ("https://gleam.io/jV2xh/dungeon-forge", "gleam"),
            ("https://store.epicgames.com/p/brawlhalla", "epicgames"),
        ] {
            let mut state = State {
                offers: vec![waiting_offer("x:1", page, "브라우저 러너가 처리할 배포")],
                ..State::default()
            };
            let row = format!(
                r#"[{{"url":"{page}","status":"needs_you","detail":"sign-in needed","retry_at":4000000000,"signin":"{jar}"}}]"#
            );
            sort_owner_list(&mut state, &parse_runner_rows(&row).unwrap());
            let o = &state.offers[0];
            assert_eq!(
                (o.status, o.signin_site.as_deref()),
                (Status::Tracking, Some(jar)),
                "{page}"
            );
        }
    }

    #[test]
    fn the_offer_cap_drops_settled_offers_before_any_still_in_play() {
        let offer = |id: String, status: Status, first_seen: u64| {
            let mut o = runner_offer(&id, "https://givee.club/en/event/1", status);
            o.first_seen = first_seen;
            o
        };
        let mut offers = vec![
            offer("entered".into(), Status::Entered, 1),
            offer("tracking".into(), Status::Tracking, 2),
        ];
        offers.extend(
            (0..limits().keep_offers as u64)
                .map(|i| offer(format!("claimed:{i}"), Status::Claimed, 10 + i)),
        );
        keep_recent(&mut offers, limits().keep_offers, &BTreeMap::new());

        assert_eq!(offers.len(), limits().keep_offers);
        let kept = |id: &str| offers.iter().any(|o| o.id == id);
        assert!(kept("entered") && kept("tracking"));
        assert!(!kept("claimed:0") && !kept("claimed:1"));
        assert!(kept(&format!("claimed:{}", limits().keep_offers - 1)));
    }

    // On 2026-12-10 the server's giveaway.su list ran 63 giveaways, and 46 of them had been dropped
    // as failed offers under the cap, so their retries never reached the runner.
    #[test]
    fn the_offer_cap_keeps_a_failed_offer_whose_giveaway_its_list_still_runs() {
        let offer = |id: String, url: &str, status: Status, first_seen: u64| {
            let mut o = runner_offer(&id, url, status);
            o.first_seen = first_seen;
            o
        };
        let mut offers = vec![
            offer(
                "giveawaysu:2034".into(),
                "https://giveaway.su/giveaway/view/2034",
                Status::Failed,
                1,
            ),
            offer(
                "giveawaysu:1100".into(),
                "https://giveaway.su/giveaway/view/1100",
                Status::Failed,
                2,
            ),
        ];
        offers.extend((0..limits().keep_offers as u64).map(|i| {
            offer(
                format!("claimed:{i}"),
                "https://givee.club/en/event/1",
                Status::Claimed,
                10 + i,
            )
        }));
        let mut running = BTreeMap::new();
        running.insert(
            "giveawaysu".to_string(),
            RunningList {
                read_at: 5,
                pages: ["https://giveaway.su/giveaway/view/2034".to_string()].into(),
            },
        );
        keep_recent(&mut offers, limits().keep_offers, &running);

        let kept = |id: &str| offers.iter().any(|o| o.id == id);
        assert!(kept("giveawaysu:2034"));
        assert!(!kept("giveawaysu:1100"));
        assert_eq!(offers.len(), limits().keep_offers);
        assert!(!kept("claimed:0"));

        // Once the list stops running it, the offer is settled like any other.
        running.get_mut("giveawaysu").unwrap().pages.clear();
        keep_recent(&mut offers, limits().keep_offers - 1, &running);
        assert!(!kept_in(&offers, "giveawaysu:2034"));
    }

    fn kept_in(offers: &[Offer], id: &str) -> bool {
        offers.iter().any(|o| o.id == id)
    }

    #[test]
    fn a_downgraded_state_reads_as_schema_4_with_every_offer_and_key() {
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(rename_all = "snake_case")]
        enum V4Status {
            Claimed,
            Owned,
            NotFree,
            RegionLocked,
            NotSteam,
            Failed,
            NeedsYou,
            Notified,
            Entered,
            Lost,
        }
        #[derive(Deserialize)]
        struct V4Offer {
            id: String,
            status: V4Status,
            keys: Vec<String>,
        }
        #[derive(Deserialize)]
        struct V4State {
            schema_version: u32,
            offers: Vec<V4Offer>,
            tried_keys: BTreeSet<String>,
        }
        let mut claimed =
            runner_offer("keyhub:2", "https://key-hub.eu/giveaway/2", Status::Claimed);
        claimed.keys = vec![mask("Q7RZK-4M2PX-9WBTD")];
        let state = State {
            schema_version: 5,
            offers: vec![
                runner_offer(
                    "giveawaysu:1",
                    "https://giveaway.su/giveaway/view/1",
                    Status::Tracking,
                ),
                claimed,
                runner_offer("givee:3", "https://givee.club/en/event/3", Status::Entered),
            ],
            tried_keys: [key_id("Q7RZK-4M2PX-9WBTD")].into(),
            ..State::default()
        };

        let old: V4State = serde_json::from_str(
            &downgrade_state(&serde_json::to_string(&state).unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(old.schema_version, 4);
        let rows: Vec<_> = old
            .offers
            .iter()
            .map(|o| (o.id.as_str(), &o.status, o.keys.clone()))
            .collect();
        assert_eq!(
            rows,
            [
                ("giveawaysu:1", &V4Status::NeedsYou, vec![]),
                (
                    "keyhub:2",
                    &V4Status::Claimed,
                    vec![mask("Q7RZK-4M2PX-9WBTD")]
                ),
                ("givee:3", &V4Status::Entered, vec![]),
            ]
        );
        assert_eq!(old.tried_keys, state.tried_keys);
    }

    #[test]
    fn key_and_token_shaped_text_in_runner_detail_never_reaches_the_state() {
        let secrets = [
            "Q7RZK-4M2PX-9WBTD",
            "ABCD-1234-EFGH-5678",
            "eyJhbGciOiJIUzI1NiJ9",
            "hunter2xyz",
            "3f69e56c7649492c8cc29f1af08a8a12",
        ];
        let detail = format!(
            "got {} and {}, session {}.eyJzdWIiOiIxIn0.c2lnbmF0dXJl, token={}, id {} at https://gleam.io/abc/x",
            secrets[0], secrets[1], secrets[2], secrets[3], secrets[4]
        );
        let results = json!([{ "url": "https://gleam.io/abc/x", "status": "needs_you", "key": null, "detail": detail, "at": 1 }]);
        let mut state = State {
            offers: vec![runner_offer(
                "open",
                "https://gleam.io/abc/x",
                Status::NeedsYou,
            )],
            ..State::default()
        };
        merge_results(
            "redact",
            &results.to_string(),
            &asf_at("http://127.0.0.1:9"),
            &mut state,
        );
        let shown = &state.offers[0].detail;
        for secret in secrets {
            assert!(
                !shown.contains(secret),
                "{secret} reached the state: {shown}"
            );
        }
        assert!(shown.contains("https://gleam.io/abc/x"), "{shown}");
    }

    #[test]
    fn an_owned_fanatical_game_without_a_completed_order_waits_on_the_real_checkout_action() {
        let (proxy, _) = fake_http::serve(|_, _, _| {
            (
                200,
                json!({ "drm": { "steam": true }, "steam": { "id": 999 }, "currentPrice": { "USD": 0 } })
                    .to_string(),
            )
        });
        let fanatical = stores::Fanatical::fake(&proxy, Vec::new());
        let mut state = State {
            offers: vec![Offer::new(
                "fanatical:owned".into(),
                "Fanatical",
                "Owned Game".into(),
                "https://www.fanatical.com/en/game/owned".into(),
                Status::NeedsYou,
                String::new(),
            )],
            ..State::default()
        };
        let path =
            std::env::temp_dir().join(format!("fanatical-owned-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // The product read goes through a proxy that refuses it, as a Fanatical outage would.
        let (refusing, _) = fake_http::serve(|_, _, _| (502, String::new()));
        let http = reqwest::blocking::Client::builder()
            .proxy(reqwest::Proxy::all(&refusing).unwrap())
            .build()
            .unwrap();
        let (mut left, mut limited) = (1, false);
        settle_fanatical(
            &fanatical,
            &fake_asf(Some("OK")),
            &http,
            &HashSet::from([999]),
            &mut state,
            &mut KeyVault::load(&path).unwrap(),
            &mut left,
            &mut limited,
            0,
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(state.offers[0].status, Status::NeedsYou);
        assert!(!state.offers[0].detail.contains("무료 결제"));
        assert!(state.offers[0].detail.contains("직접 확인 필요"));
        assert_eq!(left, 1);
    }

    #[test]
    fn the_free_checkout_is_asked_for_only_after_a_read_confirmed_a_zero_price() {
        let url = "https://www.fanatical.com/en/game/owned";
        let owned = HashSet::from([999]);
        let product = |price: serde_json::Value| {
            json!({ "drm": { "steam": true }, "steam": { "id": 999 }, "regions_excluded": [],
                    "regions_included": [], "currentPrice": price })
        };
        let (status, detail) =
            fanatical_unordered(Ok(product(json!({ "USD": 0 }))), &owned, 0, url);
        assert_eq!(status, Status::NeedsYou);
        assert!(detail.contains("무료 결제"));
        let (status, detail) = fanatical_unordered(Ok(product(json!({}))), &owned, 0, url);
        assert_eq!(status, Status::Tracking);
        assert!(!detail.contains("무료 결제"));
        let (status, detail) = fanatical_unordered(
            Err("Fanatical API 503 · 직접 확인 필요".into()),
            &owned,
            0,
            url,
        );
        assert_eq!(status, Status::NeedsYou);
        assert_eq!(detail, "Fanatical API 503 · 직접 확인 필요");
    }

    #[test]
    fn a_key_fanatical_already_revealed_is_read_from_the_order_and_redeemed_without_another_reveal()
    {
        let (proxy, requests) = fake_http::serve(|_, _, _| (502, String::new()));
        // A revealed giveaway item as Fanatical's order API returned it on 2026-11-29 (Astronarch).
        let fanatical = stores::Fanatical::fake(
            &proxy,
            vec![(
                "order".into(),
                json!({ "_id": "p", "iid": "i", "name": "Astronarch", "slug": "astronarch",
                        "type": "game", "giveaway": true, "status": "revealed",
                        "steam": { "id": 999 }, "key": "Q7RZK-4M2PX-9WBTD", "serialId": "s" }),
            )],
        );
        let mut state = State {
            offers: vec![Offer::new(
                "gamerpower:1".into(),
                "GamerPower",
                "Astronarch".into(),
                "https://www.fanatical.com/en/game/astronarch".into(),
                Status::NeedsYou,
                String::new(),
            )],
            ..State::default()
        };
        let path =
            std::env::temp_dir().join(format!("revealed-again-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (mut keys_left, mut limited) = (1, false);
        let settled = settle_fanatical(
            &fanatical,
            &fake_asf(Some("OK")),
            &reqwest::blocking::Client::new(),
            &HashSet::from([999]),
            &mut state,
            &mut KeyVault::load(&path).unwrap(),
            &mut keys_left,
            &mut limited,
            0,
        );
        let _ = std::fs::remove_file(&path);
        settled.unwrap();
        assert!(
            requests.lock().unwrap().is_empty(),
            "the key was revealed again"
        );
        assert_eq!(state.offers[0].status, Status::Claimed);
        assert!(state.tried_keys.contains(&key_id("Q7RZK-4M2PX-9WBTD")));
    }

    #[test]
    fn a_taken_dungeonloot_key_is_kept_before_asf_and_reused_instead_of_taking_another() {
        let path =
            std::env::temp_dir().join(format!("dungeonloot-keys-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut vault = KeyVault::load(&path).unwrap();
        let offer = dungeonloot_offer("dungeonloot:game");
        let taken = take_dungeonloot_key(&mut vault, &offer, false, || {
            Ok(sites::DungeonLootClaim::Key("Q7RZK-4M2PX-9WBTD".into()))
        });
        let kept = KeyVault::load(&path).unwrap();
        let next_run =
            take_dungeonloot_key(&mut KeyVault::load(&path).unwrap(), &offer, false, || {
                panic!("a second DungeonLoot key was taken")
            });
        let _ = std::fs::remove_file(&path);
        assert!(
            matches!(taken.unwrap(), Some(sites::DungeonLootClaim::Key(k)) if k == "Q7RZK-4M2PX-9WBTD")
        );
        assert_eq!(
            kept.keys.get("dungeonloot:game").map(|k| k.key.as_str()),
            Some("Q7RZK-4M2PX-9WBTD")
        );
        assert!(
            matches!(next_run.unwrap(), Some(sites::DungeonLootClaim::Key(k)) if k == "Q7RZK-4M2PX-9WBTD")
        );
    }

    fn dungeonloot_offer(id: &str) -> Offer {
        Offer::new(
            id.into(),
            "DungeonLoot",
            "Gone Game".into(),
            "https://www.dungeonloot.com/gone-game".into(),
            Status::NeedsYou,
            String::new(),
        )
    }

    #[test]
    fn an_aliexpress_check_holds_the_store_until_the_owner_pushes_the_jar_again() {
        let dir = std::env::temp_dir().join(format!("pqpsteam-ali-jar-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aliexpress.json"), "[]").unwrap();
        let pushed = std::fs::metadata(dir.join("aliexpress.json"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let check = |raised: u64, status| {
            let mut offer = Offer::new(
                ALIEXPRESS_CHECK.into(),
                "AliExpress",
                "AliExpress 확인 필요".into(),
                String::new(),
                status,
                String::new(),
            );
            offer.first_seen = raised;
            State {
                offers: vec![offer],
                ..State::default()
            }
        };
        let raised_after_push = aliexpress_waits(&check(pushed + 60, Status::NeedsYou), &dir);
        let notified = aliexpress_waits(&check(pushed + 60, Status::Notified), &dir);
        let pushed_again = aliexpress_waits(&check(pushed - 60, Status::NeedsYou), &dir);
        let nothing_open = aliexpress_waits(&State::default(), &dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(raised_after_push && notified);
        assert!(!pushed_again && !nothing_open);
    }

    #[test]
    fn a_dry_run_never_takes_a_limited_stock_key() {
        let path =
            std::env::temp_dir().join(format!("dry-run-keys-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let taken = take_dungeonloot_key(
            &mut KeyVault::load(&path).unwrap(),
            &dungeonloot_offer("dungeonloot:game"),
            true,
            || panic!("a dry run took a DungeonLoot key"),
        );
        let written = path.exists();
        let _ = std::fs::remove_file(&path);
        assert!(taken.unwrap().is_none());
        assert!(!written, "a dry run wrote the keys file");
    }

    // With steam_keys off the key budget was 0, and a posted key's offer was skipped unrecorded.
    #[test]
    fn a_key_held_by_the_steam_keys_switch_stays_listed_and_in_the_vault_until_it_is_on() {
        let path = std::env::temp_dir().join(format!("held-keys-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut vault = KeyVault::load(&path).unwrap();
        let mut offer = runner_offer("keylol:9", "https://keylol.com/t9-1-1", Status::NeedsYou);
        offer.keys = vec![mask("Q7RZK-4M2PX-9WBTD")];
        let mut held = BTreeMap::new();
        hold_offer(
            &mut offer,
            Held::default(),
            &["Q7RZK-4M2PX-9WBTD".into()],
            &mut vault,
            &mut held,
            false,
        )
        .unwrap();
        let mut state = State {
            offers: vec![offer],
            held,
            ..State::default()
        };
        sort_owner_list(&mut state, &HashMap::new());
        assert_eq!(status_of(&state, "keylol:9"), Status::Tracking);

        // Switched off, the run's key budget is 0: nothing is sent and the key stays.
        let (asf, commands) = fake_asf_logged(Some("OK"));
        let (mut keys_left, mut limited) = (0, false);
        settle_kept_keys(
            &asf,
            &mut state,
            &mut vault,
            &mut keys_left,
            &mut limited,
            false,
        )
        .unwrap();
        assert!(commands.lock().unwrap().is_empty());
        assert!(KeyVault::load(&path).unwrap().keys.contains_key("keylol:9"));
        assert_eq!(status_of(&state, "keylol:9"), Status::Tracking);

        // Switched on again, the kept key is redeemed onto the same offer.
        let (mut keys_left, mut limited) = (limits().max_keys_per_run, false);
        settle_kept_keys(
            &asf,
            &mut state,
            &mut vault,
            &mut keys_left,
            &mut limited,
            false,
        )
        .unwrap();
        let kept = KeyVault::load(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(commands.lock().unwrap().len(), 1);
        assert!(kept.keys.is_empty());
        assert_eq!(status_of(&state, "keylol:9"), Status::Claimed);
        assert_eq!(state.offers.len(), 1);
    }

    // With steam_licenses off the license budget was 0, and the offer was skipped unrecorded.
    #[test]
    fn licenses_held_by_the_steam_licenses_switch_stay_listed_and_are_claimed_once_it_is_on() {
        let path = std::env::temp_dir().join(format!("held-lic-test-{}.json", std::process::id()));
        let mut vault = KeyVault::load(&path).unwrap();
        let mut offer = runner_offer(
            "gamerpower:5",
            "https://store.steampowered.com/app/20/",
            Status::NeedsYou,
        );
        offer.licenses = vec!["a/20".into(), "a/30".into()];
        let mut held = BTreeMap::new();
        let waiting = Held {
            licenses: true,
            ..Held::default()
        };
        hold_offer(&mut offer, waiting, &[], &mut vault, &mut held, false).unwrap();
        assert!(!path.exists(), "no key, nothing kept");
        let mut state = State {
            offers: vec![offer],
            held,
            ..State::default()
        };
        sort_owner_list(&mut state, &HashMap::new());
        assert_eq!(
            status_of(&state, "gamerpower:5"),
            Status::Tracking,
            "not closed as failed"
        );

        let asked = std::cell::RefCell::new(Vec::new());
        let claim = |wanted: &[String], left: &mut usize| {
            asked.borrow_mut().push(wanted.to_vec());
            *left -= wanted.len();
            Ok(LicenseClaimOutcome {
                granted: true,
                retry: false,
                owned_any: false,
                details: vec!["granted".into()],
            })
        };
        // Over the run's cap it waits for a later run.
        let mut left = 0;
        claim_held_licenses(&mut state, &vault, &HashSet::from([30]), &mut left, claim).unwrap();
        assert!(asked.borrow().is_empty());
        assert_eq!(status_of(&state, "gamerpower:5"), Status::Tracking);
        let mut left = 10;
        claim_held_licenses(&mut state, &vault, &HashSet::from([30]), &mut left, claim).unwrap();
        assert_eq!(*asked.borrow(), [vec!["a/20".to_string()]]);
        assert_eq!(
            (status_of(&state, "gamerpower:5"), left),
            (Status::Claimed, 9)
        );
    }

    // An offer with more unowned licenses than a run's allowance was skipped on every run.
    #[test]
    fn a_held_offer_claims_what_each_run_allows_until_all_its_licenses_are_done() {
        let path =
            std::env::temp_dir().join(format!("held-split-test-{}.json", std::process::id()));
        let vault = KeyVault::load(&path).unwrap();
        let mut offer = runner_offer(
            "gamerpower:8",
            "https://store.steampowered.com/app/40/",
            Status::Tracking,
        );
        offer.licenses = vec!["a/40".into(), "a/41".into(), "s/42".into()];
        let mut state = State {
            offers: vec![offer],
            held: BTreeMap::from([(
                "gamerpower:8".to_string(),
                Held {
                    licenses: true,
                    ..Held::default()
                },
            )]),
            ..State::default()
        };
        let asked = std::cell::RefCell::new(Vec::new());
        let claim = |wanted: &[String], left: &mut usize| {
            asked.borrow_mut().extend(wanted.iter().cloned());
            *left -= wanted.len();
            Ok(LicenseClaimOutcome {
                granted: true,
                retry: false,
                owned_any: false,
                details: vec!["granted".into()],
            })
        };
        let mut left = 2;
        claim_held_licenses(&mut state, &vault, &HashSet::new(), &mut left, claim).unwrap();
        assert_eq!(*asked.borrow(), ["a/40", "a/41"]);
        assert_eq!(
            (status_of(&state, "gamerpower:8"), left),
            (Status::Tracking, 0)
        );
        // The next run's owned list has what Steam granted.
        let mut left = 2;
        claim_held_licenses(
            &mut state,
            &vault,
            &HashSet::from([40, 41]),
            &mut left,
            claim,
        )
        .unwrap();
        assert_eq!(*asked.borrow(), ["a/40", "a/41", "s/42"]);
        assert_eq!(
            (status_of(&state, "gamerpower:8"), left),
            (Status::Claimed, 1)
        );
        assert!(state.held.is_empty());
    }

    // With one license a run, a free DLC whose free-to-play base was unowned waited for two slots
    // and never got them.
    #[test]
    fn a_free_dlc_and_its_free_base_go_across_runs_with_one_license_a_run() {
        let run = |base_answer: &'static str| {
            let (base, log) = fake_http::serve(move |_, _, body| {
                let doc: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                let cmd = doc["Command"].as_str().unwrap_or_default().to_string();
                let id = cmd.rsplit("a/").next().unwrap_or_default().to_string();
                let items = if id == "49" { base_answer } else { "Space DLC" };
                let result = format!("<main> ID: app/{id} | Status: OK | Items: {items}");
                (
                    200,
                    json!({ "Success": true, "Message": "", "Result": result }).to_string(),
                )
            });
            (asf_at(&base), log)
        };
        let mut cache = sites::SteamCache::default();
        let app = |name: &str, app_type: &str, fullgame_appid| sites::SteamAppInfo {
            name: name.into(),
            app_type: app_type.into(),
            is_free: true,
            fullgame_appid,
        };
        cache.knows(50, app("Space DLC", "dlc", Some(49)));
        cache.knows(49, app("Space", "game", None));
        let held_dlc = || State {
            offers: vec![Offer {
                licenses: vec!["a/50".into()],
                ..runner_offer(
                    "gamerpower:9",
                    "https://store.steampowered.com/app/50/",
                    Status::Tracking,
                )
            }],
            held: BTreeMap::from([(
                "gamerpower:9".to_string(),
                Held {
                    licenses: true,
                    ..Held::default()
                },
            )]),
            ..State::default()
        };
        let vault = KeyVault::load(&std::env::temp_dir().join("held-f2p-none.json")).unwrap();
        let http = reqwest::blocking::Client::new();

        let (asf, log) = run("Space");
        let mut state = held_dlc();
        let mut owned = HashSet::new();
        let mut refused = BTreeSet::new();
        for _ in 0..2 {
            let owned_now = owned.clone();
            let mut left = 1;
            claim_held_licenses(&mut state, &vault, &owned_now, &mut left, |w, left| {
                claim_licenses_smart(
                    &http,
                    &mut cache,
                    &asf,
                    &mut owned,
                    &mut refused,
                    w,
                    left,
                    false,
                )
            })
            .unwrap();
        }
        let sent: Vec<String> = log.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(sent[0].contains("addlicense main a/49"), "{sent:?}");
        assert!(sent[1].contains("addlicense main a/50"), "{sent:?}");
        assert_eq!(status_of(&state, "gamerpower:9"), Status::Claimed);

        // A base Steam does not grant is asked for once; the DLC is still asked for on a later run,
        // as two slots would have done in one.
        let (asf, log) = run("No apps or packages granted");
        let mut state = held_dlc();
        let mut owned = HashSet::new();
        let mut refused = BTreeSet::new();
        for _ in 0..3 {
            let owned_now = owned.clone();
            let mut left = 1;
            claim_held_licenses(&mut state, &vault, &owned_now, &mut left, |w, left| {
                claim_licenses_smart(
                    &http,
                    &mut cache,
                    &asf,
                    &mut owned,
                    &mut refused,
                    w,
                    left,
                    false,
                )
            })
            .unwrap();
        }
        let sent: Vec<String> = log.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(sent[0].contains("addlicense main a/49"), "{sent:?}");
        assert!(sent[1].contains("addlicense main a/50"), "{sent:?}");
        assert_eq!(status_of(&state, "gamerpower:9"), Status::Claimed);
    }

    // A held offer with licenses and a key: redeeming the key closed it, and its licenses were
    // never claimed; and a held offer with a key was never offered for license claiming.
    #[test]
    fn a_held_offer_with_licenses_and_keys_settles_each_part_under_its_own_switch() {
        for keys_first in [true, false] {
            let path = std::env::temp_dir().join(format!(
                "held-mixed-test-{keys_first}-{}.json",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);
            let mut vault = KeyVault::load(&path).unwrap();
            let mut offer = runner_offer(
                "gamerpower:7",
                "https://store.steampowered.com/app/20/",
                Status::NeedsYou,
            );
            offer.licenses = vec!["a/20".into()];
            offer.keys = vec![mask("Q7RZK-4M2PX-9WBTD")];
            let mut held = BTreeMap::new();
            let waiting = Held {
                licenses: true,
                ..Held::default()
            };
            hold_offer(
                &mut offer,
                waiting,
                &["Q7RZK-4M2PX-9WBTD".into()],
                &mut vault,
                &mut held,
                false,
            )
            .unwrap();
            let mut state = State {
                offers: vec![offer],
                held,
                ..State::default()
            };
            let (asf, commands) = fake_asf_logged(Some("OK"));
            let asked = std::cell::RefCell::new(Vec::new());
            let claim = |wanted: &[String], left: &mut usize| {
                asked.borrow_mut().push(wanted.to_vec());
                *left -= wanted.len();
                Ok(LicenseClaimOutcome {
                    granted: true,
                    retry: false,
                    owned_any: false,
                    details: vec!["granted".into()],
                })
            };
            let redeem = |state: &mut State, vault: &mut KeyVault| {
                let (mut keys_left, mut limited) = (limits().max_keys_per_run, false);
                settle_kept_keys(&asf, state, vault, &mut keys_left, &mut limited, false).unwrap();
            };
            // keys_first: steam_licenses is off while the key is redeemed; else steam_keys is off
            // while the licenses are claimed.
            if keys_first {
                redeem(&mut state, &mut vault);
                assert_eq!(commands.lock().unwrap().len(), 1);
            } else {
                let mut left = 10;
                claim_held_licenses(&mut state, &vault, &HashSet::new(), &mut left, claim).unwrap();
                assert_eq!(*asked.borrow(), [vec!["a/20".to_string()]]);
            }
            assert_eq!(
                status_of(&state, "gamerpower:7"),
                Status::Tracking,
                "keys_first={keys_first}: one part still waits"
            );
            // The other switch on.
            if keys_first {
                let mut left = 10;
                claim_held_licenses(&mut state, &vault, &HashSet::new(), &mut left, claim).unwrap();
            } else {
                redeem(&mut state, &mut vault);
            }
            let _ = std::fs::remove_file(&path);
            assert_eq!(*asked.borrow(), [vec!["a/20".to_string()]], "{keys_first}");
            assert_eq!(commands.lock().unwrap().len(), 1, "{keys_first}");
            assert!(vault.keys.is_empty() && state.held.is_empty());
            assert_eq!(status_of(&state, "gamerpower:7"), Status::Claimed);
            assert_eq!(state.offers.len(), 1);
        }
    }

    #[test]
    fn kept_keys_are_redeemed_on_every_run_even_after_their_giveaway_is_gone() {
        let path = std::env::temp_dir().join(format!("kept-keys-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut vault = KeyVault::load(&path).unwrap();
        let gone = dungeonloot_offer("dungeonloot:gone-game");
        vault
            .keep(&gone.id, KeptKey::of(&gone, "Q7RZK-4M2PX-9WBTD"))
            .unwrap();
        let refused = dungeonloot_offer("dungeonloot:refused-game");
        vault
            .keep(&refused.id, KeptKey::of(&refused, "M3QPX-7RZ2K-W9TBD"))
            .unwrap();
        vault.refuse(&refused.id).unwrap();
        let (asf, commands) = fake_asf_logged(Some("OK"));
        let mut state = State::default();
        let (mut keys_left, mut limited) = (limits().max_keys_per_run, false);
        let settled = settle_kept_keys(
            &asf,
            &mut state,
            &mut vault,
            &mut keys_left,
            &mut limited,
            false,
        );
        let kept = KeyVault::load(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        settled.unwrap();
        let recorded = state
            .offers
            .iter()
            .find(|o| o.id == gone.id)
            .expect("the kept key's offer is recorded");
        assert_eq!(
            (recorded.status, recorded.title.as_str()),
            (Status::Claimed, "Gone Game")
        );
        assert!(!kept.keys.contains_key(&gone.id));
        assert!(kept.keys.contains_key(&refused.id));
        let sent = commands.lock().unwrap();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("Q7RZK-4M2PX-9WBTD"));
    }

    #[test]
    fn fanatical_keys_are_revealed_only_within_the_key_budget_and_kept_until_steam_takes_them() {
        let (proxy, requests) = fake_http::serve(|_, _, _| (502, String::new()));
        let item = |slug: &str, key: serde_json::Value| {
            (
                format!("order-{slug}"),
                json!({ "slug": slug, "_id": slug, "serialId": 1, "iid": 1, "key": key }),
            )
        };
        let fanatical = stores::Fanatical::fake(
            &proxy,
            vec![
                item("sealed-game", json!(null)),
                item("shown-game", json!("Q7RZK-4M2PX-9WBTD")),
            ],
        );
        let offer = |slug: &str| {
            Offer::new(
                format!("fanatical:{slug}"),
                "Fanatical",
                slug.into(),
                format!("https://www.fanatical.com/en/game/{slug}"),
                Status::NeedsYou,
                String::new(),
            )
        };
        let vault_path =
            std::env::temp_dir().join(format!("revealed-keys-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&vault_path);
        let mut vault = KeyVault::load(&vault_path).unwrap();
        let http = reqwest::blocking::Client::new();
        let settle = |asf: &Asf, state: &mut State, vault: &mut KeyVault, budget: usize| {
            let (mut keys_left, mut limited) = (budget, false);
            settle_fanatical(
                &fanatical,
                asf,
                &http,
                &HashSet::new(),
                state,
                vault,
                &mut keys_left,
                &mut limited,
                0,
            )
        };

        let mut sealed = State {
            offers: vec![offer("sealed-game")],
            ..State::default()
        };
        let no_budget = settle(&fake_asf(Some("OK")), &mut sealed, &mut vault, 0);
        assert!(
            requests.lock().unwrap().is_empty(),
            "a key was revealed with no key budget left"
        );
        no_budget.unwrap();
        assert_eq!(sealed.offers[0].status, Status::NeedsYou);

        let mut shown = State {
            offers: vec![offer("shown-game")],
            ..State::default()
        };
        let refused = settle(&fake_asf(None), &mut shown, &mut vault, 1).unwrap_err();
        assert!(!format!("{refused:#}").contains("Q7RZK-4M2PX-9WBTD"));
        assert_eq!(
            KeyVault::load(&vault_path)
                .unwrap()
                .keys
                .get("fanatical:shown-game")
                .map(|k| k.key.as_str()),
            Some("Q7RZK-4M2PX-9WBTD")
        );

        settle(&fake_asf(Some("OK")), &mut shown, &mut vault, 1).unwrap();
        let kept = KeyVault::load(&vault_path).unwrap();
        std::fs::remove_file(&vault_path).unwrap();
        assert_eq!(shown.offers[0].status, Status::Claimed);
        assert!(kept.keys.is_empty());
    }

    #[test]
    fn addlicense_output_separates_granted_from_refused() {
        let out = "<main> ID: app/440 | Status: OK | Items: app/440\n<main> ID: app/4622110 | Status: OK | Items: No apps or packages granted\n<main> ID: sub/9 | Status: RateLimited | Items: ";
        let got: Vec<(String, Grant)> = parse_addlicense(out)
            .into_iter()
            .map(|(l, g, _)| (l, g))
            .collect();
        assert!(
            got == vec![
                ("a/440".into(), Grant::Granted),
                ("a/4622110".into(), Grant::NotGranted),
                ("s/9".into(), Grant::Retry)
            ]
        );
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
            vec![(
                "19299738".to_string(),
                "[스팀] 테스트 게임 무료 배포".to_string()
            )]
        );
        let parsed = parse_args_from(["--dry-run"]).unwrap();
        assert!(!parsed.notify_discord);
        assert!(parsed.dry_run);
        let parsed_on = parse_args_from(["--notify-discord"]).unwrap();
        assert!(parsed_on.notify_discord);
    }

    #[test]
    fn regular_hunts_leave_aliexpress_to_the_dedicated_pass_right_after_the_reset() {
        // Instants and their Los Angeles wall times come from .NET's Pacific Standard Time zone.
        let winter_0005 = 1796457900; // 2026-12-05 00:05 PST
        let winter_0020 = 1796458800; // 2026-12-05 00:20 PST
        let summer_0010 = 1782976200; // 2026-07-02 00:10 PDT
        let summer_0110 = 1782979800; // 2026-07-02 01:10 PDT
        let winter_2355 = 1796457300; // 2026-12-04 23:55 PST
        assert!(!regular_aliexpress(true, false, winter_0005));
        assert!(!regular_aliexpress(true, false, summer_0010));
        assert!(regular_aliexpress(true, false, winter_0020));
        assert!(regular_aliexpress(true, false, summer_0110));
        assert!(regular_aliexpress(true, false, winter_2355));
        assert!(!regular_aliexpress(false, false, winter_0020));
        assert!(!regular_aliexpress(true, true, winter_0020));
        assert!(matches!(
            parse_args_from(["aliexpress-daily"]).unwrap().command,
            Command::AliExpressDaily
        ));
    }

    #[test]
    fn a_check_raised_again_after_a_jar_push_waits_for_another_push() {
        let dir = std::env::temp_dir().join(format!("pqpsteam-ali-reask-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aliexpress.json"), "[]").unwrap();
        let pushed = std::fs::metadata(dir.join("aliexpress.json"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let check = |raised: u64| Offer {
            first_seen: raised,
            ..Offer::new(
                ALIEXPRESS_CHECK.into(),
                "AliExpress",
                "AliExpress 확인 필요".into(),
                String::new(),
                Status::NeedsYou,
                String::new(),
            )
        };
        let mut state = State {
            offers: vec![check(pushed - 60)],
            ..State::default()
        };
        let resumed = !aliexpress_waits(&state, &dir);
        reask_aliexpress(&mut state);
        record(&mut state, check(pushed + 60));
        let held_again = aliexpress_waits(&state, &dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(resumed);
        assert!(held_again);
    }

    fn board(key: &str) -> &'static Board {
        BOARDS.iter().find(|b| b.key == key).unwrap()
    }

    #[test]
    fn boards_open_only_free_titles() {
        let ruli = r#"<a class="subject_link deco" href="https://bbs.ruliweb.com/market/board/1020/read/109439?"> [스팀] Dead Age 2 (무료) <i class="icon-picture"></i> <span class="num_reply"> (7)</span> </a>
            <a class="subject_link deco" href="https://bbs.ruliweb.com/market/board/1020/read/109446?"> [공홈,스팀] 길드워2 확장팩 세일 / ~35% </a>"#;
        assert_eq!(
            board("ruliweb").rows(ruli),
            vec![(
                "109439".to_string(),
                "[스팀] Dead Age 2 (무료) (7)".to_string()
            )]
        );

        let qz = r#"<a href="/bbs/qb_saleinfo/views/2005200" class="subject-link "> [11번가] 송병장 대용량 핫팩 30개 (12,780원 / 무배) </a>
            <a href="/bbs/qb_saleinfo/views/2005300" class="subject-link "> [스팀] Foo (0원 / 무료) </a>
            <a href="/bbs/qb_saleinfo/views/2005301" class="subject-link "> [GOG] Bar (무료) </a>"#;
        assert_eq!(
            board("quasarzone").rows(qz),
            vec![("2005300".to_string(), "[스팀] Foo (0원 / 무료)".to_string())]
        );

        let arca = r#"<a class="title hybrid-title" href="/b/hotdeal/1?p=1"> 노티카 양말 <span class="info">[6]</span> </a> <a class="title hybrid-bottom"> <span class="deal-price">6,900원 </span> <span class="deal-delivery">무료 </span>
            <a class="title hybrid-title" href="/b/hotdeal/2?p=1"> 스팀 게임 배포 </a> <a class="title hybrid-bottom"> <span class="deal-price">0원 </span> <span class="deal-delivery">무료 </span>"#;
        assert_eq!(
            board("arca").rows(arca),
            vec![("2".to_string(), "스팀 게임 배포 0원".to_string())]
        );
    }

    #[test]
    fn quasarzone_rows_accept_whitespace_between_the_link_and_title_class() {
        let qz = r#"<a href="/bbs/qb_saleinfo/views/2005300"
               class="subject-link "> [스팀] Foo (0원 / 무료) </a>
            <a href="/bbs/qb_saleinfo/views/2005301"     class="subject-link"> [스팀] Bar (무료) </a>
            <a
               href="/bbs/qb_saleinfo/views/2005302"
               class="subject-link"
            > [스팀] Baz (공짜) </a>"#;
        assert_eq!(
            board("quasarzone").rows(qz),
            vec![
                ("2005300".to_string(), "[스팀] Foo (0원 / 무료)".to_string()),
                ("2005301".to_string(), "[스팀] Bar (무료)".to_string()),
                ("2005302".to_string(), "[스팀] Baz (공짜)".to_string()),
            ]
        );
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
        assert!(
            KEYLOL_OTHER_SITE
                .is_match("【Fanatical】地區限定限量免費領取《Vertical Drop Heroes HD》")
        );
        assert!(KEYLOL_OTHER_SITE.is_match("【gleam.io】完成任务免费领取《Dungeon Forge》"));
        assert!(KEYLOL_OTHER_SITE.is_match("【AWA外星人】跨月社区挑战"));
        assert!(!KEYLOL_OTHER_SITE.is_match("【Steam】限时免费领取《X》"));
        assert!(!KEYLOL_OTHER_SITE.is_match("《Ruins To Fortress》将转付费，现在还能直接免费入库"));
    }

    #[test]
    fn keylol_extracts_gleam_and_detects_permission_denied() {
        let gleam_html = r#"<td class="t_f" id="postmessage_1"><a href="https://gleam.io/jV2xh/free-steam-keys-of-dungeon-forge">link</a></td>"#;
        let post =
            parse_keylol_thread_body("【gleam.io】完成任务免费领取《Dungeon Forge》", gleam_html);
        assert!(post.licenses.is_empty());
        assert!(post.keys.is_empty());
        assert_eq!(
            post.claim_url.as_deref(),
            Some("https://gleam.io/jV2xh/free-steam-keys-of-dungeon-forge")
        );
        assert!(post.pre_status.is_none());

        let denied = r#"<div id="messagetext">抱歉，本帖要求阅读权限高于 20 才能浏览</div>"#;
        let post = parse_keylol_thread_body("【freeanywhere】#222", denied);
        assert_eq!(post.pre_status.unwrap().0, Status::NotFree);
    }

    #[test]
    fn browser_runner_outcomes_show_on_open_offers_and_leave_settled_ones() {
        let asf = Asf {
            http: reqwest::blocking::Client::new(),
            base: "http://127.0.0.1:9".into(),
            password: "x".into(),
            bot: "main".into(),
        };
        let offer = |id: &str, url: &str, status| {
            let mut o = Offer::new(
                id.into(),
                "GamerPower",
                id.into(),
                format!("https://www.gamerpower.com/{id}"),
                status,
                String::new(),
            );
            o.claim_url = Some(url.into());
            o
        };
        let mut state = State {
            offers: vec![
                offer("open", "https://gleam.io/abc/x", Status::NeedsYou),
                offer("done", "https://gleam.io/def/y", Status::Claimed),
            ],
            ..State::default()
        };
        let path =
            std::env::temp_dir().join(format!("taskbot-results-test-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"[{"url":"https://gleam.io/abc/x","status":"needs_you","key":null,"detail":"captcha","at":1},
                {"url":"https://gleam.io/def/y","status":"failed","key":null,"detail":"gone","at":2}]"#,
        )
        .unwrap();
        let (mut keys_left, mut limited) = (limits().max_keys_per_run, false);
        let mut vault = KeyVault::load(&path.with_extension("vault.json")).unwrap();
        let merged = merge_taskbot(
            &path,
            &asf,
            &mut state,
            &mut vault,
            &mut keys_left,
            &mut limited,
            false,
        );
        std::fs::remove_file(&path).unwrap();
        merged.unwrap();
        assert_eq!(
            (state.offers[0].status, state.offers[0].detail.as_str()),
            (Status::NeedsYou, "브라우저 러너: captcha")
        );
        assert_eq!(state.offers[1].status, Status::Claimed);
    }

    #[test]
    fn account_steps_only_the_owner_can_take_reach_the_owner_list() {
        // The rows taskbot records for these bridge reports: needs_you with no revisit.
        let row = |url: &str, detail: &str, retry_at: Option<u64>| TaskbotResult {
            url: url.into(),
            status: Status::NeedsYou,
            key: None,
            detail: detail.into(),
            retry_at,
            signin: None,
            at: 1,
        };
        let keyjoker = "https://www.keyjoker.com/giveaways/kinglike";
        let giveawaysu = "https://giveaway.su/giveaway/view/2104";
        let gleam = "https://gleam.io/27MEe/free-x2500-super-clown-spookyland-steam-keys";
        let indiedb = "https://www.indiedb.com/giveaways/mossback";
        let mut cases = vec![
            (keyjoker, "KeyJoker Steam account not linked"),
            (
                giveawaysu,
                "Discord link expired, sign-in needed: [KO_DISCORD_LINK_EXPIRED]",
            ),
        ];
        for detail in RUNNER_OWNER_STEPS {
            let url = match detail.split_whitespace().next() {
                Some("Twitch") => giveawaysu,
                Some("GamesForFarm") => "https://give.gamesforfarm.com/game?n=210",
                Some("Gleam" | "Gleam:") => gleam,
                Some("IndieDB") => indiedb,
                _ => "https://givee.club/en/event/1531",
            };
            cases.push((url, detail));
        }
        for (url, detail) in cases {
            let offer = runner_offer("x", url, Status::Tracking);
            assert!(
                owner_step(&offer, Some(&row(url, detail, None))),
                "{detail}"
            );
            // A revisit means the runner comes back without the owner.
            assert!(
                !owner_step(&offer, Some(&row(url, detail, Some(86400)))),
                "{detail}"
            );
        }
        // Other KeyJoker stops wait on a revisit, not on the owner.
        let offer = runner_offer("x", keyjoker, Status::Tracking);
        assert!(!owner_step(
            &offer,
            Some(&row(
                keyjoker,
                "KeyJoker required credits could not be read; no credits spent",
                None
            ))
        ));
    }

    fn unity_test_gift(package: &str, coupon: &str) -> Offer {
        let url = format!("https://assetstore.unity.com/packages/package/id/{package}");
        let mut o = Offer::new(
            format!("unity:{package}"),
            "Unity",
            "Test gift".into(),
            url.clone(),
            Status::NeedsYou,
            "Coupon ready.".into(),
        );
        o.claim_url = Some(format!("{url}?coupon={coupon}"));
        o
    }

    fn unity_test_sale(state: &mut State, gift: Offer) {
        record_store_run(
            state,
            StoreRun {
                unity_selection: Some(UnitySelection::Gift(unity_offer_link(&gift).into())),
                offers: vec![gift],
                ..StoreRun::default()
            },
            &mut Vec::new(),
        );
    }

    fn unity_test_row(url: &str, status: Status, detail: &str) -> HashMap<String, TaskbotResult> {
        parse_runner_rows(
            &serde_json::json!([{
                "url": url, "status": status, "detail": detail, "at": 50, "retry_at": 21650
            }])
            .to_string(),
        )
        .unwrap()
    }

    #[test]
    fn unity_billing_remains_one_owner_item_across_repeated_runs_without_renotifying() {
        let gift = unity_test_gift("100001", "FIXTURE_A");
        let url = unity_offer_link(&gift).to_owned();
        let reason = "Unity billing address not saved: address";
        let rows = unity_test_row(&url, Status::NeedsYou, reason);
        let mut state = State::default();
        unity_test_sale(&mut state, gift.clone());
        sort_owner_list_with_sites(&mut state, &rows, &all_sites());
        assert_eq!(state.offers.len(), 1);
        assert_eq!(state.offers[0].status, Status::NeedsYou);
        assert_eq!(state.offers[0].detail, reason);
        state.offers[0].status = Status::Notified;
        state.offers[0].notified_at = Some(100);
        for _ in 0..3 {
            unity_test_sale(&mut state, gift.clone());
            sort_owner_list_with_sites(&mut state, &rows, &all_sites());
            assert_eq!(state.offers.len(), 1);
            assert_eq!(state.offers[0].status, Status::Notified);
            assert_eq!(state.offers[0].notified_at, Some(100));
            assert_eq!(state.offers[0].detail, reason);
        }
        let path = std::env::temp_dir().join(format!(
            "pqpsteam-unity-owner-test-{}.json",
            std::process::id()
        ));
        std::fs::write(
            &path,
            serde_json::json!([{
                "url": url, "status": "claimed", "detail": "Order complete", "at": 101
            }]).to_string(),
        ).unwrap();
        let mut vault = KeyVault::load(&path.with_extension("vault.json")).unwrap();
        let merged = merge_taskbot(
            &path, &fake_asf(None), &mut state, &mut vault, &mut 0, &mut false, true,
        );
        let complete = runner_rows(&path).unwrap().unwrap();
        std::fs::remove_file(&path).unwrap();
        merged.unwrap();
        sort_owner_list_with_sites(&mut state, &complete, &all_sites());
        assert_eq!(state.offers[0].status, Status::Claimed);
    }

    #[test]
    fn unity_rollover_keeps_only_the_current_billing_task_even_if_the_package_repeats() {
        for package in ["100001", "100002"] {
            let old = unity_test_gift("100001", "FIXTURE_A");
            let old_url = unity_offer_link(&old).to_owned();
            let new = unity_test_gift(package, "FIXTURE_B");
            let new_url = unity_offer_link(&new).to_owned();
            let rows = unity_test_row(
                &old_url,
                Status::NeedsYou,
                "Unity billing address not saved: city",
            );
            let mut state = State::default();
            unity_test_sale(&mut state, old);
            sort_owner_list_with_sites(&mut state, &rows, &all_sites());
            state.offers[0].status = Status::Notified;
            state.offers[0].notified_at = Some(100);

            unity_test_sale(&mut state, new);
            sort_owner_list_with_sites(&mut state, &rows, &all_sites());
            keep_recent(&mut state.offers, 1, &BTreeMap::new());
            mask_retired_unity_rows(&mut state, &rows);
            let mut work = state.offers.iter().filter(|o| in_play(o.status));
            let current = work.next().unwrap();
            assert!(work.next().is_none());
            assert_eq!(unity_offer_link(current), new_url);
            assert_eq!(current.status, Status::Notified);
            assert_eq!(current.notified_at, Some(100));
            assert!(
                state
                    .offers
                    .iter()
                    .any(|o| unity_offer_link(o) == old_url && o.status == Status::Lost)
            );

            // A temporary store failure is not evidence the live offer disappeared.
            record_store_run(
                &mut state,
                StoreRun {
                    errors: vec!["unreadable".into()],
                    ..StoreRun::default()
                },
                &mut Vec::new(),
            );
            sort_owner_list_with_sites(&mut state, &rows, &all_sites());
            assert!(
                state
                    .offers
                    .iter()
                    .any(|o| unity_offer_link(o) == new_url && o.status == Status::Notified)
            );
            // A newer non-billing stop isn't a stale billing task.
            let price = unity_test_row(&new_url, Status::NotFree, "Nonzero order total");
            sort_owner_list_with_sites(&mut state, &price, &all_sites());
            assert!(
                !state
                    .offers
                    .iter()
                    .any(|o| matches!(o.status, Status::Notified | Status::NeedsYou))
            );
        }
    }

    #[test]
    fn unity_no_gift_hides_legacy_and_current_runner_rows_including_after_retention() {
        let old = unity_test_gift("100001", "FIXTURE_A");
        let old_url = unity_offer_link(&old).to_owned();
        let legacy_url = unity_offer_link(&unity_test_gift("100099", "FIXTURE_X")).to_owned();
        let reason = "gave up after 6 visits: Unity billing address not saved: address";
        let mut rows = unity_test_row(&old_url, Status::NeedsYou, reason);
        rows.extend(unity_test_row(&legacy_url, Status::NeedsYou, reason));
        let mut state = State::default();
        unity_test_sale(&mut state, old);
        sort_owner_list_with_sites(&mut state, &rows, &all_sites());
        assert_eq!(
            state
                .offers
                .iter()
                .filter(|o| o.status == Status::NeedsYou)
                .count(),
            1
        );
        record_store_run(
            &mut state,
            StoreRun {
                unity_selection: Some(UnitySelection::NoGift),
                ..StoreRun::default()
            },
            &mut Vec::new(),
        );
        sort_owner_list_with_sites(&mut state, &rows, &all_sites());
        keep_recent(&mut state.offers, 0, &BTreeMap::new());
        mask_retired_unity_rows(&mut state, &rows);
        assert_eq!(state.offers.len(), 2);
        for url in [&old_url, &legacy_url] {
            assert!(
                state
                    .offers
                    .iter()
                    .any(|o| unity_offer_link(o) == url && o.status == Status::Lost)
            );
        }
        mask_retired_unity_rows(&mut state, &HashMap::new());
        assert!(state.offers.is_empty());
    }

    #[test]
    fn keyjoker_runner_stops_reach_the_owner_list_only_when_a_person_is_needed() {
        let keyjoker = "https://www.keyjoker.com/giveaways/example";
        let other = "https://giveaway.su/giveaway/view/2104";
        let person_steps = [
            "hCaptcha at Accept Invite on Discord (KeyJoker task)",
            "‘화면 열기’로 Discord에 로그인해 주시면 저장해 두고 이어서 진행할게요.",
            "Discord account verification needed for example-user (code 40002)",
            "KeyJoker Discord account not linked",
            "X sign-in wall at Follow (KeyJoker task)",
            "X captcha at Follow (KeyJoker task)",
            "X account locked at Follow (KeyJoker task)",
        ];
        let cases = person_steps
            .into_iter()
            .flat_map(|detail| {
                [
                    (keyjoker, detail, Status::NeedsYou, None, Status::NeedsYou),
                    (other, detail, Status::NeedsYou, None, Status::Failed),
                    (keyjoker, detail, Status::NeedsYou, Some(60), Status::Tracking),
                    (keyjoker, detail, Status::Failed, None, Status::Failed),
                ]
            })
            .chain([
                (
                    keyjoker,
                    "KeyJoker has no Steam group, wishlist or curator task to earn credits; 1800/2000 credits",
                    Status::Tracking,
                    Some(60),
                    Status::Tracking,
                ),
                (
                    keyjoker,
                    "KeyJoker Discord join did not finish (no answer)",
                    Status::NeedsYou,
                    None,
                    Status::Failed,
                ),
                (
                    keyjoker,
                    "KeyJoker X follow did not finish (failed)",
                    Status::NeedsYou,
                    None,
                    Status::Failed,
                ),
            ]);
        let mut mismatches = Vec::new();
        for (url, detail, status, retry_at, expected) in cases {
            let mut state = State {
                offers: vec![runner_offer("example", url, status)],
                ..State::default()
            };
            let runner = HashMap::from([(
                runner_key(url),
                TaskbotResult {
                    url: url.into(),
                    status,
                    key: None,
                    detail: detail.into(),
                    retry_at,
                    signin: None,
                    at: 1,
                },
            )]);
            sort_owner_list(&mut state, &runner);
            let actual = state.offers[0].status;
            if actual != expected {
                mismatches.push(format!("{url} {detail}: expected {expected:?}, got {actual:?}"));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    #[test]
    fn a_closed_bananatic_quest_gate_is_a_retried_failure_not_an_owner_step() {
        let url = "https://www.bananatic.com/eu/giveaway/28";
        let path =
            std::env::temp_dir().join(format!("pqpsteam-bananatic-detail-{}", std::process::id()));
        let mut state = State {
            offers: vec![runner_offer("bananatic:28", url, Status::Tracking)],
            ..State::default()
        };
        let detail = "Bananatic shows its quests only after Facebook sign-in, which gave no approval (unknown)";
        let result = serde_json::json!([{"url":url,"status":"failed","key":null,"detail":detail,"retry_at":86400,"at":1}]);
        std::fs::write(&path, serde_json::to_vec(&result).unwrap()).unwrap();
        let (base, _) = fake_http::serve(|_, _, _| (500, String::new()));
        let asf = Asf {
            http: reqwest::blocking::Client::new(),
            base,
            bot: "main".into(),
            password: String::new(),
        };
        let mut vault = KeyVault::load(&path.with_extension("vault.json")).unwrap();
        merge_taskbot(
            &path, &asf, &mut state, &mut vault, &mut 0, &mut false, false,
        )
        .unwrap();
        assert_eq!(state.offers[0].status, Status::Failed);
        let row = TaskbotResult {
            url: url.into(),
            status: Status::Failed,
            key: None,
            detail: detail.into(),
            retry_at: Some(86400),
            signin: None,
            at: 1,
        };
        assert!(!owner_step(&state.offers[0], Some(&row)));
        let _ = std::fs::remove_file(path);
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
        assert!(st.paused_offers.is_empty());
    }

    #[test]
    fn non_steam_offers_are_classified_as_not_steam() {
        let http = reqwest::blocking::Client::new();
        let mut cache = sites::SteamCache::default();
        let owned = HashSet::new();

        let bungie = sites::classify_external_offer(
            &http,
            &mut cache,
            &owned,
            "Destiny 2: Be True Emblem Code",
            "https://www.bungie.net/7/en/codes/redeem",
            None,
            "",
            "",
            "DLC",
            1_700_000_000,
        );
        assert_eq!(bungie.status, Status::NotSteam);

        let ig_freebie = sites::classify_external_offer(
            &http,
            &mut cache,
            &owned,
            "My Darkest Witch",
            "https://freebies.indiegala.com/my-darkest-witch",
            None,
            "",
            "",
            "Game",
            1_700_000_000,
        );
        assert_eq!(ig_freebie.status, Status::NotSteam);

        let ingame = sites::classify_external_offer(
            &http,
            &mut cache,
            &owned,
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
    fn an_alienware_giveaway_reaches_the_screen_only_when_announced_as_a_steam_key() {
        let http = reqwest::blocking::Client::new();
        let mut cache = sites::SteamCache::default();
        let classify = |cache: &mut sites::SteamCache, title: &str, instructions: &str| {
            sites::classify_external_offer(
                &http,
                cache,
                &HashSet::new(),
                title,
                "https://www.alienwarearena.com/ucf/show/2176395/x",
                None,
                "",
                instructions,
                "Early Access",
                1_700_000_000,
            )
        };
        let steam = classify(&mut cache, "Fathom Reach Playtest Steam Key Giveaway", "");
        assert_eq!(
            (steam.status, steam.detail.as_str()),
            (Status::NeedsYou, sites::AWA_GIVEAWAY_DETAIL)
        );
        let unnamed = classify(
            &mut cache,
            "Fathom Reach Playtest Key Giveaway",
            "Click GET KEY.",
        );
        assert_eq!(unnamed.status, Status::NotSteam);
    }

    #[test]
    fn keylol_opens_threads_that_name_a_runner_site() {
        assert!(keylol_wanted("indiedb完成任务抽取100份Hellward Pilgrimage"));
        assert!(keylol_wanted("Opquests等级相关送Battle vs Chess1500份"));
        assert!(keylol_wanted("【Givee.club】Peekaboo（3000 keys）"));
        assert!(!keylol_wanted(
            "【amdgaming】(11.26.26) DAILY MISSION: Pixel Peek 17.0"
        ));
        assert!(!keylol_wanted("【預告】Epic 下星期免費遊戲《奇物齋》"));
    }

    #[test]
    fn a_keylol_runner_giveaway_is_claimed_on_its_page_not_as_its_prizes_license() {
        let body = r#"<td class="t_f" id="postmessage_1">《Battle vs Chess》
            <a href="https://store.steampowered.com/app/211050/Battle_vs_Chess/">Steam</a>
            <a href="https://opquests.com/quests/866">任务</a></td>"#;
        let post = parse_keylol_thread_body("Opquests等级相关送Battle vs Chess1500份", body);
        assert!(post.licenses.is_empty());
        assert!(post.keys.is_empty());
        assert_eq!(
            post.claim_url.as_deref(),
            Some("https://opquests.com/quests/866")
        );
        assert!(post.pre_status.is_none());
    }

    #[test]
    fn keylol_posts_left_to_awa_helper_or_a_runner_sites_list_are_no_items() {
        let post = |title: &str, links: &[&str]| {
            let body: String = links
                .iter()
                .map(|l| format!(r#"<a href="{l}">{l}</a> "#))
                .collect();
            let post = parse_keylol_thread_body(
                title,
                &format!(r#"<td class="t_f" id="postmessage_1">{body}</td>"#),
            );
            assert!(post.pre_status.is_none());
            left_to_others(
                &post.licenses,
                &post.keys,
                post.claim_url.as_deref(),
                &post.text,
            )
        };
        // Keylol's game card, as in both live threads.
        let card = |app: &str| {
            [
                format!("https://astats.astats.nl/astats/Steam_Game_Info.php?AppID={app}"),
                format!("https://barter.vg/steam/app/{app}/"),
                "https://keylol.com/hello/1602000".to_string(),
                format!("https://keylol.com/plugin.php?id=keylol_tags:redirect&appid={app}"),
                format!("https://steamdb.info/app/{app}/"),
                format!("https://store.steampowered.com/app/{app}/"),
                format!("https://www.steamcardexchange.net/index.php?gamepage-appid-{app}"),
            ]
        };
        let with_card = |app: &str, links: &[&str]| -> Vec<String> {
            card(app)
                .into_iter()
                .chain(links.iter().map(|l| l.to_string()))
                .collect()
        };
        let hellward = "indiedb完成任务抽取100份Hellward Pilgrimage";
        let nikki = "【AWA外星人】跨月社区挑战《无限暖暖/Infinity Nikki》现已开启 / 免费游戏 (完成度：2 / 10）";
        let event = [
            "https://na.alienwarearena.com/ajax/user/steam/community-event/start/infinity-nikki-community-event-1",
            "https://na.alienwarearena.com/steam/community-event/infinity-nikki-community-event-1",
        ];
        fn refs(v: &[String]) -> Vec<&str> {
            v.iter().map(String::as_str).collect()
        }

        // keylol.com/t1056690 as it read on 2026-11-29: IndieDB's list and prizes, not the giveaway.
        let indiedb_list = with_card(
            "5624580",
            &[
                "https://www.indiedb.com/giveaways",
                "https://www.indiedb.com/giveaways/prizes",
            ],
        );
        assert!(post(hellward, &refs(&indiedb_list)));
        // keylol.com/t1056420: an AWA Steam community event AWA-Helper had joined.
        assert!(post(nikki, &refs(&with_card("3164330", &event))));

        // Any other link keeps the item.
        for other in [
            "https://www.indiedb.com/games/hellward-pilgrimage",
            "https://www.opiumpulses.com/giveaways",
            "https://www.alienwarearena.com/ucf/show/2138165/boards/x",
            "https://evilindiedb.com/giveaways",
            "https://discord.gg/abc",
        ] {
            let mut links = indiedb_list.clone();
            links.push(other.into());
            assert!(!post(hellward, &refs(&links)), "{other}");
            assert!(
                !post(nikki, &refs(&with_card("3164330", &[event[0], other]))),
                "{other}"
            );
        }
        // A post with only the card, and a giveaway's own page, are not left to others.
        assert!(!post(hellward, &refs(&card("5624580"))));
        assert!(!post(
            hellward,
            &["https://www.indiedb.com/giveaways/hellward-pilgrimage-100-steam-keys"]
        ));
    }

    #[test]
    fn a_store_signed_in_again_since_its_sign_in_item_runs_its_pass_now() {
        let dir = std::env::temp_dir().join(format!("pqpsteam-signed-in-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("gog.json"), "[]").unwrap();
        let state = |id: &str, status: Status, first_seen: u64| State {
            offers: vec![Offer {
                first_seen,
                ..Offer::new(
                    id.into(),
                    "GOG",
                    "GOG".into(),
                    "u".into(),
                    status,
                    String::new(),
                )
            }],
            ..State::default()
        };
        let t = now();
        let on = all_stores();
        assert!(signed_in_again(
            &state("signin:gog", Status::NeedsYou, t - 600),
            &on,
            &dir
        ));
        assert!(!signed_in_again(
            &state("signin:gog", Status::NeedsYou, t + 600),
            &on,
            &dir
        ));
        assert!(!signed_in_again(
            &state("signin:gog", Status::Claimed, t - 600),
            &on,
            &dir
        ));
        assert!(!signed_in_again(
            &state("signin:epic", Status::NeedsYou, t - 600),
            &on,
            &dir
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // A store pass dropped every sign-in item, so a switched-off store's warning went for good
    // and its pushed jar never ran its pass once the store was on again.
    #[test]
    fn a_switched_off_stores_sign_in_item_stays_until_the_store_is_on_again() {
        let dir = std::env::temp_dir().join(format!("pqpsteam-signin-off-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("gog.json"), "[]").unwrap();
        let item = |id: &str| Offer {
            first_seen: now() - 600,
            ..Offer::new(
                id.into(),
                "GOG",
                "GOG".into(),
                "u".into(),
                Status::Tracking,
                String::new(),
            )
        };
        let mut state = State {
            offers: vec![item("signin:gog"), item("signin:epic")],
            ..State::default()
        };
        let on = all_stores();
        let off = settings::Stores { gog: false, ..on };
        assert!(!signed_in_again(&state, &off, &dir), "gog is off");
        clear_signins(&mut state, &off, false);
        let ids: Vec<&str> = state.offers.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, ["signin:gog"]);
        assert!(signed_in_again(&state, &on, &dir), "gog is on again");
        clear_signins(&mut state, &on, false);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(state.offers.is_empty());
    }

    fn classify_runner_page(page: &str, description: &str, offer_type: &str) -> Status {
        sites::classify_external_offer(
            &reqwest::blocking::Client::new(),
            &mut sites::SteamCache::default(),
            &HashSet::new(),
            "X Game",
            "https://www.gamerpower.com/open/x-game",
            Some(page),
            description,
            "",
            offer_type,
            1_700_000_000,
        )
        .status
    }

    #[test]
    fn a_runner_page_that_hands_out_no_steam_game_or_dlc_key_is_not_left_for_the_runner() {
        let humble = "https://www.humblebundle.com/store/x-game";
        assert_eq!(
            classify_runner_page(
                humble,
                "Grab X Game for free on Humble (not a Steam key).",
                "Game"
            ),
            Status::NotSteam
        );
        let keyhub = "https://key-hub.eu/giveaway/128";
        assert_eq!(
            classify_runner_page(keyhub, "Redeem your key in-game.", "DLC"),
            Status::NotSteam
        );
        assert_eq!(
            classify_runner_page(keyhub, "A Steam key.", "Game"),
            Status::NeedsYou
        );
    }

    fn gp(base: &str, id: u64, title: &str, platforms: &str, open: &str) -> GamerPower {
        GamerPower {
            id,
            title: title.into(),
            offer_type: "Game".into(),
            description: String::new(),
            instructions: String::new(),
            end_date: "N/A".into(),
            status: "Active".into(),
            platforms: platforms.into(),
            open_giveaway_url: format!("{base}/open/{open}"),
        }
    }

    fn no_redirects() -> reqwest::blocking::Client {
        reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    fn requested(log: &std::sync::Mutex<Vec<String>>) -> Vec<String> {
        log.lock()
            .unwrap()
            .iter()
            .map(|l| l.split_whitespace().nth(1).unwrap_or_default().to_string())
            .collect()
    }

    fn quasarzone_signature(
        found: &Found,
    ) -> (
        String,
        &'static str,
        String,
        String,
        Option<String>,
        Vec<String>,
        Vec<String>,
        String,
        bool,
    ) {
        (
            found.id.clone(),
            found.source,
            found.title.clone(),
            found.url.clone(),
            found.claim_url.clone(),
            found.licenses.clone(),
            found.keys.clone(),
            found.text.clone(),
            matches!(&found.origin, Origin::Post(thread) if *thread == format!("qz{}", found.id.trim_start_matches("quasarzone:qz"))),
        )
    }

    fn write_quasarzone_test_snapshot(path: &Path, posts: Vec<serde_json::Value>, written_at: u64) {
        let snapshot = serde_json::json!({
            "schema_version": 1,
            "source": "quasarzone",
            "list_url": "https://quasarzone.com/bbs/qb_saleinfo",
            "written_at": written_at,
            "complete": true,
            "posts": posts,
        });
        std::fs::write(path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    }

    #[test]
    fn quasarzone_snapshot_matches_a_direct_fetch_of_the_same_captured_pages() {
        // The captured Steam post's canonical number is 2003937; its list row carries the same one.
        let list = include_str!("../testdata/quasarzone/list.html")
            .replace(
                "[지마켓] 디저털.가전 장바구니 쿠폰",
                "[스팀] Dead Space (6,600원/무료)",
            )
            .replacen("/views/2007202\"", "/views/2003937\"", 1);
        let post = include_str!("../testdata/quasarzone/steam-post.html");
        let board = quasarzone_board();
        let direct = board
            .scan_with(
                |url| {
                    if url == board.list {
                        Ok(list.clone())
                    } else {
                        Ok(post.into())
                    }
                },
                &BTreeSet::new(),
                12,
            )
            .unwrap();
        assert_eq!(direct[0].licenses, ["a/1693980"]);
        let body = between(post, "<h1", "v2-view-author");
        let path =
            std::env::temp_dir().join(format!("quasarzone-snapshot-{}.json", std::process::id()));
        write_quasarzone_test_snapshot(
            &path,
            vec![serde_json::json!({
                "number": "2003937", "title": "[스팀] Dead Space (6,600원/무료)",
                "url": "https://quasarzone.com/bbs/qb_saleinfo/views/2003937", "body": body,
            })],
            now(),
        );
        let consumed = scan_quasarzone_snapshot(&path, &BTreeSet::new(), 12).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(direct.len(), 1);
        assert_eq!(
            quasarzone_signature(&direct[0]),
            quasarzone_signature(&consumed[0])
        );
    }

    #[test]
    fn quasarzone_snapshot_skips_seen_rows_before_the_consumer_cap() {
        let post = include_str!("../testdata/quasarzone/post.html");
        let body = between(post, "<h1", "v2-view-author");
        let posts: Vec<_> = (0..13).map(|i| serde_json::json!({
            "number": format!("{}", 2007202 + i), "title": "스팀 무료 게임",
            "url": format!("https://quasarzone.com/bbs/qb_saleinfo/views/{}", 2007202 + i), "body": body,
        })).collect();
        let seen: BTreeSet<String> = (0..12).map(|i| format!("qz{}", 2007202 + i)).collect();
        let path =
            std::env::temp_dir().join(format!("quasarzone-seen-{}.json", std::process::id()));
        write_quasarzone_test_snapshot(&path, posts, now());
        let found = scan_quasarzone_snapshot(&path, &seen, 12).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "quasarzone:qz2007214");
    }

    #[test]
    fn quasarzone_snapshot_accepts_a_file_written_after_the_hunt_started() {
        let post = include_str!("../testdata/quasarzone/post.html");
        let path =
            std::env::temp_dir().join(format!("quasarzone-clock-{}.json", std::process::id()));
        write_quasarzone_test_snapshot(
            &path,
            vec![serde_json::json!({
                "number": "2007202", "title": "스팀 무료 게임",
                "url": "https://quasarzone.com/bbs/qb_saleinfo/views/2007202",
                "body": between(post, "<h1", "v2-view-author"),
            })],
            now(),
        );
        let hunt_started_at = now().saturating_sub(1);
        assert!(scan_quasarzone_snapshot(&path, &BTreeSet::new(), 12).is_ok());
        assert!(hunt_started_at < now());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn quasarzone_snapshot_never_treats_incomplete_or_stale_data_as_no_deals() {
        let path =
            std::env::temp_dir().join(format!("quasarzone-invalid-{}.json", std::process::id()));
        let mut snapshot: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/quasarzone/snapshot.json")).unwrap();
        snapshot["written_at"] = serde_json::json!(now());
        snapshot["complete"] = serde_json::json!(false);
        snapshot["error"] = serde_json::json!("challenge");
        std::fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        let error = scan_quasarzone_snapshot(&path, &BTreeSet::new(), 12)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("incomplete (challenge)"), "{error}");
        snapshot["complete"] = serde_json::json!(true);
        snapshot["error"] = serde_json::Value::Null;
        snapshot["written_at"] = serde_json::json!(now() - QUASARZONE_MAX_AGE_SECS - 1);
        std::fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        assert!(scan_quasarzone_snapshot(&path, &BTreeSet::new(), 12).is_err());
        // The producer's attempt file says why the snapshot went stale.
        let attempt = path.with_extension("attempt.json");
        std::fs::write(
            &attempt,
            br#"{"schema_version":1,"attempted_at":1,"error":"handoff"}"#,
        )
        .unwrap();
        let error = scan_quasarzone_snapshot(&path, &BTreeSet::new(), 12)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("stale (last attempt: handoff)"), "{error}");
        std::fs::remove_file(&path).unwrap();
        let error = format!(
            "{:#}",
            scan_quasarzone_snapshot(&path, &BTreeSet::new(), 12)
                .err()
                .unwrap()
        );
        assert!(error.contains("(last attempt: handoff)"), "{error}");
        std::fs::remove_file(attempt).unwrap();
    }

    #[test]
    fn gamerpower_lists_off_steam_pc_giveaways_only_on_pages_the_runner_may_claim() {
        let (base, log) = fake_http::serve(|_, target, _| match target {
            "/open/keyhub-steam" | "/open/keyhub-codes" | "/open/keyhub-not-steam" => {
                (301, "https://key-hub.eu/giveaway/128".into())
            }
            "/open/awa" => (301, "https://na.alienwarearena.com/ucf/show/1/x".into()),
            "/open/steam" => (301, "https://store.steampowered.com/app/10/".into()),
            _ => (404, String::new()),
        });
        let mut not_steam = gp(&base, 7, "Y Giveaway", "PC, Steam", "keyhub-not-steam");
        not_steam.description = "Redeem your key in-game (not a Steam key).".into();
        let list = [
            gp(&base, 1, "X Steam Key Giveaway", "PC", "keyhub-steam"),
            gp(&base, 2, "Free Rocket League Codes", "PC", "keyhub-codes"),
            gp(&base, 3, "X (Humble)", "PC, DRM-Free", "humble"),
            gp(&base, 4, "X", "PC", "awa"),
            gp(&base, 5, "X", "PC", "read-before"),
            gp(&base, 6, "X", "PC, Steam", "steam"),
            not_steam,
        ];
        let seen = BTreeSet::from(["gamerpower:5".to_string()]);
        let (found, errors) = gamerpower(
            &no_redirects(),
            &list,
            &HashSet::new(),
            &seen,
            &mut HashMap::new(),
            GamerPowerPass {
                now_unix: 1_700_000_000,
                max_threads: limits().max_threads_per_run,
                epic_enabled: true,
            },
        );
        assert!(errors.is_empty(), "{errors:?}");
        let queued = queue_runner_pages(&mut State::default(), found, &all_sites());

        assert_eq!(
            requested(&log),
            [
                "/open/keyhub-steam",
                "/open/keyhub-codes",
                "/open/awa",
                "/open/steam",
                "/open/keyhub-not-steam"
            ]
        );
        let by_id = |id: &str| queued.iter().find(|f| f.id == id).unwrap();
        let refusal = |id: &str| by_id(id).pre_status.as_ref().map(|(s, _)| *s);
        assert_eq!(
            by_id("gamerpower:1").claim_url.as_deref(),
            Some("https://key-hub.eu/giveaway/128")
        );
        assert_eq!(refusal("gamerpower:1"), None);
        assert_eq!(refusal("gamerpower:2"), Some(Status::NotSteam));
        assert_eq!(refusal("gamerpower:7"), Some(Status::NotSteam));
        // Read once and dropped as chatter: nothing here for the runner or ASF.
        let awa = by_id("gamerpower:4");
        assert!(awa.claim_url.is_none() && awa.licenses.is_empty());
        assert!(matches!(&awa.origin, Origin::Post(t) if t == "gamerpower:4"));
        let steam = by_id("gamerpower:6");
        assert_eq!(steam.licenses, ["a/10"]);
        assert!(matches!(steam.origin, Origin::Listing));
    }

    #[test]
    fn gamerpower_disabled_epic_does_not_resolve_or_queue_the_product() {
        let (base, log) = fake_http::serve(|_, target, _| match target {
            "/open/epic" => (302, "https://store.epicgames.com/p/test-game".into()),
            "/open/steam" => (302, "https://store.steampowered.com/app/570/".into()),
            _ => (404, String::new()),
        });
        let list = [
            gp(&base, 31, "Epic game", "PC, Epic Games Store", "epic"),
            gp(&base, 32, "Steam game", "PC, Steam", "steam"),
        ];
        let run = |epic_enabled| {
            gamerpower(
                &no_redirects(),
                &list,
                &HashSet::new(),
                &BTreeSet::new(),
                &mut HashMap::new(),
                GamerPowerPass {
                    now_unix: 1_700_000_000,
                    max_threads: 15,
                    epic_enabled,
                },
            )
        };

        let (off, errors) = run(false);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(requested(&log), ["/open/steam"]);
        assert_eq!(
            off.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
            ["gamerpower:32"]
        );

        let (on, errors) = run(true);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(on.iter().any(|f| f.id == "epic:test-game"));
        assert!(on.iter().any(|f| f.id == "gamerpower:32"));
    }

    #[test]
    fn gamerpower_epic_pc_product_queues_one_canonical_offer_without_fetching_epic() {
        let (base, log) = fake_http::serve(|_, target, _| match target {
            "/open/desktop" => (
                302,
                "https://store.epicgames.com/p/sample-game?ref=feed".into(),
            ),
            "/open/duplicate" => (
                302,
                "https://store.epicgames.com/ko-KR/p/sample-game/".into(),
            ),
            "/open/collection" => (
                302,
                "https://store.epicgames.com/sales-and-specials/epic-extras".into(),
            ),
            "/open/other" => (
                302,
                "https://na.alienwarearena.com/ucf/show/1/example".into(),
            ),
            _ => (404, String::new()),
        });
        let pc = "PC, Epic Games Store";
        let mut desktop = gp(&base, 11, "Sample Game", pc, "desktop");
        desktop.end_date = "2099-01-03 23:59:00".into();
        let mut expired = gp(&base, 16, "Expired", pc, "expired");
        expired.end_date = "2020-01-01 23:59:00".into();
        let mut inactive = gp(&base, 17, "Inactive", pc, "inactive");
        inactive.status = "Expired".into();
        let mut loot = gp(&base, 18, "Loot", pc, "loot");
        loot.offer_type = "Loot".into();
        let list = [
            desktop,
            gp(&base, 12, "Same game", pc, "duplicate"),
            gp(&base, 13, "Collection", pc, "collection"),
            gp(&base, 14, "External", pc, "other"),
            gp(
                &base,
                15,
                "Mobile",
                "Epic Games Store, Android, iOS",
                "mobile",
            ),
            expired,
            inactive,
            loot,
            gp(
                &base,
                19,
                "Excluded",
                "PC, Epic Games Store, DRM-Free",
                "excluded",
            ),
        ];
        let mut routes = HashMap::new();
        let run = |known: &HashSet<String>, routes: &mut HashMap<_, _>| {
            gamerpower(
                &no_redirects(),
                &list,
                known,
                &BTreeSet::new(),
                routes,
                GamerPowerPass {
                    now_unix: 1_700_000_000,
                    max_threads: 15,
                    epic_enabled: true,
                },
            )
        };
        let (found, errors) = run(&HashSet::new(), &mut routes);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            requested(&log),
            [
                "/open/desktop",
                "/open/duplicate",
                "/open/collection",
                "/open/other"
            ]
        );
        let found = queue_runner_pages(&mut State::default(), found, &all_sites());
        let [f] = found.as_slice() else {
            panic!("expected one desktop listing");
        };
        assert_eq!(f.id, "epic:sample-game");
        assert_eq!(
            f.claim_url.as_deref(),
            Some("https://store.epicgames.com/en-US/p/sample-game")
        );
        assert_eq!(f.ends.as_deref(), Some("2099-01-03 23:59:00"));
        assert_eq!(
            f.pre_status.as_ref().map(|(status, _)| *status),
            Some(Status::Tracking)
        );
        assert!(f.licenses.is_empty() && f.keys.is_empty());
        let (again, errors) = run(&HashSet::from([f.id.clone()]), &mut routes);
        assert!(errors.is_empty() && again.is_empty());
        assert_eq!(requested(&log).len(), 4);
    }

    #[test]
    fn gamerpower_epic_and_weekly_links_share_offer_and_runner_identity() {
        let plain = "https://store.epicgames.com/p/sample-game?ref=feed";
        let weekly = "https://store.epicgames.com/en-US/p/sample-game";
        let localized = "https://store.epicgames.com/ko-KR/p/sample-game/#section";
        assert_eq!(runner_key(plain), runner_key(weekly));
        assert_eq!(runner_key(localized), runner_key(weekly));
        for bad in [
            "https://store.epicgames.com/sales-and-specials/epic-extras",
            "https://store.epicgames.com/en-US/p/",
            "https://store.epicgames.com/en-US/p/game/other",
            "https://store.epicgames.com.example.invalid/p/game",
            "http://store.epicgames.com/p/game",
            "https://store.epicgames.com:444/p/game",
        ] {
            assert!(!epic_store_page(bad), "{bad}");
        }
        let mut from_feed = runner_offer("epic:sample-game", plain, Status::Tracking);
        from_feed.source = "GamerPower".into();
        from_feed.ends = Some("2020-01-01 23:59:00".into());
        let from_weekly = runner_offer("epic:sample-game", weekly, Status::Owned);
        assert!(dedup_compatible(&from_feed, &from_weekly));
        let mut state = State {
            offers: vec![from_feed],
            ..State::default()
        };
        sort_owner_list(&mut state, &HashMap::new());
        assert_eq!(state.offers[0].status, Status::Failed);
        record(&mut state, from_weekly);
        assert_eq!(state.offers.len(), 1);
        assert_eq!(state.offers[0].status, Status::Owned);
    }

    #[test]
    fn a_gamerpower_giveaway_whose_link_fails_is_tried_again_next_run() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let (base, _) = fake_http::serve(move |_, target, _| match target {
            "/open/flaky" if counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 => {
                (503, String::new())
            }
            "/open/flaky" => (301, "https://key-hub.eu/giveaway/128".into()),
            "/open/no-redirect" => (200, "{}".into()),
            _ => (404, String::new()),
        });
        let list = [
            gp(&base, 1, "X Steam Key Giveaway", "PC", "flaky"),
            gp(&base, 2, "Y", "PC, Steam", "no-redirect"),
        ];
        let (found, errors) = gamerpower(
            &no_redirects(),
            &list,
            &HashSet::new(),
            &BTreeSet::new(),
            &mut HashMap::new(),
            GamerPowerPass {
                now_unix: 1_700_000_000,
                max_threads: limits().max_threads_per_run,
                epic_enabled: true,
            },
        );
        assert!(found.is_empty());
        assert_eq!(errors.len(), 2, "{errors:?}");

        let (found, _) = gamerpower(
            &no_redirects(),
            &list,
            &HashSet::new(),
            &BTreeSet::new(),
            &mut HashMap::new(),
            GamerPowerPass {
                now_unix: 1_700_000_000,
                max_threads: limits().max_threads_per_run,
                epic_enabled: true,
            },
        );
        assert_eq!(
            found
                .iter()
                .map(|f| (f.id.as_str(), f.claim_url.as_deref()))
                .collect::<Vec<_>>(),
            [("gamerpower:1", Some("https://key-hub.eu/giveaway/128"))]
        );
    }

    #[test]
    fn a_gamerpower_redirect_chain_is_followed_to_its_steam_page() {
        let (base, log) = fake_http::serve(|_, target, _| match target {
            "/open/chain" => (302, "/hop/1".into()),
            "/hop/1" => (301, "/hop/2".into()),
            "/hop/2" => (301, "https://store.steampowered.com/app/10/".into()),
            _ => (404, String::new()),
        });
        let list = [gp(&base, 1, "X", "PC, Steam", "chain")];
        let (found, errors) = gamerpower(
            &no_redirects(),
            &list,
            &HashSet::new(),
            &BTreeSet::new(),
            &mut HashMap::new(),
            GamerPowerPass {
                now_unix: 1_700_000_000,
                max_threads: limits().max_threads_per_run,
                epic_enabled: true,
            },
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(found[0].url, "https://store.steampowered.com/app/10/");
        assert_eq!(found[0].licenses, ["a/10"]);
        assert_eq!(requested(&log), ["/open/chain", "/hop/1", "/hop/2"]);
    }

    #[test]
    fn a_gamerpower_redirect_stops_only_at_a_steam_store_or_runner_page() {
        let tracker_to_steam =
            "/track/1?to=https://store.steampowered.com/app/10/&g=https://gleam.io/abc/x";
        let landing_naming_steam = "/landing?u=https://store.steampowered.com/app/20/";
        let (base, log) = fake_http::serve(move |_, target, _| match target {
            "/open/tracked" => (302, tracker_to_steam.into()),
            t if t == tracker_to_steam => (302, "/track/2".into()),
            "/track/2" => (302, "https://key-hub.eu/giveaway/5".into()),
            "/open/landing" => (302, landing_naming_steam.into()),
            t if t == landing_naming_steam => (200, "{}".into()),
            _ => (404, String::new()),
        });
        let list = [
            gp(&base, 1, "X Steam Key Giveaway", "PC, Steam", "tracked"),
            gp(&base, 2, "Y", "PC, Steam", "landing"),
        ];
        let (found, errors) = gamerpower(
            &no_redirects(),
            &list,
            &HashSet::new(),
            &BTreeSet::new(),
            &mut HashMap::new(),
            GamerPowerPass {
                now_unix: 1_700_000_000,
                max_threads: limits().max_threads_per_run,
                epic_enabled: true,
            },
        );
        assert!(errors.is_empty(), "{errors:?}");
        // Links inside a redirect's query are no landing: the chain goes on past them, and the
        // runner page that ends it is not requested.
        assert_eq!(
            requested(&log),
            [
                "/open/tracked",
                tracker_to_steam,
                "/track/2",
                "/open/landing",
                landing_naming_steam
            ]
        );
        assert_eq!(found[0].url, "https://key-hub.eu/giveaway/5");
        assert!(found[0].licenses.is_empty());
        assert_eq!(found[1].url, format!("{base}{landing_naming_steam}"));
        assert!(found[1].licenses.is_empty());
    }

    #[test]
    fn steam_giveaways_never_wait_behind_the_off_steam_open_budget() {
        let (base, log) = fake_http::serve(|_, target, _| match target {
            "/open/steam" => (301, "https://store.steampowered.com/app/20/".into()),
            _ => (301, "https://na.alienwarearena.com/ucf/show/1/x".into()),
        });
        let mut list: Vec<GamerPower> = (1..=limits().max_threads_per_run as u64 + 1)
            .map(|n| gp(&base, n, "X", "PC", &format!("off-{n}")))
            .collect();
        list.push(gp(&base, 100, "Y", "PC, Steam", "steam"));
        let (found, _) = gamerpower(
            &no_redirects(),
            &list,
            &HashSet::new(),
            &BTreeSet::new(),
            &mut HashMap::new(),
            GamerPowerPass {
                now_unix: 1_700_000_000,
                max_threads: limits().max_threads_per_run,
                epic_enabled: true,
            },
        );
        let opened = requested(&log);
        assert_eq!(
            opened
                .iter()
                .filter(|t| t.starts_with("/open/off-"))
                .count(),
            limits().max_threads_per_run
        );
        let steam = found.iter().find(|f| f.id == "gamerpower:100").unwrap();
        assert_eq!(steam.licenses, ["a/20"]);
    }

    #[test]
    fn a_cached_gamerpower_landing_opens_nothing_and_spends_no_off_steam_budget() {
        let (base, log) =
            fake_http::serve(|_, _, _| (301, "https://na.alienwarearena.com/ucf/show/1/x".into()));
        let t0 = 1_700_000_000;
        let list: Vec<GamerPower> = (1..=limits().max_threads_per_run as u64 + 1)
            .map(|n| gp(&base, n, "X", "PC", &format!("off-{n}")))
            .collect();
        let mut routes: HashMap<String, CachedRoute> = list[..limits().max_threads_per_run]
            .iter()
            .map(|g| {
                let route = CachedRoute {
                    url: "https://key-hub.eu/giveaway/1".into(),
                    checked_at: t0,
                };
                (g.open_giveaway_url.clone(), route)
            })
            .collect();
        let (found, errors) = gamerpower(
            &no_redirects(),
            &list,
            &HashSet::new(),
            &BTreeSet::new(),
            &mut routes,
            GamerPowerPass {
                now_unix: t0 + 86_400,
                max_threads: limits().max_threads_per_run,
                epic_enabled: true,
            },
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(found.len(), limits().max_threads_per_run + 1);
        assert_eq!(
            requested(&log),
            [format!("/open/off-{}", limits().max_threads_per_run + 1)]
        );
    }

    fn found(id: &str, claim: &str, origin: Origin) -> Found {
        Found {
            id: id.into(),
            source: "test",
            title: id.into(),
            url: format!("https://example.com/{id}"),
            claim_url: Some(claim.into()),
            ends: None,
            licenses: Vec::new(),
            keys: Vec::new(),
            offer_type: String::new(),
            description: String::new(),
            instructions: String::new(),
            text: "A Steam key".into(),
            from_giveaway_list: false,
            pre_status: None,
            dungeonloot_claim: false,
            origin,
        }
    }

    fn refusal(f: &Found) -> Option<Status> {
        f.pre_status.as_ref().map(|(s, _)| *s)
    }

    #[test]
    fn a_keyjoker_listing_keeps_its_steam_identity_and_runner_page() {
        let f = listed(
            giveaways::Giveaway {
                id: "keyjoker:assassin-of-dombardos".into(),
                source: "KeyJoker",
                title: "Assassin Of Dombardos".into(),
                url: "https://www.keyjoker.com/giveaways/assassin-of-dombardos".into(),
                appid: Some(4546240),
                license_appid: None,
                text: "Steam key".into(),
            },
            "Assassin Of Dombardos".into(),
        );
        assert_eq!(f.url, "https://store.steampowered.com/app/4546240/");
        assert_eq!(
            f.claim_url.as_deref(),
            Some("https://www.keyjoker.com/giveaways/assassin-of-dombardos")
        );
        assert!(f.licenses.is_empty(), "the runner, not ASF, earns this key");
    }

    #[test]
    fn every_runner_page_reaches_the_runner_only_through_the_free_steam_gate() {
        let keyhub_card = |n: u32, image: &str| giveaways::Giveaway {
            id: format!("keyhub:{n}"),
            source: "KeyHub",
            title: String::new(),
            url: format!("https://key-hub.eu/giveaway/{n}"),
            appid: None,
            license_appid: None,
            text: format!(
                r#"Active giveaways
                <div class="card"><a href="/giveaway/{n}"><img src="{image}"></a></div>"#
            ),
        };
        let mut board_post = found(
            "ruliweb:ruli9",
            "https://key-hub.eu/giveaway/9",
            Origin::Post("ruli9".into()),
        );
        board_post.text = "무료 키 배포 (DRM-free)".into();
        let run = vec![
            listed(
                keyhub_card(
                    1,
                    "https://steamcdn-a.akamaihd.net/steam/apps/255690/header.jpg",
                ),
                "GRID 2 Track Pack".into(),
            ),
            listed(
                keyhub_card(2, "https://i.imgur.com/57UQszP.jpg"),
                "keyhub:2".into(),
            ),
            board_post,
        ];
        let queued = queue_runner_pages(&mut State::default(), run, &all_sites());
        let by_id = |id: &str| queued.iter().find(|f| f.id == id).unwrap();
        assert_eq!(refusal(by_id("keyhub:1")), None);
        assert_eq!(refusal(by_id("keyhub:2")), Some(Status::NotSteam));
        assert_eq!(refusal(by_id("ruliweb:ruli9")), Some(Status::NotSteam));
    }

    #[test]
    fn a_refused_runner_giveaway_never_becomes_a_license_attempt() {
        let body = r#"<td class="t_f" id="postmessage_1">《X》非steam 版
            <a href="https://store.steampowered.com/app/10/">商店</a>
            <a href="https://key-hub.eu/giveaway/7">KeyHub</a></td>"#;
        let post = parse_keylol_thread_body("KeyHub送X", body);
        let mut thread = found(
            "keylol:t7",
            post.claim_url.as_deref().unwrap(),
            Origin::Thread("t7".into()),
        );
        thread.licenses = post.licenses;
        thread.text = post.text;
        // A board post's parser keeps every Steam link it sees.
        let mut board_post = found(
            "ruliweb:ruli8",
            "https://key-hub.eu/giveaway/8",
            Origin::Post("ruli8".into()),
        );
        board_post.licenses = vec!["a/20".into()];
        board_post.text =
            r#"X 무료 <a href="https://store.steampowered.com/app/20/">상점</a> (not a Steam key)"#
                .into();
        let queued = queue_runner_pages(
            &mut State::default(),
            vec![thread, board_post],
            &all_sites(),
        );
        for f in &queued {
            assert!(f.licenses.is_empty(), "{}", f.id);
            assert_eq!(refusal(f), Some(Status::NotSteam), "{}", f.id);
        }
    }

    #[test]
    fn posted_keys_survive_an_unfinishable_runner_page() {
        for link in [
            "https://freeru.cc/en/games/giveaways/games/bigrandomsteam",
            "https://freeanywhere.net/222",
        ] {
            let mut post = found("keylol:key", link, Origin::Thread("key".into()));
            post.keys = vec!["Q7RZK-4M2PX-9WBTD".into()];
            post.text = format!(r#"Steam key Q7RZK-4M2PX-9WBTD <a href="{link}">giveaway</a>"#);
            let queued = queue_runner_pages(&mut State::default(), vec![post], &all_sites());
            assert_eq!(queued.len(), 1, "{link}");
            assert_eq!(queued[0].keys, ["Q7RZK-4M2PX-9WBTD"], "{link}");
            assert_eq!(refusal(&queued[0]), None, "{link}");
            let mut state = State::default();
            let mut keys_left = 1;
            let mut limited = false;
            let source = runner_offer("keylol:key", link, Status::NeedsYou);
            let redeemed = redeem_keys(
                &fake_asf(Some("OK")),
                &mut state,
                &source,
                &queued[0].keys,
                &mut keys_left,
                &mut limited,
                false,
            )
            .unwrap();
            assert!(redeemed.granted, "{link}");
            assert_eq!(keys_left, 0, "{link}");
        }
    }

    #[test]
    fn a_runner_page_found_twice_in_one_run_or_already_listed_is_queued_once() {
        let hellward = "https://www.indiedb.com/giveaways/hellward-pilgrimage";
        let mut state = State {
            offers: vec![runner_offer(
                "keyhub:1",
                "https://key-hub.eu/giveaway/1",
                Status::NeedsYou,
            )],
            ..State::default()
        };
        let run = vec![
            found("keylol:t1", hellward, Origin::Thread("t1".into())),
            found(
                "indiedb:hellward-pilgrimage",
                hellward,
                Origin::Thread("indiedb:hellward-pilgrimage".into()),
            ),
            found("gamerpower:9", &format!("{hellward}/"), Origin::Listing),
            found(
                "keyhub:1-again",
                "https://key-hub.eu/giveaway/1",
                Origin::Post("kh1".into()),
            ),
            found(
                "keylol:t2",
                "https://gleam.io/abc/x",
                Origin::Thread("t2".into()),
            ),
        ];
        let kept: Vec<String> = queue_runner_pages(&mut state, run, &all_sites())
            .into_iter()
            .map(|f| f.id)
            .collect();
        assert_eq!(kept, ["keylol:t1", "keylol:t2"]);
        for read in ["indiedb:hellward-pilgrimage", "gamerpower:9", "kh1"] {
            assert!(state.seen_threads.contains(read), "{read}");
        }
    }

    #[test]
    fn a_runner_page_already_listed_under_a_www_or_query_link_is_not_queued_again() {
        let mut state = State {
            offers: vec![runner_offer(
                "keylol:9",
                "https://www.key-hub.eu/giveaway/1?ref=keylol",
                Status::NeedsYou,
            )],
            ..State::default()
        };
        let run = vec![found(
            "keyhub:1",
            "https://key-hub.eu/giveaway/1",
            Origin::Post("kh1".into()),
        )];
        assert!(queue_runner_pages(&mut state, run, &all_sites()).is_empty());
        assert!(state.seen_threads.contains("kh1"));
    }

    #[test]
    fn an_epic_order_stopped_at_a_human_check_waits_on_the_owner_while_it_runs() {
        let page = "https://store.epicgames.com/p/strange-antiquities-e37660";
        let epic = |ends: &str| {
            let mut o = runner_offer("epic:strange-antiquities-e37660", page, Status::Failed);
            o.ends = Some(ends.into());
            o
        };
        let row = |detail: &str, signin: &str| {
            parse_runner_rows(&format!(
                r#"[{{"url":"{page}","status":"needs_you","detail":"{detail}","at":4000{signin}}}]"#
            ))
            .unwrap()
        };
        let sorted = |ends: &str, detail: &str, signin: &str| {
            let mut state = State {
                offers: vec![epic(ends)],
                ..State::default()
            };
            sort_owner_list(&mut state, &row(detail, signin));
            state.offers[0].status
        };
        let running = "2999-01-01T00:00:00.000Z";
        assert_eq!(
            sorted(running, "human check on the page", ""),
            Status::NeedsYou
        );
        assert_eq!(
            sorted(running, "Epic Talon on the page", ""),
            Status::NeedsYou
        );
        assert_eq!(sorted(running, "checkout captcha", ""), Status::NeedsYou);
        assert_eq!(
            sorted(running, "Epic showed a bot check", ""),
            Status::NeedsYou
        );
        assert_eq!(
            sorted("2020-01-01T00:00:00.000Z", "human check on the page", ""),
            Status::Failed
        );
        assert_eq!(
            sorted(running, "gave up after 6 visits: tasks open", ""),
            Status::Failed
        );
        assert_eq!(
            sorted(running, "sign in", r#","signin":"epicgames""#),
            Status::Failed
        );
    }

    #[test]
    fn an_old_query_row_later_in_the_file_does_not_undo_the_newer_page_row() {
        let page = "https://key-hub.eu/giveaway/128";
        let mut state = State {
            offers: vec![runner_offer("keyhub:128", page, Status::Tracking)],
            ..State::default()
        };
        merge_results(
            "alias-order",
            r#"[{"url":"https://key-hub.eu/giveaway/128","status":"needs_you","detail":"reCAPTCHA on the page","at":6000},
                {"url":"https://www.key-hub.eu/giveaway/128?ref=keylol","status":"failed","detail":"gave up after 6 visits","at":4000}]"#,
            &asf_at("http://127.0.0.1:9"),
            &mut state,
        );
        assert_eq!(state.offers[0].status, Status::NeedsYou);
    }

    #[test]
    fn of_two_runner_rows_for_one_page_the_newer_one_counts() {
        let rows = parse_runner_rows(
            r#"[{"url":"https://key-hub.eu/giveaway/128","status":"needs_you","detail":"reCAPTCHA on the page","at":6000},
                {"url":"https://www.key-hub.eu/giveaway/128?ref=keylol","status":"failed","detail":"gave up after 6 visits","at":4000}]"#,
        )
        .unwrap();
        assert_eq!(
            rows["https://key-hub.eu/giveaway/128"].status,
            Status::NeedsYou
        );
    }

    #[test]
    fn a_page_of_a_site_switched_off_is_not_queued_and_its_post_is_read() {
        let run = || {
            vec![
                found(
                    "keylol:t1",
                    "https://gleam.io/abc/x",
                    Origin::Thread("t1".into()),
                ),
                found(
                    "gamerpower:7",
                    "https://na.alienwarearena.com/ucf/show/7/x",
                    Origin::Listing,
                ),
                found(
                    "ruliweb:r1",
                    "https://key-hub.eu/giveaway/3",
                    Origin::Post("r1".into()),
                ),
            ]
        };
        let ids = |state: &mut State, sites: &settings::Sites| -> Vec<String> {
            queue_runner_pages(state, run(), sites)
                .into_iter()
                .map(|f| f.id)
                .collect()
        };
        assert_eq!(
            ids(&mut State::default(), &all_sites()),
            ["keylol:t1", "gamerpower:7", "ruliweb:r1"]
        );
        for (switch, gone, read) in [
            ("gleam", "keylol:t1", "t1"),
            ("alienware_giveaways", "gamerpower:7", "gamerpower:7"),
            ("keyhub", "ruliweb:r1", "r1"),
        ] {
            let mut doc = serde_json::json!({ "sites": {} });
            doc["sites"][switch] = json!(false);
            let sites = settings::Settings::from_doc(&doc).0.sites;
            let mut state = State::default();
            let kept = ids(&mut state, &sites);
            assert!(
                !kept.iter().any(|id| id == gone),
                "sites.{switch}: {kept:?}"
            );
            assert_eq!(kept.len(), 2, "sites.{switch}: {kept:?}");
            assert!(state.seen_threads.contains(read), "sites.{switch}");
        }
    }

    fn all_sites() -> settings::Sites {
        settings::Settings::default().sites
    }

    fn all_stores() -> settings::Stores {
        settings::Settings::default().stores
    }

    #[test]
    fn each_board_scan_has_its_own_source_switch() {
        for board in BOARDS.iter() {
            let mut doc = json!({ "pqpsteam": { "sources": {} } });
            doc["pqpsteam"]["sources"][board.key] = json!(false);
            let sources = settings::Settings::from_doc(&doc).0.sources;
            assert!(!sources.board(board.key), "{}", board.key);
            let others_on = BOARDS
                .iter()
                .filter(|b| b.key != board.key)
                .all(|b| sources.board(b.key));
            assert!(others_on, "{}", board.key);
        }
    }

    #[test]
    fn a_store_switched_off_runs_no_pass() {
        let ran = std::cell::Cell::new(false);
        let run = store_pass(false, || {
            ran.set(true);
            StoreRun::default()
        });
        assert!(!ran.get() && run.offers.is_empty() && run.errors.is_empty());
        store_pass(true, || {
            ran.set(true);
            StoreRun::default()
        });
        assert!(ran.get());
    }

    #[test]
    fn alienware_assigned_steam_key_is_kept_redeemed_and_masked_while_fanatical_code_is_not_sent_to_asf()
     {
        let (asf, commands) = fake_asf_logged(Some("OK"));
        let awa = stores::Alienware {
            account: stores::AwaAccount {
                arp: 100,
                tier: 1,
                game_purchased: true,
                purchases: HashSet::new(),
            },
            vault: Vec::new(),
            community: Ok(Vec::new()),
            assigned_keys: vec![
                stores::AwaAssignedKey {
                    id: "awa:giveaway:2170863".into(),
                    title: "Zero King (Beta)".into(),
                    url: "https://www.alienwarearena.com/ucf/show/2170863/x".into(),
                    key: "Q7RZK-4M2PX-9WBTD".into(),
                    is_fanatical: false,
                    is_not_steam: false,
                },
                stores::AwaAssignedKey {
                    id: "awa:giveaway:1249".into(),
                    title: "FatalZone".into(),
                    url: stores::AWA_REWARDS_URL.into(),
                    key: "M3QPX-7RZ2K-W9TBD".into(),
                    is_fanatical: true,
                    is_not_steam: false,
                },
            ],
        };
        let mut gp_offer = Offer::new(
            "gamerpower:2817".into(),
            "GamerPower",
            "Zero King (Beta)".into(),
            "https://www.gamerpower.com/zero-king".into(),
            Status::Notified,
            String::new(),
        );
        gp_offer.claim_url = Some("https://www.alienwarearena.com/ucf/show/2170863/x/".into());
        let mut state = State {
            offers: vec![gp_offer],
            ..State::default()
        };
        let path = std::env::temp_dir().join(format!("awa-keys-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut vault = KeyVault::load(&path).unwrap();
        let (mut keys_left, mut limited) = (limits().max_keys_per_run, false);
        // With `pqpsteam.stores.alienware_keys` off the assigned key waits on Alienware Arena.
        let no_keys = settings::Stores {
            alienware_keys: false,
            ..all_stores()
        };
        settle_alienware(
            &awa,
            &asf,
            &HashSet::new(),
            &mut state,
            &mut vault,
            &mut keys_left,
            &mut limited,
            false,
            &no_keys,
        )
        .unwrap();
        assert!(commands.lock().unwrap().is_empty());
        assert_eq!(state.offers[0].status, Status::Notified);
        settle_alienware(
            &awa,
            &asf,
            &HashSet::new(),
            &mut state,
            &mut vault,
            &mut keys_left,
            &mut limited,
            false,
            &all_stores(),
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);

        assert_eq!(state.offers[0].status, Status::Claimed);
        assert_eq!(state.offers[0].keys, vec!["Q7RZK-•••••"]);
        assert!(state.tried_keys.contains(&key_id("Q7RZK-4M2PX-9WBTD")));
        assert!(!state.tried_keys.contains(&key_id("M3QPX-7RZ2K-W9TBD")));
        let fanatical_offer = state
            .offers
            .iter()
            .find(|o| o.id == "awa:giveaway:1249")
            .unwrap();
        assert_eq!(fanatical_offer.status, Status::NeedsYou);
        assert_eq!(commands.lock().unwrap().len(), 1);
    }

    #[test]
    fn settle_alienware_matches_a_won_community_giveaway_to_its_existing_offer() {
        let (asf, commands) = fake_asf_logged(Some("OK"));
        let gw_doc = json!({
            "success": true,
            "giveaways": [
                {
                    "giveaway_id": 2176900,
                    "giveaway_name": "Woodle Tree 2: Deluxe+",
                    "giveaway_url": null,
                    "status": "assigned",
                    "value": "Q7RZK-4M2PX-9WBTD",
                    "giveaway_redemption_steps": "1. Open Steam"
                }
            ]
        });
        let awa = stores::Alienware {
            account: stores::AwaAccount {
                arp: 100,
                tier: 1,
                game_purchased: false,
                purchases: HashSet::new(),
            },
            vault: Vec::new(),
            assigned_keys: stores::parse_awa_giveaways_list(&gw_doc),
            community: Ok(Vec::new()),
        };
        let mut state = State {
            offers: vec![Offer::new(
                "awa-community:2176900".into(),
                "Alienware Arena",
                "Woodle Tree 2: Deluxe+".into(),
                COMMUNITY.into(),
                Status::Entered,
                String::new(),
            )],
            ..State::default()
        };
        let path = std::env::temp_dir().join(format!(
            "awa-community-settle-test-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut vault = KeyVault::load(&path).unwrap();
        let (mut keys_left, mut limited) = (limits().max_keys_per_run, false);
        settle_alienware(
            &awa,
            &asf,
            &HashSet::new(),
            &mut state,
            &mut vault,
            &mut keys_left,
            &mut limited,
            false,
            &all_stores(),
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);

        assert_eq!(state.offers.len(), 1, "no duplicate Claimed offer");
        assert_eq!(state.offers[0].id, "awa-community:2176900");
        assert_eq!(state.offers[0].status, Status::Claimed);
        assert_eq!(state.offers[0].keys, vec!["Q7RZK-•••••"]);
        assert!(state.tried_keys.contains(&key_id("Q7RZK-4M2PX-9WBTD")));
        assert_eq!(commands.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_waiting_alienware_giveaway_is_an_hcaptcha_for_the_screen_not_an_oracle_block() {
        let offer = |id: &str, url: &str, status: Status| {
            let mut o = Offer::new(
                id.into(),
                "GamerPower",
                format!("{id} Steam Key Giveaway"),
                "https://www.gamerpower.com/x".into(),
                status,
                "Alienware 오라클 IP 차단·reCAPTCHA 확인 필요".into(),
            );
            o.claim_url = Some(url.into());
            o
        };
        let mut state = State {
            offers: vec![
                offer(
                    "gamerpower:3819",
                    "https://www.alienwarearena.com/ucf/show/2176395/boards/x/fathom-reach-playtest-key-giveaway",
                    Status::Notified,
                ),
                offer(
                    "gamerpower:3803",
                    "https://na.alienwarearena.com/ucf/show/2176307/boards/x/everwind-key-giveaway",
                    Status::NeedsYou,
                ),
                offer(
                    "gamerpower:2817",
                    "https://www.alienwarearena.com/ucf/show/2170863/x",
                    Status::Claimed,
                ),
                offer(
                    "gamerpower:1",
                    "https://example.com/giveaway",
                    Status::NeedsYou,
                ),
            ],
            ..State::default()
        };
        reclassify_awa_giveaways(
            &mut state,
            &reqwest::blocking::Client::new(),
            &mut sites::SteamCache::default(),
            &HashSet::new(),
            &HashMap::new(),
            1_700_000_000,
        );
        let got: Vec<(Status, bool)> = state
            .offers
            .iter()
            .map(|o| (o.status, o.detail.starts_with("hCaptcha")))
            .collect();
        assert_eq!(
            got,
            [
                (Status::Notified, true),
                (Status::NeedsYou, true),
                (Status::Claimed, false),
                (Status::NeedsYou, false),
            ]
        );
        assert!(
            state.offers[..2]
                .iter()
                .all(|o| !o.detail.contains("reCAPTCHA") && !o.detail.contains("오라클"))
        );
    }

    #[test]
    fn waiting_gamesforfarm_giveaways_stay_in_the_runner_queue() {
        let offer = |id: &str, url: &str, status: Status| {
            let mut o = Offer::new(
                id.into(),
                "GamesForFarm",
                id.into(),
                url.into(),
                status,
                "브라우저 러너: auto-task does not run on give.gamesforfarm.com".into(),
            );
            o.claim_url = Some(url.into());
            o
        };
        let mut keyed = offer(
            "freeru:keyed",
            "https://freeru.cc/en/games/giveaways/games/keyed",
            Status::Tracking,
        );
        keyed.keys.push("•••••".into());
        let held = offer(
            "freeanywhere:held",
            "https://freeanywhere.net/held",
            Status::NeedsYou,
        );
        let mut state = State {
            offers: vec![
                offer(
                    "gamesforfarm:168",
                    "https://give.gamesforfarm.com/game?n=168",
                    Status::NeedsYou,
                ),
                offer(
                    "gamesforfarm:200",
                    "https://give.gamesforfarm.com/game?n=200",
                    Status::Notified,
                ),
                offer(
                    "gamesforfarm:100",
                    "https://give.gamesforfarm.com/game?n=100",
                    Status::Claimed,
                ),
                offer(
                    "freeru:bigrandomsteam",
                    "https://freeru.cc/en/games/giveaways/games/bigrandomsteam",
                    Status::Tracking,
                ),
                offer(
                    "freeanywhere:222",
                    "https://freeanywhere.net/222",
                    Status::NeedsYou,
                ),
                offer(
                    "keyhub:128",
                    "https://key-hub.eu/giveaway/128",
                    Status::NeedsYou,
                ),
                keyed,
                held.clone(),
            ],
            held: BTreeMap::from([("freeanywhere:held".into(), Held::default())]),
            ..State::default()
        };
        settle_unfinishable_runner_pages(&mut state);
        let statuses: Vec<Status> = state.offers.iter().map(|o| o.status).collect();
        assert_eq!(
            statuses,
            [
                Status::NeedsYou,
                Status::Notified,
                Status::Claimed,
                Status::Failed,
                Status::Failed,
                Status::NeedsYou,
                Status::Tracking,
                Status::NeedsYou,
            ]
        );
        assert_eq!(state.offers[6].keys, ["•••••"]);
        assert!(state.held.contains_key("freeanywhere:held"));
    }

    #[test]
    fn alienware_vault_queues_one_eligible_direct_steam_game_and_skips_when_one_is_already_open_or_owned()
     {
        let awa = stores::Alienware {
            account: stores::AwaAccount {
                arp: 2500,
                tier: 2,
                game_purchased: false,
                purchases: HashSet::new(),
            },
            vault: vec![stores::AwaVaultGame {
                id: 1248,
                name: "Snow Ash".into(),
                price: 2000,
                tier: 2,
                platform: "Steam".into(),
                in_stock: true,
                disabled: false,
                keys_left: None,
                is_blind_auction: false,
                website_url: "https://store.steampowered.com/app/3367030/Snow_Ash/".into(),
                description: "<p>Game</p>".into(),
                steam_appid: Some(3367030),
                is_fanatical: false,
            }],
            assigned_keys: Vec::new(),
            community: Ok(Vec::new()),
        };
        let path = std::env::temp_dir().join(format!("awa-vault-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut vault = KeyVault::load(&path).unwrap();
        let mut state = State::default();
        let (mut keys_left, mut limited) = (limits().max_keys_per_run, false);
        // With `pqpsteam.stores.alienware_vault` off no Game Vault target is picked.
        let no_vault = settings::Stores {
            alienware_vault: false,
            ..all_stores()
        };
        settle_alienware(
            &awa,
            &fake_asf(Some("OK")),
            &HashSet::new(),
            &mut state,
            &mut vault,
            &mut keys_left,
            &mut limited,
            false,
            &no_vault,
        )
        .unwrap();
        assert!(state.offers.is_empty());
        settle_alienware(
            &awa,
            &fake_asf(Some("OK")),
            &HashSet::new(),
            &mut state,
            &mut vault,
            &mut keys_left,
            &mut limited,
            false,
            &all_stores(),
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);

        assert_eq!(state.offers.len(), 1);
        assert_eq!(state.offers[0].id, "awa:vault:1248");
        assert_eq!(state.offers[0].status, Status::NeedsYou);
        assert_eq!(
            state.offers[0].claim_url.as_deref(),
            Some("https://www.alienwarearena.com/marketplace/game-vault?claim=1248")
        );

        // If the user now owns the game on Steam, reconcile marks it Owned.
        settle_alienware(
            &awa,
            &fake_asf(Some("OK")),
            &HashSet::from([3367030]),
            &mut state,
            &mut vault,
            &mut keys_left,
            &mut limited,
            false,
            &all_stores(),
        )
        .unwrap();
        assert_eq!(state.offers[0].status, Status::Owned);
    }

    #[test]
    fn alienware_dry_run_never_touches_asf_or_key_vault() {
        let (asf, commands) = fake_asf_logged(Some("OK"));
        let awa = stores::Alienware {
            account: stores::AwaAccount {
                arp: 100,
                tier: 1,
                game_purchased: false,
                purchases: HashSet::new(),
            },
            vault: Vec::new(),
            assigned_keys: vec![stores::AwaAssignedKey {
                id: "awa:reward:9".into(),
                title: "Test Key".into(),
                url: stores::AWA_REWARDS_URL.into(),
                key: "Q7RZK-4M2PX-9WBTD".into(),
                is_fanatical: false,
                is_not_steam: false,
            }],
            community: Ok(Vec::new()),
        };
        let path = std::env::temp_dir().join(format!("awa-dry-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut vault = KeyVault::load(&path).unwrap();
        let mut state = State::default();
        let (mut keys_left, mut limited) = (limits().max_keys_per_run, false);
        settle_alienware(
            &awa,
            &asf,
            &HashSet::new(),
            &mut state,
            &mut vault,
            &mut keys_left,
            &mut limited,
            true,
            &all_stores(),
        )
        .unwrap();
        let written = path.exists();
        let _ = std::fs::remove_file(&path);
        assert!(!written);
        assert!(commands.lock().unwrap().is_empty());
        assert!(state.tried_keys.is_empty());
    }

    #[test]
    fn gamerpower_route_cache_hits_within_14_days_and_expires_after() {
        let mut routes = HashMap::new();
        let open = "https://www.gamerpower.com/open/example";
        let t0 = 1_700_000_000;

        // Failed lookup is not cached.
        let miss = resolve_gamerpower_route(&mut routes, open, t0, |_| bail!("503"));
        assert!(miss.is_err());
        assert!(routes.is_empty());

        // Successful lookup is cached.
        let resolved = resolve_gamerpower_route(&mut routes, open, t0, |_| {
            Ok("https://store.steampowered.com/app/12345/".into())
        })
        .unwrap();
        assert_eq!(resolved, "https://store.steampowered.com/app/12345/");
        assert_eq!(routes.len(), 1);

        // Within 14 days: closure must not be called.
        let cached =
            resolve_gamerpower_route(&mut routes, open, t0 + ROUTE_CACHE_TTL_SECS - 1, |_| {
                panic!("cache hit should not call fetch")
            })
            .unwrap();
        assert_eq!(cached, "https://store.steampowered.com/app/12345/");

        // At 14 days: expired and re-fetched.
        let refreshed =
            resolve_gamerpower_route(&mut routes, open, t0 + ROUTE_CACHE_TTL_SECS, |_| {
                Ok("https://www.fanatical.com/en/game/example".into())
            })
            .unwrap();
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
    fn a_key_giveaway_survives_an_owned_license_with_the_same_title() {
        let license = Offer {
            id: "keylol:owned".into(),
            source: "Keylol".into(),
            title: "Conclusion".into(),
            url: "https://keylol.com/t1-1-1".into(),
            claim_url: None,
            ends: None,
            licenses: vec!["a/440".into()],
            keys: Vec::new(),
            status: Status::Owned,
            detail: "owned".into(),
            first_seen: 100,
            notified_at: None,
            signin_site: None,
            signin_cause: None,
        };
        // As `listed` hands a key giveaway on before its key is collected: no license, no key yet.
        let giveaway = Offer {
            id: "keyhub:key".into(),
            source: "KeyHub".into(),
            title: "Conclusion".into(),
            url: "https://key-hub.eu/giveaway/999".into(),
            claim_url: Some("https://key-hub.eu/giveaway/999".into()),
            ends: None,
            licenses: Vec::new(),
            keys: Vec::new(),
            status: Status::NeedsYou,
            detail: String::new(),
            first_seen: 101,
            notified_at: None,
            signin_site: None,
            signin_cause: None,
        };
        assert!(!dedup_compatible(&license, &giveaway));
        assert!(!dedup_compatible(&giveaway, &license));
        for offers in [
            vec![license.clone(), giveaway.clone()],
            vec![giveaway.clone(), license.clone()],
        ] {
            let mut offers = offers;
            deduplicate_offers(&mut offers);
            assert_eq!(offers.len(), 2);
            assert!(offers.iter().any(|offer| offer.id == giveaway.id));
            assert!(offers.iter().any(|offer| offer.id == license.id));
        }
    }

    #[test]
    fn cross_source_dedup_collapses_fanatical_igb_keylol_and_preserves_distinct_dlcs() {
        let igb_offer = Offer {
            id: "igb:vertical-drop-heroes-hd-is-free-on-fanatical".into(),
            source: "IndieGameBundles".into(),
            title: "Vertical Drop Heroes HD is free on Fanatical".into(),
            url: "https://www.indiegamebundles.com/vertical-drop-heroes-hd-is-free-on-fanatical/"
                .into(),
            claim_url: Some("https://www.fanatical.com/en/game/vertical-drop-heroes-hd".into()),
            ends: None,
            licenses: Vec::new(),
            keys: Vec::new(),
            status: Status::NeedsYou,
            detail: "Fanatical API 403 · 직접 확인 필요".into(),
            first_seen: 100,
            notified_at: None,
            signin_site: None,
            signin_cause: None,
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
            signin_site: None,
            signin_cause: None,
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
            signin_site: None,
            signin_cause: None,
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
            signin_site: None,
            signin_cause: None,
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
            signin_site: None,
            signin_cause: None,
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
            signin_site: None,
            signin_cause: None,
        };
        let mut dlc_offers = vec![dlc_a, dlc_b, same_steam];
        deduplicate_offers(&mut dlc_offers);
        assert_eq!(dlc_offers.len(), 2);
        assert_eq!(dlc_offers[0].status, Status::Claimed);
    }

    #[test]
    fn a_runner_page_sharing_a_title_with_an_offer_on_another_site_is_kept_for_the_runner() {
        let mut fanatical = Offer::new(
            "igb:x".into(),
            "IndieGameBundles",
            "Hellward Pilgrimage".into(),
            "https://www.indiegamebundles.com/x/".into(),
            Status::NeedsYou,
            String::new(),
        );
        fanatical.claim_url = Some("https://www.fanatical.com/en/game/hellward-pilgrimage".into());
        let mut runner = Offer::new(
            "gamerpower:9".into(),
            "GamerPower",
            "Hellward Pilgrimage Steam Key Giveaway".into(),
            "https://www.indiedb.com/giveaways/hellward-pilgrimage".into(),
            Status::NeedsYou,
            String::new(),
        );
        runner.claim_url = Some("https://www.indiedb.com/giveaways/hellward-pilgrimage".into());
        let mut offers = vec![fanatical];
        upsert_offer(&mut offers, runner);
        assert!(
            offers.iter().any(|o| o.claim_url.as_deref()
                == Some("https://www.indiedb.com/giveaways/hellward-pilgrimage")),
            "{:?}",
            offers.iter().map(|o| &o.claim_url).collect::<Vec<_>>()
        );
    }

    // gamerpower:152 on the server (2026-12-06): the runner got the Alienware Arena key, ASF
    // refused it, and GamerPower's next listing put the GET KEY step back on the owner list.
    #[test]
    fn a_listing_without_a_key_leaves_an_offer_settled_by_its_key() {
        let awa = "https://eu.alienwarearena.com/ucf/show/1903025/boards/contest-and-giveaways-global/Giveaway/dream-of-mirror-online-summer-fun-dlc-pack";
        let listed = |status: Status, detail: &str| {
            let mut o = Offer::new(
                "gamerpower:152".into(),
                "GamerPower",
                "Dream of Mirror Online Summer Fun DLC Pack Steam Keys".into(),
                awa.into(),
                status,
                detail.into(),
            );
            o.claim_url = Some(awa.into());
            o
        };
        let mut refused = listed(Status::Failed, "ASF: invalid key");
        refused.keys = vec![mask("Q7RZK-4M2PX-9WBTD")];
        let mut offers = vec![refused];
        upsert_offer(
            &mut offers,
            listed(Status::NeedsYou, sites::AWA_GIVEAWAY_DETAIL),
        );
        assert_eq!(
            (offers.len(), offers[0].status, offers[0].detail.as_str()),
            (1, Status::Failed, "ASF: invalid key")
        );

        // The offer the old merge pulled back, as state.json held it on the server: v11 settles it.
        let mut pulled_back = listed(Status::NeedsYou, sites::AWA_GIVEAWAY_DETAIL);
        pulled_back.keys = vec![mask("Q7RZK-4M2PX-9WBTD")];
        // Only a key the vault keeps as refused settles an offer. A key still pending (a
        // SteamGifts candidate waiting for the key budget) or held stays; a Tracking row reopened
        // over a refused key, paused with its site, is settled and its saved status goes; an
        // offer already claimed keeps its outcome whatever a stale pause entry says.
        let other = |id: &str, status: Status, key: &str| {
            let mut o = listed(status, "waiting");
            o.id = id.into();
            o.claim_url = Some(format!("https://www.alienwarearena.com/ucf/show/{id}"));
            o.keys = vec![mask(key)];
            o
        };
        let mut state = State {
            offers: vec![
                pulled_back,
                listed(Status::NeedsYou, sites::AWA_GIVEAWAY_DETAIL),
                other("pending", Status::NeedsYou, "PEND1-4M2PX-9WBTD"),
                other("reopened", Status::Tracking, "REFU2-4M2PX-9WBTD"),
                other("claimed", Status::Claimed, "REFU3-4M2PX-9WBTD"),
            ],
            paused_offers: ["reopened", "claimed"]
                .map(|id| {
                    (
                        id.to_string(),
                        serde_json::from_value(json!({ "status": "needs_you" })).unwrap(),
                    )
                })
                .into(),
            ..State::default()
        };
        let refused = |i: usize, key: &str| {
            let mut kept = KeptKey::of(&state.offers[i], key);
            kept.refused = true;
            kept
        };
        let vault = KeyVault {
            path: PathBuf::new(),
            keys: BTreeMap::from([
                (
                    "awa:giveaway:1903025".to_string(),
                    refused(0, "Q7RZK-4M2PX-9WBTD"),
                ),
                (
                    "awa:giveaway:2".to_string(),
                    refused(3, "REFU2-4M2PX-9WBTD"),
                ),
                (
                    "awa:giveaway:3".to_string(),
                    refused(4, "REFU3-4M2PX-9WBTD"),
                ),
            ]),
        };
        settle_waiting_keyed_offers(&mut state, &vault);
        assert_eq!(
            (state.offers[0].status, state.offers[0].detail.clone()),
            (Status::Failed, kept_key_note())
        );
        assert_eq!(
            state.offers.iter().map(|o| o.status).collect::<Vec<_>>(),
            [
                Status::Failed,
                Status::NeedsYou,
                Status::NeedsYou,
                Status::Failed,
                Status::Claimed
            ]
        );
        assert_eq!(
            state.paused_offers.keys().collect::<Vec<_>>(),
            ["claimed"],
            "only the settled offer's saved status goes"
        );

        // Whichever source comes first, the refused key decides; a keyless claim still wins.
        let mut offers = vec![listed(Status::NeedsYou, sites::AWA_GIVEAWAY_DETAIL)];
        let mut keyed = listed(Status::Failed, "ASF: invalid key");
        keyed.keys = vec![mask("Q7RZK-4M2PX-9WBTD")];
        upsert_offer(&mut offers, keyed.clone());
        assert_eq!(offers[0].status, Status::Failed);
        let mut offers = vec![keyed];
        upsert_offer(&mut offers, listed(Status::Claimed, "ASF: license granted"));
        assert_eq!(offers[0].status, Status::Claimed);

        // A failure with no key is still worth a fresh look when the source lists it again.
        let mut offers = vec![listed(Status::Failed, "브라우저 러너: page did not load")];
        upsert_offer(
            &mut offers,
            listed(Status::NeedsYou, sites::AWA_GIVEAWAY_DETAIL),
        );
        assert_eq!(offers[0].status, Status::NeedsYou);
    }

    #[test]
    fn a_dungeonloot_offer_waiting_for_an_account_survives_dedup_for_the_retry() {
        let waiting = || {
            Offer::new(
                "dungeonloot:hellward-pilgrimage".into(),
                "DungeonLoot",
                "Hellward Pilgrimage".into(),
                "https://www.dungeonloot.com/hellward-pilgrimage".into(),
                Status::NeedsYou,
                "DungeonLoot 재고 있음 · 별도 계정(/etc/pqpsteam/accounts.json) 설정 시 자동 수령"
                    .into(),
            )
        };
        let thread = || {
            Offer::new(
                "keylol:t1".into(),
                "Keylol",
                "【DungeonLoot】《Hellward Pilgrimage》".into(),
                "https://keylol.com/t1-1-1".into(),
                Status::NeedsYou,
                String::new(),
            )
        };
        for mut offers in [vec![thread(), waiting()], vec![waiting(), thread()]] {
            deduplicate_offers(&mut offers);
            assert!(
                offers
                    .iter()
                    .any(|o| o.id == "dungeonloot:hellward-pilgrimage"
                        && awaits_dungeonloot_account(o)),
                "{:?}",
                offers.iter().map(|o| &o.id).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn aliexpress_signin_cause_round_trips_migrates_on_load_and_updates_on_record() {
        let plain = Offer::new(
            "gog:test".into(),
            "GOG",
            "Test".into(),
            "https://www.gog.com/en/game/test".into(),
            Status::Claimed,
            "ok".into(),
        );
        let plain_json = serde_json::to_value(&plain).unwrap();
        assert!(plain_json.get("signin_cause").is_none());
        let plain_back: Offer = serde_json::from_value(plain_json).unwrap();
        assert_eq!(plain_back.signin_cause, None);

        for (cause, wire) in [
            (SigninCause::SessionExpired, "session_expired"),
            (SigninCause::Risk, "risk"),
            (SigninCause::Unknown, "unknown"),
        ] {
            let mut ali = Offer::new(
                ALIEXPRESS_CHECK.into(),
                "AliExpress",
                "AliExpress 확인 필요".into(),
                "https://m.aliexpress.com/p/coin-index/index.html".into(),
                Status::NeedsYou,
                "detail".into(),
            );
            ali.signin_cause = Some(cause);
            let serialized = serde_json::to_value(&ali).unwrap();
            assert_eq!(serialized["signin_cause"], wire);
            let round_tripped: Offer = serde_json::from_value(serialized).unwrap();
            assert_eq!(round_tripped.signin_cause, Some(cause));
        }

        let tmp = std::env::temp_dir().join(format!(
            "pqpsteam-ali-cause-migrate-{}.json",
            std::process::id()
        ));
        let legacy = json!({
            "schema_version": CURRENT_SCHEMA_VERSION,
            "offers": [
                {
                    "id": "signin:aliexpress",
                    "source": "AliExpress",
                    "title": "AliExpress 확인 필요",
                    "url": "https://m.aliexpress.com/p/coin-index/index.html",
                    "status": "needs_you",
                    "detail": "AliExpress 응답 'FAIL_SYS_SESSION_EXPIRED::Session过期' · ‘화면 열기’로 로그인이나 확인을 마쳐 주시면 이어서 진행할게요.",
                    "first_seen": 1700000000
                },
                {
                    "id": "signin:gog",
                    "source": "GOG",
                    "title": "GOG 로그인 필요",
                    "url": "https://www.gog.com/",
                    "status": "needs_you",
                    "detail": "‘화면 열기’로 GOG에 로그인해 주시면 저장해 두고 이어서 진행할게요.",
                    "first_seen": 1700000001
                }
            ]
        });
        std::fs::write(&tmp, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
        let loaded = load_state(&tmp).unwrap();
        assert_eq!(
            loaded.offers[0].signin_cause,
            Some(SigninCause::SessionExpired)
        );
        assert_eq!(loaded.offers[1].signin_cause, None);

        save_state(&tmp, &loaded).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&tmp).unwrap()).unwrap();
        assert_eq!(saved["offers"][0]["signin_cause"], "session_expired");
        assert!(saved["offers"][1].get("signin_cause").is_none());
        let _ = std::fs::remove_file(&tmp);

        let mut state = loaded;
        let mut replacement = Offer::new(
            ALIEXPRESS_CHECK.into(),
            "AliExpress",
            "AliExpress 확인 필요".into(),
            "https://m.aliexpress.com/p/coin-index/index.html".into(),
            Status::NeedsYou,
            "new".into(),
        );
        replacement.first_seen = 1900000000;
        replacement.signin_cause = Some(SigninCause::Risk);
        record(&mut state, replacement);
        assert_eq!(state.offers[0].first_seen, 1700000000);
        assert_eq!(state.offers[0].signin_cause, Some(SigninCause::Risk));
    }
}
