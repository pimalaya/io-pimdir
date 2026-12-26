//! # The runner
//!
//! Runs a verb to completion (SYNC §1): the store's requests are served
//! by this store, the remote's by the consumer's [`PimdirRemote`]. A
//! runner of its own, one serving the remote over JNI say, pumps the verb
//! itself and hands the store's requests to [`serve`].
//!
//! [`serve`]: PimdirSourceStore::serve

use core::{convert::Infallible, error, fmt, pin::pin};

use alloc::vec::Vec;

use io_free::{
    buffer::ReadBufferNone,
    io::Io,
    pump::{Pump, PumpState},
};

use crate::{
    client::{PimdirError, PimdirRunning, PimdirSourceStore, write::Staging},
    collection::PimdirCollectionId,
    coroutine::{
        PimdirEngine, PimdirEngineOutput, PimdirEngineYield, PimdirListingError,
        PimdirRemoteOutput, PimdirRemoteYield, PimdirStoreOutput, PimdirStoreSeam,
        PimdirStoreYield,
    },
    load::PimdirLoaded,
    mutate::{
        PimdirMutateError, PimdirMutateParams, PimdirMutateReport, PimdirMutation, pimdir_mutate,
    },
    open::pimdir_open,
    placement::PimdirHandle,
    rekey::{PimdirRekeyReport, pimdir_rekey},
    remote::{PimdirRemote, PimdirTier},
    sync::{PimdirSyncOptions, PimdirSyncParams, PimdirSyncReport, pimdir_sync},
    upgrade::{PimdirUpgradeOptions, PimdirUpgradeParams, PimdirUpgradeReport, pimdir_upgrade},
};

/// Why a run stopped short of its report.
#[derive(Debug)]
pub enum PimdirRunError<R, C> {
    /// The store refused a load or a write.
    Store(PimdirError),
    /// The remote seam failed.
    Remote(R),
    /// The verb itself failed.
    Coroutine(C),
}

impl<R: fmt::Display, C: fmt::Display> fmt::Display for PimdirRunError<R, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(err) => write!(f, "Pimdir store failed: {err}"),
            Self::Remote(err) => write!(f, "Pimdir remote failed: {err}"),
            Self::Coroutine(err) => write!(f, "Pimdir engine failed: {err}"),
        }
    }
}

impl<R: fmt::Display + fmt::Debug, C: fmt::Display + fmt::Debug> error::Error
    for PimdirRunError<R, C>
{
}

impl<R, C> From<PimdirError> for PimdirRunError<R, C> {
    fn from(err: PimdirError) -> Self {
        Self::Store(err)
    }
}

impl PimdirSourceStore {
    /// Counts a verb in flight until the guard drops, for a runner of its
    /// own pumping a verb through [`serve`](Self::serve): taken before
    /// the first resume and held to the last, as [`run`](Self::run)
    /// holds it, so the collector never takes a body one chunk streamed
    /// and the next attaches (STORAGE §5).
    ///
    /// Waits out a collection of this process: the count is raised under
    /// the writer lock held shared, so a collector never runs beside a
    /// verb it did not see. The collector called while the guard is held,
    /// by this thread or another, refuses as [`PimdirError::InFlight`].
    pub fn running(&self) -> PimdirRunning {
        self.store.lock.running()
    }

    /// Answers one request of the store seam.
    pub fn serve(
        &mut self,
        request: PimdirStoreYield,
    ) -> Result<PimdirStoreOutput<'static>, PimdirError> {
        Ok(match request {
            PimdirStoreYield::Load(params) => {
                PimdirStoreOutput::Load(self.load(&params.collection, &params.selection)?)
            }
            PimdirStoreYield::Lookup(links) => {
                PimdirStoreOutput::Lookup(self.lookup_objects(&links)?)
            }
            PimdirStoreYield::Verify(hashes) => PimdirStoreOutput::Verify(self.verify(&hashes)?),
            PimdirStoreYield::Write(ops) => PimdirStoreOutput::Write(self.write(ops)?),
        })
    }

    /// Runs a verb to completion through this store and `remote`, `engine`
    /// building it over the token it is handed.
    ///
    /// The verb counts as in flight for the whole run, so the collector
    /// never takes a body one chunk streamed and the next attaches
    /// (STORAGE §5). It is dropped at the first failure of either seam,
    /// what landed staying.
    pub fn run<F, Fut, T, E, R>(
        &mut self,
        engine: F,
        remote: &mut R,
    ) -> Result<T, PimdirRunError<R::Error, E>>
    where
        F: FnOnce(Io<PimdirEngine>) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        R: PimdirRemote,
    {
        let _running = self.running();
        let engine = pin!(engine(Io::new()));
        let mut pump = Pump::<PimdirEngine, _, _>::new(engine, ReadBufferNone::default());

        loop {
            let (request, answer) = match pump.resume() {
                PumpState::Complete(out) => return out.map_err(PimdirRunError::Coroutine),
                PumpState::Yielded { request, answer } => (request, answer),
            };
            answer.reply(match request {
                PimdirEngineYield::Store(request) => {
                    PimdirEngineOutput::Store(self.serve(request)?)
                }
                PimdirEngineYield::Remote(request) => PimdirEngineOutput::Remote(
                    serve_remote(remote, request).map_err(PimdirRunError::Remote)?,
                ),
            });
        }
    }

    /// Opens a collection fully offline: its projection for this source.
    pub fn open_collection(
        &mut self,
        collection: impl Into<PimdirCollectionId>,
    ) -> Result<PimdirLoaded, PimdirRunError<Infallible, Infallible>> {
        self.run_offline(
            async |io| Ok(pimdir_open(io, collection.into()).await),
            None,
        )
    }

    /// Raises `handles` in `collection` to `tier`, linking bodies the
    /// store already holds before fetching (SYNC §6), and settling a
    /// divergence whose body it fetches by the source's policy, `opts`
    /// (`(&sync_options).into()` for the options the source syncs under).
    pub fn upgrade<R: PimdirRemote>(
        &mut self,
        collection: impl Into<PimdirCollectionId>,
        handles: Vec<PimdirHandle>,
        tier: PimdirTier,
        opts: PimdirUpgradeOptions,
        remote: &mut R,
    ) -> Result<PimdirUpgradeReport, PimdirRunError<R::Error, Infallible>> {
        let mut params = PimdirUpgradeParams::new(collection, handles, tier);
        params.options = opts;
        self.run(async |io| Ok(pimdir_upgrade(io, params).await), remote)
    }

    /// Stages a local edit with no network (SYNC §7).
    ///
    /// A copy or a move into a collection this source does not sync
    /// stages its create under the source an `add` there runs as, the
    /// target loaded and written as that source, in the transaction of
    /// the move's tombstone; one into a collection no source syncs is
    /// refused ([`PimdirMutateError::Unsynced`]).
    pub fn mutate(
        &mut self,
        collection: impl Into<PimdirCollectionId>,
        mutation: PimdirMutation,
    ) -> Result<PimdirMutateReport, PimdirRunError<Infallible, PimdirMutateError>> {
        let sources = match mutation.create_target() {
            Some(target) => self
                .collection_sources(target)
                .map_err(PimdirRunError::Store)?,
            None => Vec::new(),
        };
        let staging = mutation
            .create_target()
            .and_then(|target| Staging::of(&self.source, &self.source, target, &sources));
        let mut params = PimdirMutateParams::new(collection, mutation);
        params.syncs_target = sources.contains(&self.source.0);
        params.target_synced = !sources.is_empty();
        self.run_offline(|io| pimdir_mutate(io, params), staging.as_ref())
    }

    /// Runs a verb asking no remote, the loads of `staging`'s target and
    /// the writes made as the source it stages under.
    fn run_offline<F, Fut, T, E>(
        &mut self,
        engine: F,
        staging: Option<&Staging>,
    ) -> Result<T, PimdirRunError<Infallible, E>>
    where
        F: FnOnce(Io<PimdirStoreSeam>) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let _running = self.running();
        let engine = pin!(engine(Io::new()));
        let mut pump = Pump::<PimdirStoreSeam, _, _>::new(engine, ReadBufferNone::default());

        loop {
            let (request, answer) = match pump.resume() {
                PumpState::Complete(out) => return out.map_err(PimdirRunError::Coroutine),
                PumpState::Yielded { request, answer } => (request, answer),
            };
            answer.reply(match (request, staging) {
                (PimdirStoreYield::Load(params), Some(staging))
                    if params.collection == staging.target =>
                {
                    PimdirStoreOutput::Load(self.load_as(
                        &staging.source,
                        &params.collection,
                        &params.selection,
                    )?)
                }
                (PimdirStoreYield::Write(ops), Some(staging)) => {
                    PimdirStoreOutput::Write(self.write_staged(ops, Some(staging))?)
                }
                (request, _) => self.serve(request)?,
            });
        }
    }

    /// Reconciles a collection with its remote (SYNC §5).
    ///
    /// Whether the collection is bound by other sources is settled here
    /// from the store's bindings, what the engine cannot know: a delete
    /// the rights refuse is then held rather than reverted, a revert
    /// reading as a resurrection beside another source. Whether the
    /// remote's checkpoint is bound to a scope is the remote's own
    /// [`PimdirRemote::scope_bound`], and the heads it lists while a round
    /// is open its own [`PimdirRemote::heads`]. A bounded scope on a
    /// collection of another kind than mail is refused, naming the kind
    /// ([`PimdirError::Scope`]), and a bound in another shape than a
    /// summary `date` ([`PimdirError::ScopeBound`]).
    ///
    /// The pages that landed before a remote failure stay landed; a
    /// runner wanting their report [`run`](Self::run)s [`pimdir_sync`]
    /// itself and reads the report it lent.
    pub fn sync<R: PimdirRemote>(
        &mut self,
        collection: impl Into<PimdirCollectionId>,
        opts: PimdirSyncOptions,
        remote: &mut R,
    ) -> Result<PimdirSyncReport, PimdirRunError<R::Error, PimdirListingError>> {
        let mut params = self.prepare_sync(collection, opts, remote.scope_bound())?;
        params.heads = remote.heads();
        let mut report = PimdirSyncReport::default();
        self.run(|io| pimdir_sync(io, params, &mut report), remote)?;
        Ok(report)
    }

    /// The params [`sync`](Self::sync) runs [`pimdir_sync`] on, for a
    /// runner of its own: the scope checked against the collection's kind,
    /// and whether other sources bind the collection and whether the
    /// remote's checkpoint is bound to a scope stated. A runner of its own
    /// states the heads its remote lists in [`PimdirSyncParams::heads`],
    /// none otherwise.
    pub fn prepare_sync(
        &self,
        collection: impl Into<PimdirCollectionId>,
        opts: PimdirSyncOptions,
        scope_bound: bool,
    ) -> Result<PimdirSyncParams, PimdirError> {
        let collection = collection.into();
        if let Some(bound) = opts.scope.malformed_bound() {
            return Err(PimdirError::ScopeBound(bound.into()));
        }
        if !opts.scope.is_unbounded() {
            let kind = self.collection_kind(&collection)?.unwrap_or_default();
            let mail = kind.split(';').next().unwrap_or_default().trim() == "message/rfc822";
            if !mail {
                return Err(PimdirError::Scope {
                    collection: collection.0,
                    kind,
                });
            }
        }
        let beside_others = self
            .collection_sources(&collection)?
            .iter()
            .any(|source| *source != self.source.0);

        let mut params = PimdirSyncParams::new(collection, opts);
        params.beside_others = beside_others;
        params.scope_bound = scope_bound;
        Ok(params)
    }

    /// Rebuilds a collection onto a new handle space, by link id (SYNC §8).
    ///
    /// A listing leaving more than half of at least 20 based bindings with
    /// no member, or any of them when it names no member or is capped,
    /// parks the rekey, nothing written, unless the caller confirmed the
    /// absences with `accept_absences`
    /// ([`PimdirRekeyReport::parked`]).
    pub fn rekey<R: PimdirRemote>(
        &mut self,
        collection: impl Into<PimdirCollectionId>,
        accept_absences: bool,
        remote: &mut R,
    ) -> Result<PimdirRekeyReport, PimdirRunError<R::Error, PimdirListingError>> {
        let collection = collection.into();
        self.run(|io| pimdir_rekey(io, collection, accept_absences), remote)
    }
}

/// Answers one request of the remote seam.
fn serve_remote<R: PimdirRemote>(
    remote: &mut R,
    request: PimdirRemoteYield,
) -> Result<PimdirRemoteOutput<'static>, R::Error> {
    Ok(match request {
        PimdirRemoteYield::Enumerate(params) => {
            PimdirRemoteOutput::Enumerate(remote.enumerate(&params.collection, params.request)?)
        }
        PimdirRemoteYield::Fetch(params) => PimdirRemoteOutput::Fetch(remote.fetch(
            &params.collection,
            params.handles,
            params.tier,
        )?),
        PimdirRemoteYield::Push(params) => {
            PimdirRemoteOutput::Push(remote.push(&params.collection, params.changes)?)
        }
    })
}
