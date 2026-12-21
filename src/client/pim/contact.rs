//! # Contact half of the PIM backend
//!
//! The address books and cards of a store as io-pim's contact capabilities
//! serve them, over the shared [`item`](crate::client::pim::item)
//! operations. An address book is its collection id verbatim; a card is
//! named by its public `seq`, and a card just queued by its link id.
//!
//! An address book is the sync engine's to declare (STORAGE §8): creating,
//! updating or deleting one is refused.

#[cfg(feature = "search")]
#[cfg_attr(docsrs, doc(cfg(feature = "search")))]
pub mod search;

use alloc::string::String;

use io_free::io::Io;
use io_pim::{
    capability::{
        PimCapability as C,
        PimSupport::{self, Full, None as Not, Partial},
    },
    collection::{
        PimCollectionCreateParams, PimCollectionCreated, PimCollectionDeleteParams,
        PimCollectionDeleted, PimCollectionListParams, PimCollectionUpdateParams,
        PimCollectionUpdated, PimCollections, PimItemAddParams, PimItemAdded, PimItemDeleteParams,
        PimItemDeleted, PimItemGetParams, PimItemListParams, PimItemRead, PimItemUpdateParams,
        PimItemUpdated, PimItems,
    },
    contact::{
        PimAddressbookCreate, PimAddressbookDelete, PimAddressbookList, PimAddressbookUpdate,
        PimCardAdd, PimCardDelete, PimCardGet, PimCardList, PimCardUpdate,
    },
    error as pim,
};

use crate::{
    client::pim::{PimdirItemDomain::Contact, PimdirPimConfig, PimdirPimError, PimdirPimSession},
    summary::contact,
};

/// Why an address book is not written.
const SYNCED: &str = "the sync writes it: change it on the server";

/// What a queued write leaves to the store.
const QUEUED: &str = "queued to sync, refused now if a source lacks it";

/// The rows of the contact capabilities, the search apart.
pub(crate) const CAPABILITIES: &[(C, PimSupport)] = &[
    (C::AddressbookList, Full),
    (C::AddressbookCreate, Not(SYNCED)),
    (C::AddressbookCreateId, Not(SYNCED)),
    (C::AddressbookUpdate, Not(SYNCED)),
    (C::AddressbookDelete, Not(SYNCED)),
    (C::AddressbookUpdateDescription, Not(SYNCED)),
    (C::AddressbookUpdateColor, Not(SYNCED)),
    (C::CardList, Full),
    (C::CardRead, Full),
    (C::CardAdd, Partial(QUEUED)),
    (C::CardUpdate, Partial(QUEUED)),
    (C::CardDelete, Partial(QUEUED)),
    (C::CardUpdateIfMatch, Full),
    (C::CardDeleteIfMatch, Full),
];

impl<V> PimAddressbookList<V> for PimdirPimConfig {
    /// The address books of the account, sorted by name.
    async fn addressbook_list(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        _params: &PimCollectionListParams,
    ) -> pim::Result<PimCollections> {
        let collections = session.list_item_collections(Contact)?;
        Ok(PimCollections { collections })
    }
}

impl<V> PimAddressbookCreate<V> for PimdirPimConfig {
    /// Refuses the creation: a duplicate when the store holds an address
    /// book of the id asked, else of the name.
    async fn addressbook_create(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimCollectionCreateParams<'_>,
    ) -> pim::Result<PimCollectionCreated> {
        session.check_new_collection(Contact, params.id.unwrap_or(params.name))?;

        Err(PimdirPimError::Unserved(String::from(
            "The pimdir backend cannot create an addressbook: the collection row is the sync's \
             to write. Create it on the server and sync",
        )))?
    }
}

impl<V> PimAddressbookUpdate<V> for PimdirPimConfig {
    /// Refuses the update.
    async fn addressbook_update(
        &self,
        _io: Io<V>,
        _session: &mut PimdirPimSession,
        _params: &PimCollectionUpdateParams<'_>,
    ) -> pim::Result<PimCollectionUpdated> {
        Err(PimdirPimError::Unserved(String::from(
            "The pimdir backend cannot update an addressbook: its name, description and color \
             come from the server through a sync. Rename it there and sync",
        )))?
    }
}

impl<V> PimAddressbookDelete<V> for PimdirPimConfig {
    /// Refuses the deletion.
    async fn addressbook_delete(
        &self,
        _io: Io<V>,
        _session: &mut PimdirPimSession,
        _params: &PimCollectionDeleteParams<'_>,
    ) -> pim::Result<PimCollectionDeleted> {
        Err(PimdirPimError::Unserved(String::from(
            "The pimdir backend cannot delete an addressbook; delete it on the server and sync",
        )))?
    }
}

impl<V> PimCardList<V> for PimdirPimConfig {
    /// The page of the cards of the address book, by display name.
    async fn card_list(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimItemListParams<'_>,
    ) -> pim::Result<PimItems> {
        Ok(session.list_items(Contact, params.collection, params.skip, params.take)?)
    }
}

impl<V> PimCardGet<V> for PimdirPimConfig {
    /// Reads the card off its blob.
    async fn card_get(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimItemGetParams<'_>,
    ) -> pim::Result<PimItemRead> {
        let item = session.get_item(Contact, params.collection, params.id)?;
        let notes = Default::default();
        Ok(PimItemRead { item, notes })
    }
}

impl<V> PimCardAdd<V> for PimdirPimConfig {
    /// Stages the card for the next sync, giving its link id: its `UID`,
    /// else the `hash:` key of its body.
    async fn card_add(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimItemAddParams<'_>,
    ) -> pim::Result<PimItemAdded> {
        let link_id = contact::derive(params.contents).link_id;
        Ok(session.add_item(Contact, params.collection, params.contents, link_id)?)
    }
}

impl<V> PimCardUpdate<V> for PimdirPimConfig {
    /// Stages the new body of the card for the next sync.
    async fn card_update(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimItemUpdateParams<'_>,
    ) -> pim::Result<PimItemUpdated> {
        Ok(session.update_item(
            Contact,
            params.collection,
            params.id,
            params.contents,
            params.if_match,
        )?)
    }
}

impl<V> PimCardDelete<V> for PimdirPimConfig {
    /// Stages the removal of the card for the next sync.
    async fn card_delete(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimItemDeleteParams<'_>,
    ) -> pim::Result<PimItemDeleted> {
        Ok(session.delete_item(Contact, params.collection, params.id, params.if_match)?)
    }
}
