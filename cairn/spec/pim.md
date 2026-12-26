---
cairn: spec
capability: pim
status: current
---

# PIM

The io-pim side of a store. Feature `pim` with `mail` (no `client`, no SQLite) evaluates an io-pim search filter on a message, src/pim.rs, for a binding holding raw messages (io-maildir, io-mbox) and for the store backend. `client` and `pim` add the io-pim backend over a store, `io_pimdir::client::pim`: the half every domain shares (src/client/pim.rs), the mail (src/client/pim/mail.rs), what raw items share (src/client/pim/item.rs), the contacts (src/client/pim/contact.rs) and the calendars (src/client/pim/calendar.rs), which io-pim-backends wraps as `Backend::Pimdir`. io-pimdir names no application: a message naming a command of one is written by that application from the error's code and detail.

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

`PimdirPimConfig` (the store `root`, the `account` read, the `producer` name of staged actions, the `outbox` and `copy` of the next send) SHALL serve io-pim's capabilities on a `PimdirPimSession`, opened by `session_open` and refusing a root holding no pimdir.db, or an `account` a store with collections does not hold. The session SHALL read through the lockless reader with the queue overlaid, so a write the process staged shows on the next read. Writes SHALL be staged on the queue for the owner, a producer opened per batch; one no source performs SHALL stage nothing. Errors SHALL be `PimdirPimError`, handed over inside io-pim's `PimError` with its code and as its origin, so an application words its own codes, configuration keys and commands. The session's operations SHALL be public methods, for an application's own commands beside the capabilities. The capabilities SHALL block inside their futures.

`store_support` SHALL say how the sources serve a write per their declarations, over the collections of the domain of the capability; a capability the backend itself refuses SHALL stay refused, whatever a source declares.

#### Scenario: A list after a staged write
- GIVEN a store and a session that staged a flag on a message
- WHEN the envelope list capability runs
- THEN the envelope carries the flag, from the summary, before the owner applied it

### Requirement: The account of a call is its domain's

A configured account SHALL be read as it is. Without one, the account SHALL be the only one holding a collection of the domain of the capability called (`PimdirPimSession::account`), kept for the session once found; several SHALL fail as `AccountAmbiguous`, naming the domain and the accounts, on the call and not at the opening. The producer (`producer`) and the performers (`performer`, `performers`) SHALL be the ones of that account.

#### Scenario: Two accounts of mail and one of contacts
- GIVEN a store of two mail accounts and one account of contacts, no account configured
- WHEN the address books are listed, a card added and the performers of an address book creation asked
- THEN they are the contacts account's, and mail alone is ambiguous (tests/pim_contact.rs `the_account_is_the_one_of_the_domain_called`)

### Requirement: The binding compiles by domain

`pim` SHALL compile the shared half alone, `mail`, `contact` and `calendar` beside it each their domain, and `search` the card and the event search: a contacts application (`client`, `pim`, `contact`, `search`) SHALL compile no mail code. `CAPABILITIES` SHALL hold the rows of the domains compiled. `PimdirPimConfig` SHALL implement every capability trait whatever the features, refusing those left out as unsupported, so an enum of backends naming a domain builds.

### Requirement: The mail capabilities

Envelopes SHALL be built from the summaries, no body read. The writes SHALL be flags, add, copy, move, delete, trash, send, and mailbox create, rename and delete. A mailbox SHALL be its collection id verbatim (`imap/INBOX`), a role name addressing the mailbox carrying the role. `SortRelevance` and `Vacation` SHALL be declared unsupported.

### Requirement: Items are served in one way

`client::pim::item` SHALL serve the domains of raw items (`PimdirItemDomain`) with one implementation, the domain picking the account, the collections and the words:

- a collection is listed by name, its id standing for an empty one, the role `default` marking the default one; an operation on one the account does not hold fails naming those it holds;
- a page of items goes in the store's order of the kind and is cut over places: an item whose body cannot be read holds its place and is an error alone, `more` says whether a place follows, and only the bodies of the page are read;
- an item whose body is not local, never fetched or gone from the blob tree, lists with its summary and no version, no error; reading it fails as `body-pending`;
- the version of an item is the hash of its body, the queue folded in; `if_match`, unquoted, gates an update or a deletion on it, and the action then names that body (STORAGE §15.3), and none without `if_match`;
- an add answers the link id the store recorded, and states no `hash:` key;
- a write to a collection no source syncs is refused, since nobody would push it;
- a support the gate passes in part is a `PimNote::Partial` of the write.

#### Scenario: A page holding a card that cannot be read
- GIVEN an address book of four cards, the second one's blob unreadable
- WHEN the first two are listed
- THEN the first is listed, the second is an error coded `card-unreadable`, and more follow (tests/pim_contact.rs `a_page_is_cut_over_the_places_of_the_listing`)

#### Scenario: A stale update
- GIVEN a card updated since its version was read
- WHEN an update names the old version
- THEN it fails as `precondition-failed`, naming both, and nothing is staged (tests/pim_contact.rs `an_update_is_gated_on_the_version_named`)

### Requirement: The contact capabilities

An address book SHALL be a `text/vcard` collection, by its id, and is never written: its creation, update and deletion are declared and answered unsupported, a creation naming one the store holds as `addressbook-duplicate` first. Cards SHALL be listed, read, added, updated and deleted as items are, a card named by its `seq` and a card just queued by its link id. The three card writes SHALL be declared partial, being queued.

### Requirement: The calendar capabilities

A calendar SHALL be a `text/calendar` collection, by its id, and is never written: its creation, update and deletion are declared and answered unsupported, a creation naming one the store holds as `calendar-duplicate` first. Items SHALL be listed, read, added, updated and deleted as items are, whatever their component, an item named by its `seq` and one just queued by its link id. The three writes SHALL be declared partial, being queued.

An online meeting (STORAGE Annex B.1) a write newly asks for SHALL be refused unless a source concerned declares `calendar.online-meeting`, even where the sources declare nothing, since the store's own gate then lets it through and nobody acts on it. `send_updates` and the `name` of an add are not read: whom a write notifies is its performer's choice, and `EventUpdateSendUpdates` is declared unsupported. An update or a deletion of an item whose blob cannot be read SHALL fail with the failure of the blob. Replies and cancellations stay the application's, through `producer(PimDomain::Calendar)`.

#### Scenario: An online meeting nobody declares
- GIVEN a store whose source declares nothing
- WHEN an event asking for an online meeting is added
- THEN it is refused as `PimdirError::Unsupported` naming `calendar.online-meeting`, and nothing is staged (tests/pim_calendar.rs `an_online_meeting_needs_a_source_declaring_it`)

### Requirement: A calendar listing is narrowed as it streams

`event_list` SHALL stream the calendar in batches and keep what it answers alone. A kind SHALL be told before the page is cut, so another component shortens no page; every component lists without one. A body SHALL be read to answer a filter, but never for an item its summary rules out by its kind or its `UID`; the summary of an item a pending update repoints rules nothing out, nor does a `UID` spelled with an escape, and a date never does. A body that does not parse SHALL be answered whatever is asked, for the application to name. An item whose body cannot be read SHALL be an error only where its summary answers the filter.

A window SHALL be told from the body when it is local, loosely: its times are compared as written with a day on both sides, a series expanded with its exclusions and its overrides, so no occurrence of the window is missed and an item may be answered for one falling just outside, which the caller compares, as it may be for a series whose `COUNT` is over 200 000, read without it rather than walked. A to-do or a journal whose body is local is in no window. Without a local body it SHALL be told from the summary, exactly, nobody comparing it after: a UTC time as an instant, a date or a local time by its day among those the bounds have in the zone of the window (UTC without one), the end excluded, a to-do without a start by its `DUE`, a series standing in every window from its start to its `UNTIL`. A zone the time zone database does not name SHALL be refused.

#### Scenario: Paging past the to-dos
- GIVEN six events and six to-dos, one of each a day
- WHEN the first four events are listed
- THEN they are four events, and more follow (tests/pim_calendar.rs `a_page_of_events_steps_over_the_todos`)

#### Scenario: An override moved out of a window
- GIVEN a weekly series whose second occurrence is moved to December
- WHEN the windows of its former day and of its new one are listed
- THEN the series is in the second alone (tests/pim_calendar.rs `an_override_moves_an_occurrence_in_and_out_of_a_window`)

#### Scenario: An all-day event never fetched
- GIVEN an event of 2026-10-13 whose body is not local
- WHEN the window of that day in Paris is listed, naming its zone
- THEN the event is listed, and those of the days around are not (tests/pim_calendar.rs `a_window_places_an_event_never_fetched_exactly`)

### Requirement: A card search over the index

`card_search` SHALL parse the query as pimdir's (SEARCH §8), scope it to the cards of the account, or of one address book, and answer from the index as it stands, opened for queries alone, the queue not folded in. A page SHALL be reached by its number, walked to through the cursors, or by the token of the page before, any other token failing as `page-token-invalid`; past the end it holds no hit. A hit SHALL carry its contents and its summary; one the store cannot read, or whose body reads as no vCard, SHALL be an error in place of the hit; one gone since the index read it SHALL keep its title. `complete` SHALL be the coverage's (SEARCH §8.2). The session's `search_cards` and `count_matches` SHALL answer the coverage, what matched and the passage beside.

#### Scenario: A page by its number and by its token
- GIVEN five cards indexed and pages of two
- WHEN the second page is asked by number, then with the token of the first
- THEN both hold the same cards (tests/pim_contact.rs `a_page_is_reached_by_number_or_token`)

### Requirement: An event search over the index

`event_search` SHALL be the card search over the events: the same query, pages, tokens and completeness, sorted by date, title or relevance, the days of the query read in the zone given (SEARCH §8.1). A hit SHALL carry its contents and its summary; a read that fails SHALL be an error in place of the hit, naming the item. An event of which the store keeps nothing but the title it was indexed under, gone or become another component since, SHALL have that title and an empty `collection`. A body that does not parse is no error, its summary standing for it. The session's `search_events` SHALL answer what matched beside, and `floating_zone` the zone the index reads floating times in.

#### Scenario: A day in the zone asked
- GIVEN an event of 2026-10-14 23:30 UTC, indexed
- WHEN `date:2026-10-15` is searched in Europe/Paris, then in no zone
- THEN it is a hit of the first alone (tests/pim_calendar.rs `a_day_is_read_in_the_zone_asked`)

### Requirement: A store search narrowed then matched

`search_envelopes` SHALL narrow the walk by the top-level `and` clauses: a day's calendar date as UTC day keys on the sort key, and the unread chip (the latter only while the queue leaves the mailbox quiet), stop one hit past the page in the store's order, and match every item with `pim_search_hit`: read from its body when a clause reads the body (a body not local matches none), else from its summary. A row out of date order SHALL fall back to a whole-mailbox scan, matched, sorted and paginated in memory.

#### Scenario: A body clause
- GIVEN a mailbox whose messages hold a word in the body alone
- WHEN a `Body` search runs
- THEN the messages whose body is local are hits, read from the blob (src/client/pim/mail.rs `a_body_clause_reads_the_local_body`)
