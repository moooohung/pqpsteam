//! Owner-only keys Steam answered `AlreadyPurchased`, and their SteamGifts giveaway watcher.
//! Only the dedicated owner-key view carries these keys to avr. `Offer` metadata stays masked.
//! Regions are accepted only from recorded Steam package evidence.

use crate::owner_keys::{GiveawayReason, Kind, OwnerKey};
use crate::{Asf, Offer, Status, key_id, mask, plain};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const FILE: &str = "stashed-keys.json";
pub const JOBS_FILE: &str = "steamgifts-key-jobs.json";
pub const RESULTS_FILE: &str = "steamgifts-key-results.json";
pub const RUNNER_DIR: &str = "/var/lib/pqpsteam-steamgifts-key-jobs";

pub fn jobs_path(dir: impl AsRef<Path>) -> PathBuf {
    dir.as_ref().join("jobs").join(JOBS_FILE)
}

pub fn results_path(dir: impl AsRef<Path>) -> PathBuf {
    dir.as_ref().join("results").join(RESULTS_FILE)
}
const RECHECK_SECS: u64 = 24 * 3600;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Region {
    Unknown,
    Global,
    Allowed(Vec<String>),
    Denied(Vec<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RegionSource {
    /// Older builds derived regions from purchase restrictions; such evidence is never trusted.
    #[allow(dead_code)]
    Pics,
    PicsRunCountries,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RegionEvidence {
    package_id: u32,
    source: RegionSource,
    raw_codes: Vec<String>,
    read_at: u64,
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
            Self::Denied(countries) => format!("all except {}", countries.join(",")),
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
    #[serde(default)]
    owner_requested: bool,
    /// The owner marked this key used while its creation outcome was unknown: it only waits for
    /// reconciliation and never gets another Prepare or Create.
    #[serde(default)]
    owner_used: bool,
}

impl Default for StashState {
    fn default() -> Self {
        Self::Waiting
    }
}

#[derive(Serialize, Deserialize)]
struct StashDocument {
    keys: BTreeMap<String, StashedKey>,
    #[serde(default)]
    region_evidence: BTreeMap<String, RegionEvidence>,
}

#[derive(Serialize)]
struct StashDocumentRef<'a> {
    keys: &'a BTreeMap<String, StashedKey>,
    region_evidence: &'a BTreeMap<String, RegionEvidence>,
}

#[derive(Default)]
pub struct Stash {
    keys: BTreeMap<String, StashedKey>,
    region_evidence: BTreeMap<String, RegionEvidence>,
    path: PathBuf,
}

impl Stash {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let (mut keys, mut region_evidence) = if raw.is_empty() {
            (BTreeMap::new(), BTreeMap::new())
        } else if let Ok(document) = serde_json::from_str::<StashDocument>(&raw) {
            (document.keys, document.region_evidence)
        } else {
            (
                serde_json::from_str(&raw)
                    .with_context(|| format!("parsing {}", path.display()))?,
                BTreeMap::new(),
            )
        };
        // Older builds stored regions without evidence or from purchase restrictions: those keys
        // are inspected again on the next watch.
        region_evidence.retain(|hash, evidence| {
            keys.contains_key(hash) && evidence.source == RegionSource::PicsRunCountries
        });
        for (hash, key) in &mut keys {
            if key.region != Region::Unknown && !region_evidence.contains_key(hash) {
                key.region = Region::Unknown;
                key.checked_at = 0;
            }
        }
        Ok(Self {
            keys,
            region_evidence,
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
            .write_all(&serde_json::to_vec(&StashDocumentRef {
                keys: &self.keys,
                region_evidence: &self.region_evidence,
            })?)?;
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
            owner_requested: false,
            owner_used: false,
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

    pub fn keys_ids_for_used(&self, ids: &BTreeSet<String>) -> BTreeSet<String> {
        self.keys
            .keys()
            .filter(|hash| ids.contains(&format!("key-stash:{hash}")))
            .cloned()
            .collect()
    }

    pub fn has(&self, hash: &str) -> bool {
        self.keys.contains_key(hash)
    }

    /// Removes every key in `hashes` and withdraws its jobs. A key whose creation outcome is still
    /// unknown stays, with a Reconcile job, until a confirmed result settles it.
    pub fn apply_owner_used(&mut self, hashes: &BTreeSet<String>, dir: &Path) -> Result<()> {
        if !hashes.iter().any(|hash| self.keys.contains_key(hash)) {
            return Ok(());
        }
        let results = runner_results(dir)?;
        let jobs_path = jobs_path(&dir);
        let mut jobs: RunnerJobs = match std::fs::read_to_string(&jobs_path) {
            Ok(raw) => serde_json::from_str(&raw).context("parsing SteamGifts key jobs")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => RunnerJobs::default(),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", jobs_path.display()));
            }
        };
        let mut unsettled = BTreeSet::new();
        for hash in hashes {
            let Some(key) = self.keys.get_mut(hash) else {
                continue;
            };
            if key.state == StashState::Creating {
                key.owner_used = true;
                key.job = Some(JobAction::Reconcile);
                if let Some(result) = results.iter().find(|result| {
                    result.id == *hash
                        && result.action == JobAction::Reconcile
                        && result.attempt.unwrap_or(0) == key.create_attempt
                }) {
                    apply_result(key, result);
                }
                if key.state == StashState::Creating {
                    unsettled.insert(hash.clone());
                }
            }
        }
        jobs.version = 2;
        jobs.jobs.retain(|job| !hashes.contains(&job.id));
        for hash in &unsettled {
            let key = &self.keys[hash];
            jobs.jobs.push(RunnerJob {
                id: hash.clone(),
                action: JobAction::Reconcile,
                attempt: key.create_attempt,
                app_id: key.app_ids.first().copied(),
                name: key.name.clone(),
                region: key.region.clone(),
                key: None,
            });
        }
        save_runner_json(&jobs_path, &jobs)?;
        self.keys
            .retain(|hash, _| !hashes.contains(hash) || unsettled.contains(hash));
        self.region_evidence
            .retain(|hash, _| self.keys.contains_key(hash));
        self.save()?;
        Ok(())
    }

    pub fn request_giveaways(&mut self, ids: &BTreeSet<String>) -> Result<()> {
        let mut changed = false;
        for (hash, key) in &mut self.keys {
            if ids.contains(&format!("key-stash:{hash}")) && !key.owner_requested {
                key.owner_requested = true;
                changed = true;
            }
        }
        if changed {
            self.save()?;
        }
        Ok(())
    }

    pub fn owner_keys(&self) -> Vec<OwnerKey> {
        self.keys
            .iter()
            .map(|(hash, key)| {
                let (state, reason, url, manual_allowed) = match &key.state {
                    StashState::Waiting if key.job == Some(JobAction::Prepare) => (
                        crate::owner_keys::GiveawayState::Queued, None, None, false,
                    ),
                    StashState::Waiting => match decision(key, key.cv, key.free_promotion) {
                        Decision::Create if key.job.is_none() => (
                            crate::owner_keys::GiveawayState::Waiting, None, None, true,
                        ),
                        Decision::Create => (
                            crate::owner_keys::GiveawayState::Queued, None, None, false,
                        ),
                        Decision::Wait => (
                            crate::owner_keys::GiveawayState::Waiting, None, None,
                            key.job.is_none() && key.cv == Cv::Unknown && !key.app_ids.is_empty()
                                && self.region_evidence.contains_key(hash)
                                && (matches!(key.region, Region::Global)
                                    || matches!(&key.region, Region::Allowed(codes) if !codes.is_empty())),
                        ),
                        Decision::Block(reason) => {
                            let code = GiveawayReason::from_decision_text(reason);
                            if code.is_none() {
                                eprintln!("unknown SteamGifts decision reason for {}", key_id(&key.key));
                            }
                            (crate::owner_keys::GiveawayState::Blocked, code, None, false)
                        }
                    },
                    StashState::Creating => (crate::owner_keys::GiveawayState::Creating, None, None, false),
                    StashState::Created { url } => (crate::owner_keys::GiveawayState::Created, None, Some(url.clone()), false),
                    StashState::Blocked { reason } => {
                        let code = GiveawayReason::from_decision_text(reason);
                        if code.is_none() {
                            eprintln!("unknown SteamGifts blocked reason for {}", key_id(&key.key));
                        }
                        (crate::owner_keys::GiveawayState::Blocked, code, None, false)
                    }
                };
                OwnerKey {
                    id: format!("key-stash:{}", key_id(&key.key)),
                    key: key.key.clone(),
                    title: key.name.clone(),
                    site: key.source.clone(),
                    source_url: key.source_url.clone(),
                    kind: Kind::SteamAlreadyOwned,
                    stashed_at: key.stashed_at,
                    giveaway: crate::owner_keys::Giveaway { state, reason, url, manual_allowed },
                }
            })
            .collect()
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
    if doc.get("Success").and_then(|value| value.as_bool()) == Some(true) {
        return parse_pics_package_info(&doc, None);
    }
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
    Ok((apps, Region::Unknown))
}

fn validate_kv_children(children: &[serde_json::Value]) -> Result<()> {
    for child in children {
        let child = child
            .as_object()
            .context("Steam returned a malformed key-value node")?;
        if child
            .get("Name")
            .and_then(|name| name.as_str())
            .is_none_or(str::is_empty)
        {
            bail!("Steam returned a key-value node without a name");
        }
        let nested = child
            .get("Children")
            .and_then(|children| children.as_array())
            .context("Steam returned malformed key-value children")?;
        validate_kv_children(nested)?;
    }
    Ok(())
}

fn validate_kv_tree(node: &serde_json::Value) -> Result<()> {
    let children = node
        .get("Children")
        .and_then(|children| children.as_array())
        .context("Steam returned malformed key-value children")?;
    validate_kv_children(children)
}

fn kv_child<'a>(node: &'a serde_json::Value, name: &str) -> Result<Option<&'a serde_json::Value>> {
    let mut children = node
        .get("Children")
        .and_then(|children| children.as_array())
        .into_iter()
        .flatten()
        .filter(|child| child.get("Name").and_then(|value| value.as_str()) == Some(name));
    let child = children.next();
    if children.next().is_some() {
        bail!("Steam returned duplicate {name} key-value nodes");
    }
    Ok(child)
}

fn kv_container<'a>(node: &'a serde_json::Value, name: &str) -> Result<&'a serde_json::Value> {
    let child = kv_child(node, name)?.with_context(|| format!("Steam returned no {name} nodes"))?;
    if !child.get("Value").is_some_and(serde_json::Value::is_null) {
        bail!("Steam returned a scalar {name} node where a block belongs");
    }
    Ok(child)
}

fn kv_children<'a>(node: &'a serde_json::Value, name: &str) -> Result<&'a [serde_json::Value]> {
    kv_container(node, name)?
        .get("Children")
        .and_then(|children| children.as_array())
        .map(Vec::as_slice)
        .with_context(|| format!("Steam returned malformed {name} key-value children"))
}

fn kv_value<'a>(node: &'a serde_json::Value, name: &str) -> Result<Option<&'a str>> {
    kv_child(node, name)?
        .map(|child| {
            child
                .get("Value")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .with_context(|| format!("Steam returned a non-string {name} value"))
        })
        .transpose()
}

fn country_codes(value: &str) -> Result<Vec<String>> {
    let codes = value
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>();
    const ISO_CODES: &str = "AD AE AF AG AI AL AM AO AQ AR AS AT AU AW AX AZ BA BB BD BE BF BG BH BI BJ BL BM BN BO BQ BR BS BT BV BW BY BZ CA CC CD CF CG CH CI CK CL CM CN CO CR CU CV CW CX CY CZ DE DJ DK DM DO DZ EC EE EG EH ER ES ET FI FJ FK FM FO FR GA GB GD GE GF GG GH GI GL GM GN GP GQ GR GS GT GU GW GY HK HM HN HR HT HU ID IE IL IM IN IO IQ IR IS IT JE JM JO JP KE KG KH KI KM KN KP KR KW KY KZ LA LB LC LI LK LR LS LT LU LV LY MA MC MD ME MF MG MH MK ML MM MN MO MP MQ MR MS MT MU MV MW MX MY MZ NA NC NE NF NG NI NL NO NP NR NU NZ OM PA PE PF PG PH PK PL PM PN PR PS PT PW PY QA RE RO RS RU RW SA SB SC SD SE SG SH SI SJ SK SL SM SN SO SR SS ST SV SX SY SZ TC TD TF TG TH TJ TK TL TM TN TO TR TT TV TW TZ UA UG UM US UY UZ VA VC VE VG VI VN VU WF WS YE YT ZA ZM ZW";
    if codes
        .iter()
        .any(|code| !ISO_CODES.split_whitespace().any(|known| known == code))
    {
        bail!("Steam returned an unknown or invalid country code list");
    }
    Ok(codes)
}

fn pics_packages(doc: &serde_json::Value) -> Result<Vec<(&str, &serde_json::Value)>> {
    let results = doc
        .get("Result")
        .and_then(|result| result.as_array())
        .context("Steam returned no PICS result")?;
    if results.len() != 1 {
        bail!("Steam returned incomplete or ambiguous PICS package data");
    }
    let result = &results[0];
    if result
        .get("ResponsePending")
        .and_then(|value| value.as_bool())
        != Some(false)
        || result
            .get("UnknownPackages")
            .and_then(|value| value.as_array())
            .is_none_or(|unknown| !unknown.is_empty())
    {
        bail!("Steam returned incomplete PICS package data");
    }
    let packages = result
        .get("Packages")
        .and_then(|packages| packages.as_object())
        .context("Steam returned no PICS packages")?;
    Ok(packages
        .iter()
        .map(|(id, package)| (id.as_str(), package))
        .collect())
}

fn pics_has_missing_token(doc: &serde_json::Value, package_id: u32) -> bool {
    pics_packages(doc).is_ok_and(|packages| {
        packages.len() == 1
            && packages[0].0.parse::<u32>().ok() == Some(package_id)
            && packages[0]
                .1
                .get("ID")
                .and_then(|value| value.as_u64())
                .and_then(|id| u32::try_from(id).ok())
                == Some(package_id)
            && packages[0]
                .1
                .get("MissingToken")
                .and_then(|value| value.as_bool())
                == Some(true)
    })
}

fn parse_pics_package_info(
    doc: &serde_json::Value,
    requested_id: Option<u32>,
) -> Result<(Vec<u32>, Region)> {
    let packages = pics_packages(doc)?;
    if packages.len() != 1 {
        bail!("Steam returned incomplete or ambiguous PICS package data");
    }
    let (dictionary_id, package) = packages[0];
    let dictionary_id = dictionary_id
        .parse::<u32>()
        .context("Steam returned an invalid package dictionary id")?;
    let package_id = package
        .get("ID")
        .and_then(|value| value.as_u64())
        .and_then(|id| u32::try_from(id).ok())
        .context("Steam returned no package id")?;
    if dictionary_id != package_id || requested_id.is_some_and(|requested| requested != package_id)
    {
        bail!("Steam returned a mismatched package id");
    }
    if package
        .get("MissingToken")
        .and_then(|value| value.as_bool())
        != Some(false)
    {
        bail!("Steam package data requires an access token");
    }
    let root = package
        .get("KeyValues")
        .context("Steam returned no package key values")?;
    validate_kv_tree(root)?;
    // A failed binary KeyValues read keeps only a prefix; appitems is the last block Steam serializes,
    // after extended, so a closed appitems block means the activation fields were read in full.
    let last = root
        .get("Children")
        .and_then(|children| children.as_array())
        .and_then(|children| children.last());
    if last
        .and_then(|last| last.get("Name"))
        .and_then(|name| name.as_str())
        != Some("appitems")
        || !last
            .and_then(|last| last.get("Value"))
            .is_some_and(serde_json::Value::is_null)
    {
        bail!("Steam returned truncated package key values");
    }
    if kv_value(root, "packageid")?.and_then(|value| value.parse::<u32>().ok()) != Some(package_id)
    {
        bail!("Steam returned mismatched package key values");
    }
    let mut apps = kv_children(root, "appids")?
        .iter()
        .map(|child| {
            child
                .get("Value")
                .and_then(|value| value.as_str())
                .and_then(|value| value.parse::<u32>().ok())
                .context("Steam returned an invalid app id")
        })
        .collect::<Result<Vec<_>>>()?;
    if apps.is_empty() {
        bail!("Steam package data has no apps");
    }
    apps.sort_unstable();
    apps.dedup();
    let extended = kv_container(root, "extended")?;
    if kv_value(extended, "restrictedcountries")?.is_some_and(|value| !value.is_empty())
        || kv_value(extended, "onlyallowrestrictedcountries")?.is_some_and(|value| value != "0")
    {
        bail!("Steam package has unsupported legacy activation country gates");
    }
    if let Some(value) = kv_value(extended, "purchaserestrictedcountries")? {
        country_codes(value)?;
    }
    if let Some(allow) = kv_value(extended, "allowpurchasefromrestrictedcountries")?
        && !matches!(allow, "0" | "1")
    {
        bail!("Steam purchase restrictions have an invalid allow/deny mode");
    }
    let allowed = kv_value(extended, "onlyallowrunincountries")?;
    if kv_value(extended, "prohibitrunincountries")?.is_some()
        || kv_value(extended, "allowrunincountries")?.is_some()
        || kv_value(extended, "onlyallowincountries")?.is_some()
    {
        bail!("Steam activation country fields need manual review");
    }
    let region = match allowed {
        None => Region::Global,
        Some(value) => Region::Allowed(country_codes(value)?),
    };
    let known = [
        "purchaserestrictedcountries",
        "allowpurchasefromrestrictedcountries",
        "onlyallowrunincountries",
        "prohibitrunincountries",
        "allowrunincountries",
        "onlyallowincountries",
        "restrictedcountries",
        "onlyallowrestrictedcountries",
    ];
    for child in extended
        .get("Children")
        .and_then(|children| children.as_array())
        .context("Steam returned malformed extended children")?
    {
        let name = child
            .get("Name")
            .and_then(|name| name.as_str())
            .context("Steam returned an unnamed package field")?;
        if name.contains("countr") && !known.contains(&name) {
            bail!("Steam package has an unsupported activation country field");
        }
    }
    Ok((apps, region))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Create,
    Wait,
    Block(&'static str),
}

fn decision(key: &StashedKey, cv: Cv, free_promotion: bool) -> Decision {
    if key.app_ids.len() > 1 {
        Decision::Block("key package contains more than one app")
    } else if free_promotion {
        Decision::Block("SteamGifts blocks games in a free promotion")
    } else if cv == Cv::NoValue {
        Decision::Block("SteamGifts reports no contributor value")
    } else if matches!(key.region, Region::Denied(_)) {
        Decision::Block("key has an unsupported activation deny-list")
    } else if matches!(key.region, Region::Allowed(ref codes) if codes.is_empty()) {
        Decision::Block("key has an empty region allowlist")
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
            Region::Denied(_) => Decision::Block("key has an unsupported activation deny-list"),
        }
    }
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

fn save_runner_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o640);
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
                && let Some(cv) = result.cv
            {
                match result.free_promotion {
                    Some(free_promotion) => {
                        key.cv = cv;
                        key.free_promotion = free_promotion;
                        key.job = None;
                    }
                    // No contributor value blocks the key whatever the promotion state.
                    None if cv == Cv::NoValue => {
                        key.cv = cv;
                        key.job = None;
                    }
                    None => {
                        key.state = StashState::Waiting;
                        key.job = Some(JobAction::Prepare);
                    }
                }
            } else if result.ok == Some(true) {
                key.state = StashState::Waiting;
                key.job = Some(JobAction::Prepare);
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
            if matches!(key.state, StashState::Created { .. }) {
                key.owner_requested = false;
            }
            key.job = (key.state == StashState::Creating).then_some(JobAction::Reconcile);
        }
        JobAction::Reconcile => {
            if result.ok == Some(true) {
                match result.outcome {
                    Some(Reconciliation::Created) => {
                        if let Some(url) = result.url.as_deref().and_then(confirmed_giveaway_url) {
                            key.state = StashState::Created { url };
                            key.job = None;
                            key.owner_requested = false;
                        }
                    }
                    Some(Reconciliation::NotCreated) => {
                        key.state = StashState::Waiting;
                        key.job = None;
                        key.owner_requested = false;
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

/// Moves the pre-handoff files once. An outstanding Create becomes Reconcile, so deployment never
/// repeats a key submission. The old files remain as 0600 audit copies in the state directory: the
/// runner owns `results/`, and every outstanding job is asked again, so no old result is needed.
pub fn migrate_legacy_jobs(state_dir: &Path, runner_dir: &Path) -> Result<bool> {
    let old_jobs = state_dir.join(JOBS_FILE);
    let old_results = state_dir.join(RESULTS_FILE);
    if !old_jobs.exists() {
        return Ok(false);
    }
    let results_archive = state_dir.join("steamgifts-key-results.migrated.json");
    if jobs_path(runner_dir).exists()
        || results_path(runner_dir).exists()
        || state_dir.join("steamgifts-key-jobs.migrated.json").exists()
        || results_archive.exists()
    {
        bail!("both legacy and dedicated SteamGifts key-job files exist; migrate them manually");
    }
    let raw = std::fs::read(&old_jobs).context("reading legacy SteamGifts key jobs")?;
    let mut jobs: RunnerJobs =
        serde_json::from_slice(&raw).context("parsing legacy SteamGifts key jobs")?;
    if jobs.version != 2 {
        bail!("unsupported legacy SteamGifts key job version");
    }
    for job in &mut jobs.jobs {
        if job.action == JobAction::Create {
            job.action = JobAction::Reconcile;
            job.key = None;
        }
    }
    std::fs::create_dir_all(jobs_path(runner_dir).parent().unwrap())?;
    save_runner_json(&jobs_path(runner_dir), &jobs)?;
    let archive = state_dir.join("steamgifts-key-jobs.migrated.json");
    std::fs::rename(&old_jobs, &archive)?;
    let mut archives = vec![archive];
    if old_results.exists() {
        std::fs::rename(&old_results, &results_archive)?;
        archives.push(results_archive);
    }
    #[cfg(unix)]
    for archive in archives {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(true)
}

/// Removes every job the runner could still pick up, key-bearing ones included.
pub fn withdraw_jobs(dir: &Path) -> Result<()> {
    match std::fs::remove_file(jobs_path(&dir)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", jobs_path(&dir).display()))
        }
        _ => Ok(()),
    }
}

fn runner_results(dir: &Path) -> Result<Vec<RunnerResult>> {
    match std::fs::read_to_string(results_path(&dir)) {
        Ok(raw) => serde_json::from_str(&raw).context("parsing SteamGifts key job results"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", results_path(&dir).display())),
    }
}

/// pqpsteam decides eligibility. The taskbot browser checks SteamGifts' own CV data and fills
/// SteamGifts' form because the server's direct request is challenged by Cloudflare.
pub fn watch(
    stash: &mut Stash,
    offers: &mut Vec<Offer>,
    dir: &Path,
    asf: Option<&Asf>,
    now: u64,
    allow_creation: bool,
) -> Result<()> {
    let results = runner_results(dir)?;
    let mut create_dispatched = false;
    let ids: Vec<String> = stash.keys.keys().cloned().collect();
    for hash in ids {
        let key = stash.keys.get_mut(&hash).expect("listed above");
        let creation_allowed = (allow_creation || key.owner_requested) && !key.owner_used;
        if !creation_allowed
            && key.job == Some(JobAction::Create)
            && key.state != StashState::Creating
        {
            key.job = None;
            key.state = StashState::Waiting;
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
        if key.region == Region::Unknown && !key.package_ids.is_empty() {
            if let Some(asf) = asf {
                match inspect_package(asf, key.package_ids[0], now) {
                    Ok((apps, region, evidence)) => {
                        key.app_ids = apps;
                        key.region = region;
                        stash.region_evidence.insert(hash.clone(), evidence);
                    }
                    Err(_) => {
                        key.region = Region::Unknown;
                        stash.region_evidence.insert(
                            hash.clone(),
                            RegionEvidence {
                                package_id: key.package_ids[0],
                                source: RegionSource::PicsRunCountries,
                                raw_codes: Vec::new(),
                                read_at: now,
                            },
                        );
                    }
                }
            }
        }
        let choice = if creation_allowed {
            decision(key, key.cv, key.free_promotion)
        } else {
            Decision::Wait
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
                if creation_allowed
                    && key.cv == Cv::Unknown
                    && key.app_ids.len() == 1
                    && !matches!(key.region, Region::Unknown | Region::Denied(_))
                    && !matches!(&key.region, Region::Allowed(codes) if codes.is_empty()) =>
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
    save_runner_json(&jobs_path(&dir), &jobs)?;
    stash.save()?;
    stash.sync_public(offers);
    Ok(())
}

fn inspect_package(
    asf: &Asf,
    package_id: u32,
    now: u64,
) -> Result<(Vec<u32>, Region, RegionEvidence)> {
    let mut response = asf.package_product_info(package_id, false)?;
    if pics_has_missing_token(&response, package_id) {
        response = asf.package_product_info(package_id, true)?;
    }
    let (apps, region) = parse_pics_package_info(&response, Some(package_id))?;
    let raw_codes = match &region {
        Region::Global => Vec::new(),
        Region::Allowed(codes) | Region::Denied(codes) => codes.clone(),
        Region::Unknown => unreachable!("parsed package region is known"),
    };
    Ok((
        apps,
        region,
        RegionEvidence {
            package_id,
            source: RegionSource::PicsRunCountries,
            raw_codes,
            read_at: now,
        },
    ))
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
            owner_requested: false,
            owner_used: false,
        }
    }

    fn asf_for(
        package_id: u32,
        token_answer: &'static str,
    ) -> (Asf, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let missing =
            String::from_utf8_lossy(include_bytes!("../testdata/pqpsteam-pics-821665.json"))
                .into_owned();
        let (base, requests) = crate::fake_http::serve(move |_, target, _| {
            let body = if target.contains("/Api/ActivationToken/") {
                token_answer
            } else if target.contains(&format!("packageIDs={package_id}")) {
                &missing
            } else {
                "{}"
            };
            (200, body.into())
        });
        (
            Asf {
                http: reqwest::blocking::Client::builder()
                    .no_proxy()
                    .build()
                    .unwrap(),
                base,
                password: "test".into(),
                bot: "main".into(),
            },
            requests,
        )
    }

    #[test]
    fn a_refused_token_and_unavailable_browser_fallback_leave_the_key_unknown() {
        let dir = watch_fixture("refused-token");
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut stashed = key(Region::Unknown);
        stashed.package_ids = vec![821665];
        stashed.cv = Cv::Full;
        stash.keys.insert("hash".into(), stashed);
        let (asf, requests) = asf_for(
            821665,
            include_str!("../testdata/pqpsteam-pics-821665-token-refused.json"),
        );
        let mut offers = Vec::new();
        watch(
            &mut stash,
            &mut offers,
            &dir,
            Some(&asf),
            RECHECK_SECS + 1,
            true,
        )
        .unwrap();
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|request| request.contains("/Api/ActivationToken/main/GetPackageInfo/821665"))
        );
        assert_eq!(stash.keys["hash"].region, Region::Unknown);
        assert_eq!(
            stash.region_evidence["hash"],
            RegionEvidence {
                package_id: 821665,
                source: RegionSource::PicsRunCountries,
                raw_codes: Vec::new(),
                read_at: RECHECK_SECS + 1,
            }
        );
        assert!(result_jobs(&dir).is_empty());
        assert!(matches!(
            stash.keys["hash"].state,
            StashState::Blocked { .. }
        ));
        let public = serde_json::to_string(&offers).unwrap();
        assert!(!public.contains("Q7RZK-4M2PX-9WBTD"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_captured_pics_read_persists_only_activation_evidence() {
        let dir = watch_fixture("pics-evidence");
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut stashed = key(Region::Unknown);
        stashed.package_ids = vec![275453];
        stash.keys.insert("hash".into(), stashed);
        let body = String::from_utf8_lossy(include_bytes!("../testdata/pqpsteam-pics-275453.json"))
            .into_owned();
        let (base, _) = crate::fake_http::serve(move |_, _, _| (200, body.clone()));
        let asf = Asf {
            http: reqwest::blocking::Client::builder()
                .no_proxy()
                .build()
                .unwrap(),
            base,
            password: "test".into(),
            bot: "main".into(),
        };
        let mut offers = Vec::new();
        let now = RECHECK_SECS + 1;
        watch(&mut stash, &mut offers, &dir, Some(&asf), now, false).unwrap();
        assert_eq!(stash.keys["hash"].region, Region::Global);
        assert_eq!(
            stash.region_evidence["hash"],
            RegionEvidence {
                package_id: 275453,
                source: RegionSource::PicsRunCountries,
                raw_codes: Vec::new(),
                read_at: now,
            }
        );
        let loaded = Stash::load(&dir.join(FILE)).unwrap();
        assert_eq!(
            loaded.region_evidence["hash"],
            stash.region_evidence["hash"]
        );
        std::fs::remove_dir_all(dir).unwrap();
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
            (
                Cv::Unknown,
                false,
                Region::Denied(vec!["KR".into()]),
                Decision::Block("key has an unsupported activation deny-list"),
            ),
            (
                Cv::Unknown,
                false,
                Region::Allowed(vec![]),
                Decision::Block("key has an empty region allowlist"),
            ),
        ] {
            assert_eq!(decision(&key(region), cv, free), expected);
        }
    }

    #[test]
    fn runner_jobs_never_expose_the_key_during_cv_preparation_and_require_explicit_opt_in() {
        let dir = std::env::temp_dir().join(format!("stash-jobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("jobs")).unwrap();
        std::fs::create_dir_all(dir.join("results")).unwrap();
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
            serde_json::from_str(&std::fs::read_to_string(jobs_path(&dir)).unwrap()).unwrap();
        assert!(jobs.jobs.is_empty());
        assert!(matches!(stash.keys["hash"].state, StashState::Waiting));
        watch(
            &mut stash,
            &mut state.offers,
            &dir,
            None,
            10 + 2 * RECHECK_SECS,
            true,
        )
        .unwrap();
        let raw = std::fs::read_to_string(jobs_path(&dir)).unwrap();
        assert!(!dir.join(JOBS_FILE).exists());
        assert!(!dir.join(RESULTS_FILE).exists());
        assert!(!raw.contains("Q7RZK-4M2PX-9WBTD"));
        let jobs: RunnerJobs = serde_json::from_str(&raw).unwrap();
        assert_eq!(jobs.jobs.len(), 1);
        assert_eq!(jobs.jobs[0].action, JobAction::Prepare);
        assert!(jobs.jobs[0].key.is_none());
        std::fs::write(
            results_path(&dir),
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
        let raw = std::fs::read_to_string(jobs_path(&dir)).unwrap();
        assert!(raw.contains("Q7RZK-4M2PX-9WBTD"));
        let jobs: RunnerJobs = serde_json::from_str(&raw).unwrap();
        assert_eq!(jobs.jobs[0].action, JobAction::Create);
        assert_eq!(jobs.jobs[0].region, Region::Global);
        std::fs::write(results_path(&dir), r#"[{"id":"hash","action":"create","attempt":1,"ok":true,"url":"https://www.steamgifts.com/giveaway/Xc5Rt/half-life-2"}]"#).unwrap();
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
            serde_json::from_str(&std::fs::read_to_string(jobs_path(&dir)).unwrap()).unwrap();
        assert!(jobs.jobs.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manual_request_queues_one_eligible_key_while_automatic_creation_is_off() {
        let dir = watch_fixture("manual-owner-request");
        let path = dir.join(FILE);
        let mut stash = Stash::load(&path).unwrap();
        let mut key = key(Region::Global);
        key.cv = Cv::Full;
        stash.keys.insert("hash".into(), key);
        stash.region_evidence.insert(
            "hash".into(),
            RegionEvidence {
                package_id: 113572,
                source: RegionSource::PicsRunCountries,
                raw_codes: Vec::new(),
                read_at: 1,
            },
        );
        stash
            .request_giveaways(&BTreeSet::from(["key-stash:hash".into()]))
            .unwrap();
        let mut offers = Vec::new();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, false).unwrap();
        let jobs: RunnerJobs =
            serde_json::from_str(&std::fs::read_to_string(jobs_path(&dir)).unwrap()).unwrap();
        assert_eq!(jobs.jobs.len(), 1);
        assert_eq!(jobs.jobs[0].action, JobAction::Create);
        assert_eq!(jobs.jobs[0].attempt, 1);
        assert!(stash.keys["hash"].owner_requested);
        let listed = stash.owner_keys();
        assert_eq!(
            listed[0].giveaway.state,
            crate::owner_keys::GiveawayState::Creating
        );
        assert!(!listed[0].giveaway.manual_allowed);
        watch(
            &mut stash,
            &mut offers,
            &dir,
            None,
            2 * RECHECK_SECS + 1,
            false,
        )
        .unwrap();
        let jobs: RunnerJobs =
            serde_json::from_str(&std::fs::read_to_string(jobs_path(&dir)).unwrap()).unwrap();
        assert_eq!(jobs.jobs.len(), 1);
        assert_eq!(stash.keys["hash"].create_attempt, 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn manual_request_prepares_an_unknown_cv_then_creates_only_with_all_evidence() {
        let dir = watch_fixture("manual-prepare");
        let path = dir.join(FILE);
        let mut stash = Stash::load(&path).unwrap();
        let key = key(Region::Global);
        stash.keys.insert("hash".into(), key);
        stash.region_evidence.insert(
            "hash".into(),
            RegionEvidence {
                package_id: 113572,
                source: RegionSource::PicsRunCountries,
                raw_codes: Vec::new(),
                read_at: 1,
            },
        );
        assert!(stash.owner_keys()[0].giveaway.manual_allowed);
        stash
            .request_giveaways(&BTreeSet::from(["key-stash:hash".into()]))
            .unwrap();
        let mut offers = Vec::new();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, false).unwrap();
        let jobs: RunnerJobs =
            serde_json::from_str(&std::fs::read_to_string(jobs_path(&dir)).unwrap()).unwrap();
        assert_eq!(jobs.jobs.len(), 1);
        assert_eq!(jobs.jobs[0].action, JobAction::Prepare);
        assert!(jobs.jobs[0].key.is_none());
        assert_eq!(
            stash.owner_keys()[0].giveaway.state,
            crate::owner_keys::GiveawayState::Queued
        );
        std::fs::write(results_path(&dir), r#"[{"id":"hash","action":"prepare","attempt":0,"ok":true,"cv":"full","free_promotion":false}]"#).unwrap();
        watch(
            &mut stash,
            &mut offers,
            &dir,
            None,
            2 * RECHECK_SECS + 1,
            false,
        )
        .unwrap();
        let jobs: RunnerJobs =
            serde_json::from_str(&std::fs::read_to_string(jobs_path(&dir)).unwrap()).unwrap();
        assert_eq!(jobs.jobs.len(), 1);
        assert_eq!(jobs.jobs[0].action, JobAction::Create);
        assert_eq!(jobs.jobs[0].key.as_deref(), Some("Q7RZK-4M2PX-9WBTD"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn manual_prepare_never_dispatches_create_for_any_failed_gate() {
        for (region, cv, free) in [
            (Region::Unknown, Cv::Unknown, false),
            (Region::Denied(vec!["US".into()]), Cv::Unknown, false),
            (Region::Allowed(vec![]), Cv::Unknown, false),
            (Region::Global, Cv::NoValue, false),
            (Region::Global, Cv::Full, true),
        ] {
            let dir = watch_fixture("manual-prepare-gates");
            let path = dir.join(FILE);
            let mut stash = Stash::load(&path).unwrap();
            let mut key = key(region);
            key.cv = cv;
            key.free_promotion = free;
            stash.keys.insert("hash".into(), key);
            stash.region_evidence.insert(
                "hash".into(),
                RegionEvidence {
                    package_id: 113572,
                    source: RegionSource::PicsRunCountries,
                    raw_codes: Vec::new(),
                    read_at: 1,
                },
            );
            stash
                .request_giveaways(&BTreeSet::from(["key-stash:hash".into()]))
                .unwrap();
            watch(
                &mut stash,
                &mut Vec::new(),
                &dir,
                None,
                RECHECK_SECS + 1,
                false,
            )
            .unwrap();
            let jobs: RunnerJobs =
                serde_json::from_str(&std::fs::read_to_string(jobs_path(&dir)).unwrap()).unwrap();
            assert!(!jobs.jobs.iter().any(|job| job.action == JobAction::Create));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_manual_creation_is_confirmed_with_a_link_and_never_created_twice() {
        let dir = watch_fixture("manual-created");
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut stashed = key(Region::Global);
        stashed.cv = Cv::Full;
        stash.keys.insert("hash".into(), stashed);
        stash.region_evidence.insert(
            "hash".into(),
            RegionEvidence {
                package_id: 113572,
                source: RegionSource::PicsRunCountries,
                raw_codes: Vec::new(),
                read_at: 1,
            },
        );
        stash
            .request_giveaways(&BTreeSet::from(["key-stash:hash".into()]))
            .unwrap();
        let mut offers = Vec::new();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, false).unwrap();
        std::fs::write(results_path(&dir), br#"[{"id":"hash","action":"create","attempt":1,"ok":true,"url":"https://www.steamgifts.com/giveaway/Xc5Rt/half-life-2"}]"#).unwrap();
        for now in [
            2 * RECHECK_SECS + 1,
            3 * RECHECK_SECS + 1,
            4 * RECHECK_SECS + 1,
        ] {
            watch(&mut stash, &mut offers, &dir, None, now, false).unwrap();
        }
        let jobs: RunnerJobs =
            serde_json::from_str(&std::fs::read_to_string(jobs_path(&dir)).unwrap()).unwrap();
        assert!(jobs.jobs.is_empty());
        assert_eq!(stash.keys["hash"].create_attempt, 1);
        assert!(!stash.keys["hash"].owner_requested);
        let listed = stash.owner_keys();
        assert_eq!(
            listed[0].giveaway.state,
            crate::owner_keys::GiveawayState::Created
        );
        assert_eq!(
            listed[0].giveaway.url.as_deref(),
            Some("https://www.steamgifts.com/giveaway/Xc5Rt/half-life-2")
        );
        assert!(!listed[0].giveaway.manual_allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn blocked_keys_expose_stable_reason_codes_and_cannot_be_manually_queued() {
        for (region, cv, free, expected) in [
            (
                Region::Unknown,
                Cv::Full,
                false,
                Some(GiveawayReason::RegionUnknown),
            ),
            (
                Region::Denied(vec!["US".into()]),
                Cv::Full,
                false,
                Some(GiveawayReason::DenyList),
            ),
            (
                Region::Allowed(vec![]),
                Cv::Full,
                false,
                Some(GiveawayReason::EmptyAllowlist),
            ),
            (Region::Global, Cv::Unknown, false, None),
            (
                Region::Global,
                Cv::NoValue,
                false,
                Some(GiveawayReason::NoCv),
            ),
            (
                Region::Global,
                Cv::Full,
                true,
                Some(GiveawayReason::FreePromotion),
            ),
        ] {
            let mut key = key(region);
            key.cv = cv;
            key.free_promotion = free;
            let mut stash = Stash::default();
            stash.keys.insert("hash".into(), key);
            let listed = stash.owner_keys();
            assert!(!listed[0].giveaway.manual_allowed);
            assert_eq!(listed[0].giveaway.reason, expected);
            assert_eq!(
                listed[0].giveaway.state == crate::owner_keys::GiveawayState::Blocked,
                expected.is_some()
            );
            let raw = serde_json::to_string(&listed[0].giveaway).unwrap();
            assert!(
                !raw.contains("SteamGifts")
                    && !raw.contains("key region")
                    && !raw.contains("key has")
            );
        }
    }

    #[test]
    fn unknown_persisted_block_reason_is_not_projected_as_text() {
        let mut stash = Stash::default();
        let mut stashed = key(Region::Unknown);
        stashed.state = StashState::Blocked {
            reason: "new English decision text".into(),
        };
        stash.keys.insert("hash".into(), stashed);
        let listed = stash.owner_keys();
        assert_eq!(
            listed[0].giveaway.state,
            crate::owner_keys::GiveawayState::Blocked
        );
        assert_eq!(listed[0].giveaway.reason, None);
        assert!(
            !serde_json::to_string(&listed[0].giveaway)
                .unwrap()
                .contains("new English")
        );
    }

    #[test]
    fn package_details_response_supplies_apps_but_no_unproven_region() {
        let response = br#"{"469":{"success":true,"data":{"name":"The Orange Box","page_content":"<p>The Orange Box is a bundle that includes five titles from Valve: Half-Life 2; Half-Life 2:Episode 1; Half-Life 2: Episode Two; Team Fortress 2, the sequel to the game where two teams compete in relentless action. Play the game that won over 35 Game of the Year awards.</p><p>\/p>","page_image":"https:\/\/shared.akamai.steamstatic.com\/store_item_assets\/steam\/subs\/469\/header.jpg?t=1731708472","header_image":"https:\/\/shared.akamai.steamstatic.com\/store_item_assets\/steam\/subs\/469\/header_ratio.jpg?t=1731708472","small_logo":"https:\/\/shared.akamai.steamstatic.com\/store_item_assets\/steam\/subs\/469\/capsule_231x87.jpg?t=1731708472","apps":[{"id":220,"name":"Half-Life 2"},{"id":320,"name":"Half-Life 2: Deathmatch"},{"id":380,"name":"Half-Life 2: Episode One"},{"id":420,"name":"Half-Life 2: Episode Two"},{"id":340,"name":"Half-Life 2: Lost Coast"},{"id":400,"name":"Portal"},{"id":440,"name":"Team Fortress 2"}],"price":{"currency":"KRW","initial":2250000,"final":2250000,"discount_percent":0,"individual":2200000},"platforms":{"windows":true,"mac":false,"linux":true},"controller":{"full_gamepad":false},"release_date":{"coming_soon":false,"date":""}}}}"#;
        let (apps, region) = parse_package_info(response).unwrap();
        assert_eq!(apps, [220, 320, 340, 380, 400, 420, 440]);
        assert_eq!(region, Region::Unknown);
        assert!(parse_package_info(br#"{"113572":{"success":false}}"#).is_err());
    }

    // ASF FreePackages captures from 2026-12-05T16:10:48Z; token refusal from 16:19:00Z.
    #[test]
    fn captured_pics_purchase_allowlist_does_not_define_activation_or_target_app() {
        let (apps, region) =
            parse_package_info(include_bytes!("../testdata/pqpsteam-pics-275453.json")).unwrap();
        assert_eq!(apps, [440900, 931180]);
        assert_eq!(region, Region::Global);
        let mut stashed = key(region);
        stashed.app_ids = apps.to_vec();
        assert!(matches!(
            decision(&stashed, Cv::Full, false),
            Decision::Block("key package contains more than one app")
        ));
    }

    #[test]
    fn real_run_allowlist_resolves_the_activation_countries() {
        let (_, region) =
            parse_package_info(include_bytes!("../testdata/pqpsteam-pics-37431.json")).unwrap();
        assert_eq!(region, Region::Allowed(vec!["TW".into(), "IN".into()]));
    }

    #[test]
    fn multi_app_packages_are_blocked_with_a_stable_reason_and_never_prepare() {
        let dir = watch_fixture("multi-app");
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut stashed = key(Region::Global);
        stashed.app_ids = vec![10, 20];
        stash.keys.insert("hash".into(), stashed);
        stash
            .request_giveaways(&BTreeSet::from(["key-stash:hash".into()]))
            .unwrap();
        let mut offers = Vec::new();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, true).unwrap();
        assert!(result_jobs(&dir).is_empty());
        let listed = stash.owner_keys();
        assert_eq!(
            listed[0].giveaway.reason,
            Some(GiveawayReason::AppAmbiguous)
        );
        assert_eq!(
            listed[0].giveaway.state,
            crate::owner_keys::GiveawayState::Blocked
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unknown_prepare_evidence_keeps_the_key_waiting_without_create() {
        let dir = watch_fixture("unknown-prepare");
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut stashed = key(Region::Global);
        stashed.region = Region::Global;
        stash.keys.insert("hash".into(), stashed);
        stash
            .request_giveaways(&BTreeSet::from(["key-stash:hash".into()]))
            .unwrap();
        let mut offers = Vec::new();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, true).unwrap();
        assert_eq!(result_jobs(&dir)[0]["action"], "prepare");
        std::fs::write(
            results_path(&dir),
            r#"[{"id":"hash","action":"prepare","attempt":0,"ok":true,"cv":"unknown"}]"#,
        )
        .unwrap();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 2, true).unwrap();
        assert_eq!(stash.keys["hash"].job, Some(JobAction::Prepare));
        assert_eq!(stash.keys["hash"].state, StashState::Waiting);
        assert_eq!(result_jobs(&dir)[0]["action"], "prepare");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_create_migrates_as_reconcile_without_replaying_the_key() {
        let dir = watch_fixture("legacy-migration");
        let old = dir.join(JOBS_FILE);
        std::fs::write(&old, r#"{"version":2,"jobs":[{"id":"hash","action":"create","attempt":1,"app_id":440,"name":"Conclusion","region":"Global","key":"Q7RZK-4M2PX-9WBTD"}]}"#).unwrap();
        std::fs::write(dir.join(RESULTS_FILE), "[]").unwrap();
        assert!(migrate_legacy_jobs(&dir, &dir).unwrap());
        assert!(!old.exists());
        assert!(dir.join("steamgifts-key-jobs.migrated.json").exists());
        let jobs = result_jobs(&dir);
        assert_eq!(jobs[0]["action"], "reconcile");
        assert!(jobs[0].get("key").is_none());
        // The runner owns results/: migration must not need to write there.
        assert!(!results_path(&dir).exists());
        assert!(!dir.join(RESULTS_FILE).exists());
        assert!(dir.join("steamgifts-key-results.migrated.json").exists());
        assert!(!migrate_legacy_jobs(&dir, &dir).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn purchase_derived_regions_from_older_builds_are_inspected_again() {
        let dir = watch_fixture("purchase-evidence");
        let mut stashed = key(Region::Allowed(vec!["US".into()]));
        stashed.checked_at = 5;
        let document = serde_json::json!({
            "keys": { "hash": stashed },
            "region_evidence": { "hash": { "package_id": 113572, "source": "pics", "raw_codes": ["US"], "read_at": 5 } },
        });
        std::fs::write(dir.join(FILE), document.to_string()).unwrap();
        let loaded = Stash::load(&dir.join(FILE)).unwrap();
        assert_eq!(loaded.keys["hash"].region, Region::Unknown);
        assert_eq!(loaded.keys["hash"].checked_at, 0);
        assert!(loaded.region_evidence.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prepare_results_the_runner_emits_settle_or_keep_the_check() {
        // taskbot reports free_promotion only with evidence: false for full or reduced value,
        // absent for no value or an unrecognised value.
        for (raw, cv, job) in [
            (
                r#"{"id":"hash","action":"prepare","attempt":0,"ok":true,"cv":"full","free_promotion":false}"#,
                Cv::Full,
                None,
            ),
            (
                r#"{"id":"hash","action":"prepare","attempt":0,"ok":true,"cv":"no_value"}"#,
                Cv::NoValue,
                None,
            ),
            (
                r#"{"id":"hash","action":"prepare","attempt":0,"ok":true,"cv":"unknown"}"#,
                Cv::Unknown,
                Some(JobAction::Prepare),
            ),
        ] {
            let mut stashed = key(Region::Global);
            stashed.job = Some(JobAction::Prepare);
            let result: RunnerResult = serde_json::from_str(raw).unwrap();
            apply_result(&mut stashed, &result);
            assert_eq!(stashed.cv, cv, "{raw}");
            assert_eq!(stashed.job, job, "{raw}");
            assert!(
                !matches!(stashed.state, StashState::Blocked { .. }),
                "{raw}"
            );
            assert!(!stashed.free_promotion, "{raw}");
        }
    }

    #[test]
    fn captured_pics_unrestricted_cd_key_resolves_global() {
        let (apps, region) =
            parse_package_info(include_bytes!("../testdata/pqpsteam-pics-19077.json")).unwrap();
        assert_eq!(
            apps,
            [18500, 18507, 18508, 18509, 18520, 18521, 18522, 18523]
        );
        assert_eq!(region, Region::Global);
    }

    fn pics_capture(package_id: u32) -> serde_json::Value {
        match package_id {
            19077 => serde_json::from_slice(include_bytes!("../testdata/pqpsteam-pics-19077.json")),
            275453 => {
                serde_json::from_slice(include_bytes!("../testdata/pqpsteam-pics-275453.json"))
            }
            821665 => {
                serde_json::from_slice(include_bytes!("../testdata/pqpsteam-pics-821665.json"))
            }
            _ => unreachable!(),
        }
        .unwrap()
    }

    fn pics_extended_mut(doc: &mut serde_json::Value, package_id: u32) -> &mut serde_json::Value {
        doc["Result"][0]["Packages"][package_id.to_string()]["KeyValues"]["Children"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|child| child["Name"] == "extended")
            .unwrap()
    }

    fn pics_field_mut<'a>(
        extended: &'a mut serde_json::Value,
        name: &str,
    ) -> &'a mut serde_json::Value {
        extended["Children"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|child| child["Name"] == name)
            .unwrap()
    }

    fn asf_body(body: String) -> Asf {
        let (base, _) = crate::fake_http::serve(move |_, _, _| (200, body.clone()));
        Asf {
            http: reqwest::blocking::Client::builder()
                .no_proxy()
                .build()
                .unwrap(),
            base,
            password: "test".into(),
            bot: "main".into(),
        }
    }

    #[test]
    fn pics_absent_or_malformed_extended_metadata_is_unknown() {
        let cases = [
            ("extended", serde_json::json!(null)),
            ("extended.Children", serde_json::json!(null)),
            ("extended.Children", serde_json::json!([null])),
            (
                "extended.Children[0].Children",
                serde_json::json!([{"Name":"unrelated","Value":null,"Children":null}]),
            ),
            (
                "extended.Children[0].Name",
                serde_json::json!([{"Name":null,"Value":null,"Children":[]}]),
            ),
        ];
        for (field, replacement) in cases {
            let mut response = pics_capture(19077);
            let children = &mut response["Result"][0]["Packages"]["19077"]["KeyValues"]["Children"]
                .as_array_mut()
                .unwrap();
            match field {
                "extended" => children.retain(|child| child["Name"] != "extended"),
                "extended.Children" => {
                    pics_extended_mut(&mut response, 19077)["Children"] = replacement
                }
                "extended.Children[0].Children" | "extended.Children[0].Name" => {
                    pics_extended_mut(&mut response, 19077)["Children"] = replacement
                }
                _ => unreachable!(),
            }
            assert!(
                parse_package_info(&serde_json::to_vec(&response).unwrap()).is_err(),
                "accepted malformed {field}"
            );
        }
    }

    #[test]
    fn pics_present_activation_fields_require_strings_and_known_country_codes() {
        let cases = [
            ("purchaserestrictedcountries.Value", serde_json::json!(null)),
            (
                "purchaserestrictedcountries.Value",
                serde_json::json!(["KR"]),
            ),
            (
                "purchaserestrictedcountries.Value",
                serde_json::json!("KR,TH"),
            ),
            ("purchaserestrictedcountries.Value", serde_json::json!("kr")),
            ("purchaserestrictedcountries.Value", serde_json::json!("ZZ")),
            (
                "purchaserestrictedcountries.Children",
                serde_json::json!(null),
            ),
            (
                "allowpurchasefromrestrictedcountries.Value",
                serde_json::json!(null),
            ),
            (
                "allowpurchasefromrestrictedcountries.Value",
                serde_json::json!(1),
            ),
            (
                "allowpurchasefromrestrictedcountries.Value",
                serde_json::json!("2"),
            ),
            (
                "allowpurchasefromrestrictedcountries.Children",
                serde_json::json!(null),
            ),
        ];
        for (field, replacement) in cases {
            let mut response = pics_capture(275453);
            let extended = pics_extended_mut(&mut response, 275453);
            let (name, attribute) = field.split_once('.').unwrap();
            pics_field_mut(extended, name)[attribute] = replacement.clone();
            assert!(
                parse_package_info(&serde_json::to_vec(&response).unwrap()).is_err(),
                "accepted malformed {field}={replacement}"
            );
        }
        let mut response = pics_capture(275453);
        let extended = pics_extended_mut(&mut response, 275453);
        extended["Children"]
            .as_array_mut()
            .unwrap()
            .retain(|child| child["Name"] != "allowpurchasefromrestrictedcountries");
        assert_eq!(
            parse_package_info(&serde_json::to_vec(&response).unwrap())
                .unwrap()
                .1,
            Region::Global,
            "purchase metadata without a mode does not restrict activation"
        );

        let mut response = pics_capture(275453);
        let extended = pics_extended_mut(&mut response, 275453);
        extended["Children"]
            .as_array_mut()
            .unwrap()
            .retain(|child| child["Name"] != "purchaserestrictedcountries");
        assert_eq!(
            parse_package_info(&serde_json::to_vec(&response).unwrap())
                .unwrap()
                .1,
            Region::Global,
            "a purchase mode without countries does not restrict activation"
        );
    }

    #[test]
    fn pics_rejects_duplicate_activation_fields_instead_of_choosing_one() {
        let mut response = pics_capture(275453);
        let extended = pics_extended_mut(&mut response, 275453);
        let mut duplicate = pics_field_mut(extended, "purchaserestrictedcountries").clone();
        duplicate["Value"] = serde_json::json!("US");
        extended["Children"].as_array_mut().unwrap().push(duplicate);
        assert!(parse_package_info(&serde_json::to_vec(&response).unwrap()).is_err());
    }

    #[test]
    fn pics_invalid_app_ids_and_incomplete_result_metadata_are_unknown() {
        let mut response = pics_capture(275453);
        response["Result"][0]["Packages"]["275453"]["KeyValues"]["Children"][5]["Children"][0]["Value"] =
            serde_json::json!("not-an-app-id");
        assert!(parse_package_info(&serde_json::to_vec(&response).unwrap()).is_err());

        for field in ["ResponsePending", "UnknownPackages"] {
            let mut response = pics_capture(275453);
            response["Result"][0][field] = serde_json::json!(null);
            assert!(
                parse_package_info(&serde_json::to_vec(&response).unwrap()).is_err(),
                "accepted missing {field}"
            );
        }
        let mut response = pics_capture(275453);
        response["Result"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"ResponsePending":false,"UnknownPackages":[],"Packages":{}}));
        assert!(parse_package_info(&serde_json::to_vec(&response).unwrap()).is_err());
    }

    #[test]
    fn pics_package_identity_must_match_the_requested_package() {
        for field in ["ID", "Packages", "ID+Packages"] {
            let mut response = pics_capture(275453);
            if field.contains("ID") {
                response["Result"][0]["Packages"]["275453"]["ID"] = serde_json::json!(19077);
            }
            if field.contains("Packages") {
                let packages = &mut response["Result"][0]["Packages"];
                let package = packages.as_object_mut().unwrap().remove("275453").unwrap();
                packages["19077"] = package;
            }
            let asf = asf_body(serde_json::to_string(&response).unwrap());
            assert!(
                inspect_package(&asf, 275453, 7).is_err(),
                "accepted mismatched {field}"
            );
        }
    }

    #[test]
    fn pics_scalar_extended_or_truncated_key_values_are_unknown() {
        let mut response = pics_capture(19077);
        pics_extended_mut(&mut response, 19077)["Value"] = serde_json::json!("0");
        assert!(
            parse_package_info(&serde_json::to_vec(&response).unwrap()).is_err(),
            "accepted a scalar extended node as an unrestricted package"
        );

        let mut response = pics_capture(19077);
        response["Result"][0]["Packages"]["19077"]["KeyValues"]["Children"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .unwrap()["Value"] = serde_json::json!("0");
        assert!(
            parse_package_info(&serde_json::to_vec(&response).unwrap()).is_err(),
            "accepted a scalar appitems node as the end of the package"
        );

        for dropped in [&["appitems"][..], &["depotids", "appitems"][..]] {
            let mut response = pics_capture(19077);
            response["Result"][0]["Packages"]["19077"]["KeyValues"]["Children"]
                .as_array_mut()
                .unwrap()
                .retain(|child| !dropped.contains(&child["Name"].as_str().unwrap()));
            assert!(
                parse_package_info(&serde_json::to_vec(&response).unwrap()).is_err(),
                "accepted key values truncated before {dropped:?}"
            );
        }
    }

    #[test]
    fn a_complete_capture_for_another_package_is_not_evidence() {
        let asf = asf_body(serde_json::to_string(&pics_capture(19077)).unwrap());
        assert!(inspect_package(&asf, 275453, 7).is_err());
    }

    #[test]
    fn a_missing_token_for_another_package_does_not_request_its_token() {
        let mut response = pics_capture(821665);
        response["Result"][0]["Packages"]["821665"]["ID"] = serde_json::json!(19077);
        let (base, requests) = crate::fake_http::serve(move |_, _, _| {
            (200, serde_json::to_string(&response).unwrap())
        });
        let asf = Asf {
            http: reqwest::blocking::Client::builder()
                .no_proxy()
                .build()
                .unwrap(),
            base,
            password: "test".into(),
            bot: "main".into(),
        };
        assert!(inspect_package(&asf, 821665, 7).is_err());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].contains("/Api/ActivationToken/"));
    }

    #[test]
    fn captured_pics_missing_token_is_unknown_instead_of_an_empty_global_package() {
        assert!(
            parse_package_info(include_bytes!("../testdata/pqpsteam-pics-821665.json")).is_err()
        );
        assert!(
            parse_package_info(include_bytes!(
                "../testdata/pqpsteam-pics-821665-token-refused.json"
            ))
            .is_err()
        );
    }

    #[test]
    fn purchase_deny_lists_do_not_define_activation_regions() {
        let mut response: serde_json::Value =
            serde_json::from_slice(include_bytes!("../testdata/pqpsteam-pics-275453.json"))
                .unwrap();
        let extended = &mut response["Result"][0]["Packages"]["275453"]["KeyValues"]["Children"]
            .as_array_mut()
            .unwrap()[4]["Children"];
        extended.as_array_mut().unwrap()[1]["Value"] = serde_json::json!("0");
        let (_, region) = parse_package_info(&serde_json::to_vec(&response).unwrap()).unwrap();
        assert_eq!(region, Region::Global);

        let mut response = pics_capture(275453);
        let extended = pics_extended_mut(&mut response, 275453);
        pics_field_mut(extended, "allowpurchasefromrestrictedcountries")["Value"] =
            serde_json::json!("0");
        pics_field_mut(extended, "purchaserestrictedcountries")["Value"] = serde_json::json!("");
        let (_, region) = parse_package_info(&serde_json::to_vec(&response).unwrap()).unwrap();
        assert_eq!(region, Region::Global);
    }

    #[test]
    fn run_allowlists_define_activation_and_conflicts_fail_closed() {
        let mut response: serde_json::Value =
            serde_json::from_slice(include_bytes!("../testdata/pqpsteam-pics-19077.json")).unwrap();
        response["Result"][0]["Packages"]["19077"]["KeyValues"]["Children"]
            .as_array_mut()
            .unwrap()[4]["Children"] = serde_json::json!([
            {"Name":"onlyallowrunincountries","Value":"KR JP","Children":[]}
        ]);
        let (_, region) = parse_package_info(&serde_json::to_vec(&response).unwrap()).unwrap();
        assert_eq!(region, Region::Allowed(vec!["KR".into(), "JP".into()]));
        response["Result"][0]["Packages"]["19077"]["KeyValues"]["Children"]
            .as_array_mut()
            .unwrap()[4]["Children"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"Name":"prohibitrunincountries","Value":"US","Children":[]}));
        assert!(parse_package_info(&serde_json::to_vec(&response).unwrap()).is_err());
    }

    #[test]
    fn legacy_activation_country_gates_fail_closed() {
        for (name, value) in [
            ("restrictedcountries", "KR"),
            ("onlyallowrestrictedcountries", "1"),
        ] {
            let mut response: serde_json::Value =
                serde_json::from_slice(include_bytes!("../testdata/pqpsteam-pics-19077.json"))
                    .unwrap();
            let extended = &mut response["Result"][0]["Packages"]["19077"]["KeyValues"]["Children"]
                .as_array_mut()
                .unwrap()[4];
            extended["Children"] = serde_json::json!([
                {"Name":name,"Value":value,"Children":[]}
            ]);
            assert!(
                parse_package_info(&serde_json::to_vec(&response).unwrap()).is_err(),
                "{name}"
            );
        }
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
        assert_eq!(
            decision(
                &key(Region::Allowed(vec!["KR".into(), "JP".into()])),
                Cv::Full,
                false,
            ),
            Decision::Create
        );
        assert!(matches!(
            decision(&key(Region::Allowed(vec![])), Cv::Full, false),
            Decision::Block(_)
        ));
    }

    fn watch_fixture(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("stash-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("jobs")).unwrap();
        std::fs::create_dir_all(dir.join("results")).unwrap();
        dir
    }

    fn result_jobs(dir: &Path) -> Vec<serde_json::Value> {
        serde_json::from_str::<RunnerJobs>(&std::fs::read_to_string(jobs_path(&dir)).unwrap())
            .unwrap()
            .jobs
            .into_iter()
            .map(|job| serde_json::to_value(job).unwrap())
            .collect()
    }

    #[test]
    fn every_legacy_region_without_evidence_is_unknown_and_reinspected() {
        for (name, region) in [
            ("global", Region::Global),
            ("allowed", Region::Allowed(vec!["US".into()])),
            ("denied", Region::Denied(vec!["US".into()])),
        ] {
            for raw_map in [false, true] {
                let dir = watch_fixture(&format!("legacy-{name}-{raw_map}"));
                let mut stash = Stash::load(&dir.join(FILE)).unwrap();
                let mut stashed = key(region.clone());
                stashed.package_ids = vec![275453];
                stash.keys.insert("hash".into(), stashed);
                stash.save().unwrap();
                if raw_map {
                    std::fs::write(dir.join(FILE), serde_json::to_string(&stash.keys).unwrap())
                        .unwrap();
                }
                let mut loaded = Stash::load(&dir.join(FILE)).unwrap();
                assert_eq!(loaded.keys["hash"].region, Region::Unknown, "{name}");
                let asf = asf_body(include_str!("../testdata/pqpsteam-pics-275453.json").into());
                let mut offers = Vec::new();
                watch(
                    &mut loaded,
                    &mut offers,
                    &dir,
                    Some(&asf),
                    RECHECK_SECS + 1,
                    false,
                )
                .unwrap();
                assert_eq!(loaded.keys["hash"].region, Region::Global, "{name}");
                assert_eq!(loaded.region_evidence["hash"].package_id, 275453);
                assert!(result_jobs(&dir).is_empty());
                let reloaded = Stash::load(&dir.join(FILE)).unwrap();
                assert_eq!(reloaded.keys["hash"].region, loaded.keys["hash"].region);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[test]
    fn every_evidenced_region_survives_reload() {
        for (name, region) in [
            ("global", Region::Global),
            ("allowed", Region::Allowed(vec!["KR".into()])),
            ("denied", Region::Denied(vec!["KR".into()])),
        ] {
            let dir = watch_fixture(&format!("evidenced-{name}"));
            let mut stash = Stash::load(&dir.join(FILE)).unwrap();
            stash.keys.insert("hash".into(), key(region.clone()));
            stash.region_evidence.insert(
                "hash".into(),
                RegionEvidence {
                    package_id: 113572,
                    source: RegionSource::PicsRunCountries,
                    raw_codes: match &region {
                        Region::Global => Vec::new(),
                        Region::Allowed(codes) | Region::Denied(codes) => codes.clone(),
                        Region::Unknown => unreachable!(),
                    },
                    read_at: 7,
                },
            );
            stash.save().unwrap();
            let loaded = Stash::load(&dir.join(FILE)).unwrap();
            assert_eq!(loaded.keys["hash"].region, region, "{name}");
            assert_eq!(loaded.region_evidence["hash"].read_at, 7);
            std::fs::remove_dir_all(dir).unwrap();
        }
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
            std::fs::write(results_path(&dir), result).unwrap();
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
            !std::fs::read_to_string(jobs_path(&dir))
                .unwrap()
                .contains("Q7RZK-4M2PX-9WBTD")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_used_key_awaiting_reconciliation_is_never_created_again() {
        let dir = watch_fixture("used-reconcile");
        let mut stash = Stash::load(&dir.join(FILE)).unwrap();
        let mut stashed = key(Region::Global);
        stashed.cv = Cv::Full;
        stashed.state = StashState::Creating;
        stashed.job = Some(JobAction::Create);
        stashed.create_attempt = 1;
        stash.keys.insert("hash".into(), stashed);
        stash
            .apply_owner_used(&BTreeSet::from(["hash".to_string()]), &dir)
            .unwrap();
        std::fs::write(
            results_path(&dir),
            r#"[{"id":"hash","action":"reconcile","attempt":1,"ok":true,"outcome":"not_created"}]"#,
        )
        .unwrap();
        let mut offers = Vec::new();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, true).unwrap();
        assert!(
            result_jobs(&dir)
                .iter()
                .all(|job| job["action"] == "reconcile"),
            "a used key gets no new Prepare or Create"
        );
        assert!(
            !std::fs::read_to_string(jobs_path(&dir))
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
        std::fs::write(results_path(&dir), r#"[{"id":"hash","action":"create","attempt":1,"ok":false,"error":"token Q7RZK-4M2PX-9WBTD xsrf=secret"}]"#).unwrap();
        for now in [RECHECK_SECS + 1, 2 * RECHECK_SECS + 1] {
            watch(&mut stash, &mut offers, &dir, None, now, true).unwrap();
        }
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(FILE)).unwrap()).unwrap();
        assert_eq!(saved["keys"]["hash"]["state"], "creating");
        assert_eq!(saved["keys"]["hash"]["job"], "reconcile");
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
        std::fs::write(results_path(&dir), r#"[{"id":"hash","action":"create","attempt":1,"ok":false,"error":"xsrf=secret token Q7RZK-4M2PX-9WBTD"}]"#).unwrap();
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
            !std::fs::read_to_string(jobs_path(&dir))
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
            results_path(&dir),
            r#"[{"id":"hash","action":"create","attempt":1,"ok":false}]"#,
        )
        .unwrap();
        watch(&mut stash, &mut offers, &dir, None, RECHECK_SECS + 1, true).unwrap();
        std::fs::write(results_path(&dir), r#"[{"id":"hash","action":"create","attempt":1,"ok":false},{"id":"hash","action":"reconcile","attempt":1,"ok":true,"outcome":"not_created"}]"#).unwrap();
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
        std::fs::write(results_path(&dir), r#"[{"id":"hash","action":"create","attempt":1,"ok":true,"url":"https://www.steamgifts.com/giveaway/abc/game?token=secret"}]"#).unwrap();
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
        std::fs::write(jobs_path(&dir), r#"{"version":2,"jobs":[{"id":"hash","action":"create","attempt":1,"key":"Q7RZK-4M2PX-9WBTD"}]}"#).unwrap();
        withdraw_jobs(&dir).unwrap();
        assert!(!jobs_path(&dir).exists());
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
