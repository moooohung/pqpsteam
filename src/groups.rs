//! Leaves the Steam groups a giveaway made the account join once that giveaway is finished. The
//! browser runner writes which groups each giveaway took on (`/var/lib/taskbot/steam-groups.json`:
//! auto-task's own records, and the SteamGifts group giveaways entered), and ASF leaves them
//! through ASFEnhance's `LEAVEGROUP`. A group goes only once a giveaway that needed it is known to
//! be over and no other giveaway may still need it; a group giveaway can be lost by leaving early,
//! which cannot be undone.

use crate::{Asf, Offer, State, Status, TaskbotResult, in_play};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

/// Groups the owner joined himself: Succinctly.
const OWNER_GROUPS: &[u64] = &[103582791462115229];
/// The smallest 64-bit Steam group id; `/gid/` links take an id from it or the 32-bit one.
const GROUP_BASE: u64 = 103582791429521408;
/// The runner rewrites the file at least every quarter hour while no browser runs.
const MAX_AGE: u64 = 45 * 60;
/// The owner can enter a group giveaway by hand after an inventory, so groups go only soon after
/// one; SteamGifts visits come every 3 hours or so.
const INVENTORY_MAX_AGE: u64 = 45 * 60;

#[derive(Deserialize, Default, Debug)]
pub(crate) struct SteamGroups {
    #[serde(default)]
    written_at: u64,
    /// The runner saved every group of the last browser session with the desktop down.
    #[serde(default)]
    complete: bool,
    /// When a SteamGifts visit last sent every open entered group giveaway.
    #[serde(default)]
    steamgifts_inventory_at: u64,
    #[serde(default)]
    autotask: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    steamgifts: Vec<GroupEntry>,
}

impl SteamGroups {
    /// Why the file cannot be trusted to name every group a giveaway still needs.
    fn stale(&self, now: u64) -> Option<&'static str> {
        if !self.complete {
            Some("a browser session has not saved its groups yet")
        } else if now.saturating_sub(self.written_at) > MAX_AGE {
            Some("the runner has not written them lately")
        } else if now.saturating_sub(self.steamgifts_inventory_at) > INVENTORY_MAX_AGE {
            Some("no SteamGifts visit has listed the entered group giveaways lately")
        } else {
            None
        }
    }
}

#[derive(Deserialize, Debug)]
struct GroupEntry {
    ends_at: u64,
    #[serde(default)]
    groups: Vec<String>,
}

/// A giveaway as both auto-task's record name and an offer's address name it: site and id.
fn giveaway_of_record(name: &str) -> Option<String> {
    let (prefix, id) = name.split_once("Tasks-")?;
    let id = match prefix {
        "gas" | "gc" | "kh" => id.to_string(),
        "gleam" => id.trim_start_matches('/').split('/').next()?.to_string(),
        _ => return None,
    };
    (!id.is_empty()).then(|| format!("{prefix}:{id}"))
}

fn giveaway_of_url(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let after = |word: &str| {
        let i = segments.iter().position(|s| *s == word)?;
        let id = segments.get(i + 1)?;
        id.chars()
            .all(|c| c.is_ascii_digit())
            .then(|| id.to_string())
    };
    let (prefix, id) = match host.trim_start_matches("www.") {
        "giveaway.su" => ("gas", after("view")?),
        "givee.club" => ("gc", after("event")?),
        "key-hub.eu" => ("kh", after("giveaway")?),
        "gleam.io" => ("gleam", segments.first()?.to_string()),
        _ => return None,
    };
    Some(format!("{prefix}:{id}"))
}

/// The group links to leave and to keep, or None while a SteamGifts group giveaway whose groups
/// are unknown is open: then every group stays.
#[derive(Debug, PartialEq)]
struct Plan {
    leave: BTreeSet<String>,
    keep: BTreeSet<String>,
}

/// An outcome that ends a giveaway: claimed, owned, drawn and lost or expired. A giveaway the
/// runner gave up on (`Failed`) may still be open.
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

/// The giveaway is known to be over: an offer of it (by its url or its claim page) or the runner's
/// row for it says so, and neither an offer in play nor a row the runner still revisits or waits
/// on says otherwise.
fn finished(giveaway: &str, offers: &[Offer], runner: &HashMap<String, TaskbotResult>) -> bool {
    let ours = |url: &str| giveaway_of_url(url).as_deref() == Some(giveaway);
    let offers: Vec<&Offer> = offers
        .iter()
        .filter(|o| ours(&o.url) || o.claim_url.as_deref().is_some_and(ours))
        .collect();
    let rows: Vec<&TaskbotResult> = runner.values().filter(|r| ours(&r.url)).collect();
    let open = offers.iter().any(|o| in_play(o.status))
        || rows.iter().any(|r| r.retry_at.is_some() || !over(r.status));
    let ended = offers.iter().any(|o| over(o.status)) || rows.iter().any(|r| over(r.status));
    ended && !open
}

/// The groups of finished giveaways go; every other record's stay, an unknown or unmatched one's
/// too. None while a SteamGifts group giveaway whose groups are unknown is open: every group stays.
fn plan(
    groups: &SteamGroups,
    offers: &[Offer],
    runner: &HashMap<String, TaskbotResult>,
    now: u64,
) -> Option<Plan> {
    let mut keep = BTreeSet::new();
    for entry in groups.steamgifts.iter().filter(|e| e.ends_at > now) {
        if entry.groups.is_empty() {
            return None;
        }
        keep.extend(entry.groups.iter().cloned());
    }
    let mut leave = BTreeSet::new();
    for (name, links) in &groups.autotask {
        let done = giveaway_of_record(name).is_some_and(|g| finished(&g, offers, runner));
        if done { &mut leave } else { &mut keep }.extend(links.iter().cloned());
    }
    Some(Plan { leave, keep })
}

/// The group's 64-bit id: a `/gid/` link holds it; a `/groups/<name>` link is looked up once in
/// `known` or else through `lookup` (the group's member list XML). None: Steam has no such group,
/// so the account cannot be in it.
fn group_id(
    link: &str,
    known: &mut BTreeMap<String, u64>,
    lookup: &dyn Fn(&str) -> Result<Option<u64>>,
) -> Result<Option<u64>> {
    let tail = link
        .split_once("steamcommunity.com/")
        .with_context(|| format!("not a Steam group link: {link}"))?
        .1;
    let tail = tail.trim_end_matches('/');
    if let Some(id) = tail.strip_prefix("gid/") {
        let id: u64 = id.parse().with_context(|| format!("group link {link}"))?;
        return Ok(Some(if id < GROUP_BASE { id + GROUP_BASE } else { id }));
    }
    let name = tail
        .strip_prefix("groups/")
        .with_context(|| format!("not a Steam group link: {link}"))?
        .to_ascii_lowercase();
    if let Some(&id) = known.get(&name) {
        return Ok(Some(id));
    }
    let id = lookup(&name)?;
    if let Some(id) = id {
        known.insert(name, id);
    }
    Ok(id)
}

/// Steam's page for a group link that names no group.
const NO_GROUP: &str = "No group could be retrieved for the given URL.";

/// Looks a group's id up in its public member list; None when Steam has no such group.
pub(crate) fn lookup_group(http: &reqwest::blocking::Client, name: &str) -> Result<Option<u64>> {
    let xml = http
        .get(format!(
            "https://steamcommunity.com/groups/{name}/memberslistxml/?xml=1"
        ))
        .send()?
        .error_for_status()?
        .text()?;
    group_in_answer(&xml).with_context(|| format!("Steam group {name}: no groupID64"))
}

fn group_in_answer(xml: &str) -> Option<Option<u64>> {
    if xml.contains(NO_GROUP) {
        return Some(None);
    }
    group_id_in_xml(xml).map(Some)
}

fn group_id_in_xml(xml: &str) -> Option<u64> {
    xml.split_once("<groupID64>")?
        .1
        .split_once("</groupID64>")?
        .0
        .trim()
        .parse()
        .ok()
}

/// The ids in ASFEnhance's `GROUPLIST` answer (`No | name | id` per line).
fn group_list(answer: &str) -> BTreeSet<u64> {
    answer
        .lines()
        .filter_map(|line| line.rsplit('|').next()?.trim().parse().ok())
        .filter(|&id| id >= GROUP_BASE)
        .collect()
}

impl Asf {
    fn groups(&self) -> Result<BTreeSet<u64>> {
        Ok(group_list(
            &self.command(&format!("GROUPLIST {}", self.bot))?,
        ))
    }
}

/// Leaves the groups only finished giveaways needed; a dry run names them. Nothing is left without
/// the runner's results (`runner` None), or while its groups file is missing, unreadable,
/// incomplete or stale.
pub(crate) fn leave_finished(
    path: &Path,
    asf: &Asf,
    state: &mut State,
    runner: Option<&HashMap<String, TaskbotResult>>,
    lookup: &dyn Fn(&str) -> Result<Option<u64>>,
    now: u64,
    dry_run: bool,
) -> Result<()> {
    let Some(runner) = runner else {
        println!("Steam groups: none left, the runner has written no results");
        return Ok(());
    };
    let groups: SteamGroups = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| path.display().to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    };
    if let Some(why) = groups.stale(now) {
        println!("Steam groups: none left, {why}");
        return Ok(());
    }
    let Some(plan) = plan(&groups, &state.offers, runner, now) else {
        println!(
            "Steam groups: a SteamGifts group giveaway with unknown groups is open; none left"
        );
        return Ok(());
    };
    if plan.leave.is_empty() {
        return Ok(());
    }
    let mut ids = |links: &BTreeSet<String>| -> Result<BTreeSet<u64>> {
        let mut ids = BTreeSet::new();
        for link in links {
            ids.extend(group_id(link, &mut state.group_ids, lookup)?);
        }
        Ok(ids)
    };
    let keep = ids(&plan.keep)?;
    let candidates = ids(&plan.leave)?;
    let wanted: BTreeSet<u64> = candidates
        .difference(&keep)
        .filter(|id| !OWNER_GROUPS.contains(id))
        .copied()
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let member = asf.groups()?;
    let leave: Vec<u64> = wanted.intersection(&member).copied().collect();
    for id in &leave {
        if dry_run {
            println!("dry run: would leave Steam group {id}");
        } else {
            asf.command(&format!("LEAVEGROUP {} {id}", asf.bot))?;
        }
    }
    if dry_run || leave.is_empty() {
        return Ok(());
    }
    let after = asf.groups()?;
    let stayed: Vec<String> = leave
        .iter()
        .filter(|id| after.contains(id))
        .map(u64::to_string)
        .collect();
    for id in leave.iter().filter(|id| !after.contains(id)) {
        println!("left Steam group {id}: its giveaways are finished");
    }
    if !stayed.is_empty() {
        bail!("ASF did not leave Steam groups {}", stayed.join(", "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Status, fake_http};
    use serde_json::json;

    const UG: u64 = 103582791469879661;
    const ZEUS: u64 = 103582791474282054;
    const CGC: u64 = 103582791475032905;
    const SUCCINCTLY: u64 = 103582791462115229;

    fn offer(url: &str, status: Status) -> Offer {
        Offer::new(
            url.into(),
            "GamerPower",
            url.into(),
            url.into(),
            status,
            String::new(),
        )
    }

    fn link(name: &str) -> String {
        format!("https://steamcommunity.com/groups/{name}")
    }

    fn groups(doc: serde_json::Value) -> SteamGroups {
        serde_json::from_value(doc).unwrap()
    }

    /// An ASF with ASFEnhance whose account is in `member` and leaves a group when asked, with
    /// the log of commands it got.
    fn fake_asf(member: &[u64]) -> (Asf, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let member = std::sync::Mutex::new(member.to_vec());
        let (base, log) = fake_http::serve(move |_, _, body| {
            let doc: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
            let cmd = doc["Command"].as_str().unwrap_or_default().to_string();
            let mut member = member.lock().unwrap();
            let result = if cmd == "GROUPLIST main" {
                let rows: Vec<String> = member
                    .iter()
                    .enumerate()
                    .map(|(i, id)| format!("{} | group {i} | {id}", i + 1))
                    .collect();
                format!(
                    "<main> 多行结果:\nNo | 群组名称 | 群组ID\n{}",
                    rows.join("\n")
                )
            } else if let Some(id) = cmd.strip_prefix("LEAVEGROUP main ") {
                member.retain(|m| m.to_string() != id);
                "<main> OK".into()
            } else {
                return (200, json!({ "Success": false, "Message": cmd }).to_string());
            };
            (
                200,
                json!({ "Success": true, "Message": "", "Result": result }).to_string(),
            )
        });
        let asf = Asf {
            http: reqwest::blocking::Client::new(),
            base,
            password: "p".into(),
            bot: "main".into(),
        };
        (asf, log)
    }

    fn lookup(name: &str) -> Result<Option<u64>> {
        Ok(Some(match name {
            "universalgamers" => UG,
            "zeusreviews" => ZEUS,
            "chinesegamingcommunity" => CGC,
            "succinctly" => SUCCINCTLY,
            "weakfishstudio" => return Ok(None),
            _ => bail!("lookup failed for {name}"),
        }))
    }

    fn scratch() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "steam-groups-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// `doc` as a complete file the runner wrote at `at`, with a SteamGifts inventory then.
    fn fresh(mut doc: serde_json::Value, at: u64) -> serde_json::Value {
        let fields = json!({ "written_at": at, "complete": true, "steamgifts_inventory_at": at });
        doc.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        doc
    }

    fn write(doc: serde_json::Value) -> std::path::PathBuf {
        let path = scratch();
        std::fs::write(&path, fresh(doc, 100).to_string()).unwrap();
        path
    }

    fn row(url: &str, status: &str, retry_at: Option<u64>) -> (String, TaskbotResult) {
        let row = json!({ "url": url, "status": status, "retry_at": retry_at });
        (url.to_string(), serde_json::from_value(row).unwrap())
    }

    fn no_rows() -> HashMap<String, TaskbotResult> {
        HashMap::new()
    }

    // The account sat in 21 groups giveaways had made it join, though the giveaways were long done.
    #[test]
    fn a_finished_giveaways_groups_are_left_but_not_the_owners_nor_one_a_giveaway_in_play_needs() {
        let path = write(json!({ "autotask": {
            "gasTasks-2075": [link("zeusreviews"), link("Succinctly")],
            "gcTasks-941": [link("ChineseGamingCommunity")],
            "gcTasks-1161": [link("ChineseGamingCommunity")],
            "gcTasks-1515": [format!("https://steamcommunity.com/gid/{UG}")],
            // A group Steam no longer has, of a finished giveaway: it stopped every leave on 2026-12-01.
            "gasTasks-2053": [link("weakfishstudio")],
        } }));
        let mut state = State {
            offers: vec![
                offer("https://giveaway.su/giveaway/view/2053", Status::NotFree),
                offer("https://giveaway.su/giveaway/view/2075", Status::Claimed),
                offer("https://givee.club/en/event/941", Status::Tracking),
                offer("https://givee.club/en/event/1161", Status::Lost),
                offer("https://givee.club/en/event/1515", Status::Entered),
            ],
            ..State::default()
        };
        let (asf, log) = fake_asf(&[ZEUS, CGC, UG, SUCCINCTLY]);
        leave_finished(
            &path,
            &asf,
            &mut state,
            Some(&no_rows()),
            &lookup,
            100,
            false,
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(asf.groups().unwrap(), BTreeSet::from([CGC, UG, SUCCINCTLY]));
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("LEAVEGROUP main 103582791474282054"))
        );
        assert_eq!(state.group_ids["zeusreviews"], ZEUS);
    }

    // A record with no offer in play counted as finished, so a giveaway pqpsteam had not matched
    // yet, or one whose offer was pruned, lost its groups.
    #[test]
    fn only_a_giveaway_known_to_be_over_gives_up_its_groups() {
        let path = write(json!({ "autotask": {
            "gcTasks-1510": [link("UniversalGamers")],
            "gasTasks-2091": [link("zeusreviews")],
            "gcTasks-1486": [link("ChineseGamingCommunity")],
        } }));
        let runner = HashMap::from([
            // The runner got the key, though pqpsteam no longer keeps the offer.
            row("https://giveaway.su/giveaway/view/2091", "claimed", None),
            // The runner revisits it, whatever the offer says.
            row("https://givee.club/en/event/1486", "failed", Some(160)),
        ]);
        let mut state = State {
            offers: vec![offer("https://givee.club/en/event/1486", Status::Failed)],
            ..State::default()
        };
        let (asf, _) = fake_asf(&[UG, ZEUS, CGC]);
        leave_finished(&path, &asf, &mut state, Some(&runner), &lookup, 100, false).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(asf.groups().unwrap(), BTreeSet::from([UG, CGC]));
    }

    // The runner gives up on a giveaway after its visit limit while the giveaway is still open.
    #[test]
    fn a_giveaway_given_up_on_keeps_its_groups() {
        let path = write(json!({ "autotask": { "gasTasks-2075": [link("zeusreviews")] } }));
        let runner = HashMap::from([row(
            "https://giveaway.su/giveaway/view/2075",
            "failed",
            None,
        )]);
        let mut state = State {
            offers: vec![offer(
                "https://giveaway.su/giveaway/view/2075",
                Status::Failed,
            )],
            ..State::default()
        };
        let (asf, log) = fake_asf(&[ZEUS]);
        leave_finished(&path, &asf, &mut state, Some(&runner), &lookup, 100, false).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(!log.lock().unwrap().iter().any(|l| l.contains("LEAVEGROUP")));
        assert_eq!(asf.groups().unwrap(), BTreeSet::from([ZEUS]));
    }

    // Offers were matched by their own url only, so a posted giveaway (its page in `claim_url`) still
    // in play did not keep its groups.
    #[test]
    fn an_offer_names_its_giveaway_by_its_claim_page_too() {
        let path = write(json!({ "autotask": {
            "gasTasks-2075": [link("zeusreviews")],
            "gcTasks-941": [link("ChineseGamingCommunity")],
        } }));
        let posted = |page: &str, status| Offer {
            claim_url: Some(page.into()),
            ..offer(
                &format!("https://www.reddit.com/r/FreeGameFindings/{page}"),
                status,
            )
        };
        let runner = HashMap::from([row(
            "https://giveaway.su/giveaway/view/2075",
            "claimed",
            None,
        )]);
        let mut state = State {
            offers: vec![
                posted("https://giveaway.su/giveaway/view/2075", Status::NeedsYou),
                posted("https://givee.club/en/event/941", Status::Lost),
            ],
            ..State::default()
        };
        let (asf, _) = fake_asf(&[ZEUS, CGC]);
        leave_finished(&path, &asf, &mut state, Some(&runner), &lookup, 100, false).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(asf.groups().unwrap(), BTreeSet::from([ZEUS]));
    }

    // A missing results.json read as no rows, and groups were still left.
    #[test]
    fn nothing_is_left_without_the_runners_results() {
        let path = write(json!({ "autotask": { "gasTasks-2075": [link("zeusreviews")] } }));
        let mut state = State {
            offers: vec![offer(
                "https://giveaway.su/giveaway/view/2075",
                Status::Claimed,
            )],
            ..State::default()
        };
        let (asf, log) = fake_asf(&[ZEUS]);
        leave_finished(&path, &asf, &mut state, None, &lookup, 100, false).unwrap();
        assert!(!log.lock().unwrap().iter().any(|l| l.contains("LEAVEGROUP")));
        leave_finished(
            &path,
            &asf,
            &mut state,
            Some(&no_rows()),
            &lookup,
            100,
            false,
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(asf.groups().unwrap().is_empty(), "with the results it goes");
    }

    // A failed export left the last complete file, which pqpsteam went on trusting.
    #[test]
    fn nothing_is_left_while_the_runners_file_is_incomplete_stale_or_unreadable() {
        let doc = json!({ "autotask": { "gasTasks-2075": [link("zeusreviews")] } });
        let state = || State {
            offers: vec![offer(
                "https://giveaway.su/giveaway/view/2075",
                Status::Claimed,
            )],
            ..State::default()
        };
        let now = 100_000;
        let with = |change: serde_json::Value| {
            let mut file = fresh(doc.clone(), now);
            file.as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            file.to_string()
        };
        let path = scratch();
        for (file, case) in [
            (with(json!({ "complete": false })), "a session not saved"),
            (
                with(json!({ "written_at": now - MAX_AGE - 1 })),
                "written long ago",
            ),
            (
                with(json!({ "steamgifts_inventory_at": now - INVENTORY_MAX_AGE - 1 })),
                "no recent SteamGifts inventory",
            ),
            (
                json!({ "autotask": doc["autotask"] }).to_string(),
                "an older runner's file",
            ),
            ("{\"autotask\": ".to_string(), "cut short"),
        ] {
            std::fs::write(&path, file).unwrap();
            let (asf, log) = fake_asf(&[ZEUS]);
            let _ = leave_finished(
                &path,
                &asf,
                &mut state(),
                Some(&no_rows()),
                &lookup,
                now,
                false,
            );
            assert!(
                !log.lock().unwrap().iter().any(|l| l.contains("LEAVEGROUP")),
                "{case}"
            );
        }
        std::fs::write(&path, with(json!({}))).unwrap();
        let (asf, _) = fake_asf(&[ZEUS]);
        leave_finished(
            &path,
            &asf,
            &mut state(),
            Some(&no_rows()),
            &lookup,
            now,
            false,
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(asf.groups().unwrap().is_empty(), "a fresh file lets it go");
    }

    #[test]
    fn an_open_steamgifts_group_giveaway_keeps_its_groups_and_one_with_unknown_groups_keeps_all() {
        let entries = |groups: serde_json::Value| {
            json!({
                "autotask": { "gcTasks-1510": [link("UniversalGamers"), link("zeusreviews")] },
                "steamgifts": [{ "url": "https://www.steamgifts.com/giveaway/AbC12/x", "ends_at": 200, "groups": groups }],
            })
        };
        let path = write(entries(json!([format!(
            "https://steamcommunity.com/gid/{UG}"
        )])));
        let mut state = State {
            offers: vec![offer("https://givee.club/en/event/1510", Status::Lost)],
            ..State::default()
        };
        let (asf, _) = fake_asf(&[ZEUS, UG]);
        leave_finished(
            &path,
            &asf,
            &mut state,
            Some(&no_rows()),
            &lookup,
            100,
            false,
        )
        .unwrap();
        assert_eq!(asf.groups().unwrap(), BTreeSet::from([UG]));
        // Once the giveaway has ended its group goes too.
        leave_finished(
            &path,
            &asf,
            &mut state,
            Some(&no_rows()),
            &lookup,
            150,
            false,
        )
        .unwrap();
        assert_eq!(asf.groups().unwrap(), BTreeSet::from([UG]));
        std::fs::write(
            &path,
            fresh(
                entries(json!([format!("https://steamcommunity.com/gid/{UG}")])),
                300,
            )
            .to_string(),
        )
        .unwrap();
        leave_finished(
            &path,
            &asf,
            &mut state,
            Some(&no_rows()),
            &lookup,
            300,
            false,
        )
        .unwrap();
        assert!(asf.groups().unwrap().is_empty());

        std::fs::write(&path, fresh(entries(json!([])), 100).to_string()).unwrap();
        let (asf, log) = fake_asf(&[ZEUS, UG]);
        leave_finished(
            &path,
            &asf,
            &mut state,
            Some(&no_rows()),
            &lookup,
            100,
            false,
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(log.lock().unwrap().is_empty(), "no group is left");
    }

    #[test]
    fn a_dry_run_and_a_record_of_a_site_pqpsteam_does_not_list_leave_nothing() {
        let path = write(json!({ "autotask": {
            "gasTasks-2075": [link("zeusreviews")],
            "prysTasks-12": [link("UniversalGamers")],
        } }));
        let mut state = State {
            offers: vec![
                offer("https://giveaway.su/giveaway/view/2075", Status::Claimed),
                offer("https://prys.example/giveaway?id=12", Status::Claimed),
            ],
            ..State::default()
        };
        let (asf, log) = fake_asf(&[ZEUS, UG]);
        leave_finished(
            &path,
            &asf,
            &mut state,
            Some(&no_rows()),
            &lookup,
            100,
            true,
        )
        .unwrap();
        assert!(!log.lock().unwrap().iter().any(|l| l.contains("LEAVEGROUP")));
        leave_finished(
            &path,
            &asf,
            &mut state,
            Some(&no_rows()),
            &lookup,
            100,
            false,
        )
        .unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(asf.groups().unwrap(), BTreeSet::from([UG]));
    }

    #[test]
    fn records_and_offers_name_the_same_giveaway() {
        assert_eq!(
            giveaway_of_record("gleamTasks-/cOVQx/free-x2500-robot-fisher-steam-keys"),
            giveaway_of_url("https://gleam.io/cOVQx/free-x2500-robot-fisher-steam-keys?ref=x")
        );
        assert_eq!(
            giveaway_of_record("gcTasks-941"),
            giveaway_of_url("https://givee.club/en/event/941")
        );
        assert_eq!(
            giveaway_of_record("khTasks-128"),
            giveaway_of_url("https://key-hub.eu/giveaway/128")
        );
        assert_eq!(
            giveaway_of_record("gasTasks-2049"),
            giveaway_of_url("https://giveaway.su/giveaway/view/2049")
        );
        assert_eq!(
            group_in_answer("<memberList><groupID64>103582791469879661</groupID64>"),
            Some(Some(UG))
        );
        assert_eq!(
            group_in_answer(
                "<title>Steam Community :: Error</title><h3>No group could be retrieved for the given URL.</h3>"
            ),
            Some(None)
        );
        assert_eq!(group_in_answer("<html>busy</html>"), None);
        let plan = plan(&groups(json!({})), &[], &no_rows(), 0).unwrap();
        assert!(plan.leave.is_empty() && plan.keep.is_empty());
    }
}
