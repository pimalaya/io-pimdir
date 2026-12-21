//! The calendar capabilities of the io-pim backend over real stores: the
//! calendars and items listed, read and staged, the windows and the kinds a
//! listing is narrowed to, the pages of a listing and of a search, and the
//! account a store of several domains is read for.

#![cfg(all(feature = "client", feature = "pim", feature = "calendar"))]

use std::{
    fs::{self, Permissions},
    future::Future,
    os::unix::fs::PermissionsExt,
    path::Path,
    pin::pin,
    task::{Context, Poll, Waker},
};

use chrono::{DateTime, Utc};
use io_free::{io::Io, vocab::Request};
use io_pim::{
    calendar::{
        PimCalendarCreate, PimCalendarDelete, PimCalendarList, PimCalendarUpdate, PimComponentKind,
        PimEventAdd, PimEventAddParams, PimEventDelete, PimEventDeleteParams, PimEventGet,
        PimEventList, PimEventListParams, PimEventPerson, PimEventScope, PimEventSummary,
        PimEventTime, PimEventUpdate, PimEventUpdateParams, PimEventWindow,
    },
    capability::{PimCapabilities, PimCapability, PimDomain},
    collection::{
        PimCollectionCreateParams, PimCollectionDeleteParams, PimCollectionListParams,
        PimCollectionUpdateParams, PimItem, PimItemAddParams, PimItemAdded, PimItemDeleteParams,
        PimItemGetParams, PimItemSummary, PimItemUpdateParams, PimItems, PimNote,
    },
    error::PimError,
};
use io_pimdir::{
    capability::{
        CALENDAR_ITEM_ADD, CALENDAR_ONLINE_MEETING, CALENDAR_SCHEDULING, COLLECTION_CREATE,
        PimdirCapability, PimdirSupport,
    },
    change::PimdirWriteOp,
    client::{
        PimdirError, PimdirStore,
        pim::{
            CALENDAR_KIND, CARD_KIND, MAIL_KIND, PimdirItemDomain, PimdirPimConfig, PimdirPimError,
            PimdirPimSession, PimdirStoreLevel,
        },
    },
    codec::PimdirAction,
    collection::{PimdirCheckpoint, PimdirCollectionId, PimdirScope},
    placement::{
        PimdirBase, PimdirFlags, PimdirHandle, PimdirLevel, PimdirPlacement, PimdirStatus,
    },
    summary::calendar,
};
use tempfile::TempDir;

const CAL: &str = "cal";
const TEAM: &str = "team";

const EVENT: Option<PimComponentKind> = Some(PimComponentKind::Event);
const TODO: Option<PimComponentKind> = Some(PimComponentKind::Todo);

/// The one request of an application that yields none.
struct Silent;

impl Request for Silent {
    type Params = ();
    type Output<'a> = ();
}

/// The output of a capability, which never waits on its host.
fn now<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("a capability waited on its host"),
    }
}

const IO: Io<Silent> = Io::new();

/// An iCalendar resource around `components`.
fn resource(components: &str) -> Vec<u8> {
    format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\n{components}END:VCALENDAR\r\n")
        .into_bytes()
}

/// One component of `kind`, `uid` being its `SUMMARY` too, then `lines`
/// parted by a space.
fn component(kind: &str, uid: &str, lines: &str) -> String {
    let lines: String = lines.split(' ').map(|line| format!("{line}\r\n")).collect();
    format!(
        "BEGIN:{kind}\r\nUID:{uid}\r\nDTSTAMP:20260101T000000Z\r\nSUMMARY:{uid}\r\n{lines}END:{kind}\r\n"
    )
}

fn event(uid: &str, lines: &str) -> Vec<u8> {
    resource(&component("VEVENT", uid, lines))
}

/// Declares `collection` of `kind`, synced by `source` and grouped under
/// `account` when named, as a first sync finding it empty leaves it.
fn synced(root: &Path, source: &str, account: Option<&str>, collection: &str, kind: &str) {
    let mut store = PimdirStore::open(root).unwrap().for_source(source).unwrap();
    if let Some(account) = account {
        store = store.for_account(account);
    }
    store.ensure_collection(collection, kind).unwrap();
    let id = || PimdirCollectionId::from(collection);
    store
        .write(vec![PimdirWriteOp::SetCheckpoint {
            collection: id(),
            checkpoint: PimdirCheckpoint(Vec::new()),
        }])
        .unwrap();
    store
        .write(vec![
            PimdirWriteOp::OpenRound {
                collection: id(),
                scope: PimdirScope::unbounded(),
                band: false,
            },
            PimdirWriteOp::CloseRound {
                collection: id(),
                coverage: PimdirScope::unbounded(),
                checkpoint: None,
            },
        ])
        .unwrap();
}

/// Writes into `cal` an item whose body was never fetched.
fn bodiless(root: &Path, body: &[u8]) {
    let derived = calendar::derive(body);
    let handle = format!("{}.ics", derived.link_id.as_str());
    let flags = PimdirFlags::default();
    PimdirStore::open(root)
        .unwrap()
        .for_source("caldav")
        .unwrap()
        .write(vec![PimdirWriteOp::UpsertPlacement(PimdirPlacement {
            collection: PimdirCollectionId::from(CAL),
            handle: PimdirHandle(handle),
            link_id: Some(derived.link_id),
            object: None,
            level: PimdirLevel::Meta,
            summary: derived.summary,
            sort_key: derived.sort_key,
            flags: flags.clone(),
            status: PimdirStatus::Clean,
            conflict_revision: None,
            server_object_id: None,
            conflict_object: None,
            base: Some(PimdirBase {
                flags,
                revision: None,
                object: None,
            }),
            origin: None,
        })])
        .unwrap();
}

/// Applies the queue as the store's owner does.
fn drain(root: &Path) {
    let store = PimdirStore::open(root).unwrap();
    store.for_source("caldav").unwrap().drain().unwrap();
}

/// Declares `rows` for the `caldav` source.
fn declare(root: &Path, account: Option<&str>, rows: &[(&str, PimdirSupport, Option<&str>)]) {
    let mut store = PimdirStore::open(root).unwrap();
    if let Some(account) = account {
        store = store.for_account(account);
    }
    let rows: Vec<_> = rows
        .iter()
        .map(|(name, support, detail)| PimdirCapability {
            collection: None,
            name: (*name).into(),
            support: *support,
            detail: detail.map(String::from),
        })
        .collect();
    store.declare("caldav", &rows).unwrap();
}

/// The window between two RFC 3339 instants, an empty one being open.
fn between<'a>(start: &str, end: &str, zone: Option<&'a str>) -> PimEventScope<'a> {
    let instant = |at: &str| {
        let at = (!at.is_empty()).then(|| DateTime::parse_from_rfc3339(at).unwrap());
        at.map(|at| at.with_timezone(&Utc))
    };
    PimEventScope::Window(PimEventWindow {
        start: instant(start),
        end: instant(end),
        zone,
    })
}

const ALL: PimEventScope<'static> = PimEventScope::Page {
    skip: 0,
    take: None,
};

/// A backend over the store at `root`, and its session.
struct Opened {
    config: PimdirPimConfig,
    session: PimdirPimSession,
}

impl Opened {
    fn new(root: &Path, account: Option<&str>) -> Self {
        let config = PimdirPimConfig {
            root: root.to_path_buf(),
            account: account.map(String::from),
            producer: "pim-test".into(),
            outbox: None,
            copy: false,
        };
        let session = PimdirPimSession::open(&config).unwrap();
        Self { config, session }
    }

    fn list(
        &mut self,
        kind: Option<PimComponentKind>,
        scope: PimEventScope<'_>,
    ) -> Result<PimItems, PimError> {
        let params = PimEventListParams {
            calendar: CAL,
            kind,
            scope,
        };
        now(self.config.event_list(IO, &mut self.session, &params))
    }

    /// The summaries of a listing no item of which failed.
    fn listed(&mut self, kind: Option<PimComponentKind>, scope: PimEventScope<'_>) -> Vec<String> {
        let listed = self.list(kind, scope).unwrap();
        assert!(listed.errors.is_empty(), "{:?}", listed.errors);
        assert!(!listed.more);
        titles(&listed.items)
    }

    fn get(&mut self, collection: &str, id: &str) -> Result<PimItem, PimError> {
        let params = PimItemGetParams { collection, id };
        let read = now(self.config.event_get(IO, &mut self.session, &params));
        read.map(|read| read.item)
    }

    fn add(&mut self, collection: &str, contents: &[u8]) -> Result<PimItemAdded, PimError> {
        let params = PimEventAddParams {
            item: PimItemAddParams {
                collection,
                contents,
            },
            name: None,
            send_updates: None,
        };
        now(self.config.event_add(IO, &mut self.session, &params))
    }

    fn update(
        &mut self,
        id: &str,
        contents: &[u8],
        if_match: Option<&str>,
    ) -> Result<Vec<PimNote>, PimError> {
        let params = PimEventUpdateParams {
            item: PimItemUpdateParams {
                collection: CAL,
                id,
                contents,
                if_match,
                read: None,
            },
            send_updates: None,
        };
        let updated = now(self.config.event_update(IO, &mut self.session, &params));
        updated.map(|updated| updated.notes)
    }

    fn delete(&mut self, id: &str, if_match: Option<&str>) -> Result<Vec<PimNote>, PimError> {
        let params = PimEventDeleteParams {
            item: PimItemDeleteParams {
                collection: CAL,
                id,
                if_match,
            },
            send_updates: None,
        };
        let deleted = now(self.config.event_delete(IO, &mut self.session, &params));
        deleted.map(|deleted| deleted.notes)
    }

    /// The id of the item titled `title`.
    fn id_of(&mut self, title: &str) -> String {
        let listed = self.list(None, ALL).unwrap();
        let titled = listed
            .items
            .iter()
            .find(|item| title_of(item).as_deref() == Some(title));
        titled.unwrap().id.clone()
    }

    /// Makes the blob of `id` unreadable; false when run as root, which
    /// reads it all the same.
    fn seal(&self, id: &str) -> bool {
        let stored = self.session.find_item(PimdirItemDomain::Calendar, CAL, id);
        let blob = self.session.blobs.path(&stored.unwrap().object.unwrap());
        let blob = blob.unwrap();
        fs::set_permissions(&blob, Permissions::from_mode(0o000)).unwrap();
        fs::read(&blob).is_err()
    }

    fn queued(&self) -> usize {
        self.session.reader.pending_actions(CAL).unwrap().len()
    }
}

/// The `SUMMARY` of an item, read from its contents, else its summary.
fn title_of(item: &PimItem) -> Option<String> {
    if let Some(contents) = &item.contents {
        let text = String::from_utf8_lossy(contents);
        let mut lines = text.lines();
        let title = lines.find_map(|line| line.strip_prefix("SUMMARY:"));
        return title.map(String::from);
    }
    match &item.summary {
        Some(PimItemSummary::Event(event)) => Some(event.summary.clone()),
        _ => None,
    }
}

fn titles(items: &[PimItem]) -> Vec<String> {
    let titles = items.iter().map(title_of);
    titles.map(Option::unwrap_or_default).collect()
}

/// The failure of the store or of the backend an error originates from.
fn origin(err: &PimError) -> &PimdirPimError {
    let mut failure = err.origin.as_ref().unwrap().downcast_ref().unwrap();
    while let PimdirPimError::Context { cause, .. } = failure {
        failure = cause;
    }
    failure
}

fn code(err: &PimError) -> &'static str {
    err.code.name()
}

/// A store whose `caldav` source syncs the calendars `cal`, holding
/// `bodies`, and `team`, beside a mailbox and an address book.
fn store(bodies: &[Vec<u8>]) -> (TempDir, Opened) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    synced(root, "caldav", None, CAL, CALENDAR_KIND);
    synced(root, "caldav", None, TEAM, CALENDAR_KIND);
    synced(root, "imap", None, "imap/INBOX", MAIL_KIND);
    synced(root, "carddav", None, "book", CARD_KIND);

    let mut opened = Opened::new(root, None);
    for body in bodies {
        opened.add(CAL, body).unwrap();
    }
    drain(root);

    (dir, opened)
}

/// [`store`] whose items were never fetched.
fn unfetched(bodies: &[Vec<u8>]) -> (TempDir, Opened) {
    let (dir, opened) = store(&[]);
    for body in bodies {
        bodiless(dir.path(), body);
    }
    (dir, opened)
}

#[test]
fn the_calendars_of_the_account_list_by_name() {
    let (dir, mut opened) = store(&[]);
    PimdirStore::open(dir.path())
        .unwrap()
        .set_collection_role(TEAM, Some("default"))
        .unwrap();

    let params = PimCollectionListParams;
    let listed = opened
        .config
        .calendar_list(IO, &mut opened.session, &params);
    let calendars = now(listed).unwrap().collections;
    let shown: Vec<_> = calendars
        .iter()
        .map(|held| (held.id.as_str(), held.name.as_str(), held.default))
        .collect();
    assert_eq!(shown, [(CAL, CAL, false), (TEAM, TEAM, true)]);
}

/// The sync declares a calendar: each write is refused, a creation naming
/// one the store holds as a duplicate, by its id else its name.
#[test]
fn a_calendar_is_never_written() {
    let (_dir, mut opened) = store(&[]);
    let mut create = |id, name| {
        let params = PimCollectionCreateParams {
            id,
            name,
            description: None,
            color: None,
        };
        let created = opened
            .config
            .calendar_create(IO, &mut opened.session, &params);
        now(created).unwrap_err()
    };

    for err in [create(Some(CAL), "New"), create(None, CAL)] {
        assert_eq!(code(&err), "calendar-duplicate");
        assert_eq!(err.text, "Cannot create calendar `cal`: it exists already");
    }

    let refused = |verb: &str| {
        format!(
            "pimdir cannot {verb} a calendar: the store is an offline cache, and its collections \
             come from the sync engine that fills it. Run the operation against the account the \
             store syncs, then sync again."
        )
    };
    let err = create(None, "New");
    assert_eq!((code(&err), err.text), ("unsupported", refused("create")));

    let params = PimCollectionUpdateParams {
        id: CAL,
        name: Some("New"),
        description: None,
        color: None,
    };
    let updated = opened
        .config
        .calendar_update(IO, &mut opened.session, &params);
    let err = now(updated).unwrap_err();
    assert_eq!((code(&err), err.text), ("unsupported", refused("update")));

    let params = PimCollectionDeleteParams { id: CAL };
    let deleted = opened
        .config
        .calendar_delete(IO, &mut opened.session, &params);
    let err = now(deleted).unwrap_err();
    assert_eq!((code(&err), err.text), ("unsupported", refused("delete")));
}

/// An event never fetched lists with all the store keeps of it, and no
/// version; reading it fails.
#[test]
fn an_event_never_fetched_lists_with_its_summary() {
    let (_dir, mut opened) = unfetched(&[event(
        "standup",
        "DTSTART;TZID=Europe/Paris:20261012T090000 DTEND;TZID=Europe/Paris:20261012T093000 \
         RRULE:FREQ=WEEKLY LOCATION:Room ORGANIZER;CN=Ann:mailto:ann@example.org",
    )]);

    let listed = opened.list(EVENT, ALL).unwrap();
    let [item] = listed.items.as_slice() else {
        panic!("not one item: {:?}", listed.items);
    };
    assert_eq!((&item.contents, &item.etag), (&None, &None));
    let summary = PimEventSummary {
        uid: Some("standup".into()),
        summary: "standup".into(),
        location: Some("Room".into()),
        start: Some(PimEventTime {
            value: "20261012T090000".into(),
            zone: Some("Europe/Paris".into()),
            date: false,
        }),
        end: Some("20261012T093000".into()),
        recurring: true,
        organizer: Some(PimEventPerson {
            email: "ann@example.org".into(),
            name: Some("Ann".into()),
        }),
    };
    assert_eq!(item.summary, Some(PimItemSummary::Event(Box::new(summary))));

    let id = item.id.clone();
    let err = opened.get(CAL, &id).unwrap_err();
    assert_eq!(code(&err), "body-pending");
    assert_eq!(
        err.text,
        format!(
            "Item `{id}` in calendar `cal` is not downloaded yet (body not fetched); run a sync \
             to hydrate it"
        )
    );
}

/// The kind is told before the page is cut, so the to-dos between two
/// events shorten no page; without a kind every component lists.
#[test]
fn a_page_of_events_steps_over_the_todos() {
    let mut bodies = Vec::new();
    for day in 1..=6 {
        let start = format!("DTSTART:2026100{day}T080000Z");
        let due = format!("DUE:2026100{day}T070000Z");
        bodies.push(event(&format!("e{day}"), &start));
        bodies.push(resource(&component("VTODO", &format!("t{day}"), &due)));
    }
    bodies.push(resource(&component(
        "VJOURNAL",
        "note",
        "DTSTART:20261007T080000Z",
    )));
    bodies.push(resource(&component(
        "VFREEBUSY",
        "busy",
        "DTSTART:20261008T080000Z",
    )));
    let (_dir, mut opened) = store(&bodies);

    let mut page = |kind, skip, take| {
        let scope = PimEventScope::Page { skip, take };
        let page = opened.list(kind, scope).unwrap();
        (titles(&page.items).join(" "), page.more)
    };
    assert_eq!(page(EVENT, 0, Some(4)), ("e1 e2 e3 e4".into(), true));
    assert_eq!(page(EVENT, 4, Some(2)), ("e5 e6".into(), false));
    assert_eq!(page(EVENT, 4, Some(9)), ("e5 e6".into(), false));
    assert_eq!(page(EVENT, 6, Some(4)), (String::new(), false));
    assert_eq!(page(EVENT, 0, Some(0)), (String::new(), false));
    assert_eq!(page(TODO, 2, Some(3)), ("t3 t4 t5".into(), true));
    assert_eq!(
        page(Some(PimComponentKind::Journal), 0, None),
        ("note".into(), false)
    );
    assert_eq!(
        page(Some(PimComponentKind::Other), 0, None),
        ("busy".into(), false)
    );

    let (every, more) = page(None, 0, None);
    assert_eq!((every.split(' ').count(), more), (14, false));
    let (first, more) = page(None, 0, Some(3));
    assert_eq!((first.split(' ').count(), more), (3, true));
}

/// A calendar longer than a batch of the scan pages as a short one does.
#[test]
fn a_page_crosses_the_batches_of_the_scan() {
    let bodies: Vec<_> = (0..600)
        .map(|index| {
            let (kind, line) = match index % 2 {
                0 => ("VEVENT", "DTSTART"),
                _ => ("VTODO", "DUE"),
            };
            let at = format!(
                "{line}:202610{:02}T{:02}{:02}00Z",
                1 + index / 60,
                index % 60 / 10,
                index % 10
            );
            resource(&component(kind, &format!("i{index:03}"), &at))
        })
        .collect();
    let (_dir, mut opened) = store(&bodies);

    let mut read = Vec::new();
    for skip in (0..300).step_by(70) {
        let take = Some(70);
        let scope = PimEventScope::Page { skip, take };
        let page = opened.list(EVENT, scope).unwrap();
        assert_eq!(page.more, skip + 70 < 300, "{skip}");
        read.extend(titles(&page.items));
    }
    let every: Vec<_> = (0..600).step_by(2).map(|i| format!("i{i:03}")).collect();
    assert_eq!(read, every);

    let last = between("2026-10-10T00:00:00Z", "", None);
    let found = opened.listed(EVENT, last);
    assert!(found.contains(&"i598".into()) && found.len() < 100);
}

/// Whether the events of `body` are answered for the window.
fn held(body: &[u8], scope: PimEventScope<'_>) -> bool {
    let (_dir, mut opened) = store(&[body.to_vec()]);
    !opened.listed(EVENT, scope).is_empty()
}

/// Whether the event `body` never fetched is answered for the window.
fn told(body: &[u8], scope: PimEventScope<'_>) -> bool {
    let (_dir, mut opened) = unfetched(&[body.to_vec()]);
    !opened.listed(None, scope).is_empty()
}

/// Local days of a zone changing its clock, the last hour of the longer one
/// included, and an instance written in the hour the shorter one skips.
#[test]
fn a_window_misses_no_event_of_a_day_changing_its_clock() {
    let zone = Some("America/New_York");
    let long = between("2026-11-01T04:00:00Z", "2026-11-02T05:00:00Z", zone);
    let short = between("2026-03-08T05:00:00Z", "2026-03-09T04:00:00Z", zone);
    let hour = between("2026-03-08T07:00:00Z", "2026-03-08T08:00:00Z", zone);

    for at in ["20261101T013000", "20261101T233000"] {
        let line = format!("DTSTART;TZID=America/New_York:{at} DURATION:PT15M");
        assert!(held(&event("lone", &line), long), "{at}");
        let floating = format!("DTSTART:{at} DURATION:PT15M");
        assert!(held(&event("lone", &floating), long), "{at}");
        assert!(told(&event("lone", &line), long), "{at}");
        assert!(told(&event("lone", &floating), long), "{at}");
    }

    let nightly = "DTSTART;TZID=America/New_York:20260301T023000 DURATION:PT15M RRULE:FREQ=DAILY";
    assert!(held(&event("nightly", nightly), short));
    assert!(held(&event("nightly", nightly), hour));

    let weekly = "DTSTART;TZID=America/New_York:20260104T233000 DURATION:PT15M RRULE:FREQ=WEEKLY";
    assert!(held(&event("weekly", weekly), long));
}

/// What stands far from the window is not answered: neither an event before
/// or after, nor a series over, not begun, or falling on other days.
#[test]
fn a_window_leaves_out_what_is_far_from_it() {
    let week = between("2026-10-12T00:00:00Z", "2026-10-19T00:00:00Z", None);
    for (lines, inside) in [
        ("DTSTART:20261014T090000Z", true),
        ("DTSTART:20261005T090000Z", false),
        ("DTSTART:20261026T090000Z", false),
        ("DTSTART:20261001T090000Z DTEND:20261013T090000Z", true),
        ("DTSTART:20261001T090000Z DURATION:P20D", true),
        (
            "DTSTART;VALUE=DATE:20261018 DTEND;VALUE=DATE:20261019",
            true,
        ),
        ("DTSTART;VALUE=DATE:20261022", false),
        ("DTSTART:20200106T090000Z RRULE:FREQ=WEEKLY", true),
        (
            "DTSTART:20260107T090000Z RRULE:FREQ=WEEKLY;UNTIL=20260901T000000Z",
            false,
        ),
        ("DTSTART:20260107T090000Z RRULE:FREQ=WEEKLY;COUNT=3", false),
        ("DTSTART:20261101T090000Z RRULE:FREQ=DAILY", false),
        (
            "DTSTART:20260128T090000Z RRULE:FREQ=MONTHLY;BYMONTHDAY=28",
            false,
        ),
        (
            "DTSTART:20260128T090000Z RDATE:20260301T090000Z,20261015T090000Z",
            true,
        ),
        (
            "DTSTART:20261014T090000Z RRULE:FREQ=MONTHLY;COUNT=2 EXDATE:20261014T090000Z",
            false,
        ),
        (
            "DTSTART:20260101T090000Z RRULE:FREQ=YEARLY;BYMONTH=2;BYMONTHDAY=30",
            false,
        ),
    ] {
        assert_eq!(held(&event("one", lines), week), inside, "{lines}");
    }
}

/// An override moves its occurrence into a window, and out of another; one
/// moving those that follow moves them too.
#[test]
fn an_override_moves_an_occurrence_in_and_out_of_a_window() {
    let series = component(
        "VEVENT",
        "one",
        "DTSTART:20261005T090000Z RRULE:FREQ=WEEKLY;COUNT=3",
    );
    let moved = component(
        "VEVENT",
        "one",
        "RECURRENCE-ID:20261012T090000Z DTSTART:20261201T090000Z",
    );
    let body = resource(&format!("{series}{moved}"));
    let day = |from, to| between(from, to, None);
    assert!(held(
        &body,
        day("2026-12-01T00:00:00Z", "2026-12-02T00:00:00Z")
    ));
    assert!(!held(
        &body,
        day("2026-10-12T00:00:00Z", "2026-10-13T00:00:00Z")
    ));
    assert!(held(
        &body,
        day("2026-10-19T00:00:00Z", "2026-10-20T00:00:00Z")
    ));

    let following = component(
        "VEVENT",
        "one",
        "RECURRENCE-ID;RANGE=THISANDFUTURE:20261012T090000Z DTSTART:20261016T090000Z",
    );
    let body = resource(&format!("{series}{following}"));
    assert!(held(
        &body,
        day("2026-10-23T00:00:00Z", "2026-10-24T00:00:00Z")
    ));

    let orphan = component(
        "VEVENT",
        "one",
        "RECURRENCE-ID:20261012T090000Z DTSTART:20261014T090000Z",
    );
    assert!(held(
        &resource(&orphan),
        day("2026-10-14T00:00:00Z", "2026-10-15T00:00:00Z")
    ));
}

/// Nothing compares an event never fetched after the backend: its days are
/// those of the zone asked, UTC without one, and the end is excluded.
#[test]
fn a_window_places_an_event_never_fetched_exactly() {
    let paris = Some("Europe/Paris");
    let day = |zone| between("2026-10-12T22:00:00Z", "2026-10-13T22:00:00Z", zone);
    let date = |day: u32| event("day", &format!("DTSTART;VALUE=DATE:202610{day}"));
    let shown = |scope| [12, 13, 14].map(|day| told(&date(day), scope));
    assert_eq!(shown(day(paris)), [false, true, false]);
    assert_eq!(shown(day(None)), [true, false, false]);

    let york = Some("America/New_York");
    let day = between("2026-10-13T04:00:00Z", "2026-10-14T04:00:00Z", york);
    assert_eq!(shown(day), [false, true, false]);
    let at = |stamp: &str| told(&event("one", &format!("DTSTART:{stamp}")), day);
    assert!(at("20261013T230000"));
    assert!(!at("20261014T010000"));
    assert!(!at("20261013T035959Z"));
    assert!(at("20261013T040000Z"));
    assert!(at("20261014T035959Z"));
    assert!(!at("20261014T040000Z"), "the end is excluded");

    let half = between("2026-10-13T04:00:00.500Z", "2026-10-14T04:00:00.500Z", york);
    let at = |stamp: &str| told(&event("one", &format!("DTSTART:{stamp}")), half);
    assert!(!at("20261013T040000Z"));
    assert!(at("20261014T040000Z"));
}

/// The summary of a series says that it repeats and until when: it stands
/// in every window in between.
#[test]
fn a_series_never_fetched_stands_from_its_start_to_its_end() {
    let month = |from, to| between(from, to, None);
    let october = month("2026-10-01T00:00:00Z", "2026-11-01T00:00:00Z");
    let august = month("2026-08-01T00:00:00Z", "2026-09-01T00:00:00Z");
    let december = month("2026-12-01T00:00:00Z", "2027-01-01T00:00:00Z");

    let closed = "DTSTART:20260907T090000Z RRULE:FREQ=WEEKLY;UNTIL=20261115T000000Z";
    let open = "DTSTART:20260907T090000Z RRULE:FREQ=WEEKLY";
    for (lines, shown) in [(closed, [false, true, false]), (open, [false, true, true])] {
        let body = event("series", lines);
        let found = [august, october, december].map(|scope| told(&body, scope));
        assert_eq!(found, shown, "{lines}");
    }
}

/// A to-do never fetched is placed by its `DUE` without a start; one whose
/// body is local is in no window.
#[test]
fn a_todo_is_in_a_window_until_its_body_is_local() {
    let todo = resource(&component("VTODO", "pay", "DUE;VALUE=DATE:20261013"));
    let week = between("2026-10-12T00:00:00Z", "2026-10-19T00:00:00Z", None);
    let next = between("2026-10-19T00:00:00Z", "2026-10-26T00:00:00Z", None);

    let (_dir, mut opened) = unfetched(std::slice::from_ref(&todo));
    assert_eq!(opened.list(TODO, week).unwrap().items.len(), 1);
    assert_eq!(opened.list(None, week).unwrap().items.len(), 1);
    assert!(opened.list(EVENT, week).unwrap().items.is_empty());
    assert!(opened.list(TODO, next).unwrap().items.is_empty());

    let (_dir, mut opened) = store(&[todo]);
    assert!(opened.listed(None, week).is_empty());
    assert_eq!(opened.listed(None, between("", "", None)), ["pay"]);
}

/// A zone nobody knows is refused rather than read as another.
#[test]
fn a_window_in_an_unknown_zone_is_refused() {
    let (_dir, mut opened) = store(&[]);
    let scope = between("2026-10-12T00:00:00Z", "", Some("Mars/Olympus"));
    let err = opened.list(EVENT, scope).unwrap_err();
    assert_eq!(err.text, "Cannot read a window in the zone `Mars/Olympus`");
}

/// A body that does not parse may be anything: it is answered, whatever the
/// kind and the window, for the application to name.
#[test]
fn a_body_that_does_not_parse_is_kept() {
    let (_dir, mut opened) = store(&[event("one", "DTSTART:20261014T090000Z")]);
    let id = opened.id_of("one");
    opened.update(&id, b"not a calendar", None).unwrap();

    let far = between("2030-01-01T00:00:00Z", "2030-01-02T00:00:00Z", None);
    let items = opened.list(EVENT, far).unwrap().items;
    assert_eq!(items[0].contents.as_deref(), Some(&b"not a calendar"[..]));
}

/// An item that cannot be read is an error in its place, in the windows its
/// summary stands in alone; one whose blob is gone was never fetched.
#[test]
fn an_unreadable_item_is_an_error_where_it_stands() {
    let (_dir, mut opened) = store(&[
        event("a", "DTSTART:20261012T090000Z"),
        event("b", "DTSTART:20261013T090000Z"),
        event("c", "DTSTART:20261014T090000Z"),
    ]);
    let gone = opened.id_of("c");
    let stored = opened
        .session
        .find_item(PimdirItemDomain::Calendar, CAL, &gone)
        .unwrap();
    let blob = opened.session.blobs.path(&stored.object.unwrap()).unwrap();
    fs::remove_file(blob).unwrap();
    let id = opened.id_of("b");
    if !opened.seal(&id) {
        return;
    }

    for kind in [None, EVENT] {
        let scope = PimEventScope::Page {
            skip: 0,
            take: Some(2),
        };
        let page = opened.list(kind, scope).unwrap();
        assert_eq!((titles(&page.items), page.more), (vec!["a".into()], true));
        let [(Some(failed), err)] = page.errors.as_slice() else {
            panic!("not one error: {:?}", page.errors);
        };
        assert_eq!((failed, code(err)), (&id, "event-unreadable"));
        assert_eq!(
            err.text,
            format!("Cannot read the body of item `{id}` in calendar `cal`")
        );
        assert_eq!(err.sources.len(), 1, "{:?}", err.sources);

        let scope = PimEventScope::Page {
            skip: 2,
            take: Some(2),
        };
        let page = opened.list(kind, scope).unwrap();
        assert_eq!(titles(&page.items), ["c"]);
        assert_eq!((page.errors.len(), &page.items[0].etag), (0, &None));
    }

    let week = between("2026-10-12T00:00:00Z", "2026-10-19T00:00:00Z", None);
    assert_eq!(opened.list(EVENT, week).unwrap().errors.len(), 1);
    let later = between("2026-10-14T00:00:00Z", "2026-10-19T00:00:00Z", None);
    let listed = opened.listed(EVENT, later);
    assert!(listed.contains(&"c".into()), "{listed:?}");

    let err = opened.get(CAL, &id).unwrap_err();
    let PimdirPimError::Blob(cause) = origin(&err) else {
        panic!("not a blob failure: {err:?}");
    };
    assert_eq!(err.text, cause.to_string());
    let err = opened.delete(&id, None).unwrap_err();
    assert!(matches!(origin(&err), PimdirPimError::Blob(_)));
    assert_eq!(opened.queued(), 0);
}

/// A listing of a kind or of a `UID` reads no body its summary rules out.
#[test]
fn a_listing_reads_no_body_the_summary_rules_out() {
    let (_dir, mut opened) = store(&[
        event("a", "DTSTART:20261012T090000Z"),
        event("b", "DTSTART:20261013T090000Z"),
        resource(&component("VTODO", "t", "DUE:20261013T090000Z")),
    ]);
    for title in ["b", "t"] {
        let id = opened.id_of(title);
        if !opened.seal(&id) {
            return;
        }
    }

    assert_eq!(opened.listed(EVENT, PimEventScope::Uid("a")), ["a"]);
    assert_eq!(opened.list(EVENT, ALL).unwrap().errors.len(), 1);
    assert_eq!(opened.list(TODO, ALL).unwrap().errors.len(), 1);
}

/// The `UID` scope finds the resource, one spelled with an escape left for
/// the application to compare, and a staged body by its new `UID`.
#[test]
fn a_uid_is_found_in_the_body_a_staged_update_gives() {
    let (_dir, mut opened) = store(&[
        event("a", "DTSTART:20261012T090000Z"),
        event("b", "DTSTART:20261013T090000Z"),
        event("c\\,d", "DTSTART:20261014T090000Z"),
    ]);
    assert_eq!(
        opened.listed(EVENT, PimEventScope::Uid(" a ")),
        ["a", "c\\,d"]
    );
    assert_eq!(opened.listed(TODO, PimEventScope::Uid("a")), [""; 0]);

    let id = opened.id_of("b");
    let renamed = event("renamed", "DTSTART:20261013T090000Z");
    opened.update(&id, &renamed, None).unwrap();
    let found = opened.listed(EVENT, PimEventScope::Uid("renamed"));
    assert_eq!(found, ["renamed", "c\\,d"]);

    let retyped = resource(&component("VTODO", "todo", "DUE:20261013T090000Z"));
    opened.update(&id, &retyped, None).unwrap();
    assert_eq!(opened.listed(TODO, ALL), ["todo"]);
    assert_eq!(opened.listed(EVENT, ALL), ["a", "c\\,d"]);
}

/// A queued row that does not decode is the owner's to park: a listing
/// narrowed by a kind goes on, what the other rows restage read.
#[test]
fn a_queued_row_that_does_not_decode_fails_no_listing() {
    let (dir, mut opened) = store(&[event("a", "DTSTART:20261012T090000Z")]);
    let id = opened.id_of("a");
    rusqlite::Connection::open(dir.path().join("pimdir.db"))
        .unwrap()
        .execute(
            "INSERT INTO queue(created_at, producer, collection, action, payload) \
             VALUES('2026-12-21T00:00:00.000Z', 'foreign', ?1, 'update', 'not json')",
            [CAL],
        )
        .unwrap();
    let todo = resource(&component("VTODO", "now", "DUE:20261013T090000Z"));
    opened.update(&id, &todo, None).unwrap();

    assert_eq!(opened.listed(TODO, ALL), ["now"]);
    assert_eq!(opened.listed(EVENT, ALL), [""; 0]);
}

/// What does not exist is named, with what the account holds.
#[test]
fn an_unknown_calendar_or_item_is_not_found() {
    let (_dir, mut opened) = store(&[]);

    let err = opened.get("nope", "1").unwrap_err();
    assert_eq!(code(&err), "calendar-not-found");
    assert_eq!(
        err.text,
        "Calendar `nope` not found; this account holds: cal, team"
    );
    let err = opened.add("book", b"").unwrap_err();
    assert_eq!(code(&err), "calendar-not-found");

    let err = opened.get(CAL, "a").unwrap_err();
    assert_eq!(code(&err), "event-not-found");
    assert_eq!(err.text, "Invalid item id `a` (expected a number)");

    let err = opened.get(CAL, "999").unwrap_err();
    assert_eq!(code(&err), "event-not-found");
    assert_eq!(err.text, "Item `999` not found in calendar `cal`");
}

/// An add is named by its `UID`, or by the key of a body without one; a
/// `UID` held or queued is refused.
#[test]
fn an_added_event_is_queued_under_its_link_id() {
    let (dir, mut opened) = store(&[event("a", "DTSTART:20261012T090000Z")]);

    let added = opened.add(CAL, &event("b", "DTSTART:20261013T090000Z"));
    let added = added.unwrap();
    assert_eq!((added.id.as_str(), added.etag), ("b", None));
    assert!(added.notes.is_empty());

    let nameless =
        resource("BEGIN:VEVENT\r\nSUMMARY:c\r\nDTSTART:20261014T090000Z\r\nEND:VEVENT\r\n");
    let added = opened.add(CAL, &nameless).unwrap();
    assert!(added.id.starts_with("hash:"), "{}", added.id);

    for uid in ["a", "b"] {
        let err = opened.add(CAL, &event(uid, "DTSTART:20261013T090000Z"));
        let err = err.unwrap_err();
        assert_eq!(code(&err), "item-duplicate");
        assert_eq!(err.text, "Stage the pimdir action");
    }
    assert_eq!(opened.queued(), 2);

    drain(dir.path());
    assert_eq!(opened.listed(EVENT, ALL), ["a", "b", "c"]);
}

/// A write is gated on the version named, the action naming the body it
/// was made against, and none without a version.
#[test]
fn a_write_is_gated_on_the_version_named() {
    let (_dir, mut opened) = store(&[event("a", "DTSTART:20261012T090000Z")]);
    let id = opened.id_of("a");
    let etag = opened.get(CAL, &id).unwrap().etag.unwrap();
    let body = event("a", "DTSTART:20261012T100000Z");

    let quoted = format!(" \"{etag}\" ");
    assert!(opened.update(&id, &body, Some(&quoted)).unwrap().is_empty());
    let read = opened.get(CAL, &id).unwrap();
    assert_eq!((&read.id, read.contents.as_ref()), (&id, Some(&body)));

    let pending = opened.session.reader.pending_actions(CAL).unwrap();
    let PimdirAction::Update { if_match, .. } = &pending[0].action else {
        panic!("not an update: {:?}", pending[0].action);
    };
    assert_eq!(if_match.as_ref().map(|hash| &hash.0), Some(&etag));

    let current = read.etag.unwrap();
    let stale = format!(
        "Precondition failed: item `{id}` in calendar `cal` is at version `{current}`, not \
         `{etag}`; read it again"
    );
    for err in [
        opened.update(&id, &body, Some(&etag)).unwrap_err(),
        opened.delete(&id, Some(&etag)).unwrap_err(),
    ] {
        assert_eq!((code(&err), &err.text), ("precondition-failed", &stale));
    }
    assert_eq!(opened.queued(), 1);

    opened.delete(&id, Some(&current)).unwrap();
    assert!(opened.listed(EVENT, ALL).is_empty());
    assert_eq!(code(&opened.get(CAL, &id).unwrap_err()), "event-not-found");
}

/// A calendar no source syncs takes no write: nobody would push it.
#[test]
fn a_calendar_nobody_syncs_takes_no_write() {
    let (dir, mut opened) = store(&[]);
    PimdirStore::open(dir.path())
        .unwrap()
        .ensure_collection("local", CALENDAR_KIND)
        .unwrap();

    let err = opened.add("local", &event("a", "DTSTART:20261012T090000Z"));
    assert_eq!(
        err.unwrap_err().text,
        "No source syncs calendar `local` yet, so none would push this write: run a sync first"
    );
}

/// An online meeting is asked of a source declaring it alone, even where
/// the sources declare nothing, and an event having one is updated freely.
#[test]
fn an_online_meeting_needs_a_source_declaring_it() {
    let meeting = event("m", "DTSTART:20261012T090000Z X-PIMDIR-ONLINE-MEETING:TRUE");
    let plain = event("a", "DTSTART:20261012T090000Z");
    let (dir, mut opened) = store(&[plain]);
    let id = opened.id_of("a");
    let asked = event("a", "DTSTART:20261012T090000Z X-PIMDIR-ONLINE-MEETING:TRUE");

    for declared in [None, Some(PimdirSupport::None)] {
        if let Some(support) = declared {
            declare(
                dir.path(),
                None,
                &[(CALENDAR_ONLINE_MEETING, support, None)],
            );
        }
        for err in [
            opened.add(CAL, &meeting).unwrap_err(),
            opened.update(&id, &asked, None).unwrap_err(),
        ] {
            assert_eq!(err.text, "Stage the pimdir action");
            let PimdirPimError::Store(PimdirError::Unsupported(refusal)) = origin(&err) else {
                panic!("not a refusal: {err:?}");
            };
            assert_eq!(refusal.capability, CALENDAR_ONLINE_MEETING);
        }
    }
    assert_eq!(opened.queued(), 0);

    declare(
        dir.path(),
        None,
        &[
            (CALENDAR_ITEM_ADD, PimdirSupport::Full, None),
            (
                CALENDAR_ONLINE_MEETING,
                PimdirSupport::Partial,
                Some("Teams only"),
            ),
        ],
    );
    let added = opened.add(CAL, &meeting).unwrap();
    let [PimNote::Partial(note)] = added.notes.as_slice() else {
        panic!("not one partial note: {:?}", added.notes);
    };
    assert!(note.contains("Teams only"), "{note}");
}

/// An invitation no source sends is refused by the store, nothing staged.
#[test]
fn an_invitation_nobody_sends_is_refused() {
    let (dir, mut opened) = store(&[]);
    declare(
        dir.path(),
        None,
        &[
            (CALENDAR_ITEM_ADD, PimdirSupport::Full, None),
            (CALENDAR_SCHEDULING, PimdirSupport::None, None),
        ],
    );

    let people = "ORGANIZER:mailto:ann@example.org ATTENDEE:mailto:bob@example.org";
    let invitation = event("i", &format!("DTSTART:20261012T090000Z {people}"));
    let err = opened.add(CAL, &invitation).unwrap_err();
    let PimdirPimError::Store(PimdirError::Unsupported(refusal)) = origin(&err) else {
        panic!("not a refusal: {err:?}");
    };
    assert_eq!(refusal.capability, CALENDAR_SCHEDULING);
    assert_eq!(opened.queued(), 0);

    let silent = calendar::unschedule(&invitation);
    opened.add(CAL, &silent).unwrap();
}

/// The store holds two accounts of mail and one of calendars: calendars
/// have one account, whose collections and producer are used.
#[test]
fn the_account_is_the_one_of_the_calendars() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    synced(root, "imap", Some("work"), "work/INBOX", MAIL_KIND);
    synced(root, "imap2", Some("home"), "home/INBOX", MAIL_KIND);
    synced(root, "caldav", Some("agenda"), CAL, CALENDAR_KIND);

    let mut opened = Opened::new(root, None);
    opened
        .add(CAL, &event("a", "DTSTART:20261012T090000Z"))
        .unwrap();
    drain(root);
    assert_eq!(opened.listed(EVENT, ALL), ["a"]);
    let account = opened.session.account(PimDomain::Calendar).unwrap();
    assert_eq!(account.as_deref(), Some("agenda"));
    opened.session.producer(PimDomain::Calendar).unwrap();

    synced(root, "caldav2", Some("other"), TEAM, CALENDAR_KIND);
    let err = Opened::new(root, None).list(EVENT, ALL).unwrap_err();
    assert_eq!(
        err.text,
        "The pimdir store holds several accounts of calendars (agenda, other)"
    );
    let mut opened = Opened::new(root, Some("other"));
    let err = opened.list(EVENT, ALL).unwrap_err();
    assert_eq!(code(&err), "calendar-not-found");
}

/// How the sources serve a write moves the declared row, but one the
/// backend refuses on any store stands. The note of a row is short.
#[test]
fn the_sources_support_what_the_backend_serves() {
    let (dir, opened) = store(&[]);
    declare(
        dir.path(),
        None,
        &[
            (CALENDAR_ITEM_ADD, PimdirSupport::Full, None),
            (CALENDAR_ONLINE_MEETING, PimdirSupport::Full, None),
            (COLLECTION_CREATE, PimdirSupport::Full, None),
            (CALENDAR_SCHEDULING, PimdirSupport::Full, None),
        ],
    );

    let support = |capability| opened.session.store_support(capability).unwrap();
    let level = |capability| support(capability).map(|support| support.level);
    let full = Some(PimdirStoreLevel::Full);
    assert_eq!(level(PimCapability::EventAdd), full);
    assert_eq!(level(PimCapability::EventAddOnlineMeeting), full);
    assert_eq!(level(PimCapability::CalendarCreate), None);
    assert_eq!(level(PimCapability::EventUpdateSendUpdates), None);

    let rows = PimdirPimConfig::CAPABILITIES.iter();
    for (capability, support) in rows.filter(|(row, _)| row.domain() == PimDomain::Calendar) {
        let note = support.note().unwrap_or_default();
        assert!(note.chars().count() <= 50, "{capability}: {note}");
    }
}

#[cfg(all(feature = "search", feature = "indexer"))]
mod search {
    use io_pim::{
        calendar::{PimEventSearch, PimEventSearchParams, PimEventSearchSort},
        collection::{PimItemHits, PimItemSearchParams},
        error::PimError,
    };
    use io_pimdir::client::{
        PimdirError,
        pim::PimdirPimError,
        search::{PimdirIndex, PimdirIndexRefreshOptions},
    };
    use tempfile::TempDir;

    use crate::{
        CAL, IO, Opened, TEAM, bodiless, code, component, drain, event, now, origin, resource,
        store, titles,
    };

    /// Four events and a to-do in `cal`, the last event never fetched, and
    /// one in `team`, indexed.
    fn indexed() -> (TempDir, Opened) {
        let (dir, mut opened) = store(&[
            event("a", "DTSTART:20261012T090000Z DESCRIPTION:offsite"),
            event("b", "DTSTART:20261013T090000Z"),
            event("c", "DTSTART:20261014T233000Z"),
            resource(&component("VTODO", "t", "DUE:20261013T090000Z")),
        ]);
        let team = event("z", "DTSTART:20261101T090000Z DESCRIPTION:offsite");
        opened.add(TEAM, &team).unwrap();
        drain(dir.path());
        bodiless(dir.path(), &event("d", "DTSTART:20261015T090000Z"));
        refresh(&dir);
        (dir, opened)
    }

    fn refresh(dir: &TempDir) {
        PimdirIndex::open(dir.path())
            .unwrap()
            .refresh(&PimdirIndexRefreshOptions::default())
            .unwrap();
    }

    fn asked(query: &str) -> PimEventSearchParams<'_> {
        PimEventSearchParams {
            search: PimItemSearchParams {
                query,
                collection: None,
                size: None,
                page: 1,
                token: None,
            },
            sort: PimEventSearchSort::OldestFirst,
            zone: None,
        }
    }

    fn search(
        opened: &mut Opened,
        params: PimEventSearchParams<'_>,
    ) -> Result<PimItemHits, PimError> {
        now(opened.config.event_search(IO, &mut opened.session, &params))
    }

    /// A hit carries what the store keeps of the event beside its contents;
    /// the calendar named is searched alone, in the order asked.
    #[test]
    fn a_search_reads_one_calendar_or_every_one() {
        let (_dir, mut opened) = indexed();

        let found = search(&mut opened, asked("kind:event")).unwrap();
        assert_eq!(titles(&found.items), ["a", "b", "c", "d", "z"]);
        assert!(found.items.iter().all(|item| item.summary.is_some()));
        assert_eq!(found.items[3].contents, None);
        assert_eq!(found.items[4].collection, TEAM);

        let mut newest = asked("kind:event");
        newest.sort = PimEventSearchSort::NewestFirst;
        newest.search.collection = Some(CAL);
        let found = search(&mut opened, newest).unwrap();
        assert_eq!(titles(&found.items), ["d", "c", "b", "a"]);

        newest.search.collection = Some("nope");
        let err = search(&mut opened, newest).unwrap_err();
        assert_eq!(code(&err), "calendar-not-found");
    }

    #[test]
    fn a_page_is_reached_by_number_or_token() {
        let (_dir, mut opened) = indexed();
        let mut paged = asked("kind:event");
        paged.search.size = Some(2);

        let first = search(&mut opened, paged).unwrap();
        assert_eq!(titles(&first.items), ["a", "b"]);
        let token = first.next.unwrap();

        let mut second = paged;
        second.search.page = 2;
        let numbered = search(&mut opened, second).unwrap();
        assert_eq!(titles(&numbered.items), ["c", "d"]);

        let mut after = paged;
        after.search.token = Some(&token);
        let reached = search(&mut opened, after).unwrap();
        assert_eq!(reached.items, numbered.items);
        assert_eq!((reached.page, reached.next), (None, numbered.next));

        paged.search.token = Some("2");
        let err = search(&mut opened, paged).unwrap_err();
        assert_eq!(code(&err), "page-token-invalid");
        assert_eq!(err.text, "Invalid page token 2");
    }

    /// The day of a query is one of the zone asked.
    #[test]
    fn a_day_is_read_in_the_zone_asked() {
        let (_dir, mut opened) = indexed();
        let mut read = |day, zone| {
            let query = format!("kind:event date:{day}");
            let mut params = asked(&query);
            params.zone = zone;
            titles(&search(&mut opened, params).unwrap().items)
        };

        assert_eq!(read("2026-10-14", None), ["c"]);
        assert_eq!(read("2026-10-15", None), [""; 0]);
        let paris = Some("Europe/Paris");
        assert_eq!(read("2026-10-14", paris), [""; 0]);
        assert_eq!(read("2026-10-15", paris), ["c"]);
        assert_eq!(opened.session.floating_zone().unwrap(), "UTC");
    }

    /// A term reading bodies is not wholly answered while one is not local.
    #[test]
    fn a_search_says_whether_it_saw_every_event() {
        let (_dir, mut opened) = indexed();
        let mut offsite = asked("kind:event offsite");

        let found = search(&mut opened, offsite).unwrap();
        assert_eq!(titles(&found.items), ["a", "z"]);
        assert!(!found.complete, "d has no local body");

        offsite.search.collection = Some(TEAM);
        assert!(search(&mut opened, offsite).unwrap().complete);
    }

    /// An event the store cannot read is an error in place of its hit,
    /// naming the item, the failure of the blob its source.
    #[test]
    fn a_hit_that_cannot_be_read_is_an_error() {
        let (_dir, mut opened) = indexed();
        let id = opened.id_of("b");
        if !opened.seal(&id) {
            return;
        }

        let found = search(&mut opened, asked("kind:event")).unwrap();
        assert_eq!(titles(&found.items), ["a", "c", "d", "z"]);
        let [(Some(failed), err)] = found.errors.as_slice() else {
            panic!("not one error: {:?}", found.errors);
        };
        assert_eq!((failed, code(err)), (&id, "event-unreadable"));
        assert_eq!(err.text, format!("Read item `{id}`"));
        assert_eq!(err.sources.len(), 1, "{:?}", err.sources);
    }

    /// A refusal of the query or a store without index keeps the store's
    /// failure.
    #[test]
    fn a_failed_search_keeps_the_failure_of_the_store() {
        let (dir, mut opened) = store(&[]);
        let err = search(&mut opened, asked("(")).unwrap_err();
        assert!(matches!(
            origin(&err),
            PimdirPimError::Store(PimdirError::Query(_))
        ));

        let err = search(&mut opened, asked("a")).unwrap_err();
        let root = dir.path().display();
        assert_eq!(
            err.text,
            format!("Open the pimdir search index of `{root}`")
        );
    }
}
