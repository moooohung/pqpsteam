# SteamGifts orphan-key watch

The owner wants new keys in the [Orphan keys drop thread](https://www.steamgifts.com/discussion/hK2kQ/orphan-keys-drop-thread) checked at a slow cadence. Steam activation is at most once per candidate. A failed, used, deleted, ambiguous, or non-Steam key is never brute-forced or retried automatically.

## Route and scan

Anonymous HTTP from the Oracle host and through the `home` tunnel returned Cloudflare's `Just a moment` challenge on 2026-12-05. The taskbot runner's Chromium passes the same challenge. This investigation used the real Mixdog Chromium route to inspect historical comments and HTML shapes.

Production reading must stay in a real browser. pqpsteam does not fetch SteamGifts over HTTP. The producer must never solve or bypass a check. A Cloudflare challenge, HTTP 403, HTTP 429, or SteamGifts error 1015 stops polling and records a blocked state with the observation time. Later runs perform no page reads until the owner explicitly clears that state. A busy desktop, sign-in prompt, or partial read also leaves the consumer with no new input.

## Runner contract

The taskbot runner needs a new read-only command, `taskbot-runner --poll-steamgifts-orphan-keys --output-socket /run/pqpsteam/steamgifts-keys.sock`. It must reuse the signed-in Chromium profile and desktop lock, read the last two thread pages, and write one JSON document to that Unix socket. The socket is `0660`, owned by `asf:taskbot`. Full comment HTML exists only in the producer process and the socket stream. Full code values are persisted only in the consumer's `0600` vault. No shared snapshot file contains codes. The pqpsteam consumer runs as `asf` with the `taskbot` supplementary group. The file-based `--steamgifts-snapshot` option remains for private local tests only.

```json
{
  "schema_version": 1,
  "fetched_at": 0,
  "complete": true,
  "comments": [
    {
      "id": "Goflp5g",
      "numeric_id": "00000000",
      "html": "<div id=\"Goflp5g\" class=\"comment__summary\">...</div>"
    }
  ]
}
```

Each `html` value is one comment summary, not a parent containing nested comments. The runner must not post, reply, reveal, solve, or redeem anything. It must log counts only. A Cloudflare challenge, sign-in prompt, busy desktop, or partial read closes the connection without a document. The runner change is not included here because taskbot has a separate owner.

The named poll interval is `POLL_SECONDS = 1800` in `src/steamgifts.rs`. The owner requires no more than one poll every 30 minutes. Two page reads per poll produce at most four thread page reads per hour. The timer uses `OnUnitInactiveSec=30min`, so a run's duration cannot make the next poll early. `RandomizedDelaySec=30min` with `FixedRandomDelay=no` draws a new delay for every run, so polls land at an irregular 30 to 60 minutes after the previous run ends. A blocked producer state suppresses browser reads on later timer runs.

## State, ids, and consumers

| Item | Producer | Consumer |
| --- | --- | --- |
| SteamGifts JSON stream | taskbot runner command above | `steamgifts::consume_stdin` in the dedicated consumer |
| `State.steamgifts_comments` | `steamgifts::consume` | duplicate/edit/delete detection |
| `State.steamgifts_attempted_keys` | `steamgifts::consume` before ASF | fast at-most-once guard |
| `steamgifts-keys.json` | pqpsteam, mode `0600` | full codes, durable attempt hashes, and fresh evidence |
| `steamgifts-orphan:<comment-id>:<key-hash8>` | `offer_id` | pqpsteam state and the avr ASF tab |
| `steamgifts-orphan:<comment-id>:puzzle` | `puzzle_offer_id` | avr manual-review list |

The separate vault is intentional. An older pqpsteam binary ignores it, so a rollback cannot retry these keys through the ordinary `revealed-keys.json` path. The new state fields have serde defaults and are omitted while empty. Existing offer ids and the avr console contract are unchanged. The vault keeps attempted hashes even after a successful key entry is removed. It also migrates the earlier flat vault format.

The ASF command is preceded by an atomic state write containing the key hash and an atomic vault write containing the irreversible attempt hash and a refused entry. These vault markers survive an older binary rewriting state. A crash between these writes and ASF can lose one redemption, but it cannot repeat an activation. `RateLimited` stops the run and marks that candidate attempted. Other ASF refusals are also never retried automatically. Non-Steam and used entries are persisted as refused before the state save.

Each pending Steam entry records the `fetched_at` of the browser observation that contained its comment. The consumer accepts only a complete stream no older than `POLL_SECONDS`. It refreshes evidence only when the current stream contains the same unchanged comment. An absent, edited, deleted, or stale comment cannot redeem a pending key.

## Puzzle catalogue

The table lists puzzle families actually found in the thread. Comment ids are SteamGifts public permalink ids.

| Family | Comment ids | Local solver |
| --- | --- | --- |
| Plain Steam key | `Goflp5g`, `EtLA8h6` | Yes |
| Base64 | `RMWcoQy`, `tcBTZki` | Yes |
| Base32 | `USVFiBM`, `w7suUMP` | Yes |
| Hex text | `zX8II4E`, `9Xnkk1i` | Yes |
| Binary text | `eveEewC` | Yes |
| ROT13 and fixed Caesar | `YnkhkOY`, `Nywi0JX` | Yes |
| Vigenère with an in-comment passphrase clue | `scpTGYm` | Yes |
| Whole-key reverse and reverse pairs | `6o3ok7i`, `pyibfMe` | Yes |
| First/last or first-two character swaps | `NYLknt8`, `kBcKVvm` | Yes |
| Literal replacement and substitution | `DfVZRrg`, `7JwCI5O`, `KqTBC2D` | Yes |
| Atomic numbers and element names | `ifFu2bn`, `yiVmC7p`, `LF8MJSl` | Yes |
| Arithmetic and number words | `NKXv3al`, `7vx3kzG`, `3DJJXrd` | Yes |
| Alphabet positions and supplied-word letters | `vqsQcMA`, `eZkSy6V`, `agEj2gF` | Yes |
| Missing-character placeholders with a supplied value | `jqpx1rw`, `dhprgw1` | Yes when the value resolves locally |
| Cyrillic characters used as separators | `S0AJdtJ` | Yes |
| Unicode styled characters and combining-mark noise | `c8ZnhoW`, `hlQvcgu` | Yes |
| English Braille | `hlQvcgu` | Yes |
| Explicit 26-letter cipher alphabet | `7OadJla`, `15JPLJM` | Yes when the alphabet is present in the comment |
| External image, URL decoder, developer/publisher lookup, account age/level, open trivia | `1qb2VyK`, `aPCJP3t`, `X3H6p3U`, `ecznjKI`, `UyYQr4y` | No, left for manual review |
| Ambiguous removal, unknown missing characters, emoji tables, nonstandard flips, undirected alphabet neighbours | `cf6bYGI`, `KE3HSM4`, `Rnl5n2l`, `OEqpJQx`, `Wm6LW9m` | No, left for manual review |

A strong puzzle marker suppresses plain-key extraction. This prevents a reversible or encoded string that already looks like a Steam key from being redeemed in its encoded form. The solver returns no candidate when it finds more than one distinct result. Every accepted transformed candidate must differ from the source token through a resolved substitution, placeholder, removal, or named transform. Unresolved parentheses or placeholders fail closed. Dashboard titles are always `SteamGifts orphan key`, never comment text.

## Platform support

pqpsteam redeems Steam keys through ASF. It does not implement arbitrary GOG, Epic, Origin, uPlay, or other-platform code redemption. Explicitly named GOG, Epic, Origin, and uPlay codes become `NotSteam` manual offers, including grouped and contiguous formats. They retain only a masked value in offer state and keep the full value in the owner-only vault. Examples include `vvs1G79`, `2bG18YC`, and `vfVvXLr`.

## Scheduling files

`deploy/systemd/` contains a proposed timer, socket, runner service, and consumer template service. Nothing is installed by this change. The timer starts the oneshot runner service with `Unit=`; that service returns to inactive when the runner exits, so the next 30-minute interval starts from inactivity. The independently enabled socket uses `Accept=yes` and `MaxConnections=1`, so each producer connection starts one `pqpsteam-steamgifts-keys@.service` instance whose stdin is that connected stream. The producer waits for the socket but does not order itself after the consumer. The consumer takes `/var/lib/pqpsteam/pqpsteam.lock`, the lock that `deploy/pqpsteam-state-lock.conf` already gives the ordinary hunt and that the AliExpress daily check-in waits for, so none of them can write the state at the same time.

## Acceptance coverage

`src/steamgifts.rs` tests use comment-summary HTML shaped like the live thread. They cover plain keys, every implemented deterministic family, used keys, placeholders, deleted comments, edited comments, non-Steam keys, duplicate snapshots, rate limits, crash markers, masked state, and old-state loading.

Run these commands from the clone root.

```powershell
cargo test -j 4 --offline steamgifts -- --nocapture
cargo fmt -- --check
git diff --check
```

Regression coverage includes restart-persisted non-Steam refusals, rollback-surviving attempt hashes, ambiguous and unresolved puzzles, fixed dashboard titles, stale evidence, producer-shaped socket bytes, blocked and incomplete streams, explicit non-Steam formats, and the 1800-second cadence. Historical catalogue counts are omitted because the crawl script was not retained.

On 2026-12-05, `cargo test -j 4 --offline steamgifts -- --nocapture` passed 22 tests with 146 filtered out. The SteamGifts module contains 20 tests. The filter also runs two existing tests whose names contain `steamgifts`. `cargo fmt -- --check` and `git diff --check` passed.
