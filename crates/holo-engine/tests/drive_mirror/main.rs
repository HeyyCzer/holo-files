//! The whole engine between a real folder and a fake Google Drive spoken to over HTTP.
#![cfg(unix)]

mod corner_cases;
mod random;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use holo_core::{ProviderKind, RelPath, RemoteItemId};
use holo_engine::{EngineConfig, RootHandle, runtime::start_root};
use holo_gdrive::testing::{FakeDrive, Fault, ROOT};
use holo_mirror::MirrorBackend;
use holo_state::{AccountRecord, OpState, RootRecord, StateStore};

/// Path to content, `None` for folders.
type Tree = BTreeMap<String, Option<Vec<u8>>>;

const TIMEOUT: Duration = Duration::from_secs(30);

struct World {
    dir: tempfile::TempDir,
    drive: FakeDrive,
    state: Arc<StateStore>,
    cfg: EngineConfig,
    engine: Option<RootHandle>,
}

impl World {
    /// Nothing synced yet; the engine isn't running.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("sync");
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_ansi(false)
            .with_test_writer()
            .try_init();
        holo_mirror::init_root(&folder).unwrap();
        let state = Arc::new(StateStore::open(&dir.path().join("state.db")).unwrap());
        state
            .upsert_account(&AccountRecord {
                id: "acc".into(),
                provider: ProviderKind::GoogleDrive,
                remote_id: "1".into(),
                display_name: "Test".into(),
                email: None,
                created_at: Utc::now(),
            })
            .unwrap();
        state
            .insert_root(&RootRecord {
                id: "root".into(),
                account_id: "acc".into(),
                local_path: folder.to_str().unwrap().into(),
                remote_root_id: RemoteItemId(ROOT.into()),
                remote_path: "/".into(),
                enabled: true,
                cursor: None,
                created_at: Utc::now(),
            })
            .unwrap();
        let cfg = EngineConfig {
            poll_interval: Duration::from_millis(200),
            debounce: Duration::from_millis(150),
            settle_time: Duration::from_millis(150),
            machine_name: "TEST".into(),
            trash_dir: dir.path().join("trash"),
            ..EngineConfig::default()
        };
        Self {
            dir,
            drive: FakeDrive::start().await,
            state,
            cfg,
            engine: None,
        }
    }

    async fn start(&mut self) {
        let root = self.state.root("root").unwrap().unwrap();
        let backend = Arc::new(MirrorBackend::new(
            self.folder(),
            "root",
            RemoteItemId(ROOT.into()),
            self.state.clone(),
        ));
        let provider = Arc::new(self.drive.provider().await.unwrap());
        let handle = start_root(
            root,
            provider,
            self.state.clone(),
            backend,
            self.cfg.clone(),
            None,
        )
        .await
        .unwrap();
        self.engine = Some(handle);
    }

    async fn stop(&mut self) {
        self.engine.take().unwrap().shutdown().await;
    }

    fn folder(&self) -> PathBuf {
        self.dir.path().join("sync")
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.folder().join(rel)
    }

    fn write(&self, rel: &str, content: &str) {
        fs::write(self.path(rel), content).unwrap();
    }

    fn rename(&self, from: &str, to: &str) {
        fs::rename(self.path(from), self.path(to)).unwrap();
    }

    fn local(&self) -> Tree {
        fn walk(dir: &Path, prefix: &str, out: &mut Tree) {
            // Folders may vanish while the engine works.
            for e in fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = e.file_name().into_string().unwrap();
                if name == holo_mirror::CONTROL_DIR {
                    continue;
                }
                let rel = format!("{prefix}{name}");
                if e.path().is_dir() {
                    out.insert(rel.clone(), None);
                    walk(&e.path(), &format!("{rel}/"), out);
                } else {
                    out.insert(rel, Some(fs::read(e.path()).unwrap_or_default()));
                }
            }
        }
        let mut out = Tree::new();
        walk(&self.folder(), "", &mut out);
        out
    }

    fn remote(&self) -> Tree {
        fn walk(drive: &FakeDrive, id: &str, prefix: &str, out: &mut Tree) {
            for f in drive.children(id).into_iter().filter(|f| !f.trashed) {
                let rel = format!("{prefix}{}", f.name);
                if f.is_folder() {
                    out.insert(rel.clone(), None);
                    walk(drive, &f.id, &format!("{rel}/"), out);
                } else {
                    assert!(
                        out.insert(rel.clone(), Some(f.content)).is_none(),
                        "{rel} twice in the cloud"
                    );
                }
            }
        }
        let mut out = Tree::new();
        walk(&self.drive, ROOT, "", &mut out);
        out
    }

    /// Ids of the folder `dir` and those below it.
    fn items_in(&self, dir: &Path) -> Vec<String> {
        use std::os::unix::fs::MetadataExt;
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(p) = stack.pop() {
            let Ok(md) = fs::symlink_metadata(&p) else {
                continue;
            };
            if md.is_dir() {
                let known = self.state.local_files_by_file("root", md.ino()).unwrap();
                out.extend(known.into_iter().map(|(i, _)| i.remote_id.as_str().into()));
                stack.extend(
                    fs::read_dir(&p)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|e| e.path()),
                );
            }
        }
        out
    }

    /// Of all files in a cloud folder.
    fn contents_of(&self, folder: &str) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut stack = vec![folder.to_owned()];
        while let Some(id) = stack.pop() {
            for f in self.drive.children(&id) {
                out.push(f.content);
                stack.push(f.id);
            }
        }
        out
    }

    fn queue(&self) -> Vec<String> {
        self.state
            .ops(None)
            .unwrap()
            .into_iter()
            .map(|o| format!("{} {:?} {:?}", o.payload, o.state, o.last_error))
            .collect()
    }

    /// Wait until `done`, or fail showing where things stand.
    async fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        while !done(self) {
            assert!(
                start.elapsed() < TIMEOUT,
                "never happened: {what}\nlocal: {}\nqueue: {:#?}",
                show(&self.local()),
                self.queue()
            );
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    /// Both sides end up as `expected`, with nothing left to do, and stay so.
    async fn settles_as(&self, expected: &[(&str, Option<&str>)]) {
        let expected: Tree = expected
            .iter()
            .map(|(p, c)| ((*p).to_owned(), c.map(|c| c.as_bytes().to_vec())))
            .collect();
        self.settles(
            |w| w.local() == expected && w.remote() == expected,
            &expected,
        )
        .await;
    }

    async fn settles(&self, good: impl Fn(&Self) -> bool, expected: &Tree) {
        let start = Instant::now();
        let mut since: Option<Instant> = None;
        loop {
            if good(self) && self.queue().is_empty() {
                // Several polls and debounces long.
                if since.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(900) {
                    return;
                }
            } else {
                since = None;
            }
            assert!(
                start.elapsed() < TIMEOUT,
                "expected: {}\nlocal: {}\nremote: {}\nqueue: {:#?}",
                show(expected),
                show(&self.local()),
                show(&self.remote()),
                self.queue()
            );
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }
}

fn show(t: &Tree) -> String {
    t.iter()
        .map(|(p, c)| match c {
            Some(c) => format!("\n  {p} = {:?}", String::from_utf8_lossy(c)),
            None => format!("\n  {p}/"),
        })
        .collect()
}

/// A folder `docs` with `a.txt` and `b.txt`, plus `top.txt`, synced and running.
async fn synced() -> (World, String) {
    let mut w = World::new().await;
    let docs = w.drive.add_folder(ROOT, "docs");
    w.drive.add_file(&docs, "a.txt", "aaa");
    w.drive.add_file(&docs, "b.txt", "bbb");
    w.drive.add_file(ROOT, "top.txt", "top");
    w.start().await;
    w.settles_as(&[
        ("docs", None),
        ("docs/a.txt", Some("aaa")),
        ("docs/b.txt", Some("bbb")),
        ("top.txt", Some("top")),
    ])
    .await;
    (w, docs)
}

fn id(w: &World, path: &str) -> String {
    w.drive.find(path).unwrap_or_else(|| panic!("{path}")).id
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_everything_at_first_and_uploads_nothing() {
    let (mut w, _) = synced().await;
    assert_eq!(w.drive.count("POST", ""), 0);
    assert_eq!(w.drive.count("PATCH", ""), 0);
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn first_sync_joins_what_both_sides_have() {
    let mut w = World::new().await;
    w.drive.add_file(ROOT, "same.txt", "same");
    w.drive.add_file(ROOT, "cloud.txt", "cloud");
    w.write("same.txt", "same");
    fs::create_dir(w.path("mine")).unwrap();
    w.write("mine/local.txt", "local");
    w.start().await;
    w.settles_as(&[
        ("cloud.txt", Some("cloud")),
        ("mine", None),
        ("mine/local.txt", Some("local")),
        ("same.txt", Some("same")),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn first_sync_keeps_both_versions_of_a_different_file() {
    let mut w = World::new().await;
    w.drive.add_file(ROOT, "f.txt", "cloud version");
    w.write("f.txt", "my version");
    w.start().await;
    w.settles(both_versions, &Tree::new()).await;
}

/// `f.txt` exists on both sides in both versions, one of them as a conflict copy.
fn both_versions(w: &World) -> bool {
    let local = w.local();
    let mut contents: Vec<_> = local.values().flatten().cloned().collect();
    contents.sort();
    local.contains_key("f.txt")
        && local == w.remote()
        && contents == [b"cloud version".to_vec(), b"my version".to_vec()]
}

#[tokio::test(flavor = "multi_thread")]
async fn local_changes_reach_the_cloud() {
    let (w, docs) = synced().await;
    let a = id(&w, "docs/a.txt");

    // Create, edit, rename and delete, all at once.
    fs::create_dir_all(w.path("new/deep")).unwrap();
    w.write("new/deep/n.txt", "nnn");
    w.write("docs/a.txt", "aaa edited");
    w.rename("docs/b.txt", "docs/renamed.txt");
    fs::remove_file(w.path("top.txt")).unwrap();
    w.settles_as(&[
        ("docs", None),
        ("docs/a.txt", Some("aaa edited")),
        ("docs/renamed.txt", Some("bbb")),
        ("new", None),
        ("new/deep", None),
        ("new/deep/n.txt", Some("nnn")),
    ])
    .await;
    assert_eq!(id(&w, "docs/a.txt"), a, "edited in place");

    // Moving a folder keeps it and its contents the same items.
    w.rename("docs", "new/papers");
    w.settles_as(&[
        ("new", None),
        ("new/deep", None),
        ("new/deep/n.txt", Some("nnn")),
        ("new/papers", None),
        ("new/papers/a.txt", Some("aaa edited")),
        ("new/papers/renamed.txt", Some("bbb")),
    ])
    .await;
    assert_eq!(id(&w, "new/papers"), docs);
    assert_eq!(id(&w, "new/papers/a.txt"), a);
}

#[tokio::test(flavor = "multi_thread")]
async fn editors_that_replace_the_file_keep_the_same_item() {
    let (w, _) = synced().await;
    let a = id(&w, "docs/a.txt");
    w.write("docs/.a.txt.swp", "saved by replacing");
    w.rename("docs/.a.txt.swp", "docs/a.txt");
    w.settles_as(&[
        ("docs", None),
        ("docs/a.txt", Some("saved by replacing")),
        ("docs/b.txt", Some("bbb")),
        ("top.txt", Some("top")),
    ])
    .await;
    assert_eq!(id(&w, "docs/a.txt"), a);
}

#[tokio::test(flavor = "multi_thread")]
async fn cloud_changes_reach_the_folder() {
    let (w, docs) = synced().await;
    w.drive.edit(&id(&w, "docs/a.txt"), "aaa from the cloud");
    w.drive.rename(&id(&w, "docs/b.txt"), "b2.txt");
    w.drive.trash(&id(&w, "top.txt"));
    let more = w.drive.add_folder(&docs, "more");
    w.drive.add_file(&more, "m.txt", "mmm");
    w.settles_as(&[
        ("docs", None),
        ("docs/a.txt", Some("aaa from the cloud")),
        ("docs/b2.txt", Some("bbb")),
        ("docs/more", None),
        ("docs/more/m.txt", Some("mmm")),
    ])
    .await;

    w.drive.move_to(&more, ROOT);
    w.drive.rename(&docs, "papers");
    w.settles_as(&[
        ("more", None),
        ("more/m.txt", Some("mmm")),
        ("papers", None),
        ("papers/a.txt", Some("aaa from the cloud")),
        ("papers/b2.txt", Some("bbb")),
    ])
    .await;

    w.drive.trash(&docs);
    w.settles_as(&[("more", None), ("more/m.txt", Some("mmm"))])
        .await;
    w.drive.untrash(&docs);
    w.settles_as(&[
        ("more", None),
        ("more/m.txt", Some("mmm")),
        ("papers", None),
        ("papers/a.txt", Some("aaa from the cloud")),
        ("papers/b2.txt", Some("bbb")),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_on_both_sides_keep_both_versions() {
    let mut w = World::new().await;
    let f = w.drive.add_file(ROOT, "f.txt", "first");
    w.start().await;
    w.settles_as(&[("f.txt", Some("first"))]).await;
    w.stop().await;
    w.drive.edit(&f, "cloud version");
    w.write("f.txt", "my version");
    w.start().await;
    w.settles(both_versions, &Tree::new()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_beats_a_deletion() {
    let (mut w, _) = synced().await;
    w.stop().await;
    w.drive.trash(&id(&w, "docs/a.txt"));
    w.write("docs/a.txt", "edited here");
    w.drive.edit(&id(&w, "docs/b.txt"), "edited there");
    fs::remove_file(w.path("docs/b.txt")).unwrap();
    w.start().await;
    w.settles_as(&[
        ("docs", None),
        ("docs/a.txt", Some("edited here")),
        ("docs/b.txt", Some("edited there")),
        ("top.txt", Some("top")),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_made_while_stopped_are_found() {
    let (mut w, docs) = synced().await;
    let a = id(&w, "docs/a.txt");
    w.stop().await;
    w.rename("docs", "papers");
    w.rename("papers/a.txt", "a moved.txt");
    fs::remove_file(w.path("top.txt")).unwrap();
    w.write("papers/new.txt", "new");
    w.start().await;
    w.settles_as(&[
        ("a moved.txt", Some("aaa")),
        ("papers", None),
        ("papers/b.txt", Some("bbb")),
        ("papers/new.txt", Some("new")),
    ])
    .await;
    assert_eq!(id(&w, "papers"), docs, "renamed, not created again");
    assert_eq!(id(&w, "a moved.txt"), a);
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_a_folder_before_its_files_arrived_deletes_none() {
    let mut w = World::new().await;
    let docs = w.drive.add_folder(ROOT, "docs");
    for i in 0..5 {
        w.drive.add_file(&docs, &format!("{i}.txt"), "content");
    }
    let (from, to) = (w.path("docs"), w.path("papers"));
    w.drive.before("GET", "alt=media", 0, move || {
        fs::rename(from, to).unwrap();
    });
    w.start().await;
    w.settles_as(&[
        ("papers", None),
        ("papers/0.txt", Some("content")),
        ("papers/1.txt", Some("content")),
        ("papers/2.txt", Some("content")),
        ("papers/3.txt", Some("content")),
        ("papers/4.txt", Some("content")),
    ])
    .await;
    assert_eq!(id(&w, "papers"), docs);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_moved_into_a_folder_the_cloud_deletes_survive() {
    let (mut w, docs) = synced().await;
    w.stop().await;
    w.rename("top.txt", "docs/top.txt");
    w.drive.trash(&docs);
    w.start().await;
    w.settles_as(&[("docs", None), ("docs/top.txt", Some("top"))])
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_in_a_folder_are_found_after_the_cloud_moves_it() {
    let (mut w, docs) = synced().await;
    w.stop().await;
    w.write("docs/a.txt", "edited");
    w.write("docs/new.txt", "new");
    fs::remove_file(w.path("docs/b.txt")).unwrap();
    w.drive.rename(&docs, "papers");
    w.start().await;
    w.settles_as(&[
        ("papers", None),
        ("papers/a.txt", Some("edited")),
        ("papers/new.txt", Some("new")),
        ("top.txt", Some("top")),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_renamed_on_both_sides_takes_the_name_from_the_cloud() {
    let (mut w, docs) = synced().await;
    let a = id(&w, "docs/a.txt");
    w.stop().await;
    w.rename("docs", "mine");
    w.write("mine/b.txt", "edited");
    w.drive.rename(&docs, "theirs");
    w.drive.clear_requests();
    w.start().await;
    w.settles_as(&[
        ("theirs", None),
        ("theirs/a.txt", Some("aaa")),
        ("theirs/b.txt", Some("edited")),
        ("top.txt", Some("top")),
    ])
    .await;
    assert_eq!(id(&w, "theirs/a.txt"), a);
    assert_eq!(
        w.drive.count("GET", "alt=media"),
        0,
        "nothing downloaded again"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_moved_here_and_edited_in_the_cloud_gets_both() {
    let (mut w, _) = synced().await;
    let top = id(&w, "top.txt");
    w.stop().await;
    w.rename("top.txt", "docs/top.txt");
    w.drive.edit(&top, "new version");
    w.start().await;
    w.settles_as(&[
        ("docs", None),
        ("docs/a.txt", Some("aaa")),
        ("docs/b.txt", Some("bbb")),
        ("docs/top.txt", Some("new version")),
    ])
    .await;
    assert_eq!(id(&w, "docs/top.txt"), top);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_with_the_same_name_in_the_cloud_all_arrive() {
    let mut w = World::new().await;
    let one = w.drive.add_file(ROOT, "x.txt", "one");
    let two = w.drive.add_file(ROOT, "x.txt", "two");
    w.start().await;
    let contents = |w: &World| {
        let mut c: Vec<_> = w.local().values().flatten().cloned().collect();
        c.sort();
        c
    };
    w.until("both files", |w| {
        contents(w) == [b"one".to_vec(), b"two".to_vec()] && w.queue().is_empty()
    })
    .await;
    // Editing either one here changes that one in the cloud, and renames none.
    for (path, content) in w.local() {
        let edited = format!("{} edited", String::from_utf8(content.unwrap()).unwrap());
        w.write(&path, &edited);
    }
    w.until("both edits", |w| {
        w.drive.content(&one).unwrap() == b"one edited"
            && w.drive.content(&two).unwrap() == b"two edited"
            && w.queue().is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(w.local().len(), 2);
    let names: Vec<_> = w.drive.children(ROOT).into_iter().map(|f| f.name).collect();
    assert_eq!(names, ["x.txt", "x.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn many_deletions_wait_for_confirmation() {
    let mut w = World::new().await;
    w.cfg.mass_delete_threshold = 5;
    let docs = w.drive.add_folder(ROOT, "docs");
    for i in 0..12 {
        w.drive.add_file(&docs, &format!("{i}.txt"), format!("{i}"));
    }
    w.start().await;
    w.until("all files", |w| {
        w.local().len() == 13 && w.queue().is_empty()
    })
    .await;
    let before = w.remote();
    w.settles(|w| w.local() == before, &before).await;

    fs::remove_dir_all(w.path("docs")).unwrap();
    let held = |w: &World| {
        let ops = w.state.ops(None).unwrap();
        !ops.is_empty() && ops.iter().all(|o| o.state == OpState::Held)
    };
    w.until("the deletions are held", held).await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(held(&w));
    assert_eq!(w.remote(), before, "nothing deleted in the cloud");

    // Declining brings the files back.
    holo_engine::ops::discard_held(&w.state).unwrap();
    w.engine.as_ref().unwrap().sync_now();
    w.settles(|w| w.local() == before && w.remote() == before, &before)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unmounted_drive_deletes_nothing() {
    let (mut w, _) = synced().await;
    let before = w.remote();
    // The mount point stays behind, empty.
    let away = w.dir.path().join("unplugged");
    fs::rename(w.folder(), &away).unwrap();
    fs::create_dir(w.folder()).unwrap();
    w.drive.add_file(ROOT, "meanwhile.txt", "new");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(w.remote().len(), before.len() + 1);
    assert_eq!(w.local(), Tree::new(), "nothing written to the mount point");
    w.stop().await;

    // Starting without the drive fails instead of syncing an empty folder.
    let backend = Arc::new(MirrorBackend::new(
        w.folder(),
        "root",
        RemoteItemId(ROOT.into()),
        w.state.clone(),
    ));
    let started = start_root(
        w.state.root("root").unwrap().unwrap(),
        Arc::new(w.drive.provider().await.unwrap()),
        w.state.clone(),
        backend,
        w.cfg.clone(),
        None,
    )
    .await;
    assert!(started.is_err());

    fs::remove_dir(w.folder()).unwrap();
    fs::rename(&away, w.folder()).unwrap();
    w.start().await;
    w.settles_as(&[
        ("docs", None),
        ("docs/a.txt", Some("aaa")),
        ("docs/b.txt", Some("bbb")),
        ("meanwhile.txt", Some("new")),
        ("top.txt", Some("top")),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_network_loses_and_doubles_nothing() {
    let (w, _) = synced().await;
    // Creations whose answer is lost, throttling, broken downloads.
    w.drive.fail("POST", "/upload/", 2, Fault::DropAfter);
    w.drive.fail("PATCH", "/files/", 2, Fault::rate_limit());
    w.drive.fail("GET", "alt=media", 2, Fault::DropBefore);
    w.write("new.txt", "new");
    w.write("docs/a.txt", "aaa edited");
    w.rename("top.txt", "docs/top.txt");
    w.drive.add_file(ROOT, "cloud.txt", "cloud");
    w.settles_as(&[
        ("cloud.txt", Some("cloud")),
        ("docs", None),
        ("docs/a.txt", Some("aaa edited")),
        ("docs/b.txt", Some("bbb")),
        ("docs/top.txt", Some("top")),
        ("new.txt", Some("new")),
    ])
    .await;
}
