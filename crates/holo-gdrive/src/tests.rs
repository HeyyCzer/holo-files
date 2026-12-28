use std::{collections::BTreeSet, path::PathBuf, time::Duration};

use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use holo_core::{
    ChangeCursor, CloudProvider, ItemKind, ProviderError, ProviderResult, RemoteItem, RemoteItemId,
    UploadRequest, UploadTarget,
};
use reqwest::StatusCode;

use crate::{
    DriveOptions, GoogleDriveProvider,
    testing::{FakeDrive, Fault, ROOT},
};

const DOC: &str = "application/vnd.google-apps.document";
const SHORTCUT: &str = "application/vnd.google-apps.shortcut";
const KIB: usize = 1024;
const CHUNK: usize = 256 * KIB;

fn id(s: &str) -> RemoteItemId {
    RemoteItemId::new(s)
}

/// A local file that lives as long as the value.
struct Local {
    _dir: tempfile::TempDir,
    path: PathBuf,
    size: u64,
}

fn local(content: &[u8]) -> Local {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source");
    std::fs::write(&path, content).unwrap();
    Local {
        _dir: dir,
        path,
        size: content.len() as u64,
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len as u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect()
}

async fn new_file(
    p: &GoogleDriveProvider,
    parent: &str,
    name: &str,
    content: &[u8],
) -> ProviderResult<RemoteItem> {
    let l = local(content);
    p.upload(UploadRequest {
        target: UploadTarget::New {
            parent: &id(parent),
            name,
        },
        source: &l.path,
        size: l.size,
    })
    .await
}

async fn replace(
    p: &GoogleDriveProvider,
    target: &str,
    if_match: Option<&str>,
    content: &[u8],
) -> ProviderResult<RemoteItem> {
    let l = local(content);
    p.upload(UploadRequest {
        target: UploadTarget::Replace {
            id: &id(target),
            if_match,
        },
        source: &l.path,
        size: l.size,
    })
    .await
}

/// Follow `changes` to the end; returns the items, the final cursor and the page count.
async fn drain(
    p: &GoogleDriveProvider,
    scope: &str,
    cursor: Option<ChangeCursor>,
) -> ProviderResult<(Vec<RemoteItem>, ChangeCursor, usize)> {
    let (mut cursor, mut items, mut pages) = (cursor, Vec::new(), 0);
    loop {
        let batch = p.changes(&id(scope), cursor.as_ref()).await?;
        items.extend(batch.items);
        pages += 1;
        assert!(pages < 500, "listing doesn't end");
        if !batch.has_more {
            return Ok((items, batch.cursor, pages));
        }
        cursor = Some(batch.cursor);
    }
}

fn names(items: &[RemoteItem]) -> BTreeSet<&str> {
    items.iter().map(|i| i.name.as_str()).collect()
}

async fn body(p: &GoogleDriveProvider, file: &str, range: Option<std::ops::Range<u64>>) -> Vec<u8> {
    let stream = p.download(&id(file), range).await.unwrap();
    let chunks: Vec<_> = stream.try_collect().await.unwrap();
    chunks.concat()
}

fn small_chunks(fake: &FakeDrive) -> DriveOptions {
    DriveOptions {
        simple_upload_max: 1000,
        chunk_size: CHUNK as u64,
        ..fake.options()
    }
}

#[test]
fn asks_for_the_drive_scope_only() {
    let c = crate::oauth_config("id", Some("secret"));
    assert_eq!(c.scopes, ["https://www.googleapis.com/auth/drive"]);
    assert_eq!(c.client_secret.as_deref(), Some("secret"));
}

#[tokio::test]
async fn account_and_capabilities() {
    let fake = FakeDrive::start().await;
    fake.add_file(ROOT, "a", "12345");
    let p = fake.provider().await.unwrap();
    let a = p.account().await.unwrap();
    assert_eq!(a.remote_id, "42");
    assert_eq!(a.email.as_deref(), Some("fake@example.com"));
    assert_eq!(a.quota_total, Some(16_106_127_360));
    assert_eq!(a.quota_used, Some(5));
    let c = p.capabilities();
    assert!(c.ranged_download && c.allows_duplicate_names && c.lists_subtree);
    assert!(!c.scoped_changes);
}

#[tokio::test]
async fn an_expired_access_token_is_refreshed() {
    let fake = FakeDrive::start().await;
    let p = fake.provider().await.unwrap();
    fake.expire_access_token();
    p.account().await.unwrap();
    assert_eq!(fake.count("POST", "/token"), 1);
}

#[tokio::test]
async fn items_by_path_and_name() {
    let fake = FakeDrive::start().await;
    let docs = fake.add_folder(ROOT, "Docs");
    let odd = fake.add_folder(&docs, r"O'Brien\x & co?");
    let file = fake.add_file(&odd, "a+b %41#é.txt", "hello");
    let p = fake.provider().await.unwrap();

    for root in ["", "/"] {
        assert_eq!(p.item_by_path(root).await.unwrap().id.as_str(), ROOT);
    }
    let found = p
        .item_by_path(r"/Docs/O'Brien\x & co?/a+b %41#é.txt")
        .await
        .unwrap();
    assert_eq!(found.id.as_str(), file);
    assert_eq!(found.kind, ItemKind::File);
    assert_eq!(found.size, 5);
    assert_eq!(found.parent_id, Some(id(&odd)));
    let hash = found.hash.unwrap();
    assert_eq!(hash.value, "5d41402abc4b2a76b9719d911017c592");
    assert_eq!(found.etag, Some(format!("{file}-r1")));
    assert_eq!(found.etag, found.ctag);

    let folder = p.item(&id(&docs)).await.unwrap();
    assert!(folder.is_dir() && folder.etag.is_none() && folder.hash.is_none());
    assert!(matches!(
        p.item_by_path("Docs/none/x").await,
        Err(ProviderError::NotFound)
    ));
    assert!(matches!(
        p.item(&id("no/such?id")).await,
        Err(ProviderError::NotFound)
    ));
}

#[tokio::test]
async fn child_prefers_exact_then_oldest() {
    let fake = FakeDrive::start().await;
    let first = fake.add_file(ROOT, "NOTES.txt", "1");
    let second = fake.add_file(ROOT, "notes.txt", "2");
    let third = fake.add_file(ROOT, "notes.txt", "3");
    let p = fake
        .provider_with(DriveOptions {
            page_size: 1,
            ..fake.options()
        })
        .await
        .unwrap();
    let root = id(ROOT);
    let find = async |n: &str| p.child(&root, n).await.unwrap().id.0;
    assert_eq!(find("notes.txt").await, second);
    assert_eq!(find("Notes.TXT").await, first);
    fake.trash(&second);
    assert_eq!(find("notes.txt").await, third);
}

#[tokio::test]
async fn trashed_items_do_not_exist() {
    let fake = FakeDrive::start().await;
    let folder = fake.add_folder(ROOT, "f");
    let file = fake.add_file(&folder, "a", "1");
    let p = fake.provider().await.unwrap();
    fake.trash(&folder);
    for i in [&folder, &file] {
        assert!(matches!(p.item(&id(i)).await, Err(ProviderError::NotFound)));
    }
    assert!(matches!(
        p.child(&id(&folder), "a").await,
        Err(ProviderError::NotFound)
    ));
}

#[tokio::test]
async fn viewing_a_file_does_not_change_its_etag() {
    let fake = FakeDrive::start().await;
    let file = fake.add_file(ROOT, "a", "1");
    let p = fake.provider().await.unwrap();
    let before = p.item(&id(&file)).await.unwrap();
    fake.view(&file);
    fake.rename(&file, "b");
    assert_eq!(p.item(&id(&file)).await.unwrap().etag, before.etag);
    fake.edit(&file, "2");
    assert_ne!(p.item(&id(&file)).await.unwrap().etag, before.etag);
}

#[tokio::test]
async fn skips_what_has_no_content() {
    let fake = FakeDrive::start().await;
    let p = fake.provider().await.unwrap();
    let start = drain(&p, ROOT, None).await.unwrap().1;
    let doc = fake.add(ROOT, "Report", DOC, &[]);
    fake.add(ROOT, "Link", SHORTCUT, &[]);
    let locked = fake.add_file(ROOT, "locked.pdf", "x");
    fake.set_can_download(&locked, false);
    fake.add_file(ROOT, "real.txt", "x");

    let (full, ..) = drain(&p, ROOT, None).await.unwrap();
    assert_eq!(names(&full), ["real.txt"].into());
    let (delta, next, _) = drain(&p, ROOT, Some(start)).await.unwrap();
    assert_eq!(names(&delta), ["real.txt"].into());
    assert!(matches!(
        p.child(&id(ROOT), "Report").await,
        Err(ProviderError::NotFound)
    ));
    assert!(p.item(&id(&doc)).await.is_err());

    // Neither blocks a syncable item of the same name...
    p.create_folder(&id(ROOT), "report").await.unwrap();
    // ...and their deletion is reported anyway.
    fake.trash(&doc);
    fake.remove(&locked);
    let (delta, ..) = drain(&p, ROOT, Some(next)).await.unwrap();
    let gone: BTreeSet<_> = delta
        .iter()
        .filter(|i| i.deleted)
        .map(|i| i.id.0.clone())
        .collect();
    assert_eq!(gone, [doc, locked].into());
}

#[tokio::test]
async fn full_listing_covers_nested_folders_page_by_page() {
    let fake = FakeDrive::start().await;
    let scope = fake.add_folder(ROOT, "scope");
    fake.add_file(ROOT, "outside", "x");
    let mut expected = BTreeSet::new();
    for a in 0..7 {
        let top = fake.add_folder(&scope, &format!("d{a}"));
        expected.insert(top.clone());
        for b in 0..3 {
            let sub = fake.add_folder(&top, &format!("s{b}"));
            expected.insert(sub.clone());
            for c in 0..b * 2 {
                expected.insert(fake.add_file(&sub, &format!("f{c}"), "x"));
            }
        }
    }
    let p = fake
        .provider_with(DriveOptions {
            page_size: 4,
            list_group: 3,
            ..fake.options()
        })
        .await
        .unwrap();
    let (items, cursor, pages) = drain(&p, &scope, None).await.unwrap();
    let found: Vec<_> = items.iter().map(|i| i.id.0.clone()).collect();
    assert_eq!(found.len(), expected.len(), "nothing twice");
    assert_eq!(found.into_iter().collect::<BTreeSet<_>>(), expected);
    assert!(pages > 10, "{pages}");
    assert!(fake.count("GET", "+or+") > 0, "folders are grouped");

    // The final cursor continues in the change feed.
    let (none, ..) = drain(&p, &scope, Some(cursor)).await.unwrap();
    assert!(none.is_empty());
}

#[tokio::test]
async fn an_empty_folder_lists_as_empty() {
    let fake = FakeDrive::start().await;
    let scope = fake.add_folder(ROOT, "scope");
    let p = fake.provider().await.unwrap();
    let (items, _, pages) = drain(&p, &scope, None).await.unwrap();
    assert!(items.is_empty() && pages == 1);
}

#[tokio::test]
async fn changes_made_during_the_listing_are_not_missed() {
    let fake = FakeDrive::start().await;
    fake.add_folder(ROOT, "d");
    let p = fake.provider().await.unwrap();
    let f = fake.clone();
    // After the start token was taken, in a folder that has already been listed.
    fake.before("GET", "/drive/v3/files?", 1, move || {
        f.add_file(ROOT, "late.txt", "x");
    });
    let (items, cursor, _) = drain(&p, ROOT, None).await.unwrap();
    assert_eq!(names(&items), ["d"].into());
    let (delta, ..) = drain(&p, ROOT, Some(cursor)).await.unwrap();
    assert_eq!(names(&delta), ["late.txt"].into());
}

#[tokio::test]
async fn grouped_queries_that_find_nothing_are_repeated_one_by_one() {
    let fake = FakeDrive::start().await;
    for a in ["a", "b", "c"] {
        let d = fake.add_folder(ROOT, a);
        fake.add_file(&d, &format!("{a}.txt"), "x");
    }
    fake.break_grouped_queries(true);
    let p = fake.provider().await.unwrap();
    let (items, ..) = drain(&p, ROOT, None).await.unwrap();
    assert_eq!(
        names(&items),
        ["a", "b", "c", "a.txt", "b.txt", "c.txt"].into()
    );
}

#[tokio::test]
async fn refused_page_token_restarts_the_query() {
    let fake = FakeDrive::start().await;
    for i in 0..10 {
        fake.add_file(ROOT, &format!("f{i}"), "x");
    }
    let opts = DriveOptions {
        page_size: 4,
        ..fake.options()
    };
    let p = fake.provider_with(opts).await.unwrap();
    let first = p.changes(&id(ROOT), None).await.unwrap();
    assert!(first.has_more);
    fake.expire_page_tokens();
    let (rest, ..) = drain(&p, ROOT, Some(first.cursor)).await.unwrap();
    assert_eq!(names(&rest).len(), 10, "everything from the first page on");

    // Refused again and again: an error, not a short listing.
    let first = p.changes(&id(ROOT), None).await.unwrap();
    let f = fake.clone();
    let mut cursor = first.cursor;
    let err = loop {
        f.expire_page_tokens();
        match p.changes(&id(ROOT), Some(&cursor)).await {
            Ok(batch) => {
                assert!(batch.has_more);
                cursor = batch.cursor;
            }
            Err(e) => break e,
        }
    };
    assert!(matches!(err, ProviderError::Other(_)), "{err}");
}

#[tokio::test]
async fn an_incomplete_listing_is_an_error() {
    let fake = FakeDrive::start().await;
    let d = fake.add_folder(ROOT, "d");
    fake.add_file(&d, "x", "x");
    let p = fake.provider().await.unwrap();
    fake.set_incomplete_search(true);
    assert!(drain(&p, ROOT, None).await.is_err());
    fake.set_incomplete_search(false);

    fake.fail(
        "GET",
        "/drive/v3/files?",
        1,
        Fault::status(403, "insufficientFilePermissions"),
    );
    assert!(drain(&p, ROOT, None).await.is_err());

    // A scope in the trash has no live contents; that isn't an empty folder.
    fake.trash(&d);
    assert!(matches!(
        drain(&p, &d, None).await,
        Err(ProviderError::NotFound)
    ));
    fake.untrash(&d);
    let f = fake.clone();
    let scope = d.clone();
    fake.before("GET", "/drive/v3/files?", 0, move || f.trash(&scope));
    assert!(matches!(
        drain(&p, &d, None).await,
        Err(ProviderError::NotFound)
    ));
}

#[tokio::test]
async fn folders_deleted_during_the_listing_do_not_break_it() {
    let fake = FakeDrive::start().await;
    let a = fake.add_folder(ROOT, "a");
    let b = fake.add_folder(ROOT, "b");
    fake.add_file(&b, "kept", "x");
    let p = fake.provider().await.unwrap();
    let f = fake.clone();
    fake.before("GET", "/drive/v3/files?", 1, move || f.remove(&a));
    let (items, cursor, _) = drain(&p, ROOT, None).await.unwrap();
    assert!(names(&items).contains("kept"));
    let (delta, ..) = drain(&p, ROOT, Some(cursor)).await.unwrap();
    assert!(delta.len() == 1 && delta[0].deleted);
}

#[tokio::test]
async fn change_feed() {
    let fake = FakeDrive::start().await;
    let folder = fake.add_folder(ROOT, "folder");
    let inner = fake.add_file(&folder, "inner", "x");
    let file = fake.add_file(ROOT, "file", "x");
    let doomed = fake.add_file(ROOT, "doomed", "x");
    let p = fake
        .provider_with(DriveOptions {
            page_size: 2,
            ..fake.options()
        })
        .await
        .unwrap();
    let cursor = drain(&p, ROOT, None).await.unwrap().1;

    fake.edit(&file, "xy");
    fake.change_shared_drive();
    fake.rename(&file, "renamed");
    fake.remove(&doomed);
    fake.trash(&folder);
    let (items, cursor, pages) = drain(&p, ROOT, Some(cursor)).await.unwrap();
    assert!(pages > 1);
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!((items[0].name.as_str(), items[0].size), ("renamed", 2));
    assert_eq!(items[0].parent_id, Some(id(ROOT)));
    assert!(items[1].deleted && items[1].id.0 == doomed);
    assert!(items[2].deleted && items[2].id.0 == folder);
    assert!(items.iter().all(|i| i.id.0 != inner));

    assert!(drain(&p, ROOT, Some(cursor)).await.unwrap().0.is_empty());
    let url = &fake.requests().pop().unwrap();
    assert_eq!(url.query("includeRemoved").as_deref(), Some("true"));
    assert_eq!(url.query("restrictToMyDrive").as_deref(), Some("false"));
}

#[tokio::test]
async fn unusable_cursors_ask_for_a_resync() {
    let fake = FakeDrive::start().await;
    let p = fake.provider().await.unwrap();
    let cursor = drain(&p, ROOT, None).await.unwrap().1;
    let resync = async |c: &ChangeCursor| {
        let r = p.changes(&id(ROOT), Some(c)).await;
        assert!(matches!(r, Err(ProviderError::ResyncRequired)), "{r:?}");
    };
    resync(&ChangeCursor("https://graph.microsoft.com/delta".into())).await;
    resync(&ChangeCursor(String::new())).await;
    fake.fail("GET", "/drive/v3/changes?", 1, Fault::status(410, "gone"));
    resync(&cursor).await;
    fake.expire_change_tokens();
    resync(&cursor).await;

    // Any other refusal is just an error: a resync is expensive.
    let cursor = drain(&p, ROOT, None).await.unwrap().1;
    fake.fail(
        "GET",
        "/drive/v3/changes?",
        1,
        Fault::status(400, "invalid"),
    );
    let r = p.changes(&id(ROOT), Some(&cursor)).await;
    assert!(
        matches!(r, Err(ProviderError::Http { status: 400, .. })),
        "{r:?}"
    );
}

#[tokio::test]
async fn throttling_is_retried_and_counted() {
    let fake = FakeDrive::start().await;
    let p = fake.provider().await.unwrap();
    fake.fail("GET", "/about", 1, Fault::rate_limit());
    fake.fail(
        "GET",
        "/about",
        1,
        Fault::Reply {
            status: 429,
            reason: "rateLimitExceeded",
            retry_after: Some(0),
        },
    );
    p.account().await.unwrap();
    assert_eq!(p.throttle_count(), 2);
    assert_eq!(fake.count("GET", "/about"), 3);

    let before = fake.count("GET", "/about");
    fake.fail(
        "GET",
        "/about",
        1,
        Fault::status(403, "storageQuotaExceeded"),
    );
    let e = p.account().await.unwrap_err();
    assert!(e.to_string().contains("storage is full"), "{e}");
    assert_eq!(fake.count("GET", "/about"), before + 1, "no retry");
}

#[tokio::test]
async fn creates_folders() {
    let fake = FakeDrive::start().await;
    let p = fake.provider().await.unwrap();
    let made = p.create_folder(&id(ROOT), r"O'Brien\x").await.unwrap();
    assert!(made.is_dir());
    assert_eq!(made.parent_id, Some(id(ROOT)));
    assert_eq!(fake.find(r"O'Brien\x").unwrap().id, made.id.0);
    for taken in [r"O'Brien\x", r"o'brien\X"] {
        assert!(matches!(
            p.create_folder(&id(ROOT), taken).await,
            Err(ProviderError::NameConflict)
        ));
    }
    assert_eq!(fake.children(ROOT).len(), 1);
    assert_eq!(fake.count("GET", "generateIds"), 1, "ids are pooled");
    assert!(matches!(
        p.create_folder(&id(ROOT), "").await,
        Err(ProviderError::InvalidName(_))
    ));
    assert!(matches!(
        p.create_folder(&id("nowhere"), "x").await,
        Err(ProviderError::NotFound)
    ));
}

#[tokio::test]
async fn a_lost_answer_does_not_duplicate_the_new_item() {
    let fake = FakeDrive::start().await;
    let p = fake.provider().await.unwrap();
    fake.fail("POST", "/drive/v3/files", 1, Fault::DropAfter);
    let folder = p.create_folder(&id(ROOT), "folder").await.unwrap();
    assert_eq!(fake.count("POST", "/drive/v3/files"), 2);
    fake.fail("POST", "uploadType=multipart", 1, Fault::DropAfter);
    let file = new_file(&p, ROOT, "file", b"hello").await.unwrap();
    assert_eq!(fake.children(ROOT).len(), 2);
    assert_eq!(fake.find("folder").unwrap().id, folder.id.0);
    assert_eq!(fake.content(&file.id.0).unwrap(), b"hello");
}

#[tokio::test]
async fn an_edit_hidden_by_a_lost_answer_is_not_taken_for_ours() {
    let fake = FakeDrive::start().await;
    let p = fake.provider_with(small_chunks(&fake)).await.unwrap();
    for (name, content) in [("small", b"ours".to_vec()), ("large", pattern(CHUNK))] {
        let upload = if name == "small" {
            fake.fail("POST", "uploadType=multipart", 1, Fault::DropAfter);
            "uploadType=multipart"
        } else {
            // The session is gone when asked, and starting over clashes.
            fake.fail("PUT", "upload_id=", 1, Fault::DropAfter);
            fake.fail("PUT", "upload_id=", 1, Fault::status(404, "notFound"));
            "uploadType=resumable"
        };
        let f = fake.clone();
        fake.before("POST", upload, 1, move || {
            let id = f.find(name).unwrap().id;
            f.edit(&id, "theirs");
            f.rename(&id, "renamed");
        });
        let item = new_file(&p, ROOT, name, &content).await.unwrap();
        assert_eq!(
            (item.name.as_str(), item.size),
            (name, content.len() as u64)
        );
        let l = local(&content);
        let ours = holo_core::hash::hash_file(&l.path, holo_core::HashAlgo::Md5).unwrap();
        assert_eq!(item.hash, ours);
        let now = p.item(&item.id).await.unwrap();
        assert_eq!(now.name, "renamed");
        assert!(now.content_differs(&item) && now.etag != item.etag);
        // Nor does it let the next upload overwrite the edit.
        assert!(item.etag.is_some());
        assert!(matches!(
            replace(&p, &item.id.0, item.etag.as_deref(), b"next").await,
            Err(ProviderError::PreconditionFailed)
        ));
        fake.remove(&item.id.0);
    }
}

#[tokio::test]
async fn an_item_created_by_the_last_attempt_is_found() {
    let fake = FakeDrive::start().await;
    let p = fake
        .provider_with(DriveOptions {
            max_retries: 0,
            ..fake.options()
        })
        .await
        .unwrap();
    fake.fail("POST", "/drive/v3/files", 1, Fault::DropAfter);
    p.create_folder(&id(ROOT), "folder").await.unwrap();
    fake.fail("POST", "/drive/v3/files", 1, Fault::DropBefore);
    let e = p.create_folder(&id(ROOT), "other").await.unwrap_err();
    assert!(matches!(e, ProviderError::Network(_)), "{e}");
    assert_eq!(fake.children(ROOT).len(), 1);
}

#[tokio::test]
async fn creating_in_a_trashed_folder_fails() {
    let fake = FakeDrive::start().await;
    let folder = fake.add_folder(ROOT, "f");
    fake.trash(&folder);
    let p = fake.provider().await.unwrap();
    assert!(matches!(
        new_file(&p, &folder, "a", b"x").await,
        Err(ProviderError::NotFound)
    ));
}

#[tokio::test]
async fn simple_uploads() {
    let fake = FakeDrive::start().await;
    let p = fake.provider().await.unwrap();
    let l = local(b"--holo\r\n\r\nhello\r\n");
    let when = DateTime::parse_from_rfc3339("2024-02-29T12:34:56.789Z")
        .unwrap()
        .to_utc();
    std::fs::File::options()
        .write(true)
        .open(&l.path)
        .unwrap()
        .set_modified(when.into())
        .unwrap();
    let item = p
        .upload(UploadRequest {
            target: UploadTarget::New {
                parent: &id(ROOT),
                name: "ação 'x'.txt",
            },
            source: &l.path,
            size: l.size,
        })
        .await
        .unwrap();
    assert_eq!(item.modified, when);
    assert_eq!(item.size, l.size);
    let stored = fake.file(&item.id.0).unwrap();
    assert_eq!(stored.content, b"--holo\r\n\r\nhello\r\n");
    assert_eq!(stored.name, "ação 'x'.txt");
    assert_eq!(stored.mime_type, "text/plain");

    let empty = new_file(&p, ROOT, "empty", b"").await.unwrap();
    assert_eq!(empty.size, 0);
    assert_eq!(fake.content(&empty.id.0).unwrap(), b"");
    assert!(body(&p, &empty.id.0, None).await.is_empty());

    assert!(matches!(
        new_file(&p, ROOT, "EMPTY", b"x").await,
        Err(ProviderError::NameConflict)
    ));
}

#[tokio::test]
async fn resumable_upload() {
    let fake = FakeDrive::start().await;
    let p = fake.provider_with(small_chunks(&fake)).await.unwrap();
    // Neither a multiple of the chunk size, nor one.
    for len in [2 * CHUNK + 100, 2 * CHUNK] {
        fake.clear_requests();
        let content = pattern(len);
        let name = format!("{len}.jpg");
        let item = new_file(&p, ROOT, &name, &content).await.unwrap();
        assert_eq!(fake.content(&item.id.0).unwrap(), content);
        assert_eq!(fake.file(&item.id.0).unwrap().mime_type, "image/jpeg");
        assert_eq!(fake.count("PUT", "upload_id="), len.div_ceil(CHUNK));
        let first = fake
            .requests()
            .into_iter()
            .find(|r| r.method == "PUT")
            .unwrap();
        assert_eq!(
            first.headers["content-range"],
            format!("bytes 0-{}/{len}", CHUNK - 1)
        );
        assert!(!first.headers.contains_key("authorization"));
    }
}

/// The whole resumable upload rests on seeing the raw 308: following it as a redirect,
/// or failing because it has no `Location`, would lose the `Range`.
#[tokio::test]
async fn reqwest_hands_over_a_308_without_location() {
    let fake = FakeDrive::start().await;
    let opts = holo_http::HttpOptions::default();
    let api = holo_http::ApiClient::new(fake.tokens(), &opts, |r| {
        ProviderError::Other(r.status.to_string())
    })
    .unwrap();
    let url = format!(
        "{}/upload/drive/v3/files?uploadType=resumable",
        fake.base_url()
    );
    let session = api
        .send(reqwest::Method::POST, &url, |rb| {
            rb.header("X-Upload-Content-Length", 2 * CHUNK)
                .json(&serde_json::json!({"name": "x"}))
        })
        .await
        .unwrap();
    let session = session.headers()["Location"].to_str().unwrap().to_owned();
    let put = async |range: String, body: Vec<u8>| {
        api.unauthenticated(reqwest::Method::PUT, &session, |rb| {
            rb.header("Content-Range", &range).body(body.clone())
        })
        .await
        .unwrap()
    };
    let r = put(format!("bytes */{}", 2 * CHUNK), Vec::new()).await;
    assert_eq!(r.status(), StatusCode::PERMANENT_REDIRECT);
    assert!(r.headers().get("Range").is_none());
    let r = put(
        format!("bytes 0-{}/{}", CHUNK - 1, 2 * CHUNK),
        vec![7; CHUNK],
    )
    .await;
    assert_eq!(r.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(r.headers()["Range"], format!("bytes=0-{}", CHUNK - 1));
}

#[tokio::test]
async fn resumable_upload_continues_where_the_session_is() {
    let fake = FakeDrive::start().await;
    let opts = DriveOptions {
        chunk_size: 2 * CHUNK as u64,
        ..small_chunks(&fake)
    };
    let p = fake.provider_with(opts).await.unwrap();
    let content = pattern(5 * CHUNK + 1);
    // Half a chunk arrives; then one gets lost entirely; then only the answer does.
    fake.fail("PUT", "upload_id=", 1, Fault::KeepBytes(CHUNK));
    let item = new_file(&p, ROOT, "a", &content).await.unwrap();
    assert_eq!(fake.content(&item.id.0).unwrap(), content);
    let ranges: Vec<_> = fake
        .requests()
        .into_iter()
        .filter(|r| r.method == "PUT")
        .map(|r| r.headers["content-range"].clone())
        .collect();
    let total = content.len();
    assert_eq!(ranges[1], format!("bytes */{total}"));
    assert_eq!(
        ranges[2],
        format!("bytes {CHUNK}-{}/{total}", 3 * CHUNK - 1)
    );

    for (name, fault) in [
        ("before", Fault::DropBefore),
        ("after", Fault::DropAfter),
        ("500", Fault::status(500, "backendError")),
        ("503", Fault::status(503, "backendError")),
        ("limit", Fault::rate_limit()),
    ] {
        fake.fail("PUT", "upload_id=", 2, fault);
        let item = new_file(&p, ROOT, name, &content).await.unwrap();
        assert_eq!(fake.content(&item.id.0).unwrap(), content, "{name}");
    }
    assert_eq!(fake.children(ROOT).len(), 6);
}

#[tokio::test]
async fn a_lost_final_answer_is_recovered_from_the_session() {
    let fake = FakeDrive::start().await;
    let p = fake.provider_with(small_chunks(&fake)).await.unwrap();
    let content = pattern(CHUNK / 2);
    fake.fail("PUT", "upload_id=", 1, Fault::DropAfter);
    let item = new_file(&p, ROOT, "a", &content).await.unwrap();
    assert_eq!(fake.children(ROOT).len(), 1);
    assert_eq!(fake.content(&item.id.0).unwrap(), content);
}

#[tokio::test]
async fn lost_sessions_are_restarted_a_few_times() {
    let fake = FakeDrive::start().await;
    let p = fake.provider_with(small_chunks(&fake)).await.unwrap();
    let content = pattern(2 * CHUNK + 5);
    let f = fake.clone();
    fake.before("PUT", "upload_id=", 1, move || f.expire_upload_sessions());
    let item = new_file(&p, ROOT, "a", &content).await.unwrap();
    assert_eq!(fake.content(&item.id.0).unwrap(), content);
    fake.fail("PUT", "upload_id=", 1, Fault::status(410, "gone"));
    replace(&p, &item.id.0, item.etag.as_deref(), &pattern(CHUNK))
        .await
        .unwrap();

    fake.clear_requests();
    fake.fail("PUT", "upload_id=", 99, Fault::status(404, "notFound"));
    let e = new_file(&p, ROOT, "b", &content).await.unwrap_err();
    assert!(!matches!(e, ProviderError::NotFound), "{e}");
    assert_eq!(fake.count("POST", "uploadType=resumable"), 3);
    assert!(fake.find("b").is_none());
}

#[tokio::test]
async fn an_upload_that_keeps_failing_gives_up() {
    let fake = FakeDrive::start().await;
    let p = fake.provider_with(small_chunks(&fake)).await.unwrap();
    fake.fail("PUT", "upload_id=", 99, Fault::DropBefore);
    let e = new_file(&p, ROOT, "a", &pattern(CHUNK)).await.unwrap_err();
    assert!(matches!(e, ProviderError::Network(_)), "{e}");
    assert_eq!(fake.count("PUT", "upload_id="), 4, "max_retries + 1");
}

#[tokio::test]
async fn the_source_must_have_the_announced_size() {
    let fake = FakeDrive::start().await;
    let p = fake.provider_with(small_chunks(&fake)).await.unwrap();
    for len in [10, 2 * CHUNK] {
        let l = local(&pattern(len));
        for size in [len as u64 - 1, len as u64 + 1] {
            let r = p
                .upload(UploadRequest {
                    target: UploadTarget::New {
                        parent: &id(ROOT),
                        name: "a",
                    },
                    source: &l.path,
                    size,
                })
                .await;
            assert!(matches!(r, Err(ProviderError::Io(_))), "{r:?}");
        }
    }
    assert!(fake.children(ROOT).is_empty());
}

#[tokio::test]
async fn a_source_written_to_meanwhile_is_not_uploaded() {
    let fake = FakeDrive::start().await;
    let p = fake.provider_with(small_chunks(&fake)).await.unwrap();
    let l = local(&pattern(2 * CHUNK));
    let path = l.path.clone();
    fake.before("PUT", "upload_id=", 0, move || {
        std::fs::write(&path, vec![1; 2 * CHUNK]).unwrap();
        let later = std::time::SystemTime::now() + Duration::from_secs(9);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(later).unwrap();
    });
    let r = p
        .upload(UploadRequest {
            target: UploadTarget::New {
                parent: &id(ROOT),
                name: "a",
            },
            source: &l.path,
            size: l.size,
        })
        .await;
    assert!(matches!(r, Err(ProviderError::Io(_))), "{r:?}");
    assert!(fake.children(ROOT).is_empty());
    assert_eq!(fake.count("DELETE", "upload_id="), 1, "session released");
}

#[tokio::test]
async fn replacing_content() {
    let fake = FakeDrive::start().await;
    let file = fake.add(ROOT, "pic", "image/png", b"old");
    let p = fake.provider_with(small_chunks(&fake)).await.unwrap();
    let mut etag = p.item(&id(&file)).await.unwrap().etag;
    for content in [b"new".to_vec(), Vec::new(), pattern(2 * CHUNK)] {
        let item = replace(&p, &file, etag.as_deref(), &content).await.unwrap();
        assert_eq!(item.id.0, file);
        assert_ne!(item.etag, etag);
        assert_eq!(fake.content(&file).unwrap(), content);
        etag = item.etag;
    }
    assert_eq!(fake.file(&file).unwrap().mime_type, "image/png");
    replace(&p, &file, None, b"forced").await.unwrap();
    assert_eq!(fake.content(&file).unwrap(), b"forced");
}

#[tokio::test]
async fn replacing_respects_the_precondition() {
    let fake = FakeDrive::start().await;
    let file = fake.add_file(ROOT, "a", "old");
    let p = fake.provider_with(small_chunks(&fake)).await.unwrap();
    let etag = p.item(&id(&file)).await.unwrap().etag;
    fake.edit(&file, "theirs");
    for content in [b"mine".to_vec(), pattern(2 * CHUNK)] {
        assert!(matches!(
            replace(&p, &file, etag.as_deref(), &content).await,
            Err(ProviderError::PreconditionFailed)
        ));
    }
    assert_eq!(fake.content(&file).unwrap(), b"theirs");

    // Edited while the session is under way.
    let etag = p.item(&id(&file)).await.unwrap().etag;
    let (f, i) = (fake.clone(), file.clone());
    fake.before("PUT", "upload_id=", 0, move || f.edit(&i, "theirs again"));
    assert!(matches!(
        replace(&p, &file, etag.as_deref(), &pattern(3 * CHUNK)).await,
        Err(ProviderError::PreconditionFailed)
    ));
    assert_eq!(fake.content(&file).unwrap(), b"theirs again");

    // Edited while we wait to retry.
    let etag = p.item(&id(&file)).await.unwrap().etag;
    fake.fail("PATCH", "uploadType=multipart", 1, Fault::DropBefore);
    let (f, i) = (fake.clone(), file.clone());
    fake.before("PATCH", "uploadType=multipart", 0, move || {
        f.edit(&i, "third")
    });
    assert!(matches!(
        replace(&p, &file, etag.as_deref(), b"mine").await,
        Err(ProviderError::PreconditionFailed)
    ));
    assert_eq!(fake.content(&file).unwrap(), b"third");
}

#[tokio::test]
async fn our_own_lost_replacement_is_not_a_conflict() {
    let fake = FakeDrive::start().await;
    let file = fake.add_file(ROOT, "a", "old");
    let p = fake.provider_with(small_chunks(&fake)).await.unwrap();
    let etag = p.item(&id(&file)).await.unwrap().etag;
    fake.fail("PATCH", "uploadType=multipart", 1, Fault::DropAfter);
    let item = replace(&p, &file, etag.as_deref(), b"mine").await.unwrap();
    assert_eq!(fake.content(&file).unwrap(), b"mine");
    assert_eq!(fake.file(&file).unwrap().head_revision, 2, "sent once");

    // The session finished, but no answer about it ever arrives.
    fake.fail("PUT", "upload_id=", 99, Fault::DropAfter);
    let content = pattern(CHUNK);
    replace(&p, &file, item.etag.as_deref(), &content)
        .await
        .unwrap();
    assert_eq!(fake.content(&file).unwrap(), content);

    // Nor when the answer was lost by an earlier run.
    let etag = p.item(&id(&file)).await.unwrap().etag;
    for content in [b"same".to_vec(), pattern(2 * CHUNK)] {
        fake.edit(&file, &content);
        let before = fake.file(&file).unwrap().head_revision;
        let item = replace(&p, &file, etag.as_deref(), &content).await.unwrap();
        assert_eq!(fake.file(&file).unwrap().head_revision, before);
        assert_eq!(item.etag, p.item(&id(&file)).await.unwrap().etag);
    }
}

#[tokio::test]
async fn replacing_something_gone_is_not_found() {
    let fake = FakeDrive::start().await;
    let folder = fake.add_folder(ROOT, "f");
    let file = fake.add_file(&folder, "a", "old");
    let p = fake.provider().await.unwrap();
    assert!(replace(&p, &folder, None, b"x").await.is_err());
    fake.trash(&folder);
    assert!(matches!(
        replace(&p, &file, None, b"x").await,
        Err(ProviderError::NotFound)
    ));
    assert_eq!(fake.content(&file).unwrap(), b"old");
    fake.remove(&file);
    assert!(matches!(
        replace(&p, &file, None, b"x").await,
        Err(ProviderError::NotFound)
    ));
}

#[tokio::test]
async fn moves_and_renames() {
    let fake = FakeDrive::start().await;
    let (a, b) = (fake.add_folder(ROOT, "a"), fake.add_folder(ROOT, "b"));
    let file = fake.add_file(&a, "x", "1");
    let p = fake.provider().await.unwrap();
    let go = async |parent: &str, name: &str| p.move_item(&id(&file), &id(parent), name).await;

    let item = go(&a, "x").await.unwrap();
    assert_eq!(item.name, "x");
    assert_eq!(fake.count("PATCH", ""), 0, "already there");

    assert_eq!(go(&a, "X").await.unwrap().name, "X", "case-only rename");
    assert_eq!(fake.count("PATCH", "Parents"), 0);
    let item = go(&b, r"O'Brien\x").await.unwrap();
    assert_eq!(item.parent_id, Some(id(&b)));
    assert_eq!(fake.find(r"b/O'Brien\x").unwrap().id, file);
    assert!(fake.children(&a).is_empty());

    fake.add_file(&a, "Taken", "2");
    assert!(matches!(
        go(&a, "taken").await,
        Err(ProviderError::NameConflict)
    ));
    // A Google document can't be a local file, so it doesn't take the name.
    fake.add(&a, "plan", DOC, &[]);
    go(&a, "plan").await.unwrap();

    // The first attempt works, the answer gets lost.
    fake.fail("PATCH", &file, 1, Fault::DropAfter);
    go(&b, "final").await.unwrap();
    assert_eq!(fake.find("b/final").unwrap().id, file);
}

/// Someone may have moved the item on since the attempt whose answer got lost.
#[tokio::test]
async fn a_move_or_deletion_is_not_repeated_blindly() {
    let fake = FakeDrive::start().await;
    let (a, b) = (fake.add_folder(ROOT, "a"), fake.add_folder(ROOT, "b"));
    let file = fake.add_file(ROOT, "x", "1");
    let p = fake.provider().await.unwrap();
    let get = format!("files/{file}?");
    let moved_on = |to: &str| {
        let (f, file, to) = (fake.clone(), file.clone(), to.to_owned());
        move || f.move_to(&file, &to)
    };

    fake.fail("PATCH", &file, 1, Fault::DropAfter);
    // The first request looks where the item is, the second whether the move worked.
    fake.before("GET", &get, 1, moved_on(&b));
    let e = p.move_item(&id(&file), &id(&a), "x").await.unwrap_err();
    assert!(matches!(e, ProviderError::Network(_)), "{e}");
    assert_eq!(fake.count("PATCH", &file), 1);
    assert_eq!(fake.find("b/x").unwrap().id, file);

    fake.fail("PATCH", &file, 1, Fault::DropBefore);
    let e = p.delete(&id(&file)).await.unwrap_err();
    assert!(matches!(e, ProviderError::Network(_)), "{e}");
    assert!(!fake.file(&file).unwrap().trashed);
    // A refusal means that nothing happened.
    fake.fail("PATCH", &file, 1, Fault::rate_limit());
    p.delete(&id(&file)).await.unwrap();
    assert!(fake.file(&file).unwrap().trashed);
}

#[tokio::test]
async fn moving_something_gone_is_not_found() {
    let fake = FakeDrive::start().await;
    let folder = fake.add_folder(ROOT, "a");
    let file = fake.add_file(ROOT, "x", "1");
    let p = fake.provider().await.unwrap();
    fake.trash(&folder);
    // The target is gone, not the item: `NotFound` would make the engine forget it.
    let r = p.move_item(&id(&file), &id(&folder), "x").await;
    assert!(
        matches!(r, Err(ProviderError::Http { status: 404, .. })),
        "{r:?}"
    );
    assert_eq!(fake.file(&file).unwrap().parent.as_deref(), Some(ROOT));
    fake.trash(&file);
    assert!(matches!(
        p.move_item(&id(&file), &id(ROOT), "y").await,
        Err(ProviderError::NotFound)
    ));
    assert_eq!(fake.file(&file).unwrap().name, "x");
}

#[tokio::test]
async fn deleting_goes_to_the_trash() {
    let fake = FakeDrive::start().await;
    let file = fake.add_file(ROOT, "x", "1");
    let p = fake.provider().await.unwrap();
    p.delete(&id(&file)).await.unwrap();
    assert!(fake.file(&file).unwrap().trashed);
    p.delete(&id(&file)).await.unwrap();
    fake.remove(&file);
    p.delete(&id(&file)).await.unwrap();
}

#[tokio::test]
async fn deleting_what_belongs_to_others_takes_it_out_of_the_folder() {
    let fake = FakeDrive::start().await;
    let folder = fake.add_folder(ROOT, "shared");
    let theirs = fake.add_file(&folder, "x", "1");
    let fixed = fake.add_file(&folder, "y", "1");
    fake.give_away(&theirs, true);
    fake.give_away(&fixed, false);
    let p = fake.provider().await.unwrap();
    // Also when the answer gets lost.
    fake.fail("PATCH", "removeParents", 1, Fault::DropAfter);
    p.delete(&id(&theirs)).await.unwrap();
    let file = fake.file(&theirs).unwrap();
    assert!(file.parent.is_none() && !file.trashed);

    let e = p.delete(&id(&fixed)).await.unwrap_err();
    assert!(matches!(e, ProviderError::Forbidden(_)), "{e}");
    assert_eq!(fake.children(&folder).len(), 1);
}

#[tokio::test]
async fn trouble_while_refreshing_the_token_is_retried() {
    let fake = FakeDrive::start().await;
    let p = fake.provider().await.unwrap();
    for fault in [Fault::DropBefore, Fault::status(503, "backendError")] {
        fake.expire_access_token();
        fake.fail("POST", "/token", 1, fault);
        p.account().await.unwrap();
    }
    let opts = DriveOptions {
        max_retries: 0,
        ..fake.options()
    };
    let p = fake.provider_with(opts).await.unwrap();
    fake.expire_access_token();
    fake.fail("POST", "/token", 1, Fault::DropBefore);
    let e = p.account().await.unwrap_err();
    assert!(matches!(e, ProviderError::Network(_)), "{e}");
}

#[tokio::test]
async fn errors_do_not_tell_the_session_url() {
    let fake = FakeDrive::start().await;
    let p = fake.provider_with(small_chunks(&fake)).await.unwrap();
    fake.fail("PUT", "upload_id=", 99, Fault::DropBefore);
    let e = new_file(&p, ROOT, "a", &pattern(CHUNK)).await.unwrap_err();
    let text = e.to_string();
    assert!(
        !text.contains("upload_id") && text.contains("127.0.0.1"),
        "{text}"
    );
}

#[tokio::test]
async fn downloads() {
    let fake = FakeDrive::start().await;
    let content = pattern(300 * KIB);
    let file = fake.add_file(ROOT, "x", &content);
    let p = fake.provider().await.unwrap();
    assert_eq!(body(&p, &file, None).await, content);
    assert_eq!(body(&p, &file, Some(5..1000)).await, content[5..1000]);
    assert!(body(&p, &file, Some(7..7)).await.is_empty());
    fake.fail("GET", "alt=media", 1, Fault::rate_limit());
    assert_eq!(body(&p, &file, Some(0..1)).await, content[..1]);
    fake.fail(
        "GET",
        "alt=media",
        1,
        Fault::status(403, "cannotDownloadAbusiveFile"),
    );
    let e = p.download(&id(&file), None).await.err().unwrap();
    assert!(e.to_string().contains("malware"), "{e}");
    assert!(matches!(
        p.download(&id("none"), None).await.err().unwrap(),
        ProviderError::NotFound
    ));
}

#[tokio::test]
async fn modification_times_are_utc() {
    let fake = FakeDrive::start().await;
    let file = fake.add_file(ROOT, "x", "1");
    let p = fake.provider().await.unwrap();
    let item = p.item(&id(&file)).await.unwrap();
    let expected: DateTime<Utc> = fake.file(&file).unwrap().modified;
    assert_eq!(item.modified, expected);
}
