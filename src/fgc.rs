//! Carries the claim history of Free-Games-Claimer-Remaster (`fgc.db`) into the state file, so the
//! games it already took show in the avr tab and are not claimed again.

use crate::{Offer, State, Status};
use anyhow::{Context, Result};
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

static SLUG_HASH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)-[0-9a-f]{6}$").unwrap());

struct Row {
    store: String,
    game_id: String,
    title: String,
    url: Option<String>,
    status: String,
    created_at: String,
}

fn status_of(fgc: &str) -> Status {
    match fgc {
        "claimed" => Status::Claimed,
        "existed" => Status::Owned,
        "skipped:region" => Status::RegionLocked,
        "skipped:not-free" => Status::NotFree,
        _ => Status::Failed,
    }
}

/// `buried-stars-d7c88c` -> `Buried Stars`, for rows Remaster stored without a name.
fn title_from_slug(slug: &str) -> String {
    SLUG_HASH
        .replace(slug, "")
        .split('-')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn offer_of(row: Row) -> Offer {
    let title = if row.title.is_empty() || row.title == "Unknown" || row.title == row.game_id {
        title_from_slug(&row.game_id)
    } else {
        row.title
    };
    Offer {
        id: format!("{}:{}", row.store, row.game_id),
        source: if row.store == "epic" {
            "Epic Games".into()
        } else {
            row.store.clone()
        },
        title,
        url: row.url.unwrap_or_default(),
        claim_url: None,
        ends: None,
        licenses: Vec::new(),
        keys: Vec::new(),
        status: status_of(&row.status),
        detail: format!("Remaster fgc.db: {}", row.status),
        first_seen: crate::sites::parse_iso_utc(&row.created_at).unwrap_or(0),
        notified_at: None,
        signin_site: None,
        signin_cause: None,
    }
}

/// Adds every fgc.db row the state does not hold yet; returns how many were added.
pub fn import(state: &mut State, db: &Path) -> Result<usize> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {}", db.display()))?;
    let mut stmt = conn.prepare(
        "SELECT store, game_id, title, url, status, CAST(created_at AS TEXT) FROM claimed_games ORDER BY id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(Row {
                store: r.get(0)?,
                game_id: r.get(1)?,
                title: r.get(2)?,
                url: r.get(3)?,
                status: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut added = 0;
    for row in rows {
        let offer = offer_of(row);
        if state.offers.iter().any(|o| o.id == offer.id) {
            continue;
        }
        println!("{}: {:?} {}", offer.id, offer.status, offer.title);
        state.offers.push(offer);
        added += 1;
    }
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remaster_history_is_imported_once_with_its_outcome() {
        let db = std::env::temp_dir().join(format!("fgc-import-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE claimed_games (id INTEGER PRIMARY KEY, store VARCHAR(32) NOT NULL, user VARCHAR(128) NOT NULL,
                   game_id VARCHAR(256) NOT NULL, title VARCHAR(512) NOT NULL, url TEXT, status VARCHAR(64) NOT NULL,
                   code VARCHAR(128), extra TEXT, created_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
                   updated_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL);
                 INSERT INTO claimed_games (store, user, game_id, title, url, status, created_at) VALUES
                   ('epic', 'someone', 'bread-and-fred-1db362', 'Bread & Fred', 'https://store.epicgames.com/en-US/p/bread-and-fred-1db362', 'claimed', '2026-11-28 14:34:31'),
                   ('epic', 'someone', 'contractor-the-clean-up-part-ii-1b1b57', 'Unknown', 'https://store.epicgames.com/p/contractor-the-clean-up-part-ii-1b1b57', 'failed', '2026-11-28 14:37:13');",
            )
            .unwrap();
        }
        let mut state = State::default();
        assert_eq!(import(&mut state, &db).unwrap(), 2);
        assert_eq!(import(&mut state, &db).unwrap(), 0);
        std::fs::remove_file(&db).unwrap();

        let bread = state
            .offers
            .iter()
            .find(|o| o.id == "epic:bread-and-fred-1db362")
            .unwrap();
        assert_eq!(
            (bread.status, bread.title.as_str(), bread.source.as_str()),
            (Status::Claimed, "Bread & Fred", "Epic Games")
        );
        assert_eq!(bread.first_seen, 1_795_876_471);
        let contractor = state
            .offers
            .iter()
            .find(|o| o.id == "epic:contractor-the-clean-up-part-ii-1b1b57")
            .unwrap();
        assert_eq!(
            (contractor.status, contractor.title.as_str()),
            (Status::Failed, "Contractor The Clean Up Part Ii")
        );
    }
}
