//! # Search of the PIM backend
//!
//! The search of raw items through the store's index (SEARCH), read-only
//! and never refreshed: an item is found once the sync engine indexed it,
//! and a queued write shows in no answer. It runs over the account of the
//! domain, in one collection or in every one.

use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec::Vec,
};

use io_pim::{
    calendar::PimEventSummary,
    collection::{PimItem, PimItemSummary},
    contact::PimCardSummary,
};

use crate::{
    client::{
        pim::{
            PimdirItemDomain, PimdirItemErrors, PimdirPimError, PimdirPimSession, Result,
            item::{item_error, item_of, unlisted},
        },
        search::{
            PimdirIndex, PimdirSearchClock, PimdirSearchCountOutput, PimdirSearchHit,
            PimdirSearchMatched, PimdirSearchOptions,
        },
    },
    search::{
        coverage::PimdirSearchCoverage,
        plan::PimdirSearchCursor,
        query::{PimdirQuery, PimdirQueryKind},
    },
};

/// The step of a search the index failed.
const SEARCHING: &str = "Search the pimdir index";

/// A page of the items a query matches.
#[derive(Debug)]
pub struct PimdirItemPage {
    /// The hits, in the order asked.
    pub hits: Vec<PimdirItemHit>,
    /// Where the next page starts, `None` on the last one.
    pub next: Option<PimdirSearchCursor>,
    /// What the answer could not see.
    pub coverage: PimdirSearchCoverage,
    /// The error of each hit the store could not read, in the order met,
    /// left out of `hits`.
    pub errors: PimdirItemErrors,
}

/// An item the index matched.
#[derive(Clone, Debug)]
pub struct PimdirItemHit {
    /// The item, with its summary beside its contents.
    pub item: PimItem,
    /// What a text term matched, `None` when only field terms did.
    pub matched: Option<PimdirSearchMatched>,
    /// A passage naming a query word, `None` without an indexed body.
    pub snippet: Option<String>,
}

impl PimdirPimSession {
    /// The page of the items of `domain` that `query` matches, in
    /// `collection` or in every one of the account, ordered and paged by
    /// `options`, `settle` telling what the domain makes of an item read,
    /// given the title it is indexed under.
    ///
    /// The first `skip` pages are walked through the cursor on the one
    /// index opened, their hits never read: past the end, the page holds no
    /// hit, no next page and the coverage of the last one walked.
    pub(crate) fn search_items(
        &self,
        domain: PimdirItemDomain,
        query: PimdirQuery,
        collection: Option<&str>,
        options: &PimdirSearchOptions,
        skip: usize,
        settle: fn(PimItem, &str) -> Result<PimItem>,
    ) -> Result<PimdirItemPage> {
        let query = self.scoped(domain, query, collection)?;
        let index = self.index()?;
        let mut options = options.clone();

        for _ in 0..skip {
            let skipped = index.search(&query, &options);
            let skipped = skipped.map_err(|err| PimdirPimError::store(err, SEARCHING))?;

            let Some(next) = skipped.next else {
                return Ok(PimdirItemPage {
                    hits: Vec::new(),
                    next: None,
                    coverage: skipped.coverage,
                    errors: Vec::new(),
                });
            };

            options.after = Some(next);
        }

        let answer = index.search(&query, &options);
        let answer = answer.map_err(|err| PimdirPimError::store(err, SEARCHING))?;
        let mut hits = Vec::with_capacity(answer.hits.len());
        let mut errors = Vec::new();

        for hit in answer.hits {
            let id = hit.seq.to_string();

            match self.item_hit(domain, &index, hit, collection, settle) {
                Ok(hit) => hits.push(hit),
                Err(err) => errors.push(item_error(domain, id, err)),
            }
        }

        Ok(PimdirItemPage {
            hits,
            next: answer.next,
            coverage: answer.coverage,
            errors,
        })
    }

    /// How many items of `domain` `query` matches, in `collection` or in
    /// every one of the account, its dates read against `clock`.
    pub fn count_matches(
        &self,
        domain: PimdirItemDomain,
        query: PimdirQuery,
        collection: Option<&str>,
        clock: &PimdirSearchClock,
    ) -> Result<PimdirSearchCountOutput> {
        let query = self.scoped(domain, query, collection)?;
        let count = self.index()?.count(&query, clock);
        count.map_err(|err| PimdirPimError::store(err, "Count in the pimdir index"))
    }

    /// The zone the index reads floating times in (SEARCH §7), another
    /// than the one a search reads its days in shifting them.
    pub fn floating_zone(&self) -> Result<String> {
        let zone = self.index()?.floating_zone();
        zone.map_err(|err| PimdirPimError::store(err, "Read the zone of the pimdir index"))
    }

    /// Opens the store's search index for queries alone: never created,
    /// rebuilt nor refreshed.
    fn index(&self) -> Result<PimdirIndex> {
        PimdirIndex::open_query(&self.root).map_err(|err| {
            let root = self.root.display();
            PimdirPimError::store(err, format!("Open the pimdir search index of `{root}`"))
        })
    }

    /// `query` over the items of `domain` in its account, in `collection`
    /// alone when named, which the account has to hold.
    fn scoped(
        &self,
        domain: PimdirItemDomain,
        query: PimdirQuery,
        collection: Option<&str>,
    ) -> Result<PimdirQuery> {
        if let Some(collection) = collection {
            self.check_collection(domain, collection)?;
        }

        let kind = match domain {
            PimdirItemDomain::Contact => PimdirQueryKind::Contact,
            PimdirItemDomain::Calendar => PimdirQueryKind::Event,
        };
        let account = self.account(domain.into())?;
        Ok(query.scoped(Some(kind), account.as_deref(), collection))
    }

    /// The item of `hit`, read through the index's own reader, the queue
    /// not folded in, from `collection` when it holds one, else from the
    /// first that does.
    ///
    /// An item gone since the index read it keeps the title it was
    /// indexed under, a calendar item its calendar no longer. A calendar
    /// item states its version even when its blob is gone.
    fn item_hit(
        &self,
        domain: PimdirItemDomain,
        index: &PimdirIndex,
        hit: PimdirSearchHit,
        collection: Option<&str>,
        settle: fn(PimItem, &str) -> Result<PimItem>,
    ) -> Result<PimdirItemHit> {
        let mut placements = hit.placements.iter();
        let named = placements.find(|held| Some(held.collection.as_str()) == collection);

        let Some(placement) = named.or(hit.placements.first()) else {
            return Err(PimdirPimError::Refused(match domain {
                PimdirItemDomain::Contact => {
                    String::from("The search index holds the card in no address book")
                }
                PimdirItemDomain::Calendar => {
                    format!("Item `{}` has no calendar in the search index", hit.seq)
                }
            }));
        };

        let collection = placement.collection.as_str();
        let stored = index.reader().get_item(collection, hit.seq);
        let stored = stored.map_err(|err| match domain {
            PimdirItemDomain::Contact => {
                PimdirPimError::store(err, "Cannot read the card from the store")
            }
            PimdirItemDomain::Calendar => {
                PimdirPimError::store(err, "Read the pimdir store").context(reading(hit.seq))
            }
        })?;

        let item = match stored {
            Some(stored) => {
                let contents = self.contents(&stored).map_err(|err| match domain {
                    PimdirItemDomain::Contact => unlisted(domain, collection, &stored, err),
                    PimdirItemDomain::Calendar => {
                        PimdirPimError::Blob(err).context(reading(hit.seq))
                    }
                })?;
                let version = stored.object.clone().map(|hash| hash.0);
                let mut item = item_of(collection, stored, contents);
                if domain == PimdirItemDomain::Calendar {
                    item.etag = version;
                }
                item
            }
            None => PimItem {
                id: hit.seq.to_string(),
                collection: match domain {
                    PimdirItemDomain::Contact => collection.to_string(),
                    PimdirItemDomain::Calendar => String::new(),
                },
                etag: None,
                contents: None,
                summary: Some(titled_summary(domain, &hit.title)),
            },
        };

        let item = settle(item, &hit.title)?;

        Ok(PimdirItemHit {
            item,
            matched: hit.matched,
            snippet: hit.snippet,
        })
    }
}

/// The step of a read of the calendar item `seq` that failed.
fn reading(seq: i64) -> String {
    format!("Read item `{seq}`")
}

/// The summary of an item known by its title alone.
pub(crate) fn titled_summary(domain: PimdirItemDomain, title: &str) -> PimItemSummary {
    match domain {
        PimdirItemDomain::Contact => PimItemSummary::Card(PimCardSummary {
            full_name: title.to_string(),
            ..Default::default()
        }),
        PimdirItemDomain::Calendar => PimItemSummary::Event(Box::new(PimEventSummary {
            summary: title.to_string(),
            ..Default::default()
        })),
    }
}

#[cfg(all(test, feature = "indexer"))]
mod tests {
    use alloc::vec;

    use crate::{
        client::{
            PimdirStore,
            pim::{CALENDAR_KIND, CARD_KIND, PimdirPimConfig},
            search::PimdirSearchPlacement,
        },
        placement::{PimdirFlags, PimdirLevel, PimdirLinkId},
    };

    use super::*;

    /// A hit read after its item left the store keeps its title, a calendar
    /// item no calendar.
    #[test]
    fn a_hit_gone_from_the_store_keeps_its_title() {
        let dir = tempfile::tempdir().unwrap();
        let store = PimdirStore::open(dir.path()).unwrap();
        let store = store.for_source("dav").unwrap();
        store.ensure_collection("cal", CALENDAR_KIND).unwrap();
        store.ensure_collection("book", CARD_KIND).unwrap();
        drop(store);

        let index = PimdirIndex::open(dir.path()).unwrap();
        let session = PimdirPimSession::open(&PimdirPimConfig {
            root: dir.path().to_path_buf(),
            account: None,
            producer: "test".into(),
            outbox: None,
            copy: false,
        });
        let session = session.unwrap();

        let gone = |domain, collection: &str| {
            let hit = PimdirSearchHit {
                account: None,
                seq: 9,
                kind: String::new(),
                title: "Gone".into(),
                sort_key: String::new(),
                placements: vec![PimdirSearchPlacement {
                    collection: collection.into(),
                    link_id: PimdirLinkId::from("gone"),
                    flags: PimdirFlags::default(),
                    object: None,
                    level: PimdirLevel::Meta,
                    sort_key: String::new(),
                }],
                matched: None,
                snippet: None,
            };
            let hit = session.item_hit(domain, &index, hit, None, |item, _| Ok(item));
            hit.unwrap().item
        };

        for (domain, held, shown) in [
            (PimdirItemDomain::Calendar, "cal", ""),
            (PimdirItemDomain::Contact, "book", "book"),
        ] {
            let item = gone(domain, held);
            assert_eq!((item.id.as_str(), item.collection.as_str()), ("9", shown));
            assert_eq!(item.summary, Some(titled_summary(domain, "Gone")));
            assert_eq!(item.contents, None);
        }
    }
}
