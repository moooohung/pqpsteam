use super::owner_keys::{Kind, OwnerKey};
use super::{
    Asf, KeptKey, Offer, STEAM_KEY, State, Status, key_id, mask, redact, redeem_keys, save_state,
};
use anyhow::{Context, Result, bail};
use data_encoding::{BASE32_NOPAD_NOCASE, BASE64};
use regex::Regex;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

pub(crate) const KEYS_FILE: &str = "steamgifts-keys.json";
pub(crate) const DEFAULT_SNAPSHOT: &str = "/var/lib/taskbot/steamgifts-orphan-keys.json";
// The owner requires at most two thread page reads per hour at this slow cadence.
pub(crate) const POLL_SECONDS: u64 = 30 * 60;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct CommentSeen {
    hash: String,
    first_seen: u64,
    last_seen: u64,
    deleted: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Vault {
    #[serde(skip)]
    path: std::path::PathBuf,
    #[serde(default)]
    pub(crate) keys: BTreeMap<String, KeptKey>,
    #[serde(default)]
    attempted: BTreeSet<String>,
    #[serde(default)]
    evidence: BTreeMap<String, u64>,
    #[serde(default)]
    used_ids: BTreeSet<String>,
    #[serde(default)]
    owner_used_hashes: BTreeSet<String>,
    #[serde(default)]
    offer_platform: BTreeMap<String, String>,
}

impl Vault {
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let mut vault = match std::fs::read_to_string(path) {
            Ok(raw) => {
                let value: serde_json::Value = serde_json::from_str(&raw)?;
                let mut vault: Self = if value.get("keys").is_some() {
                    serde_json::from_value(value)?
                } else {
                    Self {
                        keys: serde_json::from_value(value)?,
                        ..Self::default()
                    }
                };
                vault.path = path.into();
                vault
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self {
                path: path.into(),
                ..Self::default()
            },
            Err(error) => return Err(error.into()),
        };
        for kept in vault.keys.values() {
            if kept.refused {
                vault.attempted.insert(key_id(&kept.key));
            }
        }
        Ok(vault)
    }

    fn save(&self) -> Result<()> {
        use std::io::Write;
        let tmp = self.path.with_extension("json.tmp");
        let mut open = std::fs::OpenOptions::new();
        open.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        open.open(&tmp)?.write_all(&serde_json::to_vec(self)?)?;
        std::fs::rename(&tmp, &self.path)?;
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

    /// Removes every kept copy of a used key and remembers every used hash, including keys this
    /// vault has never held, so no later comment can insert or redeem one.
    pub(crate) fn apply_owner_used(&mut self, hashes: &BTreeSet<String>) -> Result<()> {
        let before = self.keys.len();
        self.keys
            .retain(|_, kept| !hashes.contains(&key_id(&kept.key)));
        let mut changed = self.keys.len() != before;
        for hash in hashes {
            changed |= self.owner_used_hashes.insert(hash.clone());
            changed |= self.attempted.insert(hash.clone());
        }
        if changed {
            self.save()?;
        }
        Ok(())
    }

    pub(crate) fn owner_keys(&self, offers: &[Offer]) -> Vec<OwnerKey> {
        self.keys
            .iter()
            .filter(|(_, kept)| kept.refused)
            .map(|(id, kept)| {
                let kind = kept.owner_kind.unwrap_or_else(|| {
                    match self.offer_platform.get(id).map(String::as_str) {
                        Some("gog") => Kind::Gog,
                        Some("steam") => Kind::SteamManual,
                        _ => offers
                            .iter()
                            .find(|offer| offer.id == *id)
                            .and_then(|offer| match offer.status {
                                Status::NotSteam if offer.detail.starts_with("GOG ") => {
                                    Some(Kind::Gog)
                                }
                                Status::NotSteam => Some(Kind::OtherPlatform),
                                Status::Failed => Some(Kind::SteamManual),
                                _ => None,
                            })
                            .unwrap_or(Kind::OtherPlatform),
                    }
                });
                OwnerKey {
                    id: id.clone(),
                    key: kept.key.clone(),
                    title: kept.title.clone(),
                    site: kept.source.clone(),
                    source_url: kept.url.clone(),
                    kind,
                    stashed_at: self.evidence.get(id).copied().unwrap_or_default(),
                    giveaway: crate::owner_keys::Giveaway {
                        state: crate::owner_keys::GiveawayState::Unsupported,
                        reason: None,
                        url: None,
                        manual_allowed: false,
                    },
                }
            })
            .collect()
    }

    pub(crate) fn keep_owned(&mut self, id: &str) -> Result<()> {
        if let Some(kept) = self.keys.get_mut(id) {
            kept.refused = true;
            kept.owner_kind = Some(crate::owner_keys::Kind::SteamAlreadyOwned);
            self.attempted.insert(key_id(&kept.key));
            self.save()?;
        }
        Ok(())
    }

    fn refuse(&mut self, id: &str) -> Result<()> {
        if let Some(kept) = self.keys.get_mut(id) {
            kept.refused = true;
            self.attempted.insert(key_id(&kept.key));
            self.save()?;
        }
        Ok(())
    }

    fn forget(&mut self, id: &str) -> Result<()> {
        if self.keys.remove(id).is_some() {
            self.evidence.remove(id);
            self.save()?;
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct RunnerComment {
    id: String,
    html: String,
}

#[derive(Deserialize)]
struct Snapshot {
    schema_version: u32,
    #[serde(default)]
    fetched_at: u64,
    complete: bool,
    comments: Vec<RunnerComment>,
}

struct ParsedComment {
    fetched_at: u64,
    id: String,
    author: String,
    created_at: u64,
    deleted: bool,
    text: String,
    hash: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    Steam,
    Gog,
    Epic,
    Origin,
    Uplay,
    Other,
}

impl Platform {
    fn label(self) -> &'static str {
        match self {
            Self::Steam => "Steam",
            Self::Gog => "GOG",
            Self::Epic => "Epic",
            Self::Origin => "Origin",
            Self::Uplay => "uPlay",
            Self::Other => "another platform",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Candidate {
    key: String,
    platform: Platform,
    kind: &'static str,
}

#[derive(Default, Debug)]
pub(crate) struct Report {
    pub(crate) comments: usize,
    pub(crate) changed: usize,
    pub(crate) queued: usize,
    pub(crate) attempted: usize,
    pub(crate) rate_limited: bool,
}

static SUMMARY: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(".comment__summary").unwrap());
static DESCRIPTION: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(".comment__display-state .comment__description, .comment__delete-state .comment__description").unwrap()
});
static PERMALINK: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a[href^=\"/go/comment/\"]").unwrap());
static TIMESTAMP: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(".comment__actions span[data-timestamp]").unwrap());
static DELETE_STATE: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(".comment__delete-state").unwrap());
static STEAM_KEY_FULL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Z0-9]{5}-[A-Z0-9]{5}-[A-Z0-9]{5}(?:-[A-Z0-9]{5}-[A-Z0-9]{5})?$").unwrap()
});
static SPACED_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Z0-9]{5}(?: [A-Z0-9]{5}){2,4}\b").unwrap());
static NAMED_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(GOG|Epic|Origin|uPlay)\b[^\n]{0,40}?\b([A-Z0-9]{4,}(?:-[A-Z0-9]{4,}){1,4}|[A-Z0-9]{12,25})\b").unwrap()
});
static KEYISH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z0-9?@#$%*_А-Яа-яЁё]{1,8}(?:[-_][A-Za-z0-9?@#$%*_А-Яа-яЁё]{1,8}){2,4}")
        .unwrap()
});
static CONTIGUOUS_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Za-z0-9А-Яа-яЁё]{15,25}\b").unwrap());
static BASE64_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9+/]{16,}={0,2}").unwrap());
static BASE32_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z2-7]{16,}={0,6}").unwrap());
static HEX_TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b[0-9A-Fa-f]{20,}\b").unwrap());
static BINARY_TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b[01]{8,}\b").unwrap());
static BRAILLE_RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\x{2800}-\x{28ff}]{4,}").unwrap());
static ENCODING_NAMES: LazyLock<[Regex; 7]> = LazyLock::new(|| {
    [
        r"(?i)base\s*-?\s*64",
        r"(?i)base\s*-?\s*32",
        r"(?i)hex",
        r"(?i)binary",
        r"(?i)rot\s*-?\s*13",
        r"(?i)three places further",
        r"(?i)vigen[eè]re",
    ]
    .map(|pattern| Regex::new(pattern).unwrap())
});
static ADJACENT_CLUE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9)]\(|\)[0-9(]").unwrap());
static DECODE_VERB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:decod|decrypt|deciph)\w*").unwrap());
static ADJACENT_NUMBERS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d\s+\d").unwrap());
static KEY_CONTINUES_AFTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*[-_]\s*(?:[A-Za-z0-9?@#$%*_]{5}\s*[-_]|[A-Za-z0-9?@#$%*_]*[?@#$%*_])").unwrap()
});
static KEY_CONTINUES_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:[-_]\s*[A-Za-z0-9?@#$%*_]{5}|[?@#$%*_][A-Za-z0-9?@#$%*_]*)\s*[-_]\s*$").unwrap()
});
static BRAILLE_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\x{2800}-\x{28ff}]+(?:-[\x{2800}-\x{28ff}]+){2,4}").unwrap());
static ARROW_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([A-Z0-9]{5}(?:-[A-Z0-9]{5}){2,4})\s*->\s*([A-Z0-9]{5}(?:-[A-Z0-9]{5}){2,4})")
        .unwrap()
});
static PUZZLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(base\s*64|base\s*32|hex(?:adecimal)?|binary|rot\s*13|caesar|cipher|vigenere|reverse|flip|swap|switch first|first and last|replace|substitution|atomic|chemical element|stands for|missing (?:character|letter|digit)|decrypt|decod|encod|braille|remove (?:all|the obvious)|delete last|strip lowercase|alphabet neighbour|riddle|puzzle|hint|clue)").unwrap()
});
const ENCODING_HINT_WORDS: &[&str] = &[
    "a",
    "and",
    "as",
    "ascii",
    "base32",
    "base64",
    "binary",
    "braille",
    "caesar",
    "cipher",
    "code",
    "decode",
    "decrypt",
    "encoded",
    "encoding",
    "enjoy",
    "fun",
    "gl",
    "good",
    "have",
    "here",
    "hex",
    "hexadecimal",
    "hf",
    "in",
    "is",
    "it",
    "key",
    "luck",
    "rot",
    "rot13",
    "13",
    "steam",
    "text",
    "thanks",
    "the",
    "this",
    "to",
    "use",
    "utf",
    "utf8",
    "8",
    "vigenere",
    "with",
    "your",
];
const TRANSFORM_HINT_WORDS: &[&str] = &[
    "a",
    "an",
    "and",
    "arithmetic",
    "atomic",
    "char",
    "character",
    "characters",
    "chemical",
    "code",
    "element",
    "enjoy",
    "fun",
    "gl",
    "good",
    "have",
    "here",
    "hf",
    "is",
    "it",
    "its",
    "just",
    "key",
    "keys",
    "letter",
    "letters",
    "luck",
    "number",
    "steam",
    "thanks",
    "the",
    "this",
    "to",
    "use",
    "word",
    "your",
];
static TRANSFORM_PHRASE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b(?:keys? in reverse|in reverse|reverse it|reversed the key|reverse the key|(?:switch|swap) first and last(?: character| char| letter)?|swap 1st and 2nd key char|strip lowercase(?: letters| characters)?|replace the russian letters with\s*"?-"?)"#).unwrap()
});
const ENCODING_CLUE_PHRASES: &[&str] = &[
    "two words you say after someone gave you something for free",
    "three places further",
    "d=a",
    "key is thank you",
    "key: thank you",
    "key = thank you",
    "key=thank you",
];
static USED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(already (?:used|claimed|taken|redeemed|activated)|(?:key|code) (?:is|was) (?:used|claimed|redeemed|activated)|invalid key|expired key|key (?:is|was) invalid)").unwrap()
});
static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(example|placeholder|key format|format\s*:|xxxxx|aaaaa|bbbbb|ccccc|00000)")
        .unwrap()
});
static PARENS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\(([^()]*)\)").unwrap());
static PLACEHOLDER_CLAUSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([?@#$%*_]{1,3})\s*(?:=|->|stands for|is)\s*([^\n;.]+)").unwrap()
});
static REPLACE_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)replace\s+(?:every\s+|all\s+)?(?:the\s+)?([A-Za-z0-9?@#$%*_]+)\s+(?:with|by)\s+([^\n;.]+)").unwrap()
});
static ARROW_SUBSTITUTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)([A-Za-z0-9])\s*(?:->|=>)\s*([A-Za-z0-9]+)").unwrap());
static EQUAL_SUBSTITUTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)([A-Za-z0-9])\s*=\s*([A-Za-z0-9]+)").unwrap());
static REMOVE_ALL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)remove\s+all\s+([A-Za-z0-9]+)").unwrap());
static ALPHABET_MAP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)abcdefghijklmnopqrstuvwxyz\s*(?:->|=>)\s*([a-z]{26})").unwrap()
});

fn normalized(text: &str) -> String {
    text.nfkc().filter(|c| !is_combining_mark(*c)).collect()
}

fn clean_lines(text: &str) -> String {
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_comment(raw: &RunnerComment, fetched_at: u64) -> Result<ParsedComment> {
    let document = Html::parse_fragment(&raw.html);
    let summary = document
        .select(&SUMMARY)
        .next()
        .context("SteamGifts comment has no comment__summary")?;
    let link = summary.select(&PERMALINK).next();
    let id = link
        .and_then(|a| a.value().attr("href"))
        .and_then(|href| href.rsplit('/').next())
        .or_else(|| summary.value().attr("id"))
        .unwrap_or(&raw.id)
        .to_string();
    if id.len() != 7 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        bail!("SteamGifts comment has an invalid permalink id");
    }
    let description = summary
        .select(&DESCRIPTION)
        .next()
        .context("SteamGifts comment has no description")?;
    let text = clean_lines(&description.text().collect::<String>());
    let author = summary
        .select(&scraper::Selector::parse(".comment__username").unwrap())
        .next()
        .map(|element| element.text().collect::<String>())
        .unwrap_or_default();
    let stamps: Vec<u64> = summary
        .select(&TIMESTAMP)
        .filter_map(|e| e.value().attr("data-timestamp"))
        .filter_map(|v| v.parse().ok())
        .collect();
    Ok(ParsedComment {
        fetched_at,
        id,
        author,
        created_at: stamps.first().copied().unwrap_or(fetched_at),
        deleted: summary.select(&DELETE_STATE).next().is_some(),
        text,
        hash: hex::encode(Sha256::digest(raw.html.as_bytes())),
    })
}

fn valid_key(key: &str) -> bool {
    if !STEAM_KEY_FULL.is_match(key) {
        return false;
    }
    let distinct: BTreeSet<char> = key.chars().filter(|c| *c != '-').collect();
    distinct.len() > 4
}

fn mentions_word(text: &str, needle: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case(needle))
}

fn platform_for(text: &str, line: &str) -> Platform {
    let lower = line.to_ascii_lowercase();
    let all = text.to_ascii_lowercase();
    for (needle, platform) in [
        ("gog", Platform::Gog),
        ("epic", Platform::Epic),
        ("origin", Platform::Origin),
        ("uplay", Platform::Uplay),
        ("spotkin", Platform::Other),
    ] {
        if mentions_word(&lower, needle) || mentions_word(&all, needle) {
            return platform;
        }
    }
    if lower.contains("not a steam key") || lower.contains("non-steam") {
        Platform::Other
    } else {
        Platform::Steam
    }
}

fn push_candidate(out: &mut Vec<Candidate>, candidate: Candidate) {
    if !out.iter().any(|c| c.key == candidate.key) {
        out.push(candidate);
    }
}

fn extract_direct(text: &str, platform: Platform, kind: &'static str) -> Vec<Candidate> {
    let posted = normalized(text);
    let text = posted.to_ascii_uppercase();
    let mut out = Vec::new();
    for captures in NAMED_CODE.captures_iter(&posted) {
        let platform = match captures[1].to_ascii_uppercase().as_str() {
            "GOG" => Platform::Gog,
            "EPIC" => Platform::Epic,
            "ORIGIN" => Platform::Origin,
            _ => Platform::Uplay,
        };
        push_candidate(
            &mut out,
            Candidate {
                key: captures[2].into(),
                platform,
                kind: "named non-Steam code",
            },
        );
    }
    for (line, posted_line) in text.lines().zip(posted.lines()) {
        if PLACEHOLDER.is_match(line) {
            continue;
        }
        let detected = platform_for(&text, line);
        let platform = if detected == Platform::Steam {
            platform
        } else {
            detected
        };
        for m in STEAM_KEY.find_iter(line) {
            if !continues_key(line, m.range()) && valid_key(m.as_str()) {
                push_candidate(
                    &mut out,
                    Candidate {
                        key: keep_posted(platform, m.as_str().into(), &posted_line[m.range()]),
                        platform,
                        kind,
                    },
                );
            }
        }
        for m in SPACED_KEY.find_iter(line) {
            let key = m.as_str().replace(' ', "-");
            if !continues_key(line, m.range()) && valid_key(&key) {
                push_candidate(
                    &mut out,
                    Candidate {
                        key: keep_posted(platform, key, &posted_line[m.range()]),
                        platform,
                        kind: "spaced key",
                    },
                );
            }
        }
    }
    out
}

fn continues_key(line: &str, range: std::ops::Range<usize>) -> bool {
    let before = &line[..range.start];
    let after = &line[range.end..];
    let hidden = |word: Option<&str>| {
        word.is_some_and(|word| {
            word.chars().count() == 5 && word.chars().any(|c| "?@#$%*_".contains(c))
        })
    };
    before.ends_with(['-', '_'])
        || after.starts_with(['-', '_'])
        || KEY_CONTINUES_BEFORE.is_match(before)
        || KEY_CONTINUES_AFTER.is_match(after)
        || hidden(before.split_whitespace().last())
        || hidden(after.split_whitespace().next())
}

fn keep_posted(platform: Platform, steam_form: String, posted: &str) -> String {
    if platform == Platform::Steam {
        steam_form
    } else {
        posted.to_string()
    }
}

fn eval_math(input: &str) -> Option<String> {
    let input = input
        .trim()
        .replace('×', "*")
        .replace('÷', "/")
        .replace('√', "sqrt")
        .replace("total of ", "");
    let input = Regex::new(r"(\d)[xX](\d)")
        .unwrap()
        .replace_all(&input, "$1*$2")
        .into_owned();
    if ADJACENT_NUMBERS.is_match(&input) {
        return None;
    }
    let compact: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    let mut tokens = Vec::new();
    let mut chars = compact.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            let mut number = c.to_string();
            while let Some(d) = chars.peek().filter(|d| d.is_ascii_digit()) {
                number.push(*d);
                chars.next();
            }
            tokens.push(number);
        } else if c.is_ascii_alphabetic() {
            let mut word = c.to_string();
            while let Some(d) = chars.peek().filter(|d| d.is_ascii_alphabetic()) {
                word.push(*d);
                chars.next();
            }
            tokens.push(word.to_ascii_lowercase());
        } else if "+-*/^()".contains(c) {
            tokens.push(c.to_string());
        } else {
            return None;
        }
    }
    let mut parser = MathParser { tokens, at: 0 };
    let value = parser.expression()?;
    if parser.at != parser.tokens.len() {
        return None;
    }
    u64::try_from(value).ok().map(|value| value.to_string())
}

struct MathParser {
    tokens: Vec<String>,
    at: usize,
}

impl MathParser {
    fn expression(&mut self) -> Option<i128> {
        let mut value = self.term()?;
        while self
            .tokens
            .get(self.at)
            .is_some_and(|t| t == "+" || t == "-")
        {
            let op = self.tokens[self.at].clone();
            self.at += 1;
            let right = self.term()?;
            value = if op == "+" {
                value.checked_add(right)?
            } else {
                value.checked_sub(right)?
            };
        }
        Some(value)
    }

    fn term(&mut self) -> Option<i128> {
        let mut value = self.unary()?;
        while self
            .tokens
            .get(self.at)
            .is_some_and(|t| t == "*" || t == "/")
        {
            let op = self.tokens[self.at].clone();
            self.at += 1;
            let right = self.unary()?;
            value = if op == "*" {
                value.checked_mul(right)?
            } else if right != 0 && value % right == 0 {
                value / right
            } else {
                return None;
            };
        }
        Some(value)
    }

    fn power(&mut self) -> Option<i128> {
        let mut value = self.primary()?;
        if self.tokens.get(self.at).is_some_and(|t| t == "^") {
            self.at += 1;
            let exponent = u32::try_from(self.unary()?).ok()?;
            value = value.checked_pow(exponent)?;
        }
        Some(value)
    }

    fn unary(&mut self) -> Option<i128> {
        if self.tokens.get(self.at).is_some_and(|t| t == "-") {
            self.at += 1;
            return self.unary()?.checked_neg();
        }
        if self.tokens.get(self.at).is_some_and(|t| t == "+") {
            self.at += 1;
            return self.unary();
        }
        self.power()
    }

    fn primary(&mut self) -> Option<i128> {
        match self.tokens.get(self.at)?.as_str() {
            "(" => {
                self.at += 1;
                let value = self.expression()?;
                if self.tokens.get(self.at).map(String::as_str) != Some(")") {
                    return None;
                }
                self.at += 1;
                Some(value)
            }
            "sqrt" => {
                self.at += 1;
                let value = u128::try_from(self.primary()?).ok()?;
                let root = value.isqrt();
                (root * root == value).then(|| i128::try_from(root).ok())?
            }
            token => {
                let value = token.parse::<i128>().ok()?;
                self.at += 1;
                Some(value)
            }
        }
    }
}

fn number_word(word: &str) -> Option<u64> {
    Some(match word.to_ascii_lowercase().as_str() {
        "zero" => 0,
        "one" => 1,
        "two" => 2,
        "three" => 3,
        "four" => 4,
        "five" => 5,
        "six" => 6,
        "seven" => 7,
        "eight" => 8,
        "nine" => 9,
        "ten" => 10,
        "eleven" => 11,
        "twelve" => 12,
        "thirteen" => 13,
        "fourteen" => 14,
        "fifteen" => 15,
        "sixteen" => 16,
        "seventeen" => 17,
        "eighteen" => 18,
        "nineteen" => 19,
        "twenty" => 20,
        "thirty" => 30,
        "forty" => 40,
        "fifty" => 50,
        "sixty" => 60,
        "seventy" => 70,
        "eighty" => 80,
        "ninety" => 90,
        _ => return None,
    })
}

fn word_math(input: &str) -> Option<String> {
    let mut words = Vec::new();
    for word in input.split_whitespace() {
        let lower = word.to_ascii_lowercase();
        let token = match lower.as_str() {
            "plus" => "+".to_string(),
            "minus" => "-".to_string(),
            "times" => "*".to_string(),
            _ => match number_word(&lower) {
                Some(number) => number.to_string(),
                None => word.to_string(),
            },
        };
        words.push(token);
    }
    eval_math(&words.join(" "))
}

fn atomic_number(name: &str) -> Option<u64> {
    const ELEMENTS: [&str; 118] = [
        "Hydrogen",
        "Helium",
        "Lithium",
        "Beryllium",
        "Boron",
        "Carbon",
        "Nitrogen",
        "Oxygen",
        "Fluorine",
        "Neon",
        "Sodium",
        "Magnesium",
        "Aluminum",
        "Silicon",
        "Phosphorus",
        "Sulfur",
        "Chlorine",
        "Argon",
        "Potassium",
        "Calcium",
        "Scandium",
        "Titanium",
        "Vanadium",
        "Chromium",
        "Manganese",
        "Iron",
        "Cobalt",
        "Nickel",
        "Copper",
        "Zinc",
        "Gallium",
        "Germanium",
        "Arsenic",
        "Selenium",
        "Bromine",
        "Krypton",
        "Rubidium",
        "Strontium",
        "Yttrium",
        "Zirconium",
        "Niobium",
        "Molybdenum",
        "Technetium",
        "Ruthenium",
        "Rhodium",
        "Palladium",
        "Silver",
        "Cadmium",
        "Indium",
        "Tin",
        "Antimony",
        "Tellurium",
        "Iodine",
        "Xenon",
        "Cesium",
        "Barium",
        "Lanthanum",
        "Cerium",
        "Praseodymium",
        "Neodymium",
        "Promethium",
        "Samarium",
        "Europium",
        "Gadolinium",
        "Terbium",
        "Dysprosium",
        "Holmium",
        "Erbium",
        "Thulium",
        "Ytterbium",
        "Lutetium",
        "Hafnium",
        "Tantalum",
        "Tungsten",
        "Rhenium",
        "Osmium",
        "Iridium",
        "Platinum",
        "Gold",
        "Mercury",
        "Thallium",
        "Lead",
        "Bismuth",
        "Polonium",
        "Astatine",
        "Radon",
        "Francium",
        "Radium",
        "Actinium",
        "Thorium",
        "Protactinium",
        "Uranium",
        "Neptunium",
        "Plutonium",
        "Americium",
        "Curium",
        "Berkelium",
        "Californium",
        "Einsteinium",
        "Fermium",
        "Mendelevium",
        "Nobelium",
        "Lawrencium",
        "Rutherfordium",
        "Dubnium",
        "Seaborgium",
        "Bohrium",
        "Hassium",
        "Meitnerium",
        "Darmstadtium",
        "Roentgenium",
        "Copernicium",
        "Nihonium",
        "Flerovium",
        "Moscovium",
        "Livermorium",
        "Tennessine",
        "Oganesson",
    ];
    let name = name.trim().to_ascii_lowercase();
    if name == "borum" {
        return Some(5);
    }
    if name == "bromum" {
        return Some(35);
    }
    if name == "aluminium" {
        return Some(13);
    }
    if name == "sulphur" {
        return Some(16);
    }
    if name == "caesium" {
        return Some(55);
    }
    ELEMENTS
        .iter()
        .position(|element| element.to_ascii_lowercase() == name)
        .map(|index| index as u64 + 1)
}

fn first_letter(text: &str) -> Option<char> {
    text.chars().find(|c| c.is_ascii_alphabetic())
}

fn ordinal_word(word: &str) -> Option<usize> {
    let lower = word.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "first" => 1,
        "second" => 2,
        "third" => 3,
        "fourth" => 4,
        "fifth" => 5,
        "sixth" => 6,
        "seventh" => 7,
        "eighth" => 8,
        "ninth" => 9,
        "tenth" => 10,
        "last" => return None,
        _ => {
            let digits = lower.trim_end_matches(|c| "stndrdth".contains(c));
            return digits.parse().ok();
        }
    };
    Some(mapped)
}

fn resolve_clue(phrase: &str, author: &str) -> Option<String> {
    let phrase = phrase
        .trim()
        .trim_start_matches(|c: char| "\"'“”:,;".contains(c))
        .trim_end_matches(|c: char| "\"'“”.,;:?".contains(c))
        .trim()
        .to_string();
    let lower = phrase.to_ascii_lowercase();
    if phrase.chars().count() <= 3 && phrase.chars().all(|c| c.is_ascii_alphanumeric()) {
        if number_word(&lower).is_some() || atomic_number(&lower).is_some() {
            return None;
        }
        return Some(phrase.to_ascii_uppercase());
    }
    if !phrase.is_empty() && phrase.chars().all(|c| c.is_ascii_digit()) {
        return Some(phrase);
    }
    if let Some(number) = atomic_number(&lower) {
        return Some(number.to_string());
    }
    if let Some(value) = number_word(&lower) {
        return Some(value.to_string());
    }
    let upper = |c: char| c.to_ascii_uppercase().to_string();
    let fixed = match lower.as_str() {
        "double u" => Some("W"),
        "reversed six" | "a reversed six" => Some("9"),
        "reversed nine" | "a reversed nine" => Some("6"),
        "number of hours in 2 days" => Some("48"),
        "number of days in a week" => Some("7"),
        "first letter of the alphabet" | "first letter of alphabet" | "first letter" => Some("A"),
        "last letter of the alphabet" | "last letter of alphabet" | "last letter" => Some("Z"),
        "second letter of the alphabet" | "second letter of alphabet" => Some("B"),
        "second to last letter of the alphabet" | "second to last letter of alphabet" => Some("Y"),
        "first letter of google's mother company" => Some("A"),
        _ => None,
    };
    if let Some(value) = fixed {
        return Some(value.into());
    }
    if matches!(
        lower.as_str(),
        "first letter of my nickname" | "first letter in my nickname"
    ) {
        return first_letter(author).map(upper);
    }
    if let Some(rest) = lower.strip_prefix("comes after ") {
        let mut chars = rest.trim().chars();
        let next = chars.next().filter(|c| c.is_ascii_alphanumeric())?;
        if chars.next().is_some() {
            return None;
        }
        return Some(((next.to_ascii_uppercase() as u8 + 1) as char).to_string());
    }
    let element = ["atomic number of ", "atomic number: "]
        .iter()
        .find_map(|prefix| lower.strip_prefix(prefix))
        .or_else(|| lower.strip_suffix("'s atomic number"))
        .or_else(|| lower.strip_suffix(" atomic number"));
    if let Some(name) = element {
        return atomic_number(name).map(|n| n.to_string());
    }
    if let Some((before, after)) = lower.split_once("chemical element") {
        if !after.trim().is_empty() {
            return None;
        }
        let ordinal = before.trim();
        let ordinal = ordinal.strip_prefix("the ").unwrap_or(ordinal);
        return ordinal_word(ordinal).map(|n| n.to_string());
    }
    for separator in [" letter of ", " letter in "] {
        let Some((ordinal, rest)) = lower.split_once(separator) else {
            continue;
        };
        let ordinal = ordinal.trim();
        let rest = rest.trim();
        if separator == " letter of "
            && matches!(rest, "the alphabet" | "alphabet" | "the english alphabet")
        {
            let index = ordinal_word(ordinal).filter(|index| (1..=26).contains(index))?;
            return Some(((b'A' + index as u8 - 1) as char).to_string());
        }
        let word = rest
            .strip_prefix("the word ")
            .or_else(|| rest.strip_prefix("word "))
            .or_else(|| rest.strip_prefix("the "))
            .unwrap_or(rest);
        if word.is_empty()
            || !word.chars().all(|c| c.is_ascii_alphanumeric())
            || CLUE_SOURCES.contains(&word)
        {
            return None;
        }
        let letter = if ordinal == "last" {
            word.chars().last()
        } else {
            word.chars().nth(ordinal_word(ordinal)?.checked_sub(1)?)
        };
        return letter.map(upper);
    }
    word_math(&lower)
}

const CLUE_SOURCES: [&str; 11] = [
    "developer",
    "publisher",
    "company",
    "name",
    "nickname",
    "site",
    "keyboard",
    "sentence",
    "alphabet",
    "game",
    "title",
];

fn resolve_parentheses(text: &str, author: &str) -> Option<String> {
    if ADJACENT_CLUE.is_match(text) {
        return None;
    }
    let attached = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '-' || c == '_');
    let mut out = String::new();
    let mut at = 0;
    for captures in PARENS.captures_iter(text) {
        let whole = captures.get(0)?;
        let before = text[..whole.start()].chars().next_back();
        let after = text[whole.end()..].chars().next();
        if !attached(before) && !attached(after) {
            continue;
        }
        if before == Some('(') || after == Some(')') {
            return None;
        }
        let clue = captures[1].trim();
        if clue.is_empty() || PLACEHOLDER_CLAUSE.is_match(clue) {
            continue;
        }
        out.push_str(&text[at..whole.start()]);
        out.push_str(&resolve_clue(clue, author)?);
        at = whole.end();
    }
    out.push_str(&text[at..]);
    Some(out)
}

fn placeholder_values(text: &str, author: &str) -> Option<BTreeMap<String, String>> {
    let mut values: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for captures in PLACEHOLDER_CLAUSE.captures_iter(text) {
        values
            .entry(captures[1].to_ascii_uppercase())
            .or_default()
            .insert(resolve_clue(&captures[2], author)?);
    }
    for captures in REPLACE_WORD.captures_iter(text) {
        let old = captures[1].to_ascii_uppercase();
        if !old.chars().all(|c| "?@#$%*_".contains(c)) {
            continue;
        }
        values
            .entry(old)
            .or_default()
            .insert(resolve_clue(&captures[2], author)?);
    }
    values
        .into_iter()
        .map(|(key, values)| {
            if values.len() != 1 {
                return None;
            }
            values.into_iter().next().map(|value| (key, value))
        })
        .collect()
}

fn substitutions(text: &str, author: &str) -> Option<Vec<(String, String)>> {
    let mut substitutions = Vec::new();
    for captures in REPLACE_WORD.captures_iter(text) {
        let old = captures[1].to_ascii_uppercase();
        if old.chars().all(|c| "?@#$%*_".contains(c)) {
            continue;
        }
        substitutions.push((old, resolve_clue(&captures[2], author)?));
    }
    let key_pairs: Vec<std::ops::Range<usize>> = ARROW_KEY
        .find_iter(&text.to_ascii_uppercase())
        .map(|m| m.range())
        .collect();
    for captures in ARROW_SUBSTITUTION.captures_iter(text) {
        let Some(whole) = captures.get(0) else {
            continue;
        };
        if key_pairs
            .iter()
            .any(|pair| pair.start <= whole.start() && whole.end() <= pair.end)
        {
            continue;
        }
        substitutions.push((
            captures[1].to_ascii_uppercase(),
            captures[2].to_ascii_uppercase(),
        ));
    }
    for captures in EQUAL_SUBSTITUTION.captures_iter(text) {
        substitutions.push((
            captures[1].to_ascii_uppercase(),
            captures[2].to_ascii_uppercase(),
        ));
    }
    for captures in REMOVE_ALL.captures_iter(text) {
        substitutions.push((captures[1].to_ascii_uppercase(), String::new()));
    }
    let mut rules: Vec<(String, String)> = Vec::new();
    for (old, new) in substitutions {
        if old.is_empty() {
            continue;
        }
        if rules.iter().any(|(known, _)| *known == old) {
            return None;
        }
        rules.push((old, new));
    }
    let order_matters = rules.iter().enumerate().any(|(i, (old, new))| {
        rules.iter().enumerate().any(|(j, (other, _))| {
            i != j && (new.contains(other.as_str()) || old.contains(other.as_str()))
        })
    });
    if order_matters {
        return None;
    }
    Some(rules)
}

fn apply_substitutions(token: &str, substitutions: &[(String, String)]) -> String {
    let mut token = token.to_string();
    for (old, new) in substitutions {
        if !old.is_empty() {
            token = token.replace(old, new);
        }
    }
    token
}

fn reverse(token: &str) -> String {
    token.chars().rev().collect()
}

fn swap_edges(token: &str) -> String {
    let mut chars: Vec<char> = token.chars().collect();
    let len = chars.len();
    if len > 1 {
        chars.swap(0, len - 1);
    }
    chars.into_iter().collect()
}

fn swap_first_two(token: &str) -> String {
    let mut chars: Vec<char> = token.chars().collect();
    if chars.len() > 1 {
        chars.swap(0, 1);
    }
    chars.into_iter().collect()
}

fn transform_candidates(text: &str, author: &str) -> Option<Vec<Candidate>> {
    let unresolved = normalized(text);
    let text = resolve_parentheses(&unresolved, author)?;
    let placeholders = placeholder_values(&text, author)?;
    let substitutions = substitutions(&text, author)?;
    let operations = substitutions.len()
        + TRANSFORM_PHRASE.find_iter(&text).count()
        + usize::from(!placeholders.is_empty() || PLACEHOLDER_CLAUSE.is_match(&text))
        + usize::from(text != unresolved);
    if operations > 1 {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let reverse_keys = (lower.contains("in reverse")
        || lower.contains("reverse it")
        || lower.contains("key in reverse")
        || lower.contains("keys in reverse")
        || lower.contains("reversed the key")
        || lower.contains("reverse the key"))
        && !lower.contains("reversed six")
        && !lower.contains("reversed nine");
    let swap_edges_keys =
        lower.contains("switch first and last") || lower.contains("swap first and last");
    let swap_first_two_keys = lower.contains("swap 1st and 2nd key char");
    let strip_lower = lower.contains("strip lowercase");
    let russian = lower.contains("russian letters") && lower.contains("replace");
    let platform = platform_for(&text, &text);
    let mut out = Vec::new();
    let mut used: Vec<std::ops::Range<usize>> = Vec::new();
    let mut line_start = 0;

    for raw_line in text.split_inclusive('\n') {
        let start = line_start;
        line_start += raw_line.len();
        let line = raw_line.trim_end_matches(['\n', '\r']);
        let mut line_placeholders = placeholders.clone();
        line_placeholders.extend(placeholder_values(line, author)?);
        if line_placeholders.values().any(|value| {
            substitutions
                .iter()
                .any(|(old, _)| value.to_ascii_uppercase().contains(old.as_str()))
        }) {
            return None;
        }
        let mut ordered_placeholders: Vec<(&String, &String)> = line_placeholders.iter().collect();
        ordered_placeholders.sort_by_key(|(old, _)| std::cmp::Reverse(old.len()));
        if reverse_keys && let Some(captures) = ARROW_KEY.captures(&line.to_ascii_uppercase()) {
            if reverse(&captures[1]) == captures[2] {
                if let Some(whole) = captures.get(0) {
                    used.push(start + whole.start()..start + whole.end());
                }
                push_candidate(
                    &mut out,
                    Candidate {
                        key: captures[2].to_string(),
                        platform: platform_for(&text, line),
                        kind: "reverse pair",
                    },
                );
            }
            continue;
        }
        for m in KEYISH.find_iter(line) {
            let token = m.as_str();
            let original = token.to_string();
            let mut token = apply_substitutions(&token.to_ascii_uppercase(), &substitutions);
            for (old, new) in &ordered_placeholders {
                token = token.replace(old.as_str(), new.as_str());
            }
            if strip_lower {
                token = token.chars().filter(|c| !c.is_ascii_lowercase()).collect();
            }
            if russian {
                token = token
                    .chars()
                    .map(|c| if ('А'..='я').contains(&c) { '-' } else { c })
                    .collect();
            }
            if swap_first_two_keys {
                token = swap_first_two(&token);
            } else if swap_edges_keys {
                token = swap_edges(&token);
            }
            if reverse_keys {
                token = reverse(&token);
            }
            let token = token.to_ascii_uppercase();
            if !continues_key(line, m.range()) && valid_key(&token) {
                used.push(start + m.start()..start + m.end());
                let changed = token != original.to_ascii_uppercase()
                    || !unresolved.to_ascii_uppercase().contains(&token);
                let platform = platform_for(&text, line);
                push_candidate(
                    &mut out,
                    Candidate {
                        key: if platform == Platform::Steam || changed {
                            token
                        } else {
                            original
                        },
                        platform,
                        kind: if changed {
                            "character puzzle"
                        } else {
                            "plain key"
                        },
                    },
                );
            }
        }
        for m in SPACED_KEY.find_iter(&line.to_ascii_uppercase()) {
            let token = m.as_str().replace(' ', "-");
            if !continues_key(line, m.range()) && valid_key(&token) {
                used.push(start + m.start()..start + m.end());
                let platform = platform_for(&text, line);
                push_candidate(
                    &mut out,
                    Candidate {
                        key: keep_posted(platform, token, &line[m.range()]),
                        platform,
                        kind: "spaced key",
                    },
                );
            }
        }
    }
    if russian {
        for m in CONTIGUOUS_KEY.find_iter(&text) {
            let token: String = m
                .as_str()
                .chars()
                .map(|c| if ('А'..='я').contains(&c) { '-' } else { c })
                .collect();
            if valid_key(&token) {
                used.push(m.range());
                push_candidate(
                    &mut out,
                    Candidate {
                        key: token,
                        platform,
                        kind: "Cyrillic separators",
                    },
                );
            }
        }
    }
    let transformed = out
        .iter()
        .any(|candidate| !matches!(candidate.kind, "plain key" | "spaced key"));
    if transformed && !instructions_are_all_understood(&without_spans(&text, &used)) {
        return None;
    }
    Some(out)
}

fn instructions_are_all_understood(text: &str) -> bool {
    let mut rest = text.to_string();
    for instruction in [
        &*TRANSFORM_PHRASE,
        &*PLACEHOLDER_CLAUSE,
        &*REPLACE_WORD,
        &*REMOVE_ALL,
        &*ARROW_SUBSTITUTION,
        &*EQUAL_SUBSTITUTION,
    ] {
        rest = instruction.replace_all(&rest, " ").into_owned();
    }
    let rest = rest.to_ascii_lowercase();
    rest.is_ascii()
        && rest
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty())
            .all(|word| TRANSFORM_HINT_WORDS.contains(&word))
}

fn rot13(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'a'..='m' => (c as u8 + 13) as char,
            'n'..='z' => (c as u8 - 13) as char,
            'A'..='M' => (c as u8 + 13) as char,
            'N'..='Z' => (c as u8 - 13) as char,
            _ => c,
        })
        .collect()
}

fn caesar(text: &str, shift: i32) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphabetic() {
                let base = if c.is_ascii_uppercase() { 'A' } else { 'a' } as i32;
                ((((c as i32 - base + shift) % 26 + 26) % 26) + base) as u8 as char
            } else {
                c
            }
        })
        .collect()
}

fn vigenere_decrypt(text: &str, key: &str) -> String {
    let key: Vec<u8> = key.bytes().map(|b| b.to_ascii_uppercase()).collect();
    let mut at = 0;
    text.chars()
        .map(|c| {
            if !c.is_ascii_alphabetic() {
                return c;
            }
            let base = if c.is_ascii_uppercase() { 'A' } else { 'a' } as u8;
            let shift = key[at % key.len()] - b'A';
            at += 1;
            (((c as u8 - base + 26 - shift) % 26) + base) as char
        })
        .collect()
}

fn braille(text: &str) -> String {
    const LETTERS: [char; 26] = [
        '⠁', '⠃', '⠉', '⠙', '⠑', '⠋', '⠛', '⠓', '⠊', '⠚', '⠅', '⠇', '⠍', '⠝', '⠕', '⠏', '⠟', '⠗',
        '⠎', '⠞', '⠥', '⠧', '⠺', '⠭', '⠽', '⠵',
    ];
    text.chars()
        .map(|c| {
            if !('\u{2800}'..='\u{28ff}').contains(&c) {
                return c;
            }
            LETTERS
                .iter()
                .position(|letter| *letter == c)
                .map(|index| (b'A' + index as u8) as char)
                .unwrap_or(c)
        })
        .collect()
}

fn encoded_candidates(text: &str, author: &str) -> Option<Vec<Candidate>> {
    let text = normalized(text);
    let lower = text.to_ascii_lowercase();
    let platform = platform_for(&text, &text);
    let use_base64 = lower.contains("base64");
    let use_base32 = lower.contains("base32");
    let use_hex = lower.contains("hex");
    let use_binary = lower.contains("binary");
    let use_rot13 = lower.contains("rot13") || lower.contains("rot 13");
    let use_caesar = lower.contains("three places further") && lower.contains("d=a");
    let use_vigenere = lower.contains("vigenere")
        && ENCODING_CLUE_PHRASES
            .iter()
            .filter(|phrase| phrase.contains("thank you") || phrase.starts_with("two words"))
            .any(|phrase| lower.contains(phrase));
    let alphabet = ALPHABET_MAP.captures(&text);
    let use_braille = BRAILLE_RUN.is_match(&text);
    let families = [
        use_base64,
        use_base32,
        use_hex,
        use_binary,
        use_rot13,
        use_caesar,
        use_vigenere,
        alphabet.is_some(),
        use_braille,
    ]
    .into_iter()
    .filter(|used| *used)
    .count();
    let repeated = ENCODING_NAMES
        .iter()
        .any(|name| name.find_iter(&text).count() > 1)
        || DECODE_VERB.find_iter(&text).count() > 1;
    if families > 1 || repeated {
        return None;
    }
    let mut found = Decoded::default();
    let mut checked = text.clone();
    if use_base64 {
        for m in BASE64_TOKEN.find_iter(&text) {
            if let Ok(bytes) = BASE64.decode(m.as_str().as_bytes()) {
                found.take(
                    m.range(),
                    &String::from_utf8_lossy(&bytes),
                    platform,
                    "base64",
                );
            }
        }
    }
    if use_base32 {
        for m in BASE32_TOKEN.find_iter(&text) {
            let token = m.as_str().trim_end_matches('=');
            if let Ok(bytes) = BASE32_NOPAD_NOCASE.decode(token.as_bytes()) {
                found.take(
                    m.range(),
                    &String::from_utf8_lossy(&bytes),
                    platform,
                    "base32",
                );
            }
        }
    }
    if use_hex {
        for m in HEX_TOKEN.find_iter(&text) {
            if let Ok(bytes) = hex::decode(m.as_str()) {
                found.take(m.range(), &String::from_utf8_lossy(&bytes), platform, "hex");
            }
        }
    }
    if use_binary {
        for m in BINARY_TOKEN.find_iter(&text) {
            let token = m.as_str();
            if token.len() % 8 != 0 {
                continue;
            }
            let bytes: Vec<u8> = token
                .as_bytes()
                .chunks_exact(8)
                .map(|bits| {
                    u8::from_str_radix(std::str::from_utf8(bits).unwrap_or_default(), 2)
                        .unwrap_or(0)
                })
                .collect();
            found.take(
                m.range(),
                &String::from_utf8_lossy(&bytes),
                platform,
                "binary",
            );
        }
    }
    if use_rot13 {
        for m in KEYISH.find_iter(&text) {
            found.take(m.range(), &rot13(m.as_str()), platform, "rot13");
        }
    }
    if use_caesar {
        for m in KEYISH.find_iter(&text) {
            found.take(m.range(), &caesar(m.as_str(), -3), platform, "caesar");
        }
    }
    if use_vigenere {
        checked = resolve_parentheses(&text, author)?;
        for m in KEYISH.find_iter(&checked) {
            found.take(
                m.range(),
                &vigenere_decrypt(m.as_str(), "THANKYOU"),
                platform,
                "vigenere",
            );
        }
    }
    if let Some(captures) = alphabet {
        let cipher = captures[1].to_ascii_lowercase();
        if let Some(map) = captures.get(0) {
            found.consumed.push(map.range());
        }
        for m in KEYISH.find_iter(&text) {
            let decoded: String = m
                .as_str()
                .chars()
                .map(|c| match cipher.find(c.to_ascii_lowercase()) {
                    Some(index) => (b'a' + index as u8) as char,
                    None => c,
                })
                .collect();
            found.take(m.range(), &decoded, platform, "cipher alphabet");
        }
    }
    if use_braille {
        for m in BRAILLE_KEY.find_iter(&text) {
            found.take(m.range(), &braille(m.as_str()), platform, "braille");
        }
    }
    if found.unclear {
        return None;
    }
    if !found.out.is_empty() && !residue_is_hint(&without_spans(&checked, &found.consumed)) {
        return None;
    }
    Some(found.out)
}

#[derive(Default)]
struct Decoded {
    out: Vec<Candidate>,
    consumed: Vec<std::ops::Range<usize>>,
    unclear: bool,
}

impl Decoded {
    fn take(
        &mut self,
        span: std::ops::Range<usize>,
        decoded: &str,
        platform: Platform,
        kind: &'static str,
    ) {
        let found = extract_direct(decoded, platform, kind);
        if found.is_empty() {
            return;
        }
        let mut rest = decoded.to_ascii_uppercase();
        for candidate in &found {
            rest = rest.replace(&candidate.key.to_ascii_uppercase(), " ");
        }
        if !residue_is_hint(&rest) {
            self.unclear = true;
        }
        self.consumed.push(span);
        for candidate in found {
            push_candidate(&mut self.out, candidate);
        }
    }
}

fn without_spans(text: &str, spans: &[std::ops::Range<usize>]) -> String {
    let mut spans = spans.to_vec();
    spans.sort_by_key(|span| span.start);
    let mut out = String::new();
    let mut at = 0;
    for span in spans {
        if span.start >= at {
            out.push_str(&text[at..span.start]);
            out.push(' ');
        }
        at = at.max(span.end);
    }
    out.push_str(&text[at..]);
    out
}

fn residue_is_hint(text: &str) -> bool {
    let mut rest = text.to_ascii_lowercase();
    for phrase in ENCODING_CLUE_PHRASES {
        rest = rest.replace(phrase, " ");
    }
    rest.is_ascii()
        && rest
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty())
            .all(|word| ENCODING_HINT_WORDS.contains(&word))
}

fn solve(text: &str, author: &str) -> Vec<Candidate> {
    let text = normalized(text);
    let Some(mut out) = encoded_candidates(&text, author) else {
        return Vec::new();
    };
    if out.is_empty() {
        let Some(transformed) = transform_candidates(&text, author) else {
            return Vec::new();
        };
        out = transformed;
    }
    if PUZZLE.is_match(&text) {
        out.retain(|candidate| candidate.kind != "plain key" && candidate.kind != "spaced key");
    }
    if out.is_empty() && !PUZZLE.is_match(&text) {
        out.extend(extract_direct(&text, Platform::Steam, "plain key"));
    }
    let mut seen = BTreeSet::new();
    out.retain(|candidate| seen.insert(candidate.key.clone()));
    if out.len() > 1 {
        return Vec::new();
    }
    out.retain(|candidate| {
        candidate.kind != "plain key"
            || !PUZZLE.is_match(&text)
            || extract_direct(&text, Platform::Steam, "plain key").len() == 1
    });
    out
}

pub(crate) const OFFER_PREFIX: &str = "steamgifts-orphan:";

fn offer_id(comment_id: &str, key: &str) -> String {
    format!("{OFFER_PREFIX}{comment_id}:{}", &key_id(key)[..8])
}

fn puzzle_offer_id(comment_id: &str) -> String {
    format!("steamgifts-orphan:{comment_id}:puzzle")
}

fn title(_text: &str) -> String {
    "SteamGifts orphan key".into()
}

fn upsert_offer(state: &mut State, offer: Offer) {
    if let Some(existing) = state.offers.iter_mut().find(|o| o.id == offer.id) {
        *existing = offer;
    } else {
        state.offers.push(offer);
    }
}

/// A kept code the owner marked used, so a comment read again never brings it back.
fn owner_used(vault: &Vault, id: &str, hash: &str) -> bool {
    !vault.keys.contains_key(id) && vault.owner_used_hashes.contains(hash)
}

fn queue_candidate(
    state: &mut State,
    vault: &mut Vault,
    comment: &ParsedComment,
    candidate: Candidate,
    used: bool,
    dry_run: bool,
) -> Result<bool> {
    let id = offer_id(&comment.id, &candidate.key);
    if vault.used_ids.contains(&id) {
        return Ok(false);
    }
    let url = format!("https://www.steamgifts.com/go/comment/{}", comment.id);
    let mut offer = state
        .offers
        .iter()
        .find(|o| o.id == id)
        .cloned()
        .unwrap_or_else(|| {
            Offer::new(
                id.clone(),
                "SteamGifts",
                title(&comment.text),
                url.clone(),
                Status::NeedsYou,
                String::new(),
            )
        });
    offer.url = url;
    offer.title = title(&comment.text);
    offer.keys = vec![mask(&candidate.key)];
    let hash = key_id(&candidate.key);
    if !dry_run {
        vault.offer_platform.insert(
            id.clone(),
            if candidate.platform == Platform::Steam {
                "steam".into()
            } else {
                match candidate.platform {
                    Platform::Gog => "gog".into(),
                    _ => "other".into(),
                }
            },
        );
    }
    let attempted =
        state.steamgifts_attempted_keys.contains(&hash) || vault.attempted.contains(&hash);
    if candidate.platform != Platform::Steam {
        if let Some(kept) = vault.keys.get_mut(&id) {
            kept.owner_kind = Some(if candidate.platform == Platform::Gog {
                Kind::Gog
            } else {
                Kind::OtherPlatform
            });
        }
        offer.status = Status::NotSteam;
        offer.detail = format!(
            "{} code needs manual redemption; pqpsteam only redeems Steam keys",
            candidate.platform.label()
        );
        if !dry_run && !owner_used(vault, &id, &hash) {
            if !vault.keys.contains_key(&id) {
                vault
                    .keys
                    .insert(id.clone(), KeptKey::of(&offer, &candidate.key));
            }
            vault.refuse(&id)?;
        }
        upsert_offer(state, offer);
        return Ok(false);
    }
    if used {
        offer.status = Status::Failed;
        offer.detail = "comment says the key was already used or claimed; not sent to Steam".into();
        if !dry_run && !owner_used(vault, &id, &hash) {
            if !vault.keys.contains_key(&id) {
                vault
                    .keys
                    .insert(id.clone(), KeptKey::of(&offer, &candidate.key));
            }
            vault.refuse(&id)?;
        }
        upsert_offer(state, offer);
        return Ok(false);
    }
    if attempted {
        offer.status = if state.tried_keys.contains(&key_id(&candidate.key)) {
            Status::Owned
        } else {
            Status::Failed
        };
        offer.detail = "key already attempted; automatic retry is disabled".into();
        upsert_offer(state, offer);
        return Ok(false);
    }
    offer.status = Status::NeedsYou;
    offer.detail = format!("SteamGifts orphan key ({})", candidate.kind);
    if !dry_run {
        if !vault.keys.contains_key(&id) {
            vault
                .keys
                .insert(id.clone(), KeptKey::of(&offer, &candidate.key));
        }
        if let Some(kept) = vault.keys.get_mut(&id) {
            kept.refused = false;
        }
        vault.evidence.insert(id.clone(), comment.fetched_at);
        vault.save()?;
    }
    upsert_offer(state, offer);
    Ok(true)
}

fn fresh(fetched_at: u64) -> bool {
    fetched_at != 0 && super::now().saturating_sub(fetched_at) <= POLL_SECONDS
}

fn process_snapshot(
    snapshot: &Snapshot,
    asf: &Asf,
    state: &mut State,
    state_path: &Path,
    vault: &mut Vault,
    keys_left: &mut usize,
    key_rate_limited: &mut bool,
    dry_run: bool,
    report: &mut Report,
) -> Result<()> {
    let mut comments = Vec::new();
    for raw in &snapshot.comments {
        comments.push(parse_comment(raw, snapshot.fetched_at)?);
        report.comments += 1;
    }
    comments.sort_by_key(|comment| std::cmp::Reverse(comment.created_at));
    let observed: BTreeSet<String> = comments
        .iter()
        .filter(|comment| !comment.deleted)
        .map(|comment| format!("steamgifts-orphan:{}:", comment.id))
        .collect();
    for comment in comments {
        let previous = state.steamgifts_comments.get(&comment.id);
        if previous.is_some_and(|old| old.hash == comment.hash && old.deleted == comment.deleted) {
            if fresh(comment.fetched_at) {
                let prefix = format!("steamgifts-orphan:{}:", comment.id);
                let ids: Vec<String> = vault
                    .evidence
                    .keys()
                    .filter(|id| id.starts_with(&prefix))
                    .cloned()
                    .collect();
                for id in ids {
                    if let Some(at) = vault.evidence.get_mut(&id) {
                        *at = comment.fetched_at;
                    }
                }
                if !dry_run {
                    vault.save()?;
                }
            }
            continue;
        }
        report.changed += 1;
        let now = super::now();
        state.steamgifts_comments.insert(
            comment.id.clone(),
            CommentSeen {
                hash: comment.hash.clone(),
                first_seen: previous.map_or(now, |old| old.first_seen),
                last_seen: now,
                deleted: comment.deleted,
            },
        );
        if comment.deleted {
            let prefix = format!("steamgifts-orphan:{}:", comment.id);
            let removed: Vec<String> = vault
                .keys
                .keys()
                .filter(|id| id.starts_with(&prefix))
                .cloned()
                .collect();
            for id in removed {
                vault.refuse(&id)?;
            }
            for offer in state.offers.iter_mut().filter(|offer| {
                offer.id.starts_with(&prefix)
                    && matches!(
                        offer.status,
                        Status::NeedsYou | Status::Notified | Status::Tracking
                    )
            }) {
                offer.status = Status::NotFree;
                offer.detail = "SteamGifts comment was deleted; no key was sent".into();
            }
            continue;
        }
        let candidates = solve(&comment.text, &comment.author);
        let prefix = format!("steamgifts-orphan:{}:", comment.id);
        let current_ids: BTreeSet<String> = candidates
            .iter()
            .map(|candidate| offer_id(&comment.id, &candidate.key))
            .collect();
        let removed: Vec<String> = vault
            .keys
            .keys()
            .filter(|id| id.starts_with(&prefix) && !current_ids.contains(*id))
            .cloned()
            .collect();
        for id in removed {
            vault.refuse(&id)?;
        }
        for offer in state.offers.iter_mut().filter(|offer| {
            offer.id.starts_with(&prefix)
                && !current_ids.contains(&offer.id)
                && matches!(
                    offer.status,
                    Status::NeedsYou | Status::Notified | Status::Tracking
                )
        }) {
            offer.status = Status::NotFree;
            offer.detail = "SteamGifts comment was edited and this key is no longer present".into();
        }
        if candidates.is_empty() {
            if PUZZLE.is_match(&comment.text) {
                let id = puzzle_offer_id(&comment.id);
                let offer = Offer::new(
                    id.clone(),
                    "SteamGifts",
                    title(&comment.text),
                    format!("https://www.steamgifts.com/go/comment/{}", comment.id),
                    Status::NeedsYou,
                    "puzzle has no deterministic local solver; manual review required".into(),
                );
                upsert_offer(state, offer);
            }
            continue;
        }
        for candidate in candidates {
            if queue_candidate(
                state,
                vault,
                &comment,
                candidate,
                USED.is_match(&comment.text),
                dry_run,
            )? {
                report.queued += 1;
            }
        }
    }

    let mut pending: Vec<(String, KeptKey, u64)> = vault
        .keys
        .iter()
        .filter(|(_, kept)| !kept.refused)
        .map(|(id, kept)| {
            let first_seen = state
                .offers
                .iter()
                .find(|offer| offer.id == *id)
                .map_or(0, |offer| offer.first_seen);
            (id.clone(), kept.clone(), first_seen)
        })
        .collect();
    pending.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.0.cmp(&a.0)));
    for (id, kept, _) in pending {
        if !observed
            .iter()
            .any(|prefix| id.starts_with(prefix.as_str()))
            || !fresh(vault.evidence.get(&id).copied().unwrap_or_default())
        {
            if let Some(offer) = state.offers.iter_mut().find(|offer| offer.id == id) {
                offer.status = Status::Tracking;
                offer.detail = "waiting for a fresh browser observation of this comment".into();
            }
            continue;
        }
        if *keys_left == 0 || *key_rate_limited {
            break;
        }
        if dry_run {
            report.attempted += 1;
            continue;
        }
        let hash = key_id(&kept.key);
        if state.steamgifts_attempted_keys.contains(&hash) || vault.attempted.contains(&hash) {
            vault.refuse(&id)?;
            if let Some(offer) = state.offers.iter_mut().find(|offer| offer.id == id) {
                offer.status = Status::Failed;
                offer.detail = "key already attempted; automatic retry is disabled".into();
            }
            save_state(state_path, state)?;
            continue;
        }
        if state.tried_keys.contains(&hash) {
            vault.keep_owned(&id)?;
            if let Some(offer) = state.offers.iter_mut().find(|offer| offer.id == id) {
                offer.status = Status::Owned;
                offer.detail = "key was already registered on Steam".into();
            }
            save_state(state_path, state)?;
            continue;
        }
        state.steamgifts_attempted_keys.insert(hash.clone());
        vault.attempted.insert(hash);
        save_state(state_path, state)?;
        vault.save()?;
        vault.refuse(&id)?;
        report.attempted += 1;
        let source = state
            .offers
            .iter()
            .find(|offer| offer.id == id)
            .cloned()
            .unwrap_or_else(|| {
                Offer::new(
                    id.clone(),
                    &kept.source,
                    kept.title.clone(),
                    kept.url.clone(),
                    Status::NeedsYou,
                    String::new(),
                )
            });
        let redeemed = match redeem_keys(
            asf,
            state,
            &source,
            std::slice::from_ref(&kept.key),
            keys_left,
            key_rate_limited,
            false,
        ) {
            Ok(redeemed) => redeemed,
            Err(error) => {
                vault.refuse(&id)?;
                if let Some(offer) = state.offers.iter_mut().find(|offer| offer.id == id) {
                    offer.status = Status::Failed;
                    offer.detail = redact(&format!("ASF command failed: {error:#}"));
                }
                save_state(state_path, state)?;
                continue;
            }
        };
        let (status, detail) = if redeemed.retry {
            vault.refuse(&id)?;
            if let Some(offer) = state.offers.iter_mut().find(|offer| offer.id == id) {
                offer.status = Status::Failed;
                offer.detail = "Steam rate limited the key; automatic retry is disabled".into();
            }
            (Status::Failed, String::new())
        } else {
            let status = redeemed.status();
            let detail = redeemed.details.join("\n");
            if status == Status::Failed {
                vault.refuse(&id)?;
            } else if status == Status::Owned {
                vault.keep_owned(&id)?;
            } else {
                vault.forget(&id)?;
            }
            (status, detail)
        };
        if let Some(offer) = state.offers.iter_mut().find(|offer| offer.id == id) {
            offer.status = status;
            if !detail.is_empty() {
                offer.detail = detail;
            }
        }
        save_state(state_path, state)?;
    }
    if *keys_left == 0 && !*key_rate_limited {
        for (id, kept) in &vault.keys {
            if kept.refused {
                continue;
            }
            if let Some(offer) = state.offers.iter_mut().find(|offer| offer.id == *id)
                && matches!(
                    offer.status,
                    Status::NeedsYou | Status::Notified | Status::Tracking
                )
            {
                offer.status = Status::Tracking;
                offer.detail = "waiting: Steam key budget for this run".into();
            }
        }
    }
    report.rate_limited = *key_rate_limited;
    Ok(())
}

pub(crate) fn consume_stdin(
    asf: &Asf,
    state: &mut State,
    state_path: &Path,
    vault: &mut Vault,
    keys_left: &mut usize,
    key_rate_limited: &mut bool,
    dry_run: bool,
) -> Result<Report> {
    use std::io::Read;
    let mut raw = String::new();
    std::io::stdin()
        .take(32 * 1024 * 1024)
        .read_to_string(&mut raw)?;
    consume_bytes(
        raw.as_bytes(),
        asf,
        state,
        state_path,
        vault,
        keys_left,
        key_rate_limited,
        dry_run,
    )
}

pub(crate) fn consume_bytes(
    raw: &[u8],
    asf: &Asf,
    state: &mut State,
    state_path: &Path,
    vault: &mut Vault,
    keys_left: &mut usize,
    key_rate_limited: &mut bool,
    dry_run: bool,
) -> Result<Report> {
    let snapshot: Snapshot = serde_json::from_slice(raw).context("parsing SteamGifts stream")?;
    if snapshot.schema_version != 1 || !snapshot.complete || !fresh(snapshot.fetched_at) {
        bail!("SteamGifts stream is incomplete, stale, or has an unsupported schema");
    }
    let mut report = Report::default();
    process_snapshot(
        &snapshot,
        asf,
        state,
        state_path,
        vault,
        keys_left,
        key_rate_limited,
        dry_run,
        &mut report,
    )?;
    Ok(report)
}

pub(crate) fn consume(
    path: &Path,
    asf: &Asf,
    state: &mut State,
    state_path: &Path,
    vault: &mut Vault,
    keys_left: &mut usize,
    key_rate_limited: &mut bool,
    dry_run: bool,
) -> Result<Report> {
    let mut report = Report::default();
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let snapshot: Snapshot =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    if snapshot.schema_version != 1 {
        bail!(
            "unsupported SteamGifts snapshot schema {}",
            snapshot.schema_version
        );
    }
    if !snapshot.complete {
        return Ok(report);
    }
    if !fresh(snapshot.fetched_at) {
        bail!("SteamGifts snapshot is stale or has no observation time");
    }
    process_snapshot(
        &snapshot,
        asf,
        state,
        state_path,
        vault,
        keys_left,
        key_rate_limited,
        dry_run,
        &mut report,
    )?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SUMMARY: &str = include_str!("../tests/fixtures/steamgifts/comment-summary.html");
    const DELETED: &str = include_str!("../tests/fixtures/steamgifts/deleted-comment.html");

    fn comment(id: &str, body: &str) -> RunnerComment {
        RunnerComment {
            id: id.into(),
            html: SUMMARY
                .replace("{{ID}}", id)
                .replace("{{BODY}}", &format!("<p>{body}</p>")),
        }
    }

    fn write_snapshot(path: &Path, comments: Vec<RunnerComment>) {
        std::fs::write(
            path,
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "fetched_at": crate::now(),
                "complete": true,
                "comments": comments,
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn asf_with(
        handler: impl Fn(&str, &str, &str) -> (u16, String) + Send + Sync + 'static,
    ) -> (Asf, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_calls = calls.clone();
        let (base, _) = crate::fake_http::serve(move |method, path, body| {
            server_calls.lock().unwrap().push(body.to_string());
            handler(method, path, body)
        });
        let asf = Asf {
            http: reqwest::blocking::Client::builder()
                .no_proxy()
                .build()
                .unwrap(),
            base,
            password: "x".into(),
            bot: "main".into(),
        };
        (asf, calls)
    }

    fn asf(status: &'static str) -> (Asf, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        asf_with(move |_, _, body| {
            let doc: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
            let command = doc["Command"].as_str().unwrap_or_default();
            let reply = json!({"Success": true, "Message": "", "Result": format!(
                "<main> Key: {} | Status: {status}", command.rsplit(' ').next().unwrap_or_default()
            )});
            (200, reply.to_string())
        })
    }

    fn paths(label: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "pqpsteam-steamgifts-{label}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let snapshot = dir.join("snapshot.json");
        let state = dir.join("state.json");
        let vault = dir.join("keys.json");
        let _ = std::fs::remove_file(&snapshot);
        let _ = std::fs::remove_file(&state);
        let _ = std::fs::remove_file(&vault);
        (snapshot, state, vault)
    }

    fn consume_once(
        snapshot: &Path,
        state_path: &Path,
        vault_path: &Path,
        asf: &Asf,
        state: &mut State,
        keys_left: &mut usize,
        rate_limited: &mut bool,
    ) -> Report {
        let mut vault = Vault::load(vault_path).unwrap();
        let report = consume(
            snapshot,
            asf,
            state,
            state_path,
            &mut vault,
            keys_left,
            rate_limited,
            false,
        )
        .unwrap();
        save_state(state_path, state).unwrap();
        report
    }

    #[test]
    fn the_consumer_accepts_the_live_reply_summary_and_extracts_its_key() {
        let raw = RunnerComment {
            id: "7lhybXh".into(),
            html: include_str!("../tests/fixtures/steamgifts/live-reply-summary.html").into(),
        };
        let parsed = parse_comment(&raw, 123).unwrap();
        assert_eq!(parsed.id, "7lhybXh");
        assert_eq!(parsed.text, "ABCDE-FGHIJ-KLMNO");
        assert!(!parsed.deleted);
        let candidates = solve(&parsed.text, &parsed.author);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].key, "ABCDE-FGHIJ-KLMNO");
    }

    #[test]
    fn a_plain_key_is_redeemed_once_and_never_written_to_state_or_logs() {
        let (snapshot, state_path, vault_path) = paths("plain");
        let key = "ABCDE-FGHIJ-KLMNO";
        write_snapshot(&snapshot, vec![comment("Goflp5g", key)]);
        let (asf, log) = asf("OK");
        let mut state = State::default();
        let mut left = 3;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert_eq!(log.lock().unwrap().len(), 1);
        assert_eq!(left, 2);
        let offer = state
            .offers
            .iter()
            .find(|o| o.id.starts_with("steamgifts-orphan:Goflp5g:"))
            .unwrap();
        assert_eq!(offer.status, Status::Claimed);
        assert_eq!(offer.keys, vec![mask(key)]);
        let raw = std::fs::read_to_string(&state_path).unwrap();
        assert!(!raw.contains(key));
        assert!(raw.contains(&mask(key)));
    }

    #[test]
    fn encoded_key_material_is_not_written_to_offer_state() {
        let (snapshot, state_path, vault_path) = paths("encoded-masking");
        let encoded = BASE64.encode(b"ABCDE-FGHIJ-KLMNO");
        write_snapshot(
            &snapshot,
            vec![comment("RMWcoQy", &format!("base64 {encoded}"))],
        );
        let (asf, _) = asf("OK");
        let mut state = State::default();
        let mut left = 1;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        let raw = std::fs::read_to_string(&state_path).unwrap();
        assert!(!raw.contains(&encoded));
        assert!(
            state
                .offers
                .iter()
                .all(|offer| !offer.title.contains(&encoded))
        );
    }

    #[test]
    fn deterministic_puzzle_kinds_resolve_to_one_key() {
        let key = "ABCDE-FGHIJ-KLMNO";
        let encrypt_vigenere = |text: &str| {
            let mut at = 0;
            text.chars()
                .map(|c| {
                    if !c.is_ascii_alphabetic() {
                        return c;
                    }
                    let shift = b"THANKYOU"[at % 8] - b'A';
                    at += 1;
                    let base = if c.is_ascii_uppercase() { b'A' } else { b'a' };
                    ((c as u8 - base + shift) % 26 + base) as char
                })
                .collect::<String>()
        };
        let cases = vec![
            (
                "base64",
                format!("base64 {}", BASE64.encode(key.as_bytes())),
                key.to_string(),
            ),
            (
                "base32",
                format!(
                    "Base32 encoded {}",
                    BASE32_NOPAD_NOCASE.encode(key.as_bytes())
                ),
                key.to_string(),
            ),
            (
                "hex",
                format!("Hex->Text {}", hex::encode(key)),
                key.to_string(),
            ),
            (
                "binary",
                format!(
                    "binary {}",
                    key.bytes().map(|b| format!("{b:08b}")).collect::<String>()
                ),
                key.to_string(),
            ),
            (
                "rot13",
                format!("use ROT13: {}", rot13(key)),
                key.to_string(),
            ),
            (
                "caesar",
                format!("three places further, d=a: {}", caesar(key, 3)),
                key.to_string(),
            ),
            (
                "vigenere",
                format!(
                    "Vigenere, two words you say after someone gave you something for free: {}",
                    encrypt_vigenere(key)
                ),
                key.to_string(),
            ),
            (
                "reverse",
                format!("It is in reverse: {}", reverse(key)),
                key.to_string(),
            ),
            (
                "reverse pair",
                format!("KEY IN REVERSE: {} -> {key}", reverse(key)),
                key.to_string(),
            ),
            (
                "atomic",
                "ABCDE-(Carbon)FGHI-JKLMN () - atomic number".into(),
                "ABCDE-6FGHI-JKLMN".into(),
            ),
            (
                "element name",
                "ABCDE-(Oxygen)FGHI-JKLMN - chemical element".into(),
                "ABCDE-8FGHI-JKLMN".into(),
            ),
            (
                "number word",
                "ABCDE-(seven)FGHI-JKLMN - number word".into(),
                "ABCDE-7FGHI-JKLMN".into(),
            ),
            (
                "word arithmetic",
                "ABCDE-(two plus five)FGHI-JKLMN - arithmetic".into(),
                "ABCDE-7FGHI-JKLMN".into(),
            ),
            (
                "arithmetic",
                "ABCDE-(2+2*2+1)FGHI-JKLMN".into(),
                "ABCDE-7FGHI-JKLMN".into(),
            ),
            (
                "alphabet",
                "ABCDE-?FGHI-JKLMN ? = first letter of the alphabet".into(),
                "ABCDE-AFGHI-JKLMN".into(),
            ),
            (
                "supplied word",
                "ABCDE-?FGHI-JKLMN ? = second letter of Quartz".into(),
                "ABCDE-UFGHI-JKLMN".into(),
            ),
            (
                "atomic clue",
                "ABCDE-?FGHI-JKLMN ? = atomic number of Carbon".into(),
                "ABCDE-6FGHI-JKLMN".into(),
            ),
            (
                "substitution",
                "ABCDE-XFGHI-JKLMN Replace X with Q".into(),
                "ABCDE-QFGHI-JKLMN".into(),
            ),
            (
                "swap",
                format!("Switch first and last character: {}", swap_edges(key)),
                key.to_string(),
            ),
            (
                "swap first two",
                format!("Swap 1st and 2nd key char: {}", swap_first_two(key)),
                key.to_string(),
            ),
            (
                "removal",
                "ABCDE-xFGHIJ-KLMNO Remove all x".into(),
                key.to_string(),
            ),
            ("unicode", "𝐀𝐁𝐂𝐃𝐄-𝐅𝐆𝐇𝐈𝐉-𝐊𝐋𝐌𝐍𝐎".into(), key.to_string()),
            ("braille", "⠁⠃⠉⠙⠑-⠋⠛⠓⠊⠚-⠅⠇⠍⠝⠕".into(), key.to_string()),
            (
                "Cyrillic",
                "QY27HЯXCRH0ЯGYEW5 Just replace the Russian letters with \"-\"".into(),
                "QY27H-XCRH0-GYEW5".into(),
            ),
            (
                "cipher alphabet",
                "abcdefghijklmnopqrstuvwxyz -> qwertyuiopasdfghjklzxcvbnm QWERT-YUIOP-ASDFG".into(),
                key.to_string(),
            ),
        ];
        for (kind, text, expected) in cases {
            let candidates = solve(&text, "Poster");
            assert!(
                candidates.iter().any(|c| c.key == expected),
                "{kind}: {candidates:?}"
            );
        }
    }

    #[test]
    fn an_unsolved_puzzle_does_not_redeem_a_valid_looking_ciphertext() {
        for text in [
            "Riddle: QWERT-YUIOP-ASDFG. First letter of each nation. View attached image.".into(),
            "ABCDE-FGHIJ-KLMNN Change the last letter to its alphabet neighbour.".into(),
            "Riddle: qwert-yuiop-asdfg. First letter of each nation. View attached image.".into(),
            format!(
                "base64 {} then reverse the decoded key",
                BASE64.encode("ONMLK-JIHGF-EDCBA".as_bytes())
            ),
            format!(
                "base64 then hex: {}",
                BASE64.encode("ABCDE-FGHIJ-KLMNO".as_bytes())
            ),
            format!(
                "base64 {} then change the last character to Q",
                BASE64.encode("ABCDE-FGHIJ-KLMNO".as_bytes())
            ),
            "ABCDE-?FGHI-JKLMN ? = second letter of the word that means stone".into(),
            "ABCDE-(6th chemical element plus one)FGHI-JKLMN".into(),
            "ABCDE-(comes after b and c)FGHI-JKLMN".into(),
            format!(
                "base64 {} counterclockwise",
                BASE64.encode("ABCDE-FGHIJ-KLMNO".as_bytes())
            ),
            format!(
                "base64 {}",
                BASE64.encode("reverse: ONMLK-JIHGF-EDCBA".as_bytes())
            ),
            "ABCDE-(first letter of the game title)FGHI-JKLMN".into(),
            "ABCDE-?FGHI-JKLMN ? = last letter of the first word of the game title".into(),
            "GOG: abcde-fghij-klmno\nGOG: ABCDE-FGHIJ-KLMNO".into(),
            "ABCDE-XFGHY-JKLMN Replace X with Q. Replace Y with mystery".into(),
            "ABCDE-?FGHI-JKLMN ? = W\n? = unknown clue".into(),
            "ABCDE-XFGHI-JKLMN Replace X with Q. X=Z".into(),
            "ABCDE-XFGHI-JKLMN Replace X with Q. Q=Z".into(),
            "ABCDE-?FGHI-JKLMN ?=X. X=Q".into(),
            "ABCDE-FGHIJ-KLMNO-?????-PQRST".into(),
            "ABCDE FGHIJ KLMNO ????? PQRST".into(),
            "ABCDE-XFGHI-JKLMN X=2+1".into(),
            "ABCDE-XFGHI-JKLMN Replace X with Q. Change the last character to Z".into(),
            "Key is not in reverse: ABCDE-FGHIJ-KLMNO".into(),
            "ABCDE-(3!)FGHI-JKLMN".into(),
            "ABCDE-FGHIJ-KLMNO reverse the key and reverse it".into(),
            "ABCDE-FGHIJ-KLMNO - ????? - PQRST".into(),
            "ABCDE-(1/3*3)FGHI-JKLMN".into(),
            "decode rot13 and decode rot13 NOPQR-STUVW-XYZAB".into(),
            "ABCDE-XYFGH-JKLMN reverse the key. replace YX with PQ".into(),
            "ABCDE-(twenty one + 50 + 50)FG-JKLMN".into(),
            "decode rot13 and decode rot 13 NOPQR-STUVW-XYZAB".into(),
            "ABCDE-FGHIJ-KLMNO -> ONMLK-JIHGF-EDCBA reverse the key. replace A with Z".into(),
            "AXBCDE-FGHIJ-KLMNO remove all X. replace AB with PQ".into(),
            "ABCDE-FGHIJ-KLMNO replace AB with BA. replace AB with BA".into(),
            "ABCDE-(2(3+4))FGH-JKLMN".into(),
            "ABCDE-(2)(3+4)FGH-JKLMN".into(),
            "decode rot13 and decode it NOPQR-STUVW-XYZAB".into(),
            "vigenere key is a thank you ABCDE-FGHIJ-KLMNO".into(),
            "decoded rot13 key ABCDE-FGHIJ-KLMNO".into(),
            "ABCDE-FG(two)-JKLMN".into(),
            "ABCDE-FG(six)-JKLMN".into(),
            {
                let payload = BASE64.encode("ABCDE-FGHIJ-KLMNO".as_bytes());
                let flipped: String = payload
                    .chars()
                    .map(|c| {
                        if c.is_ascii_uppercase() {
                            c.to_ascii_lowercase()
                        } else {
                            c.to_ascii_uppercase()
                        }
                    })
                    .collect();
                format!("base64 {payload} {flipped}")
            },
        ] {
            assert!(solve(&text, "Poster").is_empty(), "{text}");
        }
    }

    #[test]
    fn a_clue_is_evaluated_whole_not_by_its_first_number() {
        for (text, key) in [
            ("ABCDE-(2 plus 5)FGHI-JKLMN", "ABCDE-7FGHI-JKLMN"),
            ("ABCDE-(-1+2)FGHI-JKLMN", "ABCDE-1FGHI-JKLMN"),
            ("ABCDE-(-2^2+5)FGHI-JKLMN", "ABCDE-1FGHI-JKLMN"),
            (
                "ABCDE-(9007199254740992+1-9007199254740992)FGHI-JKLMN",
                "ABCDE-1FGHI-JKLMN",
            ),
            (
                "ABCDE-(9007199254740993-9007199254740992)FGHI-JKLMN",
                "ABCDE-1FGHI-JKLMN",
            ),
        ] {
            let candidates = solve(text, "Poster");
            assert_eq!(candidates.len(), 1, "{text}: {candidates:?}");
            assert_eq!(candidates[0].key, key);
        }
    }

    #[test]
    fn prose_parentheses_do_not_block_a_plain_key() {
        for text in [
            "Doom 3 (2004) ABCDE-FGHIJ-KLMNO",
            "Key for Doom (the classic one): ABCDE-FGHIJ-KLMNO",
        ] {
            let candidates = solve(text, "Poster");
            assert_eq!(candidates.len(), 1, "{text}: {candidates:?}");
            assert_eq!(candidates[0].key, "ABCDE-FGHIJ-KLMNO");
        }
    }

    #[test]
    fn a_named_non_steam_code_keeps_its_posted_case() {
        for (text, code) in [
            ("GOG code: aBcDe-FgHiJ-kLmNo", "aBcDe-FgHiJ-kLmNo"),
            ("GOG ab12cd34ef56gh78", "ab12cd34ef56gh78"),
            ("GOG: abCDe FGhij KLmno", "abCDe FGhij KLmno"),
        ] {
            let candidates = solve(text, "Poster");
            assert_eq!(candidates.len(), 1, "{text}: {candidates:?}");
            assert_eq!(candidates[0].key, code);
            assert_eq!(candidates[0].platform, Platform::Gog);
        }
    }

    #[test]
    fn a_pending_key_needs_its_comment_in_the_current_read() {
        let (snapshot, state_path, vault_path) = paths("unobserved");
        let key = "ABCDE-FGHIJ-KLMNO";
        write_snapshot(&snapshot, vec![comment("Goflp5g", key)]);
        let (asf, log) = asf("OK");
        let mut state = State::default();
        let mut left = 0;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        left = 1;
        write_snapshot(&snapshot, vec![]);
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert!(log.lock().unwrap().is_empty());
        write_snapshot(&snapshot, vec![comment("Goflp5g", key)]);
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[test]
    fn different_lines_can_resolve_the_same_placeholder_differently() {
        let text = "ABCDE-?FGHI-JKLMN (?=W)\nPQRST-?UVWX-YZABC (?=4)";
        let candidates = solve(text, "Poster");
        assert!(candidates.is_empty(), "{candidates:?}");
    }

    #[test]
    fn used_placeholder_deleted_and_non_steam_keys_are_not_sent() {
        let (snapshot, state_path, vault_path) = paths("negatives");
        write_snapshot(
            &snapshot,
            vec![
                comment("xxvl2x5", "ABCDE-FGHIJ-KLMNO already used"),
                comment("WxF0iig", "XXXXX-XXXXX-XXXXX"),
                comment("vvs1G79", "GOG key ABCDE-FGHIJ-KLMNO"),
                RunnerComment {
                    id: "7HDb3Kl".into(),
                    html: DELETED.into(),
                },
            ],
        );
        let (asf, log) = asf("OK");
        let mut state = State::default();
        let mut left = 3;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(left, 3);
        assert!(state.offers.iter().any(|o| o.status == Status::Failed));
        assert!(state.offers.iter().any(|o| o.status == Status::NotSteam));
        assert!(!state.offers.iter().any(|o| o.id.contains("7HDb3Kl")));
    }

    #[test]
    fn a_non_steam_key_is_listed_and_mark_used_keeps_it_gone() {
        let (snapshot, state_path, vault_path) = paths("owner-gog");
        write_snapshot(
            &snapshot,
            vec![comment("vvs1G79", "GOG key ABCDE-FGHIJ-KLMNO")],
        );
        let mut state = State::default();
        let mut left = 3;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf("OK").0,
            &mut state,
            &mut left,
            &mut limited,
        );
        let mut vault = Vault::load(&vault_path).unwrap();
        let listed = vault.owner_keys(&state.offers);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].kind, Kind::Gog);
        assert_eq!(listed[0].key, "ABCDE-FGHIJ-KLMNO");
        vault
            .apply_owner_used(&BTreeSet::from([key_id("ABCDE-FGHIJ-KLMNO")]))
            .unwrap();
        assert!(vault.owner_keys(&state.offers).is_empty());
        write_snapshot(
            &snapshot,
            vec![comment("vvs1G79", "GOG key ABCDE-FGHIJ-KLMNO")],
        );
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf("OK").0,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert!(
            Vault::load(&vault_path)
                .unwrap()
                .owner_keys(&state.offers)
                .is_empty(),
            "the comment read again must not bring the used code back"
        );
    }

    #[test]
    fn a_key_marked_used_from_another_vault_is_never_kept_or_redeemed_here() {
        let (snapshot, state_path, vault_path) = paths("owner-used-elsewhere");
        let mut vault = Vault::load(&vault_path).unwrap();
        vault
            .apply_owner_used(&BTreeSet::from([
                key_id("ABCDE-FGHIJ-KLMNO"),
                key_id("PQRST-UVWXY-ZABCD"),
            ]))
            .unwrap();
        write_snapshot(
            &snapshot,
            vec![
                comment("vvs1G79", "GOG key ABCDE-FGHIJ-KLMNO"),
                comment("tzcOEAQ", "PQRST-UVWXY-ZABCD"),
            ],
        );
        let (asf, log) = asf("OK");
        let mut state = State::default();
        let mut left = 3;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert!(
            log.lock().unwrap().is_empty(),
            "a used Steam key is not redeemed"
        );
        assert!(
            Vault::load(&vault_path)
                .unwrap()
                .owner_keys(&state.offers)
                .is_empty(),
            "a used code is not kept again"
        );
    }

    #[test]
    fn an_edited_comment_replaces_a_queued_key_and_a_deleted_one_cancels_it() {
        let (snapshot, state_path, vault_path) = paths("edited");
        write_snapshot(&snapshot, vec![comment("tzcOEAQ", "ABCDE-FGHIJ-KLMNO")]);
        let (asf, log) = asf("OK");
        let mut state = State::default();
        let mut left = 0;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        write_snapshot(&snapshot, vec![comment("tzcOEAQ", "PQRST-UVWXY-ZABCD")]);
        left = 1;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        let commands = log.lock().unwrap();
        assert_eq!(commands.len(), 1);
        assert!(commands[0].contains("PQRST-UVWXY-ZABCD"));
        assert!(!commands[0].contains("ABCDE-FGHIJ-KLMNO"));
        drop(commands);
        write_snapshot(
            &snapshot,
            vec![RunnerComment {
                id: "tzcOEAQ".into(),
                html: DELETED.replace("7HDb3Kl", "tzcOEAQ"),
            }],
        );
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert!(
            state
                .offers
                .iter()
                .filter(|o| o.id.starts_with("steamgifts-orphan:tzcOEAQ:"))
                .any(|o| o.status == Status::Claimed)
        );
        assert!(
            state
                .offers
                .iter()
                .filter(|o| o.id.starts_with("steamgifts-orphan:tzcOEAQ:"))
                .any(|o| o.status == Status::NotFree)
        );
    }

    #[test]
    fn rate_limit_stops_the_run_and_the_attempt_is_never_retried() {
        let (snapshot, state_path, vault_path) = paths("rate");
        write_snapshot(
            &snapshot,
            vec![
                comment("Goflp5g", "ABCDE-FGHIJ-KLMNO"),
                comment("EtLA8h6", "PQRST-UVWXY-ZABCD"),
            ],
        );
        let (asf, log) = asf("RateLimited");
        let mut state = State::default();
        let mut left = 3;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert!(limited);
        assert_eq!(log.lock().unwrap().len(), 1);
        assert_eq!(state.steamgifts_attempted_keys.len(), 1);
        limited = false;
        left = 3;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert_eq!(log.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_crash_marker_prevents_a_second_asf_attempt() {
        let (snapshot, state_path, vault_path) = paths("crash");
        let key = "ABCDE-FGHIJ-KLMNO";
        write_snapshot(&snapshot, vec![comment("Goflp5g", key)]);
        let id = offer_id("Goflp5g", key);
        let mut state = State::default();
        state.steamgifts_attempted_keys.insert(key_id(key));
        let mut offer = Offer::new(
            id.clone(),
            "SteamGifts",
            "orphan".into(),
            "https://www.steamgifts.com/go/comment/Goflp5g".into(),
            Status::NeedsYou,
            String::new(),
        );
        offer.keys = vec![mask(key)];
        state.offers.push(offer);
        let mut vault = Vault::load(&vault_path).unwrap();
        vault
            .keys
            .insert(id.clone(), KeptKey::of(&state.offers[0], key));
        vault.evidence.insert(id, crate::now());
        vault.save().unwrap();
        let (asf, log) = asf("OK");
        let mut left = 3;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(state.offers[0].status, Status::Failed);
        assert_eq!(left, 3);
    }

    #[test]
    fn a_key_is_refused_in_the_vault_before_asf_can_activate_it() {
        let (snapshot, state_path, vault_path) = paths("vault-marker");
        write_snapshot(&snapshot, vec![comment("Goflp5g", "ABCDE-FGHIJ-KLMNO")]);
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_observed = observed.clone();
        let observed_vault = vault_path.clone();
        let (asf, _) = asf_with(move |_, _, _| {
            let raw = std::fs::read_to_string(&observed_vault).unwrap();
            let vault: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let refused = vault["keys"].as_object().is_some_and(|keys| {
                !keys.is_empty() && keys.values().all(|kept| kept["refused"] == true)
            }) && vault["attempted"]
                .as_array()
                .is_some_and(|hashes| !hashes.is_empty());
            server_observed.lock().unwrap().push(refused);
            (
                200,
                json!({"Success": true, "Message": "", "Result": "<main> Status: OK"}).to_string(),
            )
        });
        let mut state = State::default();
        let mut left = 1;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert_eq!(*observed.lock().unwrap(), vec![true]);
    }

    #[test]
    fn non_steam_refusal_survives_a_restart() {
        let (snapshot, state_path, vault_path) = paths("nonsteam-restart");
        write_snapshot(&snapshot, vec![comment("vvs1G79", "GOG ABCDE-FGHIJ-KLMNO")]);
        let (asf, log) = asf("OK");
        let mut state = State::default();
        let mut left = 1;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        let raw = std::fs::read_to_string(&vault_path).unwrap();
        let persisted: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(
            persisted["keys"]
                .as_object()
                .unwrap()
                .values()
                .all(|key| key["refused"] == true)
        );
        let restarted = Vault::load(&vault_path).unwrap();
        assert!(restarted.keys.values().all(|key| key.refused));
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_key_stays_blocked_after_old_state_replaces_new_state() {
        let (snapshot, state_path, vault_path) = paths("rollback");
        write_snapshot(&snapshot, vec![comment("Goflp5g", "ABCDE-FGHIJ-KLMNO")]);
        let (asf, log) = asf("Invalid");
        let mut state = State::default();
        let mut left = 1;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        std::fs::write(&state_path, r#"{"schema_version":8,"offers":[]}"#).unwrap();
        let mut old_state = State::default();
        left = 1;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut old_state,
            &mut left,
            &mut limited,
        );
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[test]
    fn ambiguous_and_unresolved_puzzles_fail_closed() {
        for text in [
            "ABCDE-FGHIJ-KLMNO\nPQRST-UVWXY-ZABCD",
            "ABCDE-(unknown clue)FGHI-JKLMN",
            "ABCDE-?FGHI-JKLMN ? = unknown clue",
        ] {
            assert!(solve(text, "Poster").is_empty(), "{text}");
        }
        let candidates = solve("ABCDE-(Carbon)FGHI-JKLMN", "Poster");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].key, "ABCDE-6FGHI-JKLMN");
    }

    #[test]
    fn dashboard_titles_never_include_comment_text() {
        let (snapshot, state_path, vault_path) = paths("safe-title");
        write_snapshot(
            &snapshot,
            vec![comment("RMWcoQy", "secret title ABCDE-FGHIJ-KLMNO")],
        );
        let (asf, _) = asf("OK");
        let mut state = State::default();
        let mut left = 1;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert!(
            state
                .offers
                .iter()
                .all(|offer| offer.title == "SteamGifts orphan key")
        );
        let raw = std::fs::read_to_string(&state_path).unwrap();
        assert!(!raw.contains("secret title"));
    }

    #[test]
    fn stale_evidence_cannot_redeem_a_pending_key() {
        let (snapshot, state_path, vault_path) = paths("stale");
        write_snapshot(&snapshot, vec![comment("Goflp5g", "ABCDE-FGHIJ-KLMNO")]);
        let (asf, log) = asf("OK");
        let mut state = State::default();
        let mut left = 0;
        let mut limited = false;
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        left = 1;
        write_snapshot(&snapshot, vec![]);
        let mut vault = Vault::load(&vault_path).unwrap();
        for at in vault.evidence.values_mut() {
            *at = crate::now() - POLL_SECONDS - 1;
        }
        vault.save().unwrap();
        consume_once(
            &snapshot,
            &state_path,
            &vault_path,
            &asf,
            &mut state,
            &mut left,
            &mut limited,
        );
        assert!(log.lock().unwrap().is_empty());
        assert!(
            state
                .offers
                .iter()
                .any(|offer| offer.status == Status::Tracking)
        );
    }

    #[test]
    fn producer_stream_keeps_secrets_out_of_shared_files() {
        let (snapshot, state_path, vault_path) = paths("stream");
        let raw = serde_json::to_vec(&json!({
            "schema_version": 1,
            "fetched_at": crate::now(),
            "complete": true,
            "comments": [comment("vvs1G79", "GOG ABCDE-FGHIJ-KLMNO")],
        }))
        .unwrap();
        let (asf, _) = asf("OK");
        let mut state = State::default();
        let mut vault = Vault::load(&vault_path).unwrap();
        let mut left = 1;
        let mut limited = false;
        consume_bytes(
            &raw,
            &asf,
            &mut state,
            &state_path,
            &mut vault,
            &mut left,
            &mut limited,
            false,
        )
        .unwrap();
        save_state(&state_path, &state).unwrap();
        assert!(!snapshot.exists());
        assert!(
            std::fs::read_to_string(&state_path)
                .unwrap()
                .find("ABCDE-FGHIJ-KLMNO")
                .is_none()
        );
    }

    #[test]
    fn explicitly_named_non_steam_formats_become_manual_offers() {
        for (text, expected) in [
            ("GOG ABCDE-FGHIJ-KLMNO", Platform::Gog),
            ("Epic ABCDEFGHIJKLMN", Platform::Epic),
            ("Origin ABCD-EFGH-IJKL", Platform::Origin),
            ("uPlay ABCDEFGHIJKL", Platform::Uplay),
        ] {
            let candidates = solve(text, "Poster");
            assert_eq!(candidates.len(), 1, "{text}: {candidates:?}");
            assert_eq!(candidates[0].platform, expected);
        }
    }

    #[test]
    fn blocked_or_incomplete_producer_output_never_redeems() {
        let (snapshot, state_path, vault_path) = paths("blocked");
        let (asf, log) = asf("OK");
        let mut state = State::default();
        let mut vault = Vault::load(&vault_path).unwrap();
        let mut left = 1;
        let mut limited = false;
        for complete in [false, true] {
            let raw = serde_json::to_vec(&json!({
                "schema_version": 1,
                "fetched_at": crate::now(),
                "complete": complete,
                "comments": [comment("Goflp5g", "ABCDE-FGHIJ-KLMNO")],
            }))
            .unwrap();
            if complete {
                let mut value: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                value["fetched_at"] = json!(crate::now() - POLL_SECONDS - 1);
                let stale = serde_json::to_vec(&value).unwrap();
                assert!(
                    consume_bytes(
                        &stale,
                        &asf,
                        &mut state,
                        &state_path,
                        &mut vault,
                        &mut left,
                        &mut limited,
                        false
                    )
                    .is_err()
                );
            } else {
                assert!(
                    consume_bytes(
                        &raw,
                        &asf,
                        &mut state,
                        &state_path,
                        &mut vault,
                        &mut left,
                        &mut limited,
                        false
                    )
                    .is_err()
                );
            }
        }
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(POLL_SECONDS, 1800);
        assert!(!snapshot.exists());
    }

    #[test]
    fn the_dedicated_command_accepts_a_snapshot_path() {
        let args =
            crate::parse_args_from(["steamgifts-keys", "--steamgifts-snapshot", "snapshot.json"])
                .unwrap();
        assert!(matches!(args.command, crate::Command::SteamGiftsKeys));
        assert_eq!(
            args.steamgifts_snapshot,
            std::path::PathBuf::from("snapshot.json")
        );
    }

    #[test]
    fn old_state_without_steamgifts_fields_still_loads() {
        let state: State = serde_json::from_str(r#"{"schema_version":8,"offers":[]}"#).unwrap();
        assert!(state.steamgifts_comments.is_empty());
        assert!(state.steamgifts_attempted_keys.is_empty());
    }
}
