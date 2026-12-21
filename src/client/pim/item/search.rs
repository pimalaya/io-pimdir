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
            item::item_error,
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
    /// `options`, `check` telling whether a body reads.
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
        check: fn(&[u8]) -> Result<()>,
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

            match self.item_hit(domain, &index, hit, collection, check) {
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
    /// indexed under.
    fn item_hit(
        &self,
        domain: PimdirItemDomain,
        index: &PimdirIndex,
        hit: PimdirSearchHit,
        collection: Option<&str>,
        check: fn(&[u8]) -> Result<()>,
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

        let stored = index.reader().get_item(&placement.collection, hit.seq);
        let stored = stored.map_err(|err| {
            let noun = domain.item();
            PimdirPimError::store(err, format!("Cannot read the {noun} from the store"))
        })?;

        let item = match stored {
            Some(stored) => self.stored_item(domain, &placement.collection, stored)?,
            None => PimItem {
                id: hit.seq.to_string(),
                collection: placement.collection.clone(),
                etag: None,
                contents: None,
                summary: Some(titled_summary(domain, hit.title)),
            },
        };

        if let Some(contents) = &item.contents {
            check(contents)?;
        }

        Ok(PimdirItemHit {
            item,
            matched: hit.matched,
            snippet: hit.snippet,
        })
    }
}

/// The summary of an item known by its title alone.
fn titled_summary(domain: PimdirItemDomain, title: String) -> PimItemSummary {
    match domain {
        PimdirItemDomain::Contact => PimItemSummary::Card(PimCardSummary {
            full_name: title,
            ..Default::default()
        }),
        PimdirItemDomain::Calendar => PimItemSummary::Event(Box::new(PimEventSummary {
            summary: title,
            ..Default::default()
        })),
    }
}
