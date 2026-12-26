//! # Open
//!
//! I/O-free coroutine opening a collection fully offline: one storage
//! read of the placements and checkpoint, handed straight back.

use io_free::io::Io;
use log::{debug, trace};

use crate::{
    collection::PimdirCollectionId,
    coroutine::{PimdirStoreIo, collection_load},
    load::{PimdirLoadSelection, PimdirLoaded},
};

/// Loads `collection` whole from the store, asking no remote.
pub async fn pimdir_open<V: PimdirStoreIo>(
    io: Io<V>,
    collection: PimdirCollectionId,
) -> PimdirLoaded {
    debug!("open collection {}", collection.as_str());
    debug!("load collection from storage");
    let loaded = collection_load(io, &collection, PimdirLoadSelection::All).await;

    debug!("opened collection with {} items", loaded.placements.len());
    trace!("loaded placements: {:?}", loaded.placements);
    loaded
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use crate::{
        collection::PimdirCheckpoint,
        open::*,
        placement::{PimdirFlags, PimdirHandle, PimdirLevel, PimdirPlacement, PimdirStatus},
        stepped::{Answer, Ask, Step, Stepped},
    };

    fn placement(handle: &str) -> PimdirPlacement {
        PimdirPlacement {
            sort_key: Default::default(),
            collection: "inbox".into(),
            handle: PimdirHandle::from(handle),
            link_id: None,
            object: None,
            level: PimdirLevel::Meta,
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

    #[test]
    fn start_yields_load() {
        let mut open = Stepped::new(|io| pimdir_open(io, "inbox".into()));
        match open.resume(None) {
            Step::Ask(Ask::Load { collection, .. }) => {
                assert_eq!(collection.as_str(), "inbox");
            }
            state => panic!("expected a load, got {state:?}"),
        }
    }

    #[test]
    fn load_completes_with_placements() {
        crate::testlog::init();
        let mut open = Stepped::new(|io| pimdir_open(io, "inbox".into()));
        let _ = open.resume(None);

        let loaded = PimdirLoaded {
            placements: vec![placement("1"), placement("2")],
            checkpoint: Some(PimdirCheckpoint(b"tok".to_vec())),
            ..Default::default()
        };
        match open.resume(Some(Answer::Load(loaded))) {
            Step::Done(out) => assert_eq!(out.placements.len(), 2),
            state => panic!("expected Complete(Ok), got {state:?}"),
        }
    }
}
