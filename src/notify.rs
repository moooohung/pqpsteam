use anyhow::Result;
use std::path::{Path, PathBuf};

/// One item that requires a human step (CAPTCHA, site login, or manual Steam link).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotifyItem {
    pub title: String,
    pub source: String,
    pub reason: String,
    pub url: String,
}

const MAX_DISCORD_CHARS: usize = 1900;

/// Loads and validates the Discord webhook URL from a CLI override or systemd `$CREDENTIALS_DIRECTORY/discord-webhook`.
pub fn load_discord_webhook(cli_override: Option<&Path>) -> Option<String> {
    let path: PathBuf = match cli_override {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(std::env::var_os("CREDENTIALS_DIRECTORY")?).join("discord-webhook"),
    };
    let raw = std::fs::read_to_string(path).ok()?;
    validate_discord_webhook(raw.trim()).map(str::to_string)
}

pub fn validate_discord_webhook(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://discord.com/api/webhooks/")?;
    if rest.is_empty()
        || !rest.contains('/')
        || url.contains('?')
        || url.contains('#')
        || url.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(url)
}

/// Formats one concise Korean Discord notification message, safely bounded under Discord's 2000-char limit.
pub fn format_human_needed_message(items: &[NotifyItem]) -> String {
    let footer = "\n👉 https://avr.pqp.me/#asf";
    let header = format!(
        "🎮 **사람 확인이 필요한 무료 Steam 배포 ({}건)**\n",
        items.len()
    );
    let mut out = header;

    for (idx, item) in items.iter().enumerate() {
        let entry = format!(
            "\n• [{}] {}\n  사유: {}\n  {}",
            item.source, item.title, item.reason, item.url
        );
        let remaining = items.len().saturating_sub(idx);
        let overflow_note = format!("\n\n… 외 {remaining}건{footer}");
        if out.chars().count() + entry.chars().count() + overflow_note.chars().count()
            > MAX_DISCORD_CHARS
        {
            if idx == 0 {
                let budget = MAX_DISCORD_CHARS
                    .saturating_sub(out.chars().count() + footer.chars().count() + 4);
                let clipped: String = entry.chars().take(budget).collect();
                out.push_str(&clipped);
                out.push('…');
                out.push_str(footer);
                return out;
            }
            out.push_str(&overflow_note);
            return out;
        }
        out.push_str(&entry);
    }

    out.push('\n');
    out.push_str(footer.trim_start_matches('\n'));
    out
}

/// Sends one batched Discord webhook message with `allowed_mentions` disabled.
pub fn send_human_needed_batch(
    http: &reqwest::blocking::Client,
    webhook_url: &str,
    items: &[NotifyItem],
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let content = format_human_needed_message(items);
    let body = serde_json::json!({
        "content": content,
        "allowed_mentions": { "parse": [] }
    });
    http.post(format!("{webhook_url}?wait=true"))
        .json(&body)
        .send()?
        .error_for_status()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_discord_webhook_urls() {
        assert!(
            validate_discord_webhook("https://discord.com/api/webhooks/12345/abcdef").is_some()
        );
        assert!(
            validate_discord_webhook("https://discord.com/api/webhooks/12345/abcdef?wait=true")
                .is_none()
        );
        assert!(
            validate_discord_webhook("https://example.com/api/webhooks/12345/abcdef").is_none()
        );
        assert!(validate_discord_webhook("https://discord.com/api/webhooks/12345").is_none());
    }

    #[test]
    fn formats_and_bounds_long_batches() {
        let items: Vec<NotifyItem> = (0..30)
            .map(|i| NotifyItem {
                title: format!("Very Long Steam Giveaway Title Number {i} With Extra Words"),
                source: "GamerPower".into(),
                reason: "Gleam.io Cloudflare·캡차·미션 확인 필요".into(),
                url: format!("https://gleam.io/abc{i:02}/test-giveaway"),
            })
            .collect();
        let msg = format_human_needed_message(&items);
        assert!(msg.chars().count() <= MAX_DISCORD_CHARS);
        assert!(msg.contains("30건"));
        assert!(msg.contains("https://avr.pqp.me/#asf"));
        assert!(msg.contains("외 "));
    }
}
