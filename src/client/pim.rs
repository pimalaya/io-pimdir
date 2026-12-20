//! # PIM backend
//!
//! The io-pim backend of a store: [`PimdirPimConfig`] serves io-pim's
//! capabilities on a [`PimdirPimSession`], the store opened as the session
//! an endpoint keeps, so an application lists, searches, reads and writes
//! a store's mail as it does any binding's.
//!
//! Reads take the lockless reader role with the queue overlaid, so an
//! action the process staged shows on the next read rather than wait for
//! the owner to apply it, and a sync in flight neither blocks the reader
//! nor is blocked by it. Envelopes are built from the stored summaries, no
//! body read, so an item whose body is not local still lists.
//!
//! Writes are staged on the queue for the store's owner to apply and push:
//! the flags of messages, their addition, copy, move and deletion, and,
//! where a source performs them, the creation, renaming and deletion of a
//! mailbox and the send of a message (STORAGE §15). A producer is opened
//! for each batch, the shared lock held for one enqueue.
//!
//! A mailbox is its collection id verbatim (`imap/INBOX`): the id is opaque
//! to the store, so shortening it would guess at the sync's namespacing. A
//! role name (`trash`) addresses the mailbox carrying the role.
//!
//! The operations are methods of the session, for an application to run
//! its own commands on it beside the capabilities. They fail with
//! [`PimdirPimError`], which the capabilities hand over inside io-pim's
//! [`PimError`], as its origin, for the application to reword what names
//! its own configuration or commands.
//!
//! The capabilities block inside their futures: an async application runs
//! them on a thread of its own.

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::{iter, mem, ops::ControlFlow};

use std::{error::Error, fmt, io, path::PathBuf};

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime};
use io_free::io::Io;
use io_pim::{
    capability::{
        PimCapabilities, PimCapability as C, PimSearchOption as O,
        PimSupport::{self, Full, None as Not},
    },
    error::{self as pim, PimError, PimErrorCode},
    mail::{
        envelope::{PimAddress, PimEnvelope, PimEnvelopeList, PimEnvelopeListParams, PimEnvelopes},
        flag::{
            PimFlag, PimFlagIana, PimFlagOp, PimFlagWrite, PimFlagWriteParams, PimFlagged,
            pim_flag_spellings, pim_flags,
        },
        mailbox::{
            PimMailbox, PimMailboxCreate, PimMailboxCreateParams, PimMailboxCreated,
            PimMailboxDelete, PimMailboxDeleteParams, PimMailboxDeleted, PimMailboxList,
            PimMailboxListParams, PimMailboxRename, PimMailboxRenameParams, PimMailboxRenamed,
            PimMailboxRole, PimMailboxes,
        },
        message::{
            PimDeletion, PimMessage, PimMessageAdd, PimMessageAddParams, PimMessageAdded,
            PimMessageCopy, PimMessageCopyParams, PimMessageFileParams, PimMessageGet,
            PimMessageGetParams, PimMessageMove, PimMessageTrash, PimMessagesDeleted,
            PimMessagesDone, PimSubmit, PimSubmitOutput, PimSubmitParams,
        },
        search::{
            PimEnvelopeSearch, PimEnvelopeSearchParams, PimSearchDay, PimSearchFilter,
            PimSearchSort, PimSearchSortKey, pim_envelopes_sort,
        },
        vacation::{PimVacationGet, PimVacationSet},
    },
    session::{PimBackend, PimSession, PimSessionOpen},
};
use log::{info, warn};
use mime::{
    header::marker::{BCC, CC, FROM, SUBJECT, TO},
    tree::{cst::MimeCst, parse::MimeParseOptions},
    value::address::MimeAddressList,
};
use secrecy::SecretString;

use crate::{
    capability,
    client::{
        PimdirError,
        blobs::PimdirBlobs,
        producer::{PimdirEnqueue, PimdirEnqueued, PimdirProducer},
        reader::{
            PimdirCollection, PimdirItem, PimdirMailCursor, PimdirMailFilter, PimdirReader,
            PimdirRoundState,
        },
    },
    codec::{PimdirAction, PimdirActionHandle, PimdirStoreIdentity},
    collection::{self, PimdirCollectionId, PimdirCoverage},
    intent::{self, PimdirSubmit},
    pim::pim_search_hit,
    placement::PimdirFlags,
    search::mail::PimdirMail,
    summary::{
        PimdirAddress, PimdirSummary,
        mail::{self, PimdirMailSummary},
    },
};

/// The mail media type a collection carries to be a mailbox.
pub const MAIL_KIND: &str = "message/rfc822";

/// How many items a keyset page pulls when a whole collection is read.
pub const SCAN_BATCH: usize = 500;

/// The smallest keyset page a filtered search reads, so a sparse match
/// does not cost a query per row.
const WALK_MIN: usize = 64;

/// The sort key of a dated mail: its summary date (STORAGE Annex A.1).
const KEY_FORMAT: &str = "%Y-%m-%dT%H:%M:%SZ";

/// The text of the item error of a message the mailbox does not hold.
const MESSAGE_MISSING: &str = "Message not found in the mailbox";

/// A failure of the backend: a failure of the store, or a refusal of the
/// operation, under the steps it met it in.
///
/// Its [`fmt::Display`] is the store's wording, naming no application; an
/// application rewording what names its own configuration matches on the
/// variants.
#[derive(Debug)]
pub enum PimdirPimError {
    /// The failure `cause` met during the step `text`.
    Context {
        /// The step.
        text: String,
        /// The failure.
        cause: Box<PimdirPimError>,
    },
    /// The store failed.
    Store(PimdirError),
    /// A body could not be read off the blob tree.
    Blob(io::Error),
    /// No store lives at the root.
    Uncreated(PathBuf),
    /// The store holds collections, none of the account named.
    AccountUnknown(String),
    /// The store holds mail of several accounts, `None` the ungrouped one,
    /// and none is named.
    AccountAmbiguous(Vec<Option<String>>),
    /// Several mailboxes carry the role a mailbox names.
    RoleAmbiguous {
        /// The role.
        role: String,
        /// The mailboxes carrying it, in store order.
        ids: Vec<String>,
    },
    /// The mailbox is not one of the account's.
    MailboxNotFound {
        /// The mailbox as named.
        mailbox: String,
        /// The account's mailboxes, sorted.
        held: Vec<String>,
    },
    /// The message is not in the mailbox, or the id names none.
    MessageNotFound(String),
    /// The message is listed but its body is not local yet.
    BodyPending {
        /// The message.
        id: String,
        /// The mailbox as named.
        mailbox: String,
    },
    /// The mailbox a creation would make is listed or has its creation
    /// queued, as worded.
    MailboxDuplicate(String),
    /// The flags of the message were never synced, so only a set replaces
    /// them.
    FlagsUnsynced,
    /// A send names no mailbox to queue the message under.
    OutboxMissing,
    /// Several sources can perform the intent and none is chosen.
    PerformerAmbiguous {
        /// The intent's Annex B name.
        capability: String,
        /// The sources able to perform it.
        candidates: Vec<String>,
    },
    /// No source syncs the collection, so none performs the intent there.
    PerformerMissing {
        /// The collection.
        collection: String,
        /// The intent's Annex B name.
        capability: String,
    },
    /// Several sources sync the collection and none declares the intent.
    PerformerUndeclared {
        /// The collection.
        collection: String,
        /// The intent's Annex B name.
        capability: String,
        /// The sources syncing it.
        sources: Vec<String>,
    },
    /// The sources declare no capabilities, so the owner never performs
    /// the intent, as worded.
    Unserved(String),
    /// The operation refuses its input or the store as they are, as
    /// worded.
    Refused(String),
}

impl PimdirPimError {
    /// This failure met during the step `text`.
    pub fn context(self, text: impl Into<String>) -> Self {
        let cause = Box::new(self);
        let text = text.into();
        Self::Context { text, cause }
    }

    /// The store failure `err` met during the step `text`.
    pub fn store(err: PimdirError, text: impl Into<String>) -> Self {
        Self::Store(err).context(text)
    }

    /// io-pim's code of the failure.
    pub fn code(&self) -> PimErrorCode {
        match self {
            Self::Context { cause, .. } => cause.code(),
            Self::Store(PimdirError::Busy) => PimErrorCode::Busy,
            Self::MailboxNotFound { .. } => PimErrorCode::MailboxNotFound,
            Self::MessageNotFound(_) => PimErrorCode::MessageNotFound,
            Self::MailboxDuplicate(_) => PimErrorCode::MailboxDuplicate,
            Self::Unserved(_) => PimErrorCode::Unsupported,
            _ => PimErrorCode::Backend,
        }
    }
}

impl fmt::Display for PimdirPimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Context { text, .. } => f.write_str(text),
            Self::Store(err) => err.fmt(f),
            Self::Blob(err) => err.fmt(f),
            Self::Uncreated(root) => {
                let root = root.display();
                write!(f, "No pimdir store at `{root}`: run a sync to create one")
            }
            Self::AccountUnknown(account) => {
                write!(f, "The pimdir store holds no account `{account}`")
            }
            Self::AccountAmbiguous(accounts) => {
                let names = accounts
                    .iter()
                    .map(|a| a.as_deref().unwrap_or("<ungrouped>"));
                let names = Vec::from_iter(names).join(", ");
                write!(
                    f,
                    "The pimdir store holds several accounts of mail ({names})"
                )
            }
            Self::RoleAmbiguous { role, ids } => {
                let ids = ids.join(", ");
                write!(f, "Several mailboxes carry the `{role}` role ({ids})")
            }
            Self::MailboxNotFound { mailbox, held } => write!(
                f,
                "Mailbox `{mailbox}` not found in the pimdir store, which holds: {}",
                held.join(", "),
            ),
            Self::MessageNotFound(text) => f.write_str(text),
            Self::BodyPending { id, mailbox } => write!(
                f,
                "Message `{id}` in `{mailbox}` is not downloaded yet (body not fetched); \
                 run a sync to hydrate it"
            ),
            Self::MailboxDuplicate(text) => f.write_str(text),
            Self::FlagsUnsynced => {
                f.write_str("its flags were never synced: sync first, or replace them whole")
            }
            Self::OutboxMissing => {
                f.write_str("A pimdir account queues a sent message under a mailbox: name one")
            }
            Self::PerformerAmbiguous {
                capability,
                candidates,
            } => write!(
                f,
                "Several sources can perform {capability} for this account ({}): choose one",
                candidates.join(", "),
            ),
            Self::PerformerMissing {
                collection,
                capability,
            } => write!(
                f,
                "No source syncs `{collection}` yet, so none performs {capability} there: run a \
                 sync first"
            ),
            Self::PerformerUndeclared {
                collection,
                capability,
                sources,
            } => write!(
                f,
                "Several sources sync `{collection}` ({}) and none declares {capability}: their \
                 sync engine has to declare who performs it",
                sources.join(", "),
            ),
            Self::Unserved(text) | Self::Refused(text) => f.write_str(text),
        }
    }
}

impl Error for PimdirPimError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Context { cause, .. } => Some(cause.as_ref()),
            Self::Store(err) => err.source(),
            Self::Blob(err) => err.source(),
            _ => None,
        }
    }
}

impl From<PimdirPimError> for PimError {
    /// io-pim's error of the failure, the failure kept as its origin.
    fn from(err: PimdirPimError) -> Self {
        PimError::originated(err.code(), err)
    }
}

/// The result of an operation of the backend.
pub type Result<T> = core::result::Result<T, PimdirPimError>;

/// The error of each message an operation did not reach, by its id when
/// it has one.
pub type PimdirItemErrors = Vec<(Option<String>, PimError)>;

/// A store as io-pim's capabilities read it, and what the next send reads
/// beside its params.
///
/// The store is opened as the session of the endpoint holding it, and kept
/// until a call fails.
#[derive(Clone, Debug)]
pub struct PimdirPimConfig {
    /// The store directory, holding `pimdir.db` and `objects/`.
    pub root: PathBuf,
    /// The account whose collections are read (STORAGE §9.2), `None` to
    /// take the one account of mail the store holds.
    pub account: Option<String>,
    /// The producer name recorded on every action staged, so the owner's
    /// queue says which process staged a row.
    pub producer: String,
    /// The mailbox the next sent message is queued under.
    pub outbox: Option<String>,
    /// Whether the copy of the next sent message is asked.
    pub copy: bool,
}

/// The store opened: the reader with the queue overlaid, the blobs, the
/// account read, and whether the last send carried its copy.
pub struct PimdirPimSession {
    /// The reader, the queue overlaid.
    pub reader: PimdirReader,
    /// The bodies.
    pub blobs: PimdirBlobs,
    /// The store directory, opened as a producer for each staged write.
    pub root: PathBuf,
    /// The account grouping the collections read (STORAGE §9.2), `None` in
    /// a store holding a single ungrouped account.
    pub account: Option<String>,
    /// The producer name of the staged actions.
    pub producer: String,
    /// Whether the last send carried its copy, filed by the owner.
    carried: bool,
}

impl PimdirPimSession {
    /// Opens the store at the configured root, read-only.
    ///
    /// The store has to exist: a reader of a replica a sync populates
    /// would otherwise answer a mistyped root with an empty mailbox list
    /// rather than say the path is wrong.
    pub fn open(config: &PimdirPimConfig) -> Result<Self> {
        let root = config.root.clone();

        if !root.join("pimdir.db").exists() {
            return Err(PimdirPimError::Uncreated(root));
        }

        let reader = PimdirReader::open(&root)
            .map_err(|err| {
                let context = format!("Open pimdir store `{}`", root.display());
                PimdirPimError::store(err, context)
            })?
            .with_pending();

        let account = resolve_account(&reader, config.account.clone())?;
        let blobs = PimdirBlobs::open(&root);

        Ok(Self {
            reader,
            blobs,
            root,
            account,
            producer: config.producer.clone(),
            carried: false,
        })
    }

    /// Opens a producer for the length of one staging batch.
    ///
    /// A producer holds the store's shared lock, so it is opened for the
    /// writes it stages and dropped as they land.
    pub fn producer(&self) -> Result<PimdirProducer> {
        let producer = PimdirProducer::open(&self.root, self.producer.as_str()).map_err(|err| {
            let context = format!("Open pimdir producer `{}`", self.root.display());
            PimdirPimError::store(err, context)
        })?;

        Ok(match &self.account {
            Some(account) => producer.for_account(account),
            None => producer,
        })
    }

    /// Queues `actions` on `collection` as one batch (STORAGE §15.1), each
    /// gated once (§15.6), and answers their rows in order.
    ///
    /// A gate refusal or store failure stages nothing, the failure read by
    /// `context` with the refused id (`None` if none). No action, no write.
    pub fn enqueue_all(
        &self,
        collection: &str,
        actions: &[(&str, PimdirAction)],
        context: impl Fn(Option<&str>) -> String,
    ) -> Result<Vec<PimdirEnqueued>> {
        if actions.is_empty() {
            return Ok(Vec::new());
        }

        let mut producer = self.producer()?;
        let batch: Vec<PimdirEnqueue> = actions
            .iter()
            .map(|(_, action)| PimdirEnqueue::new(collection, action.clone()))
            .collect();

        producer.enqueue_batch(&batch).map_err(|err| {
            let refused = actions
                .iter()
                .find(|(_, action)| producer.check(collection, action).is_err())
                .map(|(id, _)| *id);
            PimdirPimError::store(err, context(refused))
        })
    }

    /// The store's identity, its id and incarnation (STORAGE §4.5), which a
    /// row's handle names.
    pub fn store_identity(&self) -> Result<PimdirStoreIdentity> {
        let cursor = self
            .reader
            .change_cursor()
            .map_err(|err| PimdirPimError::store(err, "Read the pimdir store identity"))?;

        Ok(PimdirStoreIdentity {
            store_id: cursor.store_id,
            incarnation: cursor.incarnation,
        })
    }

    /// The source performing an intent `capability` (STORAGE §15.6), `None`
    /// when `collection`'s sources declare nothing.
    ///
    /// Several candidates and no recorded choice are the user's to settle:
    /// the backend never picks one.
    pub fn performer(
        &self,
        producer: &PimdirProducer,
        collection: &str,
        capability: &str,
    ) -> Result<Option<String>> {
        let declared = producer
            .capabilities(collection)
            .map_err(|err| {
                let context = format!("Read the capabilities of `{collection}`");
                PimdirPimError::store(err, context)
            })?
            .iter()
            .any(|source| source.declared.is_some())
            || !self.performers(capability)?.0.is_empty();
        if !declared {
            return Ok(None);
        }

        match producer.performer(collection, capability, None) {
            Ok(source) => Ok(Some(source)),
            Err(PimdirError::Ambiguous { candidates, .. }) => {
                Err(PimdirPimError::PerformerAmbiguous {
                    capability: capability.to_string(),
                    candidates,
                })
            }
            Err(err) => Err(PimdirPimError::Store(err)),
        }
    }

    /// The one source syncing `collection` when its sources declare nothing
    /// (STORAGE §15.6, Annex B.2), ungated but named in the payload.
    ///
    /// None or several are refused rather than guessed.
    pub fn undeclared_performer(
        &self,
        producer: &PimdirProducer,
        collection: &str,
        capability: &str,
    ) -> Result<String> {
        let sources: Vec<String> = producer
            .capabilities(collection)
            .map_err(|err| {
                let context = format!("Read the sources of `{collection}`");
                PimdirPimError::store(err, context)
            })?
            .into_iter()
            .map(|source| source.source)
            .collect();

        match sources.as_slice() {
            [source] => Ok(source.clone()),
            [] => Err(PimdirPimError::PerformerMissing {
                collection: collection.to_string(),
                capability: capability.to_string(),
            }),
            _ => Err(PimdirPimError::PerformerUndeclared {
                collection: collection.to_string(),
                capability: capability.to_string(),
                sources,
            }),
        }
    }

    /// The sources able to perform `capability` for the account, and the
    /// one the user chose among them, if any.
    pub fn performers(&self, capability: &str) -> Result<(Vec<String>, Option<String>)> {
        self.reader
            .performers(self.account.as_deref(), capability)
            .map_err(|err| PimdirPimError::store(err, format!("Read who performs {capability}")))
    }

    /// The collection a mailbox addresses: itself, else the mailbox
    /// carrying the role it names.
    ///
    /// The id is checked against the account's mail collections, an unknown
    /// id otherwise reading as an existing, empty mailbox.
    pub fn hub_id(&self, mailbox: &str) -> Result<String> {
        let resolved = self.resolve_mailbox_id(mailbox)?;
        let mut ids: Vec<String> = self
            .mail_collections()?
            .into_iter()
            .map(|collection| collection.id)
            .collect();

        if ids.contains(&resolved) {
            return Ok(resolved);
        }

        ids.sort();

        Err(PimdirPimError::MailboxNotFound {
            mailbox: mailbox.to_string(),
            held: ids,
        })
    }

    /// Maps a mailbox onto its collection id: an account id passes, a role
    /// resolves to its one mailbox (several error), anything else returns.
    ///
    /// A collection's name is not matched: two sources may each hold a
    /// mailbox of one name.
    pub fn resolve_mailbox_id(&self, mailbox: &str) -> Result<String> {
        let collections = self.mail_collections()?;
        if collections.iter().any(|known| known.id == mailbox) {
            return Ok(mailbox.to_string());
        }

        if let Some(role) = PimMailboxRole::known(mailbox)
            && let Some(id) = with_role(&collections, &role)?
        {
            return Ok(id);
        }

        Ok(mailbox.to_string())
    }

    /// The id of the mailbox the store records `role` on, `None` when none
    /// carries it.
    pub fn role_mailbox_id(&self, role: &PimMailboxRole) -> Result<Option<String>> {
        with_role(&self.mail_collections()?, role)
    }

    /// The ids of the account's mail collections, in store order.
    pub fn mail_collection_ids(&self) -> Result<Vec<String>> {
        let collections = self.mail_collections()?;
        Ok(collections
            .into_iter()
            .map(|collection| collection.id)
            .collect())
    }

    /// The account's mail collections, in store order.
    pub fn mail_collections(&self) -> Result<Vec<PimdirCollection>> {
        Ok(self
            .reader
            .list_collections_by_account(self.account.as_deref())
            .map_err(|err| PimdirPimError::store(err, "List pimdir collections"))?
            .into_iter()
            .filter(|held| collection::media_type(&held.kind) == MAIL_KIND)
            .collect())
    }

    /// How the store serves a write per its sources' declarations (STORAGE
    /// §15.6); `None` where the declared row stands.
    ///
    /// An intent is served when a source performs it. An item write runs
    /// the gate in each mail collection: refused in all is `none`, in some
    /// or in part is `partial`.
    pub fn store_support(&self, capability: C) -> Result<Option<PimdirStoreSupport>> {
        let Some(name) = annex_b_name(capability) else {
            return Ok(None);
        };

        let collections = self.mail_collections()?;
        let mut declared = false;
        let mut refusals = Vec::new();
        let mut partials = BTreeSet::new();

        for collection in &collections {
            let sources = self.reader.capabilities(&collection.id).map_err(|err| {
                let context = format!("Read the capabilities of `{}`", collection.id);
                PimdirPimError::store(err, context)
            })?;
            declared |= sources.iter().any(|source| source.declared.is_some());

            match capability::check(&[name.to_string()], &sources) {
                Ok(passed) => partials.extend(passed.into_iter().map(|partial| {
                    let detail = partial.detail.unwrap_or_else(|| String::from("in part"));
                    format!("{}: {detail}", partial.source)
                })),
                Err(refusal) => refusals.push(refusal.to_string()),
            }
        }

        if !declared {
            return Ok(None);
        }

        if name.starts_with("collection.") || name.starts_with("mail.submit") {
            let (candidates, _) = self.performers(name)?;
            let support = if candidates.is_empty() {
                PimdirStoreSupport {
                    level: PimdirStoreLevel::None,
                    detail: Some(format!("no source of the store performs `{name}`")),
                }
            } else {
                PimdirStoreSupport {
                    level: PimdirStoreLevel::Full,
                    detail: None,
                }
            };
            return Ok(Some(support));
        }

        let support = match refusals.first() {
            Some(refusal) if refusals.len() == collections.len() => PimdirStoreSupport {
                level: PimdirStoreLevel::None,
                detail: Some(refusal.clone()),
            },
            Some(refusal) => PimdirStoreSupport {
                level: PimdirStoreLevel::Partial,
                detail: Some(format!(
                    "refused in {} of {} mailboxes: {refusal}",
                    refusals.len(),
                    collections.len()
                )),
            },
            None if !partials.is_empty() => PimdirStoreSupport {
                level: PimdirStoreLevel::Partial,
                detail: Some(partials.into_iter().collect::<Vec<_>>().join("; ")),
            },
            None => PimdirStoreSupport {
                level: PimdirStoreLevel::Full,
                detail: None,
            },
        };

        Ok(Some(support))
    }

    /// Lists the account's mail collections by id, `counts` filling the
    /// live `total` and `unread` as [`Self::list_covered_mailboxes`].
    pub fn list_mailboxes(&self, counts: bool) -> Result<Vec<PimMailbox>> {
        let collections = self.mail_collections()?;

        let unread = if counts {
            self.count_unread(&collections)?
        } else {
            Default::default()
        };

        let mut mailboxes = Vec::new();
        for collection in collections {
            let total = if counts {
                Some(self.count_items(&collection.id)?)
            } else {
                None
            };
            let unread = counts.then(|| unread.get(&collection.id).copied().unwrap_or(0));
            mailboxes.push(PimMailbox {
                id: collection.id,
                name: collection.name,
                role: collection.role.as_deref().map(PimMailboxRole::parse),
                total,
                unread,
            });
        }
        mailboxes.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(mailboxes)
    }

    /// Lists the mailboxes with counts, each with its coverage and the
    /// round a source has under way.
    ///
    /// The coverage is the narrowest of the sources' (STORAGE §14.1), `None`
    /// while one never closed a round; a search below it is not
    /// exhaustive.
    pub fn list_covered_mailboxes(&self) -> Result<Vec<PimdirCoveredMailbox>> {
        let collections = self.mail_collections()?;
        let unread = self.count_unread(&collections)?;

        let mut mailboxes = Vec::new();
        for collection in collections {
            let total = self.count_items(&collection.id)?;
            let round = self
                .reader
                .list_coverage(&collection.id)
                .map_err(|err| {
                    let context = format!("Read the coverage of `{}`", collection.id);
                    PimdirPimError::store(err, context)
                })?
                .into_iter()
                .find_map(|source| source.round);
            mailboxes.push(PimdirCoveredMailbox {
                mailbox: PimMailbox {
                    unread: Some(unread.get(&collection.id).copied().unwrap_or(0)),
                    id: collection.id,
                    name: collection.name,
                    role: collection.role.as_deref().map(PimMailboxRole::parse),
                    total: Some(total),
                },
                coverage: collection.coverage,
                round,
            });
        }
        mailboxes.sort_by(|a, b| a.mailbox.id.cmp(&b.mailbox.id));
        Ok(mailboxes)
    }

    /// The live item count of `collection`.
    pub fn count_items(&self, collection: &str) -> Result<u64> {
        self.reader.count_items(collection).map_err(|err| {
            let context = format!("Count items in `{collection}`");
            PimdirPimError::store(err, context)
        })
    }

    /// Whether the queue overlays nothing on `collection`, so the store's
    /// counts of committed rows serve.
    pub fn overlay_quiet(&self, collection: &str) -> Result<bool> {
        self.reader.overlay_quiet(collection).map_err(|err| {
            let context = format!("Read the queue of `{collection}`");
            PimdirPimError::store(err, context)
        })
    }

    /// The unread mail of each collection as the overlay shows it.
    ///
    /// The store's count reads committed rows only, so it serves only where
    /// the overlay is quiet; elsewhere the items are walked.
    fn count_unread(&self, collections: &[PimdirCollection]) -> Result<BTreeMap<String, u64>> {
        let ids: Vec<&str> = collections.iter().map(|c| c.id.as_str()).collect();
        let mut unread = self
            .reader
            .count_unread(&ids, None, None)
            .map_err(|err| PimdirPimError::store(err, "Count unread pimdir mail"))?;

        for id in ids {
            if self.overlay_quiet(id)? {
                continue;
            }

            let mut count = 0;
            self.walk(id, None, false, SCAN_BATCH, |item| {
                if !item.flags.contains("\\Seen") {
                    count += 1;
                }
                ControlFlow::Continue(SCAN_BATCH)
            })?;
            unread.insert(id.to_string(), count);
        }

        Ok(unread)
    }

    /// Lists the envelopes of `mailbox`, built from the stored summaries
    /// (no body read), newest first then paginated, beside the
    /// collection's live total.
    ///
    /// The total (a query, not a walk) says whether a page follows. Page N
    /// of size S reads the store by keyset pages up to its end, never past
    /// it: N × S items.
    pub fn list_envelopes(
        &self,
        mailbox: &str,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<PimEnvelopes> {
        let collection = self.hub_id(mailbox)?;
        let total = self.count_items(&collection)?;
        let envelopes = self.list_collection_envelopes(&collection, page, page_size)?;
        let more = page_follows(total, page, page_size);

        Ok(PimEnvelopes {
            envelopes,
            more,
            total: Some(total),
            errors: Vec::new(),
        })
    }

    /// The envelopes of `collection`, as [`Self::list_envelopes`] lists
    /// them.
    fn list_collection_envelopes(
        &self,
        collection: &str,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<Vec<PimEnvelope>> {
        let Some(wanted) = page_end(page, page_size) else {
            let envelopes = self
                .scan_items(collection)?
                .iter()
                .map(item_envelope)
                .collect();
            return Ok(envelopes);
        };
        if wanted == 0 {
            return Ok(Vec::new());
        }

        let mut envelopes: Vec<PimEnvelope> = Vec::new();
        self.walk(collection, None, false, wanted.min(SCAN_BATCH), |item| {
            envelopes.push(item_envelope(&item));
            match wanted - envelopes.len() {
                0 => ControlFlow::Break(()),
                left => ControlFlow::Continue(left.min(SCAN_BATCH)),
            }
        })?;
        Ok(paginate(envelopes, page, page_size))
    }

    /// Searches the envelopes of `mailbox`, built from the summaries, and
    /// says whether a page follows; only a body clause reads bodies, and a
    /// non-local body matches none.
    ///
    /// The read is narrowed by date bounds and the unread chip and stops
    /// one hit past the page in the store's order (`PimdirPushdown`); every
    /// clause is still matched in memory.
    pub fn search_envelopes(
        &self,
        mailbox: &str,
        filter: Option<&PimSearchFilter>,
        sort: Option<&PimSearchSort>,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<(Vec<PimEnvelope>, bool)> {
        let collection = self.hub_id(mailbox)?;

        match self.search_pushed(&collection, filter, sort, page, page_size)? {
            Some(hits) => Ok(hits),
            None => self.search_scanned(&collection, filter, sort, page, page_size),
        }
    }

    /// [`Self::search_envelopes`] over the reachable rows, `None` when a
    /// sort key is not its summary date, breaking what the bounds rest on.
    fn search_pushed(
        &self,
        collection: &str,
        filter: Option<&PimSearchFilter>,
        sort: Option<&PimSearchSort>,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<Option<(Vec<PimEnvelope>, bool)>> {
        if page_size == Some(0) {
            return Ok(Some((Vec::new(), false)));
        }

        let pushdown = filter.map(PimdirPushdown::of).unwrap_or_default();
        let unread = pushdown.unread && self.overlay_quiet(collection)?;
        let wanted = match is_store_order(sort) {
            true => page_end(page, page_size).map(|end| end.saturating_add(1)),
            false => None,
        };
        let batch =
            |left: Option<usize>| left.map_or(SCAN_BATCH, |left| left.clamp(WALK_MIN, SCAN_BATCH));

        let start = pushdown.before.as_deref().map(|key| (key, 0));
        let mut hits = Vec::new();
        let mut ordered = true;
        let mut failed = None;
        self.walk(collection, start, unread, batch(wanted), |item| {
            if !in_store_order(&item) {
                ordered = false;
                return ControlFlow::Break(());
            }
            if let Some(from) = &pushdown.from
                && item.sort_key.as_str() < from.as_str()
            {
                return ControlFlow::Break(());
            }
            let envelope = item_envelope(&item);
            match self.matches(&item, filter) {
                Ok(true) => hits.push(envelope),
                Ok(false) => {}
                Err(err) => {
                    failed = Some(err);
                    return ControlFlow::Break(());
                }
            }
            let left = wanted.map(|wanted| wanted.saturating_sub(hits.len()));
            match left {
                Some(0) => ControlFlow::Break(()),
                left => ControlFlow::Continue(batch(left)),
            }
        })?;

        if let Some(err) = failed {
            return Err(err);
        }
        if !ordered {
            warn!("a row of `{collection}` is not filed under its date, searching it whole");
            return Ok(None);
        }
        pim_envelopes_sort(&mut hits, sort);

        let more = page_follows(hits.len() as u64, page, page_size);
        Ok(Some((paginate(hits, page, page_size), more)))
    }

    /// [`Self::search_envelopes`] over every item of the mailbox, matched,
    /// sorted then paginated in memory.
    fn search_scanned(
        &self,
        collection: &str,
        filter: Option<&PimSearchFilter>,
        sort: Option<&PimSearchSort>,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<(Vec<PimEnvelope>, bool)> {
        let mut hits = Vec::new();
        for item in self.scan_items(collection)? {
            let envelope = item_envelope(&item);
            if self.matches(&item, filter)? {
                hits.push(envelope);
            }
        }
        pim_envelopes_sort(&mut hits, sort);

        let more = page_follows(hits.len() as u64, page, page_size);
        Ok((paginate(hits, page, page_size), more))
    }

    /// Whether `item` is a hit of `filter`, every item without one, read
    /// from its body when a clause reads one, else from its summary.
    fn matches(&self, item: &PimdirItem, filter: Option<&PimSearchFilter>) -> Result<bool> {
        let Some(filter) = filter else {
            return Ok(true);
        };
        let flags: Vec<String> = item.flags.known().into_iter().flatten().cloned().collect();
        let body = match &item.object {
            Some(hash) if reads_body(filter) => {
                self.blobs.get(hash).map_err(PimdirPimError::Blob)?
            }
            _ => None,
        };
        let mail = match body {
            Some(body) => PimdirMail::read(&body, flags),
            None => {
                let summary = mail_summary(item.summary.as_ref())
                    .cloned()
                    .unwrap_or_default();
                PimdirMail::from_summary(summary, item.sort_key.clone(), flags)
            }
        };
        Ok(pim_search_hit(filter, &mail))
    }

    /// Reads a message's raw bytes off its blob, and its flags; with `seen`,
    /// stages its seen flag and reads it among them.
    ///
    /// A missing local body or blob file (a purge, GUIDE §14) fails as not
    /// fetched rather than as a data loss, the cue to sync.
    pub fn get_message(&self, mailbox: &str, id: &str, seen: bool) -> Result<PimMessage> {
        let collection = self.hub_id(mailbox)?;
        let Some(item) = self.item(&collection, id)? else {
            let text = format!("Message `{id}` not found in `{mailbox}`");
            return Err(PimdirPimError::MessageNotFound(text));
        };
        let bytes = match &item.object {
            Some(hash) => self.blobs.get(hash).map_err(PimdirPimError::Blob)?,
            None => None,
        };
        let Some(bytes) = bytes else {
            return Err(PimdirPimError::BodyPending {
                id: id.to_string(),
                mailbox: mailbox.to_string(),
            });
        };
        let mut flags = known_flags(&item.flags);

        if seen {
            let seen = PimFlag::from_iana(PimFlagIana::Seen);
            flags.push(seen.clone());
            self.store_flags(mailbox, &[id], &[seen], PimFlagOp::Add)
                .map_err(|err| {
                    err.context(format!("Cannot stage \\Seen on `{id}` in `{mailbox}`"))
                })?;
        }

        Ok(PimMessage {
            raw: bytes,
            flags: pim_flags(flags),
        })
    }

    /// Adds, sets, or removes `flags` on an id set, staged as `SetFlags`,
    /// counting the messages found.
    ///
    /// An add or remove also states the set it read (STORAGE §15.3), so the
    /// owner applies only the change and a flag a sync moved while the row
    /// waited survives; a set replaces whatever the message holds.
    pub fn store_flags(
        &self,
        mailbox: &str,
        ids: &[&str],
        flags: &[PimFlag],
        op: PimFlagOp,
    ) -> Result<PimMessagesDone> {
        let (staged, errors) = self.stage_flags(mailbox, ids, flags, op)?;
        let count = staged.len();
        Ok(PimMessagesDone { count, errors })
    }

    /// Stages a flag op on `ids`, returning each message's `SetFlags` row,
    /// `None` where the op changes nothing, and the item error of each id
    /// the mailbox does not hold.
    ///
    /// One batch (STORAGE §15.1), gated once each (§15.6): any refusal or
    /// store failure stages nothing; partial support warns.
    pub fn stage_flags(
        &self,
        mailbox: &str,
        ids: &[&str],
        flags: &[PimFlag],
        op: PimFlagOp,
    ) -> Result<(Vec<PimdirFlagged>, PimdirItemErrors)> {
        let collection = self.hub_id(mailbox)?;

        let mut staged = Vec::with_capacity(ids.len());
        let mut changes = Vec::with_capacity(ids.len());
        let mut errors = Vec::new();
        for id in ids {
            let Some(item) = self.item(&collection, id)? else {
                errors.push(missing_message(id));
                continue;
            };
            let replacement = apply_flag_op(&item.flags, flags, op)
                .map_err(|err| err.context(format!("Stage flags on `{id}` in `{mailbox}`")))?;
            let changed = replacement != item.flags;
            if changed {
                let base = match op {
                    PimFlagOp::Set => None,
                    PimFlagOp::Add | PimFlagOp::Remove => Some(item.flags),
                };
                let action = PimdirAction::SetFlags {
                    seq: item.seq,
                    flags: replacement,
                    base,
                };
                changes.push((*id, action));
            }
            staged.push((*id, changed));
        }

        let rows = self.enqueue_all(&collection, &changes, |id| match id {
            Some(id) => format!("Stage flags on `{id}` in `{mailbox}`"),
            None => format!("Stage flags in `{mailbox}`"),
        })?;
        let mut rows = rows.into_iter();

        let staged = staged
            .into_iter()
            .map(|(id, changed)| {
                let row = changed.then(|| rows.next()).flatten();
                let partial: Vec<String> = row
                    .iter()
                    .flat_map(|row| &row.partial)
                    .map(ToString::to_string)
                    .collect();
                for partial in &partial {
                    warn!("{partial}");
                }
                PimdirFlagged {
                    id: id.to_string(),
                    queue_id: row.map(|row| row.handle),
                    partial,
                }
            })
            .collect();

        Ok((staged, errors))
    }

    /// Stages a locally-authored message for the next sync to upload,
    /// returning its queue row and the link id it is stored under.
    ///
    /// Body and pinning row land in one step under the staging lock. The
    /// link id is the bare `Message-ID`; one held or queued already is
    /// `item-duplicate`, since the owner would park it, not deduplicate.
    pub fn add_message(
        &self,
        mailbox: &str,
        flags: &[PimFlag],
        raw: &[u8],
    ) -> Result<PimdirStaged> {
        let collection = self.hub_id(mailbox)?;
        let link_id = mail::derive(raw).link_id;

        let flags: PimdirFlags = flags.iter().map(|flag| flag.raw.as_str()).collect();
        let enqueued = self
            .producer()?
            .enqueue_with_body(&collection, raw, |hash| PimdirAction::Add {
                link_id: Some(link_id.clone()),
                flags,
                object: Some(hash),
                supersedes: None,
            })
            .map_err(|err| PimdirPimError::store(err, format!("Stage add in `{mailbox}`")))?;
        for partial in &enqueued.partial {
            warn!("{partial}");
        }

        Ok(PimdirStaged {
            queue_id: enqueued.handle,
            link_id: link_id.0,
        })
    }

    /// Queues a message for the store's owner to send.
    ///
    /// Returns the row, link id and whether the intent carries the copy.
    /// `mailbox` must exist, an enqueue creating what it names; `copy` is
    /// filed after sending (Annex B.2), else left to the caller's add.
    pub fn send_message(
        &self,
        mailbox: Option<&str>,
        raw: &[u8],
        copy: bool,
    ) -> Result<PimdirSubmitted> {
        let Some(mailbox) = mailbox else {
            return Err(PimdirPimError::OutboxMissing);
        };
        let collection = self.hub_id(mailbox)?;
        let envelope = submission(raw)?;

        let mut producer = self.producer()?;
        let (source, declared) =
            match self.performer(&producer, &collection, capability::MAIL_SUBMIT)? {
                Some(source) => (source, true),
                None => (
                    self.undeclared_performer(&producer, &collection, capability::MAIL_SUBMIT)?,
                    false,
                ),
            };
        let carried = copy && declared;

        let submit = PimdirSubmit {
            source,
            from: envelope.from,
            rcpts: envelope.rcpts,
            subject: envelope.subject,
            copy: carried.then(|| PimdirCollectionId(collection.clone())),
        };
        let action = submit.to_action(producer.hash(raw)).map_err(|err| {
            PimdirPimError::store(
                PimdirError::Action(err),
                format!("Queue send in `{mailbox}`"),
            )
        })?;

        let enqueued = producer
            .enqueue_with_body(&collection, raw, |_| action)
            .map_err(|err| PimdirPimError::store(err, format!("Queue send in `{mailbox}`")))?;
        for partial in &enqueued.partial {
            warn!("{partial}");
        }
        let handle = enqueued.handle;
        info!("message queued for sending as action {handle}");
        Ok(PimdirSubmitted {
            staged: PimdirStaged {
                queue_id: handle,
                link_id: mail::derive(raw).link_id.0,
            },
            carried,
        })
    }

    /// Copies each id from `from` to `to`, staged as `Copy` (a server-side
    /// copy on the next sync, no body re-upload).
    pub fn copy_messages(&self, from: &str, to: &str, ids: &[&str]) -> Result<PimMessagesDone> {
        self.refile(from, to, ids, |seq, target| PimdirAction::Copy {
            seq,
            to: target,
        })
    }

    /// Moves each id between two mailboxes, staged as one server-side move
    /// for the next sync.
    ///
    /// A move resolves no conflict (SYNC §7): the owner parks it on a
    /// conflicted message, left listed where it was (STORAGE §15.4). A move
    /// onto its own mailbox stages nothing.
    pub fn move_messages(&self, from: &str, to: &str, ids: &[&str]) -> Result<PimMessagesDone> {
        let source = self.hub_id(from)?;
        if source == self.hub_id(to)? {
            let (found, errors) = self.found(&source, ids)?;
            let count = found.len();
            return Ok(PimMessagesDone { count, errors });
        }

        self.refile(from, to, ids, |seq, target| PimdirAction::Move {
            seq,
            to: target,
        })
    }

    /// Queues creating mailbox `name` under `parent`, returning the row and
    /// its performer.
    ///
    /// Anchored on `parent`, else the first mailbox, as an enqueue would
    /// create a made-up id. Refused on an undeclaring store (an owner that
    /// never performs it) and as `mailbox-duplicate` if held or queued.
    pub fn create_mailbox(&self, name: &str, parent: Option<&str>) -> Result<PimdirQueuedIntent> {
        let parent = parent.map(|parent| self.hub_id(parent)).transpose()?;
        let anchor = match &parent {
            Some(parent) => parent.clone(),
            None => {
                let mut ids: Vec<String> =
                    self.mail_collections()?.into_iter().map(|c| c.id).collect();
                ids.sort();
                ids.into_iter().next().ok_or_else(|| {
                    let text = "The account holds no mailbox yet: run a sync first";
                    PimdirPimError::Refused(text.to_string())
                })?
            }
        };

        let mut producer = self.producer()?;
        let Some(source) = self.performer(&producer, &anchor, capability::COLLECTION_CREATE)?
        else {
            return Err(unserved("create"));
        };

        if let Some(held) = self.held_mailbox(&source, name, parent.as_deref())? {
            let text = format!("The pimdir store lists it as `{held}`");
            return Err(existing_mailbox(name, text));
        }
        if self.creation_queued(&anchor, &source, name, parent.as_deref())? {
            let text = "The pimdir store has its creation queued";
            return Err(existing_mailbox(name, text.to_string()));
        }

        let enqueued = producer
            .enqueue_collection_create(&anchor, name, parent.as_deref(), Some(&source))
            .map_err(|err| PimdirPimError::store(err, format!("Queue the creation of `{name}`")))?;
        Ok(PimdirQueuedIntent::new(enqueued, source, None))
    }

    /// The listed collection of `source` that creating `name` under
    /// `parent` would make, names compared exactly.
    ///
    /// Under a parent it is the parent's name, `/` or `.` (the store records
    /// no delimiter), then `name`.
    fn held_mailbox(
        &self,
        source: &str,
        name: &str,
        parent: Option<&str>,
    ) -> Result<Option<String>> {
        let collections = self.mail_collections()?;
        let names: Vec<String> = match parent {
            None => vec![name.to_string()],
            Some(parent) => {
                let parent = collections
                    .iter()
                    .find(|collection| collection.id == parent)
                    .map_or(parent, |collection| collection.name.as_str());
                ['/', '.']
                    .iter()
                    .map(|delimiter| format!("{parent}{delimiter}{name}"))
                    .collect()
            }
        };

        for collection in collections {
            if !names.contains(&collection.name) {
                continue;
            }
            let sources = self
                .reader
                .collection_sources(&collection.id)
                .map_err(|err| {
                    let context = format!("Read the sources of `{}`", collection.id);
                    PimdirPimError::store(err, context)
                })?;
            if sources.iter().any(|synced| synced == source) {
                return Ok(Some(collection.id));
            }
        }

        Ok(None)
    }

    /// Whether a creation of `name` under `parent` by `source` is pending
    /// on `anchor`, where every such creation is queued.
    fn creation_queued(
        &self,
        anchor: &str,
        source: &str,
        name: &str,
        parent: Option<&str>,
    ) -> Result<bool> {
        let pending = self.reader.pending_actions(anchor).map_err(|err| {
            let context = format!("Read the queue of `{anchor}`");
            PimdirPimError::store(err, context)
        })?;

        Ok(pending.iter().any(|row| match &row.action {
            PimdirAction::Unknown { kind, payload, .. } if kind == "collection-create" => {
                intent::PimdirCollectionCreate::from_payload(payload).is_ok_and(|create| {
                    create.source == source
                        && create.name == name
                        && create.parent.as_ref().map(|parent| parent.as_str()) == parent
                })
            }
            _ => false,
        }))
    }

    /// Queues renaming `mailbox` to `name`, returning the row and its
    /// performer.
    ///
    /// The mailbox keeps its parent, `name` being one level. An undeclaring
    /// store is refused as for a creation.
    pub fn rename_mailbox(&self, mailbox: &str, name: &str) -> Result<PimdirQueuedIntent> {
        let collection = self.hub_id(mailbox)?;
        let mut producer = self.producer()?;
        let Some(source) = self.performer(&producer, &collection, capability::COLLECTION_RENAME)?
        else {
            return Err(unserved("rename"));
        };

        let enqueued = producer
            .enqueue_collection_rename(&collection, name, Some(&source))
            .map_err(|err| {
                let context = format!("Queue the renaming of `{collection}` to `{name}`");
                PimdirPimError::store(err, context)
            })?;
        Ok(PimdirQueuedIntent::new(enqueued, source, Some(collection)))
    }

    /// Queues deleting `mailbox` and its messages, returning the row and
    /// its performer.
    ///
    /// Anchored on the mailbox itself; an undeclaring store is refused as
    /// for a creation.
    pub fn delete_mailbox(&self, mailbox: &str) -> Result<PimdirQueuedIntent> {
        let collection = self.hub_id(mailbox)?;
        let mut producer = self.producer()?;
        let Some(source) = self.performer(&producer, &collection, capability::COLLECTION_DELETE)?
        else {
            return Err(unserved("delete"));
        };

        let enqueued = producer
            .enqueue_collection_delete(&collection, Some(&source))
            .map_err(|err| {
                let context = format!("Queue the deletion of `{collection}`");
                PimdirPimError::store(err, context)
            })?;
        Ok(PimdirQueuedIntent::new(enqueued, source, Some(collection)))
    }

    /// Deletes each id `mailbox` holds, staged as `Remove` (the next sync
    /// pushes it as the backend's own disposal), counting those it found.
    ///
    /// An unknown id is an item error; one batch (STORAGE §15.1) stages
    /// nothing on a refusal. The remove resolves no conflict (§15.3): the
    /// owner parks it on a conflicted message, the backend deciding none.
    pub fn delete_messages(&self, mailbox: &str, ids: &[&str]) -> Result<PimMessagesDone> {
        let collection = self.hub_id(mailbox)?;
        let (found, errors) = self.found(&collection, ids)?;
        let actions: Vec<_> = found
            .iter()
            .map(|(id, seq)| {
                let action = PimdirAction::Remove {
                    seq: *seq,
                    if_match: None,
                    resolves: None,
                };
                (*id, action)
            })
            .collect();

        let rows = self.enqueue_all(&collection, &actions, |id| match id {
            Some(id) => format!("Stage delete of `{id}` in `{mailbox}`"),
            None => format!("Stage deletes in `{mailbox}`"),
        })?;
        warn_partials(&rows);

        let count = found.len();
        Ok(PimMessagesDone { count, errors })
    }

    /// Stages one refiling action per id `from` holds, `build` deciding
    /// whether the source copy stays, counting those it found.
    ///
    /// An unknown id is an item error; one batch (STORAGE §15.1) stages
    /// nothing on a refusal.
    fn refile(
        &self,
        from: &str,
        to: &str,
        ids: &[&str],
        build: fn(i64, PimdirCollectionId) -> PimdirAction,
    ) -> Result<PimMessagesDone> {
        let source = self.hub_id(from)?;
        let target = PimdirCollectionId(self.hub_id(to)?);
        let (found, errors) = self.found(&source, ids)?;
        let actions: Vec<_> = found
            .iter()
            .map(|(id, seq)| (*id, build(*seq, target.clone())))
            .collect();

        let rows = self.enqueue_all(&source, &actions, |id| match id {
            Some(id) => format!("Stage refile of `{id}` from `{from}` to `{to}`"),
            None => format!("Stage refiles from `{from}` to `{to}`"),
        })?;
        warn_partials(&rows);

        let count = found.len();
        Ok(PimMessagesDone { count, errors })
    }

    /// The item behind a public id, `None` when the collection holds none;
    /// an id not a number fails as not found.
    pub fn item(&self, collection: &str, id: &str) -> Result<Option<PimdirItem>> {
        self.reader
            .get_item(collection, parse_id(id)?)
            .map_err(|err| PimdirPimError::store(err, format!("Read `{id}` in `{collection}`")))
    }

    /// The ids among `ids` the collection holds, with their sequence, and
    /// the item error of each other, so a stale id is not parked much
    /// later; a malformed one fails.
    fn found<'a>(
        &self,
        collection: &str,
        ids: &[&'a str],
    ) -> Result<(Vec<(&'a str, i64)>, PimdirItemErrors)> {
        let mut found = Vec::with_capacity(ids.len());
        let mut errors = Vec::new();
        for id in ids {
            match self.item(collection, id)? {
                Some(item) => found.push((*id, item.seq)),
                None => errors.push(missing_message(id)),
            }
        }
        Ok((found, errors))
    }

    /// Walks a mailbox newest first by keyset pages from below `start`,
    /// `visit` stopping the walk or sizing the next page.
    ///
    /// `unread` reads committed rows only: the caller checks
    /// [`Self::overlay_quiet`].
    pub fn walk(
        &self,
        collection: &str,
        start: Option<(&str, i64)>,
        unread: bool,
        first: usize,
        mut visit: impl FnMut(PimdirItem) -> ControlFlow<(), usize>,
    ) -> Result<()> {
        let mut after = start.map(|(key, seq)| (key.to_string(), seq));
        let mut limit = first.max(1);
        loop {
            let asked = limit;
            let cursor = after.as_ref().map(|(key, seq)| (key.as_str(), *seq));
            let page = self.page(collection, cursor, unread, asked)?;
            let read = page.len();
            for item in page {
                after = Some((item.sort_key.clone(), item.seq));
                match visit(item) {
                    ControlFlow::Break(()) => return Ok(()),
                    ControlFlow::Continue(next) => limit = next.max(1),
                }
            }
            if read < asked {
                return Ok(());
            }
        }
    }

    /// One keyset page of [`Self::walk`], newest first below `after`.
    fn page(
        &self,
        collection: &str,
        after: Option<(&str, i64)>,
        unread: bool,
        limit: usize,
    ) -> Result<Vec<PimdirItem>> {
        if !unread {
            return self
                .reader
                .list_summaries(collection, after, limit)
                .map_err(|err| {
                    PimdirPimError::store(err, format!("List items in `{collection}`"))
                });
        }

        let filter = PimdirMailFilter {
            seen: Some(false),
            attachment: None,
        };
        let cursor = after.map(|(key, seq)| PimdirMailCursor {
            sort_key: key.to_string(),
            seq,
            collection: collection.to_string(),
        });
        let entries = self
            .reader
            .list_mail_page_filtered(&[collection], filter, None, cursor.as_ref(), limit)
            .map_err(|err| {
                PimdirPimError::store(err, format!("List unread items in `{collection}`"))
            })?;
        Ok(entries.into_iter().map(|entry| entry.item).collect())
    }

    /// Pulls every live item of a collection with its summary, newest
    /// first, to paginate in memory.
    fn scan_items(&self, collection: &str) -> Result<Vec<PimdirItem>> {
        let mut all: Vec<PimdirItem> = Vec::new();
        loop {
            let after = all.last().map(|item| (item.sort_key.as_str(), item.seq));
            let page = self
                .reader
                .list_summaries(collection, after, SCAN_BATCH)
                .map_err(|err| {
                    PimdirPimError::store(err, format!("List items in `{collection}`"))
                })?;
            let n = page.len();
            all.extend(page);
            if n < SCAN_BATCH {
                break;
            }
        }
        Ok(all)
    }
}

/// Stateless beyond the store: each call reads it anew.
impl PimSession for PimdirPimSession {}

impl PimBackend for PimdirPimConfig {
    type Session = PimdirPimSession;
}

impl<V> PimSessionOpen<V> for PimdirPimConfig {
    /// Opens the store, as [`PimdirPimSession::open`] does.
    async fn session_open(
        &self,
        _io: Io<V>,
        _secret: Option<SecretString>,
    ) -> pim::Result<Self::Session> {
        Ok(PimdirPimSession::open(self)?)
    }

    /// Drops the store.
    async fn session_close(&self, _io: Io<V>, _session: Self::Session) -> pim::Result<()> {
        Ok(())
    }
}

/// pimdir: reads answered locally, writes queued for the sync engine, which
/// refuses one no source performs (`unsupported`, `no-performer`).
impl PimCapabilities for PimdirPimConfig {
    const CAPABILITIES: &'static [(C, PimSupport)] = &[
        (C::MailboxList, Full),
        (C::EnvelopeList, Full),
        (C::MessageRead, Full),
        (C::AttachmentList, Full),
        (C::MessageMove, Full),
        (C::FlagsSeen, Full),
        (C::FlagsFlagged, Full),
        (C::Search(O::Text), Full),
        (C::Search(O::Title), Full),
        (C::Search(O::Body), Full),
        (C::Search(O::From), Full),
        (C::Search(O::To), Full),
        (C::Search(O::Cc), Full),
        (C::Search(O::Bcc), Full),
        (C::Search(O::With), Full),
        (C::Search(O::IsRead), Full),
        (C::Search(O::IsFlagged), Full),
        (C::Search(O::IsAnswered), Full),
        (C::Search(O::IsDraft), Full),
        (C::Search(O::Tag), Full),
        (C::Search(O::HasAttachment), Full),
        (C::Search(O::Date), Full),
        (C::Search(O::DateInstant), Full),
        (C::Search(O::Mid), Full),
        (C::Search(O::SortNewestFirst), Full),
        (C::Search(O::SortOldestFirst), Full),
        (C::Search(O::SortTitle), Full),
        (C::Search(O::SortSender), Full),
        (
            C::Search(O::SortRelevance),
            Not("no ranking without an index; a pimdir store's index ranks"),
        ),
        (C::MailboxCreate, Full),
        (C::MailboxRename, Full),
        (C::MailboxDelete, Full),
        (C::FlagsImportant, Full),
        (C::FlagsJunk, Full),
        (
            C::Vacation,
            Not("the auto-reply lives on the provider; configure its JMAP or Gmail block"),
        ),
        (C::EnvelopeSearch, Full),
        (C::MessageAdd, Full),
        (C::MessageCopy, Full),
        (C::MessageRemove, Full),
        (C::MessageTrash, Full),
        (C::FlagsAnswered, Full),
        (C::FlagsDraft, Full),
        (C::Submit, Full),
        (C::SubmitCopy, Full),
    ];
}

impl<V> PimMailboxList<V> for PimdirPimConfig {
    /// The mail collections of the account by id, with the role the store
    /// records; with `counts`, the live total and unread.
    async fn mailbox_list(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimMailboxListParams<'_>,
    ) -> pim::Result<PimMailboxes> {
        let mailboxes = session.list_mailboxes(params.counts)?;

        Ok(PimMailboxes {
            mailboxes,
            errors: Vec::new(),
            aliases: Vec::new(),
        })
    }
}

impl<V> PimMailboxCreate<V> for PimdirPimConfig {
    /// Queues the creation of the mailbox under the collection its parent
    /// names for the owner to perform; no id until the sync brings it.
    async fn mailbox_create(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimMailboxCreateParams<'_>,
    ) -> pim::Result<PimMailboxCreated> {
        let parent = params
            .parent
            .map(|parent| session.resolve_mailbox_id(parent));
        let parent = parent.transpose()?;
        session.create_mailbox(params.name, parent.as_deref())?;
        let name = params.name.to_string();
        Ok(PimMailboxCreated { id: None, name })
    }
}

impl<V> PimMailboxRename<V> for PimdirPimConfig {
    /// Queues the renaming of the collection the mailbox names for the
    /// owner to perform; no id until the sync brings it.
    async fn mailbox_rename(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimMailboxRenameParams<'_>,
    ) -> pim::Result<PimMailboxRenamed> {
        let mailbox = session.resolve_mailbox_id(params.mailbox)?;
        session.rename_mailbox(&mailbox, params.name)?;
        let name = params.name.to_string();
        Ok(PimMailboxRenamed { id: None, name })
    }
}

impl<V> PimMailboxDelete<V> for PimdirPimConfig {
    /// Queues the deletion of the collection the mailbox names for the
    /// owner to perform, giving its id.
    async fn mailbox_delete(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimMailboxDeleteParams<'_>,
    ) -> pim::Result<PimMailboxDeleted> {
        let mailbox = session.resolve_mailbox_id(params.mailbox)?;
        session.delete_mailbox(&mailbox)?;
        Ok(PimMailboxDeleted { id: mailbox })
    }
}

impl<V> PimEnvelopeList<V> for PimdirPimConfig {
    /// The page of the collection the mailbox names, newest first, from
    /// the stored summaries, beside the collection's live total.
    async fn envelope_list(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimEnvelopeListParams<'_>,
    ) -> pim::Result<PimEnvelopes> {
        let mailbox = session.resolve_mailbox_id(params.mailbox)?;
        Ok(session.list_envelopes(&mailbox, Some(params.page), params.size)?)
    }
}

impl<V> PimEnvelopeSearch<V> for PimdirPimConfig {
    /// The page of the hits of the search's filter, taken, in the collection
    /// the mailbox names, sorted in its order, else newest first, no total.
    async fn envelope_search(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimEnvelopeSearchParams<'_>,
    ) -> pim::Result<PimEnvelopes> {
        let mailbox = session.resolve_mailbox_id(params.mailbox)?;
        let (page, size) = (Some(params.page), params.size);
        let (filter, sort) = (params.search.filter, params.search.sort);
        let (envelopes, more) = session.search_envelopes(&mailbox, filter, sort, page, size)?;

        Ok(PimEnvelopes {
            envelopes,
            more,
            total: None,
            errors: Vec::new(),
        })
    }
}

impl<V> PimMessageGet<V> for PimdirPimConfig {
    /// Reads the message of a collection, staging its seen flag when asked.
    async fn message_get(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimMessageGetParams<'_>,
    ) -> pim::Result<PimMessage> {
        let PimMessageGetParams { mailbox, id, seen } = *params;
        Ok(session.get_message(mailbox, id, seen)?)
    }
}

impl<V> PimSubmit<V> for PimdirPimConfig {
    /// Queues the message under [`Self::outbox`] for the owner to send,
    /// carrying its copy when asked and a source declares sending.
    async fn submit(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimSubmitParams<'_>,
    ) -> pim::Result<PimSubmitOutput> {
        let outbox = self.outbox.as_deref();
        let sent = session.send_message(outbox, params.message, self.copy)?;
        session.carried = sent.carried;
        Ok(PimSubmitOutput::default())
    }
}

impl<V> PimMessageAdd<V> for PimdirPimConfig {
    /// Stages the message in the collection the mailbox names, giving its
    /// link id.
    async fn message_add(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimMessageAddParams<'_>,
    ) -> pim::Result<PimMessageAdded> {
        let mailbox = session.resolve_mailbox_id(params.mailbox)?;
        let staged = session.add_message(&mailbox, params.flags, params.message)?;
        Ok(PimMessageAdded {
            id: Some(staged.link_id),
        })
    }

    /// Stages the copy of the message just sent as [`Self::message_add`]
    /// does, unless the send carried it.
    async fn message_file(
        &self,
        io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimMessageFileParams<'_>,
    ) -> pim::Result<PimMessageAdded> {
        if mem::take(&mut session.carried) {
            return Ok(PimMessageAdded { id: None });
        }

        PimMessageAdd::message_add(self, io, session, &params.add).await
    }
}

impl<V> PimFlagWrite<V> for PimdirPimConfig {
    /// Stages the flag write on the messages the collection the mailbox
    /// names holds, for the owner to apply.
    async fn flag_write(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimFlagWriteParams<'_>,
    ) -> pim::Result<PimFlagged> {
        let mailbox = session.resolve_mailbox_id(params.mailbox)?;
        let spellings = pim_flag_spellings(params.flags);
        let done = session.store_flags(&mailbox, params.ids, params.flags, params.op)?;
        Ok(PimFlagged {
            count: done.count,
            errors: done.errors,
            spellings,
        })
    }
}

impl<V> PimMessageCopy<V> for PimdirPimConfig {
    /// Stages the copy of the messages between the collections the
    /// mailboxes name, for the owner to apply.
    async fn message_copy(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimMessageCopyParams<'_>,
    ) -> pim::Result<PimMessagesDone> {
        let from = session.resolve_mailbox_id(params.from)?;
        let to = session.resolve_mailbox_id(params.to)?;
        Ok(session.copy_messages(&from, &to, params.ids)?)
    }
}

impl<V> PimMessageMove<V> for PimdirPimConfig {
    /// Stages the move of the messages between the collections the
    /// mailboxes name, for the owner to apply.
    async fn message_move(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        params: &PimMessageCopyParams<'_>,
    ) -> pim::Result<PimMessagesDone> {
        let from = session.resolve_mailbox_id(params.from)?;
        let to = session.resolve_mailbox_id(params.to)?;
        Ok(session.move_messages(&from, &to, params.ids)?)
    }
}

impl<V> PimMessageTrash<V> for PimdirPimConfig {
    /// The store's collection of the trash role, `None` without one.
    async fn mailbox_trash(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
    ) -> pim::Result<Option<String>> {
        Ok(session.role_mailbox_id(&PimMailboxRole::Trash)?)
    }

    /// The id of the collection the mailbox names.
    async fn mailbox_resolve(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        mailbox: &str,
    ) -> pim::Result<String> {
        Ok(session.resolve_mailbox_id(mailbox)?)
    }

    /// Stages the removal of the messages from the trash, for the owner to
    /// apply.
    async fn message_expunge(
        &self,
        _io: Io<V>,
        session: &mut PimdirPimSession,
        mailbox: &str,
        ids: &[&str],
    ) -> pim::Result<PimMessagesDeleted> {
        let done = session.delete_messages(mailbox, ids)?;

        Ok(PimMessagesDeleted {
            deletion: PimDeletion::Removed,
            count: done.count,
            errors: done.errors,
        })
    }
}

impl<V> PimVacationGet<V> for PimdirPimConfig {}

impl<V> PimVacationSet<V> for PimdirPimConfig {}

/// How the store serves a write, per what its sources declare.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirStoreSupport {
    /// The level.
    pub level: PimdirStoreLevel,
    /// What the level leaves out, `None` for a full one.
    pub detail: Option<String>,
}

/// The level a store serves a write at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PimdirStoreLevel {
    /// Served.
    Full,
    /// Served in part.
    Partial,
    /// Not served.
    None,
}

/// A mailbox with what the store says it holds of its server.
pub struct PimdirCoveredMailbox {
    /// The mailbox, with both counts.
    pub mailbox: PimMailbox,
    /// The scope its sources' last closed rounds covered and when, `None`
    /// before every source closed one.
    pub coverage: Option<PimdirCoverage>,
    /// The round a source has under way, if any.
    pub round: Option<PimdirRoundState>,
}

/// A message staged for the owner: the queue row it waits in, and the link
/// id it is filed under once applied.
#[derive(Clone, Debug)]
pub struct PimdirStaged {
    /// The queue row.
    pub queue_id: PimdirActionHandle,
    /// The link id the message is stored under.
    pub link_id: String,
}

/// A message queued for sending.
#[derive(Clone, Debug)]
pub struct PimdirSubmitted {
    /// The `submit` row and the message's link id.
    pub staged: PimdirStaged,
    /// Whether the intent carries the copy, filed by the owner once sent.
    pub carried: bool,
}

/// A mailbox creation, renaming or deletion queued for the owner.
#[derive(Clone, Debug)]
pub struct PimdirQueuedIntent {
    /// The `collection-create`, `collection-rename` or `collection-delete`
    /// row.
    pub queue_id: PimdirActionHandle,
    /// The source that performs it on its server.
    pub source: String,
    /// The mailbox it renames or deletes, `None` for a creation, the new
    /// mailbox's id arriving with the sync.
    pub mailbox: Option<String>,
}

impl PimdirQueuedIntent {
    /// The intent `enqueued` queued for `source` on `mailbox`, warning of
    /// each partial support (STORAGE §15.6).
    fn new(enqueued: PimdirEnqueued, source: String, mailbox: Option<String>) -> Self {
        for partial in &enqueued.partial {
            warn!("{partial}");
        }
        Self {
            queue_id: enqueued.handle,
            source,
            mailbox,
        }
    }
}

/// A flag change staged on one message for the owner.
#[derive(Clone, Debug)]
pub struct PimdirFlagged {
    /// The message's public id.
    pub id: String,
    /// The `set-flags` row it waits in, `None` when the change left the
    /// message as it shows and nothing was staged.
    pub queue_id: Option<PimdirActionHandle>,
    /// Each partial support the source declares, as worded: the row is
    /// queued, but the server may keep less than it asks.
    pub partial: Vec<String>,
}

/// The sender and recipients a message is submitted with.
struct PimdirSubmission {
    /// The first `From:` address, bare.
    from: String,
    /// Every `To:`, `Cc:` and `Bcc:` address, bare, in header order.
    rcpts: Vec<String>,
    /// The decoded `Subject:`, when there is one.
    subject: Option<String>,
}

/// The top-level `and` clauses the store's reads express, every clause
/// still matched in memory, so a bound only skips unmatchable rows.
///
/// Bounds are UTC days compared with the sort key, the summary date as
/// `YYYY-MM-DDTHH:MM:SSZ` (STORAGE §9.3, Annex A.1), which sorts at or
/// above its day's key and below the next.
#[derive(Debug, Default, PartialEq)]
struct PimdirPushdown {
    /// The lowest sort key a match can have, inclusive: an undated row
    /// sorts below any.
    from: Option<String>,
    /// The sort key every match sorts below.
    before: Option<String>,
    /// Whether only unread mail matches: `not flag seen`.
    unread: bool,
}

impl PimdirPushdown {
    fn of(filter: &PimSearchFilter) -> Self {
        let mut pushdown = Self::default();
        pushdown.add(filter);
        pushdown
    }

    /// Narrows the bounds by `clause`, never past what it matches: the
    /// filter still runs on every row the walk reads.
    fn add(&mut self, clause: &PimSearchFilter) {
        use PimSearchFilter as Q;

        match clause {
            Q::And(left, right) => {
                self.add(left);
                self.add(right);
            }
            Q::Date(PimSearchDay { day, .. }) => {
                self.raise(day_key(*day));
                self.lower(next_day_key(*day));
            }
            Q::AfterDate(PimSearchDay { day, .. }) => self.raise(next_day_key(*day)),
            Q::BeforeDate(PimSearchDay { day, .. }) => self.lower(day_key(*day)),
            Q::Not(inner) => match inner.as_ref() {
                Q::AfterDate(PimSearchDay { day, .. }) => self.lower(next_day_key(*day)),
                Q::Flag(flag) if flag.iana == Some(PimFlagIana::Seen) => self.unread = true,
                _ => {}
            },
            _ => {}
        }
    }

    fn raise(&mut self, key: Option<String>) {
        if let Some(key) = key
            && self.from.as_ref().is_none_or(|from| key > *from)
        {
            self.from = Some(key);
        }
    }

    fn lower(&mut self, key: Option<String>) {
        if let Some(key) = key
            && self.before.as_ref().is_none_or(|before| key < *before)
        {
            self.before = Some(key);
        }
    }
}

/// The envelope of a stored item (no body read): the flags from the item,
/// the display fields from its mail summary, its id the item's public
/// `seq`.
pub fn item_envelope(item: &PimdirItem) -> PimEnvelope {
    envelope(
        item.seq.to_string(),
        &item.flags,
        mail_summary(item.summary.as_ref()),
    )
}

/// The envelope of a flag set and a mail summary, `id` being the public
/// `seq`.
pub fn envelope(
    id: String,
    flags: &PimdirFlags,
    summary: Option<&PimdirMailSummary>,
) -> PimEnvelope {
    let mail = summary.cloned().unwrap_or_default();

    PimEnvelope {
        id,
        message_id: mail.message_id,
        in_reply_to: mail.in_reply_to,
        flags: pim_flags(known_flags(flags)),
        subject: Some(mail.subject).filter(|subject| !subject.is_empty()),
        from: mail.from.into_iter().map(address).collect(),
        to: mail.to.into_iter().map(address).collect(),
        date: mail
            .date
            .as_deref()
            .and_then(|date| DateTime::parse_from_rfc3339(date).ok()),
        size: mail.size,
        has_attachment: mail.attachment,
    }
}

/// The mail summary a read carries, none for an unfetched or non-mail item.
pub fn mail_summary(summary: Option<&PimdirSummary>) -> Option<&PimdirMailSummary> {
    match summary {
        Some(PimdirSummary::Mail(mail)) => Some(mail),
        _ => None,
    }
}

/// Whether two flags are one: the same IANA keyword, else the same keyword
/// spelled in any case.
pub fn same_flag(a: &PimFlag, b: &PimFlag) -> bool {
    match (a.iana, b.iana) {
        (Some(a), Some(b)) => a == b,
        (None, None) => a.raw.eq_ignore_ascii_case(&b.raw),
        _ => false,
    }
}

/// Where a 1-indexed page ends in the full listing, `None` with no page
/// size, which asks for everything.
fn page_end(page: Option<u32>, page_size: Option<u32>) -> Option<usize> {
    let size = page_size? as usize;
    let page = page.unwrap_or(1).max(1) as usize;
    Some((page - 1).saturating_mul(size).saturating_add(size))
}

/// Whether a page follows page `page` of `page_size` among `count` items.
fn page_follows(count: u64, page: Option<u32>, page_size: Option<u32>) -> bool {
    let Some(size) = page_size.filter(|size| *size > 0) else {
        return false;
    };

    let page = page.unwrap_or(1).max(1);
    u64::from(page) * u64::from(size) < count
}

/// 1-indexed in-memory pagination; `page_size = None` returns the full slice.
fn paginate<T>(items: Vec<T>, page: Option<u32>, page_size: Option<u32>) -> Vec<T> {
    let Some(size) = page_size else {
        return items;
    };
    if size == 0 {
        return Vec::new();
    }
    let page = page.unwrap_or(1).max(1);
    let skip = ((page - 1) as usize).saturating_mul(size as usize);
    if skip >= items.len() {
        return Vec::new();
    }
    items.into_iter().skip(skip).take(size as usize).collect()
}

/// The account a session reads, configured or derived.
///
/// Several mail accounts and none configured are refused rather than
/// guessed; a name a store with collections lacks is refused, not read as
/// empty.
fn resolve_account(reader: &PimdirReader, configured: Option<String>) -> Result<Option<String>> {
    if let Some(account) = configured {
        let held = reader
            .accounts_of(None)
            .map_err(|err| PimdirPimError::store(err, "List pimdir accounts"))?;
        let named = Some(account.as_str());
        if !held.is_empty() && !held.iter().any(|held| held.as_deref() == named) {
            return Err(PimdirPimError::AccountUnknown(account));
        }
        return Ok(Some(account));
    }

    let accounts = reader
        .accounts_of(Some(MAIL_KIND))
        .map_err(|err| PimdirPimError::store(err, "List pimdir accounts"))?;

    match accounts.as_slice() {
        [] | [_] => Ok(accounts.into_iter().next().flatten()),
        _ => Err(PimdirPimError::AccountAmbiguous(accounts)),
    }
}

/// The id of the one collection carrying `role`, `None` when none does.
///
/// Several are refused, picking one silently being how messages end up in
/// the wrong place.
fn with_role(collections: &[PimdirCollection], role: &PimMailboxRole) -> Result<Option<String>> {
    let carries = |collection: &&PimdirCollection| {
        let carried = collection.role.as_deref().map(PimMailboxRole::parse);
        carried.as_ref() == Some(role)
    };
    let mut matches = collections.iter().filter(carries);

    let Some(first) = matches.next() else {
        return Ok(None);
    };

    let others: Vec<String> = matches.map(|m| m.id.clone()).collect();
    if !others.is_empty() {
        let ids = iter::once(first.id.clone()).chain(others).collect();
        let role = role.name().to_string();
        return Err(PimdirPimError::RoleAmbiguous { role, ids });
    }

    Ok(Some(first.id.clone()))
}

/// The refusal of a mailbox intent no source declares, `verb` naming it.
fn unserved(verb: &str) -> PimdirPimError {
    PimdirPimError::Unserved(format!(
        "The sources of this store declare no capabilities, so its sync engine cannot {verb} a \
         mailbox"
    ))
}

/// The refusal of creating `name`, a mailbox the store holds or queues, as
/// `text` words it.
fn existing_mailbox(name: &str, text: String) -> PimdirPimError {
    PimdirPimError::MailboxDuplicate(text)
        .context(format!("Cannot create mailbox `{name}`: it exists already"))
}

/// The item error of the message `id` the mailbox does not hold.
fn missing_message(id: &str) -> (Option<String>, PimError) {
    let err = PimError::new(PimErrorCode::MessageNotFound, MESSAGE_MISSING);
    (Some(id.to_string()), err)
}

/// The Annex B name of a write, as a store's sources declare it (`mailbox.`
/// read as `collection.`, the trash a move).
///
/// `None` for a read, answered locally, and an account feature, not held.
fn annex_b_name(capability: C) -> Option<&'static str> {
    let name = match capability {
        C::MailboxCreate => "collection.create",
        C::MailboxRename => "collection.rename",
        C::MailboxDelete => "collection.delete",
        C::MessageAdd | C::MessageFile => "mail.message.add",
        C::MessageCopy => "mail.message.copy",
        C::MessageMove | C::MessageTrash => "mail.message.move",
        C::MessageRemove => "mail.message.remove",
        C::FlagsSeen => "mail.flags.seen",
        C::FlagsAnswered => "mail.flags.answered",
        C::FlagsFlagged => "mail.flags.flagged",
        C::FlagsDraft => "mail.flags.draft",
        C::FlagsImportant => "mail.flags.important",
        C::FlagsJunk => "mail.flags.junk",
        C::Submit => "mail.submit",
        C::SubmitCopy => "mail.submit.copy",
        C::MailboxList
        | C::EnvelopeList
        | C::EnvelopeSearch
        | C::Search(_)
        | C::MessageRead
        | C::AttachmentList
        | C::Vacation => return None,
    };

    Some(name)
}

/// Logs each partial support the gate (STORAGE §15.6) passed `rows` with.
fn warn_partials(rows: &[PimdirEnqueued]) {
    for partial in rows.iter().flat_map(|row| &row.partial) {
        warn!("{partial}");
    }
}

/// The flags of a set, none when the set is unknown, in the set's order.
fn known_flags(flags: &PimdirFlags) -> Vec<PimFlag> {
    let known = flags.known().into_iter().flatten();
    known.map(|raw| PimFlag::from_raw(raw.as_str())).collect()
}

/// A summary's canonical address as io-pim's.
fn address(address: PimdirAddress) -> PimAddress {
    PimAddress {
        name: address.name,
        email: address.address,
    }
}

/// Applies a flag op to a base set, giving the set `SetFlags` stores.
///
/// An add or remove on an unknown base is refused, as it would erase the
/// server's set. Flags match as [`same_flag`] reads them, so `\seen` or
/// Thunderbird's `Junk` is the marker an add of `\Seen` or `$Junk` keeps.
fn apply_flag_op(current: &PimdirFlags, flags: &[PimFlag], op: PimFlagOp) -> Result<PimdirFlags> {
    if matches!(op, PimFlagOp::Set) {
        let empty = PimdirFlags::Known(Default::default());
        return apply_flag_op(&empty, flags, PimFlagOp::Add);
    }
    let Some(current) = current.known() else {
        return Err(PimdirPimError::FlagsUnsynced);
    };
    let held = |raw: &str, flag: &PimFlag| same_flag(&PimFlag::from_raw(raw), flag);
    match op {
        PimFlagOp::Set | PimFlagOp::Add => {
            let mut set = current.clone();
            for flag in flags {
                if !set.iter().any(|raw| held(raw, flag)) {
                    set.insert(flag.raw.clone());
                }
            }
            Ok(PimdirFlags::Known(set))
        }
        PimFlagOp::Remove => {
            let mut set = current.clone();
            set.retain(|raw| !flags.iter().any(|flag| held(raw, flag)));
            Ok(PimdirFlags::Known(set))
        }
    }
}

/// Parses a message id, the public `seq`, refused as not found when it is
/// not a number.
fn parse_id(id: &str) -> Result<i64> {
    id.parse::<i64>().map_err(|_| {
        let text = format!("Invalid message id `{id}` (expected a number)");
        PimdirPimError::MessageNotFound(text)
    })
}

/// Whether a filter holds a body clause anywhere, which only a body read
/// answers.
fn reads_body(filter: &PimSearchFilter) -> bool {
    use PimSearchFilter as Q;

    match filter {
        Q::And(left, right) | Q::Or(left, right) => reads_body(left) || reads_body(right),
        Q::Not(inner) => reads_body(inner),
        Q::Body(_) | Q::Text(_) => true,
        _ => false,
    }
}

/// A day as the sort key it bounds, `None` for a year the key's four
/// digits cannot spell.
fn day_key(day: NaiveDate) -> Option<String> {
    (0..=9999)
        .contains(&day.year())
        .then(|| day.format("%Y-%m-%d").to_string())
}

/// The day after `day` as a sort key.
fn next_day_key(day: NaiveDate) -> Option<String> {
    day.succ_opt().and_then(day_key)
}

/// Whether a search order is the store's own (none, or `date desc`), the
/// undated last and ties in the order read.
fn is_store_order(sort: Option<&PimSearchSort>) -> bool {
    sort.is_none_or(|sort| sort.key == PimSearchSortKey::Date && sort.descending)
}

/// Whether a row's sort key is its summary date as `YYYY-MM-DDTHH:MM:SSZ`
/// (empty when undated), which the search bounds and early stop rest on.
fn in_store_order(item: &PimdirItem) -> bool {
    let date = mail_summary(item.summary.as_ref())
        .and_then(|mail| mail.date.as_deref())
        .filter(|date| DateTime::parse_from_rfc3339(date).is_ok());
    match date {
        None => item.sort_key.is_empty(),
        Some(date) => {
            date == item.sort_key
                && NaiveDateTime::parse_from_str(date, KEY_FORMAT)
                    .is_ok_and(|at| at.format(KEY_FORMAT).to_string() == date)
        }
    }
}

/// The envelope a message is submitted with, derived from its headers:
/// `From:` the sender, `To:`, `Cc:` and `Bcc:` the recipients.
///
/// A message with no `From:` address or no recipient is refused, since no
/// transport can submit it, and so is an address holding a control
/// character.
fn submission(raw: &[u8]) -> Result<PimdirSubmission> {
    let opts = MimeParseOptions {
        structure_depth: Some(0),
        ..Default::default()
    };
    let parsed = MimeCst::parse_with(raw, opts);
    let root = &parsed.root;

    let from = root
        .header::<FROM>()
        .and_then(|list| addresses(&list).into_iter().next())
        .ok_or_else(|| {
            PimdirPimError::Refused(String::from("No `From:` header found in raw message"))
        })?;

    let rcpts: Vec<String> = [
        root.header::<TO>(),
        root.header::<CC>(),
        root.header::<BCC>(),
    ]
    .into_iter()
    .flatten()
    .flat_map(|list| addresses(&list))
    .collect();

    if rcpts.is_empty() {
        let text = "No `To:` / `Cc:` / `Bcc:` recipients found in raw message";
        return Err(PimdirPimError::Refused(text.to_string()));
    }

    let mut all = iter::once(&from).chain(&rcpts);
    if let Some(address) = all.find(|address| address.contains(char::is_control)) {
        return Err(PimdirPimError::Refused(format!(
            "Invalid email address `{}` in envelope: it holds a control character",
            address.escape_debug()
        )));
    }

    Ok(PimdirSubmission {
        from,
        rcpts,
        subject: root.header::<SUBJECT>(),
    })
}

/// Flattens an address list, groups included, into bare `local-part@domain`
/// strings.
fn addresses(list: &MimeAddressList) -> Vec<String> {
    list.mailboxes()
        .filter_map(|mailbox| mailbox.address.clone())
        .filter(|email| !email.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use alloc::{
        boxed::Box,
        collections::BTreeSet,
        format,
        string::{String, ToString},
        vec,
        vec::Vec,
    };

    use std::{error::Error, path::Path};

    use chrono::{DateTime, Datelike, FixedOffset, NaiveDate};
    use io_pim::{
        capability::PimCapability,
        error::PimErrorCode,
        mail::{
            envelope::{PimAddress, PimEnvelope},
            flag::{PimFlag, PimFlagIana, PimFlagOp},
            mailbox::PimMailboxRole,
            search::{
                PimSearchDay, PimSearchFilter, PimSearchSort, PimSearchSortKey, PimSearchText,
            },
        },
    };
    use jiff::{Timestamp, tz::TimeZone};
    use serde_json::json;

    use crate::{
        capability::{self, PimdirCapability, PimdirSupport},
        change::PimdirWriteOp,
        client::{
            PimdirStore,
            pim::{
                KEY_FORMAT, MAIL_KIND, PimdirPimConfig, PimdirPimError, PimdirPimSession,
                PimdirPushdown, PimdirStoreLevel, annex_b_name, apply_flag_op, item_envelope,
                page_end, page_follows, paginate, submission, with_role,
            },
            reader::{PimdirCollection, PimdirItem},
        },
        codec::PimdirAction,
        collection::{PimdirCheckpoint, PimdirCollectionId, PimdirScope},
        intent::PimdirSubmit,
        placement::{
            PimdirBase, PimdirFlags, PimdirHandle, PimdirLevel, PimdirLinkId, PimdirPlacement,
            PimdirStatus,
        },
        search::query::{
            PimdirQuery, PimdirQueryDate, PimdirQueryDateRange, PimdirQueryPredicate,
            PimdirQueryText, PimdirQueryTextField,
        },
        summary::{PimdirAddress, PimdirSummary, mail::PimdirMailSummary},
    };

    /// The producer name the tests stage under.
    const PRODUCER: &str = "pim-test";

    /// Opens the session of the store at `dir`, for `account`.
    fn open(dir: &Path, account: Option<&str>) -> PimdirPimSession {
        let config = PimdirPimConfig {
            root: dir.to_path_buf(),
            account: account.map(String::from),
            producer: PRODUCER.into(),
            outbox: None,
            copy: false,
        };
        PimdirPimSession::open(&config).unwrap()
    }

    /// The envelopes of a listing page, its count left out.
    fn envelopes(
        session: &PimdirPimSession,
        mailbox: &str,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> crate::client::pim::Result<Vec<PimEnvelope>> {
        let listed = session.list_envelopes(mailbox, page, page_size)?;
        Ok(listed.envelopes)
    }

    /// The flags of a message as the store holds them, `None` when never
    /// synced, read through the session's item.
    fn read_flags(session: &PimdirPimSession, mailbox: &str, id: &str) -> Option<Vec<String>> {
        let collection = session.hub_id(mailbox).unwrap();
        let item = session.item(&collection, id).unwrap().unwrap();
        item.flags.known().map(|set| set.iter().cloned().collect())
    }

    /// The code of the store failure at the bottom of a context chain.
    fn store_code(err: &PimdirPimError) -> Option<&'static str> {
        match err {
            PimdirPimError::Context { cause, .. } => store_code(cause),
            PimdirPimError::Store(err) => Some(err.code()),
            _ => None,
        }
    }

    /// The failure at the bottom of a context chain.
    fn root_cause(err: &PimdirPimError) -> &PimdirPimError {
        match err {
            PimdirPimError::Context { cause, .. } => root_cause(cause),
            err => err,
        }
    }

    /// An error and its causes, outermost first, joined by `: `.
    fn chain(err: &PimdirPimError) -> String {
        let mut text = err.to_string();
        let mut source = err.source();
        while let Some(err) = source {
            text.push_str(": ");
            text.push_str(&err.to_string());
            source = err.source();
        }
        text
    }

    /// Every field of an envelope, spelled for comparison.
    fn shape(envelope: &PimEnvelope) -> String {
        let address = |a: &PimAddress| (a.name.clone(), a.email.clone());
        format!(
            "{:?}",
            (
                &envelope.id,
                &envelope.message_id,
                &envelope.in_reply_to,
                &envelope.flags,
                &envelope.subject,
                envelope.from.iter().map(address).collect::<Vec<_>>(),
                envelope.to.iter().map(address).collect::<Vec<_>>(),
                envelope.date,
                envelope.size,
                envelope.has_attachment,
            )
        )
    }

    /// The shapes of envelopes, in their order.
    fn shapes(envelopes: &[PimEnvelope]) -> Vec<String> {
        envelopes.iter().map(shape).collect()
    }

    /// The ids of search hits, in their order.
    fn ids(envelopes: &[PimEnvelope]) -> Vec<&str> {
        Vec::from_iter(envelopes.iter().map(|envelope| envelope.id.as_str()))
    }

    /// A search query lowered to io-pim's filter and sort.
    struct SearchQuery {
        filter: Option<PimSearchFilter>,
        sort: Option<PimSearchSort>,
    }

    /// The instant the queries are read at: 2026-11-21T12:00:00Z.
    const NOW: i64 = 1_795_262_400;

    /// Seconds in a day.
    const DAY: i64 = 86_400;

    /// Reads `text` as pimdir SEARCH §8, then an optional ` sort:<order>`,
    /// at [`NOW`] in UTC, lowered as an application lowers it.
    fn search_query(text: &str) -> SearchQuery {
        let (text, order) = match text
            .rsplit_once(" sort:")
            .or(text.strip_prefix("sort:").map(|o| ("", o)))
        {
            Some((text, order)) => (text, Some(order)),
            None => (text, None),
        };
        let filter = match text.trim().is_empty() {
            true => None,
            false => Some(lower(&PimdirQuery::parse(text).unwrap())),
        };
        let sort = order.map(|order| {
            let (key, descending) = match order {
                "newest-first" => (PimSearchSortKey::Date, true),
                "oldest-first" => (PimSearchSortKey::Date, false),
                "title" => (PimSearchSortKey::Subject, false),
                "sender" => (PimSearchSortKey::From, false),
                order => panic!("unknown order {order}"),
            };
            PimSearchSort { key, descending }
        });
        SearchQuery { filter, sort }
    }

    /// The filter a query lowers to, in UTC.
    fn lower(query: &PimdirQuery) -> PimSearchFilter {
        use PimSearchFilter as Q;

        let fold = |operands: &[PimdirQuery], join: fn(Box<Q>, Box<Q>) -> Q| -> Q {
            let mut lowered = operands.iter().map(lower);
            let first = lowered.next().unwrap();
            lowered.fold(first, |left, right| join(Box::new(left), Box::new(right)))
        };

        match query {
            PimdirQuery::And(operands) => fold(operands, Q::And),
            PimdirQuery::Or(operands) => fold(operands, Q::Or),
            PimdirQuery::Not(operand) => Q::Not(Box::new(lower(operand))),
            PimdirQuery::Group(operand) => lower(operand),
            PimdirQuery::Term(term) => match &term.predicate {
                PimdirQueryPredicate::Text { field, text } => match field {
                    PimdirQueryTextField::Title => Q::Subject(leaf(text)),
                    PimdirQueryTextField::Body => Q::Body(leaf(text)),
                    _ => Q::Text(leaf(text)),
                },
                PimdirQueryPredicate::Address { role, text } => {
                    let text = leaf(text);
                    match role.map(|role| role.as_str()) {
                        Some("from") => Q::From(text),
                        Some("to") => Q::To(text),
                        Some("cc") => Q::Cc(text),
                        Some("bcc") => Q::Bcc(text),
                        _ => Q::Address(text),
                    }
                }
                PimdirQueryPredicate::Flag(flag) => Q::Flag(PimFlag::from_raw(flag.as_str())),
                PimdirQueryPredicate::HasAttachment => Q::Attachment,
                PimdirQueryPredicate::Mid(id) => Q::MessageId(id.clone()),
                PimdirQueryPredicate::Date(range) => dates(range),
                predicate => panic!("cannot search `{}` in mail", predicate.name()),
            },
        }
    }

    /// The text of a leaf, its prefix and phrase marks kept.
    fn leaf(text: &PimdirQueryText) -> PimSearchText {
        PimSearchText {
            text: text.text.clone(),
            phrase: text.phrase,
            prefix: text.prefix,
        }
    }

    /// A date range as the clauses bounding it: a side a calendar point
    /// names as a day, the others as an instant.
    fn dates(range: &PimdirQueryDateRange) -> PimSearchFilter {
        use PimSearchFilter as Q;

        let zone = TimeZone::UTC;
        let (since, until) = range.bounds(NOW, &zone);
        let calendar = |point: &Option<PimdirQueryDate>| {
            matches!(
                point,
                Some(
                    PimdirQueryDate::Year(_)
                        | PimdirQueryDate::Month { .. }
                        | PimdirQueryDate::Day { .. }
                        | PimdirQueryDate::Today
                        | PimdirQueryDate::Yesterday
                )
            )
        };
        let day = |seconds: i64| -> Option<NaiveDate> {
            let Ok(instant) = Timestamp::from_second(seconds) else {
                return DateTime::from_timestamp(seconds, 0).map(|utc| utc.date_naive());
            };
            let date = instant.to_zoned_datetime(zone.clone()).date();
            NaiveDate::from_ymd_opt(
                i32::from(date.year()),
                date.month() as u32,
                date.day() as u32,
            )
        };
        let instant = |seconds: i64| -> Option<DateTime<FixedOffset>> {
            DateTime::from_timestamp(seconds, 0).map(|instant| instant.fixed_offset())
        };
        let span = |day: NaiveDate| -> Option<(i64, i64)> {
            let point = PimdirQueryDate::Day {
                year: u16::try_from(day.year()).ok()?,
                month: day.month() as u8,
                day: day.day() as u8,
            };
            let range = PimdirQueryDateRange {
                start: Some(point.clone()),
                end: Some(point),
                point: true,
            };
            match range.bounds(NOW, &zone) {
                (Some(start), Some(end)) => Some((start, end)),
                _ => None,
            }
        };

        let first = since.filter(|_| calendar(&range.start)).and_then(day);
        let after = until.filter(|_| calendar(&range.end)).and_then(day);
        if let (Some(first), Some(after), Some(start), Some(end)) = (first, after, since, until)
            && first.succ_opt() == Some(after)
        {
            return Q::Date(PimSearchDay {
                day: first,
                start,
                end,
            });
        }

        let since = since.and_then(|since| match calendar(&range.start) {
            true => day(since).and_then(|day| day.pred_opt()).map(|day| {
                let start = span(day).map_or(since - DAY, |(start, _)| start);
                Q::AfterDate(PimSearchDay {
                    day,
                    start,
                    end: since,
                })
            }),
            false => instant(since - 1).map(Q::AfterInstant),
        });
        let until = until.and_then(|until| match calendar(&range.end) {
            true => day(until).map(|day| {
                let end = span(day).map_or(until + DAY, |(_, end)| end);
                Q::BeforeDate(PimSearchDay {
                    day,
                    start: until,
                    end,
                })
            }),
            false => instant(until).map(Q::BeforeInstant),
        });
        match (since, until) {
            (Some(since), Some(until)) => Q::And(Box::new(since), Box::new(until)),
            (Some(since), None) => since,
            (None, Some(until)) => until,
            (None, None) => panic!("a date range open on both sides"),
        }
    }

    /// A mailbox carries the role its server stated, which the sync engine
    /// recorded in the store (STORAGE §14), and none otherwise.
    #[test]
    fn a_mailbox_lists_the_role_its_store_records() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = PimdirStore::open(dir.path()).unwrap().for_account("work");
            for id in ["imap/INBOX", "imap/Sent Items", "imap/Work"] {
                store.ensure_collection(id, MAIL_KIND).unwrap();
            }
            store
                .set_collection_role("imap/INBOX", Some("inbox"))
                .unwrap();
            store
                .set_collection_role("imap/Sent Items", Some("sent"))
                .unwrap();
        }

        let session = open(dir.path(), None);
        let roles: Vec<(String, Option<PimMailboxRole>)> = session
            .list_mailboxes(false)
            .unwrap()
            .into_iter()
            .map(|mailbox| (mailbox.id, mailbox.role))
            .collect();
        assert_eq!(
            roles,
            [
                ("imap/INBOX".into(), Some(PimMailboxRole::Inbox)),
                ("imap/Sent Items".into(), Some(PimMailboxRole::Sent)),
                ("imap/Work".into(), None),
            ]
        );
    }

    /// A role name addresses the mailbox the store records it on, after the
    /// collection ids; a name does not.
    #[test]
    fn a_role_name_addresses_its_mailbox() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = PimdirStore::open(dir.path()).unwrap();
            for id in ["imap/INBOX", "imap/Trash", "imap/Bin", "imap/Junk"] {
                store.ensure_collection(id, MAIL_KIND).unwrap();
            }
            store
                .set_collection_role("imap/INBOX", Some("inbox"))
                .unwrap();
            for id in ["imap/Trash", "imap/Bin"] {
                store.set_collection_role(id, Some("trash")).unwrap();
            }
        }
        let session = open(dir.path(), None);

        assert_eq!(session.hub_id("inbox").unwrap(), "imap/INBOX");
        assert_eq!(session.hub_id("INBOX").unwrap(), "imap/INBOX");
        assert!(envelopes(&session, "inbox", None, None).is_ok());
        assert_eq!(session.hub_id("imap/Junk").unwrap(), "imap/Junk");
        let err = session.hub_id("junk").unwrap_err().to_string();
        assert!(err.contains("not found"), "{err}");
        assert_eq!(session.hub_id("trash").unwrap(), "imap/Bin");
        assert_eq!(
            session.role_mailbox_id(&PimMailboxRole::Inbox).unwrap(),
            Some("imap/INBOX".into())
        );
        assert_eq!(
            session.role_mailbox_id(&PimMailboxRole::Sent).unwrap(),
            None
        );
    }

    /// A mail collection `id` carrying `role`.
    fn collection(id: &str, role: Option<&str>) -> PimdirCollection {
        PimdirCollection {
            id: id.into(),
            account: None,
            kind: MAIL_KIND.into(),
            name: id.into(),
            parent: None,
            color: None,
            description: None,
            sort_order: None,
            generation: 1,
            role: role.map(String::from),
            coverage: None,
        }
    }

    /// Several mailboxes carrying one role is an error naming each, rather
    /// than a pick.
    #[test]
    fn a_role_several_mailboxes_carry_is_refused() {
        let collections = [
            collection("m1", Some("inbox")),
            collection("m2", Some("sent")),
            collection("m3", Some("trash")),
            collection("m4", Some("trash")),
        ];

        let sent = with_role(&collections, &PimMailboxRole::Sent).unwrap();
        assert_eq!(sent.as_deref(), Some("m2"));

        let err = with_role(&collections, &PimMailboxRole::Trash).unwrap_err();
        let PimdirPimError::RoleAmbiguous { role, ids } = &err else {
            panic!("expected an ambiguous role, got {err:?}");
        };
        assert_eq!(role, "trash");
        assert_eq!(ids, &["m3", "m4"]);
        let text = err.to_string();
        assert!(text.contains("m3, m4"), "got: {text}");
    }

    /// A mailbox carries the coverage its sources' closed rounds left and
    /// the round one has under way; one no round closed on carries none.
    #[test]
    fn a_mailbox_lists_its_coverage_and_round() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = PimdirStore::open(dir.path())
                .unwrap()
                .for_source("imap")
                .unwrap();
            for id in ["imap/INBOX", "imap/Work"] {
                store.ensure_collection(id, MAIL_KIND).unwrap();
            }
            let inbox = PimdirCollectionId("imap/INBOX".into());
            let work = PimdirCollectionId("imap/Work".into());
            store
                .write(vec![
                    PimdirWriteOp::OpenRound {
                        collection: inbox.clone(),
                        scope: PimdirScope::since("2026-09-07T00:00:00Z"),
                        band: false,
                    },
                    PimdirWriteOp::CloseRound {
                        collection: inbox.clone(),
                        coverage: PimdirScope::since("2026-09-07T00:00:00Z"),
                        checkpoint: None,
                    },
                ])
                .unwrap();
            store
                .write(vec![PimdirWriteOp::OpenRound {
                    collection: inbox,
                    scope: PimdirScope::unbounded(),
                    band: false,
                }])
                .unwrap();
            store
                .write(vec![PimdirWriteOp::OpenRound {
                    collection: work,
                    scope: PimdirScope::since("2026-09-07T00:00:00Z"),
                    band: false,
                }])
                .unwrap();
        }

        let session = open(dir.path(), None);
        let mailboxes = session.list_covered_mailboxes().unwrap();
        assert_eq!(mailboxes.len(), 2);

        let inbox = &mailboxes[0];
        assert_eq!(inbox.mailbox.id, "imap/INBOX");
        assert_eq!(
            (inbox.mailbox.total, inbox.mailbox.unread),
            (Some(0), Some(0))
        );
        let coverage = inbox.coverage.as_ref().expect("a closed round covers");
        assert_eq!(
            coverage.scope.since.as_deref(),
            Some("2026-09-07T00:00:00Z")
        );
        assert_eq!(coverage.scope.until, None);
        assert!(!coverage.at.is_empty());
        let round = inbox.round.as_ref().expect("a round is under way");
        assert_eq!(round.scope, PimdirScope::unbounded());

        let work = &mailboxes[1];
        assert_eq!(work.mailbox.id, "imap/Work");
        assert_eq!(work.coverage, None);
        assert_eq!(
            work.round
                .as_ref()
                .map(|round| round.scope.since.as_deref()),
            Some(Some("2026-09-07T00:00:00Z"))
        );
    }

    /// The attachment mark reads as stored: set, cleared, or not known.
    #[test]
    fn the_attachment_mark_reads_as_stored() {
        for mark in [Some(true), Some(false), None] {
            let envelope = item_envelope(&item(
                1,
                "x@y",
                known(&[]),
                PimdirMailSummary {
                    attachment: mark,
                    ..Default::default()
                },
            ));
            assert_eq!(envelope.has_attachment, mark);
        }
    }

    /// A stored item at the `Meta` tier: a mail summary and no body.
    fn item(seq: i64, link_id: &str, flags: PimdirFlags, mail: PimdirMailSummary) -> PimdirItem {
        PimdirItem {
            seq,
            link_id: PimdirLinkId(link_id.into()),
            flags,
            sort_key: String::new(),
            object: None,
            level: PimdirLevel::Meta,
            summary: Some(PimdirSummary::Mail(mail)),
            retention: None,
        }
    }

    fn known(flags: &[&str]) -> PimdirFlags {
        PimdirFlags::from_iter(flags.iter().copied())
    }

    fn person(address: &str, name: Option<&str>) -> PimdirAddress {
        PimdirAddress {
            address: address.into(),
            name: name.map(String::from),
        }
    }

    #[test]
    fn envelope_is_built_from_the_summary_without_a_body() {
        let item = item(
            42,
            "x@y",
            known(&["\\Seen"]),
            PimdirMailSummary {
                message_id: Some("x@y".into()),
                in_reply_to: vec!["parent@y".into()],
                subject: "Hi".into(),
                date: Some("2026-08-01T10:00:00Z".into()),
                size: Some(99),
                attachment: Some(true),
                from: vec![person("a@x.org", Some("Alice"))],
                to: vec![person("b@x.org", None)],
                ..Default::default()
            },
        );
        let envelope = item_envelope(&item);
        assert_eq!(envelope.id, "42");
        assert_eq!(envelope.message_id.as_deref(), Some("x@y"));
        assert_eq!(envelope.in_reply_to, ["parent@y"]);
        assert_eq!(envelope.subject.as_deref(), Some("Hi"));
        assert_eq!(envelope.from[0].email, "a@x.org");
        assert_eq!(envelope.from[0].name.as_deref(), Some("Alice"));
        assert_eq!(envelope.to[0].email, "b@x.org");
        assert_eq!(envelope.to[0].name, None);
        assert_eq!(
            envelope.date.map(|date| date.to_rfc3339()).as_deref(),
            Some("2026-08-01T10:00:00+00:00")
        );
        assert_eq!(envelope.size, Some(99));
        assert_eq!(envelope.has_attachment, Some(true));
        assert!(envelope.flags.iter().any(|f| f.raw == "\\Seen"));
    }

    /// A `Message-ID` held twice is keyed apart under a minted one, and
    /// both list as envelopes under distinct `seq`s, the minted key hidden.
    #[test]
    fn two_items_sharing_a_message_id_project_two_public_ids() {
        let twice = || PimdirMailSummary {
            message_id: Some("twice@host".into()),
            subject: "Twice".into(),
            ..Default::default()
        };

        let bare = item_envelope(&item(11, "twice@host", known(&[]), twice()));
        let minted = item_envelope(&item(12, "dup:twice@host#1174", known(&[]), twice()));

        assert_eq!(bare.message_id.as_deref(), Some("twice@host"));
        assert_eq!(bare.message_id, minted.message_id);
        assert_eq!(bare.id, "11");
        assert_eq!(minted.id, "12");
        assert!(!minted.id.contains("dup:"), "got {}", minted.id);
    }

    /// Markers nobody has read are not markers nobody holds: an item
    /// enumerated but never fetched must not render as a message with no
    /// flags at all.
    #[test]
    fn an_unread_flag_set_renders_as_no_flags_rather_than_panicking() {
        let item = PimdirItem {
            seq: 1,
            link_id: PimdirLinkId("x@y".into()),
            flags: PimdirFlags::Unknown,
            sort_key: String::new(),
            object: None,
            level: PimdirLevel::Meta,
            summary: None,
            retention: None,
        };
        let envelope = item_envelope(&item);
        assert!(envelope.flags.is_empty());
        assert_eq!(envelope.id, "1");
        assert_eq!(envelope.subject, None);
    }

    #[test]
    fn flag_ops_add_set_and_remove() {
        let base = known(&["\\Seen"]);
        let flagged = [PimFlag::from_raw("\\Flagged")];
        let added = apply_flag_op(&base, &flagged, PimFlagOp::Add).unwrap();
        assert!(added.contains("\\Seen") && added.contains("\\Flagged"));
        let set = apply_flag_op(&base, &flagged, PimFlagOp::Set).unwrap();
        assert!(!set.contains("\\Seen") && set.contains("\\Flagged"));
        let seen = [PimFlag::from_raw("\\Seen")];
        let removed = apply_flag_op(&base, &seen, PimFlagOp::Remove).unwrap();
        assert!(!removed.contains("\\Seen"));
    }

    /// An add or remove onto an unknown set is refused, as it would erase
    /// the server's set; a set replaces it anyway, so it stages.
    #[test]
    fn a_flag_op_on_an_unknown_set_is_refused_but_a_set() {
        let seen = [PimFlag::from_raw("\\Seen")];
        for op in [PimFlagOp::Add, PimFlagOp::Remove] {
            let err = apply_flag_op(&PimdirFlags::Unknown, &seen, op)
                .unwrap_err()
                .to_string();
            assert!(err.contains("never synced"), "{err}");
        }

        let staged = apply_flag_op(&PimdirFlags::Unknown, &seen, PimFlagOp::Set).unwrap();
        assert_eq!(staged.known().map(BTreeSet::len), Some(1));
        assert!(staged.contains("\\Seen"));
    }

    /// A store holding one mail collection, `imap/Sent`, and the session
    /// reading it.
    fn sent_store() -> (tempfile::TempDir, PimdirPimSession) {
        let dir = tempfile::tempdir().unwrap();
        let store = PimdirStore::open(dir.path()).unwrap();
        store.ensure_collection("imap/Sent", MAIL_KIND).unwrap();
        drop(store);

        let session = open(dir.path(), None);
        (dir, session)
    }

    const RAW: &[u8] = b"From: a@x.org\r\nTo: b@y.org\r\nBcc: c@y.org\r\nSubject: hi\r\n\r\nhello";

    #[test]
    fn a_send_asking_for_a_copy_leaves_it_to_the_caller_on_an_undeclared_owner() {
        let (dir, session) = sent_store();
        syncs(dir.path());

        let carried = session.send_message(Some("imap/Sent"), RAW, true).unwrap();

        assert!(!carried.carried);
        let pending = session.reader.pending_actions("imap/Sent").unwrap();
        let PimdirAction::Unknown { payload, .. } = &pending[0].action else {
            panic!("expected a submit intent, got {:?}", pending[0].action);
        };
        let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert!(payload.get("copy").is_none());
    }

    #[test]
    fn a_send_asking_for_a_copy_carries_it_in_the_intent() {
        let (dir, session) = sent_store();
        declare(
            dir.path(),
            &[capability::MAIL_SUBMIT, capability::MAIL_SUBMIT_COPY],
        );

        let carried = session.send_message(Some("imap/Sent"), RAW, true).unwrap();
        assert!(carried.carried);

        let pending = session.reader.pending_actions("imap/Sent").unwrap();
        assert_eq!(pending.len(), 1, "the copy rides on the submit, not an add");
        let PimdirAction::Unknown {
            payload,
            object_hash,
            ..
        } = &pending[0].action
        else {
            panic!("expected a submit intent, got {:?}", pending[0].action);
        };
        assert_eq!(object_hash.as_ref(), Some(&session.blobs.hash(RAW)));
        let json: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert_eq!(
            json,
            json!({
                "v": 1,
                "source": "imap",
                "from": "a@x.org",
                "rcpts": ["b@y.org", "c@y.org"],
                "subject": "hi",
                "copy": "imap/Sent",
            })
        );
        assert_eq!(
            PimdirSubmit::from_payload(payload).unwrap(),
            PimdirSubmit {
                source: "imap".into(),
                from: "a@x.org".into(),
                rcpts: vec!["b@y.org".into(), "c@y.org".into()],
                subject: Some("hi".into()),
                copy: Some(PimdirCollectionId("imap/Sent".into())),
            }
        );
    }

    #[test]
    fn a_send_with_no_mailbox_stages_nothing() {
        let (_dir, session) = sent_store();

        let err = session.send_message(None, RAW, false).unwrap_err();

        assert!(matches!(err, PimdirPimError::OutboxMissing), "{err:?}");
        assert!(
            session
                .reader
                .pending_actions("imap/Sent")
                .unwrap()
                .is_empty()
        );
    }

    /// A `submit` names its performer, by default the mailbox's syncing
    /// source; with none the send is refused, not queued for nobody.
    #[test]
    fn a_send_no_source_performs_stages_nothing() {
        let (_dir, session) = sent_store();

        let err = session
            .send_message(Some("imap/Sent"), RAW, false)
            .unwrap_err();

        assert!(
            matches!(root_cause(&err), PimdirPimError::PerformerMissing { .. }),
            "{err:?}"
        );
        assert!(
            session
                .reader
                .pending_actions("imap/Sent")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_send_with_no_recipient_stages_nothing() {
        let (dir, session) = sent_store();
        syncs(dir.path());
        let raw = b"From: a@x.org\r\nSubject: hi\r\n\r\nhello";

        assert!(session.send_message(Some("imap/Sent"), raw, false).is_err());
        assert!(
            session
                .reader
                .pending_actions("imap/Sent")
                .unwrap()
                .is_empty()
        );
    }

    const DRAFT: &[u8] =
        b"Message-ID: <d1@x.org>\r\nFrom: a@x.org\r\nTo: b@y.org\r\nSubject: hi\r\n\r\nhello";

    #[test]
    fn an_added_message_names_its_queue_row_and_message_id() {
        let (_dir, session) = sent_store();

        let staged = session.add_message("imap/Sent", &[], DRAFT).unwrap();

        assert_eq!(staged.link_id, "d1@x.org");
        let pending = session.reader.pending_actions("imap/Sent").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, staged.queue_id.id);
    }

    #[test]
    fn an_add_already_queued_is_refused_and_stages_nothing() {
        let (_dir, session) = sent_store();
        let staged = session.add_message("imap/Sent", &[], DRAFT).unwrap();

        let err = session.add_message("imap/Sent", &[], DRAFT).unwrap_err();

        assert_eq!(store_code(&err), Some("item-duplicate"), "{err:?}");
        let pending = session.reader.pending_actions("imap/Sent").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, staged.queue_id.id);
    }

    #[test]
    fn an_add_the_mailbox_holds_is_refused_and_stages_nothing() {
        let (dir, session) = sent_store();
        let held = PimdirMailSummary {
            message_id: Some("d1@x.org".into()),
            ..Default::default()
        };
        seed(
            dir.path(),
            "imap/Sent",
            &[Seeded {
                handle: "1".into(),
                flags: known(&[]),
                summary: Some(held),
            }],
        );

        let err = session.add_message("imap/Sent", &[], DRAFT).unwrap_err();

        assert_eq!(store_code(&err), Some("item-duplicate"), "{err:?}");
        assert!(
            session
                .reader
                .pending_actions("imap/Sent")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_refused_add_leaves_no_body_behind() {
        let (dir, session) = sent_store();
        let held = PimdirMailSummary {
            message_id: Some("d1@x.org".into()),
            ..Default::default()
        };
        seed(
            dir.path(),
            "imap/Sent",
            &[Seeded {
                handle: "1".into(),
                flags: known(&[]),
                summary: Some(held),
            }],
        );

        session.add_message("imap/Sent", &[], DRAFT).unwrap_err();

        let body = session.blobs.path(&session.blobs.hash(DRAFT)).unwrap();
        assert!(!body.exists(), "a refused add left its body behind");
    }

    #[test]
    fn a_refused_send_leaves_no_body_behind() {
        let (dir, session) = sent_store();
        declare(dir.path(), &[capability::MAIL_SUBMIT]);

        let err = session
            .send_message(Some("imap/Sent"), RAW, true)
            .unwrap_err();

        assert_eq!(store_code(&err), Some("unsupported"), "{err:?}");
        let body = session.blobs.path(&session.blobs.hash(RAW)).unwrap();
        assert!(!body.exists(), "a refused send left its body behind");
    }

    #[test]
    fn a_sent_message_names_its_queue_row_and_message_id() {
        let (dir, session) = sent_store();
        syncs(dir.path());

        let sent = session
            .send_message(Some("imap/Sent"), DRAFT, false)
            .unwrap();

        assert_eq!(sent.staged.link_id, "d1@x.org");
        let pending = session.reader.pending_actions("imap/Sent").unwrap();
        assert_eq!(pending[0].id, sent.staged.queue_id.id);
    }

    /// Runs `stage` under a collector's exclusive staging lock (STORAGE
    /// §8), checking nothing lands before its release, the row after.
    fn assert_stages_after_the_collector(
        stage: impl FnOnce(&PimdirPimSession) -> crate::client::pim::Result<i64> + Send + 'static,
    ) {
        let (dir, session) = sent_store();
        syncs(dir.path());
        let body = session.blobs.path(&session.blobs.hash(DRAFT)).unwrap();

        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.path().join("objects.lock"))
            .unwrap();
        lock.lock().unwrap();

        let staging = std::thread::spawn(move || {
            let id = stage(&session);
            (session, id)
        });
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(
            !body.exists(),
            "a body was written while the collector held the lock"
        );

        lock.unlock().unwrap();
        let (session, id) = staging.join().unwrap();
        let id = id.unwrap();
        assert!(body.exists());
        let pending = session.reader.pending_actions("imap/Sent").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, id);
    }

    #[test]
    fn an_added_body_waits_for_the_collector() {
        assert_stages_after_the_collector(|session| {
            Ok(session.add_message("imap/Sent", &[], DRAFT)?.queue_id.id)
        });
    }

    #[test]
    fn a_sent_body_waits_for_the_collector() {
        assert_stages_after_the_collector(|session| {
            Ok(session
                .send_message(Some("imap/Sent"), DRAFT, false)?
                .staged
                .queue_id
                .id)
        });
    }

    /// Makes the source `imap` sync `imap/Sent`, declaring nothing, as an
    /// owner predating capabilities leaves it.
    fn syncs(dir: &Path) {
        PimdirStore::open(dir)
            .unwrap()
            .for_source("imap")
            .unwrap()
            .write(vec![PimdirWriteOp::SetCheckpoint {
                collection: PimdirCollectionId("imap/Sent".into()),
                checkpoint: PimdirCheckpoint(Vec::new()),
            }])
            .unwrap();
    }

    /// Declares `names` for the `imap` source syncing `imap/Sent`.
    fn declare(dir: &Path, names: &[&str]) {
        syncs(dir);
        let mut store = PimdirStore::open(dir).unwrap().for_source("imap").unwrap();
        let declaration: Vec<_> = names
            .iter()
            .map(|name| PimdirCapability {
                collection: None,
                name: name.to_string(),
                support: PimdirSupport::Full,
                detail: None,
            })
            .collect();
        store.declare("imap", &declaration).unwrap();
    }

    #[test]
    fn a_mailbox_creation_is_one_intent_naming_its_performer() {
        let (dir, session) = sent_store();
        declare(dir.path(), &[capability::COLLECTION_CREATE]);

        let created = session
            .create_mailbox("Projets", Some("imap/Sent"))
            .unwrap();

        assert_eq!(created.source, "imap");
        let pending = session.reader.pending_actions("imap/Sent").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, created.queue_id.id);
        let PimdirAction::Unknown { kind, payload, .. } = &pending[0].action else {
            panic!("expected an intent, got {:?}", pending[0].action);
        };
        assert_eq!(kind, "collection-create");
        let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert_eq!(
            payload,
            json!({
                "v": 1,
                "source": "imap",
                "name": "Projets",
                "parent": "imap/Sent",
            })
        );
    }

    #[test]
    fn a_mailbox_creation_at_the_top_has_no_parent() {
        let (dir, session) = sent_store();
        declare(dir.path(), &[capability::COLLECTION_CREATE]);

        session.create_mailbox("Projets", None).unwrap();

        let pending = session.reader.pending_actions("imap/Sent").unwrap();
        let PimdirAction::Unknown { payload, .. } = &pending[0].action else {
            panic!("expected an intent, got {:?}", pending[0].action);
        };
        let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert!(payload.get("parent").is_none());
    }

    #[test]
    fn a_mailbox_creation_no_source_performs_stages_nothing() {
        let (dir, session) = sent_store();

        assert!(session.create_mailbox("Projets", None).is_err());

        declare(dir.path(), &[capability::MAIL_SUBMIT]);
        assert!(session.create_mailbox("Projets", None).is_err());
        assert!(session.create_mailbox("", None).is_err());
        assert!(
            session
                .reader
                .pending_actions("imap/Sent")
                .unwrap()
                .is_empty()
        );
    }

    /// A name the performer's source holds or has queued is refused
    /// `mailbox-duplicate`; another source's mailbox of that name is not.
    #[test]
    fn a_mailbox_the_store_lists_is_not_created_again() {
        let (dir, session) = sent_store();
        declare(dir.path(), &[capability::COLLECTION_CREATE]);
        for (id, name, source) in [
            ("imap/Sent", "Sent", "imap"),
            ("imap/Projets", "Projets", "imap"),
            ("imap/Sent/2025", "Sent/2025", "imap"),
            ("msgraph/AQMk", "Archives", "msgraph"),
        ] {
            let store = PimdirStore::open(dir.path()).unwrap();
            store.ensure_collection(id, MAIL_KIND).unwrap();
            store.set_collection_name(id, name).unwrap();
            store
                .for_source(source)
                .unwrap()
                .write(vec![PimdirWriteOp::SetCheckpoint {
                    collection: PimdirCollectionId(id.into()),
                    checkpoint: PimdirCheckpoint(Vec::new()),
                }])
                .unwrap();
        }

        for (name, parent, held) in [
            ("Projets", None, "imap/Projets"),
            ("2025", Some("imap/Sent"), "imap/Sent/2025"),
        ] {
            let err = session.create_mailbox(name, parent).unwrap_err();
            assert!(
                matches!(err.code(), PimErrorCode::MailboxDuplicate),
                "{err:?}"
            );
            let sentence = format!("Cannot create mailbox `{name}`: it exists already");
            assert_eq!(err.to_string(), sentence);
            assert!(chain(&err).contains(held), "{err:?}");
        }
        assert!(
            session
                .reader
                .pending_actions("msgraph/AQMk")
                .unwrap()
                .is_empty()
        );
        for id in ["imap/Projets", "imap/Sent"] {
            assert!(
                session.reader.pending_actions(id).unwrap().is_empty(),
                "{id}"
            );
        }

        session.create_mailbox("Archives", None).unwrap();
        let err = session.create_mailbox("Archives", None).unwrap_err();
        assert!(
            matches!(err.code(), PimErrorCode::MailboxDuplicate),
            "{err:?}"
        );
        session.create_mailbox("2026", Some("imap/Sent")).unwrap();
    }

    /// The one pending intent of `imap/Sent`: its row id, kind and payload.
    fn intent(session: &PimdirPimSession) -> (i64, String, serde_json::Value) {
        let pending = session.reader.pending_actions("imap/Sent").unwrap();
        assert_eq!(pending.len(), 1);
        let PimdirAction::Unknown { kind, payload, .. } = &pending[0].action else {
            panic!("expected an intent, got {:?}", pending[0].action);
        };
        let payload = serde_json::from_str(payload).unwrap();
        (pending[0].id, kind.clone(), payload)
    }

    #[test]
    fn the_store_says_which_writes_its_sources_serve() {
        let (dir, session) = sent_store();

        assert_eq!(
            session.store_support(PimCapability::FlagsSeen).unwrap(),
            None
        );

        declare(
            dir.path(),
            &[capability::MAIL_FLAGS_SEEN, capability::COLLECTION_RENAME],
        );

        let full = |capability| session.store_support(capability).unwrap().unwrap().level;
        assert_eq!(full(PimCapability::FlagsSeen), PimdirStoreLevel::Full);
        assert_eq!(full(PimCapability::MailboxRename), PimdirStoreLevel::Full);
        assert_eq!(full(PimCapability::FlagsAnswered), PimdirStoreLevel::None);
        assert_eq!(full(PimCapability::MailboxDelete), PimdirStoreLevel::None);

        assert_eq!(
            session.store_support(PimCapability::MessageRead).unwrap(),
            None
        );
    }

    /// A Graph source as neverest declares it, `msgraph/Drafts` and
    /// `msgraph/Archive`, `mail.message.add` `full` on drafts alone.
    fn drafts_only_store() -> (tempfile::TempDir, PimdirPimSession) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = PimdirStore::open(dir.path())
            .unwrap()
            .for_source("msgraph")
            .unwrap();
        for id in ["msgraph/Drafts", "msgraph/Archive"] {
            store.ensure_collection(id, MAIL_KIND).unwrap();
            store
                .write(vec![PimdirWriteOp::SetCheckpoint {
                    collection: PimdirCollectionId(id.into()),
                    checkpoint: PimdirCheckpoint(Vec::new()),
                }])
                .unwrap();
        }
        let add = |collection: Option<&str>, support, detail: Option<&str>| PimdirCapability {
            collection: collection.map(String::from),
            name: capability::MAIL_MESSAGE_ADD.into(),
            support,
            detail: detail.map(String::from),
        };
        let detail = "Drafts only: Graph creates every MIME message as a draft";
        store
            .declare(
                "msgraph",
                &[
                    add(None, PimdirSupport::None, Some(detail)),
                    add(Some("msgraph/Drafts"), PimdirSupport::Full, None),
                ],
            )
            .unwrap();
        drop(store);

        let session = open(dir.path(), None);
        (dir, session)
    }

    /// A collection's own `mail.message.add` row wins over its source's:
    /// an add elsewhere is refused naming the mailbox, drafts take it.
    #[test]
    fn an_add_where_the_source_adds_nothing_is_refused_up_front() {
        let (_dir, session) = drafts_only_store();

        let err = session
            .add_message("msgraph/Archive", &[], DRAFT)
            .unwrap_err();

        assert_eq!(store_code(&err), Some("unsupported"), "{err:?}");
        let message = chain(&err);
        assert!(message.contains("msgraph/Archive"), "{message}");
        assert!(message.contains("Drafts only"), "{message}");
        let pending = session.reader.pending_actions("msgraph/Archive").unwrap();
        assert!(pending.is_empty());
        let body = session.blobs.path(&session.blobs.hash(DRAFT)).unwrap();
        assert!(!body.exists(), "a refused add left its body behind");

        let staged = session.add_message("msgraph/Drafts", &[], DRAFT).unwrap();
        let pending = session.reader.pending_actions("msgraph/Drafts").unwrap();
        assert_eq!(pending[0].id, staged.queue_id.id);
    }

    #[test]
    fn the_annex_b_names_are_pimdirs() {
        assert_eq!(
            annex_b_name(PimCapability::MailboxCreate),
            Some(capability::COLLECTION_CREATE)
        );
        assert_eq!(
            annex_b_name(PimCapability::MessageTrash),
            Some(capability::MAIL_MESSAGE_MOVE)
        );
        assert_eq!(
            annex_b_name(PimCapability::FlagsJunk),
            Some(capability::MAIL_FLAGS_JUNK)
        );
        assert_eq!(
            annex_b_name(PimCapability::SubmitCopy),
            Some(capability::MAIL_SUBMIT_COPY)
        );
    }

    #[test]
    fn a_mailbox_renaming_is_one_intent_on_the_mailbox() {
        let (dir, session) = sent_store();
        declare(dir.path(), &[capability::COLLECTION_RENAME]);

        let renamed = session.rename_mailbox("imap/Sent", "Envoyés").unwrap();

        assert_eq!(renamed.source, "imap");
        let (id, kind, payload) = intent(&session);
        assert_eq!(id, renamed.queue_id.id);
        assert_eq!(kind, "collection-rename");
        assert_eq!(
            payload,
            json!({ "v": 1, "source": "imap", "name": "Envoyés" })
        );
    }

    #[test]
    fn a_mailbox_deletion_is_one_intent_on_the_mailbox() {
        let (dir, session) = sent_store();
        declare(dir.path(), &[capability::COLLECTION_DELETE]);

        let deleted = session.delete_mailbox("imap/Sent").unwrap();

        assert_eq!(deleted.source, "imap");
        let (id, kind, payload) = intent(&session);
        assert_eq!(id, deleted.queue_id.id);
        assert_eq!(kind, "collection-delete");
        assert_eq!(payload, json!({ "v": 1, "source": "imap" }));
    }

    #[test]
    fn a_mailbox_renaming_or_deletion_no_source_performs_stages_nothing() {
        let (dir, session) = sent_store();

        assert!(session.rename_mailbox("imap/Sent", "Envoyés").is_err());
        assert!(session.delete_mailbox("imap/Sent").is_err());

        declare(dir.path(), &[capability::COLLECTION_CREATE]);
        assert!(session.rename_mailbox("imap/Sent", "Envoyés").is_err());
        assert!(session.delete_mailbox("imap/Sent").is_err());

        declare(dir.path(), &[capability::COLLECTION_RENAME]);
        assert!(session.rename_mailbox("imap/Sent", "").is_err());
        assert!(session.rename_mailbox("imap/Sent", "a\tb").is_err());
        assert!(session.rename_mailbox("imap/Nowhere", "Envoyés").is_err());
        assert!(session.delete_mailbox("imap/Nowhere").is_err());
        assert!(
            session
                .reader
                .pending_actions("imap/Sent")
                .unwrap()
                .is_empty()
        );
    }

    /// One mail a seeded mailbox holds: its handle, its flags, and its
    /// summary, `None` for a row whose summary was never read.
    struct Seeded {
        handle: String,
        flags: PimdirFlags,
        summary: Option<PimdirMailSummary>,
    }

    /// `n` mails over six days of May 2026, mixing the edge cases a search
    /// pushdown must not drop: ties, undated, summaryless, flag spellings.
    fn mails(prefix: &str, n: usize) -> Vec<Seeded> {
        let words = ["release", "Invoice", "météo", "hello"];
        (0..n)
            .map(|i| {
                let date = (i % 17 != 0).then(|| {
                    format!(
                        "2026-05-{:02}T{:02}:{:02}:00Z",
                        10 + (i * 7) % 6,
                        (i * 13) % 24,
                        i % 2,
                    )
                });
                let mut flags = Vec::new();
                if i % 3 == 0 {
                    flags.push("\\Seen");
                }
                if i % 5 == 0 {
                    flags.push("\\seen");
                }
                if i % 7 == 0 {
                    flags.push("\\Flagged");
                }
                let flags = match i % 11 {
                    0 => PimdirFlags::Unknown,
                    _ => known(&flags),
                };
                let mut from = vec![person(
                    &format!("user{}@example.org", i % 5),
                    (i % 2 == 0).then_some("Alice Martin"),
                )];
                if i % 4 == 0 {
                    from.push(person("second@example.org", Some("Second")));
                }
                let summary = (i % 23 != 0).then(|| PimdirMailSummary {
                    message_id: Some(format!("{prefix}{i}@x.test")),
                    subject: format!("{} {i}", words[i % words.len()]),
                    sender: from.first().map(|from| from.address.clone()),
                    sender_name: from.first().and_then(|from| from.name.clone()),
                    date,
                    size: Some(100 + i as u64),
                    attachment: match i % 9 {
                        0 => None,
                        _ => Some(i % 2 == 0),
                    },
                    from,
                    to: vec![person("team@example.org", None)],
                    ..Default::default()
                });
                Seeded {
                    handle: format!("{prefix}{i}"),
                    flags,
                    summary,
                }
            })
            .collect()
    }

    /// Files `mails` in `collection` as the `imap` source lists them, at the
    /// `Meta` tier, in batches.
    fn seed(dir: &Path, collection: &str, mails: &[Seeded]) {
        let mut store = PimdirStore::open(dir).unwrap().for_source("imap").unwrap();
        store.ensure_collection(collection, MAIL_KIND).unwrap();
        for batch in mails.chunks(1000) {
            let ops = batch
                .iter()
                .map(|mail| {
                    let (link_id, sort_key) = match &mail.summary {
                        Some(summary) => (summary.link_id(), summary.sort_key()),
                        None => (
                            PimdirLinkId(format!("{}@x.test", mail.handle)),
                            Default::default(),
                        ),
                    };
                    PimdirWriteOp::UpsertPlacement(PimdirPlacement {
                        collection: PimdirCollectionId(collection.into()),
                        handle: PimdirHandle(mail.handle.clone()),
                        link_id: Some(link_id),
                        object: None,
                        level: PimdirLevel::Meta,
                        summary: mail.summary.clone().map(PimdirSummary::Mail),
                        server_object_id: None,
                        sort_key,
                        flags: mail.flags.clone(),
                        status: PimdirStatus::Clean,
                        conflict_revision: None,
                        conflict_object: None,
                        base: Some(PimdirBase {
                            flags: mail.flags.clone(),
                            revision: None,
                            object: None,
                        }),
                        origin: None,
                    })
                })
                .collect();
            store.write(ops).unwrap();
        }
    }

    /// A store holding `imap/INBOX` (300 mails) and `imap/Archive` (20), and
    /// the session reading it.
    fn seeded_store() -> (tempfile::TempDir, PimdirPimSession) {
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path(), "imap/INBOX", &mails("in", 300));
        seed(dir.path(), "imap/Archive", &mails("ar", 20));
        let session = open(dir.path(), None);
        (dir, session)
    }

    const QUERIES: &[&str] = &[
        "",
        "is:read",
        "not is:read",
        "not tag:\\Seen",
        "is:flagged",
        "not is:flagged",
        "date:2026-05-13..",
        "date:2026-05-13",
        "not date:2026-05-13..",
        "date:2026-05-12.. not date:2026-05-14..",
        "date:2026-05-13 not is:read",
        "not is:read date:2026-05-15..",
        "date:2026-05-10 date:2026-05-11",
        "date:2026-05-31..",
        "date:1999-01-02..",
        "not date:1999-01-02..",
        "not date:2026-05-13",
        "not (date:2026-05-13.. is:read)",
        "from:user1",
        "from:SECOND",
        "from:alice not is:read",
        "subject:release",
        "subject:MÃTÃO",
        "to:team",
        "body:hello",
        "from:user1 or is:read",
        " sort:newest-first",
        " sort:oldest-first",
        " sort:sender",
        "date:2026-05-13 sort:oldest-first",
        "not is:read sort:title",
        "date:2026-05-13.. sort:newest-first",
    ];

    const PAGES: &[(Option<u32>, Option<u32>)] = &[
        (None, None),
        (Some(1), None),
        (Some(1), Some(10)),
        (Some(2), Some(10)),
        (Some(3), Some(7)),
        (Some(3), Some(100)),
        (Some(1), Some(300)),
        (Some(1), Some(1)),
        (None, Some(64)),
        (Some(2), Some(65)),
        (Some(5), Some(60)),
        (Some(50), Some(10)),
        (Some(1), Some(0)),
        (Some(1), Some(1000)),
        (Some(u32::MAX), Some(u32::MAX)),
    ];

    /// Every page of every query the paged reads answer as the whole-mailbox
    /// read did, field for field, through the pushed-down path.
    fn assert_paged_reads_agree(session: &PimdirPimSession, mailbox: &str) {
        for (page, size) in PAGES {
            let scanned: Vec<PimEnvelope> = session
                .scan_items(mailbox)
                .unwrap()
                .iter()
                .map(item_envelope)
                .collect();
            let listed = session.list_envelopes(mailbox, *page, *size).unwrap();
            assert_eq!(
                listed.more,
                page_follows(scanned.len() as u64, *page, *size),
                "list page {page:?} size {size:?}",
            );
            assert_eq!(
                shapes(&listed.envelopes),
                shapes(&paginate(scanned, *page, *size)),
                "list page {page:?} size {size:?}",
            );

            for query in QUERIES {
                let parsed = (!query.is_empty()).then(|| search_query(query));
                let filter = parsed.as_ref().and_then(|q| q.filter.as_ref());
                let sort = parsed.as_ref().and_then(|q| q.sort.as_ref());
                let scanned = session
                    .search_scanned(mailbox, filter, sort, *page, *size)
                    .unwrap();
                let pushed = session
                    .search_pushed(mailbox, filter, sort, *page, *size)
                    .unwrap()
                    .expect("the seeded rows are filed under their dates");
                let searched = session
                    .search_envelopes(mailbox, filter, sort, *page, *size)
                    .unwrap();
                assert_eq!(
                    (pushed.1, searched.1),
                    (scanned.1, scanned.1),
                    "search `{query}` page {page:?} size {size:?}",
                );
                assert_eq!(
                    ids(&pushed.0),
                    ids(&scanned.0),
                    "search `{query}` page {page:?} size {size:?}",
                );
                assert_eq!(ids(&searched.0), ids(&scanned.0));
            }
        }
    }

    #[test]
    fn paged_reads_agree_with_the_whole_mailbox_read() {
        let (_dir, session) = seeded_store();
        assert!(session.reader.overlay_quiet("imap/INBOX").unwrap());
        assert_paged_reads_agree(&session, "imap/INBOX");

        let unread = search_query("not is:read");
        let (hits, _) = session
            .search_envelopes(
                "imap/INBOX",
                unread.filter.as_ref(),
                unread.sort.as_ref(),
                None,
                None,
            )
            .unwrap();
        assert!(hits.len() > 50 && hits.len() < 250, "{}", hits.len());
        let undated = envelopes(&session, "imap/INBOX", None, None)
            .unwrap()
            .into_iter()
            .filter(|envelope| envelope.date.is_none())
            .count();
        assert!(undated > 10, "{undated}");
    }

    #[test]
    fn paged_reads_agree_with_the_whole_mailbox_read_over_a_busy_queue() {
        let (_dir, session) = seeded_store();
        let inbox: Vec<String> = envelopes(&session, "imap/INBOX", None, None)
            .unwrap()
            .into_iter()
            .map(|envelope| envelope.id)
            .collect();
        let archive: Vec<String> = envelopes(&session, "imap/Archive", None, None)
            .unwrap()
            .into_iter()
            .map(|envelope| envelope.id)
            .collect();
        let ids = |ids: &[String], step: usize, skip: usize| -> Vec<String> {
            ids.iter().skip(skip).step_by(step).cloned().collect()
        };
        fn refs(ids: &[String]) -> Vec<&str> {
            ids.iter().map(String::as_str).collect()
        }

        let synced = |session: &PimdirPimSession, ids: Vec<String>| -> Vec<String> {
            ids.into_iter()
                .filter(|id| read_flags(session, "imap/INBOX", id).is_some())
                .collect()
        };

        let seen = [PimFlag::from_iana(PimFlagIana::Seen)];
        let read = synced(&session, ids(&inbox, 4, 1));
        session
            .store_flags("imap/INBOX", &refs(&read), &seen, PimFlagOp::Add)
            .unwrap();
        let unread = synced(&session, ids(&inbox, 6, 0));
        session
            .store_flags("imap/INBOX", &refs(&unread), &seen, PimFlagOp::Remove)
            .unwrap();
        let gone = ids(&inbox, 10, 3);
        session.delete_messages("imap/INBOX", &refs(&gone)).unwrap();
        let moved = ids(&inbox, 15, 2);
        session
            .move_messages("imap/INBOX", "imap/Archive", &refs(&moved))
            .unwrap();
        let arrived = ids(&archive, 2, 0);
        session
            .move_messages("imap/Archive", "imap/INBOX", &refs(&arrived))
            .unwrap();
        session.add_message("imap/INBOX", &[], RAW).unwrap();

        assert!(!session.reader.overlay_quiet("imap/INBOX").unwrap());
        assert!(!session.reader.overlay_quiet("imap/Archive").unwrap());
        assert_paged_reads_agree(&session, "imap/INBOX");
        assert_paged_reads_agree(&session, "imap/Archive");
    }

    #[test]
    fn a_queue_touching_another_mailbox_leaves_one_quiet() {
        let (dir, session) = seeded_store();
        seed(dir.path(), "imap/Work", &mails("wo", 5));
        let id = envelopes(&session, "imap/Archive", None, None)
            .unwrap()
            .into_iter()
            .map(|envelope| envelope.id)
            .find(|id| read_flags(&session, "imap/Archive", id).is_some())
            .unwrap();
        session
            .store_flags(
                "imap/Archive",
                &[id.as_str()],
                &[PimFlag::from_raw("act")],
                PimFlagOp::Add,
            )
            .unwrap();
        session.add_message("imap/INBOX", &[], RAW).unwrap();
        assert!(session.reader.overlay_quiet("imap/INBOX").unwrap());
        assert!(!session.reader.overlay_quiet("imap/Archive").unwrap());

        session
            .copy_messages("imap/Archive", "imap/Work", &[id.as_str()])
            .unwrap();
        assert!(!session.reader.overlay_quiet("imap/Work").unwrap());
        assert!(session.reader.overlay_quiet("imap/INBOX").unwrap());
    }

    /// The counts of a store spelling `\Seen` one way only, the store's
    /// unread count reading that spelling alone.
    #[test]
    fn mailbox_counts_read_the_queue_as_the_listing_does() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = |prefix: &str, n: usize| -> Vec<Seeded> {
            mails(prefix, n)
                .into_iter()
                .filter(|mail| !mail.flags.contains("\\seen"))
                .collect()
        };
        seed(dir.path(), "imap/INBOX", &canonical("in", 60));
        seed(dir.path(), "imap/Archive", &canonical("ar", 20));
        seed(dir.path(), "imap/Work", &canonical("wo", 5));
        let session = open(dir.path(), None);

        let unread: Vec<String> = envelopes(&session, "imap/INBOX", None, None)
            .unwrap()
            .into_iter()
            .filter(|envelope| envelope.flags.is_empty())
            .map(|envelope| envelope.id)
            .filter(|id| read_flags(&session, "imap/INBOX", id).is_some())
            .take(4)
            .collect();
        let unread: Vec<&str> = unread.iter().map(String::as_str).collect();
        let seen = [PimFlag::from_iana(PimFlagIana::Seen)];
        session
            .store_flags("imap/INBOX", &unread[..2], &seen, PimFlagOp::Add)
            .unwrap();
        session
            .move_messages("imap/INBOX", "imap/Archive", &unread[2..])
            .unwrap();

        let listed = |mailbox: &str| {
            let envelopes = envelopes(&session, mailbox, None, None).unwrap();
            let unread = envelopes
                .iter()
                .filter(|envelope| {
                    !envelope
                        .flags
                        .iter()
                        .any(|f| f.iana == Some(PimFlagIana::Seen))
                })
                .count() as u64;
            (Some(envelopes.len() as u64), Some(unread))
        };
        let expected: Vec<_> = ["imap/Archive", "imap/INBOX", "imap/Work"]
            .into_iter()
            .map(|mailbox| (mailbox.to_string(), listed(mailbox)))
            .collect();

        let counted: Vec<_> = session
            .list_mailboxes(true)
            .unwrap()
            .into_iter()
            .map(|mailbox| (mailbox.id, (mailbox.total, mailbox.unread)))
            .collect();
        assert_eq!(counted, expected);

        let covered: Vec<_> = session
            .list_covered_mailboxes()
            .unwrap()
            .into_iter()
            .map(|covered| covered.mailbox)
            .map(|mailbox| (mailbox.id, (mailbox.total, mailbox.unread)))
            .collect();
        assert_eq!(covered, expected);
    }

    /// A row filed under another key than its date, as a foreign writer
    /// could, sends the search back to the whole-mailbox read.
    #[test]
    fn a_row_out_of_date_order_searches_the_whole_mailbox() {
        let dir = tempfile::tempdir().unwrap();
        let seeded = mails("in", 40);
        seed(dir.path(), "imap/INBOX", &seeded);
        let db = rusqlite::Connection::open(dir.path().join("pimdir.db")).unwrap();
        let moved = db
            .execute(
                "UPDATE items SET sort_key = '2026-05-12T10:00:00+02:00' \
                 WHERE link_id = 'in1@x.test'",
                [],
            )
            .unwrap();
        assert_eq!(moved, 1);
        drop(db);
        let session = open(dir.path(), None);

        for query in ["", "date:2026-05-12..", "not is:read sort:sender"] {
            let parsed = (!query.is_empty()).then(|| search_query(query));
            let filter = parsed.as_ref().and_then(|q| q.filter.as_ref());
            let sort = parsed.as_ref().and_then(|q| q.sort.as_ref());
            assert!(
                session
                    .search_pushed("imap/INBOX", filter, sort, None, None)
                    .unwrap()
                    .is_none(),
                "`{query}`",
            );
            let scanned = session
                .search_scanned("imap/INBOX", filter, sort, Some(1), Some(10))
                .unwrap();
            let searched = session
                .search_envelopes("imap/INBOX", filter, sort, Some(1), Some(10))
                .unwrap();
            assert_eq!(searched.1, scanned.1);
            assert_eq!(ids(&searched.0), ids(&scanned.0));
        }
    }

    #[test]
    fn date_clauses_bound_the_walk_on_the_sort_key() {
        let pushdown = |query: &str| {
            let query = search_query(query);
            PimdirPushdown::of(query.filter.as_ref().unwrap())
        };
        let day = |day: &str| Some(day.to_string());

        assert_eq!(
            pushdown("date:2026-05-13 not is:read"),
            PimdirPushdown {
                from: day("2026-05-13"),
                before: day("2026-05-14"),
                unread: true,
            }
        );
        assert_eq!(
            pushdown("date:2026-05-12.. not date:2026-05-14.. date:2026-05-11.."),
            PimdirPushdown {
                from: day("2026-05-12"),
                before: day("2026-05-14"),
                unread: false,
            }
        );
        assert_eq!(pushdown("date:2027-01-01..").from, day("2027-01-01"));
        assert_eq!(
            pushdown("date:2026-05-12.. or is:read"),
            PimdirPushdown::default()
        );
        assert_eq!(
            pushdown("not (date:2026-05-12.. not is:read)"),
            PimdirPushdown::default()
        );
        assert_eq!(pushdown("is:read from:x"), PimdirPushdown::default());
        assert_eq!(pushdown("date:9999-12-31..").from, day("9999-12-31"));
    }

    /// A body clause matches against the local body, on both search paths;
    /// a message whose body is not local matches none.
    #[test]
    fn a_body_clause_reads_the_local_body() {
        let (dir, session) = sent_store();
        for (id, text) in [("a", "See attached."), ("b", "Nothing here.")] {
            let raw = format!(
                "Message-ID: <{id}@x.org>\r\nFrom: a@x.org\r\nDate: Thu, 14 May 2026 \
                 10:00:00 +0000\r\nSubject: {id}\r\n\r\n{text}\r\n"
            );
            session
                .add_message("imap/Sent", &[], raw.as_bytes())
                .unwrap();
        }
        let mut owner = PimdirStore::open(dir.path())
            .unwrap()
            .for_source("imap")
            .unwrap();
        assert_eq!(owner.drain().unwrap().applied, 2);
        drop(owner);
        seed(
            dir.path(),
            "imap/Sent",
            &[Seeded {
                handle: "c".into(),
                flags: known(&[]),
                summary: Some(PimdirMailSummary {
                    message_id: Some("c@x.org".into()),
                    subject: "attached".into(),
                    date: Some("2026-05-14T10:00:00Z".into()),
                    ..Default::default()
                }),
            }],
        );

        let subjects = |query: &str| {
            let query = search_query(query);
            let scanned = session
                .search_scanned("imap/Sent", query.filter.as_ref(), None, None, None)
                .unwrap();
            let mut subjects: Vec<String> = session
                .search_envelopes(
                    "imap/Sent",
                    query.filter.as_ref(),
                    query.sort.as_ref(),
                    None,
                    None,
                )
                .unwrap()
                .0
                .into_iter()
                .map(|envelope| envelope.subject.unwrap_or_default())
                .collect();
            let mut other: Vec<String> = scanned
                .0
                .into_iter()
                .map(|e| e.subject.unwrap_or_default())
                .collect();
            subjects.sort();
            other.sort();
            assert_eq!(subjects, other, "the two search paths disagree");
            subjects
        };

        assert_eq!(subjects("body:attached"), ["a"]);
        assert_eq!(subjects("not body:attached"), ["attached", "b"]);
        assert_eq!(subjects("subject:attached"), ["attached"]);
    }

    #[test]
    fn a_page_ends_where_its_last_row_sits() {
        assert_eq!(page_end(None, None), None);
        assert_eq!(page_end(Some(3), None), None);
        assert_eq!(page_end(None, Some(50)), Some(50));
        assert_eq!(page_end(Some(0), Some(50)), Some(50));
        assert_eq!(page_end(Some(3), Some(50)), Some(150));
        assert_eq!(
            page_end(Some(u32::MAX), Some(u32::MAX)),
            Some((u32::MAX as usize).saturating_mul(u32::MAX as usize))
        );
    }

    /// A listing of 50 and a few searches on a mailbox of 50,000 mails,
    /// read whole then paged; prints the timings.
    ///
    /// `cargo test --release --features client,pim,vendored -- --ignored
    /// --nocapture fifty_thousand`
    #[test]
    #[ignore = "seeds 50,000 mails"]
    fn fifty_thousand_mails_list_one_page() {
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let seeded = Instant::now();
        let mut many = mails("in", 50_000);
        for (i, mail) in many.iter_mut().enumerate() {
            if let Some(summary) = mail.summary.as_mut()
                && summary.date.is_some()
            {
                let at = 1_767_225_600 + (i as i64) * 600;
                let at = DateTime::from_timestamp(at, 0).unwrap();
                summary.date = Some(at.format(KEY_FORMAT).to_string());
            }
        }
        seed(dir.path(), "imap/INBOX", &many);
        std::eprintln!("seeded 50,000 mails in {:?}", seeded.elapsed());
        let session = open(dir.path(), None);

        fn median(mut run: impl FnMut() -> usize) -> Duration {
            let mut times: Vec<Duration> = (0..5)
                .map(|_| {
                    let at = Instant::now();
                    std::hint::black_box(run());
                    at.elapsed()
                })
                .collect();
            times.sort();
            times[2]
        }

        let whole = median(|| {
            let all: Vec<PimEnvelope> = session
                .scan_items("imap/INBOX")
                .unwrap()
                .iter()
                .map(item_envelope)
                .collect();
            paginate(all, Some(1), Some(50)).len()
        });
        std::eprintln!("list of 50, whole mailbox read: {whole:?}");
        for page in [1, 10, 100] {
            let paged = median(|| {
                envelopes(&session, "imap/INBOX", Some(page), Some(50))
                    .unwrap()
                    .len()
            });
            std::eprintln!("list of 50, page {page}, paged read: {paged:?}");
        }
        for query in [
            "not is:read",
            "date:2026-08-02..",
            "from:user1",
            "subject:release sort:sender",
        ] {
            let parsed = search_query(query);
            let sort = parsed.sort.as_ref();
            let scanned = median(|| {
                session
                    .search_scanned(
                        "imap/INBOX",
                        parsed.filter.as_ref(),
                        sort,
                        Some(1),
                        Some(50),
                    )
                    .unwrap()
                    .0
                    .len()
            });
            let pushed = median(|| {
                session
                    .search_envelopes(
                        "imap/INBOX",
                        parsed.filter.as_ref(),
                        sort,
                        Some(1),
                        Some(50),
                    )
                    .unwrap()
                    .0
                    .len()
            });
            std::eprintln!("search of 50 `{query}`: whole {scanned:?}, paged {pushed:?}");
        }
    }

    /// `imap/INBOX` with `k0` unflagged, `k1` `act`, `k2` `\Seen`, `k3`
    /// flags unknown, `k4` `\seen` and `Junk`; `declared` the source's gate.
    fn flag_store(
        declared: Option<&[(&str, PimdirSupport)]>,
    ) -> (tempfile::TempDir, PimdirPimSession) {
        let dir = tempfile::tempdir().unwrap();
        let sets = [
            Some(&[][..]),
            Some(&["act"][..]),
            Some(&["\\Seen"][..]),
            None,
            Some(&["\\seen", "Junk"][..]),
        ];
        let mails: Vec<Seeded> = sets
            .iter()
            .enumerate()
            .map(|(i, flags)| Seeded {
                handle: format!("k{i}"),
                flags: flags.map_or(PimdirFlags::Unknown, known),
                summary: Some(PimdirMailSummary {
                    message_id: Some(format!("k{i}@x.test")),
                    subject: format!("keyword {i}"),
                    date: Some(format!("2026-05-1{i}T10:00:00Z")),
                    ..Default::default()
                }),
            })
            .collect();
        seed(dir.path(), "imap/INBOX", &mails);

        if let Some(declared) = declared {
            let mut store = PimdirStore::open(dir.path())
                .unwrap()
                .for_source("imap")
                .unwrap();
            let declaration: Vec<_> = declared
                .iter()
                .map(|(name, support)| PimdirCapability {
                    collection: None,
                    name: name.to_string(),
                    support: *support,
                    detail: Some(format!("{name} as declared")),
                })
                .collect();
            store.declare("imap", &declaration).unwrap();
        }

        let session = open(dir.path(), None);
        (dir, session)
    }

    /// The public id of the mail `k<n>` in `imap/INBOX`.
    fn id_of(session: &PimdirPimSession, n: usize) -> String {
        let message_id = format!("k{n}@x.test");
        envelopes(session, "imap/INBOX", None, None)
            .unwrap()
            .into_iter()
            .find(|envelope| envelope.message_id.as_deref() == Some(message_id.as_str()))
            .unwrap()
            .id
    }

    fn keyword(raw: &str) -> PimFlag {
        PimFlag::from_raw(raw)
    }

    #[test]
    fn a_keyword_is_staged_and_read_back() {
        let (_dir, session) = flag_store(Some(&[(
            capability::MAIL_FLAGS_KEYWORDS,
            PimdirSupport::Full,
        )]));
        let id = id_of(&session, 0);

        let (staged, _) = session
            .stage_flags(
                "imap/INBOX",
                &[id.as_str()],
                &[keyword("todo")],
                PimFlagOp::Add,
            )
            .unwrap();

        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].id, id);
        let pending = session.reader.pending_actions("imap/INBOX").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            Some(pending[0].id),
            staged[0].queue_id.as_ref().map(|row| row.id)
        );
        assert_eq!(
            read_flags(&session, "imap/INBOX", &id),
            Some(vec!["todo".to_string()])
        );
    }

    /// A flag the store cannot hold, past an application's check, is
    /// refused by the enqueue as `flag-invalid`, nothing queued.
    #[test]
    fn a_flag_the_store_cannot_hold_is_refused_and_stages_nothing() {
        let (_dir, session) = flag_store(None);
        let id = id_of(&session, 0);

        for raw in ["to do", "été"] {
            let err = session
                .stage_flags(
                    "imap/INBOX",
                    &[id.as_str()],
                    &[keyword(raw)],
                    PimFlagOp::Add,
                )
                .unwrap_err();

            assert_eq!(store_code(&err), Some("flag-invalid"), "{err:?}");
        }
        assert!(
            session
                .reader
                .pending_actions("imap/INBOX")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_keyword_is_removed_alone_and_dropped_by_a_set() {
        let (_dir, session) = flag_store(None);
        let act = id_of(&session, 1);

        session
            .stage_flags(
                "imap/INBOX",
                &[act.as_str()],
                &[keyword("todo")],
                PimFlagOp::Add,
            )
            .unwrap();
        session
            .stage_flags(
                "imap/INBOX",
                &[act.as_str()],
                &[keyword("act")],
                PimFlagOp::Remove,
            )
            .unwrap();
        assert_eq!(
            read_flags(&session, "imap/INBOX", &act),
            Some(vec!["todo".to_string()])
        );

        session
            .stage_flags(
                "imap/INBOX",
                &[act.as_str()],
                &[PimFlag::from_iana(PimFlagIana::Seen)],
                PimFlagOp::Set,
            )
            .unwrap();
        assert_eq!(
            read_flags(&session, "imap/INBOX", &act),
            Some(vec!["\\Seen".to_string()])
        );
    }

    /// A keyword a source keeps only in part is queued, and the staged row
    /// says so with the source's own words rather than the log alone.
    #[test]
    fn a_keyword_kept_in_part_is_queued_with_its_warning() {
        let (_dir, session) = flag_store(Some(&[(
            capability::MAIL_FLAGS_KEYWORDS,
            PimdirSupport::Partial,
        )]));
        let ids = [id_of(&session, 0), id_of(&session, 1)];
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();

        let (staged, _) = session
            .stage_flags("imap/INBOX", &ids, &[keyword("todo")], PimFlagOp::Add)
            .unwrap();

        let warning = "Source imap supports mail.flags.keywords in part: \
                       mail.flags.keywords as declared";
        assert_eq!(staged[0].partial, [warning]);
    }

    /// A read marking the message seen fails, as on Maildir and mbox, when
    /// the flag cannot stage, rather than succeed unseen.
    #[test]
    fn a_read_whose_seen_flag_is_refused_fails() {
        let (dir, session) = sent_store();
        session.add_message("imap/Sent", &[], DRAFT).unwrap();
        let mut owner = PimdirStore::open(dir.path())
            .unwrap()
            .for_source("imap")
            .unwrap();
        assert_eq!(owner.drain().unwrap().applied, 1);
        let seen = PimdirCapability {
            collection: None,
            name: capability::MAIL_FLAGS_SEEN.to_string(),
            support: PimdirSupport::None,
            detail: None,
        };
        owner.declare("imap", &[seen]).unwrap();
        drop(owner);
        syncs(dir.path());
        let listed = envelopes(&session, "imap/Sent", None, None);
        let id = listed.unwrap()[0].id.clone();

        let err = session.get_message("imap/Sent", &id, true).err().unwrap();

        assert_eq!(store_code(&err), Some("unsupported"), "{err:?}");
        assert!(session.get_message("imap/Sent", &id, false).is_ok());
    }

    #[test]
    fn a_source_without_keywords_refuses_one_and_stages_nothing() {
        let (_dir, session) = flag_store(Some(&[
            (capability::MAIL_FLAGS_SEEN, PimdirSupport::Full),
            (capability::MAIL_FLAGS_KEYWORDS, PimdirSupport::None),
        ]));
        let id = id_of(&session, 0);

        let err = session
            .stage_flags(
                "imap/INBOX",
                &[id.as_str()],
                &[keyword("todo")],
                PimFlagOp::Add,
            )
            .unwrap_err();
        assert_eq!(store_code(&err), Some("unsupported"), "{err:?}");
        let err = chain(&err);

        assert!(
            err.contains(
                "Source imap does not support mail.flags.keywords: mail.flags.keywords as declared"
            ),
            "{err}"
        );
        assert!(
            session
                .reader
                .pending_actions("imap/INBOX")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_flag_held_in_another_spelling_is_matched_as_that_flag() {
        let (_dir, session) = flag_store(None);
        let id = id_of(&session, 4);

        session
            .stage_flags(
                "imap/INBOX",
                &[id.as_str()],
                &[PimFlag::from_iana(PimFlagIana::Seen)],
                PimFlagOp::Add,
            )
            .unwrap();
        assert_eq!(
            read_flags(&session, "imap/INBOX", &id),
            Some(vec!["Junk".to_string(), "\\seen".to_string()])
        );

        session
            .stage_flags(
                "imap/INBOX",
                &[id.as_str()],
                &[
                    PimFlag::from_iana(PimFlagIana::Seen),
                    PimFlag::from_iana(PimFlagIana::Junk),
                ],
                PimFlagOp::Remove,
            )
            .unwrap();
        assert_eq!(read_flags(&session, "imap/INBOX", &id), Some(vec![]));
    }

    #[test]
    fn an_add_or_remove_on_flags_never_synced_is_refused_and_a_set_staged() {
        let (_dir, session) = flag_store(None);
        let unread = id_of(&session, 3);
        let other = id_of(&session, 0);

        for op in [PimFlagOp::Add, PimFlagOp::Remove] {
            let err = session
                .store_flags(
                    "imap/INBOX",
                    &[other.as_str(), unread.as_str()],
                    &[PimFlag::from_iana(PimFlagIana::Flagged)],
                    op,
                )
                .err()
                .unwrap();
            let err = chain(&err);
            assert!(err.contains("never synced"), "{err}");
            assert!(err.contains(&format!("`{unread}`")), "{err}");
        }
        assert!(
            session
                .reader
                .pending_actions("imap/INBOX")
                .unwrap()
                .is_empty()
        );

        session
            .stage_flags(
                "imap/INBOX",
                &[unread.as_str()],
                &[PimFlag::from_iana(PimFlagIana::Flagged)],
                PimFlagOp::Set,
            )
            .unwrap();
        assert_eq!(
            read_flags(&session, "imap/INBOX", &unread),
            Some(vec!["\\Flagged".to_string()])
        );
    }

    #[test]
    fn flags_never_read_list_as_none() {
        let (_dir, session) = flag_store(None);
        let id = id_of(&session, 3);

        assert_eq!(read_flags(&session, "imap/INBOX", &id), None);
    }

    #[test]
    fn a_source_with_keywords_in_part_stages_one() {
        let (_dir, session) = flag_store(Some(&[(
            capability::MAIL_FLAGS_KEYWORDS,
            PimdirSupport::Partial,
        )]));
        let id = id_of(&session, 0);

        let (staged, _) = session
            .stage_flags(
                "imap/INBOX",
                &[id.as_str()],
                &[keyword("todo")],
                PimFlagOp::Add,
            )
            .unwrap();

        assert_eq!(staged.len(), 1);
        assert_eq!(
            session.reader.pending_actions("imap/INBOX").unwrap().len(),
            1
        );
    }

    /// A source stating `mail.flags.junk` gates `$Junk` by that row, not by
    /// `mail.flags.keywords` (STORAGE Annex B.1).
    #[test]
    fn a_junk_mark_is_gated_by_its_own_row() {
        let (_dir, session) = flag_store(Some(&[
            (capability::MAIL_FLAGS_KEYWORDS, PimdirSupport::None),
            (capability::MAIL_FLAGS_JUNK, PimdirSupport::Full),
        ]));
        let id = id_of(&session, 0);
        let junk = PimFlag::from_iana(PimFlagIana::Junk);

        let (staged, _) = session
            .stage_flags("imap/INBOX", &[id.as_str()], &[junk], PimFlagOp::Add)
            .unwrap();
        assert_eq!(staged.len(), 1);

        let (_dir, session) = flag_store(Some(&[
            (capability::MAIL_FLAGS_KEYWORDS, PimdirSupport::Full),
            (capability::MAIL_FLAGS_JUNK, PimdirSupport::None),
        ]));
        let id = id_of(&session, 0);
        let junk = PimFlag::from_iana(PimFlagIana::Junk);

        let err = session
            .stage_flags("imap/INBOX", &[id.as_str()], &[junk], PimFlagOp::Add)
            .unwrap_err();
        assert!(chain(&err).contains(capability::MAIL_FLAGS_JUNK), "{err:?}");
        assert!(
            session
                .reader
                .pending_actions("imap/INBOX")
                .unwrap()
                .is_empty()
        );
    }

    /// A set of `\Seen` on three mails, which drops `act` from `k1` only:
    /// the one refusal stages nothing for the other two either.
    #[test]
    fn a_refusal_part_way_stages_nothing() {
        let (_dir, session) = flag_store(Some(&[
            (capability::MAIL_FLAGS_SEEN, PimdirSupport::Full),
            (capability::MAIL_FLAGS_KEYWORDS, PimdirSupport::None),
        ]));
        let ids: Vec<String> = (0..3).map(|n| id_of(&session, n)).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();

        let err = session
            .store_flags(
                "imap/INBOX",
                &ids,
                &[PimFlag::from_iana(PimFlagIana::Seen)],
                PimFlagOp::Set,
            )
            .err()
            .unwrap();
        let err = chain(&err);

        assert!(err.contains(capability::MAIL_FLAGS_KEYWORDS), "{err}");
        assert!(err.contains(&format!("`{}`", ids[1])), "{err}");
        assert!(
            session
                .reader
                .pending_actions("imap/INBOX")
                .unwrap()
                .is_empty()
        );
    }

    /// A flag a sync lands while an add or remove waits survives the drain
    /// (STORAGE §15.3); a set replaces whatever the message holds.
    #[test]
    fn a_flag_synced_while_a_change_waits_survives_all_but_a_set() {
        let cases = [
            (
                0,
                PimFlagOp::Add,
                "act",
                &["\\Seen"][..],
                &["\\Seen", "act"][..],
            ),
            (2, PimFlagOp::Remove, "\\Seen", &["\\Seen", "act"], &["act"]),
            (0, PimFlagOp::Set, "act", &["\\Seen"], &["act"]),
        ];

        for (n, op, flag, synced, expected) in cases {
            let (dir, session) = flag_store(None);
            let id = id_of(&session, n);
            session
                .store_flags("imap/INBOX", &[id.as_str()], &[keyword(flag)], op)
                .unwrap();

            let landed = Seeded {
                handle: format!("k{n}"),
                flags: known(synced),
                summary: Some(PimdirMailSummary {
                    message_id: Some(format!("k{n}@x.test")),
                    subject: format!("keyword {n}"),
                    date: Some(format!("2026-05-1{n}T10:00:00Z")),
                    ..Default::default()
                }),
            };
            seed(dir.path(), "imap/INBOX", &[landed]);

            let mut owner = PimdirStore::open(dir.path())
                .unwrap()
                .for_source("imap")
                .unwrap();
            let report = owner.drain().unwrap();
            assert_eq!((report.applied, report.parked), (1, 0), "{op:?}");
            drop(owner);

            let mut held = read_flags(&session, "imap/INBOX", &id).unwrap();
            held.sort();
            assert_eq!(held, expected, "{op:?}");
        }
    }

    /// An id the mailbox does not hold is an item error and counted out, as
    /// an application reports how many of the given ids it found.
    #[test]
    fn an_unknown_id_is_an_item_error_and_counted_out() {
        let (_dir, session) = flag_store(None);
        let id = id_of(&session, 0);
        let seen = [PimFlag::from_iana(PimFlagIana::Seen)];

        let stored = session
            .store_flags("imap/INBOX", &[id.as_str(), "999"], &seen, PimFlagOp::Add)
            .unwrap();
        assert_eq!(stored.count, 1);
        assert_eq!(stored.errors[0].0.as_deref(), Some("999"));
        assert!(matches!(
            stored.errors[0].1.code,
            PimErrorCode::MessageNotFound
        ));
        assert_eq!(
            session.reader.pending_actions("imap/INBOX").unwrap().len(),
            1
        );

        let (staged, _) = session
            .stage_flags("imap/INBOX", &["998", "999"], &seen, PimFlagOp::Add)
            .unwrap();
        assert!(staged.is_empty());
        assert_eq!(
            session.reader.pending_actions("imap/INBOX").unwrap().len(),
            1
        );
    }

    /// A refile or delete stages and counts the known ids, an unknown one
    /// an item error; a move onto its own mailbox stages nothing.
    #[test]
    fn a_refile_or_delete_stages_the_ids_it_found() {
        let (dir, session) = flag_store(None);
        seed(dir.path(), "imap/Archive", &[]);
        let ids: Vec<String> = (0..3).map(|n| id_of(&session, n)).collect();
        let queued =
            |session: &PimdirPimSession| session.reader.list_pending_actions().unwrap().len();

        let copied = session.copy_messages("imap/INBOX", "imap/Archive", &[&ids[0], "999"]);
        let copied = copied.unwrap();
        assert_eq!(copied.count, 1);
        assert_eq!(copied.errors[0].0.as_deref(), Some("999"));
        assert_eq!(queued(&session), 1);
        let moved = session.move_messages("imap/INBOX", "imap/Archive", &[&ids[1], "999"]);
        assert_eq!(moved.unwrap().count, 1);
        assert_eq!(queued(&session), 2);
        let stayed = session.move_messages("imap/INBOX", "imap/INBOX", &[&ids[2], "999"]);
        let stayed = stayed.unwrap();
        assert_eq!(stayed.count, 1);
        assert_eq!(stayed.errors[0].0.as_deref(), Some("999"));
        assert_eq!(queued(&session), 2);
        let deleted = session.delete_messages("imap/INBOX", &[&ids[2], "999"]);
        assert_eq!(deleted.unwrap().count, 1);
        assert_eq!(queued(&session), 3);

        let none = session.copy_messages("imap/INBOX", "imap/Archive", &["998", "999"]);
        let none = none.unwrap();
        assert_eq!(none.count, 0);
        assert_eq!(none.errors.len(), 2);
        assert!(
            session
                .delete_messages("imap/INBOX", &[&ids[0], "x"])
                .is_err()
        );
        assert_eq!(queued(&session), 3);
    }

    /// A copy of several ids is one transaction: a refused second id leaves
    /// the first unstaged too, so a rerun stages it once.
    #[test]
    fn a_refile_refused_on_one_id_stages_none() {
        let (dir, session) = flag_store(Some(&[
            (capability::MAIL_FLAGS_SEEN, PimdirSupport::Full),
            (capability::MAIL_MESSAGE_COPY, PimdirSupport::Full),
            (capability::MAIL_FLAGS_KEYWORDS, PimdirSupport::None),
        ]));
        seed(dir.path(), "imap/Archive", &[]);
        let ids: Vec<String> = (0..3).map(|n| id_of(&session, n)).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let queued =
            |session: &PimdirPimSession| session.reader.list_pending_actions().unwrap().len();

        let copied = session.copy_messages("imap/INBOX", "imap/Archive", &ids);
        let err = chain(&copied.err().unwrap());
        assert!(err.contains(&format!("`{}`", ids[1])), "{err}");
        assert_eq!(queued(&session), 0);

        let copied = session.copy_messages("imap/INBOX", "imap/Archive", &[ids[0], ids[2]]);
        assert_eq!(copied.unwrap().count, 2);
        assert_eq!(queued(&session), 2);
    }

    /// A held item whose blob file is gone reads as not local yet, the
    /// cue to sync, and not as a loss (GUIDE §14).
    #[test]
    fn a_body_gone_from_the_blob_tree_reads_as_pending() {
        let (dir, session) = sent_store();
        session.add_message("imap/Sent", &[], DRAFT).unwrap();
        let mut owner = PimdirStore::open(dir.path())
            .unwrap()
            .for_source("imap")
            .unwrap();
        assert_eq!(owner.drain().unwrap().applied, 1);
        drop(owner);
        let id = envelopes(&session, "imap/Sent", None, None).unwrap()[0]
            .id
            .clone();
        let item = session.item("imap/Sent", &id).unwrap().unwrap();
        std::fs::remove_file(session.blobs.path(item.object.as_ref().unwrap()).unwrap()).unwrap();

        let err = session.get_message("imap/Sent", &id, false).err().unwrap();

        assert!(
            matches!(root_cause(&err), PimdirPimError::BodyPending { .. }),
            "{err:?}"
        );
    }

    /// A read of an id the mailbox does not hold is `message-not-found`.
    #[test]
    fn a_read_of_an_unknown_id_is_not_found() {
        let (_dir, session) = sent_store();

        let err = session
            .get_message("imap/Sent", "999", false)
            .err()
            .unwrap();

        assert!(
            matches!(err.code(), PimErrorCode::MessageNotFound),
            "{err:?}"
        );
    }

    /// A flag change leaving a message as it shows stages nothing for it,
    /// and still counts it found.
    #[test]
    fn a_flag_change_the_message_shows_already_stages_nothing() {
        let (_dir, session) = flag_store(None);
        let seen = [PimFlag::from_iana(PimFlagIana::Seen)];
        let ids = [id_of(&session, 2), id_of(&session, 4)];
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();

        let count = session
            .store_flags("imap/INBOX", &ids, &seen, PimFlagOp::Add)
            .unwrap();

        assert_eq!(count.count, 2);
        assert!(
            session
                .reader
                .pending_actions("imap/INBOX")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn every_recipient_header_feeds_the_envelope() {
        let raw = concat!(
            "From: Alice <a@x.org>\r\n",
            "To: b@y.org\r\n",
            "Cc: Carol <c@y.org>\r\n",
            "Bcc: d@y.org\r\n",
            "Subject: =?utf-8?q?R=C3=A9union?=\r\n",
            "\r\n",
            "body",
        );

        let envelope = submission(raw.as_bytes()).unwrap();

        assert_eq!(envelope.from, "a@x.org");
        assert_eq!(envelope.rcpts, ["b@y.org", "c@y.org", "d@y.org"]);
        assert_eq!(envelope.subject.as_deref(), Some("Réunion"));
    }

    #[test]
    fn no_sender_or_no_recipient_is_refused() {
        let no_from = submission(b"To: b@y.org\r\n\r\nbody");
        let no_rcpt = submission(b"From: a@x.org\r\n\r\nbody");

        assert!(no_from.err().unwrap().to_string().contains("From:"));
        assert!(no_rcpt.err().unwrap().to_string().contains("recipients"));
    }

    #[test]
    fn an_address_holding_a_control_character_is_refused() {
        let headers: [&[u8]; 4] = [
            b"From: a@x.org\r\nTo: \"b\rc\"@y.org\r\n\r\nbody",
            b"From: a@x.org\r\nTo: b\x07c@y.org\r\n\r\nbody",
            b"From: a@x.org\r\nTo: b@y.org>\r\n RCPT TO:<eve@z.org\r\n\r\nbody",
            b"From: \"a\nb\"@x.org\r\nTo: b@y.org\r\n\r\nbody",
        ];

        for raw in headers {
            match submission(raw) {
                Ok(envelope) => {
                    let control = |address: &String| address.contains(char::is_control);
                    let shown = format!("{:?} {:?}", envelope.from, envelope.rcpts);
                    assert!(!control(&envelope.from), "{shown}");
                    assert!(!envelope.rcpts.iter().any(control), "{shown}");
                }
                Err(err) => assert!(!err.to_string().contains(char::is_control), "{err:?}"),
            }
        }

        let err = submission(headers[1]).err().unwrap();
        assert!(err.to_string().contains("`b\\u{7}c@y.org`"), "{err}");
    }
}
