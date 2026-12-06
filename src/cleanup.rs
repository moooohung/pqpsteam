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
];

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
                ["app", id] | ["curator", id] if id.bytes().all(|b| b.is_ascii_digit()) => {
                    Some(id.to_string())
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

struct Plan {
    leave: BTreeSet<(String, String)>,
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

fn plan(
    file: &File,
    state: &State,
    runner: &HashMap<String, TaskbotResult>,
    now: u64,
    ids: &BTreeMap<String, u64>,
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
    let mut unresolved_group_needs = false;
    // Each giveaway's own Steam tasks: an action is undone only for a target its giveaway named.
    let mut needs_of: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    let mut add_needs = |name: &str, needs: &[Need]| -> Result<()> {
        let Some(giveaway) = giveaway_of_record(name) else {
            unknown_needs = true;
            return Ok(());
        };
        let done = ready(&giveaway);
        let named = needs_of.entry(giveaway).or_default();
        for need in needs {
            let target = (need.kind != "unknown")
                .then(|| canonical(&need.kind, &need.target).ok())
                .flatten();
            let Some(target) = target else {
                if !done {
                    unknown_needs = true;
                }
                continue;
            };
            named.insert((need.kind.clone(), target.clone()));
            if !done {
                if need.kind == "join_group" && target.starts_with("/groups/") {
                    unresolved_group_needs = true;
                }
                keep.insert((need.kind.clone(), target));
            }
        }
        Ok(())
    };
    for (name, needs) in &file.needs {
        add_needs(name, needs)?;
    }
    for (name, links) in file.autotask.iter().chain(file.autotask_curators.iter()) {
        let needs: Vec<_> = links
            .iter()
            .map(|link| {
                let kind = if link.contains("/curator/") {
                    "follow_curator"
                } else if link.contains("/app/") {
                    "wishlist"
                } else {
                    "join_group"
                };
                Need {
                    kind: kind.into(),
                    target: target_of_link(link).unwrap_or_default(),
                }
            })
            .collect();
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
    for action in &file.actions {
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
    if unknown_needs {
        leave.clear();
    }
    if unresolved_group_needs {
        leave.retain(|(kind, _)| kind != "join_group");
    }
    leave.retain(|key| !keep.contains(key));
    Ok(Plan { leave, retire })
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
    if !state.paused_offers.is_empty() {
        println!("Giveaway cleanup: none, a switched-off site still holds offers");
        return Ok(());
    }
    let Some(file) = read_file(path)? else {
        return Ok(());
    };
    if !file.complete || now.saturating_sub(file.written_at) > MAX_AGE_SECS {
        println!("Giveaway cleanup: none, runner records are incomplete or stale");
        return Ok(());
    }
    // Without a recent read of the account's lists, a proof's target may have left and come back.
    if file.account.is_none() || now.saturating_sub(file.account_at) > MAX_AGE_SECS {
        println!("Giveaway cleanup: none, the account's Steam lists are stale");
        return Ok(());
    }
    std::fs::metadata(results)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .filter(|at| now.saturating_sub(*at) <= MAX_AGE_SECS)
        .context("runner results are missing or stale")?;
    let curators: BTreeSet<u64> = file
        .followed_curators
        .iter()
        .map(|id| id.parse())
        .collect::<std::result::Result<_, _>>()
        .context("invalid curator ClanID")?;
    let fresh_curators = now.saturating_sub(file.curators_inventory_at) <= MAX_AGE_SECS;
    let fresh_steamgifts = now.saturating_sub(file.steamgifts_inventory_at) <= MAX_AGE_SECS;
    let mut ids = BTreeMap::new();
    let mut links: Vec<(String, String)> = file
        .needs
        .values()
        .flatten()
        .map(|need| (need.kind.clone(), need.target.clone()))
        .chain(
            file.autotask
                .values()
                .flatten()
                .map(|link| ("join_group".into(), link.clone())),
        )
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
    let plan = plan(&file, state, runner, now, &ids)?;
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
            vec!["https://store.steampowered.com/curator/123-name/".into()],
        );
        assert!(
            plan(&f, &state(), &runner(), 604810, &BTreeMap::new())
                .unwrap()
                .leave
                .is_empty()
        );
    }

    #[test]
    fn only_removal_commands_are_sent_and_paused_files_send_none() {
        let dir = scratch("cleanup-v2");
        let path = dir.join("steam-groups.json");
        let results = results(&dir);
        let state_path = dir.join("state.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&file(vec![action(
                "https://www.grabfreegame.com/giveaway/free-game-1/",
                "follow_curator",
                "111",
                false,
                true,
            )]))
            .unwrap(),
        )
        .unwrap();
        let (base, log) = fake_http::serve(|_, _, _| {
            (
                200,
                "{\"Success\":true,\"Message\":\"\",\"Result\":\"<main> OK\"}".into(),
            )
        });
        let asf = asf(base);
        let mut st = state();
        let rows = runner();
        cleanup_finished(
            &path,
            &results,
            &state_path,
            &asf,
            &mut st,
            Some(&rows),
            604810,
            false,
        )
        .unwrap();
        assert_eq!(log.lock().unwrap().len(), 1);
        assert!(log.lock().unwrap()[0].contains("\"Command\":\"UNFOLLOWCURATOR main 111\""));
        st.paused_offers.insert(
            "x".into(),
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
            &asf,
            &mut st,
            Some(&rows),
            604810,
            false,
        )
        .unwrap();
        assert_eq!(log.lock().unwrap().len(), 1);
        st.paused_offers.clear();
        let mut incomplete = file(vec![action(
            "https://www.grabfreegame.com/giveaway/free-game-1/",
            "follow_curator",
            "111",
            false,
            true,
        )]);
        incomplete.complete = false;
        std::fs::write(&path, serde_json::to_vec(&incomplete).unwrap()).unwrap();
        cleanup_finished(
            &path,
            &results,
            &state_path,
            &asf,
            &mut st,
            Some(&rows),
            604810,
            false,
        )
        .unwrap();
        assert_eq!(log.lock().unwrap().len(), 1);
        let mut stale = file(vec![action(
            "https://www.grabfreegame.com/giveaway/free-game-1/",
            "follow_curator",
            "111",
            false,
            true,
        )]);
        stale.written_at = 1;
        std::fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();
        cleanup_finished(
            &path,
            &results,
            &state_path,
            &asf,
            &mut st,
            Some(&rows),
            604810,
            false,
        )
        .unwrap();
        assert_eq!(log.lock().unwrap().len(), 1);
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
