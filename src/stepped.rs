//! # Test stepper
//!
//! A verb run request by request, so a test answers each one itself and
//! reads what comes next.

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::{future::Future, pin::Pin};

use io_free::{
    driver::{CoroutineState, Driver},
    io::Io,
};

use crate::{
    change::{PimdirChange, PimdirWriteOp},
    collection::PimdirCollectionId,
    coroutine::{
        PimdirEngine, PimdirEngineOutput, PimdirEngineYield, PimdirRemoteOutput, PimdirRemoteYield,
        PimdirStoreOutput, PimdirStoreYield, PimdirWritten,
    },
    load::{PimdirLoadSelection, PimdirLoaded},
    object::{PimdirHash, PimdirHeldObject},
    placement::{PimdirHandle, PimdirLinkId},
    remote::{PimdirEnumerate, PimdirEnumerated, PimdirFetchedItem, PimdirPushResult, PimdirTier},
};

/// A request of either seam.
#[derive(Debug)]
pub(crate) enum Ask {
    Load {
        collection: PimdirCollectionId,
        selection: PimdirLoadSelection,
    },
    Lookup(Vec<PimdirLinkId>),
    Verify(Vec<PimdirHash>),
    Write(Vec<PimdirWriteOp>),
    Enumerate {
        request: PimdirEnumerate,
    },
    Fetch {
        handles: Vec<PimdirHandle>,
        tier: PimdirTier,
    },
    Push {
        changes: Vec<PimdirChange>,
    },
}

/// The answer of the [`Ask`] of the same name.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Answer {
    Load(PimdirLoaded),
    Lookup(BTreeMap<PimdirLinkId, Vec<PimdirHeldObject>>),
    Verified(BTreeSet<PimdirHash>),
    /// A write recording nothing beyond its ops.
    Write,
    Enumerate(PimdirEnumerated),
    Fetch(Vec<PimdirFetchedItem>),
    Push(Vec<PimdirPushResult>),
}

/// Where a step left the verb.
#[derive(Debug)]
pub(crate) enum Step<T> {
    Ask(Ask),
    Done(T),
}

/// A verb under way.
pub(crate) struct Stepped<'a, T> {
    driver: Driver<'a, PimdirEngine, dyn Future<Output = T> + 'a>,
}

impl<'a, T: 'a> Stepped<'a, T> {
    /// Builds the verb over the token it is handed, leaked: a test runs
    /// few of them.
    pub(crate) fn new<F: Future<Output = T> + 'a>(
        engine: impl FnOnce(Io<PimdirEngine>) -> F,
    ) -> Self {
        let engine: Pin<Box<dyn Future<Output = T> + 'a>> = Box::pin(engine(Io::new()));
        let engine = Box::leak(Box::new(engine));
        Self {
            driver: Driver::new(engine.as_mut()),
        }
    }

    /// Answers the last request, `None` on the first call, and runs to the
    /// next one.
    pub(crate) fn resume(&mut self, answer: Option<Answer>) -> Step<T> {
        let store = PimdirEngineOutput::Store;
        let remote = PimdirEngineOutput::Remote;
        let output = answer.map(|answer| match answer {
            Answer::Load(loaded) => store(PimdirStoreOutput::Load(loaded)),
            Answer::Lookup(held) => store(PimdirStoreOutput::Lookup(held)),
            Answer::Verified(sound) => store(PimdirStoreOutput::Verify(sound)),
            Answer::Write => store(PimdirStoreOutput::Write(PimdirWritten::default())),
            Answer::Enumerate(listed) => remote(PimdirRemoteOutput::Enumerate(listed)),
            Answer::Fetch(items) => remote(PimdirRemoteOutput::Fetch(items)),
            Answer::Push(results) => remote(PimdirRemoteOutput::Push(results)),
        });

        let request = match self.driver.resume(output) {
            CoroutineState::Yielded(request) => request,
            CoroutineState::Complete(out) => return Step::Done(out),
            _ => unreachable!("no verb peeks at a stream"),
        };
        Step::Ask(match request {
            PimdirEngineYield::Store(PimdirStoreYield::Load(params)) => Ask::Load {
                collection: params.collection,
                selection: params.selection,
            },
            PimdirEngineYield::Store(PimdirStoreYield::Lookup(links)) => Ask::Lookup(links),
            PimdirEngineYield::Store(PimdirStoreYield::Verify(hashes)) => Ask::Verify(hashes),
            PimdirEngineYield::Store(PimdirStoreYield::Write(ops)) => Ask::Write(ops),
            PimdirEngineYield::Remote(PimdirRemoteYield::Enumerate(params)) => Ask::Enumerate {
                request: params.request,
            },
            PimdirEngineYield::Remote(PimdirRemoteYield::Fetch(params)) => Ask::Fetch {
                handles: params.handles,
                tier: params.tier,
            },
            PimdirEngineYield::Remote(PimdirRemoteYield::Push(params)) => Ask::Push {
                changes: params.changes,
            },
        })
    }
}
