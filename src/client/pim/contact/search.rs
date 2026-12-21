//! # Card search of the PIM backend
//!
//! The cards the store's index matches, over the shared
//! [`item::search`](crate::client::pim::item::search) paging.

use alloc::{boxed::Box, string::String};

use io_free::io::Io;
use io_pim::{
    capability::{
        PimCapability as C,
        PimSupport::{self, Full},
    },
    collection::{PimItem, PimItemHits},
    contact::{PimCardSearch, PimCardSearchParams, PimCardSearchSort},
    error as pim,
};
use vcard::tree::cst::VcardCst;

use crate::{
    client::{
        PimdirError,
        pim::{
            PimdirItemDomain::Contact, PimdirPimConfig, PimdirPimError, PimdirPimSession, Result,
            item::search::PimdirItemPage,
        },
        search::{PimdirSearchClock, PimdirSearchOptions},
    },
    search::{
        plan::{PimdirSearchCursor, PimdirSearchSort},
        query::PimdirQuery,
    },
};

/// The rows of the card search.
pub(crate) const CAPABILITIES: &[(C, PimSupport)] =
    &[(C::CardSearch, Full), (C::CardSearchSort, Full)];

impl PimdirPimSession {
    /// The page of the cards `query` matches, in `addressbook` or in every
    /// one of the account, past the first `skip` pages.
    ///
    /// A card the store cannot read, or whose body reads as no vCard, is an
    /// error alone.
    pub fn search_cards(
        &self,
        query: PimdirQuery,
        addressbook: Option<&str>,
        options: &PimdirSearchOptions,
        skip: usize,
    ) -> Result<PimdirItemPage> {
        self.search_items(Contact, query, addressbook, options, skip, settle)
    }
}

impl<V> PimCardSearch<V> for PimdirPimConfig {
    /// The page of the cards the query matches, read as pimdir SEARCH §8.
    ///
    /// The page after a token starts at the place it names, so a card
    /// arriving or leaving in between neither repeats nor hides another; a
    /// numbered one is walked to through the same places.
    async fn card_search(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimCardSearchParams<'_>,
    ) -> pim::Result<PimItemHits> {
        let search = &params.search;
        let query = PimdirQuery::parse(search.query);
        let query = query.map_err(|err| PimdirPimError::Store(PimdirError::Query(err)))?;

        let mut options = PimdirSearchOptions {
            sort: match params.sort {
                PimCardSearchSort::Title => PimdirSearchSort::Title,
                PimCardSearchSort::Relevance => PimdirSearchSort::Relevance,
            },
            limit: search.size.unwrap_or(usize::MAX),
            after: None,
            clock: PimdirSearchClock::default(),
        };

        let page = match search.token {
            Some(token) => {
                let cursor = PimdirSearchCursor::from_token(token);
                let invalid = || PimdirPimError::PageTokenInvalid(String::from(token));
                options.after = Some(cursor.ok_or_else(invalid)?);
                None
            }
            None => Some(search.page.max(1)),
        };

        let skip = page.unwrap_or(1) - 1;
        let found = session.search_cards(query, search.collection, &options, skip)?;

        Ok(PimItemHits {
            items: found.hits.into_iter().map(|hit| hit.item).collect(),
            page,
            next: found.next.as_ref().map(PimdirSearchCursor::token),
            complete: found.coverage.is_complete(),
            errors: found.errors,
        })
    }
}

/// The card as it was read, refused when its body reads as no vCard.
fn settle(item: PimItem, _title: &str) -> Result<PimItem> {
    if let Some(contents) = &item.contents {
        check_card(contents)?;
    }

    Ok(item)
}

/// Fails unless `contents` read as a vCard: UTF-8, parsed, and opening on
/// `BEGIN:VCARD`, the parser reading any `name: value` text as lines.
fn check_card(contents: &[u8]) -> Result<()> {
    if let Err(err) = str::from_utf8(contents) {
        return Err(PimdirPimError::ItemUnreadable {
            domain: Contact,
            text: String::from("Cannot read the card body as UTF-8"),
            cause: Box::new(err),
        });
    }

    let cause = match VcardCst::parse(contents) {
        Ok(card) if card.begin.is_some() => return Ok(()),
        Ok(_) => "No BEGIN:VCARD".into(),
        Err(err) => Box::new(err).into(),
    };

    Err(PimdirPimError::ItemUnreadable {
        domain: Contact,
        text: String::from("Cannot parse the card body as a vCard"),
        cause,
    })
}
