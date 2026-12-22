//! Reverses only Steam actions observed changing from absent to present in the browser.
//! auto-task's UndoTask selects every saved `done` task, so its record does not prove origin.

use crate::{Asf, Offer, State, Status, TaskbotResult, groups, in_play};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

/// giveaway.su warns that removing a wishlist entry within 7 days can bar future giveaways.
const UNDO_DELAY_SECS: u64 = 7 * 24 * 60 * 60;
const MAX_AGE_SECS: u64 = 45 * 60;
const CURATOR_DIRECTORY: &str = "https://store.steampowered.com/curators";

#[derive(Deserialize, Serialize, Default)]
struct File {
    #[serde(default)]
    written_at: u64,
    #[serde(default)]
    complete: bool,
    #[serde(default)]
    autotask: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    autotask_curators: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    needs: BTreeMap<String, Vec<Need>>,
    #[serde(default)]
    actions: Vec<Action>,
    #[serde(default)]
    followed_curators: Vec<String>,
    #[serde(default)]
    curators_inventory_at: u64,
    #[serde(default)]
    account: Option<Account>,
    #[serde(default)]
    account_at: u64,
    #[serde(default)]
    account_curators_complete: bool,
    /// `kind\0target` the account lost between two reads, with the later read's time.
    #[serde(default)]
    account_removed: BTreeMap<String, u64>,
    #[serde(default)]
    steamgifts_inventory_at: u64,
    #[serde(default)]
    steamgifts: Vec<SteamGifts>,
}

/// The account's own Steam lists as the runner read them before a pass: AppIDs, curator ClanIDs
/// and `/gid/<SteamID64>` groups.
#[derive(Deserialize, Serialize, Default)]
struct Account {
    wishlist: Vec<String>,
    follow_game: Vec<String>,
    follow_curator: Vec<String>,
    join_group: Vec<String>,
}

impl Account {
    fn has(&self, kind: &str, target: &str) -> bool {
        let list = match kind {
            "wishlist" => &self.wishlist,
            "follow_game" => &self.follow_game,
            "follow_curator" => &self.follow_curator,
            "join_group" => &self.join_group,
            _ => return false,
        };
        list.iter().any(|t| t == target)
    }
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Action {
    giveaway: String,
    kind: String,
    target: String,
    before: bool,
    after: bool,
    observed_at: u64,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
struct Need {
    kind: String,
    target: String,
}

#[derive(Deserialize, Serialize)]
struct SteamGifts {
    ends_at: u64,
    #[serde(default)]
    groups: Vec<String>,
}

fn over(status: Status) -> bool {
    matches!(
        status,
        Status::Claimed
            | Status::Owned
            | Status::NotFree
            | Status::RegionLocked
            | Status::NotSteam
            | Status::Lost
    )
}

fn giveaway_url(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url
        .host_str()?
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    let path = url.path().trim_end_matches('/');
    if path.is_empty() {
        return None;
    }
    // GamesForFarm names its giveaway only in `/game?n=<id>`; gleam's slug after the code varies.
    if host.ends_with("gamesforfarm.com") {
        let n = url.query_pairs().find(|(k, _)| k == "n")?.1.into_owned();
        return Some(format!("https://give.gamesforfarm.com{path}?n={n}"));
    }
    if host == "prys.revadike.com" && path == "/giveaway" {
        let id = url.query_pairs().find(|(k, _)| k == "id")?.1.into_owned();
        return (!id.is_empty()).then(|| format!("https://prys.revadike.com/giveaway/?id={id}"));
    }
    if host == "gleam.io" {
        let code = path.trim_start_matches('/').split('/').next()?;
        return Some(format!("https://gleam.io/{code}"));
    }
    // The rest mirror taskbot's page_id, which names the giveaway of a job and its records.
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    match (host.as_str(), parts.as_slice()) {
        ("givee.club", [.., "event", n] | [.., "event", "enter", n]) => {
            Some(format!("https://givee.club/event/{n}"))
        }
        ("giveaway.su", ["giveaway", "receive", n]) => {
            Some(format!("https://giveaway.su/giveaway/view/{n}"))
        }
        ("sweepwidget.com", ["view" | "c", id]) => {
            Some(format!("https://sweepwidget.com/view/{id}"))
        }
        _ => Some(format!("https://{host}{path}")),
    }
}

/// The giveaway an auto-task record (`gasTasks-1504`) or a runner need key (the job's URL) names,
/// in the URL shapes pqpsteam's offers use.
fn giveaway_of_record(name: &str) -> Option<String> {
    let Some((prefix, id)) = name.split_once("Tasks-") else {
        return name.contains("://").then(|| giveaway_url(name)).flatten();
    };
    let url = match prefix {
        "gas" => format!("https://giveaway.su/giveaway/view/{id}"),
        "gc" => format!("https://givee.club/event/{id}"),
        "kh" => format!("https://key-hub.eu/giveaway/{id}"),
        "gleam" => format!("https://gleam.io/{}", id.trim_start_matches('/')),
        _ => return None,
    };
    giveaway_url(&url)
}

/// Sites whose giveaways the runner works and whose Steam tasks it records as needs; an open one
/// with no recorded needs may need any target.
const RUNNER_TASK_HOSTS: &[&str] = &[
    "giveaway.su",
    "givee.club",
    "key-hub.eu",
    "gleam.io",
    "indiedb.com",
    "opiumpulses.com",
    "opquests.com",
    "sweepwidget.com",
    "giveawayhopper.com",
    "gamesforfarm.com",
    "give.gamesforfarm.com",
    "grabfreegame.com",
    "bananatic.com",
    "keyjoker.com",
    "freeru.cc",
    "prys.revadike.com",
];

/// Whether the curator sweep may treat a giveaway as over for us.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    /// pqpsteam or the runner still comes back to it.
    Running,
    /// Open on its site's running list, with nothing coming back to it.
    Listed,
    Finished,
    Unknown,
}

fn ended(offer: &Offer, now: u64) -> bool {
    offer
        .ends
        .as_deref()
        .and_then(crate::sites::parse_iso_utc)
        .is_some_and(|at| at <= now)
}

/// The runner's latest visit to a giveaway.
fn last_visit(giveaway: &str, runner: &HashMap<String, TaskbotResult>) -> Option<u64> {
    runner
        .values()
        .filter(|row| giveaway_url(&row.url).as_deref() == Some(giveaway))
        .map(|row| row.at)
        .max()
}

/// Finished: the prize is ours or not free, the giveaway has ended, or pqpsteam gave it up with no
/// visit left; with neither an offer nor a revisit, the site's running list read after the last
/// visit decides.
fn lifecycle(
    giveaway: &str,
    state: &State,
    runner: &HashMap<String, TaskbotResult>,
    now: u64,
) -> Lifecycle {
    let ours = |url: &str| giveaway_url(url).as_deref() == Some(giveaway);
    let offers: Vec<_> = state
        .offers
        .iter()
        .filter(|offer| ours(&offer.url) || offer.claim_url.as_deref().is_some_and(ours))
        .collect();
    let rows: Vec<_> = runner.values().filter(|row| ours(&row.url)).collect();
    let visited = last_visit(giveaway, runner);
    if offers
        .iter()
        .any(|offer| over(offer.status) || ended(offer, now))
        || rows.iter().any(|row| over(row.status))
    {
        return Lifecycle::Finished;
    }
    // A revisit pqpsteam asked for waits until a newer row answers it.
    let asked = state
        .runner_retries
        .iter()
        .any(|(url, asked)| ours(url) && visited.is_none_or(|at| at <= *asked));
    if asked
        || rows.iter().any(|row| row.retry_at.is_some())
        || offers.iter().any(|offer| in_play(offer.status))
    {
        return Lifecycle::Running;
    }
    if !offers.is_empty() || rows.iter().any(|row| row.status == Status::Failed) {
        return Lifecycle::Finished;
    }
    let Some(list) =
        crate::giveaways::list_of_page(giveaway).and_then(|key| state.running_lists.get(key))
    else {
        return Lifecycle::Unknown;
    };
    if list.pages.iter().any(|page| ours(page)) {
        Lifecycle::Listed
    } else if visited.is_none_or(|at| at < list.read_at) {
        Lifecycle::Finished
    } else {
        Lifecycle::Unknown
    }
}

/// When a giveaway's proven actions became undoable: none while an offer is in play or the runner
/// has not settled it.
fn finished_at(
    giveaway: &str,
    offers: &[Offer],
    runner: &HashMap<String, TaskbotResult>,
) -> Option<u64> {
    let ours = |url: &str| giveaway_url(url).as_deref() == Some(giveaway);
    let offers: Vec<_> = offers
        .iter()
        .filter(|o| ours(&o.url) || o.claim_url.as_deref().is_some_and(ours))
        .collect();
    let rows: Vec<_> = runner.values().filter(|r| ours(&r.url)).collect();
    if offers.iter().any(|o| in_play(o.status))
        || rows.iter().any(|r| r.retry_at.is_some() || !over(r.status))
    {
        return None;
    }
    rows.iter()
        .filter(|r| over(r.status))
        .map(|r| r.at)
        .min()
        .filter(|at| *at > 0)
}

fn target_of_link(link: &str) -> Option<String> {
    let url = reqwest::Url::parse(link).ok()?;
    match url.host_str()?.trim_start_matches("www.") {
        "store.steampowered.com" => {
            let parts: Vec<_> = url.path().split('/').filter(|p| !p.is_empty()).collect();
            match parts.as_slice() {
                ["app", id] if id.bytes().all(|b| b.is_ascii_digit()) => Some(id.to_string()),
                ["curator", id] => {
                    let id = id.split('-').next()?;
                    id.bytes()
                        .all(|b| b.is_ascii_digit())
                        .then(|| id.to_string())
                }
                _ => None,
            }
        }
        "steamcommunity.com"
            if url.path().starts_with("/groups/") || url.path().starts_with("/gid/") =>
        {
            Some(url.path().trim_end_matches('/').to_string())
        }
        _ => None,
    }
}

#[derive(Default)]
struct Plan {
    leave: BTreeSet<(String, String)>,
    sweep_blocked: Option<&'static str>,
    unknown_running_records: BTreeSet<String>,
    /// Targets whose proofs the account lost after them, with the time of that removal: every
    /// proof up to it is spent.
    retire: BTreeMap<(String, String), u64>,
}

fn action_key(kind: &str, target: &str) -> Option<(String, String)> {
    let target = match kind {
        "wishlist" | "follow_game" | "follow_curator" => {
            if target.is_empty() || !target.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            target.to_string()
        }
        "join_group" => {
            let tail = target
                .strip_prefix("/groups/")
                .or_else(|| target.strip_prefix("/gid/"))?;
            if tail.is_empty() || tail.contains(['?', '#', '/']) {
                return None;
            }
            if target.starts_with("/gid/") && !tail.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            target.trim_end_matches('/').to_ascii_lowercase()
        }
        _ => return None,
    };
    Some((kind.to_string(), target))
}

fn recorded_needs(file: &File) -> BTreeMap<&str, Vec<Need>> {
    let mut records: BTreeMap<&str, Vec<Need>> = file
        .needs
        .iter()
        .map(|(name, needs)| (name.as_str(), needs.clone()))
        .collect();
    for (name, links) in file.autotask.iter().chain(file.autotask_curators.iter()) {
        let needs = records.entry(name).or_default();
        needs.extend(links.iter().map(|link| {
            // A link that names no target keeps its address, as the runner's own needs do.
            let Some(target) = target_of_link(link) else {
                return Need {
                    kind: "unknown".into(),
                    target: link.clone(),
                };
            };
            Need {
                kind: if link.contains("/curator/") {
                    "follow_curator"
                } else if link.contains("/app/") {
                    "wishlist"
                } else {
                    "join_group"
                }
                .into(),
                target,
            }
        }));
    }
    records
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CuratorDisposition {
    Unfollow,
    KeepActive,
    KeepUnknown,
    KeepUnnamed,
    KeepProven,
    KeepCleaned,
    KeepBlocked,
}

#[derive(Serialize, Debug, Default, PartialEq, Eq)]
pub(crate) struct CuratorClassification {
    pub(crate) curators: BTreeMap<String, CuratorDisposition>,
    pub(crate) unknown_running: BTreeSet<String>,
    pub(crate) sweep_blocked: Option<&'static str>,
    pub(crate) unknown_running_records: BTreeSet<String>,
    unfollow: BTreeSet<String>,
    keep_active: BTreeSet<String>,
    keep_unknown: BTreeSet<String>,
    keep_unnamed: BTreeSet<String>,
    keep_proven: BTreeSet<String>,
    keep_cleaned: BTreeSet<String>,
    keep_blocked: BTreeSet<String>,
}

impl CuratorClassification {
    pub(crate) fn counts(&self) -> serde_json::Value {
        serde_json::json!({
            "followed": self.curators.len(),
            "unfollow": self.unfollow.len(),
            "keep_active": self.keep_active.len(),
            "keep_unknown": self.keep_unknown.len(),
            "keep_unnamed": self.keep_unnamed.len(),
            "keep_proven": self.keep_proven.len(),
            "keep_cleaned": self.keep_cleaned.len(),
            "keep_blocked": self.keep_blocked.len(),
            "unknown_running_giveaways": self.unknown_running.len(),
            "sweep_block_reason": self.sweep_blocked,
        })
    }
}

fn curator_dispositions(
    file: &File,
    state: &State,
    runner: &HashMap<String, TaskbotResult>,
    now: u64,
) -> BTreeMap<String, CuratorDisposition> {
    let mut names: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (record, needs) in recorded_needs(file) {
        let Some(giveaway) = giveaway_of_record(record) else {
            continue;
        };
        for need in needs.iter().filter(|need| need.kind == "follow_curator") {
            if let Some((_, id)) = action_key(&need.kind, &need.target) {
                names.entry(id).or_default().push(giveaway.clone());
            }
        }
    }
    let proven: BTreeSet<String> = file
        .actions
        .iter()
        .filter(|action| action.kind == "follow_curator")
        .filter_map(|action| action_key(&action.kind, &action.target).map(|(_, id)| id))
        .collect();
    let mut result = BTreeMap::new();
    for id in &file.followed_curators {
        let disposition = if proven.contains(id) {
            CuratorDisposition::KeepProven
        } else if let Some(giveaways) = names.get(id) {
            let lifecycles: Vec<_> = giveaways
                .iter()
                .map(|giveaway| lifecycle(giveaway, state, runner, now))
                .collect();
            if lifecycles.contains(&Lifecycle::Running) || lifecycles.contains(&Lifecycle::Listed) {
                CuratorDisposition::KeepActive
            } else if lifecycles.contains(&Lifecycle::Unknown) {
                CuratorDisposition::KeepUnknown
            } else if state
                .steam_undos
                .get(&format!("follow_curator\0{id}"))
                .is_some_and(|undone| {
                    giveaways
                        .iter()
                        .all(|giveaway| last_visit(giveaway, runner).is_none_or(|at| at <= *undone))
                })
            {
                // Followed again after the undo with no runner visit since: the owner's follow.
                CuratorDisposition::KeepCleaned
            } else {
                CuratorDisposition::Unfollow
            }
        } else {
            CuratorDisposition::KeepUnnamed
        };
        result.insert(id.clone(), disposition);
    }
    result
}

fn running_without_needs(
    file: &File,
    state: &State,
    runner: &HashMap<String, TaskbotResult>,
    now: u64,
) -> BTreeSet<String> {
    let recorded: BTreeSet<_> = recorded_needs(file)
        .keys()
        .filter_map(|name| giveaway_of_record(name))
        .collect();
    state
        .offers
        .iter()
        .filter_map(|offer| {
            let giveaway = giveaway_url(offer.claim_url.as_deref().unwrap_or(&offer.url))?;
            if lifecycle(&giveaway, state, runner, now) != Lifecycle::Running
                || recorded.contains(&giveaway)
            {
                return None;
            }
            // A visit the complete file postdates exported its records: a page declares its Steam
            // needs before any task, and auto-task's saved tasks go out with the file. With none,
            // the visit followed nothing that the next visit would not follow again.
            if last_visit(&giveaway, runner).is_some_and(|at| at <= file.written_at) {
                return None;
            }
            let host = giveaway.trim_start_matches("https://").split('/').next()?;
            RUNNER_TASK_HOSTS.contains(&host).then_some(giveaway)
        })
        .collect()
}

fn classify_curators(
    file: &File,
    state: &State,
    runner: &HashMap<String, TaskbotResult>,
    now: u64,
) -> CuratorClassification {
    classify_curators_with_plan(file, state, runner, now, true, true, true)
}

fn classify_curators_with_plan(
    file: &File,
    state: &State,
    runner: &HashMap<String, TaskbotResult>,
    now: u64,
    proofs: bool,
    sweep: bool,
    inventory_fresh: bool,
) -> CuratorClassification {
    let plan = plan_with_options(file, state, runner, now, &BTreeMap::new(), proofs, sweep)
        .unwrap_or_default();
    let fallback = curator_dispositions(file, state, runner, now);
    let mut result = CuratorClassification {
        unknown_running: running_without_needs(file, state, runner, now),
        sweep_blocked: plan.sweep_blocked,
        unknown_running_records: plan.unknown_running_records,
        ..CuratorClassification::default()
    };
    for id in &file.followed_curators {
        let key = ("follow_curator".to_string(), id.clone());
        let fallback = fallback
            .get(id)
            .copied()
            .unwrap_or(CuratorDisposition::KeepUnnamed);
        let disposition = if !sweep || !inventory_fresh {
            CuratorDisposition::KeepBlocked
        } else if plan.leave.contains(&key) {
            CuratorDisposition::Unfollow
        } else if fallback == CuratorDisposition::Unfollow {
            CuratorDisposition::KeepBlocked
        } else {
            fallback
        };
        result.curators.insert(id.clone(), disposition);
        let set = match disposition {
            CuratorDisposition::Unfollow => &mut result.unfollow,
            CuratorDisposition::KeepActive => &mut result.keep_active,
            CuratorDisposition::KeepUnknown => &mut result.keep_unknown,
            CuratorDisposition::KeepUnnamed => &mut result.keep_unnamed,
            CuratorDisposition::KeepProven => &mut result.keep_proven,
            CuratorDisposition::KeepCleaned => &mut result.keep_cleaned,
            CuratorDisposition::KeepBlocked => &mut result.keep_blocked,
        };
        set.insert(id.clone());
    }
    result
}

pub(crate) fn classify_curator_file(
    path: &Path,
    results: &Path,
    state: &State,
    runner: &HashMap<String, TaskbotResult>,
    now: u64,
) -> Result<CuratorClassification> {
    let file = read_file(path)?.context("Steam task records are missing")?;
    let records_fresh = file.complete && now.saturating_sub(file.written_at) <= MAX_AGE_SECS;
    let account_fresh =
        file.account.is_some() && now.saturating_sub(file.account_at) <= MAX_AGE_SECS;
    let curators_fresh = now.saturating_sub(file.curators_inventory_at) <= MAX_AGE_SECS;
    let results_fresh = results_fresh(results, now);
    Ok(classify_curators_with_plan(
        &file,
        state,
        runner,
        now,
        records_fresh && account_fresh && state.paused_offers.is_empty(),
        records_fresh && results_fresh,
        curators_fresh,
    ))
}

fn plan(
    file: &File,
    state: &State,
    runner: &HashMap<String, TaskbotResult>,
    now: u64,
    ids: &BTreeMap<String, u64>,
) -> Result<Plan> {
    plan_with_options(file, state, runner, now, ids, true, true)
}

fn plan_with_options(
    file: &File,
    state: &State,
    runner: &HashMap<String, TaskbotResult>,
    now: u64,
    ids: &BTreeMap<String, u64>,
    proofs: bool,
    sweep: bool,
) -> Result<Plan> {
    let canonical = |kind: &str, target: &str| -> Result<String> {
        let (_, mut target) = action_key(kind, target).context("invalid action target")?;
        if kind == "join_group" {
            if let Some(id) = target
                .strip_prefix("/gid/")
                .and_then(|id| id.parse::<u64>().ok())
            {
                let id = if id < groups::GROUP_BASE {
                    id + groups::GROUP_BASE
                } else {
                    id
                };
                target = format!("/gid/{id}");
            } else {
                let key = format!("kind\0{}", target.to_ascii_lowercase());
                target = match ids.get(&key) {
                    Some(id) => format!("/gid/{id}"),
                    None => return Ok(target),
                };
            }
        }
        Ok(target)
    };
    let ready = |giveaway: &str| {
        finished_at(giveaway, &state.offers, runner)
            .is_some_and(|at| now.saturating_sub(at) >= UNDO_DELAY_SECS)
    };
    let mut leave = BTreeSet::new();
    let mut keep = BTreeSet::new();
    let mut retire = BTreeMap::new();
    let mut unknown_needs = false;
    let mut unknown_running_needs = false;
    let mut unknown_running_records = BTreeSet::new();
    let mut unresolved_group_needs = false;
    let records = recorded_needs(file);
    let names_curators: BTreeSet<String> = records
        .iter()
        .filter(|(_, needs)| needs.iter().any(|need| need.kind == "follow_curator"))
        .filter_map(|(name, _)| giveaway_of_record(name))
        .collect();
    // Each giveaway's own Steam tasks: an action is undone only for a target its giveaway named.
    let mut needs_of: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    let mut add_needs = |name: &str, needs: &[Need]| -> Result<()> {
        let Some(giveaway) = giveaway_of_record(name) else {
            unknown_needs = true;
            unknown_running_needs = true;
            unknown_running_records.insert(name.into());
            return Ok(());
        };
        let lifecycle = lifecycle(&giveaway, state, runner, now);
        let open = lifecycle != Lifecycle::Finished;
        let done = ready(&giveaway);
        let named = needs_of.entry(giveaway.clone()).or_default();
        for need in needs {
            // A vote holds no account slot and cleanup never takes one back (see the proofs below).
            if need.kind == "announcement_vote" {
                continue;
            }
            let target = (need.kind != "unknown")
                .then(|| canonical(&need.kind, &need.target).ok())
                .flatten();
            let Some(target) = target else {
                if !done {
                    unknown_needs = true;
                }
                // Only a giveaway something still works on can lose a curator its tasks followed;
                // one left open with no offer and no revisit is never finished by anyone.
                // A group is no curator, and Steam sends a deleted curator's page to the curator
                // directory, which adds nothing to the curators the giveaway's records name.
                let no_curator = need.target.starts_with("/groups/")
                    || need.target.starts_with("/gid/")
                    || (need.target.trim_end_matches('/') == CURATOR_DIRECTORY
                        && names_curators.contains(&giveaway));
                if lifecycle == Lifecycle::Running && !no_curator {
                    unknown_running_needs = true;
                    unknown_running_records.insert(giveaway.clone());
                }
                continue;
            };
            named.insert((need.kind.clone(), target.clone()));
            if need.kind == "follow_curator" {
                if open {
                    keep.insert((need.kind.clone(), target));
                }
            } else if !done {
                if need.kind == "join_group" && target.starts_with("/groups/") {
                    unresolved_group_needs = true;
                }
                keep.insert((need.kind.clone(), target));
            }
        }
        Ok(())
    };
    for (name, needs) in records {
        add_needs(name, &needs)?;
    }
    for entry in &file.steamgifts {
        if entry.ends_at > now {
            if entry.groups.is_empty() {
                unknown_needs = true;
            }
            for link in &entry.groups {
                match canonical("join_group", &target_of_link(link).unwrap_or_default()) {
                    Ok(target) => {
                        if target.starts_with("/groups/") {
                            unresolved_group_needs = true;
                        }
                        keep.insert(("join_group".to_string(), target));
                    }
                    Err(_) => unknown_needs = true,
                }
            }
        }
    }
    // An open runner giveaway with no recorded tasks yet may need any target.
    for offer in state.offers.iter().filter(|o| in_play(o.status)) {
        for url in std::iter::once(&offer.url).chain(offer.claim_url.as_ref()) {
            let Some(giveaway) = giveaway_url(url) else {
                continue;
            };
            let host = giveaway
                .trim_start_matches("https://")
                .split('/')
                .next()
                .unwrap_or_default();
            if RUNNER_TASK_HOSTS.contains(&host) && !needs_of.contains_key(&giveaway) {
                unknown_needs = true;
            }
        }
    }
    let running_without_needs = running_without_needs(file, state, runner, now);
    if !running_without_needs.is_empty() {
        unknown_running_needs = true;
        unknown_running_records.extend(running_without_needs);
    }
    if proofs {
        for action in &file.actions {
            // taskbot proves giveaway.su announcement votes, but no ASF command takes a vote back
            // and a vote holds no account slot, so its proof is never undone.
            if action.kind == "announcement_vote" {
                continue;
            }
            let key = action_key(&action.kind, &action.target).context("invalid action proof")?;
            let target = canonical(&action.kind, &action.target)?;
            let key = (key.0, target);
            if action.before || !action.after || action.observed_at == 0 {
                anyhow::bail!("invalid action transition");
            }
            let giveaway = giveaway_url(&action.giveaway).context("invalid action giveaway URL")?;
            let retired = state
                .steam_undos
                .get(&format!("{}\0{}", key.0, key.1))
                .copied()
                .unwrap_or(0);
            if action.observed_at <= retired {
                continue;
            }
            // A proof is saved with the account read that lists its target; without a read since,
            // nothing shows whether the target left and came back.
            if file.account_at < action.observed_at {
                continue;
            }
            // Gone from the account since the proof, by anyone's hand: a later add is the owner's.
            // Times are whole seconds, so a removal in the proof's own second counts.
            // Retirement dates from the removal seen, so a later proof of the same target stays valid.
            let curator_read_complete = key.0 != "follow_curator" || file.account_curators_complete;
            let removed_at = curator_read_complete
                .then(|| {
                    file.account_removed
                        .get(&format!("{}\0{}", key.0, key.1))
                        .copied()
                })
                .flatten()
                .filter(|at| *at >= action.observed_at);
            let absent_at = curator_read_complete
                .then(|| {
                    file.account
                        .as_ref()
                        .is_some_and(|account| !account.has(&key.0, &key.1))
                })
                .unwrap_or(false)
                .then_some(file.account_at);
            if let Some(at) = removed_at.or(absent_at) {
                let until = retire.entry(key).or_insert(at);
                *until = (*until).max(at);
                continue;
            }
            // The account gained it while this giveaway's tasks ran, but the giveaway never named it:
            // the owner may have added it meanwhile.
            if !needs_of
                .get(&giveaway)
                .is_some_and(|named| named.contains(&key))
            {
                continue;
            }
            if ready(&giveaway) {
                leave.insert(key.clone());
            } else {
                keep.insert(key);
            }
        }
    }
    if unknown_needs {
        leave.retain(|(kind, _)| kind == "follow_curator");
    }
    if !sweep || unknown_running_needs {
        leave.retain(|(kind, _)| kind != "follow_curator");
    } else {
        for (id, disposition) in curator_dispositions(file, state, runner, now) {
            if disposition == CuratorDisposition::Unfollow {
                leave.insert(("follow_curator".into(), id));
            }
        }
    }
    if unresolved_group_needs {
        leave.retain(|(kind, _)| kind != "join_group");
    }
    leave.retain(|key| !keep.contains(key));
    let sweep_blocked = if !sweep {
        Some("records_incomplete_or_stale")
    } else if unknown_running_needs {
        Some("unknown_running_needs")
    } else {
        None
    };
    Ok(Plan {
        leave,
        retire,
        sweep_blocked,
        unknown_running_records,
    })
}

fn results_fresh(path: &Path, now: u64) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|at| now.saturating_sub(at.as_secs()) <= MAX_AGE_SECS)
}

fn read_file(path: &Path) -> Result<Option<File>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| path.display().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| path.display().to_string()),
    }
}

fn app_check(answer: &str, ids: &BTreeSet<u64>) -> BTreeMap<u64, (bool, bool)> {
    let mut states = BTreeMap::new();
    for line in answer.lines() {
        let parts: Vec<_> = line.split('|').map(str::trim).collect();
        if parts.len() < 5 {
            continue;
        }
        let (Ok(id), owned, wishlist, follow) = (
            parts[0].parse::<u64>(),
            parts[parts.len() - 3],
            parts[parts.len() - 2],
            parts[parts.len() - 1],
        ) else {
            continue;
        };
        if [owned, wishlist, follow]
            .iter()
            .all(|v| matches!(*v, "√" | "×"))
            && ids.contains(&id)
        {
            states.insert(id, (wishlist == "√", follow == "√"));
        }
    }
    states
}

pub(crate) fn cleanup_finished(
    path: &Path,
    results: &Path,
    state_path: &Path,
    asf: &Asf,
    state: &mut State,
    runner: Option<&HashMap<String, TaskbotResult>>,
    now: u64,
    dry_run: bool,
) -> Result<()> {
    cleanup_finished_with_lookup(
        path,
        results,
        state_path,
        asf,
        state,
        runner,
        now,
        dry_run,
        &|name| groups::lookup_group(&asf.http, name),
    )
}

fn cleanup_finished_with_lookup(
    path: &Path,
    results: &Path,
    state_path: &Path,
    asf: &Asf,
    state: &mut State,
    runner: Option<&HashMap<String, TaskbotResult>>,
    now: u64,
    dry_run: bool,
    lookup: &dyn Fn(&str) -> Result<Option<u64>>,
) -> Result<()> {
    let Some(runner) = runner else {
        println!("Giveaway cleanup: none, the runner has written no results");
        return Ok(());
    };
    let Some(file) = read_file(path)? else {
        return Ok(());
    };
    let records_fresh = file.complete && now.saturating_sub(file.written_at) <= MAX_AGE_SECS;
    let account_fresh =
        file.account.is_some() && now.saturating_sub(file.account_at) <= MAX_AGE_SECS;
    if !records_fresh {
        println!(
            "Giveaway cleanup: action proofs disabled, runner records are incomplete or stale"
        );
    } else if !account_fresh {
        println!("Giveaway cleanup: action proofs disabled, the account's Steam lists are stale");
    } else if !state.paused_offers.is_empty() {
        println!(
            "Giveaway cleanup: action proofs disabled, a switched-off site still holds offers"
        );
    }
    if !results_fresh(results, now) {
        anyhow::bail!("runner results are missing or stale");
    }
    let curators: BTreeSet<u64> = file
        .followed_curators
        .iter()
        .map(|id| id.parse())
        .collect::<std::result::Result<_, _>>()
        .context("invalid curator ClanID")?;
    let fresh_curators = now.saturating_sub(file.curators_inventory_at) <= MAX_AGE_SECS;
    let fresh_steamgifts = now.saturating_sub(file.steamgifts_inventory_at) <= MAX_AGE_SECS;
    let mut ids = BTreeMap::new();
    let mut links: Vec<(String, String)> = recorded_needs(&file)
        .into_values()
        .flatten()
        .map(|need| (need.kind, need.target))
        .collect();
    for action in &file.actions {
        links.push((action.kind.clone(), action.target.clone()));
    }
    for entry in &file.steamgifts {
        links.extend(
            entry
                .groups
                .iter()
                .map(|link| ("join_group".into(), link.clone())),
        );
    }
    for (kind, target) in links {
        // auto-task and SteamGifts give full links, the bridge gives paths.
        let target = if target.contains("://") {
            target_of_link(&target).unwrap_or(target)
        } else {
            target
        };
        if kind != "join_group" || target.starts_with("/gid/") || !target.starts_with("/groups/") {
            continue;
        }
        let link = format!("https://steamcommunity.com{target}");
        let Some(id) = groups::group_id(&link, &mut state.group_ids, lookup)? else {
            continue;
        };
        ids.insert(format!("kind\0{}", target.to_ascii_lowercase()), id);
    }
    let plan = plan_with_options(
        &file,
        state,
        runner,
        now,
        &ids,
        records_fresh && account_fresh && state.paused_offers.is_empty(),
        records_fresh,
    )?;
    if !plan.retire.is_empty() {
        for (kind, target) in plan.retire.keys() {
            println!("Giveaway cleanup: {kind} {target} left the account after its proof; retired");
        }
        if !dry_run {
            for ((kind, target), at) in &plan.retire {
                let until = state
                    .steam_undos
                    .entry(format!("{kind}\0{target}"))
                    .or_insert(*at);
                *until = (*until).max(*at);
            }
            crate::save_state(state_path, state)?;
        }
    }
    if plan.leave.is_empty() {
        return Ok(());
    }
    if plan.leave.iter().any(|(kind, _)| kind == "join_group") && !fresh_steamgifts {
        println!("Giveaway cleanup: none, SteamGifts inventory is stale");
        return Ok(());
    }
    if plan.leave.iter().any(|(kind, _)| kind == "follow_curator") && !fresh_curators {
        println!("Giveaway cleanup: none, curator inventory is stale");
        return Ok(());
    }
    let apps: BTreeSet<u64> = plan
        .leave
        .iter()
        .filter(|(kind, _)| matches!(kind.as_str(), "wishlist" | "follow_game"))
        .map(|(_, id)| id.parse().context("invalid AppID"))
        .collect::<Result<_>>()?;
    let checks = if apps.is_empty() {
        BTreeMap::new()
    } else {
        app_check(
            &asf.command(&format!(
                "CHECK {} {}",
                asf.bot,
                apps.iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(".")
            ))?,
            &apps,
        )
    };
    let members = if plan.leave.iter().any(|(kind, _)| kind == "join_group") {
        asf.groups()?
    } else {
        BTreeSet::new()
    };
    for (kind, target) in plan.leave {
        let command = match kind.as_str() {
            "join_group" => {
                let link = format!("https://steamcommunity.com{target}");
                let Some(id) = groups::group_id(&link, &mut state.group_ids, lookup)? else {
                    continue;
                };
                members
                    .contains(&id)
                    .then(|| format!("LEAVEGROUP {} {id}", asf.bot))
            }
            "follow_curator" => {
                let id = target.parse::<u64>().context("invalid curator target")?;
                curators
                    .contains(&id)
                    .then(|| format!("UNFOLLOWCURATOR {} {id}", asf.bot))
            }
            "wishlist" | "follow_game" => {
                let id = target.parse::<u64>().context("invalid AppID")?;
                let (wishlist, follow) = checks.get(&id).context("AppID state is unknown")?;
                if kind == "wishlist" && *wishlist {
                    Some(format!("REMOVEWISHLIST {} {id}", asf.bot))
                } else if kind == "follow_game" && *follow {
                    Some(format!("UNFOLLOWGAME {} {id}", asf.bot))
                } else {
                    None
                }
            }
            _ => anyhow::bail!("unknown action kind"),
        };
        if dry_run {
            match &command {
                Some(command) => println!("dry run: would send {command}"),
                None => {
                    println!("dry run: {kind} {target} is already gone; its proof would retire")
                }
            }
            continue;
        }
        // A proof is spent once its target is gone, by this undo or by anyone else: a later add is
        // the owner's. It is spent before the command, so an undo that may have gone through is
        // never sent again; only ASF's own refusal gives the proof back for the next run.
        let key = format!("{kind}\0{target}");
        let previous = state.steam_undos.insert(key.clone(), now);
        crate::save_state(state_path, state)?;
        if let Some(command) = command {
            if let Err(e) = asf.command(&command) {
                if e.downcast_ref::<crate::AsfRefused>().is_some() {
                    match previous {
                        Some(at) => state.steam_undos.insert(key, at),
                        None => state.steam_undos.remove(&key),
                    };
                    crate::save_state(state_path, state)?;
                }
                return Err(e);
            }
            println!("giveaway cleanup sent {command}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_http;

    fn offer(url: &str, status: Status) -> Offer {
        Offer::new(
            url.into(),
            "test",
            url.into(),
            url.into(),
            status,
            String::new(),
        )
    }
    fn row(url: &str, status: Status, at: u64) -> TaskbotResult {
        TaskbotResult {
            url: url.into(),
            status,
            key: None,
            detail: String::new(),
            retry_at: None,
            signin: None,
            at,
        }
    }
    fn action(giveaway: &str, kind: &str, target: &str, before: bool, after: bool) -> Action {
        Action {
            giveaway: giveaway.into(),
            kind: kind.into(),
            target: target.into(),
            before,
            after,
            observed_at: 1,
        }
    }
    /// A runner file as a Steam task page leaves it: each action also stands as its giveaway's need.
    fn file(actions: Vec<Action>) -> File {
        let mut needs: BTreeMap<String, Vec<Need>> = BTreeMap::new();
        for a in &actions {
            needs.entry(a.giveaway.clone()).or_default().push(Need {
                kind: a.kind.clone(),
                target: a.target.clone(),
            });
        }
        // A fresh read of the account that still has every proven target; the groups the tests
        // name by alias resolve to this SteamID64.
        let mut account = Account::default();
        for a in &actions {
            match a.kind.as_str() {
                "wishlist" => account.wishlist.push(a.target.clone()),
                "follow_game" => account.follow_game.push(a.target.clone()),
                "follow_curator" => account.follow_curator.push(a.target.clone()),
                _ => account
                    .join_group
                    .extend([a.target.clone(), "/gid/103582791469879661".into()]),
            }
        }
        File {
            needs,
            account: Some(account),
            account_at: 604800,
            account_curators_complete: true,
            written_at: 604800,
            complete: true,
            steamgifts_inventory_at: 604800,
            actions,
            curators_inventory_at: 604800,
            followed_curators: vec!["111".into()],
            ..File::default()
        }
    }
    fn url() -> &'static str {
        "https://www.grabfreegame.com/giveaway/free-game-1/"
    }
    #[test]
    fn an_announcement_vote_proof_is_kept_and_never_blocks_other_cleanup() {
        // taskbot's /steam-action record for a giveaway.su vote: kind and `<appid>/<gid>` target.
        let mut f = file(vec![action(url(), "wishlist", "22", false, true)]);
        f.actions.push(action(
            url(),
            "announcement_vote",
            "1637740/4823907994305675133",
            false,
            true,
        ));
        let leave = plan(&f, &state(), &runner(), 604811, &BTreeMap::new())
            .unwrap()
            .leave;
        assert_eq!(
            leave.into_iter().collect::<Vec<_>>(),
            [("wishlist".to_string(), "22".to_string())]
        );
    }
    fn state() -> State {
        State {
            offers: vec![offer(url(), Status::Claimed)],
            ..State::default()
        }
    }
    fn runner() -> HashMap<String, TaskbotResult> {
        HashMap::from([(url().into(), row(url(), Status::Claimed, 10))])
    }
    fn scratch(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pqpsteam-cleanup-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }
    fn results(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("results.json");
        std::fs::write(&path, b"[]").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(604800),
            )
            .unwrap();
        path
    }
    fn asf(base: String) -> Asf {
        Asf {
            http: reqwest::blocking::Client::new(),
            base,
            password: "p".into(),
            bot: "main".into(),
        }
    }

    #[test]
    fn finished_only_curators_are_swept_without_action_proofs() {
        let f: File =
            serde_json::from_str(include_str!("../testdata/steam-groups-curators.json")).unwrap();
        let mut st = State {
            offers: vec![
                offer("https://giveaway.su/giveaway/view/1504", Status::Claimed),
                offer("https://givee.club/en/event/941", Status::Tracking),
                offer("https://giveaway.su/giveaway/view/2075", Status::Claimed),
            ],
            ..State::default()
        };
        let mut rows = HashMap::new();
        rows.insert(
            "https://www.keyjoker.com/giveaway/77".into(),
            row("https://www.keyjoker.com/giveaway/77", Status::Claimed, 20),
        );
        let classification = classify_curators(&f, &st, &rows, 604810);
        assert_eq!(
            classification.unfollow,
            BTreeSet::from(["333".into(), "444".into(), "666".into()])
        );
        assert_eq!(
            classification.keep_active,
            BTreeSet::from(["111".into(), "222".into()])
        );
        assert_eq!(classification.keep_unnamed, BTreeSet::from(["555".into()]));
        let planned = plan(&f, &st, &rows, 604810, &BTreeMap::new()).unwrap();
        assert_eq!(
            planned.leave,
            classification
                .unfollow
                .into_iter()
                .map(|id| ("follow_curator".into(), id))
                .collect()
        );
        st.offers[1].status = Status::Claimed;
        assert!(
            classify_curators(&f, &st, &rows, 604810)
                .unfollow
                .contains("111")
        );
        assert!(
            classify_curators(&f, &st, &rows, 604810)
                .unfollow
                .contains("222")
        );
        st.steam_undos.insert("follow_curator\0333".into(), 20);
        assert!(
            classify_curators(&f, &st, &rows, 604810)
                .keep_cleaned
                .contains("333")
        );
        rows.insert(
            "https://www.keyjoker.com/giveaway/77".into(),
            row("https://www.keyjoker.com/giveaway/77", Status::Claimed, 40),
        );
        assert!(
            classify_curators(&f, &st, &rows, 604810)
                .unfollow
                .contains("333")
        );
        st.offers[1].status = Status::Tracking;
        rows.insert(
            "https://givee.club/en/event/941".into(),
            TaskbotResult {
                retry_at: Some(604900),
                ..row("https://givee.club/en/event/941", Status::Failed, 604800)
            },
        );
        let running = classify_curators(&f, &st, &rows, 604810);
        assert!(running.keep_active.contains("111"));
        assert!(running.keep_active.contains("222"));
    }

    #[test]
    fn named_curator_links_keep_their_numeric_id() {
        assert_eq!(
            target_of_link("https://store.steampowered.com/curator/45451249-GamersPulse/"),
            Some("45451249".into())
        );
        assert_eq!(
            target_of_link("https://store.steampowered.com/curator/name/"),
            None
        );
    }

    fn offers(offers: Vec<Offer>) -> State {
        State {
            offers,
            ..State::default()
        }
    }

    #[test]
    fn lifecycle_uses_end_and_giveup_instead_of_first_seen() {
        let page = "https://givee.club/event/941";
        let mut expired = offer(page, Status::Tracking);
        expired.ends = Some("1970-01-01T00:10:00.000Z".into());
        assert_eq!(
            lifecycle(page, &offers(vec![expired]), &HashMap::new(), 604810),
            Lifecycle::Finished
        );
        let rows = HashMap::from([(page.into(), row(page, Status::Failed, 700))]);
        let failed = offers(vec![offer(page, Status::Failed)]);
        assert_eq!(lifecycle(page, &failed, &rows, 604810), Lifecycle::Finished);
        let retrying = HashMap::from([(
            page.into(),
            TaskbotResult {
                retry_at: Some(604900),
                ..row(page, Status::Failed, 700)
            },
        )]);
        assert_eq!(
            lifecycle(page, &failed, &retrying, 604810),
            Lifecycle::Running
        );
        assert_eq!(
            lifecycle(
                page,
                &offers(vec![offer(page, Status::Claimed)]),
                &retrying,
                604810
            ),
            Lifecycle::Finished
        );
        let waiting = HashMap::from([(page.into(), row(page, Status::NeedsYou, 800))]);
        assert_eq!(
            lifecycle(page, &State::default(), &waiting, 604810),
            Lifecycle::Unknown
        );
    }

    #[test]
    fn a_failed_offer_reopened_for_a_revisit_is_running_until_a_newer_row() {
        // retry_failed_runner_offers: the offer goes back to Tracking and the list page gets a
        // retry, while the runner's last row is still the failure without its own retry.
        let page = "https://key-hub.eu/giveaway/5";
        let mut st = offers(vec![offer(page, Status::Tracking)]);
        st.runner_retries.insert(page.into(), 5_000);
        let mut rows = HashMap::from([(page.into(), row(page, Status::Failed, 4_000))]);
        assert_eq!(lifecycle(page, &st, &rows, 604810), Lifecycle::Running);
        // The revisit failed again and pqpsteam closed the offer.
        st.offers[0].status = Status::Failed;
        rows.insert(page.into(), row(page, Status::Failed, 6_000));
        assert_eq!(lifecycle(page, &st, &rows, 604810), Lifecycle::Finished);
    }

    #[test]
    fn a_giveaway_left_waiting_is_settled_by_its_sites_running_list() {
        // An owner wait the runner will not revisit, whose offer pqpsteam no longer keeps.
        let page = "https://givee.club/event/1510";
        let rows = HashMap::from([(page.into(), row(page, Status::NeedsYou, 800))]);
        let mut st = State::default();
        let list = |read_at: u64, pages: &[&str]| crate::RunningList {
            read_at,
            pages: pages.iter().map(|p| p.to_string()).collect(),
        };
        st.running_lists.insert(
            "givee".into(),
            list(900, &["https://givee.club/en/event/1525"]),
        );
        assert_eq!(lifecycle(page, &st, &rows, 604810), Lifecycle::Finished);
        st.running_lists.insert(
            "givee".into(),
            list(900, &["https://givee.club/en/event/1510"]),
        );
        assert_eq!(lifecycle(page, &st, &rows, 604810), Lifecycle::Listed);
        // A list read before the last visit says nothing about it.
        st.running_lists.insert("givee".into(), list(700, &[]));
        assert_eq!(lifecycle(page, &st, &rows, 604810), Lifecycle::Unknown);
        // A record with neither an offer nor a visit.
        assert_eq!(
            lifecycle(page, &st, &HashMap::new(), 604810),
            Lifecycle::Finished
        );
    }

    #[test]
    fn an_announcement_vote_need_never_blocks_the_sweep_of_a_worked_giveaway() {
        let mut f: File =
            serde_json::from_str(include_str!("../testdata/steam-groups-curators.json")).unwrap();
        let page = "https://giveaway.su/giveaway/view/2104";
        // taskbot's /steam-needs keys a giveaway's needs by its URL; steam_need maps a vote row
        // to kind announcement_vote, target `<appid>/<gid>`.
        f.needs.insert(
            page.into(),
            vec![Need {
                kind: "announcement_vote".into(),
                target: "1637740/4823907994305675133".into(),
            }],
        );
        let mut st = offers(vec![]);
        st.running_lists.insert(
            "giveawaysu".into(),
            crate::RunningList {
                read_at: 604805,
                pages: BTreeSet::from([page.to_string()]),
            },
        );
        let rows = HashMap::from([(
            page.into(),
            TaskbotResult {
                retry_at: Some(604900),
                ..row(page, Status::Failed, 604800)
            },
        )]);
        assert_eq!(lifecycle(page, &st, &rows, 604810), Lifecycle::Running);
        assert_eq!(
            classify_curators(&f, &st, &rows, 604810).sweep_blocked,
            None
        );
    }

    #[test]
    fn unknown_targets_block_the_sweep_only_while_the_giveaway_is_worked() {
        let mut f: File =
            serde_json::from_str(include_str!("../testdata/steam-groups-curators.json")).unwrap();
        // The shape taskbot records for gasTasks-2104 when auto-task names the curator directory.
        f.needs.insert(
            "gasTasks-2104".into(),
            vec![Need {
                kind: "unknown".into(),
                target: "https://store.steampowered.com/curators/".into(),
            }],
        );
        f.needs.insert(
            "gasTasks-2096".into(),
            vec![Need {
                kind: "follow_curator".into(),
                target: "333".into(),
            }],
        );
        let page = "https://giveaway.su/giveaway/view/2104";
        let mut st = offers(vec![
            offer("https://giveaway.su/giveaway/view/1504", Status::Claimed),
            offer("https://giveaway.su/giveaway/view/2075", Status::Claimed),
        ]);
        st.running_lists.insert(
            "giveawaysu".into(),
            crate::RunningList {
                read_at: 604805,
                pages: BTreeSet::from([
                    page.to_string(),
                    "https://giveaway.su/giveaway/view/2096".to_string(),
                ]),
            },
        );
        // Open on the list, but left waiting with no offer and no revisit: nobody finishes it.
        let mut rows = HashMap::from([(page.into(), row(page, Status::NeedsYou, 604800))]);
        let classification = classify_curators(&f, &st, &rows, 604810);
        assert_eq!(classification.sweep_blocked, None);
        assert!(classification.unfollow.contains("444"));
        assert_eq!(
            classification.curators["333"],
            CuratorDisposition::KeepActive
        );
        // The runner will come back to it: any followed curator may be the one it needs.
        rows.insert(
            page.into(),
            TaskbotResult {
                retry_at: Some(604900),
                ..row(page, Status::Failed, 604800)
            },
        );
        let classification = classify_curators(&f, &st, &rows, 604810);
        assert_eq!(classification.sweep_blocked, Some("unknown_running_needs"));
        assert!(classification.unfollow.is_empty());
        assert!(
            plan(&f, &st, &rows, 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
    }

    // On 2026-12-22 two unread KeyJoker groups and 2104's curator directory link stopped every
    // sweep while the account sat at Steam's 100 curators.
    #[test]
    fn a_worked_giveaway_s_unread_group_or_deleted_curator_does_not_block_the_sweep() {
        let keyjoker = "https://keyjoker.com/giveaways/baston-3862070";
        let page = "https://giveaway.su/giveaway/view/2104";
        let need = |kind: &str, target: &str| Need {
            kind: kind.into(),
            target: target.into(),
        };
        let mut f: File =
            serde_json::from_str(include_str!("../testdata/steam-groups-curators.json")).unwrap();
        f.needs.insert(
            "https://www.keyjoker.com/giveaways/baston-3862070".into(),
            vec![
                need("unknown", "/groups/CritBerry"),
                need("wishlist", "4815320"),
            ],
        );
        f.needs.insert(
            "gasTasks-2104".into(),
            vec![need("unknown", "https://store.steampowered.com/curators/")],
        );
        // auto-task's list holds the same link as the need made from it.
        f.autotask_curators.insert(
            "gasTasks-2104".into(),
            vec!["https://store.steampowered.com/curators/".into()],
        );
        f.needs
            .insert(page.into(), vec![need("follow_curator", "333")]);
        let st = offers(vec![
            offer("https://giveaway.su/giveaway/view/1504", Status::Claimed),
            offer("https://giveaway.su/giveaway/view/2075", Status::Claimed),
            offer(keyjoker, Status::Tracking),
            offer(page, Status::Tracking),
        ]);
        let rows = HashMap::new();
        let swept = classify_curators(&f, &st, &rows, 604810);
        assert_eq!(swept.sweep_blocked, None);
        assert!(swept.unfollow.contains("444"));
        assert_eq!(swept.curators["333"], CuratorDisposition::KeepActive);

        // An unread store page may be a curator's.
        f.needs
            .get_mut("https://www.keyjoker.com/giveaways/baston-3862070")
            .unwrap()
            .push(need("unknown", "555"));
        let blocked = classify_curators(&f, &st, &rows, 604810);
        assert_eq!(blocked.sweep_blocked, Some("unknown_running_needs"));
    }

    #[test]
    fn a_giveaway_given_up_without_a_retry_keeps_its_wishlist_proof() {
        let f = file(vec![action(url(), "wishlist", "22", false, true)]);
        let st = offers(vec![offer(url(), Status::Failed)]);
        let rows = HashMap::from([(url().into(), row(url(), Status::Failed, 10))]);
        assert!(
            plan(&f, &st, &rows, 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
    }

    #[test]
    fn a_paused_site_stops_proven_removals_but_not_the_curator_sweep() {
        let dir = scratch("paused-proofs");
        let path = dir.join("steam-groups.json");
        let results = results(&dir);
        let state_path = dir.join("state.json");
        let mut f = file(vec![action(url(), "wishlist", "22", false, true)]);
        f.needs.insert(
            "gasTasks-1504".into(),
            vec![Need {
                kind: "follow_curator".into(),
                target: "111".into(),
            }],
        );
        std::fs::write(&path, serde_json::to_vec(&f).unwrap()).unwrap();
        let (base, log) = fake_http::serve(|_, _, _| {
            (
                200,
                "{\"Success\":true,\"Message\":\"\",\"Result\":\"<main> OK\"}".into(),
            )
        });
        let mut st = state();
        st.offers.push(offer(
            "https://giveaway.su/giveaway/view/1504",
            Status::Claimed,
        ));
        st.paused_offers.insert(
            "elsewhere".into(),
            crate::PausedOffer {
                status: Status::Tracking,
                signin_site: None,
                runner_at: None,
            },
        );
        cleanup_finished(
            &path,
            &results,
            &state_path,
            &asf(base),
            &mut st,
            Some(&runner()),
            604810,
            false,
        )
        .unwrap();
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].contains("UNFOLLOWCURATOR main 111"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_curator_followed_again_by_a_later_visit_is_swept_again() {
        let mut f = file(Vec::new());
        f.needs.insert(
            "gasTasks-1504".into(),
            vec![Need {
                kind: "follow_curator".into(),
                target: "111".into(),
            }],
        );
        f.needs.insert(
            "gcTasks-1510".into(),
            vec![Need {
                kind: "follow_curator".into(),
                target: "111".into(),
            }],
        );
        let mut st = offers(vec![offer(
            "https://giveaway.su/giveaway/view/1504",
            Status::Claimed,
        )]);
        st.running_lists
            .insert("givee".into(), crate::RunningList::default());
        st.steam_undos.insert("follow_curator\0111".into(), 20);
        let mut rows = HashMap::from([(
            "https://giveaway.su/giveaway/view/1504".into(),
            row(
                "https://giveaway.su/giveaway/view/1504",
                Status::Claimed,
                10,
            ),
        )]);
        // 1510 has no visit and no end time; the undo came after every visit.
        assert_eq!(
            classify_curators(&f, &st, &rows, 604810).curators["111"],
            CuratorDisposition::KeepCleaned
        );
        let page = "https://givee.club/en/event/1510";
        rows.insert(page.into(), row(page, Status::Claimed, 30));
        assert_eq!(
            classify_curators(&f, &st, &rows, 604810).curators["111"],
            CuratorDisposition::Unfollow
        );
    }

    #[test]
    fn an_unrevisited_owner_wait_is_unknown_not_running() {
        let mut f = file(Vec::new());
        f.needs.insert(
            url().into(),
            vec![Need {
                kind: "follow_curator".into(),
                target: "111".into(),
            }],
        );
        let rows = HashMap::from([(url().into(), row(url(), Status::NeedsYou, 604800))]);
        let classification = classify_curators(&f, &State::default(), &rows, 604810);
        assert_eq!(
            classification.curators["111"],
            CuratorDisposition::KeepUnknown
        );
    }

    #[test]
    fn unknown_running_needs_expire_when_the_complete_file_catches_up() {
        let mut f: File =
            serde_json::from_str(include_str!("../testdata/steam-groups-curators.json")).unwrap();
        let page = "https://give.gamesforfarm.com/game?n=200";
        let st = State {
            offers: vec![offer(page, Status::Tracking)],
            ..State::default()
        };
        let rows = HashMap::from([(
            page.into(),
            TaskbotResult {
                retry_at: Some(604900),
                ..row(page, Status::Failed, 604810)
            },
        )]);
        assert!(running_without_needs(&f, &st, &rows, 604810).contains(page));
        f.written_at = 604810;
        assert!(running_without_needs(&f, &st, &rows, 604810).is_empty());
    }

    #[test]
    fn classification_matches_cleanup_when_a_proof_is_retired() {
        let mut f = file(vec![action(url(), "follow_curator", "111", false, true)]);
        f.account.as_mut().unwrap().follow_curator.clear();
        f.account_removed.insert("follow_curator\0111".into(), 100);
        let planned = plan(&f, &state(), &runner(), 604810, &BTreeMap::new()).unwrap();
        assert!(
            planned
                .retire
                .contains_key(&("follow_curator".into(), "111".into()))
        );
        assert!(
            !planned
                .leave
                .contains(&("follow_curator".into(), "111".into()))
        );
        let classification = classify_curators(&f, &state(), &runner(), 604810);
        assert_eq!(
            classification.curators["111"],
            CuratorDisposition::KeepProven
        );
        let blocked =
            classify_curators_with_plan(&f, &state(), &runner(), 604810, true, false, true);
        assert_eq!(blocked.curators["111"], CuratorDisposition::KeepBlocked);
    }

    #[test]
    fn a_partial_curator_account_read_never_retires_proofs() {
        let mut f = file(vec![action(url(), "follow_curator", "111", false, true)]);
        f.account.as_mut().unwrap().follow_curator.clear();
        f.account_removed
            .insert("follow_curator\0111".into(), 604800);
        f.account_curators_complete = false;
        let plan = plan(&f, &state(), &runner(), 604810, &BTreeMap::new()).unwrap();
        assert!(plan.retire.is_empty());
        assert!(
            plan.leave
                .contains(&("follow_curator".into(), "111".into()))
        );
    }

    #[test]
    fn an_unresolved_group_alias_cannot_bypass_an_active_group_need() {
        let mut f = file(vec![action(
            url(),
            "join_group",
            "/groups/alias",
            false,
            true,
        )]);
        let active = "https://giveaway.su/giveaway/view/2049";
        f.needs.insert(
            active.into(),
            vec![
                Need {
                    kind: "join_group".into(),
                    target: "/groups/alias".into(),
                },
                Need {
                    kind: "join_group".into(),
                    target: "/gid/103582791469879661".into(),
                },
            ],
        );
        let mut st = state();
        st.offers.push(offer(active, Status::Tracking));
        let mut rows = runner();
        rows.insert(
            active.into(),
            TaskbotResult {
                retry_at: Some(604900),
                ..row(active, Status::Failed, 604800)
            },
        );
        let plan = plan(&f, &st, &rows, 604810, &BTreeMap::new()).unwrap();
        assert!(!plan.leave.iter().any(|(kind, _)| kind == "join_group"));
    }

    #[test]
    fn an_unresolved_group_of_an_active_steamgifts_giveaway_keeps_every_group() {
        let mut f = file(vec![action(
            url(),
            "join_group",
            "/gid/103582791469879661",
            false,
            true,
        )]);
        f.steamgifts.push(SteamGifts {
            ends_at: 604900,
            groups: vec!["https://steamcommunity.com/groups/alias".into()],
        });
        let plan = plan(&f, &state(), &runner(), 604810, &BTreeMap::new()).unwrap();
        assert!(!plan.leave.iter().any(|(kind, _)| kind == "join_group"));
    }

    #[test]
    fn a_deleted_group_does_not_block_curator_cleanup() {
        let dir = scratch("deleted-group");
        let path = dir.join("steam-groups.json");
        let results = results(&dir);
        let state_path = dir.join("state.json");
        let actions = vec![
            action(
                "https://www.grabfreegame.com/giveaway/free-game-1/",
                "follow_curator",
                "111",
                false,
                true,
            ),
            action(
                "https://www.grabfreegame.com/giveaway/free-game-1/",
                "join_group",
                "/groups/deleted",
                false,
                true,
            ),
        ];
        std::fs::write(&path, serde_json::to_vec(&file(actions)).unwrap()).unwrap();
        let (base, log) = fake_http::serve(|_, _, _| {
            (
                200,
                "{\"Success\":true,\"Message\":\"\",\"Result\":\"<main> OK\"}".into(),
            )
        });
        let asf = asf(base);
        let mut st = state();
        cleanup_finished_with_lookup(
            &path,
            &results,
            &state_path,
            &asf,
            &mut st,
            Some(&runner()),
            604810,
            false,
            &|_| Ok(None),
        )
        .unwrap();
        let log = log.lock().unwrap();
        assert!(
            log.iter()
                .any(|line| line.contains("UNFOLLOWCURATOR main 111"))
        );
        assert!(!log.iter().any(|line| line.contains("LEAVEGROUP")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_observed_absent_to_present_actions_are_eligible() {
        let f = file(vec![action(
            "https://www.grabfreegame.com/giveaway/free-game-1/",
            "wishlist",
            "22",
            false,
            true,
        )]);
        assert_eq!(
            plan(&f, &state(), &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave,
            BTreeSet::from([("wishlist".into(), "22".into())])
        );
    }

    #[test]
    fn wishlist_waits_seven_days_and_open_needs_win() {
        let f = file(vec![action(
            "https://www.grabfreegame.com/giveaway/free-game-1/",
            "wishlist",
            "22",
            false,
            true,
        )]);
        let mut st = state();
        let mut rows = runner();
        assert!(
            plan(&f, &st, &rows, 604809, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
        assert_eq!(
            plan(&f, &st, &rows, 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .len(),
            1
        );
        rows.insert(url().into(), row(url(), Status::Tracking, 11));
        assert!(
            plan(&f, &st, &rows, 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
        rows.insert(url().into(), row(url(), Status::Claimed, 11));
        st.offers.push(offer(
            "https://www.grabfreegame.com/giveaway/2/",
            Status::Tracking,
        ));
        let mut f = f;
        f.autotask.insert(
            "gasTasks-2".into(),
            vec!["https://store.steampowered.com/app/22/".into()],
        );
        assert!(
            plan(&f, &st, &rows, 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
    }

    #[test]
    fn unknown_open_steam_needs_block_every_removal() {
        let mut f = file(vec![action(
            "https://www.grabfreegame.com/giveaway/free-game-1/",
            "wishlist",
            "22",
            false,
            true,
        )]);
        f.autotask.insert(
            "gasTasks-2".into(),
            vec!["https://store.steampowered.com/curator/name/".into()],
        );
        assert!(
            plan(&f, &state(), &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
    }

    #[test]
    fn finished_curator_sweep_skips_incomplete_stale_and_unknown_running_records() {
        let dir = scratch("cleanup-curator-sweep");
        let path = dir.join("steam-groups.json");
        let results = results(&dir);
        let state_path = dir.join("state.json");
        let mut f: File =
            serde_json::from_str(include_str!("../testdata/steam-groups-curators.json")).unwrap();
        let rows = HashMap::from([(
            "https://www.keyjoker.com/giveaway/77".into(),
            row("https://www.keyjoker.com/giveaway/77", Status::Claimed, 20),
        )]);
        for case in ["fresh", "paused", "incomplete", "stale", "unknown"] {
            f.complete = case != "incomplete";
            f.written_at = if case == "stale" { 1 } else { 604800 };
            std::fs::write(&path, serde_json::to_vec(&f).unwrap()).unwrap();
            let (base, log) = fake_http::serve(|_, _, _| {
                (
                    200,
                    "{\"Success\":true,\"Message\":\"\",\"Result\":\"<main> OK\"}".into(),
                )
            });
            let mut offers = vec![
                offer("https://giveaway.su/giveaway/view/1504", Status::Claimed),
                offer("https://giveaway.su/giveaway/view/2075", Status::Claimed),
            ];
            if case == "unknown" {
                offers.push(offer(
                    "https://give.gamesforfarm.com/game?n=200",
                    Status::Tracking,
                ));
            }
            let mut st = State {
                offers,
                ..State::default()
            };
            if case == "paused" {
                st.paused_offers.insert(
                    "elsewhere".into(),
                    crate::PausedOffer {
                        status: Status::Tracking,
                        signin_site: None,
                        runner_at: None,
                    },
                );
            }
            cleanup_finished(
                &path,
                &results,
                &state_path,
                &asf(base),
                &mut st,
                Some(&rows),
                604810,
                false,
            )
            .unwrap();
            let log = log.lock().unwrap();
            if matches!(case, "fresh" | "paused") {
                assert_eq!(log.len(), 3, "{case}");
                for id in [333, 444, 666] {
                    assert!(
                        log.iter().any(|line| {
                            line.contains(&format!("\"Command\":\"UNFOLLOWCURATOR main {id}\""))
                        }),
                        "{case}: {id}"
                    );
                }
            } else {
                assert!(log.is_empty(), "{case}");
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn each_proven_kind_sends_only_its_removal_command() {
        let dir = scratch("cleanup-kinds");
        let path = dir.join("steam-groups.json");
        let results = results(&dir);
        let state_path = dir.join("state.json");
        let actions = vec![
            action(
                "https://www.grabfreegame.com/giveaway/free-game-1/",
                "wishlist",
                "22",
                false,
                true,
            ),
            action(
                "https://www.grabfreegame.com/giveaway/free-game-1/",
                "follow_game",
                "23",
                false,
                true,
            ),
            action(
                "https://www.grabfreegame.com/giveaway/free-game-1/",
                "follow_curator",
                "111",
                false,
                true,
            ),
            action(
                "https://www.grabfreegame.com/giveaway/free-game-1/",
                "join_group",
                "/gid/103582791469879661",
                false,
                true,
            ),
        ];
        std::fs::write(&path, serde_json::to_vec(&file(actions)).unwrap()).unwrap();
        let (base, log) = fake_http::serve(|_, _, body| {
            let doc: serde_json::Value = serde_json::from_str(body).unwrap();
            let cmd = doc["Command"].as_str().unwrap_or_default();
            let result = if cmd.starts_with("CHECK ") {
                "<main> 多行结果:\nAppID | 游戏名 | 已拥有 | 愿望单 | 关注\n22 | Example | × | √ | ×\n23 | Example | × | × | √\n".to_string()
            } else if cmd.starts_with("GROUPLIST ") {
                "No | Example | 103582791469879661".to_string()
            } else {
                "<main> OK".to_string()
            };
            (
                200,
                serde_json::json!({"Success": true, "Message": "", "Result": result}).to_string(),
            )
        });
        let asf = asf(base);
        let mut st = state();
        cleanup_finished(
            &path,
            &results,
            &state_path,
            &asf,
            &mut st,
            Some(&runner()),
            604810,
            false,
        )
        .unwrap();
        let log = log.lock().unwrap();
        let commands: BTreeSet<_> = log
            .iter()
            .filter_map(|line| {
                let body = line.splitn(3, ' ').nth(2)?;
                serde_json::from_str::<serde_json::Value>(body)
                    .ok()?
                    .get("Command")?
                    .as_str()
                    .map(str::to_string)
            })
            .filter(|cmd| !cmd.starts_with("CHECK ") && !cmd.starts_with("GROUPLIST "))
            .collect();
        assert_eq!(
            commands,
            BTreeSet::from([
                "REMOVEWISHLIST main 22".into(),
                "UNFOLLOWGAME main 23".into(),
                "UNFOLLOWCURATOR main 111".into(),
                "LEAVEGROUP main 103582791469879661".into(),
            ])
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn producer_url_shape_matches_slug_offer_and_open_wishlist_need_blocks() {
        let mut f = file(vec![action(
            "https://www.grabfreegame.com/giveaway/free-game-1/",
            "wishlist",
            "22",
            false,
            true,
        )]);
        f.needs.insert(
            "gasTasks-2".into(),
            vec![Need {
                kind: "wishlist".into(),
                target: "22".into(),
            }],
        );
        let mut st = state();
        st.offers.push(offer(
            "https://giveaway.su/giveaway/view/2",
            Status::Tracking,
        ));
        assert!(
            plan(&f, &st, &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
        f.needs.get_mut("gasTasks-2").unwrap()[0].target = "99".into();
        assert_eq!(
            plan(&f, &st, &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .len(),
            1
        );
    }

    #[test]
    fn invalid_proof_and_stale_inventory_stop_all_cleanup() {
        let mut f = file(vec![action(
            "https://www.grabfreegame.com/giveaway/free-game-1/",
            "join_group",
            "/groups/example",
            false,
            true,
        )]);
        let mut bad = action(
            "https://www.grabfreegame.com/giveaway/free-game-1/",
            "unknown",
            "/groups/example",
            false,
            true,
        );
        bad.observed_at = 0;
        f.actions.push(bad);
        assert!(plan(&f, &state(), &runner(), 604810, &BTreeMap::new()).is_err());
        let dir = scratch("stale-inventory");
        let path = dir.join("steam-groups.json");
        let results = results(&dir);
        let state_path = dir.join("state.json");
        f.actions.pop();
        f.steamgifts_inventory_at = 1;
        std::fs::write(&path, serde_json::to_vec(&f).unwrap()).unwrap();
        let (base, log) = fake_http::serve(|_, _, _| {
            (
                200,
                "{\"Success\":true,\"Message\":\"\",\"Result\":\"<main> OK\"}".into(),
            )
        });
        cleanup_finished(
            &path,
            &results,
            &state_path,
            &asf(base),
            &mut state(),
            Some(&runner()),
            604810,
            false,
        )
        .unwrap();
        assert!(log.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn consumed_proof_requires_a_newer_transition() {
        let mut st = state();
        let mut f = file(vec![action(
            "https://www.grabfreegame.com/giveaway/free-game-1/",
            "wishlist",
            "22",
            false,
            true,
        )]);
        assert_eq!(
            plan(&f, &st, &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .len(),
            1
        );
        st.steam_undos.insert("wishlist\022".into(), 1);
        assert!(
            plan(&f, &st, &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
        f.actions[0].observed_at = 2;
        assert_eq!(
            plan(&f, &st, &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .len(),
            1
        );
    }

    #[test]
    fn group_alias_and_gid_are_one_shared_target() {
        let mut f = file(vec![action(
            "https://www.grabfreegame.com/giveaway/free-game-1/",
            "join_group",
            "/groups/Example",
            false,
            true,
        )]);
        f.needs.insert(
            "gasTasks-2".into(),
            vec![Need {
                kind: "join_group".into(),
                target: "/gid/103582791469879661".into(),
            }],
        );
        let mut st = state();
        st.offers.push(offer(
            "https://giveaway.su/giveaway/view/2",
            Status::Tracking,
        ));
        let ids = BTreeMap::from([("kind\0/groups/example".into(), 103582791469879661)]);
        assert!(
            plan(&f, &st, &runner(), 604810, &ids)
                .unwrap()
                .leave
                .is_empty()
        );
        f.needs.get_mut("gasTasks-2").unwrap()[0].target = "/gid/103582791400000001".into();
        assert_eq!(
            plan(&f, &st, &runner(), 604810, &ids).unwrap().leave,
            BTreeSet::from([("join_group".into(), "/gid/103582791469879661".into())])
        );
    }

    #[test]
    fn an_addition_its_giveaway_never_named_is_not_undone() {
        let mut f = file(vec![action(url(), "wishlist", "22", false, true)]);
        // DoTask ran while the owner wishlisted 77 by hand: the account gained both.
        f.actions.push(action(url(), "wishlist", "77", false, true));
        assert_eq!(
            plan(&f, &state(), &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave,
            BTreeSet::from([("wishlist".into(), "22".into())])
        );
    }

    #[test]
    fn an_open_runner_giveaway_with_no_recorded_tasks_blocks_every_removal() {
        let f = file(vec![action(url(), "wishlist", "22", false, true)]);
        let mut st = state();
        st.offers
            .push(offer("https://givee.club/en/event/1306", Status::Tracking));
        assert!(
            plan(&f, &st, &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
        // auto-task's record for that event (`gcTasks-1306`) names its tasks.
        let mut f = f;
        f.needs.insert(
            "gcTasks-1306".into(),
            vec![Need {
                kind: "wishlist".into(),
                target: "99".into(),
            }],
        );
        assert_eq!(
            plan(&f, &st, &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .len(),
            1
        );
        // A popup site's finished visit records its needs under the job's URL, possibly none.
        st.offers.push(offer(
            "https://give.gamesforfarm.com/game?n=209",
            Status::Tracking,
        ));
        assert!(
            plan(&f, &st, &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
        f.needs.insert(
            "https://give.gamesforfarm.com/game?n=208".into(),
            Vec::new(),
        );
        assert!(
            plan(&f, &st, &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
        f.needs.insert(
            "https://give.gamesforfarm.com/game?n=209".into(),
            Vec::new(),
        );
        assert_eq!(
            plan(&f, &st, &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .len(),
            1
        );
    }

    #[test]
    fn runner_and_offer_urls_name_one_giveaway() {
        for (producer, offer_url) in [
            ("gasTasks-1504", "https://giveaway.su/giveaway/view/1504"),
            ("gcTasks-1306", "https://givee.club/en/event/1306"),
            (
                "https://givee.club/event/1306",
                "https://givee.club/en/event/1306",
            ),
            ("khTasks-77", "https://key-hub.eu/giveaway/77"),
            (
                "gleamTasks-/cOVQx/free-steam-keys",
                "https://gleam.io/cOVQx/free-steam-keys",
            ),
            (
                "https://give.gamesforfarm.com/game?n=209",
                "https://give.gamesforfarm.com/game?n=209",
            ),
            (
                "https://www.grabfreegame.com/giveaway/free-game-1",
                "https://www.grabfreegame.com/giveaway/free-game-1/",
            ),
        ] {
            assert_eq!(
                giveaway_of_record(producer),
                giveaway_url(offer_url),
                "{producer}"
            );
            assert!(giveaway_of_record(producer).is_some(), "{producer}");
        }
        assert_ne!(
            giveaway_url("https://give.gamesforfarm.com/game?n=208"),
            giveaway_url("https://give.gamesforfarm.com/game?n=209")
        );
    }

    #[test]
    fn a_proof_whose_target_is_already_gone_retires_without_a_command() {
        let dir = scratch("gone-target");
        let path = dir.join("steam-groups.json");
        let results = results(&dir);
        let state_path = dir.join("state.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&file(vec![action(url(), "wishlist", "22", false, true)])).unwrap(),
        )
        .unwrap();
        let (base, log) = fake_http::serve(|_, _, _| {
            let result = "<main> 多行结果:\nAppID | 游戏名 | 已拥有 | 愿望单 | 关注\n22 | Example | × | × | ×\n";
            (
                200,
                serde_json::json!({"Success": true, "Message": "", "Result": result}).to_string(),
            )
        });
        let mut st = state();
        cleanup_finished(
            &path,
            &results,
            &state_path,
            &asf(base),
            &mut st,
            Some(&runner()),
            604810,
            false,
        )
        .unwrap();
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .all(|line| !line.contains("REMOVEWISHLIST"))
        );
        // The owner wishlists it again later: the old proof no longer covers it.
        assert!(
            plan(
                &file(vec![action(url(), "wishlist", "22", false, true)]),
                &st,
                &runner(),
                604811,
                &BTreeMap::new()
            )
            .unwrap()
            .leave
            .is_empty()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_target_removed_before_its_giveaway_ends_is_not_undone_after_the_owner_adds_it_again() {
        let dir = scratch("removed-early");
        let path = dir.join("steam-groups.json");
        let results = results(&dir);
        let state_path = dir.join("state.json");
        // Proof at 1; the account read before a pass at 5 no longer has 22, a week before the
        // giveaway is ready for cleanup.
        let mut gone = file(vec![action(url(), "wishlist", "22", false, true)]);
        gone.account = Some(Account {
            wishlist: vec!["33".into()],
            ..Account::default()
        });
        gone.account_at = 5;
        std::fs::write(&path, serde_json::to_vec(&gone).unwrap()).unwrap();
        let (base, log) = fake_http::serve(|_, _, _| (500, String::new()));
        let mut st = state();
        cleanup_finished(
            &path,
            &results,
            &state_path,
            &asf(base),
            &mut st,
            Some(&runner()),
            100,
            false,
        )
        .unwrap();
        assert!(log.lock().unwrap().is_empty());
        // The owner wishlists it again; once the giveaway is ready the old proof covers nothing.
        let mut back = file(vec![action(url(), "wishlist", "22", false, true)]);
        back.account = Some(Account {
            wishlist: vec!["22".into()],
            ..Account::default()
        });
        back.account_at = 604805;
        assert!(
            plan(&back, &st, &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
        // A read that still has it retires nothing.
        assert_eq!(
            plan(&back, &state(), &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .len(),
            1
        );
        // A proof newer than the last read has no baseline behind it, so it undoes nothing.
        let mut older = file(vec![action(url(), "wishlist", "22", false, true)]);
        older.account_at = 0;
        assert!(
            plan(&older, &state(), &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
        // Removed and re-added between two pqpsteam runs: the latest read has it again, but the
        // runner kept the removal it saw in between.
        let mut readded = file(vec![action(url(), "wishlist", "22", false, true)]);
        readded.account_removed.insert("wishlist\022".into(), 300);
        assert!(
            plan(&readded, &state(), &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
        // A removal in the proof's own second (the proof is at 1) also retires it; one before
        // the proof does not.
        readded.account_removed.insert("wishlist\022".into(), 1);
        assert!(
            plan(&readded, &state(), &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
        readded.account_removed.insert("wishlist\022".into(), 0);
        assert_eq!(
            plan(&readded, &state(), &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .len(),
            1
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn retiring_an_old_proof_leaves_a_later_proof_of_the_same_target_valid() {
        // Proof at 1, removed at 300, automation adds it again at 400 with a new proof.
        let mut newer = action(url(), "wishlist", "22", false, true);
        newer.observed_at = 400;
        let mut f = file(vec![action(url(), "wishlist", "22", false, true), newer]);
        f.account_removed.insert("wishlist\022".into(), 300);
        let plan = plan(&f, &state(), &runner(), 604810, &BTreeMap::new()).unwrap();
        assert_eq!(
            plan.retire.get(&("wishlist".into(), "22".into())),
            Some(&300)
        );
        assert_eq!(
            plan.leave,
            BTreeSet::from([("wishlist".to_string(), "22".to_string())])
        );
    }

    #[test]
    fn an_undo_asf_refuses_keeps_its_proof_for_the_next_run() {
        let dir = scratch("refused-undo");
        let path = dir.join("steam-groups.json");
        let results = results(&dir);
        let state_path = dir.join("state.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&file(vec![action(url(), "wishlist", "22", false, true)])).unwrap(),
        )
        .unwrap();
        // ASF's IPC envelope: CHECK shows 22 wishlisted, REMOVEWISHLIST is refused.
        let (base, _log) = fake_http::serve(|_, _, body| {
            let doc: serde_json::Value = serde_json::from_str(body).unwrap();
            let cmd = doc["Command"].as_str().unwrap_or_default();
            let answer = if cmd.starts_with("CHECK ") {
                serde_json::json!({"Success": true, "Message": "", "Result": "<main> 多行结果:\nAppID | 游戏名 | 已拥有 | 愿望单 | 关注\n22 | Example | × | √ | ×\n"})
            } else {
                serde_json::json!({"Success": false, "Message": "refused", "Result": null})
            };
            (200, answer.to_string())
        });
        let mut st = state();
        let refused = cleanup_finished(
            &path,
            &results,
            &state_path,
            &asf(base),
            &mut st,
            Some(&runner()),
            604810,
            false,
        );
        assert!(refused.is_err());
        assert!(!st.steam_undos.contains_key("wishlist\022"));
        assert_eq!(
            plan(
                &file(vec![action(url(), "wishlist", "22", false, true)]),
                &st,
                &runner(),
                604810,
                &BTreeMap::new()
            )
            .unwrap()
            .leave
            .len(),
            1
        );
        // An answer that cannot be read may follow an undo ASF ran: the proof stays spent.
        let (base, _log) = fake_http::serve(|_, _, body| {
            let doc: serde_json::Value = serde_json::from_str(body).unwrap();
            if doc["Command"]
                .as_str()
                .unwrap_or_default()
                .starts_with("CHECK ")
            {
                let result = "<main> 多行结果:\nAppID | 游戏名 | 已拥有 | 愿望单 | 关注\n22 | Example | × | √ | ×\n";
                (
                    200,
                    serde_json::json!({"Success": true, "Message": "", "Result": result})
                        .to_string(),
                )
            } else {
                (200, "<html>gateway</html>".into())
            }
        });
        let lost = cleanup_finished(
            &path,
            &results,
            &state_path,
            &asf(base),
            &mut st,
            Some(&runner()),
            604810,
            false,
        );
        assert!(lost.is_err());
        assert_eq!(st.steam_undos.get("wishlist\022"), Some(&604810));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stale_account_read_sends_nothing() {
        let dir = scratch("stale-account");
        let path = dir.join("steam-groups.json");
        let results = results(&dir);
        let state_path = dir.join("state.json");
        let mut stale = file(vec![action(url(), "wishlist", "22", false, true)]);
        stale.account_at = 604810 - MAX_AGE_SECS - 1;
        std::fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();
        let (base, log) = fake_http::serve(|_, _, _| (500, String::new()));
        let mut st = state();
        cleanup_finished(
            &path,
            &results,
            &state_path,
            &asf(base),
            &mut st,
            Some(&runner()),
            604810,
            false,
        )
        .unwrap();
        assert!(log.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_results_file_sends_nothing() {
        let dir = scratch("stale-results");
        let path = dir.join("steam-groups.json");
        let results = results(&dir);
        let state_path = dir.join("state.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&file(vec![action(
                "https://www.grabfreegame.com/giveaway/free-game-1/",
                "wishlist",
                "22",
                false,
                true,
            )]))
            .unwrap(),
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&results)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        let (base, log) = fake_http::serve(|_, _, _| {
            (
                200,
                "{\"Success\":true,\"Message\":\"\",\"Result\":\"<main> OK\"}".into(),
            )
        });
        assert!(
            cleanup_finished(
                &path,
                &results,
                &state_path,
                &asf(base),
                &mut state(),
                Some(&runner()),
                604810,
                false
            )
            .is_err()
        );
        assert!(log.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn check_shape_requires_all_three_status_marks() {
        let answer = include_str!("../testdata/live-asf-check-20261205.txt");
        assert_eq!(
            app_check(answer, &BTreeSet::from([1015090, 23])),
            BTreeMap::from([(1015090, (true, false))])
        );
    }
}
