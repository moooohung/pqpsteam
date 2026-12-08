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

An incomplete read has `complete: false`, no posts, and `error` set to `challenge`, `http_error`, `list_mismatch`, `post_mismatch`, `timeout`, or `handoff`. A producer error replaces the previous snapshot so pqpsteam reports the failed attempt immediately. A producer that cannot start leaves the old file in place; pqpsteam rejects it after 90 minutes. The age limit is two 30-minute producer periods plus the timer's 30-second randomized delay. `written_at` is Unix seconds from the same server clock used by pqpsteam.

A file was chosen over a socket because this is a one-way handoff, the consumer runs every 30 minutes, and an atomic file preserves an explicit stale state when the producer is down. No consumer socket service or connection lifecycle is needed.

## Producers and consumers

| Component | Reads | Writes |
| --- | --- | --- |
| `taskbot-quasarzone-snapshot.service` | Public Quasarzone list and selected posts through Chromium; `/var/lib/taskbot/handoff` and the runner settings | `/var/lib/taskbot/quasarzone-snapshot.json` and its same-directory temporary file |
| `taskbot-quasarzone-snapshot.timer` | Calendar | Starts the producer every 30 minutes |
| pqpsteam hunt | `/var/lib/taskbot/quasarzone-snapshot.json` | Existing `state.json`, including unchanged offer IDs and `seen_threads` entries |

The bridge action string is `quasarzone-snapshot`. The runner endpoint is `/quasarzone-snapshot`. The CLI flags are `--quasarzone-snapshot`, `--output`, and `--max-posts`. The pqpsteam override is `--quasarzone-snapshot <path>`. The read-only `quasarzone-snapshot` command prints the parsed records as JSON without contacting ASF or changing state. The source key remains `quasarzone`; the displayed source remains `퀘이사존 핫딜`; offer IDs remain `quasarzone:qz<number>` and `seen_threads` entries remain `qz<number>`.

The title filter is the existing Steam-plus-free filter. The producer cap is 12, matching pqpsteam's default `pqpsteam.limits.max_threads_per_run`. If that setting is raised, raise `--max-posts` in the producer unit to the same value, up to 50. pqpsteam applies its current cap again after removing seen posts. The other board scanners are unchanged.

## Desktop and failure behavior

The producer takes `/var/lib/taskbot/desktop.lock` before starting Chromium. It skips while a handoff is waiting and checks for a handoff every 2 seconds while reading. A preempted or timed-out read publishes an incomplete snapshot, never an empty success. A busy desktop is left for the next timer period rather than starting a second profile session.

pqpsteam rejects missing, malformed, unsupported, incomplete, erroneous, future-dated, and stale snapshots. The failure is appended to `state.last_errors` as `퀘이사존 핫딜: ...`. It never records zero Quasarzone deals as a successful scan. Other boards continue their existing scans.

## Installation

Install the taskbot binary and bridge together. The bridge must report version 1.36.1 or newer. Then install both units. No deploy or merge is part of opening the pull requests.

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
