//! Owner-only keys Steam answered `AlreadyPurchased`, and their SteamGifts giveaway watcher.
//! The stash is never read by avr. Only `Offer` metadata without keys enters the dashboard state.
//! SteamGifts form fields follow ESGST's GiveawayTemplates and MultipleGiveawayCreator sources.

use crate::stores::Session;
use crate::{Offer, Status, key_id, mask, plain};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const FILE: &str = "stashed-keys.json";
pub const JOBS_FILE: &str = "steamgifts-key-jobs.json";
pub const RESULTS_FILE: &str = "steamgifts-key-results.json";
const RECHECK_SECS: u64 = 24 * 3600;
// SteamGifts requires a future start time. Five minutes avoids clock skew without delaying a day.
const START_DELAY_SECS: u64 = 5 * 60;
// A full day gives every eligible region a fair chance to enter one copy.
const DURATION_SECS: u64 = 24 * 3600;
// One copy matches the one recovered key and avoids duplicate-key ambiguity.
const COPIES: usize = 1;
// Level zero is SteamGifts' least restrictive entry requirement.
const CONTRIBUTOR_LEVEL: u32 = 0;
const STEAM_PACKAGE_DETAILS: &str = "https://store.steampowered.com/api/packagedetails?packageids=";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Region {
    Unknown,
    Global,
    Allowed(Vec<String>),
}

impl Default for Region {
    fn default() -> Self {
        Self::Unknown
    }
}

impl Region {
    fn detail(&self) -> String {
        match self {
            Self::Unknown => "region unknown".into(),
            Self::Global => "global".into(),
            Self::Allowed(countries) => format!("only {}", countries.join(",")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Cv {
    Unknown,
    Full,
    Reduced,
    NoValue,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StashState {
    Waiting,
    Creating,
    Created { url: String },
    Blocked { reason: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum JobAction {
    Prepare,
    Create,
    Reconcile,
}

impl Default for Cv {
    fn default() -> Self {
        Self::Unknown
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StashedKey {
    key: String,
    package_ids: Vec<u32>,
    app_ids: Vec<u32>,
    name: String,
    source: String,
    source_url: String,
    stashed_at: u64,
    #[serde(default)]
    region: Region,
    #[serde(default)]
    cv: Cv,
    #[serde(default)]
    checked_at: u64,
    #[serde(default)]
    free_promotion: bool,
    #[serde(default)]
    state: StashState,
    #[serde(default)]
    job: Option<JobAction>,
    #[serde(default)]
    create_attempt: u64,
}

impl Default for StashState {
    fn default() -> Self {
        Self::Waiting
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Stash {
    keys: BTreeMap<String, StashedKey>,
    #[serde(skip)]
    path: PathBuf,
}

impl Stash {
    pub fn load(path: &Path) -> Result<Self> {
        let mut keys: BTreeMap<String, StashedKey> = match std::fs::read_to_string(path) {
            Ok(raw) => {
                serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        // Older builds inferred Global when restriction metadata was absent. That was not evidence.
        for key in keys.values_mut() {
            if key.region == Region::Global {
                key.region = Region::Unknown;
            }
        }
        Ok(Self {
            keys,
            path: path.into(),
        })
    }

    pub fn save(&self) -> Result<()> {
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

    pub fn record(&mut self, offer: &Offer, key: &str, answer: &str, now: u64) -> Result<bool> {
        // An orphan key is public in the thread, so anyone may take it before a giveaway would.
        if offer.id.starts_with(crate::steamgifts::OFFER_PREFIX) {
            return Ok(false);
        }
        let hash = key_id(key);
        if self.keys.contains_key(&hash) {
            return Ok(false);
        }
        let item = answer.split_once("Items: [");
        let package_ids = item
            .as_ref()
            .and_then(|(_, rest)| rest.split_once(',').and_then(|(id, _)| id.parse().ok()))
            .into_iter()
            .collect();
        let name = item
            .as_ref()
            .and_then(|(_, rest)| rest.split_once(','))
            .and_then(|(_, name)| name.split_once(']').map(|(name, _)| name))
            .map(plain)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| offer.title.clone());
        let stashed = StashedKey {
            key: key.into(),
            package_ids,
            app_ids: Vec::new(),
            name,
            source: offer.source.clone(),
            source_url: offer.url.clone(),
            stashed_at: now,
            region: Region::Unknown,
            cv: Cv::Unknown,
            checked_at: 0,
            free_promotion: false,
            state: StashState::Waiting,
            job: None,
            create_attempt: 0,
        };
        // An entry counts as kept only once it is on disk; a failed save leaves no entry behind.
        self.keys.insert(hash.clone(), stashed);
        if let Err(e) = self.save() {
            self.keys.remove(&hash);
            return Err(e);
        }
        Ok(true)
    }

    fn public_offer(&self, hash: &str, key: &StashedKey) -> Offer {
        let mut offer = Offer::new(
            format!("key-stash:{hash}"),
            &key.source,
            key.name.clone(),
            key.source_url.clone(),
            Status::Tracking,
            String::new(),
        );
        offer.first_seen = key.stashed_at;
        offer.keys = vec![mask(&key.key)];
        offer.detail = match &key.state {
            StashState::Waiting if key.job == Some(JobAction::Prepare) => {
                "waiting for the runner's SteamGifts CV check".into()
            }
            StashState::Waiting if key.job == Some(JobAction::Create) => {
                "waiting for the runner to create the SteamGifts giveaway".into()
            }
            StashState::Waiting if key.job == Some(JobAction::Reconcile) => {
                "checking whether the SteamGifts giveaway was created".into()
            }
            StashState::Waiting => format!(
                "stashed key; packages {:?}; apps {:?}; CV {}; {}",
                key.package_ids,
                key.app_ids,
                match key.cv {
                    Cv::Unknown => "unknown",
                    Cv::Full => "full",
                    Cv::Reduced => "reduced",
                    Cv::NoValue => "no value",
                },
                key.region.detail()
            ),
            StashState::Creating => {
                "SteamGifts creation outcome unknown; verify before retrying".into()
            }
            StashState::Created { url } => format!("SteamGifts giveaway created: {url}"),
            StashState::Blocked { reason } => format!("SteamGifts giveaway blocked: {reason}"),
        };
        offer
    }

    pub fn sync_public(&self, offers: &mut Vec<Offer>) {
        for (hash, key) in &self.keys {
            let offer = self.public_offer(hash, key);
            match offers.iter_mut().find(|o| o.id == offer.id) {
                Some(old) => {
                    old.title = offer.title;
                    old.status = offer.status;
                    old.detail = offer.detail;
                    old.keys = offer.keys;
                }
                None => offers.push(offer),
            }
        }
    }
}

fn parse_package_info(data: &[u8]) -> Result<(Vec<u32>, Region)> {
    let doc: serde_json::Value =
        serde_json::from_slice(data).context("parsing Steam package details")?;
    let package = doc
        .as_object()
        .and_then(|packages| packages.values().next())
        .context("Steam returned no package details")?;
    if package.get("success").and_then(|value| value.as_bool()) != Some(true) {
        bail!("Steam package details are unavailable");
    }
    let entries = package
        .get("data")
        .and_then(|data| data.get("apps"))
        .and_then(|apps| apps.as_array())
        .context("Steam package details have no apps")?;
    let mut apps = entries
        .iter()
        .filter_map(|app| app.get("id").and_then(|id| id.as_u64()))
        .filter_map(|id| u32::try_from(id).ok())
        .collect::<Vec<_>>();
    if apps.is_empty() {
        bail!("Steam package details have no valid apps");
    }
    apps.sort_unstable();
    apps.dedup();
    // This public endpoint supplies apps, not PICS package restrictions. Unknown fails closed.
    Ok((apps, Region::Unknown))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Create,
    Wait,
    Block(&'static str),
}

fn decision(key: &StashedKey, cv: Cv, free_promotion: bool) -> Decision {
    if free_promotion {
        Decision::Block("SteamGifts blocks games in a free promotion")
    } else if cv == Cv::NoValue {
        Decision::Block("SteamGifts reports no contributor value")
    } else if cv == Cv::Unknown {
        Decision::Wait
    } else if key.app_ids.is_empty() {
        Decision::Wait
    } else {
        match key.region {
            Region::Unknown => Decision::Block("key region is unknown"),
            Region::Global => Decision::Create,
            Region::Allowed(ref countries) if !countries.is_empty() => Decision::Create,
            Region::Allowed(_) => Decision::Block("key has an empty region allowlist"),
        }
    }
}

#[cfg(test)]
fn creation_form(
    key: &StashedKey,
    cv: Cv,
    free_promotion: bool,
    token: &str,
    country_ids: &[(String, String)],
    now: u64,
) -> Result<Option<Vec<(&'static str, String)>>> {
    match decision(key, cv, free_promotion) {
        Decision::Create => {}
        Decision::Wait => return Ok(None),
        Decision::Block(reason) => bail!(reason),
    }
    if !matches!(cv, Cv::Full | Cv::Reduced) {
        bail!("giveaway requires a known contributor value");
    }
    let selected = match &key.region {
        Region::Global => String::new(),
        Region::Allowed(codes) => {
            let mut ids = Vec::new();
            for code in codes {
                let id = country_ids
                    .iter()
                    .find(|(name, _)| name == code)
                    .map(|(_, id)| id.as_str())
                    .with_context(|| format!("SteamGifts has no country id for {code}"))?;
                ids.push(id);
            }
            ids.join(" ")
        }
        Region::Unknown => unreachable!("decision rejected unknown region"),
    };
    let form = vec![
        ("xsrf_token", token.to_string()),
        ("next_step", "3".into()),
        ("game_id", key.app_ids[0].to_string()),
        ("type", "key".into()),
        ("copies", COPIES.to_string()),
        ("key_string", key.key.clone()),
        ("timezone", "0".into()),
        ("start_time", format_unix(now + START_DELAY_SECS)),
        (
            "end_time",
            format_unix(now + START_DELAY_SECS + DURATION_SECS),
        ),
        (
            "region_restricted",
            if key.region == Region::Global {
                "0".into()
            } else {
                "1".into()
            },
        ),
        ("country_item_string", selected),
        ("group_item_string", String::new()),
        ("who_can_enter", "everyone".into()),
        ("whitelist", "0".into()),
        ("contributor_level", CONTRIBUTOR_LEVEL.to_string()),
        ("description", String::new()),
    ];
    Ok(Some(form))
}

#[cfg(test)]
fn format_unix(secs: u64) -> String {
    // SteamGifts' datetime-local form uses YYYY-MM-DDTHH:MM in the submitted timezone.
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}",
        (secs % 86_400) / 3600,
        (secs % 3600) / 60
    )
}

#[derive(Serialize, Deserialize)]
struct RunnerJob {
    id: String,
    action: JobAction,
    attempt: u64,
    app_id: Option<u32>,
    name: String,
    region: Region,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct RunnerJobs {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    jobs: Vec<RunnerJob>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reconciliation {
    NotCreated,
    Created,
    Unknown,
}

#[derive(Deserialize)]
struct RunnerResult {
    id: String,
    action: JobAction,
    ok: Option<bool>,
    cv: Option<Cv>,
    free_promotion: Option<bool>,
    url: Option<String>,
    outcome: Option<Reconciliation>,
    attempt: Option<u64>,
}

fn save_secret_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    open.open(&tmp)?.write_all(&serde_json::to_vec(value)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn confirmed_giveaway_url(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || url.host_str()? != "www.steamgifts.com"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let mut segments = url.path_segments()?;
    if segments.next()? != "giveaway" {
        return None;
    }
    // SteamGifts' own shape: a five-character code and a lowercase title slug. Anything
    // key-shaped in the path would reach the public dashboard, so it is refused.
    let slug = segments.next()?;
    let title = segments.next()?;
    if segments.next().is_some()
        || slug.len() != 5
        || !slug.chars().all(|c| c.is_ascii_alphanumeric())
        || title.is_empty()
        || !title
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        || title.split('-').collect::<Vec<_>>().windows(3).any(|w| {
            w.iter()
                .all(|part| part.len() == 5 && part.chars().all(|c| c.is_ascii_alphanumeric()))
        })
    {
        return None;
    }
    Some(url.to_string())
}

fn apply_result(key: &mut StashedKey, result: &RunnerResult) {
    match result.action {
        JobAction::Prepare => {
            if result.ok == Some(true)
                && let (Some(cv), Some(free_promotion)) = (result.cv, result.free_promotion)
            {
                key.cv = cv;
                key.free_promotion = free_promotion;
                key.job = None;
            } else {
                key.state = StashState::Blocked {
                    reason: "SteamGifts runner did not complete the contributor-value check".into(),
                };
                key.job = None;
            }
        }
        JobAction::Create => {
            key.state = match result.ok == Some(true) {
                true => result
                    .url
                    .as_deref()
                    .and_then(confirmed_giveaway_url)
                    .map(|url| StashState::Created { url })
                    .unwrap_or(StashState::Creating),
                false => StashState::Creating,
            };
            key.job = (key.state == StashState::Creating).then_some(JobAction::Reconcile);
        }
        JobAction::Reconcile => {
            if result.ok == Some(true) {
                match result.outcome {
                    Some(Reconciliation::Created) => {
                        if let Some(url) = result.url.as_deref().and_then(confirmed_giveaway_url) {
                            key.state = StashState::Created { url };
                            key.job = None;
                        }
                    }
                    Some(Reconciliation::NotCreated) => {
                        key.state = StashState::Waiting;
                        key.job = None;
                    }
                    Some(Reconciliation::Unknown) | None => {}
                }
            }
            if matches!(key.state, StashState::Creating) {
                key.job = Some(JobAction::Reconcile);
            }
        }
    }
}

/// Removes every job the runner could still pick up, key-bearing ones included.
pub fn withdraw_jobs(dir: &Path) -> Result<()> {
    match std::fs::remove_file(dir.join(JOBS_FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", dir.join(JOBS_FILE).display()))
        }
        _ => Ok(()),
    }
}

fn runner_results(dir: &Path) -> Result<Vec<RunnerResult>> {
    match std::fs::read_to_string(dir.join(RESULTS_FILE)) {
        Ok(raw) => serde_json::from_str(&raw).context("parsing SteamGifts key job results"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", dir.join(RESULTS_FILE).display())),
    }
}

/// pqpsteam decides eligibility. The taskbot browser checks SteamGifts' own CV data and fills
/// SteamGifts' form because the server's direct request is challenged by Cloudflare.
pub fn watch(
    stash: &mut Stash,
    offers: &mut Vec<Offer>,
    dir: &Path,
    session: Option<&Session>,
    now: u64,
    allow_creation: bool,
) -> Result<()> {
    let results = runner_results(dir)?;
    let mut create_dispatched = false;
    let ids: Vec<String> = stash.keys.keys().cloned().collect();
    for hash in ids {
        let key = stash.keys.get_mut(&hash).expect("listed above");
        if !allow_creation
            && key.job == Some(JobAction::Create)
            && key.state != StashState::Creating
        {
            key.job = None;
            key.state = StashState::Blocked {
                reason: "creation was disabled before the runner received the job".into(),
            };
        }
        if key.state == StashState::Creating && key.job.is_none() {
            key.job = Some(JobAction::Reconcile);
        }
        if let Some(action) = key.job
            && let Some(result) = results.iter().find(|r| {
                r.id == hash && r.action == action && r.attempt.unwrap_or(0) == key.create_attempt
            })
        {
            apply_result(key, result);
        }
        if key.state == StashState::Creating && key.job == Some(JobAction::Create) {
            key.job = Some(JobAction::Reconcile);
        }
        if key.job.is_some()
            || matches!(key.state, StashState::Creating | StashState::Created { .. })
        {
            continue;
        }
        if now.saturating_sub(key.checked_at) < RECHECK_SECS {
            continue;
        }
        key.checked_at = now;
        if key.region == Region::Unknown
            && !key.package_ids.is_empty()
            && let Some(session) = session
            && let Ok((apps, region)) = inspect_package(session, key.package_ids[0])
        {
            key.app_ids = apps;
            key.region = region;
        }
        let choice = if !allow_creation {
            Decision::Block(
                "creation is disabled until the owner accepts the AlreadyPurchased validity risk",
            )
        } else {
            decision(key, key.cv, key.free_promotion)
        };
        match choice {
            Decision::Create => {
                if key.cv == Cv::Unknown {
                    key.state = StashState::Waiting;
                    key.job = Some(JobAction::Prepare);
                } else {
                    key.state = StashState::Creating;
                    key.job = Some(JobAction::Create);
                    key.create_attempt = key.create_attempt.saturating_add(1);
                    create_dispatched = true;
                }
            }
            Decision::Block(reason) => {
                key.state = StashState::Blocked {
                    reason: reason.into(),
                }
            }
            Decision::Wait
                if key.cv == Cv::Unknown
                    && !key.app_ids.is_empty()
                    && key.region != Region::Unknown =>
            {
                key.state = StashState::Waiting;
                key.job = Some(JobAction::Prepare);
            }
            Decision::Wait => {}
        }
    }
    let jobs = RunnerJobs {
        version: 2,
        jobs: stash
            .keys
            .iter()
            .filter_map(|(id, key)| {
                let action = key.job?;
                let app_id = key.app_ids.first().copied();
                if action != JobAction::Reconcile && app_id.is_none() {
                    return None;
                }
                Some(RunnerJob {
                    id: id.clone(),
                    action,
                    attempt: key.create_attempt,
                    app_id,
                    name: key.name.clone(),
                    region: key.region.clone(),
                    key: (action == JobAction::Create).then(|| key.key.clone()),
                })
            })
            .collect(),
    };
    if create_dispatched {
        stash.save()?;
    }
    save_secret_json(&dir.join(JOBS_FILE), &jobs)?;
    stash.save()?;
    stash.sync_public(offers);
    Ok(())
}

fn inspect_package(session: &Session, package_id: u32) -> Result<(Vec<u32>, Region)> {
    let url = format!("{STEAM_PACKAGE_DETAILS}{package_id}&cc=kr&l=english");
    let bytes = session.get_bytes(&url)?;
    parse_package_info(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(region: Region) -> StashedKey {
        StashedKey {
            key: "Q7RZK-4M2PX-9WBTD".into(),
            package_ids: vec![113572],
            app_ids: vec![440],
            name: "Conclusion".into(),
            source: "Keylol".into(),
            source_url: "https://keylol.com/t9-1-1".into(),
            stashed_at: 1,
            region,
            cv: Cv::Unknown,
            checked_at: 0,
            free_promotion: false,
            state: StashState::Waiting,
            job: None,
            create_attempt: 0,
        }
    }

    #[test]
    fn a_key_whose_save_failed_is_not_reported_as_kept_on_the_next_attempt() {
        // A directory that does not exist: the save cannot write its file.
        let path = std::env::temp_dir()
            .join(format!("stash-missing-{}", std::process::id()))
            .join("stash.json");
        let mut stash = Stash::load(&path).unwrap();
        let offer = Offer::new(
            "keylol:9".into(),
            "Keylol",
            "old".into(),
            "https://keylol.com/t9-1-1".into(),
            Status::NeedsYou,
            String::new(),
        );
        let answer = "<main> Key: Q7RZK-4M2PX-9WBTD | Status: Fail/AlreadyPurchased | Items: [113572, Conclusion]";
        assert!(
            stash
                .record(&offer, "Q7RZK-4M2PX-9WBTD", answer, 7)
                .is_err()
        );
        assert!(stash.keys.is_empty());
        assert!(
            stash
                .record(&offer, "Q7RZK-4M2PX-9WBTD", answer, 8)
                .is_err()
        );
    }

    #[test]
    fn a_public_orphan_key_is_never_stashed_for_a_giveaway() {
        let path = std::env::temp_dir().join(format!("stash-orphan-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut stash = Stash::load(&path).unwrap();
        let offer = Offer::new(
            format!("{}Goflp5g:1a2b3c4d", crate::steamgifts::OFFER_PREFIX),
            "SteamGifts",
            "orphan".into(),
            "https://www.steamgifts.com/go/comment/Goflp5g".into(),
            Status::NeedsYou,
            String::new(),
        );
        let answer = "<main> Key: Q7RZK-4M2PX-9WBTD | Status: Fail/AlreadyPurchased | Items: [113572, Conclusion]";
        assert!(
            !stash
                .record(&offer, "Q7RZK-4M2PX-9WBTD", answer, 7)
                .unwrap()
        );
        let mut offers = Vec::new();
        stash.sync_public(&mut offers);
        assert!(offers.is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn already_purchased_keeps_asfs_package_name_and_never_the_key_in_public_state() {
        let path = std::env::temp_dir().join(format!("stash-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut stash = Stash::load(&path).unwrap();
        let offer = Offer::new(
            "keylol:9".into(),
            "Keylol",
            "old".into(),
            "https://keylol.com/t9-1-1".into(),
            Status::NeedsYou,
            String::new(),
        );
        let answer = "<main> Key: Q7RZK-4M2PX-9WBTD | Status: Fail/AlreadyPurchased | Items: [113572, Conclusion]";
        assert!(
            stash
                .record(&offer, "Q7RZK-4M2PX-9WBTD", answer, 7)
                .unwrap()
        );
        assert!(
            !stash
                .record(&offer, "Q7RZK-4M2PX-9WBTD", answer, 8)
                .unwrap()
        );
        let mut state = crate::State::default();
        stash.sync_public(&mut state.offers);
        let public = serde_json::to_string(&state).unwrap();
        assert!(!public.contains("Q7RZK-4M2PX-9WBTD"));
        assert_eq!(state.offers[0].title, "Conclusion");
        assert!(public.contains("113572"));
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("Q7RZK-4M2PX-9WBTD"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cv_and_region_gate_creation_with_positive_and_negative_classes() {
        for (cv, free, region, expected) in [
            (Cv::Full, false, Region::Global, Decision::Create),
            (
                Cv::Reduced,
                false,
                Region::Allowed(vec!["KR".into(), "JP".into()]),
                Decision::Create,
            ),
            (
                Cv::NoValue,
                false,
                Region::Global,
                Decision::Block("SteamGifts reports no contributor value"),
            ),
            (
                Cv::Full,
                true,
                Region::Global,
                Decision::Block("SteamGifts blocks games in a free promotion"),
            ),
            (
                Cv::Full,
                false,
                Region::Unknown,
                Decision::Block("key region is unknown"),
            ),
            (Cv::Unknown, false, Region::Global, Decision::Wait),
        ] {
            assert_eq!(decision(&key(region), cv, free), expected);
        }
    }

    #[test]
    fn restricted_creation_sends_only_allowed_countries_and_safe_defaults() {
        let ids = vec![("KR".into(), "41".into()), ("JP".into(), "82".into())];
        let form = creation_form(
            &key(Region::Allowed(vec!["KR".into(), "JP".into()])),
            Cv::Full,
            false,
            "token",
            &ids,
            0,
        )
        .unwrap()
        .unwrap();
        let get = |name| {
            form.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("region_restricted"), Some("1"));
        assert_eq!(get("country_item_string"), Some("41 82"));
        assert_eq!(get("type"), Some("key"));
        assert_eq!(get("copies"), Some("1"));
        assert_eq!(get("contributor_level"), Some("0"));
        assert_eq!(get("who_can_enter"), Some("everyone"));
        assert!(creation_form(&key(Region::Unknown), Cv::Full, false, "token", &ids, 0).is_err());
        assert!(creation_form(&key(Region::Global), Cv::NoValue, false, "token", &ids, 0).is_err());
        assert!(
            creation_form(
                &key(Region::Allowed(vec!["ZZ".into()])),
                Cv::Full,
                false,
                "token",
                &ids,
                0
            )
            .is_err()
        );
    }

    #[test]
    fn runner_jobs_never_expose_the_key_during_cv_preparation_and_require_explicit_opt_in() {
        let dir = std::env::temp_dir().join(format!("stash-jobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        let mut stash = Stash::load(&path).unwrap();
        stash.keys.insert("hash".into(), key(Region::Global));
        let mut state = crate::State::default();
        watch(
            &mut stash,
            &mut state.offers,
            &dir,
            None,
            RECHECK_SECS + 10,
            false,
        )
        .unwrap();
        let jobs: RunnerJobs =
            serde_json::from_str(&std::fs::read_to_string(dir.join(JOBS_FILE)).unwrap()).unwrap();
        assert!(jobs.jobs.is_empty());
        assert!(matches!(
            stash.keys["hash"].state,
            StashState::Blocked { .. }
        ));
        watch(
            &mut stash,
            &mut state.offers,
            &dir,
            None,
            10 + 2 * RECHECK_SECS,
            true,
        )
        .unwrap();
        let raw = std::fs::read_to_string(dir.join(JOBS_FILE)).unwrap();
        assert!(!raw.contains("Q7RZK-4M2PX-9WBTD"));
        let jobs: RunnerJobs = serde_json::from_str(&raw).unwrap();
        assert_eq!(jobs.jobs.len(), 1);
        assert_eq!(jobs.jobs[0].action, JobAction::Prepare);
        assert!(jobs.jobs[0].key.is_none());
        std::fs::write(
            dir.join(RESULTS_FILE),
            r#"[{"id":"hash","action":"prepare","ok":true,"cv":"full","free_promotion":false}]"#,
        )
        .unwrap();
        watch(
            &mut stash,
            &mut state.offers,
            &dir,
            None,
            20 + 3 * RECHECK_SECS,
            true,
        )
        .unwrap();
        assert_eq!(stash.keys["hash"].cv, Cv::Full);
        assert_eq!(stash.keys["hash"].job, Some(JobAction::Create));
        let raw = std::fs::read_to_string(dir.join(JOBS_FILE)).unwrap();
        assert!(raw.contains("Q7RZK-4M2PX-9WBTD"));
        let jobs: RunnerJobs = serde_json::from_str(&raw).unwrap();
        assert_eq!(jobs.jobs[0].action, JobAction::Create);
        assert_eq!(jobs.jobs[0].region, Region::Global);
        std::fs::write(dir.join(RESULTS_FILE), r#"[{"id":"hash","action":"create","attempt":1,"ok":true,"url":"https://www.steamgifts.com/giveaway/Xc5Rt/half-life-2"}]"#).unwrap();
        watch(
            &mut stash,
            &mut state.offers,
            &dir,
            None,
            30 + 3 * RECHECK_SECS,
            true,
        )
        .unwrap();
        assert!(matches!(
            stash.keys["hash"].state,
            StashState::Created { .. }
        ));
        let jobs: RunnerJobs =
            serde_json::from_str(&std::fs::read_to_string(dir.join(JOBS_FILE)).unwrap()).unwrap();
        assert!(jobs.jobs.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn package_details_response_supplies_apps_but_no_unproven_region() {
        let response = br#"{"469":{"success":true,"data":{"name":"The Orange Box","page_content":"<p>The Orange Box is a bundle that includes five titles from Valve: Half-Life 2; Half-Life 2:Episode 1; Half-Life 2: Episode Two; Team Fortress 2, the sequel to the game where two teams compete in relentless action. Play the game that won over 35 Game of the Year awards.</p><p>\/p>","page_image":"https:\/\/shared.akamai.steamstatic.com\/store_item_assets\/steam\/subs\/469\/header.jpg?t=1731708472","header_image":"https:\/\/shared.akamai.steamstatic.com\/store_item_assets\/steam\/subs\/469\/header_ratio.jpg?t=1731708472","small_logo":"https:\/\/shared.akamai.steamstatic.com\/store_item_assets\/steam\/subs\/469\/capsule_231x87.jpg?t=1731708472","apps":[{"id":220,"name":"Half-Life 2"},{"id":320,"name":"Half-Life 2: Deathmatch"},{"id":380,"name":"Half-Life 2: Episode One"},{"id":420,"name":"Half-Life 2: Episode Two"},{"id":340,"name":"Half-Life 2: Lost Coast"},{"id":400,"name":"Portal"},{"id":440,"name":"Team Fortress 2"}],"price":{"currency":"KRW","initial":2250000,"final":2250000,"discount_percent":0,"individual":2200000},"platforms":{"windows":true,"mac":false,"linux":true},"controller":{"full_gamepad":false},"release_date":{"coming_soon":false,"date":""}}}}"#;
        let (apps, region) = parse_package_info(response).unwrap();
        assert_eq!(apps, [220, 320, 340, 380, 400, 420, 440]);
        assert_eq!(region, Region::Unknown);
        assert!(parse_package_info(br#"{"113572":{"success":false}}"#).is_err());
    }

    #[test]
    fn unsupported_pics_country_blocklist_is_rejected_instead_of_made_global() {
        let mut pics = vec![1, b'e', b'x', b't', b'e', b'n', b'd', b'e', b'd', 0, 1];
        for (name, value) in [
            ("PurchaseRestrictedCountries", "KR JP"),
            ("AllowPurchaseFromRestrictedCountries", "0"),
        ] {
            pics.extend_from_slice(name.as_bytes());
            pics.push(0);
            pics.push(2);
            pics.extend_from_slice(value.as_bytes());
            pics.push(0);
        }
        pics.extend([0, 0]);
        assert!(parse_package_info(&pics).is_err());
    }

    #[test]
    fn region_allowlists_never_become_global_and_empty_allowlists_fail_closed() {
        let restricted = key(Region::Allowed(vec!["KR".into(), "JP".into()]));
        let form = creation_form(
            &restricted,
            Cv::Full,
            false,
            "token",
            &[("KR".into(), "41".into()), ("JP".into(), "82".into())],
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            form.iter()
                .find(|(name, _)| *name == "region_restricted")
                .map(|(_, value)| value.as_str()),
            Some("1")
        );
        assert_eq!(
            form.iter()
                .find(|(name, _)| *name == "country_item_string")
                .map(|(_, value)| value.as_str()),
            Some("41 82")
        );
        assert!(matches!(
            decision(&key(Region::Allowed(vec![])), Cv::Full, false),
            Decision::Block(_)
        ));
        assert!(
            creation_form(
                &key(Region::Allowed(vec![])),
                Cv::Full,
                false,
                "token",
                &[],
                0
            )
            .is_err()
        );
    }

    fn watch_fixture(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("stash-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn result_jobs(dir: &Path) -> Vec<serde_json::Value> {
        serde_json::from_str::<RunnerJobs>(&std::fs::read_to_string(dir.join(JOBS_FILE)).unwrap())
            .unwrap()
            .jobs
            .into_iter()
            .map(|job| serde_json::to_value(job).unwrap())
            .collect()
    }

    #[test]
    fn persisted_global_region_from_the_old_parser_fails_closed_on_reload() {
        let dir = watch_fixture("persisted-region");
        std::fs::write(dir.join(FILE), r#"{"hash":{"key":"Q7RZK-4M2PX-9WBTD","package_ids":[113572],"app_ids":[440],"name":"Conclusion","source":"Keylol","source_url":"https://keylol.com/t9-1-1","stashed_at":1,"region":"Global","cv":"full","state":"waiting"}}"#).unwrap();
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut offers = Vec::new();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, true).unwrap();
        assert_eq!(stash.keys["hash"].region, Region::Unknown);
        assert!(result_jobs(&dir).is_empty());
        assert!(matches!(
            stash.keys["hash"].state,
            StashState::Blocked { .. }
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn incomplete_or_failed_prepare_results_never_authorize_creation() {
        for (name, result) in [
            (
                "failed",
                r#"[{"id":"hash","action":"prepare","ok":false,"error":"secret token Q7RZK-4M2PX-9WBTD"}]"#,
            ),
            (
                "missing-ok",
                r#"[{"id":"hash","action":"prepare","cv":"full","free_promotion":false}]"#,
            ),
            (
                "missing-cv",
                r#"[{"id":"hash","action":"prepare","ok":true,"free_promotion":false}]"#,
            ),
            (
                "missing-promotion",
                r#"[{"id":"hash","action":"prepare","ok":true,"cv":"full"}]"#,
            ),
        ] {
            let dir = watch_fixture(name);
            let mut stash = Stash::load(&dir.join(FILE)).unwrap();
            stash.keys.insert("hash".into(), key(Region::Global));
            let mut offers = Vec::new();
            watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, true).unwrap();
            std::fs::write(dir.join(RESULTS_FILE), result).unwrap();
            watch(
                &mut stash,
                &mut offers,
                &dir,
                None,
                2 * RECHECK_SECS + 1,
                true,
            )
            .unwrap();
            assert!(
                result_jobs(&dir)
                    .iter()
                    .all(|job| job["action"] != "create"),
                "{name}"
            );
            assert_eq!(stash.keys["hash"].cv, Cv::Unknown, "{name}");
            assert_ne!(stash.keys["hash"].job, Some(JobAction::Create), "{name}");
            let public = serde_json::to_string(&offers).unwrap();
            assert!(!public.contains("Q7RZK-4M2PX-9WBTD"), "{name}");
            assert!(!public.contains("secret token"), "{name}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn disabling_creation_cancels_queued_jobs_without_writing_the_key() {
        let dir = watch_fixture("disable");
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut stashed = key(Region::Global);
        stashed.cv = Cv::Full;
        stashed.job = Some(JobAction::Create);
        stash.keys.insert("hash".into(), stashed);
        let mut offers = Vec::new();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, false).unwrap();
        assert!(result_jobs(&dir).is_empty());
        assert_eq!(stash.keys["hash"].job, None);
        assert!(
            !std::fs::read_to_string(dir.join(JOBS_FILE))
                .unwrap()
                .contains("Q7RZK-4M2PX-9WBTD")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unconfirmed_creation_stays_indeterminate_and_requires_reconciliation() {
        let dir = watch_fixture("reconcile");
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut stashed = key(Region::Global);
        stashed.cv = Cv::Full;
        stashed.state = StashState::Creating;
        stashed.job = Some(JobAction::Create);
        stashed.create_attempt = 1;
        stash.keys.insert("hash".into(), stashed);
        let mut offers = Vec::new();
        std::fs::write(dir.join(RESULTS_FILE), r#"[{"id":"hash","action":"create","attempt":1,"ok":false,"error":"token Q7RZK-4M2PX-9WBTD xsrf=secret"}]"#).unwrap();
        for now in [RECHECK_SECS + 1, 2 * RECHECK_SECS + 1] {
            watch(&mut stash, &mut offers, &dir, None, now, true).unwrap();
        }
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(FILE)).unwrap()).unwrap();
        assert_eq!(saved["hash"]["state"], "creating");
        assert_eq!(saved["hash"]["job"], "reconcile");
        let jobs = result_jobs(&dir);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["action"], "reconcile");
        assert!(jobs[0]["key"].is_null());
        let public = serde_json::to_string(&offers).unwrap();
        assert!(!public.contains("Q7RZK-4M2PX-9WBTD"));
        assert!(!public.contains("xsrf=secret"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn runner_error_text_never_reaches_public_state() {
        let dir = watch_fixture("sanitized-error");
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut stashed = key(Region::Global);
        stashed.cv = Cv::Full;
        stashed.state = StashState::Creating;
        stashed.job = Some(JobAction::Create);
        stashed.create_attempt = 1;
        stashed.checked_at = RECHECK_SECS + 1;
        stash.keys.insert("hash".into(), stashed);
        let mut offers = Vec::new();
        std::fs::write(dir.join(RESULTS_FILE), r#"[{"id":"hash","action":"create","attempt":1,"ok":false,"error":"xsrf=secret token Q7RZK-4M2PX-9WBTD"}]"#).unwrap();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, true).unwrap();
        let public = serde_json::to_string(&offers).unwrap();
        assert!(!public.contains("xsrf=secret"));
        assert!(!public.contains("Q7RZK-4M2PX-9WBTD"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restarting_after_dispatch_never_resends_an_unconfirmed_key_job() {
        let dir = watch_fixture("restart");
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut stashed = key(Region::Global);
        stashed.cv = Cv::Full;
        stashed.state = StashState::Creating;
        stashed.job = Some(JobAction::Create);
        stashed.create_attempt = 1;
        stash.keys.insert("hash".into(), stashed);
        let mut offers = Vec::new();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, true).unwrap();
        let jobs = result_jobs(&dir);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["action"], "reconcile");
        assert!(jobs[0]["key"].is_null());
        assert!(
            !std::fs::read_to_string(dir.join(JOBS_FILE))
                .unwrap()
                .contains("Q7RZK-4M2PX-9WBTD")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_an_explicit_reconciliation_allows_a_new_creation_attempt() {
        let dir = watch_fixture("retry-attempt");
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut stashed = key(Region::Global);
        stashed.cv = Cv::Full;
        stashed.state = StashState::Creating;
        stashed.job = Some(JobAction::Create);
        stashed.create_attempt = 1;
        stash.keys.insert("hash".into(), stashed);
        let mut offers = Vec::new();
        std::fs::write(
            dir.join(RESULTS_FILE),
            r#"[{"id":"hash","action":"create","attempt":1,"ok":false}]"#,
        )
        .unwrap();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, true).unwrap();
        std::fs::write(dir.join(RESULTS_FILE), r#"[{"id":"hash","action":"create","attempt":1,"ok":false},{"id":"hash","action":"reconcile","attempt":1,"ok":true,"outcome":"not_created"}]"#).unwrap();
        watch(
            &mut stash,
            &mut offers,
            &dir,
            None,
            2 * RECHECK_SECS + 1,
            true,
        )
        .unwrap();
        let jobs = result_jobs(&dir);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["action"], "create");
        assert_eq!(jobs[0]["attempt"], 2);
        watch(
            &mut stash,
            &mut offers,
            &dir,
            None,
            3 * RECHECK_SECS + 1,
            true,
        )
        .unwrap();
        let jobs = result_jobs(&dir);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["action"], "reconcile");
        assert_eq!(jobs[0]["attempt"], 2);
        assert!(jobs[0]["key"].is_null());
        assert_eq!(stash.keys["hash"].state, StashState::Creating);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unconfirmed_create_response_is_not_accepted_as_a_giveaway_url() {
        let dir = watch_fixture("url");
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut stashed = key(Region::Global);
        stashed.cv = Cv::Full;
        stashed.state = StashState::Creating;
        stashed.job = Some(JobAction::Create);
        stashed.create_attempt = 1;
        stash.keys.insert("hash".into(), stashed);
        let mut offers = Vec::new();
        std::fs::write(dir.join(RESULTS_FILE), r#"[{"id":"hash","action":"create","attempt":1,"ok":true,"url":"https://www.steamgifts.com/giveaway/abc/game?token=secret"}]"#).unwrap();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, true).unwrap();
        assert_eq!(stash.keys["hash"].state, StashState::Creating);
        assert_eq!(
            serde_json::to_value(stash.keys["hash"].job).unwrap(),
            "reconcile"
        );
        assert!(
            !serde_json::to_string(&offers)
                .unwrap()
                .contains("token=secret")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn withdrawing_removes_a_key_bearing_job_file_and_tolerates_none() {
        let dir = watch_fixture("withdraw");
        std::fs::write(dir.join(JOBS_FILE), r#"{"version":2,"jobs":[{"id":"hash","action":"create","attempt":1,"key":"Q7RZK-4M2PX-9WBTD"}]}"#).unwrap();
        withdraw_jobs(&dir).unwrap();
        assert!(!dir.join(JOBS_FILE).exists());
        withdraw_jobs(&dir).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_giveaway_url_is_accepted_only_in_steamgifts_own_shape() {
        assert!(
            confirmed_giveaway_url("https://www.steamgifts.com/giveaway/Xc5Rt/half-life-2")
                .is_some()
        );
        for refused in [
            // Key-shaped text in the title slug, in either case.
            "https://www.steamgifts.com/giveaway/Xc5Rt/q7rzk-4m2px-9wbtd",
            "https://www.steamgifts.com/giveaway/Xc5Rt/Q7RZK-4M2PX-9WBTD",
            "https://www.steamgifts.com/giveaway/Q7RZK-4M2PX-9WBTD/game",
            "https://www.steamgifts.com/giveaway/abc/game",
            "https://www.steamgifts.com/giveaway/Xc5Rt/game?token=secret",
        ] {
            assert_eq!(confirmed_giveaway_url(refused), None, "{refused}");
        }
    }

    #[test]
    fn steamgifts_dates_are_utc() {
        assert_eq!(format_unix(0), "1970-01-01T00:00");
        assert_eq!(format_unix(1_767_225_600), "2026-01-01T00:00");
    }
}
