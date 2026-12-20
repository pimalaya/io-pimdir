# Night plan, 2026-12-19 to 2026-12-20

Two tasks, run by one orchestrating session, in this order: the search hit (io-pim cairn, search-evaluated-in-the-binding), then the pimdir backend (this change). Morning target: `pim_backend!` gone from Himalaya, no `search` module in its `app!`, every gate at its baseline. Then the push, the git pins and the merge of coroutine-v2 into master, which are the owner's, by day.

## Grants for the night

- Local commits, **unsigned** (`git -c commit.gpgsign=false commit`), conventional messages, no trailer, one commit per repository at the end of each task (code), one at the end of the night per repository (docs). The orchestrator commits; subagents write files and never run a git write command.
- No push, no tag, no release, no publish, no relock against git. Dependencies between the repositories of the night go through `[patch.crates-io]` path patches (`io-pimdir = { path = "../io-pimdir" }` and the like), added where missing.
- No live account, no network write outside the local Stalwart container.
- The machine overheats: every cargo run is `CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 nice -n 19`, one build at a time on the machine, so one subagent building at a time.

## Starting state

| Repository | Branch | Commit |
|---|---|---|
| io-pim | master | c68b9c2 |
| io-pimdir | master | b08f0d7 (this plan) |
| io-maildir | coroutine-v2 | 3656472 |
| io-mbox | coroutine-v2 | 7cad061 |
| io-pim-backends | master | 5df8463 |
| himalaya | coroutine-v2 | d4f34138 |

Gate baselines (2026-12-19, release binaries against v3 7f046588):

- Local (Maildir, mbox, pimdir): 1450 of 1456; the 6 are the malformed encoded-word cases accepted on 2026-12-15.
- HTTP: 328 of 332; the 4 (`gm repl`, `gr repl`, `gm-cmd repl vacation`, `both repl`) are secret command run counts, the account memo kept across failed commands, waiting on the owner.
- Stalwart IMAP: 688 of 697, JMAP 574 of 575; the differences are Stalwart refusing quick successive SMTP connections (`SMTP greeting failed: unexpected EOF`), which v3 hits too; rerun a differing case spaced 3 s apart before counting it.
- Himalaya: every test, the 18 clippy sets (the list is in its CONTRIBUTING.md and in the endpoints-by-delegation journal).

## Setup, if the scratchpad was cleared (reboot)

The scratchpad is a tmpfs. Rebuild it before the first gate:

1. Harness: copy himalaya/cairn/changes/archive/rebuild-from-a-flat-yardstick/parity to scratchpad/harness and rewrite its scratch path to the current one.
2. v3: `git -C himalaya archive 7f046588` into scratchpad/v3src, build it release into scratchpad/v3target, copy the binary to scratchpad/parity/v3/himalaya.
3. New: build Himalaya release into scratchpad/newtarget, copy to scratchpad/parity/new/himalaya, after each task.
4. Stalwart: `DOCKER_HOST=unix:///run/user/1000/docker.sock docker start himalaya-cmp-stalwart`, its work dir scratchpad/stalwart created first; stop it after the run.
5. python3 only through `nix-shell -p python3 --run "python3 -I ..."`.

## Ruled before the night

1. **No query text in io-pim.** The pimdir backend searches with the filter's pushdown and evaluates each item with pimdir's mail matcher, read from the body when the filter reads it, else from the summary (Himalaya src/pimdir/backend.rs, `search_envelopes`, `matches`, `reads_body`). The hit function serves it as it serves Maildir and mbox, so the parsed query stashed on the config goes and `PimSearch` is unchanged. Open point 1 of the proposal is closed this way.
2. **The hit function** lives in io-pimdir behind `pim`: `pim_search_hit(filter: &PimSearchFilter, mail: &PimdirMail) -> bool`, `PimdirMail` built by the caller (`PimdirMail::read(raw, flags)` for a raw message, `PimdirMail::from_summary` for a summary). Dates are absolute in the filter, so neither `now` nor a zone travels.
3. **A search case that differs** because the filter lost a field (`attachment:<text>` lowered to `Text`) gets its own filter variant in io-pim, which IMAP, JMAP, Gmail and Graph translate exactly as they translate `Text` today (no server behaviour changes). Any other difference in a search case (a date, a word split) stops the task.
4. **The split of Himalaya's src/pimdir/backend.rs:** what the io-pim capabilities run (resolve a mailbox, list, search, get, flags, add, send, copy, move, delete, mailbox create, rename and delete, store support) moves into io-pimdir's `pim` module on io-pim types, as methods of the session; what only the raw `pimdir` commands print (queue rows, refused, parked, status) stays in Himalaya as functions over that session, which exposes its reader, producer and blobs. One implementation of each operation, no copy.
5. **Errors**: io-pimdir's `pim` returns `PimError` with its codes and the store's messages. A message naming a Himalaya command (`himalaya pimdir performer ...`) is written by Himalaya from the code and the detail; io-pimdir names no application.
6. **Outputs**: the raw commands convert io-pim types to Himalaya's with the conversions the unified commands already use.
7. **The backend blocks** inside its `async fn`, as today; io-pim-backends documents it for async applications.

## Task 1: the search hit

1. io-pimdir: feature `pim` (io-pim, io-free, `client`, `mail`), module `pim` with `pim_search_hit` and its unit tests, one per filter variant, on messages built in the test; `PimdirMail::from_summary` and `read` public if they are not. The primitives (`fold::holds`, `extract.column`, `seeks`) stay `pub(crate)`: the walk is inside the crate.
2. io-pim: `PimSearchMatch` and `PimSearchMatchParams` removed.
3. io-maildir, io-mbox: depend on `io-pimdir` (features `pim`, `mail`, path patch), drop `Yields<PimSearchMatch>` and their `Hits` keep, call `pim_search_hit(filter, &PimdirMail::read(raw, flags))` in the coroutine, tests adapted.
4. io-pim-backends: bounds follow (no `PimSearchMatch`).
5. Himalaya: `search` module of src/app.rs, the query set on the App before the run and `SearchEmailsQuery::matches` removed; its own pimdir backend's `matches` calls `pim_search_hit` on the filter, the stashed `query` field replaced by the params' filter.
6. Gates: io-pimdir tests and clippy with and without `pim`; io-pim, io-maildir, io-mbox, io-pim-backends tests and clippy `--all-features`; Himalaya tests, 18 clippy sets, the three parities at baseline.
7. Commit each repository: `refactor: evaluate the search hit in the binding` (io-pim: `refactor!: drop the search match request`; io-pimdir: `feat: evaluate a search filter on a mail`).

## Task 2: the pimdir backend

1. io-pimdir, module `pim`: `PimdirPimConfig` (what Himalaya's config holds: the store root and the account selection), `PimdirPimSession` (reader with the queue overlaid, blobs, resolved account, store identity), the io-pim traits (`PimBackend`, `PimSessionOpen`, `PimCapabilities` and the 17 capabilities of Himalaya's src/pimdir/pim.rs), and the operations of ruling 4 on io-pim types. Tests: the store tests of Himalaya's src/pimdir/backend.rs that cover these operations move with them, on a store seeded as they seed it.
2. io-pim-backends: feature `pimdir`, `Backend::Pimdir(PimEndpoint<PimdirPimConfig>)`, `BackendKind::Pimdir`, the blocking note; clippy with each backend alone and all but one, as before.
3. Himalaya:
   - src/backends.rs: `HimalayaBackend` becomes `io_pim_backends::Backend`; `pim_backend!`, the `Bindings` and `Pimdir` aliases and the `PimNone` import go; `kind()` maps `BackendKind::Pimdir`.
   - src/config/pim.rs builds the pimdir endpoint from io-pimdir's config.
   - src/pimdir/pim.rs removed; src/pimdir/backend.rs keeps only ruling 4's raw-only part; the raw commands take the session through `PimEndpoint::session_mut()` and convert (ruling 6).
4. Gates: io-pimdir tests and clippy on every feature set with `pim`; io-pim-backends as above; Himalaya tests, 18 clippy sets, three parities at baseline (the local suite carries every pimdir case).
5. Commit: io-pimdir `feat: serve io-pim over a store`, io-pim-backends `feat: add the pimdir backend`, Himalaya `refactor: run pimdir through io-pim-backends`.

## Task 3: docs, last

- io-pim: search-evaluated-in-the-binding folded into spec/mail.md, log 2026-12-20, status landed.
- io-pimdir: this change folded (a new spec/pim.md, search.md), log 2026-12-20, status landed, CHANGELOG Unreleased.
- io-maildir, io-mbox: pim.md scenario ("the search asking the host whether each message is a hit" becomes "the search evaluated in the coroutine"), logs, changelogs.
- io-pim-backends: spec backends.md gains the pimdir backend, log.
- Himalaya: specs that name the search module, the app catalogue or `pim_backend!` (packaging.md, backends.md and others found by grep), log, changelog.
- Commit each: `docs: fold the search hit and the pimdir backend`.

## Stop rules

- A gate below its baseline: find the cause in the outputs (the harness keeps both sides per case); fix it within the rulings above; if the fix needs a ruling not written here (a new io-pim type, an output changed, a date or word-split difference), stop the task, leave its tree uncommitted, write why in the journal, and go to task 3 for what landed.
- Task 2 does not start before task 1 is committed at baseline.
- A build or test fails twice on the same error after a fix: stop the task, journal it.
- A reboot: resume from the journal and the commits; rebuild the scratchpad (Setup).
- Never use git to recover a file; never change a test to hide a regression.

## Journal

The orchestrator appends to journal.md beside this file after each step: what ran, the gate numbers, the commit ids, any stop. The morning report is its last entry: what landed, the gates, what is left before the push.

## Ruled at the start of the night (2026-12-19)

8. **A search day carries its bounds.** `PimSearchFilter::Date`, `AfterDate` and `BeforeDate` hold a `PimSearchDay`: the day (`NaiveDate`, which the server translations read as today) and its span in the user's zone, `[start, end)` in Unix seconds, computed by Himalaya's lowering. `pim_search_hit` reads the span: `Date` is `start <= t < end`, `AfterDate` is `t >= end`, `BeforeDate` is `t < start`. No zone travels, and Maildir and mbox keep v3's days in the user's zone (the local suite runs in Asia/Kolkata).
9. **If time and credit are left** (owner, 2026-12-19): agents try migrating Cardamum and Calendula onto coroutine-v2, to see whether it holds; same grants, after task 3.
