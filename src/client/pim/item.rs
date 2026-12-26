//! # Items of the PIM backend
//!
//! What the domains of raw items share, whatever the items are: their
//! collections listed, their items listed, read and staged. Each operation
//! takes the domain it runs for, which picks the account, the collections
//! and the words.
//!
//! An item whose body is not local lists with the summary the store keeps
//! of it, and reading it is refused as pending a sync.
//!
//! A write is one action on the queue, the body and the row pinning it
//! staged in one step, nothing written when the store refuses it. An edit
//! made against a version names the body it read (STORAGE §15.3), so the
//! owner parks it rather than overwrite a change a sync brought since.

#[cfg(feature = "search")]
#[cfg_attr(docsrs, doc(cfg(feature = "search")))]
pub mod search;

use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec::Vec,
};

use std::io;

use io_pim::{
    calendar::{PimEventPerson, PimEventSummary, PimEventTime},
    collection::{
        PimCollection, PimItem, PimItemAdded, PimItemDeleted, PimItemSummary, PimItemUpdated,
        PimItems, PimNote,
    },
    contact::PimCardSummary,
    error::{PimError, PimErrorCode},
};

use crate::{
    capability::{CALENDAR_ONLINE_MEETING, PimdirRefusal, PimdirSupport},
    client::{
        PimdirError,
        pim::{PimdirItemDomain, PimdirPimError, PimdirPimSession, Result, SCAN_BATCH},
        producer::PimdirEnqueued,
        reader::PimdirItem,
    },
    codec::PimdirAction,
    object::PimdirHash,
    placement::{PimdirFlags, PimdirLinkId},
    summary::{
        PimdirSummary,
        calendar::{PimdirEventSummary, online_meeting},
    },
};

/// The step of a write the store refused to stage.
const STAGING: &str = "Stage the pimdir action";

impl PimdirPimSession {
    /// The collections of `domain` in its account, sorted by name, one
    /// without a name named by its id.
    pub fn list_item_collections(&self, domain: PimdirItemDomain) -> Result<Vec<PimCollection>> {
        let held = self.collections(domain.into())?.into_iter();
        let mut collections: Vec<PimCollection> = held
            .map(|held| PimCollection {
                name: match held.name.is_empty() {
                    true => held.id.clone(),
                    false => held.name,
                },
                id: held.id,
                description: held.description,
                color: held.color,
                default: held.role.as_deref() == Some("default"),
            })
            .collect();

        collections.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(collections)
    }

    /// Fails when the account holds a collection of `domain` of the id
    /// `collection` already.
    pub fn check_new_collection(&self, domain: PimdirItemDomain, collection: &str) -> Result<()> {
        let held = self.collections(domain.into())?;

        if held.iter().any(|held| held.id == collection) {
            let collection = collection.to_string();
            return Err(PimdirPimError::CollectionDuplicate { domain, collection });
        }

        Ok(())
    }

    /// Fails unless `collection` is one of `domain` in its account.
    ///
    /// The store answers an unknown collection with an empty page and
    /// queues a write for any name, so a mistyped one would read as empty
    /// and stage what nothing ever applies.
    pub fn check_collection(&self, domain: PimdirItemDomain, collection: &str) -> Result<()> {
        let held = self.collections(domain.into())?.into_iter();
        let mut held: Vec<String> = held.map(|held| held.id).collect();

        if held.iter().any(|held| held == collection) {
            return Ok(());
        }

        held.sort();

        Err(PimdirPimError::CollectionNotFound {
            domain,
            collection: collection.to_string(),
            held,
        })
    }

    /// Fails unless `collection` is one of `domain` in its account that a
    /// source syncs, the only place a staged write ever leaves the store.
    pub(crate) fn check_writable(&self, domain: PimdirItemDomain, collection: &str) -> Result<()> {
        self.check_collection(domain, collection)?;

        let sources = self.reader.collection_sources(collection);
        let sources = sources.map_err(|err| match domain {
            PimdirItemDomain::Contact => PimdirPimError::Store(err),
            PimdirItemDomain::Calendar => {
                PimdirPimError::store(err, format!("Read the sources of `{collection}`"))
            }
        })?;

        if sources.is_empty() {
            let collection = collection.to_string();
            return Err(PimdirPimError::CollectionUnsynced { domain, collection });
        }

        Ok(())
    }

    /// The items of `collection` past the first `skip`, `take` at most, in
    /// the store's order for the kind.
    ///
    /// An item whose body is not local, never fetched or gone from the
    /// blob tree (GUIDE §14), lists with its summary; one whose body cannot
    /// be read holds its place and is an error alone. Bodies are read for
    /// the items of the page only, one batch of rows held at a time.
    pub fn list_items(
        &self,
        domain: PimdirItemDomain,
        collection: &str,
        skip: usize,
        take: Option<usize>,
    ) -> Result<PimItems> {
        self.check_collection(domain, collection)?;

        let mut page = PimItems::default();
        if take == Some(0) {
            return Ok(page);
        }

        let mut after = self.skip_items(collection, skip)?;
        let mut places = 0;

        loop {
            let left = take.map(|take| take.saturating_add(1) - places);
            let size = left.map_or(SCAN_BATCH, |left| left.min(SCAN_BATCH));
            let cursor = after.as_ref().map(|(key, seq)| (key.as_str(), *seq));
            let batch = self.reader.list_summaries(collection, cursor, size);
            let batch = batch.map_err(PimdirPimError::Store)?;
            let last = batch.len() < size;

            if let Some(item) = batch.last() {
                after = Some((item.sort_key.clone(), item.seq));
            }

            for stored in batch {
                if take == Some(places) {
                    page.more = true;
                    return Ok(page);
                }

                places += 1;
                let id = stored.seq.to_string();

                match self.stored_item(domain, collection, stored) {
                    Ok(mut item) => {
                        if item.contents.is_some() {
                            item.summary = None;
                        }
                        page.items.push(item);
                    }
                    Err(err) => page.errors.push(item_error(domain, id, err)),
                }
            }

            if last {
                return Ok(page);
            }
        }
    }

    /// Where the listing of `collection` stands past its first `skip`
    /// items, read without their summaries.
    fn skip_items(&self, collection: &str, mut skip: usize) -> Result<Option<(String, i64)>> {
        let mut after: Option<(String, i64)> = None;

        while skip > 0 {
            let size = skip.min(SCAN_BATCH);
            let cursor = after.as_ref().map(|(key, seq)| (key.as_str(), *seq));
            let batch = self.reader.list_items_page_asc(collection, cursor, size);
            let batch = batch.map_err(PimdirPimError::Store)?;

            if let Some(item) = batch.last() {
                after = Some((item.sort_key.clone(), item.seq));
            }

            if batch.len() < size {
                break;
            }

            skip -= size;
        }

        Ok(after)
    }

    /// The item `id` of `collection`, its body read off its blob.
    ///
    /// One whose body is not local, never fetched or gone from the blob
    /// tree (GUIDE §14), is refused as pending a sync.
    pub fn get_item(
        &self,
        domain: PimdirItemDomain,
        collection: &str,
        id: &str,
    ) -> Result<PimItem> {
        self.check_collection(domain, collection)?;

        let stored = self.find_item(domain, collection, id)?;
        let contents = self.contents(&stored);
        let contents = contents.map_err(|err| unreadable(domain, collection, id, err))?;

        let Some(contents) = contents else {
            return Err(PimdirPimError::ItemPending {
                domain,
                id: id.to_string(),
                collection: collection.to_string(),
            });
        };

        Ok(PimItem {
            id: match domain {
                PimdirItemDomain::Contact => id.to_string(),
                PimdirItemDomain::Calendar => stored.seq.to_string(),
            },
            collection: collection.to_string(),
            etag: stored.object.map(|hash| hash.0),
            contents: Some(contents),
            summary: None,
        })
    }

    /// The stored item behind the public id `id`, one that is no number
    /// naming none.
    pub fn find_item(
        &self,
        domain: PimdirItemDomain,
        collection: &str,
        id: &str,
    ) -> Result<PimdirItem> {
        let seq = id.parse::<i64>().map_err(|_| {
            let id = id.to_string();
            PimdirPimError::ItemIdInvalid { domain, id }
        })?;

        let stored = self.reader.get_item(collection, seq);
        let stored = stored.map_err(PimdirPimError::Store)?;

        stored.ok_or_else(|| PimdirPimError::ItemNotFound {
            domain,
            id: id.to_string(),
            collection: collection.to_string(),
        })
    }

    /// Stages `contents` as an item of `collection` the next sync pushes,
    /// `link_id` being the key derived from them.
    ///
    /// The id is the item's link id: a queued create has no public one
    /// until the owner applies it. The action states no `hash:` key, which
    /// the store derives from the body it keeps, and reports. A key the
    /// collection holds or has queued is refused, nothing queued, and so is
    /// an online meeting no source creates
    /// ([`check_online_meeting`](Self::check_online_meeting)).
    pub(crate) fn add_item(
        &self,
        domain: PimdirItemDomain,
        collection: &str,
        contents: &[u8],
        link_id: PimdirLinkId,
    ) -> Result<PimItemAdded> {
        self.check_writable(domain, collection)?;

        if domain == PimdirItemDomain::Calendar {
            self.check_online_meeting(collection, None, None, contents)?;
        }

        let stated = Some(link_id).filter(|link_id| !link_id.as_str().starts_with("hash:"));
        let queued = self.stage_item(domain, collection, contents, |hash| PimdirAction::Add {
            link_id: stated,
            flags: PimdirFlags::default(),
            object: Some(hash),
            supersedes: None,
        })?;
        let notes = partial_notes(&queued);

        let Some(link_id) = queued.link_id else {
            let noun = domain.item();
            let text = format!("The pimdir store reported no key for the queued {noun}");
            return Err(PimdirPimError::Refused(text));
        };

        Ok(PimItemAdded {
            id: link_id.0,
            etag: None,
            notes,
        })
    }

    /// Stages `contents` as the body of the item `id`, which the next sync
    /// merges against the one it last saw and pushes.
    ///
    /// `if_match` gates the write on the version of the item, the queue
    /// folded in, and the action then names that body as the one it
    /// replaces. No version comes back, the owner giving it. A calendar item
    /// newly asking for an online meeting is refused as an added one is.
    pub fn update_item(
        &self,
        domain: PimdirItemDomain,
        collection: &str,
        id: &str,
        contents: &[u8],
        if_match: Option<&str>,
    ) -> Result<PimItemUpdated> {
        self.check_writable(domain, collection)?;

        let stored = self.find_item(domain, collection, id)?;
        let seq = stored.seq;
        let current = match domain {
            PimdirItemDomain::Contact => None,
            PimdirItemDomain::Calendar => self.contents(&stored).map_err(PimdirPimError::Blob)?,
        };
        let read = self.check_version(domain, collection, id, stored, if_match)?;

        if domain == PimdirItemDomain::Calendar {
            self.check_online_meeting(collection, Some(seq), current.as_deref(), contents)?;
        }

        let queued =
            self.stage_item(domain, collection, contents, |hash| PimdirAction::Update {
                seq,
                object: hash,
                if_match: read,
                resolves: None,
            })?;

        Ok(PimItemUpdated {
            etag: None,
            notes: partial_notes(&queued),
        })
    }

    /// Stages the removal of the item `id`, which the next sync pushes as
    /// a delete, gated by `if_match` as [`Self::update_item`] is.
    ///
    /// It resolves no conflict: the owner parks it on a conflicted item
    /// rather than delete a body nobody saw. A calendar item whose body
    /// cannot be read is not deleted.
    pub fn delete_item(
        &self,
        domain: PimdirItemDomain,
        collection: &str,
        id: &str,
        if_match: Option<&str>,
    ) -> Result<PimItemDeleted> {
        self.check_writable(domain, collection)?;

        let stored = self.find_item(domain, collection, id)?;
        if domain == PimdirItemDomain::Calendar {
            self.contents(&stored).map_err(PimdirPimError::Blob)?;
        }

        let action = PimdirAction::Remove {
            seq: stored.seq,
            if_match: self.check_version(domain, collection, id, stored, if_match)?,
            resolves: None,
        };

        let mut producer = self.producer(domain.into())?;
        let queued = producer
            .enqueue(collection, &action, None)
            .map_err(|err| PimdirPimError::store(err, STAGING))?;

        Ok(PimItemDeleted {
            notes: partial_notes(&queued),
        })
    }

    /// Stages `contents` and the action `action` builds from its hash as
    /// one step: a refused write leaves no body in the blob tree, and a
    /// collector never sees one unpinned.
    ///
    /// The body of a calendar item is queued whole, what it asks of the
    /// store being the user's (STORAGE §18); a card's loses its `X-PIMDIR-`
    /// properties.
    pub(crate) fn stage_item(
        &self,
        domain: PimdirItemDomain,
        collection: &str,
        contents: &[u8],
        action: impl FnOnce(PimdirHash) -> PimdirAction,
    ) -> Result<PimdirEnqueued> {
        let mut producer = self.producer(domain.into())?;
        let queued = match domain {
            PimdirItemDomain::Contact => producer.enqueue_with_body(collection, contents, action),
            PimdirItemDomain::Calendar => producer.enqueue_user_body(collection, contents, action),
        };

        queued.map_err(|err| PimdirPimError::store(err, STAGING))
    }

    /// Refuses `contents` asking for an online meeting (STORAGE Annex B.1)
    /// that `current`, the body it replaces, did not ask for, unless a
    /// source concerned declares `calendar.online-meeting`, in full or in
    /// part: those syncing `calendar`, or binding its item `seq`.
    ///
    /// The store's own gate lets the ask through where the sources declare
    /// nothing, and nobody would act on it.
    pub(crate) fn check_online_meeting(
        &self,
        calendar: &str,
        seq: Option<i64>,
        current: Option<&[u8]>,
        contents: &[u8],
    ) -> Result<()> {
        if !online_meeting(contents) || current.is_some_and(online_meeting) {
            return Ok(());
        }

        let sources = match seq {
            Some(seq) => self.reader.item_capabilities(calendar, seq),
            None => self.reader.capabilities(calendar),
        };
        let sources = sources.map_err(|err| {
            PimdirPimError::store(err, format!("Read the capabilities of `{calendar}`"))
        })?;

        let mut lacking = Vec::new();
        for source in &sources {
            let Some(declared) = &source.declared else {
                continue;
            };

            match declared.get(CALENDAR_ONLINE_MEETING) {
                Some((PimdirSupport::Full | PimdirSupport::Partial, _)) => return Ok(()),
                _ => lacking.push(source.source.as_str()),
            }
        }

        let refusal = PimdirRefusal {
            capability: CALENDAR_ONLINE_MEETING.to_string(),
            source: lacking.join(", "),
            detail: None,
        };
        Err(PimdirPimError::store(
            PimdirError::Unsupported(refusal),
            STAGING,
        ))
    }

    /// The body `if_match` names, `None` without one, refused unless it is
    /// the version of `stored`.
    ///
    /// The version is the hash of the body, an item whose body is not
    /// local having none. Surrounding double quotes are dropped, so an
    /// HTTP-quoted tag matches as well.
    fn check_version(
        &self,
        domain: PimdirItemDomain,
        collection: &str,
        id: &str,
        stored: PimdirItem,
        if_match: Option<&str>,
    ) -> Result<Option<PimdirHash>> {
        let Some(expected) = if_match else {
            return Ok(None);
        };

        let version = match stored.object {
            Some(hash) => {
                let local = self.blobs.reader(&hash);
                let local = local.map_err(|err| unreadable(domain, collection, id, err))?;
                local.map(|_| hash)
            }
            None => None,
        };
        let expected = expected.trim().trim_matches('"');

        if version.as_ref().map(|hash| hash.0.as_str()) == Some(expected) {
            return Ok(version);
        }

        Err(PimdirPimError::ItemStale {
            domain,
            id: id.to_string(),
            collection: collection.to_string(),
            version: version.map(|hash| hash.0),
            expected: expected.to_string(),
        })
    }

    /// The body of `stored`, `None` when it is not local.
    pub(crate) fn contents(&self, stored: &PimdirItem) -> io::Result<Option<Vec<u8>>> {
        match &stored.object {
            Some(hash) => self.blobs.get(hash),
            None => Ok(None),
        }
    }

    /// `stored` as io-pim's item, with its contents and version when its
    /// body is local, and what the store keeps of it beside.
    fn stored_item(
        &self,
        domain: PimdirItemDomain,
        collection: &str,
        stored: PimdirItem,
    ) -> Result<PimItem> {
        let contents = self.contents(&stored);
        let contents = contents.map_err(|err| unlisted(domain, collection, &stored, err))?;
        Ok(item_of(collection, stored, contents))
    }
}

/// `stored` as io-pim's item, `contents` being its body when local, and
/// what the store keeps of it beside.
pub(crate) fn item_of(collection: &str, stored: PimdirItem, contents: Option<Vec<u8>>) -> PimItem {
    let etag = contents.as_ref().and(stored.object);

    PimItem {
        id: stored.seq.to_string(),
        collection: collection.to_string(),
        etag: etag.map(|hash| hash.0),
        contents,
        summary: stored.summary.and_then(item_summary),
    }
}

/// The failure of a listing of `stored`, whose blob cannot be read.
pub(crate) fn unlisted(
    domain: PimdirItemDomain,
    collection: &str,
    stored: &PimdirItem,
    err: io::Error,
) -> PimdirPimError {
    PimdirPimError::ItemUnreadable {
        domain,
        text: match domain {
            PimdirItemDomain::Contact => String::from("Cannot read the card body"),
            PimdirItemDomain::Calendar => {
                let id = stored.seq;
                format!("Cannot read the body of item `{id}` in calendar `{collection}`")
            }
        },
        cause: Box::new(err),
    }
}

/// What the store keeps of an item as io-pim's summary, `None` for one of
/// another domain.
fn item_summary(summary: PimdirSummary) -> Option<PimItemSummary> {
    match summary {
        PimdirSummary::Contact(card) => Some(PimItemSummary::Card(PimCardSummary {
            uid: card.uid,
            full_name: card.full_name,
            emails: card.emails.into_iter().map(|email| email.address).collect(),
        })),
        PimdirSummary::Event(event) => Some(PimItemSummary::Event(Box::new(event_summary(event)))),
        _ => None,
    }
}

/// What the store keeps of an event as io-pim's summary, one whose
/// recurrence was not examined read as a lone event.
fn event_summary(event: PimdirEventSummary) -> PimEventSummary {
    PimEventSummary {
        uid: event.uid,
        summary: event.summary,
        location: event.location,
        start: event.dtstart.map(|start| PimEventTime {
            value: start.value,
            zone: start.tzid,
            date: start.date,
        }),
        end: event.dtend,
        recurring: event.recurring.unwrap_or_default(),
        organizer: event.organizer.map(|organizer| PimEventPerson {
            email: organizer.address,
            name: organizer.name,
        }),
    }
}

/// The entry of the item `id` that could not be read for `err`, coded as
/// the failure is, else as an item that cannot be read.
pub(crate) fn item_error(
    domain: PimdirItemDomain,
    id: String,
    err: PimdirPimError,
) -> (Option<String>, PimError) {
    let code = match err.code() {
        PimErrorCode::Backend => domain.unreadable(),
        code => code,
    };

    (Some(id), PimError::originated(code, err))
}

/// The failure of a read of the item `id` whose blob cannot be read, that
/// of the blob alone for a calendar item.
fn unreadable(
    domain: PimdirItemDomain,
    collection: &str,
    id: &str,
    err: io::Error,
) -> PimdirPimError {
    if domain == PimdirItemDomain::Calendar {
        return PimdirPimError::Blob(err);
    }

    let (item, held) = (domain.item(), domain.collection());

    PimdirPimError::ItemUnreadable {
        domain,
        text: format!("Cannot read {item} `{id}` in {held} `{collection}`"),
        cause: Box::new(err),
    }
}

/// What whoever performs a queued write does in part, as the store words
/// it.
fn partial_notes(queued: &PimdirEnqueued) -> Vec<PimNote> {
    let partial = queued.partial.iter().map(ToString::to_string);
    partial.map(PimNote::Partial).collect()
}
