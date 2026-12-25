//! # Upgrade coroutine
//!
//! Raises placements of one collection to a higher detail level: a pure
//! pull, never a merge (SYNC §6).
//!
//! At [`PimdirTier::Full`] the link ids are resolved against the object
//! store first, so a body already stored under another collection is
//! linked with no network round-trip: one body backs an item appearing
//! in several collections, which is what the unified view relies on.
//! The bodies the requested placements already hold are verified first,
//! and one missing or failing its name is fetched again (STORAGE §7).
//!
//! A fetch is also what reads an identity, so this is where it settles.
//! A collection holds one link id once, so a second copy of an identity
//! is linked under a key minted from it rather than left unlinked: a
//! source holding two resources holds two items, whatever its protocol.
//! A hint a pending create of the same source holds is that create
//! arriving, relocated or appended by another client, and lands it.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec::Vec,
};

use io_free::io::Io;
use log::{debug, trace};

use crate::{
    change::{PimdirDropReason, PimdirWriteOp},
    collection::PimdirCollectionId,
    coroutine::{
        PimdirRemoteIo, PimdirStoreIo, batch_write, body_verify, collection_load, item_fetch,
        object_lookup,
    },
    load::PimdirLoadSelection,
    object::{PimdirHash, PimdirHeldObject},
    placement::{
        PimdirBase, PimdirHandle, PimdirLevel, PimdirLinkId, PimdirPlacement, PimdirStatus,
    },
    remote::{PimdirFetchedItem, PimdirTier},
    summary::{self, PimdirSummary},
    sync::{PimdirConflictPolicy, PimdirSyncEvent, PimdirSyncOptions, PimdirVerdict},
};

/// What an upgrade did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PimdirUpgradeReport {
    /// Placements raised to the requested level.
    pub upgraded: usize,
    /// Bodies fetched from the remote.
    pub fetched: usize,
    /// Bodies linked from the object store without a fetch.
    pub deduped: usize,
    /// The bodies its write kept that a policy did not adopt, each a
    /// [`PimdirSyncEvent::Overruled`], once the write committed (SYNC §5):
    /// the only event an upgrade reports.
    pub events: Vec<PimdirSyncEvent>,
}

/// How an upgrade settles a divergence whose body it fetches (SYNC §6):
/// by the source's policy, as its sync runs it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PimdirUpgradeOptions {
    /// The source's conflict policy (SYNC §5), `Manual` by default: a
    /// divergence recorded before its server body was read is settled by
    /// it once the upgrade reads that body.
    pub conflict: PimdirConflictPolicy,
    /// Whether the source may push content, its sync's `push` and
    /// `rights.content`: `PreferLocal` settles nothing without, the
    /// divergence staying as `Manual` records it.
    pub push_content: bool,
}

impl Default for PimdirUpgradeOptions {
    fn default() -> Self {
        Self {
            conflict: PimdirConflictPolicy::Manual,
            push_content: true,
        }
    }
}

impl From<&PimdirSyncOptions> for PimdirUpgradeOptions {
    fn from(opts: &PimdirSyncOptions) -> Self {
        Self {
            conflict: opts.conflict,
            push_content: opts.push && opts.rights.content,
        }
    }
}

/// What an upgrade runs on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirUpgradeParams {
    /// The collection upgraded.
    pub collection: PimdirCollectionId,
    /// The handles raised.
    pub handles: Vec<PimdirHandle>,
    /// The tier they are raised to.
    pub tier: PimdirTier,
    /// The source's policy (SYNC §6), which settles a divergence whose
    /// body the upgrade fetches; `Manual` by default.
    pub options: PimdirUpgradeOptions,
}

impl PimdirUpgradeParams {
    /// The params raising `handles` in `collection` to `tier`.
    pub fn new(
        collection: impl Into<PimdirCollectionId>,
        handles: Vec<PimdirHandle>,
        tier: PimdirTier,
    ) -> Self {
        Self {
            collection: collection.into(),
            handles,
            tier,
            options: PimdirUpgradeOptions::default(),
        }
    }
}

/// Raises placements of one collection to a tier (SYNC §6).
///
/// It asks the store for the placements, then for the bodies they hold
/// that a full upgrade would trust unread, then for the bodies it may
/// link; the remote for what is left; the store for the holders of the
/// keys the fetch named, and for the one write. A run with nothing to
/// raise writes nothing; one that fetched writes, be it an empty batch.
pub async fn pimdir_upgrade<V: PimdirStoreIo + PimdirRemoteIo>(
    io: Io<V>,
    params: PimdirUpgradeParams,
) -> PimdirUpgradeReport {
    debug!(
        "upgrade {} handles in {} to {:?}",
        params.handles.len(),
        params.collection.as_str(),
        params.tier,
    );
    let mut run = UpgradeRun::new(params);

    debug!("load target items from storage");
    let selection = PimdirLoadSelection::Handles(run.handles.clone());
    let loaded = collection_load(io, &run.collection, selection).await;
    run.placements = loaded
        .placements
        .into_iter()
        .map(|p| (p.handle.clone(), p))
        .collect();

    run.missing = run.held_bodies();
    if !run.missing.is_empty() {
        debug!("verify {} held bodies", run.missing.len());
        let sound = body_verify(io, run.missing.iter().cloned().collect()).await;
        run.missing.retain(|hash| !sound.contains(hash));
        if !run.missing.is_empty() {
            debug!("fetch {} held bodies again", run.missing.len());
            trace!("missing bodies: {:?}", run.missing);
        }
    }

    let mut pending = run.pending_handles();
    if pending.is_empty() {
        debug!("nothing to upgrade");
        return run.report;
    }

    let links = run.linkable(&pending);
    if !links.is_empty() {
        debug!("look up {} link ids in object store", links.len());
        trace!("link ids: {links:?}");
        let known = object_lookup(io, links).await;
        pending = run.link(pending, &known);
        debug!("linked {} bodies from store", run.report.deduped);
    }

    if !pending.is_empty() {
        debug!("fetch {} items at {:?} tier", pending.len(), run.tier);
        let items = item_fetch(io, &run.collection, pending, run.tier).await;
        trace!("fetched {} items", items.len());

        let fresh = run.fresh(&items);
        if !fresh.is_empty() {
            debug!(
                "check {} fresh link ids against the collection",
                fresh.len()
            );
            let selection = PimdirLoadSelection::Links(fresh);
            let loaded = collection_load(io, &run.collection, selection).await;
            for placement in loaded.placements {
                run.placements
                    .entry(placement.handle.clone())
                    .or_insert(placement);
            }
        }
        run.take_fetched(items);
    }

    debug!("write {} storage ops", run.ops.len());
    let written = batch_write(io, run.ops).await;
    let mut report = run.report;
    for (handle, link_id) in written.overruled {
        report
            .events
            .push(PimdirSyncEvent::Overruled { handle, link_id });
    }
    debug!(
        "upgraded {} items ({} fetched, {} linked from store)",
        report.upgraded, report.fetched, report.deduped,
    );
    report
}

/// The state of one upgrade.
struct UpgradeRun {
    collection: PimdirCollectionId,
    handles: Vec<PimdirHandle>,
    tier: PimdirTier,
    opts: PimdirUpgradeOptions,
    placements: BTreeMap<PimdirHandle, PimdirPlacement>,
    /// The bodies requested placements hold that the storage found
    /// missing or failing their name (STORAGE §7): fetched again.
    missing: BTreeSet<PimdirHash>,
    ops: Vec<PimdirWriteOp>,
    report: PimdirUpgradeReport,
}

impl UpgradeRun {
    fn new(params: PimdirUpgradeParams) -> Self {
        Self {
            collection: params.collection,
            handles: params.handles,
            tier: params.tier,
            opts: params.options,
            placements: BTreeMap::new(),
            missing: BTreeSet::new(),
            ops: Vec::new(),
            report: PimdirUpgradeReport::default(),
        }
    }

    /// Requested handles that still need work for the target tier.
    ///
    /// The level is a claim and the payload the fact: a row reading high
    /// enough while holding nothing is revisited. A conflicted placement
    /// needs the body the remote holds instead, not its own local one.
    fn pending_handles(&self) -> Vec<PimdirHandle> {
        self.handles
            .iter()
            // NOTE: a provisional handle names no member to fetch: a pending
            // or a delivered create waits for the page that lands it (SYNC §6).
            .filter(|h| !h.is_provisional())
            .filter(|h| match self.placements.get(h) {
                Some(p) => match self.tier {
                    PimdirTier::Meta => p.summary.is_none(),
                    // NOTE: the item's own conflict waits for the body of
                    // the binding whose base names a revision and no body,
                    // the pull nobody has read (SYNC §6, §9).
                    PimdirTier::Full if is_item_conflict(p) => p
                        .base
                        .as_ref()
                        .is_some_and(|base| base.revision.is_some() && base.object.is_none()),
                    // NOTE: a body held but missing or failing its name is no
                    // body (STORAGE §7): fetched again where the source holds
                    // it.
                    PimdirTier::Full => match (is_conflicted(p), &p.object) {
                        (true, _) => p.conflict_object.is_none(),
                        (false, Some(object)) => {
                            p.level < PimdirLevel::Full
                                || self.missing.contains(object)
                                || p.awaits_base()
                        }
                        (false, None) => true,
                    },
                },
                None => false,
            })
            .cloned()
            .collect()
    }

    /// The link ids a full upgrade of `pending` looks up in the object
    /// store before it fetches, none at `Meta`.
    fn linkable(&self, pending: &[PimdirHandle]) -> Vec<PimdirLinkId> {
        if self.tier != PimdirTier::Full {
            return Vec::new();
        }

        pending
            .iter()
            .filter_map(|h| self.placements.get(h))
            .filter(|p| !p.is_mutable() && !is_conflicted(p))
            .filter_map(|p| p.link_id.clone())
            .collect()
    }

    /// Links the bodies the store already holds, answering the handles
    /// left to fetch.
    ///
    /// Linked only from a row that agrees with the summary the source
    /// served (SYNC §6): a message reusing a `Message-ID` another mailbox
    /// holds is another body, whatever its size, a size being a witness
    /// and no identity. A body found missing is no body to link. The base
    /// moves with the body, or the link reads as a local edit on every
    /// sync.
    fn link(
        &mut self,
        pending: Vec<PimdirHandle>,
        known: &BTreeMap<PimdirLinkId, Vec<PimdirHeldObject>>,
    ) -> Vec<PimdirHandle> {
        let mut unlinked = Vec::new();

        for handle in pending {
            let Some(placement) = self.placements.get(&handle) else {
                continue;
            };
            let crowded = self.crowded(placement);
            let hit = placement
                .link_id
                .as_ref()
                .filter(|_| !placement.is_mutable() && !is_conflicted(placement))
                .and_then(|link| known.get(link))
                .into_iter()
                .flatten()
                .filter(|held| agrees(placement, held))
                .filter(|held| !crowded || same_content(placement, held))
                .find(|held| !self.missing.contains(&held.object.hash))
                .map(|held| held.object.hash.clone());

            let Some(hash) = hit else {
                unlinked.push(handle);
                continue;
            };
            let mut patched = placement.clone();
            if let Some(base) = &mut patched.base {
                base.object = Some(hash.clone());
            }
            patched.object = Some(hash);
            patched.level = PimdirLevel::Full;
            self.ops.push(PimdirWriteOp::UpsertPlacement(patched));
            self.report.upgraded += 1;
            self.report.deduped += 1;
        }

        unlinked
    }

    /// The keys the fetched `items` may take that the whole collection is
    /// asked about, else hydrating only the second copy would link it.
    ///
    /// The minted key rides along, a source may spell its own like one,
    /// and the hint's holders include a pending create to land.
    fn fresh(&self, items: &[PimdirFetchedItem]) -> Vec<PimdirLinkId> {
        items
            .iter()
            .filter(|item| {
                self.placements
                    .get(&item.handle)
                    .is_some_and(|p| p.link_id.is_none())
            })
            .flat_map(|item| [item.link_id.clone(), item.link_id.minted(&item.handle)])
            .collect()
    }

    /// Applies the fetched items to the write batch.
    ///
    /// They claim their keys in handle order, so a store rebuilt from
    /// scratch mints the same ones whatever order the fetch reported in,
    /// and the claims extend as the batch resolves, both copies of a
    /// duplicate commonly arriving unlinked in one.
    ///
    /// A body fetched under a local edit lands as the base or as the
    /// diverging body, the edit staying the item's (SYNC §6), so the
    /// summary and sort key the edit states stay with it.
    fn take_fetched(&mut self, mut fetched: Vec<PimdirFetchedItem>) {
        let mut claimed: BTreeMap<PimdirLinkId, PimdirHandle> = self
            .placements
            .values()
            .filter_map(|p| Some((p.link_id.clone()?, p.handle.clone())))
            .collect();

        fetched.sort_by(|a, b| a.handle.cmp(&b.handle));

        for item in fetched {
            let Some(placement) = self.placements.get(&item.handle) else {
                continue;
            };
            let mut patched = placement.clone();

            // NOTE: the body an item conflict waits for is this binding's
            // own, its pull read at last: it lands as the binding's body and
            // base, and the write settles it against the item's by the
            // collection's policy, as a carried body would have been (SYNC
            // §6, §9).
            if self.tier == PimdirTier::Full && is_item_conflict(&patched) {
                let Some(body) = item.body else {
                    continue;
                };
                let (object, bytes) = body.stored();
                let hash = object.hash.clone();
                self.ops.push(PimdirWriteOp::StoreObject {
                    object,
                    body: bytes,
                });
                patched.object = Some(hash.clone());
                patched.summary =
                    summary::without_body(patched.summary.as_ref(), item.summary, false);
                if !item.sort_key.is_unknown() {
                    patched.sort_key = item.sort_key;
                }
                patched.base = Some(PimdirBase {
                    flags: patched
                        .base
                        .as_ref()
                        .map(|base| base.flags.clone())
                        .unwrap_or_else(|| patched.flags.clone()),
                    revision: item.revision.clone(),
                    object: Some(hash),
                });
                patched.level = PimdirLevel::Full;
                self.ops.push(PimdirWriteOp::UpsertPlacement(patched));
                self.report.fetched += 1;
                self.report.upgraded += 1;
                continue;
            }

            if self.tier == PimdirTier::Full && is_conflicted(&patched) {
                let Some(body) = item.body else {
                    continue;
                };
                let (object, bytes) = body.stored();
                let hash = object.hash.clone();

                self.ops.push(PimdirWriteOp::StoreObject {
                    object,
                    body: bytes,
                });
                // NOTE: a diverging body equal to the placement's own is no
                // divergence, the push whose record was lost having landed
                // (SYNC §5): the base adopts it and the conflict clears.
                if patched.object.as_ref() == Some(&hash) {
                    patched.status = PimdirStatus::Clean;
                    patched.conflict_revision = None;
                    patched.conflict_object = None;
                    patched.base = Some(PimdirBase {
                        flags: patched
                            .base
                            .as_ref()
                            .map(|base| base.flags.clone())
                            .unwrap_or_else(|| patched.flags.clone()),
                        revision: item.revision.clone(),
                        object: Some(hash),
                    });
                    self.ops.push(PimdirWriteOp::UpsertPlacement(patched));
                } else {
                    let revision = item.revision.clone().or(patched.conflict_revision.clone());
                    self.settle(patched, hash, revision);
                }
                self.report.fetched += 1;
                self.report.upgraded += 1;
                continue;
            }

            // NOTE: a mutable resource stating another hint under its handle
            // is a new identity there (SYNC §6): keyed afresh, the storage
            // retiring the old binding as a changed hash: key is. A minted
            // key never equals its hint and stays.
            let mutable = item.revision.is_some() || patched.is_mutable();
            let restated = patched
                .link_id
                .as_ref()
                .is_some_and(|key| *key != item.link_id && !key.is_minted());
            if mutable && restated {
                debug!(
                    "handle {} states a new identity, keying it afresh",
                    item.handle.as_str()
                );
                patched.link_id = None;
                patched.object = None;
                patched.base = None;
                patched.status = PimdirStatus::Clean;
                patched.conflict_revision = None;
                patched.conflict_object = None;
            }

            // NOTE: never re-identifies a linked item of an immutable kind:
            // tiers may disagree on the link, an ENVELOPE naming a
            // Message-ID the body parser misses.
            if patched.link_id.is_none() {
                if let Some(create) = self.take_pending_create(&item.link_id, &item.handle) {
                    claimed.insert(item.link_id.clone(), item.handle.clone());
                    self.land(create, &patched, item);
                    continue;
                }

                let link_id = item
                    .link_id
                    .claim(&item.handle, |key| claimed.contains_key(key));
                claimed.insert(link_id.clone(), item.handle.clone());
                patched.link_id = Some(link_id);
                // NOTE: a row named by no listing yet carries no base;
                // naming it is what agrees with the source on what it
                // reported.
                patched.base.get_or_insert_with(|| PimdirBase {
                    flags: patched.flags.clone(),
                    revision: item.revision.clone(),
                    object: None,
                });
            }
            let keeps_edit = self.tier == PimdirTier::Full
                && item.body.is_some()
                && patched.staged_edit().is_some();
            let holds_body = item.body.is_none() && patched.object.is_some();
            // NOTE: unlike the link id, the sort key is a projection of the
            // content, not an identity, so the latest derivation wins.
            if !keeps_edit {
                patched.summary =
                    summary::without_body(patched.summary.as_ref(), item.summary, holds_body);
                patched.sort_key = item.sort_key;
            }

            match (self.tier, item.body) {
                (PimdirTier::Full, Some(body)) => {
                    let (object, bytes) = body.stored();
                    let hash = object.hash.clone();
                    self.ops.push(PimdirWriteOp::StoreObject {
                        object,
                        body: bytes,
                    });

                    // NOTE: a fetch moves the base (SYNC §6). Over a local
                    // edit it is the base's body when the revision stayed,
                    // the local body kept, and the both-changed case when
                    // the revision moved: the fetched body lands as the
                    // diverging one and the placement conflicts.
                    let edited = patched.staged_edit().is_some();
                    if edited && patched.moved_by(item.revision.as_deref(), Some(&hash)) {
                        patched.status = PimdirStatus::Conflict;
                        patched.conflict_revision = item.revision.clone();
                        patched.conflict_object = Some(hash);
                    } else {
                        if let Some(base) = &mut patched.base {
                            base.revision = item.revision.clone();
                            base.object = Some(hash.clone());
                        }
                        if !edited {
                            patched.object = Some(hash);
                        }
                    }

                    patched.level = PimdirLevel::Full;
                    self.report.fetched += 1;
                }
                // NOTE: a row holding a body stays full whichever tier
                // answered last, else the next full upgrade refetches it.
                // A full fetch answering no body fetched nothing and raised
                // nothing, whatever it refreshed (SYNC §6).
                (tier, _) => {
                    patched.level = match patched.object {
                        Some(_) => PimdirLevel::Full,
                        None => PimdirLevel::Meta,
                    };
                    if tier == PimdirTier::Full {
                        self.ops.push(PimdirWriteOp::UpsertPlacement(patched));
                        continue;
                    }
                    self.report.fetched += 1;
                }
            }

            self.ops.push(PimdirWriteOp::UpsertPlacement(patched));
            self.report.upgraded += 1;
        }
    }

    /// The bodies the requested placements hold at `Full` as the source
    /// last agreed on them, which a full upgrade would otherwise trust
    /// unread: what it verifies first (STORAGE §7). None at `Meta`, and
    /// none a local edit staged, which no source holds to fetch again.
    fn held_bodies(&self) -> BTreeSet<PimdirHash> {
        if self.tier != PimdirTier::Full {
            return BTreeSet::new();
        }

        self.handles
            .iter()
            .filter_map(|handle| self.placements.get(handle))
            .filter(|p| p.level == PimdirLevel::Full && !is_conflicted(p))
            .filter(|p| p.staged_edit().is_none())
            .filter_map(|p| p.object.clone())
            .collect()
    }

    /// Settles a binding's divergence by the source's policy once its
    /// server body, `fetched` at `revision`, is read (SYNC §5, §6).
    ///
    /// `Manual`, and `PreferLocal` or `KeepLocal` without content pushes,
    /// record it as the binding's diverging body. `PreferLocal` and
    /// `KeepLocal` keep it as a retained item, an overruling write setting
    /// it aside, and move the base onto it, so the next sync pushes the
    /// local body gated on its revision.
    /// `PreferRemote` adopts it as the body and the base, the write keeping
    /// the local edit it drops (SYNC §9).
    fn settle(
        &mut self,
        mut patched: PimdirPlacement,
        fetched: PimdirHash,
        revision: Option<String>,
    ) {
        let base_flags = patched
            .base
            .as_ref()
            .map(|base| base.flags.clone())
            .unwrap_or_else(|| patched.flags.clone());
        let diverged = patched.diverged(revision.clone(), Some(fetched.clone()));

        match self.opts.conflict.verdict(self.opts.push_content, true) {
            PimdirVerdict::Record => {
                self.ops.push(PimdirWriteOp::UpsertPlacement(diverged));
                return;
            }
            PimdirVerdict::Keep => {
                debug!("keep the body {} pushes over", patched.handle.as_str());
                self.ops.push(PimdirWriteOp::UpsertPlacement(diverged));
                self.ops.push(PimdirWriteOp::Overrule {
                    collection: self.collection.clone(),
                    handle: patched.handle.clone(),
                });
            }
            PimdirVerdict::Adopt => {
                debug!("adopt the body {} fetched", patched.handle.as_str());
                // NOTE: the binding's conflict clears first, so the write
                // reads the pull as one dropping a local edit, which it
                // keeps (SYNC §9).
                if patched.conflict_revision.is_some() {
                    let mut cleared = patched.clone();
                    cleared.status = PimdirStatus::Dirty;
                    cleared.conflict_revision = None;
                    cleared.conflict_object = None;
                    self.ops.push(PimdirWriteOp::UpsertPlacement(cleared));
                }
                patched.object = Some(fetched.clone());
                patched.level = PimdirLevel::Full;
            }
        }

        patched.conflict_revision = None;
        patched.conflict_object = None;
        patched.status = match (
            patched.object == Some(fetched.clone()),
            base_flags == patched.flags,
        ) {
            (true, true) => PimdirStatus::Clean,
            _ => PimdirStatus::Dirty,
        };
        patched.base = Some(PimdirBase {
            flags: base_flags,
            revision,
            object: Some(fetched),
        });
        self.ops.push(PimdirWriteOp::UpsertPlacement(patched));
    }

    /// Whether the collection holds another member stating the hint the
    /// placement is keyed under, a key minted from it (SYNC §6, STORAGE
    /// §9): two members of one collection stating one `Message-ID` share
    /// no body by agreement, the store's `Handles` load reading each such
    /// member beside the one it names.
    fn crowded(&self, placement: &PimdirPlacement) -> bool {
        let Some(hint) = placement.link_id.as_ref().filter(|key| !key.is_derived()) else {
            return false;
        };

        self.placements.values().any(|other| {
            other.handle != placement.handle
                && other
                    .link_id
                    .as_ref()
                    .is_some_and(|key| key.minted_from().contains(&hint.as_str()))
        })
    }

    /// Takes the pending create of this source holding `hint`, if any.
    ///
    /// A `Created` placement with no base under a provisional handle is
    /// the create a fetched `hint` delivers (SYNC §6); taken out so a
    /// second arrival of the same hint in the batch is minted instead.
    fn take_pending_create(
        &mut self,
        hint: &PimdirLinkId,
        arrived: &PimdirHandle,
    ) -> Option<PimdirPlacement> {
        let provisional = self
            .placements
            .values()
            .find(|p| {
                p.link_id.as_ref() == Some(hint)
                    && p.status == PimdirStatus::Created
                    && p.base.is_none()
                    && &p.handle != arrived
            })
            .map(|p| p.handle.clone())?;

        self.placements.remove(&provisional)
    }

    /// Lands a pending create under the handle its arrival was fetched at.
    ///
    /// A `Superseded` drop of the provisional handle, then the create
    /// moved onto the fetched one with a base of what the fetch reported:
    /// the flags it reported, the revision, and the body at `Full` or else the
    /// create's own. The flags, body, summary and sort key staged on the
    /// create stay, so an edit made on it still pushes (SYNC §6). A
    /// mutable fetch carrying no body, or another body than the staged
    /// one, is the both-changed case: the binding is conflicted at the
    /// fetched revision, its base naming no body, when nothing read what
    /// the server holds; a fetched body is settled by the source's policy
    /// ([`settle`](Self::settle)).
    fn land(&mut self, create: PimdirPlacement, named: &PimdirPlacement, item: PimdirFetchedItem) {
        debug!(
            "land the pending create {} under {}",
            create.handle.as_str(),
            item.handle.as_str(),
        );
        self.ops.push(PimdirWriteOp::DropPlacement {
            collection: self.collection.clone(),
            handle: create.handle.clone(),
            reason: PimdirDropReason::Superseded,
        });

        let mut landed = create;
        landed.handle = item.handle;
        let mut base_object = landed.object.clone();
        let mutable = item.revision.is_some() && landed.object.is_some();
        let mut diverged = mutable;
        let mut fetched = None;

        if let (PimdirTier::Full, Some(body)) = (self.tier, item.body) {
            let (object, bytes) = body.stored();
            let hash = object.hash.clone();
            self.ops.push(PimdirWriteOp::StoreObject {
                object,
                body: bytes,
            });
            diverged = mutable && landed.object.as_ref() != Some(&hash);
            match diverged {
                true => fetched = Some(hash),
                false => {
                    base_object = Some(hash.clone());
                    landed.object.get_or_insert(hash);
                }
            }
        }

        if landed.summary.is_none() {
            landed.summary = item.summary;
        }
        if landed.sort_key.is_unknown() {
            landed.sort_key = item.sort_key;
        }
        landed.level = match landed.object {
            Some(_) => PimdirLevel::Full,
            None => PimdirLevel::Meta,
        };
        landed.base = Some(PimdirBase {
            flags: named.flags.clone(),
            revision: item.revision,
            object: base_object,
        });
        landed.status = match landed.base.as_ref() {
            Some(base) if base.flags == landed.flags && base.object == landed.object => {
                PimdirStatus::Clean
            }
            _ => PimdirStatus::Dirty,
        };
        landed.origin = None;
        if diverged && let Some(base) = &mut landed.base {
            base.object = None;
        }
        self.report.fetched += 1;
        self.report.upgraded += 1;

        // NOTE: a fetched body settles the divergence by the policy as a
        // carried one would have; none read leaves it as `Manual` records
        // it, for a full upgrade to read (SYNC §6).
        let revision = landed.base.as_ref().and_then(|b| b.revision.clone());
        match (diverged, fetched) {
            (true, Some(fetched)) => self.settle(landed, fetched, revision),
            (true, None) => {
                landed.status = PimdirStatus::Conflict;
                landed.conflict_revision = revision;
                self.ops.push(PimdirWriteOp::UpsertPlacement(landed));
            }
            (false, _) => self.ops.push(PimdirWriteOp::UpsertPlacement(landed)),
        }
    }
}

/// Whether the placement holds the local side of a divergence.
///
/// A fetch of it answers what the remote holds instead, so it is fetched
/// rather than linked from the store: the conflict is about bytes the
/// remote alone has.
fn is_conflicted(placement: &PimdirPlacement) -> bool {
    placement.status == PimdirStatus::Conflict
}

/// Whether the conflict is the item's (SYNC §3), two sources disagreeing
/// on the body, which records no revision on the binding.
fn is_item_conflict(placement: &PimdirPlacement) -> bool {
    is_conflicted(placement) && placement.conflict_revision.is_none()
}

/// Whether a body may be linked from the row `held` (SYNC §6, STORAGE
/// §9): a message's only from a row agreeing with the summary the source
/// served ([`PimdirHeldObject::agrees`]), on the size where the placement
/// states one, against the body's octets, and on the server object id
/// where both the placement's binding and the row's state one: two
/// contents its source names apart are never one body, whatever else
/// agrees.
fn agrees(placement: &PimdirPlacement, held: &PimdirHeldObject) -> bool {
    let sized = match &placement.summary {
        Some(PimdirSummary::Mail(mail)) => mail
            .size
            .is_none_or(|served| served == held.object.size as u64),
        _ => true,
    };
    let same_content = match (&placement.server_object_id, &held.server_object_id) {
        (Some(stated), Some(held)) => stated == held,
        _ => true,
    };

    held.agrees(placement.summary.as_ref()) && sized && same_content
}

/// Whether the source states one server object id for the placement and
/// the row `held` (SYNC §6): the server's word that the two are one
/// content, the only one linking a body into a collection holding another
/// member stating the placement's hint.
fn same_content(placement: &PimdirPlacement, held: &PimdirHeldObject) -> bool {
    placement
        .server_object_id
        .as_ref()
        .is_some_and(|stated| held.server_object_id.as_ref() == Some(stated))
}

#[cfg(test)]
mod tests {
    use alloc::{collections::BTreeMap, string::String, vec};

    use crate::{
        load::PimdirLoaded,
        object::{PimdirHash, PimdirObject},
        placement::{PimdirBase, PimdirFlags, PimdirLinkId, PimdirOrigin, PimdirStatus},
        remote::{PimdirFetchedBody, PimdirFetchedItem},
        stepped::{Answer, Ask, Step, Stepped},
        upgrade::*,
    };

    type Upgrade = Stepped<'static, PimdirUpgradeReport>;

    fn stepped(collection: &str, handles: Vec<PimdirHandle>, tier: PimdirTier) -> Upgrade {
        let params = PimdirUpgradeParams::new(collection, handles, tier);
        Stepped::new(|io| pimdir_upgrade(io, params))
    }

    /// The placement an `UpsertPlacement` op writes for `handle`, if any.
    fn upserted<'a>(ops: &'a [PimdirWriteOp], handle: &str) -> Option<&'a PimdirPlacement> {
        ops.iter().rev().find_map(|op| match op {
            PimdirWriteOp::UpsertPlacement(p) if p.handle.as_str() == handle => Some(p),
            _ => None,
        })
    }

    fn row(handle: &str, link: Option<&str>, level: PimdirLevel) -> PimdirPlacement {
        PimdirPlacement {
            sort_key: Default::default(),
            collection: "inbox".into(),
            handle: PimdirHandle::from(handle),
            link_id: link.map(PimdirLinkId::from),
            object: None,
            level,
            summary: None,
            flags: PimdirFlags::default(),
            status: PimdirStatus::Clean,
            conflict_revision: None,
            conflict_object: None,
            base: None,
            origin: None,
            server_object_id: None,
        }
    }

    /// One row holding the body `hash`, one octet long, under no mail
    /// summary, as a lookup answers it.
    fn held(hash: &str) -> Vec<PimdirHeldObject> {
        vec![PimdirHeldObject {
            object: PimdirObject {
                hash: PimdirHash::from(hash),
                size: 1,
            },
            subject: None,
            date: None,
            sender: None,
            server_object_id: None,
        }]
    }

    #[test]
    fn full_dedup_links_without_fetch() {
        crate::testlog::init();
        let loaded = PimdirLoaded {
            placements: vec![row("2", Some("msg-a"), PimdirLevel::Meta)],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("2")], PimdirTier::Full);
        let _ = up.resume(None);

        let links = match up.resume(Some(Answer::Load(loaded))) {
            Step::Ask(Ask::Lookup(links)) => links,
            state => panic!("expected a lookup, got {state:?}"),
        };
        assert_eq!(links, vec![PimdirLinkId::from("msg-a")]);

        let mut known = BTreeMap::new();
        known.insert(PimdirLinkId::from("msg-a"), held("h-a"));

        let ops = match up.resume(Some(Answer::Lookup(known))) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write (no fetch), got {state:?}"),
        };
        let PimdirWriteOp::UpsertPlacement(p) = &ops[0] else {
            panic!("expected UpsertPlacement, got {:?}", ops[0]);
        };
        assert_eq!(p.level, PimdirLevel::Full);
        assert_eq!(p.object, Some(PimdirHash::from("h-a")));

        let report = match up.resume(Some(Answer::Write)) {
            Step::Done(report) => report,
            state => panic!("expected Complete(Ok), got {state:?}"),
        };
        assert_eq!(report.deduped, 1);
        assert_eq!(report.fetched, 0);
    }

    #[test]
    fn full_miss_fetches_and_stores() {
        let loaded = PimdirLoaded {
            placements: vec![row("1", Some("msg-b"), PimdirLevel::Meta)],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("1")], PimdirTier::Full);
        let _ = up.resume(None);
        let _ = up.resume(Some(Answer::Load(loaded)));

        let handles = match up.resume(Some(Answer::Lookup(BTreeMap::new()))) {
            Step::Ask(Ask::Fetch { handles, tier, .. }) => {
                assert_eq!(tier, PimdirTier::Full);
                handles
            }
            state => panic!("expected a fetch, got {state:?}"),
        };
        assert_eq!(handles, vec![PimdirHandle::from("1")]);

        let items = vec![PimdirFetchedItem {
            sort_key: Default::default(),
            handle: PimdirHandle::from("1"),
            link_id: PimdirLinkId::from("msg-b"),
            summary: Some(crate::summary::stub("hdr")),
            body: Some(PimdirFetchedBody::Inline {
                hash: PimdirHash::from("h-b"),
                bytes: b"body".to_vec(),
            }),
            revision: None,
        }];
        let ops = match up.resume(Some(Answer::Fetch(items))) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write, got {state:?}"),
        };
        assert!(matches!(ops[0], PimdirWriteOp::StoreObject { .. }));

        let report = match up.resume(Some(Answer::Write)) {
            Step::Done(report) => report,
            state => panic!("expected Complete(Ok), got {state:?}"),
        };
        assert_eq!(report.fetched, 1);
        assert_eq!(report.deduped, 0);
    }

    #[test]
    fn fetch_results_are_matched_by_handle_not_order() {
        let loaded = PimdirLoaded {
            placements: vec![
                row("1", Some("msg-a"), PimdirLevel::Meta),
                row("2", Some("msg-b"), PimdirLevel::Meta),
            ],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped(
            "inbox",
            vec![PimdirHandle::from("1"), PimdirHandle::from("2")],
            PimdirTier::Full,
        );
        let _ = up.resume(None);
        let _ = up.resume(Some(Answer::Load(loaded)));
        let _ = up.resume(Some(Answer::Lookup(BTreeMap::new())));

        let items = vec![
            PimdirFetchedItem {
                sort_key: Default::default(),
                handle: PimdirHandle::from("2"),
                link_id: PimdirLinkId::from("msg-b"),
                summary: Some(crate::summary::stub("h")),
                body: Some(PimdirFetchedBody::Inline {
                    hash: PimdirHash::from("h-b"),
                    bytes: b"bbb".to_vec(),
                }),
                revision: None,
            },
            PimdirFetchedItem {
                sort_key: Default::default(),
                handle: PimdirHandle::from("1"),
                link_id: PimdirLinkId::from("msg-a"),
                summary: Some(crate::summary::stub("h")),
                body: Some(PimdirFetchedBody::Inline {
                    hash: PimdirHash::from("h-a"),
                    bytes: b"aaaaa".to_vec(),
                }),
                revision: None,
            },
        ];
        let ops = match up.resume(Some(Answer::Fetch(items))) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write, got {state:?}"),
        };

        let object_for = |handle: &str| {
            ops.iter().find_map(|op| match op {
                PimdirWriteOp::UpsertPlacement(p) if p.handle.as_str() == handle => {
                    p.object.clone()
                }
                _ => None,
            })
        };
        assert_eq!(object_for("1"), Some(PimdirHash::from("h-a")));
        assert_eq!(object_for("2"), Some(PimdirHash::from("h-b")));
    }

    #[test]
    fn a_full_fetch_keeps_an_already_resolved_link_id() {
        let loaded = PimdirLoaded {
            placements: vec![row("1", Some("mid:real"), PimdirLevel::Meta)],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("1")], PimdirTier::Full);
        let _ = up.resume(None);
        let _ = up.resume(Some(Answer::Load(loaded)));
        let _ = up.resume(Some(Answer::Lookup(BTreeMap::new())));

        let items = vec![PimdirFetchedItem {
            sort_key: Default::default(),
            handle: PimdirHandle::from("1"),
            link_id: PimdirLinkId::from("alt:divergent"),
            summary: Some(crate::summary::stub("hdr")),
            body: Some(PimdirFetchedBody::Persisted {
                hash: PimdirHash::from("h"),
                size: 10,
            }),
            revision: None,
        }];
        let ops = match up.resume(Some(Answer::Fetch(items))) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write, got {state:?}"),
        };
        let placement = ops
            .iter()
            .find_map(|op| match op {
                PimdirWriteOp::UpsertPlacement(p) => Some(p),
                _ => None,
            })
            .expect("a placement upsert");
        assert_eq!(
            placement.link_id,
            Some(PimdirLinkId::from("mid:real")),
            "the Full fetch keeps the Meta-resolved link, not the body's"
        );
        assert_eq!(placement.level, PimdirLevel::Full);
    }

    #[test]
    fn a_meta_fetch_still_sets_the_link_of_an_unlinked_item() {
        let loaded = PimdirLoaded {
            placements: vec![row("1", None, PimdirLevel::Meta)],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("1")], PimdirTier::Meta);
        let _ = up.resume(None);
        let _ = up.resume(Some(Answer::Load(loaded)));

        let items = vec![PimdirFetchedItem {
            sort_key: Default::default(),
            handle: PimdirHandle::from("1"),
            link_id: PimdirLinkId::from("mid:resolved"),
            summary: Some(crate::summary::stub("hdr")),
            body: None,
            revision: None,
        }];
        match up.resume(Some(Answer::Fetch(items))) {
            Step::Ask(Ask::Load {
                selection: PimdirLoadSelection::Links(links),
                ..
            }) => assert_eq!(
                links,
                vec![
                    PimdirLinkId::from("mid:resolved"),
                    PimdirLinkId::from("dup:mid:resolved#1"),
                ],
            ),
            state => panic!("expected a load, got {state:?}"),
        }
        let ops = match up.resume(Some(Answer::Load(PimdirLoaded::default()))) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write, got {state:?}"),
        };
        let placement = ops
            .iter()
            .find_map(|op| match op {
                PimdirWriteOp::UpsertPlacement(p) => Some(p),
                _ => None,
            })
            .expect("a placement upsert");
        assert_eq!(
            placement.link_id,
            Some(PimdirLinkId::from("mid:resolved")),
            "an unnamed row takes the fetched link"
        );
    }

    /// The link ids the upgrade wrote, by handle.
    fn links(ops: &[PimdirWriteOp]) -> BTreeMap<&str, Option<&str>> {
        ops.iter()
            .filter_map(|op| match op {
                PimdirWriteOp::UpsertPlacement(p) => {
                    Some((p.handle.as_str(), p.link_id.as_ref().map(|l| l.as_str())))
                }
                _ => None,
            })
            .collect()
    }

    /// The write batch of a meta upgrade of `handles` resolving to `link`.
    ///
    /// The fresh identity is checked against the `stored` placements.
    fn upgrade_twins(
        handles: &[&str],
        link: &str,
        loaded: Vec<PimdirPlacement>,
        stored: Vec<PimdirPlacement>,
    ) -> Vec<PimdirWriteOp> {
        crate::testlog::init();
        let requested = handles.iter().copied().map(PimdirHandle::from).collect();
        let mut up = stepped("inbox", requested, PimdirTier::Meta);
        let _ = up.resume(None);
        let _ = up.resume(Some(Answer::Load(PimdirLoaded {
            placements: loaded,
            checkpoint: None,
            ..Default::default()
        })));

        let items = handles
            .iter()
            .map(|handle| PimdirFetchedItem {
                sort_key: Default::default(),
                handle: PimdirHandle::from(*handle),
                link_id: PimdirLinkId::from(link),
                summary: Some(crate::summary::stub("hdr")),
                body: None,
                revision: None,
            })
            .collect();

        let ops = match up.resume(Some(Answer::Fetch(items))) {
            Step::Ask(Ask::Write(ops)) => Some(ops),
            Step::Ask(Ask::Load {
                selection: PimdirLoadSelection::Links(_),
                ..
            }) => None,
            state => panic!("expected a write or a link check, got {state:?}"),
        };

        match ops {
            Some(ops) => ops,
            None => match up.resume(Some(Answer::Load(PimdirLoaded {
                placements: stored,
                checkpoint: None,
                ..Default::default()
            }))) {
                Step::Ask(Ask::Write(ops)) => ops,
                state => panic!("expected a write, got {state:?}"),
            },
        }
    }

    /// Both copies are hydrated by one batch, neither linked yet.
    #[test]
    fn a_second_copy_of_one_identity_is_minted() {
        let ops = upgrade_twins(
            &["u1", "u2"],
            "m1",
            vec![
                row("u1", None, PimdirLevel::Meta),
                row("u2", None, PimdirLevel::Meta),
            ],
            Vec::new(),
        );

        assert_eq!(
            links(&ops),
            BTreeMap::from([("u1", Some("m1")), ("u2", Some("dup:m1#u2"))]),
            "the first copy keeps the hint, the second is minted from it \
             and its own handle",
        );
    }

    /// Only the second copy is hydrated: the holder comes from the check.
    #[test]
    fn the_mint_is_decided_against_the_collection_not_the_batch() {
        let ops = upgrade_twins(
            &["u2"],
            "m1",
            vec![row("u2", None, PimdirLevel::Meta)],
            vec![row("u1", Some("m1"), PimdirLevel::Meta)],
        );

        assert_eq!(
            links(&ops),
            BTreeMap::from([("u2", Some("dup:m1#u2"))]),
            "a batch that never names the holder still mints",
        );
    }

    #[test]
    fn a_minted_copy_is_not_minted_again() {
        let ops = upgrade_twins(
            &["u2"],
            "m1",
            vec![row("u2", Some("dup:m1#u2"), PimdirLevel::Meta)],
            vec![row("u1", Some("m1"), PimdirLevel::Meta)],
        );

        assert_eq!(
            links(&ops),
            BTreeMap::from([("u2", Some("dup:m1#u2"))]),
            "no dup:dup:m1#u2#u2",
        );
    }

    /// A pending create of `link` under a provisional handle, body `h-c`.
    fn pending_create(handle: &str, link: &str, flags: &[&str]) -> PimdirPlacement {
        let mut create = row(handle, Some(link), PimdirLevel::Full);
        create.object = Some(PimdirHash::from("h-c"));
        create.flags = PimdirFlags::from_iter(flags.iter().copied());
        create.summary = Some(crate::summary::stub("staged"));
        create.status = PimdirStatus::Created;
        create.origin = Some(PimdirOrigin {
            collection: "sent".into(),
            handle: PimdirHandle::from("9"),
        });
        create
    }

    /// A hint a pending create holds is that create arriving (SYNC §6).
    ///
    /// The provisional handle is superseded in the same batch, the binding
    /// moves onto the fetched handle, and the base is what the fetch reported
    /// while the staged flags and body stay.
    #[test]
    fn a_fetched_hint_held_by_a_pending_create_lands_it() {
        let mut unnamed = row("7", None, PimdirLevel::Meta);
        unnamed.flags = PimdirFlags::from_iter(["seen"]);
        let ops = upgrade_twins(
            &["7"],
            "m1",
            vec![unnamed],
            vec![pending_create("tmp-1", "m1", &["seen"])],
        );

        assert_eq!(
            ops[0],
            PimdirWriteOp::DropPlacement {
                collection: "inbox".into(),
                handle: PimdirHandle::from("tmp-1"),
                reason: PimdirDropReason::Superseded,
            },
            "the provisional handle goes first: {ops:?}",
        );
        let landed = upserted(&ops, "7").expect("the create under the fetched handle");
        assert_eq!(landed.link_id, Some(PimdirLinkId::from("m1")), "not minted");
        assert_eq!(landed.status, PimdirStatus::Clean);
        assert_eq!(
            landed.object,
            Some(PimdirHash::from("h-c")),
            "the body stays"
        );
        assert_eq!(landed.level, PimdirLevel::Full);
        assert_eq!(landed.summary, Some(crate::summary::stub("staged")));
        assert_eq!(landed.origin, None, "landed, so nothing left to copy from");
        let base = landed.base.as_ref().expect("landing bases the create");
        assert_eq!(base.flags, PimdirFlags::from_iter(["seen"]));
        assert_eq!(base.object, Some(PimdirHash::from("h-c")));
        assert!(
            upserted(&ops, "tmp-1").is_none(),
            "the provisional row is not rewritten: {ops:?}",
        );
    }

    /// The flags and body staged on the create still push after landing.
    #[test]
    fn a_landed_create_keeps_its_staged_edit_pending() {
        let mut unnamed = row("7", None, PimdirLevel::Meta);
        unnamed.flags = PimdirFlags::from_iter(["seen"]);
        let ops = upgrade_twins(
            &["7"],
            "m1",
            vec![unnamed],
            vec![pending_create("tmp-1", "m1", &["seen", "flagged"])],
        );

        let landed = upserted(&ops, "7").expect("the landed create");
        assert_eq!(landed.status, PimdirStatus::Dirty);
        assert!(landed.flags.contains("flagged"), "the staged flag stays");
        let base = landed.base.as_ref().expect("a base");
        assert!(
            !base.flags.contains("flagged"),
            "the base is what was fetched"
        );
    }

    /// A mutable member fetched at `revision`, at `tier`, landing the
    /// pending create of `m1` staged under `tmp-1` with body `h-c`.
    fn land_mutable(tier: PimdirTier, body: Option<&str>) -> Vec<PimdirWriteOp> {
        crate::testlog::init();
        let mut up = stepped("cards", vec![PimdirHandle::from("7")], tier);
        let _ = up.resume(None);
        let _ = up.resume(Some(Answer::Load(PimdirLoaded {
            placements: vec![row("7", None, PimdirLevel::Meta)],
            ..Default::default()
        })));

        let item = PimdirFetchedItem {
            sort_key: Default::default(),
            handle: PimdirHandle::from("7"),
            link_id: PimdirLinkId::from("m1"),
            summary: Some(crate::summary::stub("hdr")),
            body: body.map(|hash| PimdirFetchedBody::Inline {
                hash: PimdirHash::from(hash),
                bytes: hash.as_bytes().to_vec(),
            }),
            revision: Some(String::from("r1")),
        };
        match up.resume(Some(Answer::Fetch(vec![item]))) {
            Step::Ask(Ask::Load {
                selection: PimdirLoadSelection::Links(_),
                ..
            }) => (),
            state => panic!("expected a link check, got {state:?}"),
        }
        match up.resume(Some(Answer::Load(PimdirLoaded {
            placements: vec![pending_create("tmp-1", "m1", &[])],
            ..Default::default()
        }))) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write, got {state:?}"),
        }
    }

    /// A fetch carrying no body names a revision nobody has read: landing
    /// the create there as agreed would let a push gated on it overwrite
    /// an edit made before the fetch (SYNC §6). The binding is conflicted
    /// at that revision, its base naming no body, for the upgrade to fetch.
    #[test]
    fn an_unread_fetch_landing_a_mutable_create_conflicts() {
        let ops = land_mutable(PimdirTier::Meta, None);

        let landed = upserted(&ops, "7").expect("the landed create");
        assert_eq!(landed.status, PimdirStatus::Conflict);
        assert_eq!(landed.conflict_revision.as_deref(), Some("r1"));
        assert_eq!(landed.conflict_object, None);
        assert_eq!(landed.object, Some(PimdirHash::from("h-c")), "kept");
        let base = landed.base.as_ref().expect("a base");
        assert_eq!(base.revision.as_deref(), Some("r1"));
        assert_eq!(base.object, None, "the body at r1 is unknown");
    }

    /// A fetched body other than the staged one is the both-changed case,
    /// recorded as the divergence's body, the upgrade knowing no source
    /// policy (SYNC §6).
    #[test]
    fn a_fetched_body_other_than_the_create_conflicts() {
        let ops = land_mutable(PimdirTier::Full, Some("h-r"));

        let landed = upserted(&ops, "7").expect("the landed create");
        assert_eq!(landed.status, PimdirStatus::Conflict);
        assert_eq!(landed.conflict_revision.as_deref(), Some("r1"));
        assert_eq!(landed.conflict_object, Some(PimdirHash::from("h-r")));
        assert_eq!(landed.object, Some(PimdirHash::from("h-c")), "kept");
        assert_eq!(landed.base.as_ref().and_then(|b| b.object.as_ref()), None);
    }

    /// The staged body fetched back is the add whose record was lost,
    /// landed: agreed, clean.
    #[test]
    fn a_fetched_body_equal_to_the_create_lands_it_clean() {
        let ops = land_mutable(PimdirTier::Full, Some("h-c"));

        let landed = upserted(&ops, "7").expect("the landed create");
        assert_eq!(landed.status, PimdirStatus::Clean);
        assert_eq!(landed.conflict_revision, None);
        let base = landed.base.as_ref().expect("a base");
        assert_eq!(base.revision.as_deref(), Some("r1"));
        assert_eq!(base.object, Some(PimdirHash::from("h-c")));
    }
    /// A hint a based binding holds is a second copy, minted as before.
    #[test]
    fn a_hint_held_by_a_based_binding_is_still_minted() {
        let ops = upgrade_twins(
            &["7"],
            "m1",
            vec![row("7", None, PimdirLevel::Meta)],
            vec![based("u1", "m1", None)],
        );

        assert_eq!(links(&ops), BTreeMap::from([("7", Some("dup:m1#7"))]));
        assert!(
            !ops.iter()
                .any(|op| matches!(op, PimdirWriteOp::DropPlacement { .. })),
            "nothing is superseded: {ops:?}",
        );
    }

    /// A source is free to spell its own identity like a minted key.
    #[test]
    fn a_mint_never_takes_a_key_the_collection_holds() {
        let ops = upgrade_twins(
            &["u2"],
            "m1",
            vec![row("u2", None, PimdirLevel::Meta)],
            vec![
                row("u1", Some("m1"), PimdirLevel::Meta),
                row("u3", Some("dup:m1#u2"), PimdirLevel::Meta),
            ],
        );

        assert_eq!(
            links(&ops),
            BTreeMap::from([("u2", Some("dup:dup:m1#u2#u2"))]),
            "the copy takes a key of its own rather than u3's",
        );
    }

    #[test]
    fn a_meta_fetch_keeps_a_body_holding_row_full() {
        let mut stored = row("1", Some("msg-a"), PimdirLevel::Full);
        stored.object = Some(PimdirHash::from("h1"));
        let loaded = PimdirLoaded {
            placements: vec![stored],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("1")], PimdirTier::Meta);
        let _ = up.resume(None);
        let _ = up.resume(Some(Answer::Load(loaded)));

        let items = vec![PimdirFetchedItem {
            sort_key: Default::default(),
            handle: PimdirHandle::from("1"),
            link_id: PimdirLinkId::from("msg-a"),
            summary: Some(crate::summary::stub("hdr")),
            body: None,
            revision: None,
        }];
        let ops = match up.resume(Some(Answer::Fetch(items))) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write, got {state:?}"),
        };

        let upserted = ops
            .iter()
            .find_map(|op| match op {
                PimdirWriteOp::UpsertPlacement(p) => Some(p),
                _ => None,
            })
            .expect("the summarised placement");
        assert_eq!(upserted.level, PimdirLevel::Full);
        assert_eq!(upserted.summary, Some(crate::summary::stub("hdr")));
    }

    #[test]
    fn a_persisted_body_stores_the_object_without_bytes() {
        let loaded = PimdirLoaded {
            placements: vec![row("1", Some("msg-b"), PimdirLevel::Meta)],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("1")], PimdirTier::Full);
        let _ = up.resume(None);
        let _ = up.resume(Some(Answer::Load(loaded)));
        let _ = up.resume(Some(Answer::Lookup(BTreeMap::new())));

        let items = vec![PimdirFetchedItem {
            sort_key: Default::default(),
            handle: PimdirHandle::from("1"),
            link_id: PimdirLinkId::from("msg-b"),
            summary: Some(crate::summary::stub("hdr")),
            body: Some(PimdirFetchedBody::Persisted {
                hash: PimdirHash::from("h-b"),
                size: 4096,
            }),
            revision: None,
        }];
        let ops = match up.resume(Some(Answer::Fetch(items))) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write, got {state:?}"),
        };
        match &ops[0] {
            PimdirWriteOp::StoreObject { object, body } => {
                assert_eq!(object.hash, PimdirHash::from("h-b"));
                assert_eq!(object.size, 4096, "size comes from the report, not bytes");
                assert!(body.is_none(), "no bytes: the fetch already persisted them");
            }
            other => panic!("expected StoreObject, got {other:?}"),
        }
        assert!(matches!(
            &ops[1],
            PimdirWriteOp::UpsertPlacement(p)
                if p.object == Some(PimdirHash::from("h-b")) && p.level == PimdirLevel::Full
        ));
    }

    #[test]
    fn full_fetch_stamps_the_base_revision_and_object() {
        let mut placement = row("1", Some("msg-b"), PimdirLevel::Meta);
        placement.base = Some(PimdirBase {
            flags: PimdirFlags::default(),
            revision: None,
            object: None,
        });
        let loaded = PimdirLoaded {
            placements: vec![placement],
            checkpoint: None,
            ..Default::default()
        };

        let mut up = stepped("inbox", vec![PimdirHandle::from("1")], PimdirTier::Full);
        let _ = up.resume(None);
        let _ = up.resume(Some(Answer::Load(loaded)));
        let _ = up.resume(Some(Answer::Lookup(BTreeMap::new())));

        let items = vec![PimdirFetchedItem {
            sort_key: Default::default(),
            handle: PimdirHandle::from("1"),
            link_id: PimdirLinkId::from("msg-b"),
            summary: Some(crate::summary::stub("hdr")),
            body: Some(PimdirFetchedBody::Inline {
                hash: PimdirHash::from("h-b"),
                bytes: b"body".to_vec(),
            }),
            revision: Some("r7".into()),
        }];
        let ops = match up.resume(Some(Answer::Fetch(items))) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write, got {state:?}"),
        };

        let patched = ops
            .iter()
            .find_map(|op| match op {
                PimdirWriteOp::UpsertPlacement(p) => Some(p),
                _ => None,
            })
            .expect("an upserted placement");
        let base = patched.base.as_ref().expect("a base");
        assert_eq!(base.revision.as_deref(), Some("r7"));
        assert_eq!(base.object, Some(PimdirHash::from("h-b")));
        assert_eq!(patched.object, Some(PimdirHash::from("h-b")));
    }

    #[test]
    fn meta_upgrade_fetches_headers() {
        let loaded = PimdirLoaded {
            placements: vec![row("1", None, PimdirLevel::Meta)],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("1")], PimdirTier::Meta);
        let _ = up.resume(None);

        match up.resume(Some(Answer::Load(loaded))) {
            Step::Ask(Ask::Fetch { tier, .. }) => {
                assert_eq!(tier, PimdirTier::Meta);
            }
            state => panic!("expected a fetch Meta, got {state:?}"),
        }
    }

    #[test]
    fn already_full_completes_without_work() {
        let mut placement = row("1", Some("x"), PimdirLevel::Full);
        placement.object = Some(PimdirHash::from("h1"));
        let loaded = PimdirLoaded {
            placements: vec![placement],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("1")], PimdirTier::Full);
        let _ = up.resume(None);

        match up.resume(Some(Answer::Load(loaded))) {
            Step::Done(report) => assert_eq!(report.upgraded, 0),
            state => panic!("expected Complete(Ok), got {state:?}"),
        }
    }

    /// Else a row recorded full with no body would be skipped forever.
    #[test]
    fn a_full_row_holding_no_body_is_upgraded_again() {
        let loaded = PimdirLoaded {
            placements: vec![row("1", None, PimdirLevel::Full)],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("1")], PimdirTier::Full);
        let _ = up.resume(None);

        match up.resume(Some(Answer::Load(loaded))) {
            Step::Ask(Ask::Fetch { handles, .. }) => {
                assert_eq!(handles, vec![PimdirHandle::from("1")]);
            }
            state => panic!("expected a fetch, got {state:?}"),
        }
    }

    #[test]
    fn a_meta_row_holding_no_summary_is_upgraded_again() {
        let loaded = PimdirLoaded {
            placements: vec![row("1", None, PimdirLevel::Meta)],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("1")], PimdirTier::Meta);
        let _ = up.resume(None);

        match up.resume(Some(Answer::Load(loaded))) {
            Step::Ask(Ask::Fetch { handles, .. }) => {
                assert_eq!(handles, vec![PimdirHandle::from("1")]);
            }
            state => panic!("expected a fetch, got {state:?}"),
        }
    }

    #[test]
    fn unknown_handle_completes_without_work() {
        let loaded = PimdirLoaded {
            placements: vec![row("1", None, PimdirLevel::Meta)],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("nope")], PimdirTier::Meta);
        let _ = up.resume(None);

        match up.resume(Some(Answer::Load(loaded))) {
            Step::Done(report) => assert_eq!(report.upgraded, 0),
            state => panic!("expected Complete(Ok), got {state:?}"),
        }
    }

    #[test]
    fn full_without_link_ids_fetches_directly() {
        let loaded = PimdirLoaded {
            placements: vec![row("1", None, PimdirLevel::Meta)],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("1")], PimdirTier::Full);
        let _ = up.resume(None);

        match up.resume(Some(Answer::Load(loaded))) {
            Step::Ask(Ask::Fetch { tier, handles, .. }) => {
                assert_eq!(tier, PimdirTier::Full);
                assert_eq!(handles, vec![PimdirHandle::from("1")]);
            }
            state => panic!("expected a fetch Full, got {state:?}"),
        }
    }

    #[test]
    fn fetched_unknown_handle_is_skipped() {
        let loaded = PimdirLoaded {
            placements: vec![row("1", None, PimdirLevel::Meta)],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("1")], PimdirTier::Meta);
        let _ = up.resume(None);
        let _ = up.resume(Some(Answer::Load(loaded)));

        let items = vec![PimdirFetchedItem {
            sort_key: Default::default(),
            handle: PimdirHandle::from("ghost"),
            link_id: PimdirLinkId::from("msg-x"),
            summary: Some(crate::summary::stub("hdr")),
            body: None,
            revision: None,
        }];
        let ops = match up.resume(Some(Answer::Fetch(items))) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write, got {state:?}"),
        };
        assert!(ops.is_empty(), "nothing to write: {ops:?}");

        match up.resume(Some(Answer::Write)) {
            Step::Done(report) => assert_eq!(report.upgraded, 0),
            state => panic!("expected Complete(Ok), got {state:?}"),
        }
    }

    #[test]
    fn full_mixes_dedup_hits_and_fetch_misses() {
        crate::testlog::init();
        let loaded = PimdirLoaded {
            placements: vec![
                row("1", Some("msg-a"), PimdirLevel::Meta),
                row("2", Some("msg-b"), PimdirLevel::Meta),
            ],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped(
            "inbox",
            vec![PimdirHandle::from("1"), PimdirHandle::from("2")],
            PimdirTier::Full,
        );
        let _ = up.resume(None);
        let _ = up.resume(Some(Answer::Load(loaded)));

        let mut known = BTreeMap::new();
        known.insert(PimdirLinkId::from("msg-a"), held("h-a"));

        let handles = match up.resume(Some(Answer::Lookup(known))) {
            Step::Ask(Ask::Fetch { handles, .. }) => handles,
            state => panic!("expected a fetch for the miss, got {state:?}"),
        };
        assert_eq!(
            handles,
            vec![PimdirHandle::from("2")],
            "only the miss fetches"
        );

        let items = vec![PimdirFetchedItem {
            sort_key: Default::default(),
            handle: PimdirHandle::from("2"),
            link_id: PimdirLinkId::from("msg-b"),
            summary: Some(crate::summary::stub("hdr")),
            body: Some(PimdirFetchedBody::Inline {
                hash: PimdirHash::from("h-b"),
                bytes: b"body".to_vec(),
            }),
            revision: None,
        }];
        let _ = up.resume(Some(Answer::Fetch(items)));

        let report = match up.resume(Some(Answer::Write)) {
            Step::Done(report) => report,
            state => panic!("expected Complete(Ok), got {state:?}"),
        };
        assert_eq!(report.upgraded, 2);
        assert_eq!(report.deduped, 1);
        assert_eq!(report.fetched, 1);
    }

    /// A placement reconciled once: based, summarised, at `revision`.
    fn based(handle: &str, link: &str, revision: Option<&str>) -> PimdirPlacement {
        let mut placement = row(handle, Some(link), PimdirLevel::Meta);
        placement.base = Some(PimdirBase {
            flags: PimdirFlags::default(),
            revision: revision.map(String::from),
            object: None,
        });
        placement
    }

    /// Runs a full upgrade of one placement past the link lookup.
    ///
    /// The lookup is answered with `known`.
    fn upgrade_with_lookup(
        placement: PimdirPlacement,
        known: BTreeMap<PimdirLinkId, PimdirHash>,
    ) -> Step<PimdirUpgradeReport> {
        let known: BTreeMap<PimdirLinkId, Vec<PimdirHeldObject>> = known
            .into_iter()
            .map(|(link, hash)| (link, held(hash.as_str())))
            .collect();
        let handle = placement.handle.clone();
        let loaded = PimdirLoaded {
            placements: vec![placement],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![handle], PimdirTier::Full);
        let _ = up.resume(None);

        match up.resume(Some(Answer::Load(loaded))) {
            Step::Ask(Ask::Lookup(_)) => up.resume(Some(Answer::Lookup(known))),
            state => state,
        }
    }

    /// A base left behind would read as a local edit on every sync.
    #[test]
    fn a_deduped_body_rebases_so_the_placement_reads_clean() {
        let known = BTreeMap::from([(PimdirLinkId::from("msg-a"), PimdirHash::from("h-a"))]);

        let ops = match upgrade_with_lookup(based("2", "msg-a", None), known) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write (no fetch), got {state:?}"),
        };
        let PimdirWriteOp::UpsertPlacement(placement) = &ops[0] else {
            panic!("expected UpsertPlacement, got {:?}", ops[0]);
        };

        assert_eq!(placement.object, Some(PimdirHash::from("h-a")));
        assert_eq!(placement.level, PimdirLevel::Full);
        assert_eq!(
            placement.base.as_ref().and_then(|base| base.object.clone()),
            Some(PimdirHash::from("h-a")),
            "the base holds the linked body, so nothing reads as edited"
        );
    }

    /// Runs a full upgrade of a placement stating the server object id
    /// `stated` past a lookup answering a holder stating `holder`.
    fn upgrade_with_ids(stated: Option<&str>, holder: Option<&str>) -> Step<PimdirUpgradeReport> {
        let mut placement = based("2", "msg-a", None);
        placement.server_object_id = stated.map(String::from);
        let mut held = held("h-a");
        held[0].server_object_id = holder.map(String::from);
        let known = BTreeMap::from([(PimdirLinkId::from("msg-a"), held)]);
        let loaded = PimdirLoaded {
            placements: vec![placement],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![PimdirHandle::from("2")], PimdirTier::Full);
        let _ = up.resume(None);
        match up.resume(Some(Answer::Load(loaded))) {
            Step::Ask(Ask::Lookup(_)) => up.resume(Some(Answer::Lookup(known))),
            state => state,
        }
    }

    /// Two contents the source names apart are never one body (SYNC §6):
    /// another server object id fetches, an equal one links, and one
    /// stated on a side alone leaves the agreement to decide.
    #[test]
    fn a_body_links_only_under_an_equal_server_object_id() {
        match upgrade_with_ids(Some("M-1"), Some("M-2")) {
            Step::Ask(Ask::Fetch { handles, .. }) => {
                assert_eq!(handles, vec![PimdirHandle::from("2")]);
            }
            state => panic!("expected a fetch, got {state:?}"),
        }
        for (stated, holder) in [
            (Some("M-1"), Some("M-1")),
            (Some("M-1"), None),
            (None, Some("M-2")),
        ] {
            match upgrade_with_ids(stated, holder) {
                Step::Ask(Ask::Write(_)) => {}
                state => panic!("{stated:?} {holder:?}: expected a write, got {state:?}"),
            }
        }
    }

    #[test]
    fn a_mutable_placement_is_fetched_rather_than_linked() {
        let known = BTreeMap::from([(PimdirLinkId::from("uid:card-1"), PimdirHash::from("h-a"))]);

        let state = upgrade_with_lookup(based("card-1.vcf", "uid:card-1", Some("etag-1")), known);

        match state {
            Step::Ask(Ask::Fetch { handles, tier, .. }) => {
                assert_eq!(tier, PimdirTier::Full);
                assert_eq!(handles, vec![PimdirHandle::from("card-1.vcf")]);
            }
            state => panic!("expected a fetch, got {state:?}"),
        }
    }

    /// A based, mutable card holding the local side of a divergence.
    fn conflicted(conflict_object: Option<&str>) -> PimdirPlacement {
        let mut placement = based("card-1.vcf", "uid:card-1", Some("etag-1"));
        placement.object = Some(PimdirHash::from("h-local"));
        placement.level = PimdirLevel::Full;
        placement.status = PimdirStatus::Conflict;
        placement.conflict_revision = Some(String::from("etag-2"));
        placement.conflict_object = conflict_object.map(PimdirHash::from);
        placement
    }

    /// Runs a full upgrade of one placement up to its request after the load.
    fn upgrade_full(placement: PimdirPlacement) -> (Upgrade, Step<PimdirUpgradeReport>) {
        let handle = placement.handle.clone();
        let loaded = PimdirLoaded {
            placements: vec![placement],
            checkpoint: None,
            ..Default::default()
        };
        let mut up = stepped("inbox", vec![handle], PimdirTier::Full);
        let _ = up.resume(None);
        let state = up.resume(Some(Answer::Load(loaded)));

        (up, state)
    }

    /// It reads full and holds a body, so the level rule would skip it.
    #[test]
    fn a_conflicted_placement_asks_for_the_diverging_body() {
        let (_up, state) = upgrade_full(conflicted(None));

        match state {
            Step::Ask(Ask::Fetch { handles, tier, .. }) => {
                assert_eq!(tier, PimdirTier::Full);
                assert_eq!(handles, vec![PimdirHandle::from("card-1.vcf")]);
            }
            state => panic!("expected a fetch, got {state:?}"),
        }

        let (_up, state) = upgrade_full(conflicted(Some("h-remote")));

        match state {
            Step::Done(report) => assert_eq!(report.fetched, 0),
            state => panic!("expected Complete(Ok), got {state:?}"),
        }
    }

    /// Read as the local body, it would drop the edit under conflict.
    #[test]
    fn a_fetched_body_lands_as_the_conflict_object() {
        let (mut up, _state) = upgrade_full(conflicted(None));

        let items = vec![PimdirFetchedItem {
            handle: PimdirHandle::from("card-1.vcf"),
            link_id: PimdirLinkId::from("uid:card-1"),
            summary: Some(crate::summary::stub("remote")),
            sort_key: Default::default(),
            body: Some(PimdirFetchedBody::Inline {
                hash: PimdirHash::from("h-remote"),
                bytes: b"remote".to_vec(),
            }),
            revision: Some(String::from("etag-2")),
        }];

        let ops = match up.resume(Some(Answer::Fetch(items))) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write, got {state:?}"),
        };
        let PimdirWriteOp::UpsertPlacement(placement) = &ops[1] else {
            panic!("expected UpsertPlacement, got {:?}", ops[1]);
        };

        assert_eq!(
            placement.conflict_object,
            Some(PimdirHash::from("h-remote"))
        );
        assert_eq!(
            placement.object,
            Some(PimdirHash::from("h-local")),
            "the local side of the divergence is untouched"
        );
        assert_eq!(
            placement
                .base
                .as_ref()
                .and_then(|base| base.revision.clone()),
            Some(String::from("etag-1")),
            "nor does the fetch rebase what it never merged"
        );
    }

    /// A body fetched at the base's own revision, differing from the one
    /// the base holds, under a local edit: read by the revision alone it
    /// would land as the base, the edit then pushed over it unread.
    #[test]
    fn a_body_fetched_at_the_base_revision_over_an_edit_conflicts() {
        let mut placement = based("card-1.vcf", "uid:card-1", Some("etag-1"));
        placement.object = Some(PimdirHash::from("h-local"));
        placement.status = PimdirStatus::Dirty;
        if let Some(base) = &mut placement.base {
            base.object = Some(PimdirHash::from("h-base"));
        }
        let (mut up, state) = upgrade_full(placement);
        if let Step::Ask(Ask::Lookup(_)) = state {
            let _ = up.resume(Some(Answer::Lookup(BTreeMap::new())));
        }

        let items = vec![PimdirFetchedItem {
            handle: PimdirHandle::from("card-1.vcf"),
            link_id: PimdirLinkId::from("uid:card-1"),
            summary: Some(crate::summary::stub("remote")),
            sort_key: Default::default(),
            body: Some(PimdirFetchedBody::Inline {
                hash: PimdirHash::from("h-remote"),
                bytes: b"remote".to_vec(),
            }),
            revision: Some(String::from("etag-1")),
        }];
        let ops = match up.resume(Some(Answer::Fetch(items))) {
            Step::Ask(Ask::Write(ops)) => ops,
            state => panic!("expected a write, got {state:?}"),
        };
        let patched = ops
            .iter()
            .find_map(|op| match op {
                PimdirWriteOp::UpsertPlacement(p) => Some(p),
                _ => None,
            })
            .expect("an upserted placement");

        assert_eq!(patched.status, PimdirStatus::Conflict);
        assert_eq!(patched.conflict_revision.as_deref(), Some("etag-1"));
        assert_eq!(patched.conflict_object, Some(PimdirHash::from("h-remote")));
        assert_eq!(patched.object, Some(PimdirHash::from("h-local")));
        let base = patched.base.as_ref().expect("a base");
        assert_eq!(base.object, Some(PimdirHash::from("h-base")));
    }
}
