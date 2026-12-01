//! Leaves the Steam groups a giveaway made the account join once that giveaway is finished. The
//! browser runner writes which groups each giveaway took on (`/var/lib/taskbot/steam-groups.json`:
//! auto-task's own records, and the SteamGifts group giveaways entered), and ASF leaves them
//! through ASFEnhance's `LEAVEGROUP`. A group stays while any giveaway still in play needs it.

use crate::{Asf, Offer, State, in_play};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Groups the owner joined himself: Succinctly.
const OWNER_GROUPS: &[u64] = &[103582791462115229];
/// The smallest 64-bit Steam group id; `/gid/` links take an id from it or the 32-bit one.
const GROUP_BASE: u64 = 103582791429521408;

#[derive(Deserialize, Default, Debug)]
pub(crate) struct SteamGroups {
    #[serde(default)]
    autotask: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    steamgifts: Vec<GroupEntry>,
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

/// A giveaway is finished once none of its offers is in play; an offer pruned from the state was
/// settled first. A record of a site pqpsteam does not list is never taken as finished.
fn plan(groups: &SteamGroups, offers: &[Offer], now: u64) -> Option<Plan> {
    let mut keep = BTreeSet::new();
    for entry in groups.steamgifts.iter().filter(|e| e.ends_at > now) {
        if entry.groups.is_empty() {
            return None;
        }
        keep.extend(entry.groups.iter().cloned());
    }
    let mut leave = BTreeSet::new();
    for (name, links) in &groups.autotask {
        let pending = giveaway_of_record(name).is_none_or(|giveaway| {
            offers
                .iter()
                .any(|o| in_play(o.status) && giveaway_of_url(&o.url).as_deref() == Some(&giveaway))
        });
        if pending { &mut keep } else { &mut leave }.extend(links.iter().cloned());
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

/// Leaves the groups only finished giveaways needed; a dry run names them. Nothing happens
/// before the runner has written its file.
pub(crate) fn leave_finished(
    path: &Path,
    asf: &Asf,
    state: &mut State,
    lookup: &dyn Fn(&str) -> Result<Option<u64>>,
    now: u64,
    dry_run: bool,
) -> Result<()> {
    let groups: SteamGroups = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| path.display().to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    };
    let Some(plan) = plan(&groups, &state.offers, now) else {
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

    fn write(doc: serde_json::Value) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "steam-groups-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, doc.to_string()).unwrap();
        path
    }

    // The account sat in 21 groups giveaways had made it join, though the giveaways were long done.
    #[test]
    fn a_finished_giveaways_groups_are_left_but_not_the_owners_nor_one_a_giveaway_in_play_needs() {
        let path = write(json!({ "autotask": {
            "gasTasks-2075": [link("zeusreviews"), link("Succinctly")],
            "gcTasks-941": [link("ChineseGamingCommunity")],
            "gcTasks-1161": [link("ChineseGamingCommunity")],
            "gcTasks-1515": [format!("https://steamcommunity.com/gid/{UG}")],
            "gcTasks-1510": [link("UniversalGamers")],
            // A group Steam no longer has, of a giveaway in play: it stopped every leave on 2026-12-01.
            "gasTasks-2053": [link("weakfishstudio")],
        } }));
        let mut state = State {
            offers: vec![
                offer("https://giveaway.su/giveaway/view/2053", Status::Tracking),
                offer("https://giveaway.su/giveaway/view/2075", Status::Failed),
                offer("https://givee.club/en/event/941", Status::Tracking),
                offer("https://givee.club/en/event/1161", Status::Lost),
                offer("https://givee.club/en/event/1515", Status::Entered),
                // gcTasks-1510's offer was pruned once it was settled.
            ],
            ..State::default()
        };
        let (asf, log) = fake_asf(&[ZEUS, CGC, UG, SUCCINCTLY]);
        leave_finished(&path, &asf, &mut state, &lookup, 100, false).unwrap();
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
        let mut state = State::default();
        let (asf, _) = fake_asf(&[ZEUS, UG]);
        leave_finished(&path, &asf, &mut state, &lookup, 100, false).unwrap();
        assert_eq!(asf.groups().unwrap(), BTreeSet::from([UG]));
        // Once the giveaway has ended its group goes too.
        leave_finished(&path, &asf, &mut state, &lookup, 300, false).unwrap();
        assert!(asf.groups().unwrap().is_empty());

        std::fs::write(&path, entries(json!([])).to_string()).unwrap();
        let (asf, log) = fake_asf(&[ZEUS, UG]);
        leave_finished(&path, &asf, &mut state, &lookup, 100, false).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(log.lock().unwrap().is_empty(), "no group is left");
    }

    #[test]
    fn a_dry_run_and_a_record_of_a_site_pqpsteam_does_not_list_leave_nothing() {
        let path = write(json!({ "autotask": {
            "gasTasks-2075": [link("zeusreviews")],
            "prysTasks-12": [link("UniversalGamers")],
        } }));
        let mut state = State::default();
        let (asf, log) = fake_asf(&[ZEUS, UG]);
        leave_finished(&path, &asf, &mut state, &lookup, 100, true).unwrap();
        assert!(!log.lock().unwrap().iter().any(|l| l.contains("LEAVEGROUP")));
        leave_finished(&path, &asf, &mut state, &lookup, 100, false).unwrap();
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
        let plan = plan(&groups(json!({})), &[], 0).unwrap();
        assert!(plan.leave.is_empty() && plan.keep.is_empty());
    }
}
