//! # Coroutine contract
//!
//! What the engine asks and of whom. Every verb is an `async fn` over
//! [io-free](io_free), taking an [`Io`] token over any vocabulary holding
//! the requests it asks, one per effect, at the level of the trade.
//!
//! The requests sit on two seams, each with its slot, its bound and its
//! vocabulary, so a host serves one and leaves the other to someone else:
//! the store's ([`PimdirStoreIo`]: load, lookup, verify, write) and the
//! remote's ([`PimdirRemoteIo`]: enumerate, fetch, push).
//! [`PimdirEngine`] embeds both, for a host pumping a verb by hand;
//! `crate::client` is one.
//!
//! An output carries no failure of the host: one that cannot answer drops
//! the verb and returns its own error. What landed stays, and nothing is
//! written on the way out.

use core::{error, fmt};

use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};

use io_free::{
    io::Io,
    slot::Route,
    vocab,
    vocab::{Request, Yields},
};

use crate::{
    change::{PimdirChange, PimdirWriteOp},
    collection::PimdirCollectionId,
    load::{PimdirLoadSelection, PimdirLoaded},
    object::{PimdirHash, PimdirHeldObject},
    placement::{PimdirHandle, PimdirLinkId},
    remote::{PimdirEnumerate, PimdirEnumerated, PimdirFetchedItem, PimdirPushResult, PimdirTier},
};

/// A listing the engine refuses.
///
/// The only way a sync or a rekey fails, nothing else either does going
/// wrong inside the engine: the connector answered what the listing asked
/// for may not hold. Nothing of the refused answer is written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PimdirListingError {
    /// A cursor, a position or a head refused that the listing never
    /// carried.
    Unexpected,
    /// A page the run can neither resume from nor close on (SYNC §4): a
    /// round page neither last nor carrying a cursor, which read as the
    /// last would find absent every member the round has not listed yet,
    /// or a delta page not the last, whose checkpoint would claim what the
    /// pages it says follow list.
    Unresumable,
    /// A page answering a rekey's round that is not a round's (SYNC §8):
    /// a rebuild drops every old placement its listing does not name, so
    /// only a whole round may answer it.
    Incomplete,
}

impl fmt::Display for PimdirListingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unexpected => write!(f, "Pimdir coroutine failed: unexpected arg"),
            Self::Unresumable => write!(
                f,
                "Pimdir coroutine failed: a page neither last nor resumable"
            ),
            Self::Incomplete => write!(
                f,
                "Pimdir coroutine failed: a rekey answered by a listing that is not a round"
            ),
        }
    }
}

impl error::Error for PimdirListingError {}

/// What a write recorded beyond the ops it was handed (SYNC §9): the
/// cross-source merge is the storage's, so the verb learns its verdict
/// here and reports it once the write committed (SYNC §5). A storage
/// recording nothing beyond the ops answers the default.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PimdirWritten {
    /// The handles whose upsert the write recorded as a divergence on the
    /// shared item, under whatever policy: the body it carried, or the one
    /// it pulled, did not become the item's.
    pub conflicted: Vec<PimdirHandle>,
    /// The bodies a policy did not adopt, each kept as a retained item:
    /// the handle whose write settled it and the retained item's key.
    pub overruled: Vec<(PimdirHandle, PimdirLinkId)>,
    /// The handles whose upsert's body became the item's over the one it
    /// held, which a policy kept (SYNC §9): a pull the verb reports, a
    /// join's included.
    pub adopted: Vec<PimdirHandle>,
    /// The handles whose upsert's body a policy kept apart, the item
    /// keeping its own (SYNC §9): no pull to report.
    pub refused: Vec<PimdirHandle>,
}

/// The slot of the store's requests.
pub enum PimdirStoreSlot {}

/// The slot of the remote's requests.
pub enum PimdirRemoteSlot {}

/// Loads a collection from the store.
pub enum PimdirCollectionLoad {}

/// What a [`PimdirCollectionLoad`] reads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirCollectionLoadParams {
    /// The collection to read.
    pub collection: PimdirCollectionId,
    /// Which of its placements are needed.
    pub selection: PimdirLoadSelection,
}

impl Request for PimdirCollectionLoad {
    type Params = PimdirCollectionLoadParams;
    type Output<'a> = PimdirLoaded;
}

impl Route for PimdirCollectionLoad {
    type Slot = PimdirStoreSlot;
}

/// Resolves stored objects by link id, the dedup check skipping the
/// download of a body another collection already holds.
///
/// Answered, for each link id found, by every row of the account holding
/// a body under it, with the body, its size and the `subject`, `date` and
/// `sender` the row states, the witnesses a link needs (SYNC §6): the verb
/// adopts a body only from a holder that agrees with its placement.
pub enum PimdirObjectLookup {}

impl Request for PimdirObjectLookup {
    type Params = Vec<PimdirLinkId>;
    type Output<'a> = BTreeMap<PimdirLinkId, Vec<PimdirHeldObject>>;
}

impl Route for PimdirObjectLookup {
    type Slot = PimdirStoreSlot;
}

/// Reads each body whole and checks it against its name (STORAGE §7),
/// answered by those that read whole and hash to it, a missing or corrupt
/// one left out.
///
/// A sync asks it for every body a push chunk uploads, so a body that
/// fails is never pushed (SYNC §5), and a `Full` upgrade for the bodies
/// its placements hold, so one that fails is fetched again (SYNC §6).
pub enum PimdirBodyVerify {}

impl Request for PimdirBodyVerify {
    type Params = Vec<PimdirHash>;
    type Output<'a> = BTreeSet<PimdirHash>;
}

impl Route for PimdirBodyVerify {
    type Slot = PimdirStoreSlot;
}

/// Applies the writes atomically, in order.
pub enum PimdirBatchWrite {}

impl Request for PimdirBatchWrite {
    type Params = Vec<PimdirWriteOp>;
    type Output<'a> = PimdirWritten;
}

impl Route for PimdirBatchWrite {
    type Slot = PimdirStoreSlot;
}

/// Lists one page of a remote collection.
pub enum PimdirCollectionEnumerate {}

/// What a [`PimdirCollectionEnumerate`] lists.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirCollectionEnumerateParams {
    /// The collection to enumerate.
    pub collection: PimdirCollectionId,
    /// What to list: a delta, a head or a round, and the scope.
    pub request: PimdirEnumerate,
}

impl Request for PimdirCollectionEnumerate {
    type Params = PimdirCollectionEnumerateParams;
    type Output<'a> = PimdirEnumerated;
}

impl Route for PimdirCollectionEnumerate {
    type Slot = PimdirRemoteSlot;
}

/// Fetches members of a remote collection, answered keyed by handle.
pub enum PimdirItemFetch {}

/// What a [`PimdirItemFetch`] reads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirItemFetchParams {
    /// The owning collection.
    pub collection: PimdirCollectionId,
    /// The handles to fetch.
    pub handles: Vec<PimdirHandle>,
    /// The detail tier.
    pub tier: PimdirTier,
}

impl Request for PimdirItemFetch {
    type Params = PimdirItemFetchParams;
    type Output<'a> = Vec<PimdirFetchedItem>;
}

impl Route for PimdirItemFetch {
    type Slot = PimdirRemoteSlot;
}

/// Pushes changes to a remote collection, answered by an outcome each.
pub enum PimdirChangePush {}

/// What a [`PimdirChangePush`] sends.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirChangePushParams {
    /// The owning collection.
    pub collection: PimdirCollectionId,
    /// The changes to push.
    pub changes: Vec<PimdirChange>,
}

impl Request for PimdirChangePush {
    type Params = PimdirChangePushParams;
    type Output<'a> = Vec<PimdirPushResult>;
}

impl Route for PimdirChangePush {
    type Slot = PimdirRemoteSlot;
}

vocab! {
    PimdirStoreSeam, PimdirStoreYield, PimdirStoreOutput {
        Load(PimdirCollectionLoad),
        Lookup(PimdirObjectLookup),
        Verify(PimdirBodyVerify),
        Write(PimdirBatchWrite),
    }
}

vocab! {
    PimdirRemoteSeam, PimdirRemoteYield, PimdirRemoteOutput {
        Enumerate(PimdirCollectionEnumerate),
        Fetch(PimdirItemFetch),
        Push(PimdirChangePush),
    }
}

/// The `PimdirStoreSeam` group of
/// requests, for a vocabulary entry.
///
/// Embedded by an entry written `Store(group io_pimdir::pimdir_store_group)`.
#[macro_export]
macro_rules! pimdir_store_group {
    (@yield) => { $crate::coroutine::PimdirStoreYield };
    (@output $a:lifetime) => { $crate::coroutine::PimdirStoreOutput<$a> };
    (@embed $io:tt, $($args:tt)*) => {
        $io::vocab!(@embed $crate::coroutine::PimdirStoreSeam, [
            $crate::coroutine::PimdirCollectionLoad,
            $crate::coroutine::PimdirObjectLookup,
            $crate::coroutine::PimdirBodyVerify,
            $crate::coroutine::PimdirBatchWrite,
        ], $($args)*);
    };
}

/// The `PimdirRemoteSeam` group of
/// requests, for a vocabulary entry.
///
/// Embedded by an entry written
/// `Remote(group io_pimdir::pimdir_remote_group)`.
#[macro_export]
macro_rules! pimdir_remote_group {
    (@yield) => { $crate::coroutine::PimdirRemoteYield };
    (@output $a:lifetime) => { $crate::coroutine::PimdirRemoteOutput<$a> };
    (@embed $io:tt, $($args:tt)*) => {
        $io::vocab!(@embed $crate::coroutine::PimdirRemoteSeam, [
            $crate::coroutine::PimdirCollectionEnumerate,
            $crate::coroutine::PimdirItemFetch,
            $crate::coroutine::PimdirChangePush,
        ], $($args)*);
    };
}

vocab! {
    PimdirEngine, PimdirEngineYield, PimdirEngineOutput {
        Store(group crate::pimdir_store_group),
        Remote(group crate::pimdir_remote_group),
    }
}

/// What a verb asks of the store.
pub trait PimdirStoreIo:
    Yields<PimdirCollectionLoad>
    + Yields<PimdirObjectLookup>
    + Yields<PimdirBodyVerify>
    + Yields<PimdirBatchWrite>
{
}

impl<V> PimdirStoreIo for V where
    V: Yields<PimdirCollectionLoad>
        + Yields<PimdirObjectLookup>
        + Yields<PimdirBodyVerify>
        + Yields<PimdirBatchWrite>
{
}

/// What a verb asks of the remote.
pub trait PimdirRemoteIo:
    Yields<PimdirCollectionEnumerate> + Yields<PimdirItemFetch> + Yields<PimdirChangePush>
{
}

impl<V> PimdirRemoteIo for V where
    V: Yields<PimdirCollectionEnumerate> + Yields<PimdirItemFetch> + Yields<PimdirChangePush>
{
}

/// Asks a [`PimdirCollectionLoad`].
pub(crate) async fn collection_load<V: PimdirStoreIo>(
    io: Io<V>,
    collection: &PimdirCollectionId,
    selection: PimdirLoadSelection,
) -> PimdirLoaded {
    let collection = collection.clone();
    let params = PimdirCollectionLoadParams {
        collection,
        selection,
    };
    io.r#yield::<PimdirCollectionLoad, _, _>(params, |loaded| loaded)
        .await
}

/// Asks a [`PimdirObjectLookup`].
pub(crate) async fn object_lookup<V: PimdirStoreIo>(
    io: Io<V>,
    links: Vec<PimdirLinkId>,
) -> BTreeMap<PimdirLinkId, Vec<PimdirHeldObject>> {
    io.r#yield::<PimdirObjectLookup, _, _>(links, |held| held)
        .await
}

/// Asks a [`PimdirBodyVerify`].
pub(crate) async fn body_verify<V: PimdirStoreIo>(
    io: Io<V>,
    hashes: Vec<PimdirHash>,
) -> BTreeSet<PimdirHash> {
    io.r#yield::<PimdirBodyVerify, _, _>(hashes, |sound| sound)
        .await
}

/// Asks a [`PimdirBatchWrite`].
pub(crate) async fn batch_write<V: PimdirStoreIo>(
    io: Io<V>,
    ops: Vec<PimdirWriteOp>,
) -> PimdirWritten {
    io.r#yield::<PimdirBatchWrite, _, _>(ops, |written| written)
        .await
}

/// Asks a [`PimdirCollectionEnumerate`].
pub(crate) async fn collection_enumerate<V: PimdirRemoteIo>(
    io: Io<V>,
    collection: &PimdirCollectionId,
    request: PimdirEnumerate,
) -> PimdirEnumerated {
    let collection = collection.clone();
    let params = PimdirCollectionEnumerateParams {
        collection,
        request,
    };
    io.r#yield::<PimdirCollectionEnumerate, _, _>(params, |listed| listed)
        .await
}

/// Asks a [`PimdirItemFetch`].
pub(crate) async fn item_fetch<V: PimdirRemoteIo>(
    io: Io<V>,
    collection: &PimdirCollectionId,
    handles: Vec<PimdirHandle>,
    tier: PimdirTier,
) -> Vec<PimdirFetchedItem> {
    let collection = collection.clone();
    let params = PimdirItemFetchParams {
        collection,
        handles,
        tier,
    };
    io.r#yield::<PimdirItemFetch, _, _>(params, |items| items)
        .await
}

/// Asks a [`PimdirChangePush`].
pub(crate) async fn change_push<V: PimdirRemoteIo>(
    io: Io<V>,
    collection: &PimdirCollectionId,
    changes: Vec<PimdirChange>,
) -> Vec<PimdirPushResult> {
    let collection = collection.clone();
    let params = PimdirChangePushParams {
        collection,
        changes,
    };
    io.r#yield::<PimdirChangePush, _, _>(params, |results| results)
        .await
}

#[cfg(test)]
mod tests {
    use crate::{
        coroutine::*,
        mutate::{PimdirMutateParams, PimdirMutation, pimdir_mutate},
        open::pimdir_open,
        rekey::pimdir_rekey,
        sync::{PimdirSyncOptions, PimdirSyncParams, PimdirSyncReport, pimdir_sync},
        upgrade::{PimdirUpgradeParams, pimdir_upgrade},
    };

    fn sent<T: Send>(_: T) {}

    /// Every verb runs on a thread other than the one building it.
    #[test]
    fn a_verb_is_send() {
        let io = Io::<PimdirEngine>::new();
        let mutation = PimdirMutation::Abandon { handle: "1".into() };
        let sync = PimdirSyncParams::new("inbox", PimdirSyncOptions::default());
        sent(pimdir_open(io, "inbox".into()));
        sent(pimdir_mutate(
            io,
            PimdirMutateParams::new("inbox", mutation),
        ));
        sent(pimdir_upgrade(
            io,
            PimdirUpgradeParams::new("inbox", Vec::new(), PimdirTier::Full),
        ));
        sent(pimdir_rekey(io, "inbox".into(), false));
        sent(pimdir_sync(io, sync, &mut PimdirSyncReport::default()));
    }
}
