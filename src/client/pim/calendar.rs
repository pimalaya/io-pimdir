//! # Calendar half of the PIM backend
//!
//! The calendars and items of a store as io-pim's calendar capabilities
//! serve them, over the shared [`item`](crate::client::pim::item)
//! operations. A calendar is its collection id verbatim; an item is named
//! by its public `seq`, and one just queued by its link id.
//!
//! A calendar is the sync engine's to declare (STORAGE §8): creating,
//! updating or deleting one is refused.
//!
//! A listing narrowed by a kind, a window or a `UID` streams the calendar
//! and keeps what it answers alone. A body is read to answer the filter,
//! never for an item its summary rules out. An item whose body is not
//! local is told by its summary, a series standing from its start to its
//! `UNTIL`.
//!
//! A reply and a cancellation are intents the application queues through
//! [`producer`](PimdirPimSession::producer). Whom a write notifies is its
//! performer's choice: `send_updates` is not read, nor the name a new item
//! would take.

#[cfg(feature = "search")]
#[cfg_attr(docsrs, doc(cfg(feature = "search")))]
pub mod search;
mod window;

use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};

use ical::{component::IcalComponentName, tree::cst::IcalCst};
use io_free::io::Io;
use io_pim::{
    calendar::{
        PimCalendarCreate, PimCalendarDelete, PimCalendarList, PimCalendarUpdate, PimComponentKind,
        PimEventAdd, PimEventAddParams, PimEventDelete, PimEventDeleteParams, PimEventGet,
        PimEventList, PimEventListParams, PimEventScope, PimEventUpdate, PimEventUpdateParams,
    },
    capability::{
        PimCapability as C,
        PimSupport::{self, Full, None as Not, Partial},
    },
    collection::{
        PimCollectionCreateParams, PimCollectionCreated, PimCollectionDeleteParams,
        PimCollectionDeleted, PimCollectionListParams, PimCollectionUpdateParams,
        PimCollectionUpdated, PimCollections, PimItemAdded, PimItemDeleted, PimItemGetParams,
        PimItemRead, PimItemUpdated, PimItems, PimNote,
    },
    error as pim,
};

use crate::{
    client::{
        PimdirError,
        pim::{
            PimdirItemDomain::Calendar,
            PimdirPimConfig, PimdirPimError, PimdirPimSession, Result, SCAN_BATCH,
            calendar::window::Window,
            item::{item_error, item_of, unlisted},
        },
        reader::PimdirItem,
    },
    codec::PimdirAction,
    summary::{PimdirSummary, calendar},
};

/// Why a calendar is not written.
const SYNCED: &str = "the sync writes it: change it on the server";

/// What a queued write leaves to the store.
const QUEUED: &str = "queued to sync, refused now if a source lacks it";

/// What an online meeting asks of the store.
const MEETING: &str = "needs a source serving calendar.online-meeting";

/// Why a write takes no choice of whom to notify.
const NOTIFYING: &str = "the source pushing it chooses whom to notify";

/// The rows of the calendar capabilities, the search apart.
pub(crate) const CAPABILITIES: &[(C, PimSupport)] = &[
    (C::CalendarList, Full),
    (C::CalendarCreate, Not(SYNCED)),
    (C::CalendarCreateId, Not(SYNCED)),
    (C::CalendarUpdate, Not(SYNCED)),
    (C::CalendarDelete, Not(SYNCED)),
    (C::CalendarUpdateDescription, Not(SYNCED)),
    (C::CalendarUpdateColor, Not(SYNCED)),
    (C::EventList, Full),
    (C::EventRead, Full),
    (C::EventAdd, Partial(QUEUED)),
    (C::EventUpdate, Partial(QUEUED)),
    (C::EventDelete, Partial(QUEUED)),
    (C::EventUpdateIfMatch, Full),
    (C::EventDeleteIfMatch, Full),
    (C::EventAddOnlineMeeting, Partial(MEETING)),
    (C::EventUpdateSendUpdates, Not(NOTIFYING)),
];

impl PimdirPimSession {
    /// The items `params` asks for, in the store's calendar order.
    ///
    /// An item whose body cannot be read is told by its summary, as one not
    /// local is, and is an error in its place.
    pub fn list_events(&self, params: &PimEventListParams<'_>) -> Result<PimItems> {
        let PimEventListParams {
            calendar,
            kind,
            scope,
        } = *params;

        let (skip, take, window, uid) = match scope {
            PimEventScope::Page { skip, take } if kind.is_none() => {
                return self.list_items(Calendar, calendar, skip, take);
            }
            PimEventScope::Page { skip, take } => (skip, take, None, None),
            PimEventScope::Window(window) => (0, None, Some(window), None),
            PimEventScope::Uid(uid) => (0, None, None, Some(uid)),
        };

        self.check_collection(Calendar, calendar)?;

        let mut page = PimItems::default();
        if take == Some(0) {
            return Ok(page);
        }

        let window = match window {
            Some(window) => Window::new(&window)?,
            None => None,
        };
        let restaged = match kind.is_some() || uid.is_some() {
            true => self.restaged(calendar),
            false => Ok(Vec::new()),
        };
        let restaged = match restaged {
            Ok(restaged) => Some(restaged),
            Err(PimdirError::Action(err)) => {
                page.notes.push(PimNote::QueueUnread(err.to_string()));
                None
            }
            Err(err) => return Err(PimdirPimError::store(err, "Read the pimdir queue")),
        };

        let (mut passed, mut places) = (0, 0);
        let mut after: Option<(String, i64)> = None;

        loop {
            let cursor = after.as_ref().map(|(key, seq)| (key.as_str(), *seq));
            let batch = self.reader.list_summaries(calendar, cursor, SCAN_BATCH);
            let batch = batch.map_err(PimdirPimError::Store)?;
            let last = batch.len() < SCAN_BATCH;

            if let Some(item) = batch.last() {
                after = Some((item.sort_key.clone(), item.seq));
            }

            for stored in batch {
                if let Some(restaged) = &restaged
                    && ruled_out(&stored, kind, uid, restaged)
                {
                    continue;
                }

                let contents = self.contents(&stored);
                let held = match &contents {
                    Ok(Some(contents)) if !contents.is_empty() => {
                        body_holds(contents, kind, window.as_ref())
                    }
                    _ => summary_holds(&stored, kind, window.as_ref()),
                };

                if !held {
                    continue;
                }

                if passed < skip {
                    passed += 1;
                    continue;
                }

                if take == Some(places) {
                    page.more = true;
                    return Ok(page);
                }

                places += 1;

                match contents {
                    Ok(contents) => {
                        let mut item = item_of(calendar, stored, contents);
                        if item.contents.as_ref().is_some_and(|body| !body.is_empty()) {
                            item.summary = None;
                        }
                        page.items.push(item);
                    }
                    Err(err) => {
                        let id = stored.seq.to_string();
                        let err = unlisted(Calendar, calendar, &stored, err);
                        page.errors.push(item_error(Calendar, id, err));
                    }
                }
            }

            if last {
                return Ok(page);
            }
        }
    }

    /// The items of `calendar` a pending update repoints: they read with
    /// their new body, beside a summary still telling the old one.
    fn restaged(&self, calendar: &str) -> core::result::Result<Vec<i64>, PimdirError> {
        let pending = self.reader.pending_actions(calendar)?.into_iter();
        let restaged = pending.filter_map(|pending| match pending.action {
            PimdirAction::Update { seq, .. } => Some(seq),
            _ => None,
        });

        Ok(restaged.collect())
    }
}

impl<V> PimCalendarList<V> for PimdirPimConfig {
    /// The calendars of the account, sorted by name.
    async fn calendar_list(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        _params: &PimCollectionListParams,
    ) -> pim::Result<PimCollections> {
        let collections = session.list_item_collections(Calendar)?;
        Ok(PimCollections { collections })
    }
}

impl<V> PimCalendarCreate<V> for PimdirPimConfig {
    /// Refuses the creation: a duplicate when the store holds a calendar of
    /// the id asked, else of the name.
    async fn calendar_create(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimCollectionCreateParams<'_>,
    ) -> pim::Result<PimCollectionCreated> {
        session.check_new_collection(Calendar, params.id.unwrap_or(params.name))?;
        Err(unserved("create"))?
    }
}

impl<V> PimCalendarUpdate<V> for PimdirPimConfig {
    /// Refuses the update.
    async fn calendar_update(
        &self,
        _io: Io<V>,
        _session: &mut PimdirPimSession,
        _params: &PimCollectionUpdateParams<'_>,
    ) -> pim::Result<PimCollectionUpdated> {
        Err(unserved("update"))?
    }
}

impl<V> PimCalendarDelete<V> for PimdirPimConfig {
    /// Refuses the deletion.
    async fn calendar_delete(
        &self,
        _io: Io<V>,
        _session: &mut PimdirPimSession,
        _params: &PimCollectionDeleteParams<'_>,
    ) -> pim::Result<PimCollectionDeleted> {
        Err(unserved("delete"))?
    }
}

impl<V> PimEventList<V> for PimdirPimConfig {
    /// The items of the scope, by start.
    ///
    /// A window may answer a series up to two days off it, whatever the
    /// zone, for the caller to compare; an item without contents is
    /// compared here, by its days in the zone of the window.
    async fn event_list(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimEventListParams<'_>,
    ) -> pim::Result<PimItems> {
        Ok(session.list_events(params)?)
    }
}

impl<V> PimEventGet<V> for PimdirPimConfig {
    /// Reads the item off its blob, whatever its kind.
    async fn event_get(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimItemGetParams<'_>,
    ) -> pim::Result<PimItemRead> {
        let item = session.get_item(Calendar, params.collection, params.id)?;
        let notes = Default::default();
        Ok(PimItemRead { item, notes })
    }
}

impl<V> PimEventAdd<V> for PimdirPimConfig {
    /// Stages the item for the next sync, giving its link id: its `UID`,
    /// else the `hash:` key of its body.
    async fn event_add(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimEventAddParams<'_>,
    ) -> pim::Result<PimItemAdded> {
        let item = &params.item;
        let link_id = calendar::derive(item.contents).link_id;
        Ok(session.add_item(Calendar, item.collection, item.contents, link_id)?)
    }
}

impl<V> PimEventUpdate<V> for PimdirPimConfig {
    /// Stages the new body of the item for the next sync.
    async fn event_update(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimEventUpdateParams<'_>,
    ) -> pim::Result<PimItemUpdated> {
        let item = &params.item;
        Ok(session.update_item(
            Calendar,
            item.collection,
            item.id,
            item.contents,
            item.if_match,
        )?)
    }
}

impl<V> PimEventDelete<V> for PimdirPimConfig {
    /// Stages the removal of the item for the next sync.
    async fn event_delete(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimEventDeleteParams<'_>,
    ) -> pim::Result<PimItemDeleted> {
        let item = &params.item;
        Ok(session.delete_item(Calendar, item.collection, item.id, item.if_match)?)
    }
}

/// The refusal of a write of a calendar, `verb` being what was asked.
fn unserved(verb: &str) -> PimdirPimError {
    PimdirPimError::Unserved(format!(
        "pimdir cannot {verb} a calendar: the store is an offline cache, and its collections \
         come from the sync engine that fills it. Run the operation against the account the \
         store syncs, then sync again."
    ))
}

/// Whether the summary of a local item proves it matches neither `kind` nor
/// `uid`, so its body need not be read.
///
/// Its table is the one type of component the resource holds, and its `UID`
/// the one they share (RFC 4791 section 4.1). Its dates rule nothing out,
/// an override moving an occurrence anywhere.
fn ruled_out(
    stored: &PimdirItem,
    kind: Option<PimComponentKind>,
    uid: Option<&str>,
    restaged: &[i64],
) -> bool {
    if stored.object.is_none() || restaged.contains(&stored.seq) {
        return false;
    }

    let Some(held) = summary_kind(stored) else {
        return false;
    };
    if kind.is_some_and(|kind| kind != held) {
        return true;
    }

    let stated = match &stored.summary {
        Some(PimdirSummary::Event(event)) => event.uid.as_deref(),
        Some(PimdirSummary::Task(task)) => task.uid.as_deref(),
        Some(PimdirSummary::Journal(journal)) => journal.uid.as_deref(),
        _ => None,
    };

    match (uid, stated) {
        (Some(uid), Some(stated)) => !stated.contains('\\') && stated.trim() != uid.trim(),
        _ => false,
    }
}

/// The kind of the component a summary describes.
fn summary_kind(stored: &PimdirItem) -> Option<PimComponentKind> {
    match &stored.summary {
        Some(PimdirSummary::Event(_)) => Some(PimComponentKind::Event),
        Some(PimdirSummary::Task(_)) => Some(PimComponentKind::Todo),
        Some(PimdirSummary::Journal(_)) => Some(PimComponentKind::Journal),
        _ => None,
    }
}

/// Whether an item without a local body is of `kind` and in `window`, told
/// by its summary.
fn summary_holds(
    stored: &PimdirItem,
    kind: Option<PimComponentKind>,
    window: Option<&Window>,
) -> bool {
    if kind.is_some() && summary_kind(stored) != kind {
        return false;
    }

    let summary = stored.summary.as_ref();
    window.is_none_or(|window| summary.is_some_and(|summary| window.holds(summary)))
}

/// Whether `contents` hold a component of `kind` and may hold an event in
/// `window`. Those that do not parse are kept, for the caller to name.
fn body_holds(contents: &[u8], kind: Option<PimComponentKind>, window: Option<&Window>) -> bool {
    let Ok(cst) = IcalCst::parse(contents) else {
        return true;
    };
    let components = cst.decode().components;
    let mut kinds = components.iter().map(|held| component_kind(&held.name));

    kind.is_none_or(|kind| kinds.any(|held| held == Some(kind)))
        && window.is_none_or(|window| window.may_hold(&components))
}

/// The kind a component of this name is of, `None` for a time zone.
fn component_kind(name: &IcalComponentName<'_>) -> Option<PimComponentKind> {
    let is = |known: &str| name.eq_ignore_ascii_case(known);

    match () {
        _ if is("VEVENT") => Some(PimComponentKind::Event),
        _ if is("VTODO") => Some(PimComponentKind::Todo),
        _ if is("VJOURNAL") => Some(PimComponentKind::Journal),
        _ if is("VTIMEZONE") => None,
        _ => Some(PimComponentKind::Other),
    }
}
