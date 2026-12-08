# Owner key hand-off

pqpsteam publishes `/var/lib/pqpsteam-owner-keys/owner-keys.json`. The file contains full keys and is not dashboard state. Only `asf` and `avr-dashboard`, through the dedicated `pqpsteam-owner-keys` group, can read it.

## Producer contract

Schema version 1. The producer replaces the file atomically. The temporary file is created mode 0640 and renamed in the same directory.

```json
{
  "schema_version": 1,
  "items": [
    {
      "id": "key-stash:<sha256>",
      "key": "<full key>",
      "title": "<game>",
      "site": "<site>",
      "source_url": "https://<source>/<page>",
      "kind": "steam_already_owned",
      "stashed_at": 100,
      "giveaway": {
        "state": "blocked",
        "reason": "region_unknown",
        "manual_allowed": false
      }
    }
  ],
  "commands": {"used-<hex>": "pending", "giveaway-<hex>": "done"}
}
```

`kind` is one of `gog`, `other_platform`, `steam_already_owned`, or `steam_manual`. IDs are stable and contain no key material. `key-stash:<sha256>` hashes the normalized key. SteamGifts IDs have the form `steamgifts-orphan:<comment>:<hash prefix>`. Revealed-key IDs are the original offer ID. The producer sorts newest first, removes duplicate keys, and never lists a key whose hash a used command recorded. It also redacts an exact occurrence of the item's own key from title, site, and source URL.

Sources are `stashed-keys.json`, `revealed-keys.json`, and refused entries in `steamgifts-keys.json`. Steam `AlreadyPurchased` entries stay in their vault with `steam_already_owned`; other failed Steam entries use `steam_manual`. Non-Steam SteamGifts entries use `gog` or `other_platform`. Older vaults without platform metadata are classified from the corresponding offer status and detail.

No full key enters `state.json`, offer details, stdout, stderr, or error strings. The publisher's errors name paths only.

## Consumer command contract

avr writes each owner request as its own file `/var/lib/pqpsteam-owner-keys/commands/<id>.json`, mode 0640, created by one atomic rename and never rewritten:

```json
{"schema_version":2,"id":"used-<24 hex>","kind":"used","ids":["key-stash:<sha256>"]}
```

`kind` is `used` or `giveaway`; the file name is the `id` plus `.json`. The command contains IDs only. pqpsteam only reads this directory, skipping names that start with `.` (avr's temporary files) or do not end in `.json`; it never renames or deletes a command file. avr deletes a command file only after the published view reports that command `done`.

pqpsteam keeps its own ledger, `/var/lib/pqpsteam-owner-keys/command-ledger.json`, mode 0600, with each seen command's kind, IDs, resolved key hashes and state, and the set of used key hashes. Before settings and interval early exits, it records each new command in the ledger before acting on it. For a used command it first resolves the IDs to normalized key hashes across the stash, revealed-key vault, and SteamGifts vault and saves them in the ledger; it then removes every copy carrying any recorded hash from all three vaults on every run, so a partially failed removal finishes on the next run and a copy that returns in any vault is removed again. Matching runner jobs are withdrawn. A Creating entry first becomes a Reconcile job and is marked `owner_used`, which forbids any later Prepare or Create for it; its copy stays until a confirmed Created or NotCreated result, and the command stays `pending` meanwhile. Every used hash is also remembered by the SteamGifts vault, so a later comment carrying that key is neither kept nor redeemed, even when that vault never held it. If command processing fails, the run stops before any other work, so no job is dispatched from an unprocessed stash. A used command becomes `done` when no vault holds any of its hashes; a giveaway command becomes `done` once it has been applied. A command already in the ledger is never applied again, and ledger entries whose files avr has removed are dropped; the used hashes stay. Unknown IDs remain harmless.

The view's `commands` map reports each command still present as `pending` or `done`. avr hides the IDs of used commands that are not yet done.

## SteamGifts giveaway jobs

Automatic creation uses only `pqpsteam.stash.create_owned_key_giveaways` in `/var/lib/pqpsteam-settings/settings.json`. Its default is false. There is no second flag. The ASF card edits that field through the existing pqpsteam settings API.

Each `giveaway` object has `state` (`unsupported`, `waiting`, `blocked`, `queued`, `creating`, `created`), optional `reason`, optional confirmed `url`, and `manual_allowed`. `reason` is a stable code, exactly one of `free_promotion`, `no_cv`, `deny_list`, `empty_allowlist`, or `region_unknown`. pqpsteam never writes English decision text or waiting explanations into this field. A persisted blocked reason that is not recognized is logged by key hash and projected as blocked with no `reason`. Only stashed Steam keys support this workflow. `manual_allowed` is true only when the existing eligibility decision is Create and no job is active.

The owner queues one key through a `giveaway` command:

```json
{"schema_version":2,"id":"giveaway-<24 hex>","kind":"giveaway","ids":["key-stash:<sha256>"]}
```

pqpsteam applies it once through the same ledger as `used` commands. It sets `owner_requested` on matching entries in `stashed-keys.json`. `owner_requested` permits that key's job while automatic creation remains off. It remains set through dispatch and indeterminate results, so turning automatic creation off cannot withdraw an active job. It clears when creation is confirmed, or when reconciliation confirms no giveaway was created. A request for a blocked key cannot bypass eligibility. With automatic creation off and no manual request, pqpsteam writes neither Prepare nor Create jobs.

A manual request for a key with recorded region evidence, an app ID, and unknown CV queues Prepare. Prepare carries no key. Only its successful CV/free-promotion result can advance that key to Create. Region evidence, an app ID, non-free promotion, and usable CV remain mandatory for Create. The card offers the manual action for this Prepare path while evidence is incomplete only in CV.

pqpsteam remains the only writer of `/var/lib/pqpsteam-steamgifts-key-jobs/jobs/steamgifts-key-jobs.json`, mode 0640. Schema version 2 contains `jobs[]`; each job has `id` (the key hash without `key-stash:`), `action` (`prepare`, `create`, `reconcile`), `attempt`, optional `app_id`, `name`, `region`, and `key` only for Create. The taskbot scope consumes only this file and writes only `/var/lib/pqpsteam-steamgifts-key-jobs/results/steamgifts-key-results.json`, mode 0640. A result has `id`, `action`, `attempt`, optional `ok`, `cv`, `free_promotion`, `url`, and `outcome` (`not_created`, `created`, `unknown`). pqpsteam alone applies results to `state`, `job`, `create_attempt`, and `region_evidence`.

The dedicated `pqpsteam-steamgifts-key-runner` group separates the handoff from both key vaults. `asf` owns the producer directory and `taskbot` owns the consumer directory. The taskbot unit makes the jobs directory read-only, makes only the results directory writable, and denies `/var/lib/pqpsteam`, `/var/lib/pqpsteam-owner-keys`, and `/etc/pqpsteam/cookies`.

Unknown or deny-list regions, empty allowlists, ambiguous multi-app packages, missing CV, missing app data, free promotions, and no-value CV never produce a Create job. Existing state and attempt rules prevent duplicate creation. A created URL is accepted only in the confirmed SteamGifts giveaway shape.

`allowpurchasefromrestrictedcountries` and `purchaserestrictedcountries` describe sales, not activation. The owner chose to take the key's region from Steam's run restriction: the runner derives `Allowed` only from `onlyallowrunincountries`. A complete package without it is Global. `prohibitrunincountries`, `allowrunincountries`, `onlyallowincountries`, legacy `restrictedcountries` and `onlyallowrestrictedcountries`, and unrecognized country-related fields fail closed. Regions recorded by older builds came from purchase restrictions; on load they become Unknown and the package is inspected again. The real ASF responses behind this rule are in `PICS_ACTIVATION_EVIDENCE.md`.

## Host preparation

Run as root after reviewing the script. It creates the owner-key and runner groups, grants runner access to `asf` and `taskbot`, creates the setgid directories, and installs the pqpsteam drop-in. The avr unit adds the owner-key group and read-only access to the view plus read-write access only to `commands`.

```bash
bash deploy/install-owner-keys-permissions.sh
install -m 0644 deploy/systemd/taskbot-steamgifts-key-jobs.service /etc/systemd/system/
install -m 0644 deploy/systemd/taskbot-steamgifts-key-jobs.path /etc/systemd/system/
systemctl daemon-reload
install -m 0755 deploy/install-key-job-firewall.sh /usr/local/sbin/pqpsteam-key-job-firewall
/usr/local/sbin/pqpsteam-key-job-firewall
systemctl enable --now taskbot-steamgifts-key-jobs.path
```

Deploy in this order. Keep the automatic-creation switch off throughout.

1. Install the groups and directories. Stop any existing key-job consumer.
2. Install the new pqpsteam binary and run one pqpsteam pass. `migrate_legacy_jobs` moves an outstanding `/var/lib/pqpsteam/steamgifts-key-jobs.json` into the jobs directory and converts every Create to Reconcile without its key. The old jobs and results files stay in `/var/lib/pqpsteam` as `steamgifts-key-jobs.migrated.json` and `steamgifts-key-results.migrated.json`, mode 0600, for audit; every outstanding job is asked again, so no old result is carried into the taskbot-owned `results/`. Migration refuses to overwrite either new file or an earlier archive.
3. Install the taskbot binary and bridge together, install both units, and install the bridge-port firewall rule. The rule drops loopback connections to port 18093 from any socket not owned by `taskbot`; the script ends with `--check`, which must print `taskbot: ok` and a refused `nobody` probe. Runtime rules do not survive a reboot, so the key-job unit runs `pqpsteam-key-job-firewall --rules` as root before every run; a failure there stops the run before the bridge starts.
4. Enable the path unit. Do not move or replay an old Create manually.

Every repository unit that invokes the binary carries the owner-key group and `ReadWritePaths=-/var/lib/pqpsteam-owner-keys -/var/lib/pqpsteam-steamgifts-key-jobs/jobs`. The runner producer units are `pqpsteam.service`, `pqpsteam-steamgifts-keys@.service`, and `pqpsteam-aliexpress.service`; the installer writes the access for `pqpsteam.service` and `pqpsteam-aliexpress.service` as `70-owner-keys.conf` drop-ins. The runner consumer is `taskbot-steamgifts-key-jobs.service`, started by `taskbot-steamgifts-key-jobs.path`.

| Invoking unit | Command | Owner-key writes | Other state writes |
| --- | --- | --- | --- |
| `pqpsteam.service` plus `pqpsteam-state-lock.conf` | hunt | View and command ledger | `StateDirectory=pqpsteam` |
| `pqpsteam-steamgifts-keys@.service` | `steamgifts-keys --steamgifts-stdin` | View and command ledger | `StateDirectory=pqpsteam` |
| `pqpsteam-aliexpress.service` through `pqpsteam-aliexpress-daily.sh` | `aliexpress-daily` | View and command ledger | `StateDirectory=pqpsteam` |

Their only writable exception for owner keys is the producer-owned root. None can write avr's `commands` directory. The avr unit bind-mounts the whole producer root read-only, then reopens only `commands` read-write. Mounting the directory lets each request open the current atomically renamed view instead of pinning one inode. Keep `/var/lib/pqpsteam` inaccessible to avr. Do not add avr to `asf` or any group that can read the original vaults. The existing avr unit's `taskbot` group is unrelated to owner keys and remains required for screen handoff files.

## Reproduction

Use synthetic keys only.

```powershell
cargo test --locked owner_keys
cargo test --locked owner_view_contains_all_kept_sources
cargo test --locked a_non_steam_key_is_listed_and_mark_used_keeps_it_gone
cargo test --locked already_purchased_is_owned_and_stashed
cargo test --locked manual_request_queues_one_eligible_key_while_automatic_creation_is_off
cargo test --locked manual_request_prepares_an_unknown_cv_then_creates_only_with_all_evidence
cargo test --locked manual_prepare_never_dispatches_create_for_any_failed_gate
cargo test --locked mark_used_removes_every_vault_copy_and_withdraws_an_inflight_create
cargo test --locked mark_used_keeps_the_command_until_an_indeterminate_create_is_reconciled
cargo test --locked a_used_key_that_comes_back_in_another_vault_is_removed_again
cargo test --locked a_used_key_awaiting_reconciliation_is_never_created_again
cargo test --locked a_key_marked_used_from_another_vault_is_never_kept_or_redeemed_here
cargo test --locked a_consumed_giveaway_request_is_not_reapplied_after_reconciliation
cargo test --locked a_manual_creation_is_confirmed_with_a_link_and_never_created_twice
cargo test --locked blocked_keys_expose_stable_reason_codes_and_cannot_be_manually_queued
cargo test --locked unknown_persisted_block_reason_is_not_projected_as_text
cargo test --locked owner_giveaway_command_marks_only_the_requested_kept_key
cargo test --locked owned_key_giveaway_creation_is_opt_in
```

On the host, compare `stat` ownership and modes, then use `nsenter` with each service's UID, GID, and supplementary groups. `avr-dashboard` must open `owner-keys.json` read-only and create and delete files in `commands`. `asf` must list and read `commands`, and replace the view and the ledger. `sts2-dashboard`, `taskbot`, and `ubuntu` must fail to open the view. Never print file contents during these checks.

## Quasarzone public-board snapshot

The Quasarzone handoff is independent of owner keys. Its producer, consumer, permissions, compatibility, and verification contract are in `docs/QUASARZONE_SNAPSHOT.md`.
