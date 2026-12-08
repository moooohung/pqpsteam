use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;

pub const VIEW_FILE: &str = "owner-keys.json";
pub const COMMANDS_DIR: &str = "commands";
pub const LEDGER_FILE: &str = "command-ledger.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Gog,
    OtherPlatform,
    SteamAlreadyOwned,
    SteamManual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GiveawayState {
    Unsupported,
    Waiting,
    Blocked,
    Queued,
    Creating,
    Created,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GiveawayReason {
    FreePromotion,
    NoCv,
    DenyList,
    EmptyAllowlist,
    RegionUnknown,
    AppAmbiguous,
}

impl GiveawayReason {
    pub fn from_decision_text(text: &str) -> Option<Self> {
        match text {
            "SteamGifts blocks games in a free promotion" => Some(Self::FreePromotion),
            "SteamGifts reports no contributor value" => Some(Self::NoCv),
            "key has an unsupported activation deny-list" => Some(Self::DenyList),
            "key has an empty region allowlist" => Some(Self::EmptyAllowlist),
            "key region is unknown" => Some(Self::RegionUnknown),
            "key package contains more than one app" => Some(Self::AppAmbiguous),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Giveaway {
    pub state: GiveawayState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<GiveawayReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub manual_allowed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnerKey {
    pub id: String,
    pub key: String,
    pub title: String,
    pub site: String,
    pub source_url: String,
    pub kind: Kind,
    pub stashed_at: u64,
    pub giveaway: Giveaway,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    Used,
    Giveaway,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandState {
    Pending,
    Done,
}

#[derive(Serialize, Deserialize)]
struct View {
    schema_version: u32,
    items: Vec<OwnerKey>,
    #[serde(default)]
    commands: BTreeMap<String, CommandState>,
}

/// One owner request. avr writes each one as its own file in `commands/` and never rewrites it,
/// so pqpsteam only reads that directory.
#[derive(Debug, Deserialize)]
pub struct Command {
    schema_version: u32,
    pub id: String,
    pub kind: CommandKind,
    pub ids: BTreeSet<String>,
}

pub fn read_commands(dir: &Path) -> Result<Vec<Command>> {
    let commands_dir = dir.join(COMMANDS_DIR);
    let entries = match std::fs::read_dir(&commands_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", commands_dir.display()));
        }
    };
    let mut commands = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        // avr deletes a command once the view reports it done, possibly between listing and reading.
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        let command: Command =
            serde_json::from_slice(&raw).with_context(|| format!("parsing {}", path.display()))?;
        if command.schema_version != 2 || format!("{}.json", command.id) != name {
            bail!("unsupported command {}", path.display());
        }
        commands.push(command);
    }
    commands.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(commands)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub kind: CommandKind,
    pub ids: BTreeSet<String>,
    /// For a used command, the key hashes its ids named when it was first read, saved before any
    /// copy is removed so a run that fails half-way still knows every copy to remove.
    #[serde(default)]
    pub hashes: BTreeSet<String>,
    pub state: CommandState,
}

/// pqpsteam's own record of the commands it has read, kept in the producer directory.
#[derive(Default, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    pub commands: BTreeMap<String, LedgerEntry>,
    /// Every key the owner marked used; a copy that comes back is removed again and never listed.
    #[serde(default)]
    pub used_hashes: BTreeSet<String>,
}

impl Ledger {
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join(LEDGER_FILE);
        match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw).context("parsing owner-key command ledger"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&mut self, dir: &Path) -> Result<()> {
        self.schema_version = 1;
        std::fs::create_dir_all(dir).context("creating owner-key directory")?;
        let path = dir.join(LEDGER_FILE);
        let tmp = dir.join("command-ledger.json.tmp");
        let mut open = std::fs::OpenOptions::new();
        open.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        let mut file = open
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path).with_context(|| format!("saving {}", path.display()))
    }

    pub fn states(&self) -> BTreeMap<String, CommandState> {
        self.commands
            .iter()
            .map(|(id, entry)| (id.clone(), entry.state))
            .collect()
    }
}

pub fn publish(
    dir: &Path,
    items: impl IntoIterator<Item = OwnerKey>,
    commands: BTreeMap<String, CommandState>,
) -> Result<()> {
    std::fs::create_dir_all(dir).context("creating owner-key directory")?;
    let path = dir.join(VIEW_FILE);
    let tmp = dir.join("owner-keys.json.tmp");
    let items = items
        .into_iter()
        .map(|mut item| {
            if !item.key.is_empty() {
                item.title = item.title.replace(&item.key, "•••••");
                item.site = item.site.replace(&item.key, "•••••");
                item.source_url = item.source_url.replace(&item.key, "•••••");
            }
            item
        })
        .collect();
    let body = serde_json::to_vec_pretty(&View {
        schema_version: 1,
        items,
        commands,
    })?;
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o640);
    let result = (|| -> Result<()> {
        open.open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?
            .write_all(&body)?;
        std::fs::rename(&tmp, &path).with_context(|| format!("publishing {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn dir(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "pqpsteam-owner-keys-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn publishes_the_real_key_shape_and_replaces_the_whole_view() {
        let dir = dir("publish");
        let item = OwnerKey {
            id: "steamgifts-orphan:c1:12345678".into(),
            key: "ABCDE-FGHIJ-KLMNO".into(),
            title: "Example Game".into(),
            site: "SteamGifts".into(),
            source_url: "https://www.steamgifts.com/go/comment/c1".into(),
            kind: Kind::Gog,
            stashed_at: 100,
            giveaway: Giveaway {
                state: GiveawayState::Unsupported,
                reason: None,
                url: None,
                manual_allowed: false,
            },
        };
        publish(
            &dir,
            [item],
            BTreeMap::from([("c-1".into(), CommandState::Pending)]),
        )
        .unwrap();
        let raw = std::fs::read_to_string(dir.join(VIEW_FILE)).unwrap();
        let doc: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(doc["schema_version"], 1);
        assert_eq!(doc["items"][0]["kind"], "gog");
        assert_eq!(doc["items"][0]["key"], "ABCDE-FGHIJ-KLMNO");
        assert!(doc["items"][0]["giveaway"].get("reason").is_none());
        assert_eq!(doc["commands"]["c-1"], "pending");
        for (reason, code) in [
            (GiveawayReason::FreePromotion, "free_promotion"),
            (GiveawayReason::NoCv, "no_cv"),
            (GiveawayReason::DenyList, "deny_list"),
            (GiveawayReason::EmptyAllowlist, "empty_allowlist"),
            (GiveawayReason::RegionUnknown, "region_unknown"),
            (GiveawayReason::AppAmbiguous, "app_ambiguous"),
        ] {
            let value = serde_json::to_value(reason).unwrap();
            assert_eq!(value, code);
        }
        publish(&dir, [], BTreeMap::new()).unwrap();
        let doc: Value =
            serde_json::from_slice(&std::fs::read(dir.join(VIEW_FILE)).unwrap()).unwrap();
        assert_eq!(doc["items"], serde_json::json!([]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn commands_are_read_in_place_and_unfinished_temp_files_are_skipped() {
        let dir = dir("read");
        std::fs::create_dir_all(dir.join(COMMANDS_DIR)).unwrap();
        let used = dir.join("commands/used-0a1b.json");
        std::fs::write(
            &used,
            br#"{"schema_version":2,"id":"used-0a1b","kind":"used","ids":["key-stash:abc"]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("commands/giveaway-2c3d.json"),
            br#"{"schema_version":2,"id":"giveaway-2c3d","kind":"giveaway","ids":["key-stash:abc"]}"#,
        )
        .unwrap();
        std::fs::write(dir.join("commands/.json-123"), b"{").unwrap();
        let commands = read_commands(&dir).unwrap();
        assert_eq!(
            commands
                .iter()
                .map(|c| (c.id.as_str(), c.kind))
                .collect::<Vec<_>>(),
            [
                ("giveaway-2c3d", CommandKind::Giveaway),
                ("used-0a1b", CommandKind::Used)
            ]
        );
        assert!(used.exists(), "the producer never moves avr's files");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_command_that_cannot_be_read_stops_the_run_instead_of_being_skipped() {
        for (name, body) in [
            ("used-0a1b.json", &b"{"[..]),
            ("used.json", br#"{"schema_version":1,"ids":["keylol:9"]}"#),
            (
                "used-0a1b.json",
                br#"{"schema_version":2,"id":"used-ffff","kind":"used","ids":["keylol:9"]}"#,
            ),
        ] {
            let dir = dir("unreadable");
            std::fs::create_dir_all(dir.join(COMMANDS_DIR)).unwrap();
            std::fs::write(dir.join(COMMANDS_DIR).join(name), body).unwrap();
            assert!(read_commands(&dir).is_err(), "{name}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
