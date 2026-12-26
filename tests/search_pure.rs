//! Search without the client (SEARCH §5, §6, §8): the query language, the
//! extraction and the refresh coroutine, built with `search` alone, so no
//! SQLite is linked and nothing touches a file.

#![cfg(feature = "indexer")]

use std::{collections::BTreeMap, pin::pin, slice};

use io_free::{
    buffer::ReadBufferNone,
    io::Io,
    pump::{Pump, PumpState},
};
use io_pimdir::{
    object::PimdirHash,
    placement::{PimdirFlags, PimdirLinkId},
    search::{
        extract::{PimdirExtract, PimdirExtractStatus},
        query::{PimdirQuery, PimdirQueryPredicate},
        refresh::{
            PimdirIndexFeedParams, PimdirIndexFeedRow, PimdirIndexHeld, PimdirIndexMessage,
            PimdirIndexMeta, PimdirIndexOp, PimdirIndexOutput, PimdirIndexRefreshParams,
            PimdirIndexSeam, PimdirIndexYield, pimdir_index_refresh,
        },
    },
    summary::mail::{MIME_DEPTH_MAX, MIME_ENTITIES_MAX},
};

const MESSAGE: &[u8] = b"Message-ID: <a@x>\r\n\
From: Jane Doe <jane@example.org>\r\n\
To: bob@example.org\r\n\
Subject: R\xc3\xa9union budget\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
The quarterly figures are in.\r\n";

#[test]
fn a_query_parses_and_a_message_extracts() {
    let query = PimdirQuery::parse("from:jane subject:reunion").unwrap();
    let PimdirQuery::And(terms) = &query else {
        panic!("a conjunction: {query:?}");
    };
    assert_eq!(terms.len(), 2);
    let PimdirQuery::Term(term) = &terms[0] else {
        panic!("a term: {:?}", terms[0]);
    };
    assert!(matches!(
        term.predicate,
        PimdirQueryPredicate::Address { .. }
    ));

    let extract = PimdirExtract::mail(MESSAGE);
    assert_eq!(extract.status, PimdirExtractStatus::Ok);
    assert_eq!(extract.title, "Réunion budget");
    assert!(
        extract.from.contains("jane@example.org"),
        "{}",
        extract.from
    );
    assert!(extract.body.contains("quarterly figures"));
}

/// The extraction reads the parts the walk of Annex A.1 reads: a text part at
/// depth 64, not one deeper, and none after the 10,000th entity.
#[test]
fn the_extraction_reads_the_parts_the_walk_reads() {
    let nested = |depth: usize| {
        let mut body = String::from("Message-ID: <deep@x>\r\n");
        for level in 0..depth {
            body.push_str(&format!(
                "Content-Type: multipart/mixed; boundary=b{level}x\r\n\r\n--b{level}x\r\n"
            ));
        }
        body.push_str("Content-Type: text/plain\r\n\r\nbottom\r\n");
        for level in (0..depth).rev() {
            body.push_str(&format!("--b{level}x--\r\n"));
        }
        PimdirExtract::mail(body.as_bytes()).body
    };
    assert!(nested(MIME_DEPTH_MAX).contains("bottom"));
    assert!(!nested(MIME_DEPTH_MAX + 1).contains("bottom"));

    let mut body = String::from("Content-Type: multipart/mixed; boundary=b\r\n\r\n");
    for _ in 2..MIME_ENTITIES_MAX {
        body.push_str("--b\r\nContent-Type: image/png\r\n\r\nx\r\n");
    }
    body.push_str("--b\r\nContent-Type: text/plain\r\n\r\nlast read\r\n");
    body.push_str("--b\r\nContent-Type: text/plain\r\n\r\nunread\r\n--b--\r\n");
    let extract = PimdirExtract::mail(body.as_bytes());
    assert!(extract.body.contains("last read"));
    assert!(!extract.body.contains("unread"));
}

/// The extraction reads a field present twice from its first occurrence,
/// as STORAGE Annex A.1 reads one (SEARCH §6), a US-ASCII part as
/// windows-1252, a digest's untyped part as a message, and a body holding
/// no header field after its first blank line.
#[test]
fn the_extraction_reads_mail_as_the_summary_does() {
    let extract = PimdirExtract::mail(
        b"Subject: first\r\nSubject: last\r\n\
Content-Type: text/plain; charset=us-ascii\r\n\r\ncaf\xe9\r\n",
    );
    assert_eq!(extract.title, "first");
    assert_eq!(extract.body, "café\r\n");

    let extract = PimdirExtract::mail(
        b"Content-Type: multipart/digest; boundary=d\r\n\r\n\
--d\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n\
--d\r\nContent-Type: text/plain\r\n\r\ntyped\r\n--d--\r\n",
    );
    assert_eq!(extract.body, "typed");

    let extract = PimdirExtract::mail(b"no field\n\nthe body\n");
    assert_eq!(extract.status, PimdirExtractStatus::Ok);
    assert_eq!(extract.body, "the body\n");

    let extract = PimdirExtract::mail(b"no field\nno blank line\n");
    assert_eq!(extract.status, PimdirExtractStatus::Unparseable);
}

/// One run over a one-message feed, answered by hand: the body indexed
/// with its text folded, the placement put, the thread written, the cursor
/// recorded past the row.
#[test]
fn a_refresh_runs_without_a_database() {
    let hash = PimdirHash("h1".into());
    let row = PimdirIndexFeedRow {
        collection: "INBOX".into(),
        seq: 1,
        link_id: PimdirLinkId("a@x".into()),
        object: Some(hash.clone()),
        flags: PimdirFlags::default(),
        deleted: false,
        retained: false,
        kind: "message/rfc822".into(),
        account: None,
        changed: 1,
        summary: None,
    };

    let params = PimdirIndexRefreshParams::new(1_790_000_000, 16);
    let run = pin!(pimdir_index_refresh(Io::<PimdirIndexSeam>::new(), params));
    let mut pump = Pump::<PimdirIndexSeam, _, _>::new(run, ReadBufferNone::default());
    let mut ops = Vec::new();
    let output = loop {
        let (request, answer) = match pump.resume() {
            PumpState::Yielded { request, answer } => (request, answer),
            PumpState::Complete(output) => break output,
        };
        answer.reply(match request {
            PimdirIndexYield::Meta(()) => PimdirIndexOutput::Meta(PimdirIndexMeta {
                head: 1,
                ..Default::default()
            }),
            PimdirIndexYield::Feed(PimdirIndexFeedParams { since: 0, .. }) => {
                PimdirIndexOutput::Feed(vec![row.clone()])
            }
            PimdirIndexYield::Missing(()) => PimdirIndexOutput::Missing(Vec::new()),
            PimdirIndexYield::Held(_) => PimdirIndexOutput::Held(PimdirIndexHeld::default()),
            PimdirIndexYield::Bodies(hashes) => {
                assert_eq!(hashes, slice::from_ref(&hash));
                PimdirIndexOutput::Bodies(BTreeMap::from([(hash.clone(), MESSAGE.to_vec())]))
            }
            PimdirIndexYield::Messages(link_ids) => PimdirIndexOutput::Messages(
                link_ids
                    .into_iter()
                    .map(|link_id| {
                        let mut message = PimdirIndexMessage::default();
                        if link_id == "a@x" {
                            message.presence = Some(Default::default());
                            message.hash = Some(hash.clone());
                        }
                        (link_id, message)
                    })
                    .collect(),
            ),
            PimdirIndexYield::Write(written) => {
                ops.extend(written);
                PimdirIndexOutput::Write(())
            }
            PimdirIndexYield::Feed(params) => panic!("unexpected {params:?}"),
            PimdirIndexYield::Reexpand(params) => panic!("unexpected {params:?}"),
            PimdirIndexYield::Summaries(keys) => panic!("unexpected summaries of {keys:?}"),
            PimdirIndexYield::Threads(threads) => panic!("unexpected rows of {threads:?}"),
            PimdirIndexYield::Gone(()) => panic!("unexpected reconciliation"),
        });
    };

    assert!(output.exhausted);
    assert_eq!((output.cursor, output.folded, output.indexed), (1, 1, 1));
    let object = ops
        .iter()
        .find_map(|op| match op {
            PimdirIndexOp::PutObject(object) => Some(object),
            _ => None,
        })
        .expect("the body is indexed");
    assert_eq!(
        object.text.title, "reunion budget",
        "the text arrives folded"
    );
    assert!(ops.contains(&PimdirIndexOp::PutThread {
        id: "a@x".into(),
        first: String::new(),
        last: String::new(),
        count: 1,
    }));
    assert_eq!(
        ops.last(),
        Some(&PimdirIndexOp::SetCursor {
            store_change: 1,
            store_purges: 0,
        })
    );
}

/// The index holds the subject and the people the summary row states
/// (SEARCH §6): on the standard's fixture stating `Subject`, `From` and
/// `Date` twice, and on a field whose name stands apart from its colon,
/// the extraction reads what the derivation of Annex A.1 reads.
#[test]
fn the_extraction_and_the_summary_read_one_field() {
    let fixture = |name: &str| {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("spec/vectors/fixtures")
            .join(name);
        std::fs::read(path).unwrap()
    };
    let summarized = |body: &[u8]| match io_pimdir::summary::mail::derive(body).summary {
        Some(io_pimdir::summary::PimdirSummary::Mail(mail)) => mail,
        summary => panic!("a mail summary, got {summary:?}"),
    };

    let body = fixture("mail-repeated-fields.eml");
    let summary = summarized(&body);
    let extract = PimdirExtract::mail(&body);
    assert_eq!(extract.title, summary.subject);
    let sender = summary.sender.expect("the first From");
    assert!(extract.from.contains(&sender), "{:?}", extract.from);
    assert_eq!(summary.from.len(), 1, "one address row, the first field's");

    let body = b"Subject : apart\r\nFrom\t: Ann <ann@example.org>\r\n\r\nbody\r\n";
    let summary = summarized(body);
    let extract = PimdirExtract::mail(body);
    assert_eq!(summary.subject, "apart");
    assert_eq!(extract.title, summary.subject);
    assert!(
        extract.from.contains("ann@example.org"),
        "{:?}",
        extract.from
    );
}

/// The extraction walks the parts the summary walks and reads an
/// entity's fields from the occurrence it reads (SEARCH §6, STORAGE Annex
/// A.1), on the standard's two fixtures: the last child of a multipart no
/// closing delimiter ends is a part, and an entity stating its
/// `Content-Type`, its `Content-Disposition` or its
/// `Content-Transfer-Encoding` twice is read from the first, so the index
/// holds no text the mark and the stand-ins leave unread, and none of
/// what they read is missing.
#[test]
fn the_extraction_walks_the_parts_the_summary_walks() {
    let fixture = |name: &str| {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("spec/vectors/fixtures")
            .join(name);
        std::fs::read(path).unwrap()
    };

    let extract = PimdirExtract::mail(&fixture("mail-unclosed-multipart.eml"));
    assert_eq!(extract.status, PimdirExtractStatus::Ok);
    assert_eq!(
        extract.body.trim(),
        "Attached.",
        "the attachment is no text"
    );
    assert_eq!(extract.attachment, "notes.txt\ntext/plain");

    // NOTE: read from the last occurrence, the message is one text part
    // holding its own delimiters, and its second part an inline pdf.
    let extract = PimdirExtract::mail(&fixture("mail-repeated-part-fields.eml"));
    assert_eq!(extract.status, PimdirExtractStatus::Ok);
    assert_eq!(extract.title, "Stated twice");
    assert_eq!(extract.body.trim(), "See the file.");
    assert_eq!(extract.attachment, "first.csv\ntext/csv");

    // NOTE: a part stating its encoding twice is decoded by the first.
    let body = b"Content-Type: text/plain\r\n\
Content-Transfer-Encoding: base64\r\n\
Content-Transfer-Encoding: 7bit\r\n\
\r\n\
ZGVjb2RlZA==\r\n";
    assert_eq!(PimdirExtract::mail(body).body.trim(), "decoded");

    // NOTE: and one disposed twice is the attachment its first
    // disposition makes it, whose text is none of the body's.
    let body = b"Content-Type: multipart/mixed; boundary=b\r\n\
\r\n\
--b\r\n\
Content-Type: text/plain\r\n\
\r\n\
shown\r\n\
--b\r\n\
Content-Type: text/plain\r\n\
Content-Disposition: attachment\r\n\
Content-Disposition: inline\r\n\
\r\n\
filed\r\n\
--b--\r\n";
    assert_eq!(PimdirExtract::mail(body).body.trim(), "shown");
}

/// What a snippet cuts is the body the index's extraction reads: the
/// body and note of every mail fixture, the restated ones included, read
/// alike with and without the address fields and attachments.
#[test]
fn a_snippet_reads_the_body_the_index_reads() {
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("spec/vectors/fixtures");
    let mut read = 0;
    for entry in std::fs::read_dir(fixtures).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "eml") {
            continue;
        }
        let body = std::fs::read(&path).unwrap();
        let whole = PimdirExtract::mail(&body);
        let text = PimdirExtract::text("message/rfc822", &body).unwrap();
        assert_eq!(whole.body, text.body, "{}", path.display());
        assert_eq!(whole.note, text.note, "{}", path.display());
        assert_eq!(whole.status, text.status, "{}", path.display());
        read += 1;
    }
    assert!(read > 5);
}
