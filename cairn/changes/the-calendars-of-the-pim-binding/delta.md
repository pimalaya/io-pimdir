---
cairn: delta
change: the-calendars-of-the-pim-binding
---

## ADDED Requirements

### Requirement: The calendar capabilities

A calendar SHALL be a `text/calendar` collection, by its id, and is never written: its creation, update and deletion are declared and answered unsupported, a creation naming one the store holds as `calendar-duplicate` first. Items SHALL be listed, read, added, updated and deleted as items are, whatever their component, an item named by its `seq` and one just queued by its link id. The three writes SHALL be declared partial, being queued.

An online meeting (STORAGE Annex B.1) a write newly asks for SHALL be refused unless a source concerned declares `calendar.online-meeting`, even where the sources declare nothing, since the store's own gate then lets it through and nobody acts on it. `send_updates` and the `name` of an add are not read: whom a write notifies is its performer's choice, and `EventUpdateSendUpdates` is declared unsupported. An update or a deletion of an item whose blob cannot be read SHALL fail with the failure of the blob. Replies and cancellations stay the application's, through `producer(PimDomain::Calendar)`.

#### Scenario: An online meeting nobody declares
- GIVEN a store whose source declares nothing
- WHEN an event asking for an online meeting is added
- THEN it is refused as `PimdirError::Unsupported` naming `calendar.online-meeting`, and nothing is staged (tests/pim_calendar.rs `an_online_meeting_needs_a_source_declaring_it`)

### Requirement: A calendar listing is narrowed as it streams

`event_list` SHALL stream the calendar in batches and keep what it answers alone. A kind SHALL be told before the page is cut, so another component shortens no page; every component lists without one. A body SHALL be read to answer a filter, but never for an item its summary rules out by its kind or its `UID`; the summary of an item a pending update repoints rules nothing out, nor does a `UID` spelled with an escape, and a date never does. A body that does not parse SHALL be answered whatever is asked, for the application to name. An item whose body cannot be read SHALL be an error only where its summary answers the filter.

A window SHALL be told from the body when it is local, loosely: its times are compared as written with a day on both sides, a series expanded with its exclusions and its overrides, so no occurrence of the window is missed and an item may be answered for one falling just outside, which the caller compares. A to-do or a journal whose body is local is in no window. Without a local body it SHALL be told from the summary, exactly, nobody comparing it after: a UTC time as an instant, a date or a local time by its day among those the bounds have in the zone of the window (UTC without one), the end excluded, a to-do without a start by its `DUE`, a series standing in every window from its start to its `UNTIL`. A zone the time zone database does not name SHALL be refused.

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

### Requirement: An event search over the index

`event_search` SHALL be the card search over the events: the same query, pages, tokens and completeness, sorted by date, title or relevance, the days of the query read in the zone given (SEARCH §8.1). A hit SHALL carry its contents and its summary; a read that fails SHALL be an error in place of the hit, naming the item. An event of which the store keeps nothing but the title it was indexed under, gone or become another component since, SHALL have that title and an empty `collection`. A body that does not parse is no error, its summary standing for it. The session's `search_events` SHALL answer what matched beside, and `floating_zone` the zone the index reads floating times in.

#### Scenario: A day in the zone asked
- GIVEN an event of 2026-10-14 23:30 UTC, indexed
- WHEN `date:2026-10-15` is searched in Europe/Paris, then in no zone
- THEN it is a hit of the first alone (tests/pim_calendar.rs `a_day_is_read_in_the_zone_asked`)

## MODIFIED Requirements

### Requirement: The binding compiles by domain

`pim` SHALL compile the shared half alone, `mail`, `contact` and `calendar` beside it each their domain, and `search` the card and the event search: a contacts application (`client`, `pim`, `contact`, `search`) SHALL compile no mail code. `CAPABILITIES` SHALL hold the rows of the domains compiled. `PimdirPimConfig` SHALL implement every capability trait whatever the features, refusing those left out as unsupported, so an enum of backends naming a domain builds.
