---
cairn: spec
capability: pim
status: current
---

# PIM

The io-pim side of a store. Feature `pim` (with `mail`, no `client`, no SQLite) evaluates an io-pim search filter on a message, src/pim.rs, for a binding holding raw messages (io-maildir, io-mbox) and for the store backend. `all(client, pim)` adds the io-pim backend over a store, `io_pimdir::client::pim` (src/client/pim.rs), which io-pim-backends wraps as `Backend::Pimdir`. io-pimdir names no application: a message naming a command of one is written by that application from the error's code and detail.

### Requirement: A filter evaluated on a mail

`pim_search_hit(filter: &PimSearchFilter, mail: &PimdirMail) -> bool` SHALL tell whether a mail is a hit of an io-pim filter with the store's mail matcher, so a Maildir or an mbox answers the hit set the store's matcher answers. The caller builds the mail: `PimdirMail::read(raw, flags)` from a raw message, `PimdirMail::from_summary(summary, sort_key, flags)` from a summary, its flags spelled by `pim_search_flags` (an IANA keyword canonical, any other flag as spelled). `Text` reads every extracted field (SEARCH §6), `Subject` the title, `Body` the body, an address condition the addresses of its role (every role for `Address`), `Flag` the spelling, `Attachment` the attachment mark, `MessageId` the bare id; a text keeps its prefix and phrase as the query language reads them. A day reads the span of its `PimSearchDay`: `Date` is `start <= t < end`, `AfterDate` is `t >= end`, `BeforeDate` is `t < start`; an instant compares to the second, the instant itself excluded; an undated mail is in no range. No clock and no zone are read.

#### Scenario: A day read in the user's zone
- GIVEN a mail sent at 2026-11-24 00:00 UTC and a `Date` of 2026-11-23 whose span is that day in a zone five hours behind UTC
- WHEN `pim_search_hit` evaluates it
- THEN the mail is a hit of `Date`, and of neither `AfterDate` nor `BeforeDate` (src/pim.rs `a_day_reads_its_span_in_the_users_zone`)

#### Scenario: A filter answers as its query
- GIVEN a filter and the query of the language it stands for
- WHEN both are evaluated on the same mail
- THEN they agree (src/pim.rs `a_filter_answers_as_its_query`)

### Requirement: An io-pim backend over the store

`PimdirPimConfig` (the store `root`, the `account` read, `None` for the one account of mail the store holds, the `producer` name of staged actions, the `outbox` and `copy` of the next send) SHALL serve io-pim's capabilities on a `PimdirPimSession`, opened by `session_open` and refusing a root holding no pimdir.db. The session SHALL read through the lockless reader with the queue overlaid, so a write the process staged shows on the next read, envelopes built from the summaries with no body read. Writes (flags, add, copy, move, delete, trash, send, mailbox create, rename and delete) SHALL be staged on the queue for the owner, a producer opened per batch; one no source performs SHALL stage nothing. A mailbox SHALL be its collection id verbatim (`imap/INBOX`), a role name addressing the mailbox carrying the role. `SortRelevance` and `Vacation` SHALL be declared unsupported. Errors SHALL be `PimdirPimError`, handed over inside io-pim's `PimError` with its code. The session's operations SHALL be public methods, for an application's own commands beside the capabilities. The capabilities SHALL block inside their futures.

#### Scenario: A list after a staged write
- GIVEN a store and a session that staged a flag on a message
- WHEN the envelope list capability runs
- THEN the envelope carries the flag, from the summary, before the owner applied it

### Requirement: A store search narrowed then matched

`search_envelopes` SHALL narrow the walk by the top-level `and` clauses: a day's calendar date as UTC day keys on the sort key, and the unread chip (the latter only while the queue leaves the mailbox quiet), stop one hit past the page in the store's order, and match every item with `pim_search_hit`: read from its body when a clause reads the body (a body not local matches none), else from its summary. A row out of date order SHALL fall back to a whole-mailbox scan, matched, sorted and paginated in memory.

#### Scenario: A body clause
- GIVEN a mailbox whose messages hold a word in the body alone
- WHEN a `Body` search runs
- THEN the messages whose body is local are hits, read from the blob (src/client/pim.rs `a_body_clause_reads_the_local_body`)
