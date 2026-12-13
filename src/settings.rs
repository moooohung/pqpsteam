//! The owner's settings from the avr.pqp.me ASF tab (`PQPSTEAM_SETTINGS.md` in the dashboard's
//! repository): read once at the start of a hunt. A missing file, field, wrong type or a number out
//! of range means that field's default, which is the behaviour before the file existed; the file
//! never fails a run.

use serde_json::Value;
use std::path::Path;

pub const PATH: &str = "/var/lib/pqpsteam-settings/settings.json";

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub hunt_interval_minutes: u64,
    pub notify_discord: bool,
    pub create_owned_key_giveaways: bool,
    pub sources: Sources,
    pub stores: Stores,
    pub sites: Sites,
    pub limits: Limits,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sources {
    pub gamerpower: bool,
    pub keylol: bool,
    pub dcinside: bool,
    pub ruliweb: bool,
    pub quasarzone: bool,
    pub arca: bool,
    pub clien: bool,
    pub dungeonloot: bool,
    pub steam_specials: bool,
    pub indiegamebundles: bool,
    pub cheapshark: bool,
}

impl Sources {
    /// A board scan's switch, by the board's key.
    pub fn board(&self, key: &str) -> bool {
        match key {
            "dcinside" => self.dcinside,
            "ruliweb" => self.ruliweb,
            "quasarzone" => self.quasarzone,
            "arca" => self.arca,
            "clien" => self.clien,
            _ => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stores {
    pub steam_licenses: bool,
    pub steam_keys: bool,
    pub epic: bool,
    pub epic_mobile: bool,
    pub gog: bool,
    pub indiegala: bool,
    pub fanatical: bool,
    pub unity: bool,
    pub aliexpress: bool,
    pub alienware_keys: bool,
    pub alienware_vault: bool,
}

impl Stores {
    /// Whether the store pass asks `store` (a `signin:<store>` item's) again; Alienware Arena's
    /// switches stop only its redemption, so it is always asked.
    pub fn signs_in(&self, store: &str) -> bool {
        match store {
            "epic" => self.epic,
            "gog" => self.gog,
            "indiegala" => self.indiegala,
            "fanatical" => self.fanatical,
            "unity" => self.unity,
            "aliexpress" => self.aliexpress,
            _ => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sites {
    pub gleam: bool,
    pub giveawaysu: bool,
    pub givee: bool,
    pub keyhub: bool,
    pub opquests: bool,
    pub opiumpulses: bool,
    pub indiedb: bool,
    pub freeru: bool,
    pub sweepwidget: bool,
    pub giveawayhopper: bool,
    pub grabfreegame: bool,
    pub bananatic: bool,
    pub gamesforfarm: bool,
    pub keyjoker: bool,
    pub freeanywhere: bool,
    pub humble: bool,
    pub alienware_giveaways: bool,
    pub prys: bool,
}

impl Sites {
    /// A site's switch by its settings key, which is also its giveaway list's key.
    pub fn get(&self, key: &str) -> bool {
        match key {
            "gleam" => self.gleam,
            "giveawaysu" => self.giveawaysu,
            "givee" => self.givee,
            "keyhub" => self.keyhub,
            "opquests" => self.opquests,
            "opiumpulses" => self.opiumpulses,
            "indiedb" => self.indiedb,
            "freeru" => self.freeru,
            "sweepwidget" => self.sweepwidget,
            "giveawayhopper" => self.giveawayhopper,
            "grabfreegame" => self.grabfreegame,
            "bananatic" => self.bananatic,
            "gamesforfarm" => self.gamesforfarm,
            "keyjoker" => self.keyjoker,
            "freeanywhere" => self.freeanywhere,
            "humble" => self.humble,
            "alienware_giveaways" => self.alienware_giveaways,
            "prys" => self.prys,
            _ => true,
        }
    }

    /// Whether pqpsteam may list a page at `url`: false only for a page of a switched-off site.
    pub fn allows(&self, url: &str) -> bool {
        site_key(url).is_none_or(|key| self.get(key))
    }
}

/// The settings key of the giveaway site `url` is on.
pub fn site_key(url: &str) -> Option<&'static str> {
    let rest = url.split_once("://")?.1;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.to_ascii_lowercase();
    let on = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
    Some(if on("gleam.io") {
        "gleam"
    } else if on("giveaway.su") {
        "giveawaysu"
    } else if on("givee.club") {
        "givee"
    } else if on("key-hub.eu") {
        "keyhub"
    } else if on("opquests.com") {
        "opquests"
    } else if on("opiumpulses.com") {
        "opiumpulses"
    } else if on("indiedb.com") {
        "indiedb"
    } else if on("freeru.cc") {
        "freeru"
    } else if on("sweepwidget.com") {
        "sweepwidget"
    } else if on("giveawayhopper.com") {
        "giveawayhopper"
    } else if on("grabfreegame.com") {
        "grabfreegame"
    } else if on("bananatic.com") {
        "bananatic"
    } else if on("gamesforfarm.com") {
        "gamesforfarm"
    } else if on("keyjoker.com") {
        "keyjoker"
    } else if on("freeanywhere.net") {
        "freeanywhere"
    } else if on("humblebundle.com") && path.starts_with("store/") {
        "humble"
    } else if on("alienwarearena.com")
        && (path.starts_with("ucf/show/") || path.starts_with("community-giveaways/"))
    {
        "alienware_giveaways"
    } else if on("prys.revadike.com") {
        "prys"
    } else {
        return None;
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub max_licenses_per_run: usize,
    pub max_keys_per_run: usize,
    pub store_interval_hours: u64,
    pub list_interval_hours: u64,
    pub new_giveaways_per_site: usize,
    pub max_threads_per_run: usize,
    pub keep_offers: usize,
}

/// One document read field by field, remembering every field that fell back to its default.
struct Doc<'a> {
    doc: &'a Value,
    fell_back: Vec<&'static str>,
}

impl Doc<'_> {
    fn at(&self, id: &str) -> Option<&Value> {
        id.split('.').try_fold(self.doc, |v, key| v.get(key))
    }

    fn bool(&mut self, id: &'static str, default: bool) -> bool {
        match self.at(id) {
            Some(Value::Bool(b)) => *b,
            _ => {
                self.fell_back.push(id);
                default
            }
        }
    }

    fn int(&mut self, id: &'static str, default: u64, min: u64, max: u64) -> u64 {
        match self.at(id).and_then(Value::as_u64) {
            Some(n) if (min..=max).contains(&n) => n,
            _ => {
                self.fell_back.push(id);
                default
            }
        }
    }
}

impl Settings {
    /// The settings in `doc`, and the ids of the fields that fell back to their default.
    pub fn from_doc(doc: &Value) -> (Self, Vec<&'static str>) {
        let mut d = Doc {
            doc,
            fell_back: Vec::new(),
        };
        let s = Settings {
            enabled: d.bool("pqpsteam.enabled", true),
            hunt_interval_minutes: d.int("pqpsteam.hunt_interval_minutes", 30, 30, 1440),
            notify_discord: d.bool("pqpsteam.notify_discord", false),
            create_owned_key_giveaways: d.bool("pqpsteam.stash.create_owned_key_giveaways", false),
            sources: Sources {
                gamerpower: d.bool("pqpsteam.sources.gamerpower", true),
                keylol: d.bool("pqpsteam.sources.keylol", true),
                dcinside: d.bool("pqpsteam.sources.dcinside", true),
                ruliweb: d.bool("pqpsteam.sources.ruliweb", true),
                quasarzone: d.bool("pqpsteam.sources.quasarzone", true),
                arca: d.bool("pqpsteam.sources.arca", true),
                clien: d.bool("pqpsteam.sources.clien", true),
                dungeonloot: d.bool("pqpsteam.sources.dungeonloot", true),
                steam_specials: d.bool("pqpsteam.sources.steam_specials", true),
                indiegamebundles: d.bool("pqpsteam.sources.indiegamebundles", true),
                cheapshark: d.bool("pqpsteam.sources.cheapshark", true),
            },
            stores: Stores {
                steam_licenses: d.bool("pqpsteam.stores.steam_licenses", true),
                steam_keys: d.bool("pqpsteam.stores.steam_keys", true),
                epic: d.bool("pqpsteam.stores.epic", true),
                epic_mobile: d.bool("pqpsteam.stores.epic_mobile", true),
                gog: d.bool("pqpsteam.stores.gog", true),
                indiegala: d.bool("pqpsteam.stores.indiegala", true),
                fanatical: d.bool("pqpsteam.stores.fanatical", true),
                unity: d.bool("pqpsteam.stores.unity", true),
                aliexpress: d.bool("pqpsteam.stores.aliexpress", true),
                alienware_keys: d.bool("pqpsteam.stores.alienware_keys", true),
                alienware_vault: d.bool("pqpsteam.stores.alienware_vault", true),
            },
            sites: Sites {
                gleam: d.bool("sites.gleam", true),
                giveawaysu: d.bool("sites.giveawaysu", true),
                givee: d.bool("sites.givee", true),
                keyhub: d.bool("sites.keyhub", true),
                opquests: d.bool("sites.opquests", true),
                opiumpulses: d.bool("sites.opiumpulses", true),
                indiedb: d.bool("sites.indiedb", true),
                freeru: d.bool("sites.freeru", true),
                sweepwidget: d.bool("sites.sweepwidget", true),
                giveawayhopper: d.bool("sites.giveawayhopper", true),
                grabfreegame: d.bool("sites.grabfreegame", true),
                bananatic: d.bool("sites.bananatic", true),
                gamesforfarm: d.bool("sites.gamesforfarm", true),
                keyjoker: d.bool("sites.keyjoker", true),
                freeanywhere: d.bool("sites.freeanywhere", true),
                humble: d.bool("sites.humble", true),
                alienware_giveaways: d.bool("sites.alienware_giveaways", true),
                prys: d.bool("sites.prys", true),
            },
            // Steam grants about 50 free licenses an hour and FreePackages spends up to 25 of them
            // every 90 minutes; too many failed key activations lock redemption for an hour; store
            // giveaways change at most daily, so a more frequent store pass would only add sign-ins.
            limits: Limits {
                max_licenses_per_run: d.int("pqpsteam.limits.max_licenses_per_run", 10, 0, 25)
                    as usize,
                max_keys_per_run: d.int("pqpsteam.limits.max_keys_per_run", 3, 0, 10) as usize,
                store_interval_hours: d.int("pqpsteam.limits.store_interval_hours", 6, 1, 48),
                list_interval_hours: d.int("pqpsteam.limits.list_interval_hours", 6, 1, 48),
                new_giveaways_per_site: d.int("pqpsteam.limits.new_giveaways_per_site", 3, 0, 20)
                    as usize,
                max_threads_per_run: d.int("pqpsteam.limits.max_threads_per_run", 12, 1, 50)
                    as usize,
                keep_offers: d.int("pqpsteam.limits.keep_offers", 200, 50, 1000) as usize,
            },
        };
        (s, d.fell_back)
    }

    /// The file at `path`, logging in one line what fell back to its default.
    pub fn load(path: &Path) -> Self {
        let doc = match std::fs::read_to_string(path) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(doc) => doc,
                Err(e) => {
                    println!("settings: {} unreadable ({e}); defaults", path.display());
                    return Self::default();
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("settings: no {}; defaults", path.display());
                return Self::default();
            }
            Err(e) => {
                println!("settings: {} unreadable ({e}); defaults", path.display());
                return Self::default();
            }
        };
        let (settings, fell_back) = Self::from_doc(&doc);
        if !fell_back.is_empty() {
            println!("settings: defaults for {}", fell_back.join(", "));
        }
        settings
    }

    /// Whether this hunt waits for a later timer run: `pqpsteam.timer` fires every 30 minutes, so
    /// a longer interval skips runs until it has passed, give or take half a timer step.
    pub fn hunt_too_soon(&self, last_run: u64, now: u64) -> bool {
        const TIMER_STEP: u64 = 30 * 60;
        let interval = self.hunt_interval_minutes * 60;
        interval > TIMER_STEP && now.saturating_sub(last_run) + TIMER_STEP / 2 < interval
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self::from_doc(&Value::Null).0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Every field the contract gives pqpsteam, with a valid value other than its default.
    fn changed() -> Value {
        json!({
            "schema_version": 1,
            "pqpsteam": {
                "enabled": false, "hunt_interval_minutes": 120, "notify_discord": true,
                "stash": { "create_owned_key_giveaways": true },
                "sources": { "gamerpower": false, "keylol": false, "dcinside": false, "ruliweb": false,
                    "quasarzone": false, "arca": false, "clien": false, "dungeonloot": false,
                    "steam_specials": false, "indiegamebundles": false, "cheapshark": false },
                "stores": { "steam_licenses": false, "steam_keys": false, "epic": false, "epic_mobile": false,
                    "gog": false, "indiegala": false, "fanatical": false, "unity": false, "aliexpress": false,
                    "alienware_keys": false, "alienware_vault": false },
                "limits": { "max_licenses_per_run": 25, "max_keys_per_run": 0, "store_interval_hours": 48,
                    "list_interval_hours": 1, "new_giveaways_per_site": 20, "max_threads_per_run": 1,
                    "keep_offers": 50 }
            },
            "sites": { "gleam": false, "giveawaysu": false, "givee": false, "keyhub": false, "opquests": false,
                "opiumpulses": false, "indiedb": false, "freeru": false, "sweepwidget": false,
                "giveawayhopper": false, "grabfreegame": false, "bananatic": false,
                "gamesforfarm": false, "keyjoker": false, "freeanywhere": false, "humble": false,
                "alienware_giveaways": false, "prys": false },
            "runner": { "enabled": false },
            "some_future_group": { "x": 1 }
        })
    }

    #[test]
    fn owned_key_giveaway_creation_is_opt_in() {
        assert!(!Settings::default().create_owned_key_giveaways);
    }

    #[test]
    fn every_field_is_read_from_the_file() {
        let (s, fell_back) = Settings::from_doc(&changed());
        assert!(fell_back.is_empty(), "{fell_back:?}");
        assert!(!s.enabled);
        assert_eq!(s.hunt_interval_minutes, 120);
        assert!(s.notify_discord);
        assert!(s.create_owned_key_giveaways);
        let off = |b: bool| !b;
        let so = s.sources;
        for (id, v) in [
            ("gamerpower", so.gamerpower),
            ("keylol", so.keylol),
            ("dcinside", so.dcinside),
            ("ruliweb", so.ruliweb),
            ("quasarzone", so.quasarzone),
            ("arca", so.arca),
            ("clien", so.clien),
            ("dungeonloot", so.dungeonloot),
            ("steam_specials", so.steam_specials),
            ("indiegamebundles", so.indiegamebundles),
            ("cheapshark", so.cheapshark),
        ] {
            assert!(off(v), "pqpsteam.sources.{id}");
        }
        let st = s.stores;
        for (id, v) in [
            ("steam_licenses", st.steam_licenses),
            ("steam_keys", st.steam_keys),
            ("epic", st.epic),
            ("epic_mobile", st.epic_mobile),
            ("gog", st.gog),
            ("indiegala", st.indiegala),
            ("fanatical", st.fanatical),
            ("unity", st.unity),
            ("aliexpress", st.aliexpress),
            ("alienware_keys", st.alienware_keys),
            ("alienware_vault", st.alienware_vault),
        ] {
            assert!(off(v), "pqpsteam.stores.{id}");
        }
        for id in [
            "gleam",
            "giveawaysu",
            "givee",
            "keyhub",
            "opquests",
            "opiumpulses",
            "indiedb",
            "freeru",
            "sweepwidget",
            "giveawayhopper",
            "grabfreegame",
            "bananatic",
            "gamesforfarm",
            "keyjoker",
            "freeanywhere",
            "humble",
            "alienware_giveaways",
            "prys",
        ] {
            assert!(!s.sites.get(id), "sites.{id}");
        }
        assert_eq!(
            s.limits,
            Limits {
                max_licenses_per_run: 25,
                max_keys_per_run: 0,
                store_interval_hours: 48,
                list_interval_hours: 1,
                new_giveaways_per_site: 20,
                max_threads_per_run: 1,
                keep_offers: 50,
            }
        );
    }

    #[test]
    fn no_file_and_bad_values_give_the_behaviour_before_the_file() {
        let defaults = Settings::load(Path::new("no/such/settings.json"));
        assert_eq!(defaults, Settings::default());
        assert!(defaults.enabled && !defaults.notify_discord);
        assert_eq!(defaults.hunt_interval_minutes, 30);
        assert_eq!(
            defaults.limits,
            Limits {
                max_licenses_per_run: 10,
                max_keys_per_run: 3,
                store_interval_hours: 6,
                list_interval_hours: 6,
                new_giveaways_per_site: 3,
                max_threads_per_run: 12,
                keep_offers: 200,
            }
        );

        let mut doc = changed();
        doc["pqpsteam"]["enabled"] = json!("false");
        doc["pqpsteam"]["hunt_interval_minutes"] = json!(10);
        doc["pqpsteam"]["limits"]["max_licenses_per_run"] = json!(26);
        doc["pqpsteam"]["limits"]["keep_offers"] = json!(120.5);
        doc["sites"]["gleam"] = json!(0);
        doc["pqpsteam"]["sources"]
            .as_object_mut()
            .unwrap()
            .remove("keylol");
        let (s, fell_back) = Settings::from_doc(&doc);
        assert_eq!(
            fell_back,
            [
                "pqpsteam.enabled",
                "pqpsteam.hunt_interval_minutes",
                "pqpsteam.sources.keylol",
                "sites.gleam",
                "pqpsteam.limits.max_licenses_per_run",
                "pqpsteam.limits.keep_offers",
            ]
        );
        assert!(s.enabled && s.sources.keylol && s.sites.gleam);
        assert_eq!(s.hunt_interval_minutes, 30);
        assert_eq!(s.limits.max_licenses_per_run, 10);
        assert_eq!(s.limits.keep_offers, 200);
        assert!(!s.sources.arca, "the other fields keep their values");
    }

    #[test]
    fn a_longer_hunt_interval_skips_timer_runs_until_it_has_passed() {
        let at = |minutes: u64| Settings {
            hunt_interval_minutes: minutes,
            ..Settings::default()
        };
        let last = 1_000_000;
        // The default never skips, however long the last run took.
        assert!(!at(30).hunt_too_soon(last, last + 60));
        assert!(at(60).hunt_too_soon(last, last + 28 * 60));
        assert!(!at(60).hunt_too_soon(last, last + 58 * 60));
        assert!(at(1440).hunt_too_soon(last, last + 23 * 3600));
    }

    #[test]
    fn each_site_switch_covers_its_pages() {
        let pages = [
            ("gleam", "https://gleam.io/abc/x"),
            ("giveawaysu", "https://giveaway.su/giveaway/view/1"),
            ("givee", "https://givee.club/en/event/1"),
            ("keyhub", "https://key-hub.eu/giveaway/1"),
            ("opquests", "https://opquests.com/quests/1"),
            ("opiumpulses", "https://www.opiumpulses.com/giveaways/abcde"),
            ("indiedb", "https://www.indiedb.com/giveaways/x"),
            ("freeru", "https://freeru.cc/en/games/giveaways/games/x"),
            ("sweepwidget", "https://sweepwidget.com/view/1-ab"),
            ("giveawayhopper", "https://giveawayhopper.com/c/x"),
            (
                "grabfreegame",
                "https://www.grabfreegame.com/giveaway/my-memory-of-us-steam-free-287/",
            ),
            ("bananatic", "https://www.bananatic.com/eu/giveaway/28/"),
            ("gamesforfarm", "https://give.gamesforfarm.com/game?n=209"),
            (
                "keyjoker",
                "https://www.keyjoker.com/giveaways/assassin-of-dombardos",
            ),
            ("freeanywhere", "https://freeanywhere.net/game/1"),
            ("humble", "https://www.humblebundle.com/store/x"),
            (
                "alienware_giveaways",
                "https://na.alienwarearena.com/ucf/show/1/x",
            ),
            (
                "alienware_giveaways",
                "https://www.alienwarearena.com/community-giveaways/2176900",
            ),
            ("prys", "https://prys.revadike.com/giveaway/?id=131"),
        ];
        for (key, url) in pages {
            assert_eq!(site_key(url), Some(key), "{url}");
        }
        assert_eq!(site_key("https://www.humblebundle.com/games/x"), None);
        assert_eq!(site_key("https://store.steampowered.com/app/1/"), None);
    }
}
