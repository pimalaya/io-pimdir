//! # Event search of the PIM backend
//!
//! The events the store's index matches, over the shared
//! [`item::search`](crate::client::pim::item::search) paging.

use alloc::string::String;

use io_free::io::Io;
use io_pim::{
    calendar::{PimComponentKind, PimEventSearch, PimEventSearchParams, PimEventSearchSort},
    capability::{
        PimCapability as C,
        PimSupport::{self, Full},
    },
    collection::{PimItem, PimItemHits},
    error as pim,
};

use ical::tree::cst::IcalCst;

use crate::{
    client::{
        PimdirError,
        pim::{
            PimdirItemDomain::Calendar,
            PimdirPimConfig, PimdirPimError, PimdirPimSession, Result,
            calendar::component_kind,
            item::search::{PimdirItemPage, titled_summary},
        },
        search::{PimdirSearchClock, PimdirSearchOptions},
    },
    search::{
        plan::{PimdirSearchCursor, PimdirSearchSort},
        query::PimdirQuery,
    },
};

/// The row of the event search.
pub(crate) const CAPABILITIES: &[(C, PimSupport)] = &[(C::EventSearch, Full)];

impl PimdirPimSession {
    /// The page of the events `query` matches, in `calendar` or in every one
    /// of the account, past the first `skip` pages.
    ///
    /// An event the store cannot read is an error alone. One the store
    /// keeps nothing of but the title it is indexed under, dropped or
    /// become another kind since, has that title and no calendar.
    pub fn search_events(
        &self,
        query: PimdirQuery,
        calendar: Option<&str>,
        options: &PimdirSearchOptions,
        skip: usize,
    ) -> Result<PimdirItemPage> {
        self.search_items(Calendar, query, calendar, options, skip, settle)
    }
}

impl<V> PimEventSearch<V> for PimdirPimConfig {
    /// The page of the events the query matches, read as pimdir SEARCH §8,
    /// its days in the zone asked.
    ///
    /// The page after a token starts at the place it names, so an event
    /// arriving or leaving in between neither repeats nor hides another; a
    /// numbered one is walked to through the same places.
    async fn event_search(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimEventSearchParams<'_>,
    ) -> pim::Result<PimItemHits> {
        let search = &params.search;
        let query = PimdirQuery::parse(search.query);
        let query = query.map_err(|err| PimdirPimError::Store(PimdirError::Query(err)))?;

        match search.collection {
            Some(calendar) => session.check_collection(Calendar, calendar)?,
            None => {
                session.account(Calendar.into())?;
            }
        }

        let mut options = PimdirSearchOptions {
            sort: match params.sort {
                PimEventSearchSort::NewestFirst => PimdirSearchSort::NewestFirst,
                PimEventSearchSort::OldestFirst => PimdirSearchSort::OldestFirst,
                PimEventSearchSort::Title => PimdirSearchSort::Title,
                PimEventSearchSort::Relevance => PimdirSearchSort::Relevance,
            },
            limit: search.size.unwrap_or(usize::MAX),
            after: None,
            clock: PimdirSearchClock {
                now: None,
                zone: params.zone.map(String::from),
            },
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
        let found = session.search_events(query, search.collection, &options, skip)?;

        Ok(PimItemHits {
            items: found.hits.into_iter().map(|hit| hit.item).collect(),
            page,
            next: found.next.as_ref().map(PimdirSearchCursor::token),
            complete: found.coverage.is_complete(),
            errors: found.errors,
        })
    }
}

/// The event as it was read, with its `title` when the store keeps no
/// summary of an event for it, and no calendar when its body holds none.
fn settle(mut item: PimItem, title: &str) -> Result<PimItem> {
    if item.summary.is_some() {
        return Ok(item);
    }

    item.summary = Some(titled_summary(Calendar, title));
    if !item.contents.as_deref().is_some_and(holds_event) {
        item.collection.clear();
    }

    Ok(item)
}

/// Whether `contents` parse and hold an event.
fn holds_event(contents: &[u8]) -> bool {
    let Ok(cst) = IcalCst::parse(contents) else {
        return false;
    };
    let components = cst.decode().components;

    components
        .iter()
        .any(|held| component_kind(&held.name) == Some(PimComponentKind::Event))
}

#[cfg(test)]
mod tests {
    use alloc::format;

    use super::*;

    /// An event known by its title alone keeps its calendar when its body
    /// holds one still, and has none when it holds another kind or nothing.
    #[test]
    fn an_event_the_store_says_nothing_of_has_its_title() {
        let body = |kind: &str| {
            let body =
                format!("BEGIN:VCALENDAR\r\nBEGIN:{kind}\r\nEND:{kind}\r\nEND:VCALENDAR\r\n");
            Some(body.into_bytes())
        };

        for (contents, shown) in [
            (body("VEVENT"), "cal"),
            (body("VTODO"), ""),
            (Some(b"no calendar".to_vec()), ""),
            (None, ""),
        ] {
            let item = PimItem {
                collection: "cal".into(),
                contents,
                ..Default::default()
            };
            let item = settle(item, "Standup").unwrap();
            assert_eq!(item.collection, shown);
            assert_eq!(item.summary, Some(titled_summary(Calendar, "Standup")));
        }
    }
}
