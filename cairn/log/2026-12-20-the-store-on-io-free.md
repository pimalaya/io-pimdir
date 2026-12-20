---
cairn: log
change: the-store-on-io-free
landed: 2026-12-20
---

# The store on io-free, the io-pim side

The part of the change that brings the store into Himalaya landed in the night of 2026-12-19 (changes/the-store-on-io-free, night.md and journal.md). The change stays `active`: the push, Himalaya's git pins and the merge of coroutine-v2 into master are the owner's, and the later phases (the engine and the reading side on io-free, the other applications, the CLI out of the crate) are changes of their own.

## What moved

- **Feature `pim`** (io-pim, `mail`, chrono, io-free, secrecy; no `client`, no SQLite): `pim::pim_search_hit(filter, &PimdirMail)` evaluates an io-pim `PimSearchFilter` with the store's mail matcher, its days read from the span of `PimSearchDay` (io-pim's search-evaluated-in-the-binding, ruling 8 of night.md), and `pim::pim_search_flags` spells a message's flags as the matcher reads them. io-maildir and io-mbox call it in their coroutine. The matcher's `term` and `dated` became crate-visible for it; the primitives stay `pub(crate)`. Commit 0db0443 (pim.md "A filter evaluated on a mail", search.md "Search compiles by domain").
- **The store backend** `client::pim` under `all(client, pim)`, moved from Himalaya's src/pimdir/pim.rs and backend.rs: `PimdirPimConfig`, `PimdirPimSession` (reader with the queue overlaid, blobs, account, producer name) and its public operations, the io-pim capabilities, `PimdirPimError` inside `PimError` naming no application, the store tests that cover these operations moved with them. Commit abfac22 (pim.md "An io-pim backend over the store", "A store search narrowed then matched").

No format, schema, statement or store behaviour changed. All local, unsigned, path patches (io-pim), not pushed.

Gate: 552 lib tests with `client,pim`, clippy on every feature set with `pim`; downstream io-maildir, io-mbox, io-pim-backends and Himalaya at baseline (local parity 1450 of 1456, HTTP 328 of 332, Stalwart JMAP 575 of 575, IMAP 688 of 697 with the SMTP greeting failures rerun 3 s apart).

## Left

- With `pim`, the crate needs Rust 1.92, through pimalaya-config; its lock pins the git revisions of io-env, io-free, io-fs, io-notify, io-process and pimalaya-config.
- Suspected v3 bug, kept as migrated (reproduced, not fixed): the search pushdown (`PimdirPushdown`) bounds the walk by a day's calendar date as UTC day keys, while the match reads the day's span in the user's zone, so `date:D` in a zone ahead of UTC can skip messages of D sent before midnight UTC.
- The 517k-store performance gate was not run: no store path changed, only who calls it.

Capabilities moved: pim new ("A filter evaluated on a mail", "An io-pim backend over the store", "A store search narrowed then matched"), search ("Search compiles by domain" names `pim`).
