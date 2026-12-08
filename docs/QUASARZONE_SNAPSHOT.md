# Quasarzone hot-deal snapshot

Quasarzone challenges the server's non-browser clients. The taskbot Chromium reads the public list and the selected post bodies. pqpsteam consumes the resulting snapshot instead of fetching Quasarzone directly.

## Data shape and handoff

`taskbot-runner --quasarzone-snapshot` writes `/var/lib/taskbot/quasarzone-snapshot.json` atomically, mode `0640`, owned by `taskbot:taskbot`. The parent directory keeps its existing `taskbot` group permission. pqpsteam runs as `asf` with `SupplementaryGroups=taskbot`, so it can read the file without a new group or write access.

```json
{
  "schema_version": 1,
  "source": "quasarzone",
  "list_url": "https://quasarzone.com/bbs/qb_saleinfo",
  "written_at": 1796700000,
  "complete": true,
  "posts": [
    {
      "number": "2007202",
      "title": "스팀 무료 게임",
      "url": "https://quasarzone.com/bbs/qb_saleinfo/views/2007202",
      "body": "<h1 ...>...</h1>"
    }
  ]
}
```

Only a complete read replaces the snapshot. Every run also writes `/var/lib/taskbot/quasarzone-snapshot.attempt.json`, `{"schema_version":1,"attempted_at":<unix>,"error":null|"<reason>"}`, where the reason is `challenge`, `http_error`, `list_mismatch`, `post_mismatch`, `timeout`, `incomplete`, `handoff`, `desktop_busy`, `waiting_for_desktop` (written before the desktop-lock wait), `reading` (written once the lock is held; both are replaced when the run ends), `bridge_not_ready` (the userscript did not start within 90 s), or `producer_error`. A skipped or failed run therefore never hides posts the last complete read found from a hunt that has not consumed them yet; `seen_threads` keeps a post from being offered twice. pqpsteam rejects a snapshot older than 90 minutes and names the last attempt's reason in that error. The age limit is two 30-minute producer periods plus the timer's 30-second randomized delay. `written_at` is Unix seconds from the same server clock used by pqpsteam, compared with a clock read after the file is opened.

A file was chosen over a socket because this is a one-way handoff, the consumer runs every 30 minutes, and an atomic file preserves an explicit stale state when the producer is down. No consumer socket service or connection lifecycle is needed.

## Producers and consumers

| Component | Reads | Writes |
| --- | --- | --- |
| `taskbot-quasarzone-snapshot.service` | Public Quasarzone list and selected posts through Chromium; `/var/lib/taskbot/handoff` and the runner settings | `/var/lib/taskbot/quasarzone-snapshot.json`, `/var/lib/taskbot/quasarzone-snapshot.attempt.json`, and their same-directory temporary files |
| `taskbot-quasarzone-snapshot.timer` | Calendar | Starts the producer every 30 minutes |
| pqpsteam hunt | `/var/lib/taskbot/quasarzone-snapshot.json`; the attempt file only to explain a missing or stale snapshot | Existing `state.json`, including unchanged offer IDs and `seen_threads` entries |

The bridge action string is `quasarzone-snapshot`. The runner endpoint is `/quasarzone-snapshot`. The CLI flags are `--quasarzone-snapshot` and `--output`. The pqpsteam override is `--quasarzone-snapshot <path>`. The read-only `quasarzone-snapshot` command prints the parsed records as JSON without contacting ASF or changing state. The source key remains `quasarzone`; the displayed source remains `퀘이사존 핫딜`; offer IDs remain `quasarzone:qz<number>` and `seen_threads` entries remain `qz<number>`.

The title filter is the existing Steam-plus-free filter. The producer sends every matching row on the page. pqpsteam removes seen posts before applying `pqpsteam.limits.max_threads_per_run`, so an old row cannot hide a newer match. The other board scanners are unchanged.

A complete list must show at least 30 distinct sale posts (page 1's size in the captured list) and, after the last row, the rendered pagination footer with page 1 active and page 2 available; pinned or duplicated rows are read once each. Those markers come from the captured first-page Chromium shape. A post must finish at the requested URL and name that same post in its canonical link. The producer reads at most 30 matching posts; more fail the read as `list_mismatch`. The runner allows `60 + 31 × 30` seconds (`QUASARZONE_TIMEOUT`: browser start plus the list and 30 posts at the bridge's 30-second request limit).

## Desktop and failure behavior

The producer takes `/var/lib/taskbot/desktop.lock` before starting Chromium. It skips while a handoff is waiting and checks for a handoff every 100 ms during desktop startup and bridge readiness, then every 2 seconds while reading. A preempted or timed-out read records its reason in the attempt file and keeps the last complete snapshot, never an empty success. A busy desktop is left for the next timer period rather than starting a second profile session.

pqpsteam rejects missing, malformed, unsupported, incomplete, erroneous, future-dated, and stale snapshots. The failure is appended to `state.last_errors` as `퀘이사존 핫딜: ...`. It never records zero Quasarzone deals as a successful scan. Other boards continue their existing scans.

## Installation

Install the taskbot binary and bridge together. The bridge must report version 1.38.0 or newer (taskbot #15). Then install both units. No deploy or merge is part of opening the pull requests.

```bash
install -m 0644 deploy/systemd/taskbot-quasarzone-snapshot.service /etc/systemd/system/
install -m 0644 deploy/systemd/taskbot-quasarzone-snapshot.timer /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now taskbot-quasarzone-snapshot.timer
systemctl start taskbot-quasarzone-snapshot.service
```

Keep the existing pqpsteam `SupplementaryGroups=taskbot` and `ProtectSystem=strict`. The consumer needs read access only. Do not grant taskbot access to `/var/lib/pqpsteam`, owner keys, or store cookies.

## Acceptance and reproduction

The positive test compares every consumer-visible field of a direct fetch against the snapshot for the same captured list and post. The captured list has 30 rows and no current Steam-plus-free title, so the parity fixture adds one title pointing at the captured post. Negative tests cover a challenge, a failed later post, incomplete data, stale data, and a missing file. The bridge tests use the captured Chromium HTML and the serializer test uses the same envelope and post shape.

```powershell
node --test bridge.test.mjs
cargo test --locked
cargo test --locked quasarzone
```

On the server, run the producer only while the regular runner is idle. Stop `taskbot-runner.timer`, wait for `taskbot-runner.service` and `taskbot-handoff.service` to become inactive, and hold `/var/lib/taskbot/desktop.lock` for the entire dry run. Restore the timer on exit. Check the live snapshot with `pqpsteam quasarzone-snapshot --quasarzone-snapshot <path>`. A negative live observation can use an intentionally stale copy of the real snapshot; pqpsteam must log the stale error and produce no Quasarzone records.
