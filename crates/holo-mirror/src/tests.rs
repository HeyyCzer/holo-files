use std::{
    fs, io,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use holo_core::{HashAlgo, ProviderKind, RelPath, RemoteItemId};
use holo_local::{
    CallbackHandler, HydrateError, HydrationRequest, HydrationSink, LocalBackend, LocalEvent,
    LocalState, LocalTree, PinState, PlaceholderSpec, PlaceholderState,
};
use holo_state::{AccountRecord, ItemRecord, LocalFile, RootRecord, StateStore};

use crate::{MirrorBackend, init_root};

const ROOT_ID: &str = "r1";
const CLOUD_ROOT: &str = "cloud-root";

struct Setup {
    dir: tempfile::TempDir,
    root: PathBuf,
    store: Arc<StateStore>,
    backend: MirrorBackend,
    tree: Arc<dyn LocalTree>,
}

fn when(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000 + secs, 0).unwrap()
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("Sync");
    init_root(&root).unwrap();
    let store = Arc::new(StateStore::open_in_memory().unwrap());
    store
        .upsert_account(&AccountRecord {
            id: "acc".into(),
            provider: ProviderKind::GoogleDrive,
            remote_id: "u".into(),
            display_name: "U".into(),
            email: None,
            created_at: when(0),
        })
        .unwrap();
    store
        .insert_root(&RootRecord {
            id: ROOT_ID.into(),
            account_id: "acc".into(),
            local_path: root.to_str().unwrap().into(),
            remote_root_id: RemoteItemId::new(CLOUD_ROOT),
            remote_path: "/".into(),
            enabled: true,
            cursor: None,
            created_at: when(0),
        })
        .unwrap();
    let backend = MirrorBackend::new(&root, ROOT_ID, RemoteItemId::new(CLOUD_ROOT), store.clone());
    Setup {
        tree: backend.tree(),
        dir,
        root,
        store,
        backend,
    }
}

fn spec(id: &str, is_dir: bool) -> PlaceholderSpec {
    PlaceholderSpec {
        is_dir,
        size: 7,
        modified: when(100),
        identity: id.as_bytes().to_vec(),
    }
}

impl Setup {
    fn p(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// Record an item, whose id is `id`, under the folder with id `parent`.
    fn item(&self, id: &str, parent: &str, path: &str, is_dir: bool) {
        self.store
            .upsert_item(&ItemRecord {
                root_id: ROOT_ID.into(),
                remote_id: RemoteItemId::new(id),
                parent_id: Some(RemoteItemId::new(parent)),
                name: path.rsplit('/').next().unwrap().into(),
                rel_path: RelPath::from_normalized(path),
                is_dir,
                size: 7,
                modified: when(100),
                etag: None,
                ctag: None,
                hash: None,
                synced_at: when(0),
            })
            .unwrap();
    }

    /// A synced folder.
    fn folder(&self, id: &str, parent: &str, path: &str) {
        let p = self.p(path);
        self.tree
            .create_placeholder(
                p.parent().unwrap(),
                p.file_name().unwrap().to_str().unwrap(),
                &spec(id, true),
            )
            .unwrap();
        self.item(id, parent, path, true);
    }

    /// A synced file.
    fn file(&self, id: &str, path: &str, content: &str) {
        fs::write(self.p(path), content).unwrap();
        self.tree
            .mark_synced(&self.p(path), id.as_bytes(), None)
            .unwrap();
        self.item(id, CLOUD_ROOT, path, false);
    }

    /// A file still to be downloaded.
    fn expected(&self, id: &str, parent: &str, path: &str) {
        let p = self.p(path);
        self.tree
            .create_placeholder(
                p.parent().unwrap(),
                p.file_name().unwrap().to_str().unwrap(),
                &spec(id, false),
            )
            .unwrap();
        self.item(id, parent, path, false);
    }

    /// A newer cloud version of a synced file is out.
    fn outdate(&self, id: &str, path: &str) {
        assert!(
            self.tree
                .update_placeholder(&self.p(path), &spec(id, false), true)
                .unwrap()
        );
    }

    fn state(&self, path: &str) -> Option<LocalState> {
        self.tree.state(&self.p(path)).unwrap()
    }

    fn placeholder(&self, path: &str) -> Option<PlaceholderState> {
        self.state(path).expect("something there").placeholder
    }

    /// `(in_sync, partial, outdated, identity)`.
    fn flags(&self, path: &str) -> Option<(bool, bool, bool, String)> {
        self.placeholder(path).map(|p| {
            assert_eq!(p.pin, PinState::Pinned);
            let id = String::from_utf8(p.identity).unwrap();
            (p.in_sync, p.partial, p.outdated, id)
        })
    }

    fn row(&self, path: &str) -> LocalFile {
        self.store
            .local_files_by_path(ROOT_ID, &RelPath::from_normalized(path))
            .unwrap()[0]
            .1
    }

    fn staged(&self, content: &str) -> PathBuf {
        let p = self.tree.staging_file().unwrap();
        assert!(!p.exists());
        fs::write(&p, content).unwrap();
        p
    }

    fn commit(&self, id: &str, path: &str, content: &str) -> io::Result<()> {
        self.tree
            .commit_download(&self.staged(content), &self.p(path), &spec(id, false))
    }

    fn unmount(&self) {
        fs::rename(self.p(".holo"), self.dir.path().join("unmounted")).unwrap();
    }
}

fn some(
    in_sync: bool,
    partial: bool,
    outdated: bool,
    id: &str,
) -> Option<(bool, bool, bool, String)> {
    Some((in_sync, partial, outdated, id.into()))
}

#[track_caller]
fn read(p: impl AsRef<Path>) -> String {
    fs::read_to_string(p).unwrap()
}

fn kind<T: std::fmt::Debug>(r: io::Result<T>) -> io::ErrorKind {
    r.unwrap_err().kind()
}

// ------------------------------------------------------------------------ state

#[test]
fn synced_edited_and_unknown_files() {
    let s = setup();
    assert!(s.state("a.txt").is_none());
    s.file("A", "a.txt", "one");
    assert_eq!(s.flags("a.txt"), some(true, false, false, "A"));

    fs::write(s.p("a.txt"), "edited").unwrap();
    assert_eq!(s.flags("a.txt"), some(false, false, false, "A"));

    fs::write(s.p("new.txt"), "x").unwrap();
    assert_eq!(s.flags("new.txt"), None);
    assert_eq!(s.state("new.txt").unwrap().size, 1);

    fs::remove_file(s.p("a.txt")).unwrap();
    assert!(s.state("a.txt").is_none(), "honestly deleted");
}

#[test]
fn same_size_edit_is_noticed() {
    let s = setup();
    s.file("A", "a.txt", "one");
    let f = fs::File::options().write(true).open(s.p("a.txt")).unwrap();
    f.set_modified(when(5).into()).unwrap();
    assert_eq!(s.flags("a.txt"), some(false, false, false, "A"));
}

#[test]
fn an_edit_that_keeps_size_and_mtime_is_noticed() {
    let s = setup();
    s.file("A", "a.txt", "one");
    let mut item = s.store.item(ROOT_ID, &RemoteItemId::new("A")).unwrap();
    let item = item.as_mut().unwrap();
    item.hash = holo_core::hash::hash_file(&s.p("a.txt"), HashAlgo::Md5).unwrap();
    s.store.upsert_item(item).unwrap();
    let touch = |content: &str| {
        let mtime = fs::metadata(s.p("a.txt")).unwrap().modified().unwrap();
        fs::write(s.p("a.txt"), content).unwrap();
        let f = fs::File::options().write(true).open(s.p("a.txt")).unwrap();
        f.set_modified(mtime).unwrap();
    };

    // Not every change is an edit.
    fs::set_permissions(s.p("a.txt"), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(s.flags("a.txt"), some(true, false, false, "A"));
    touch("one");
    assert_eq!(s.flags("a.txt"), some(true, false, false, "A"));

    touch("two");
    assert_eq!(s.flags("a.txt"), some(false, false, false, "A"));
    // Nor is it forgotten.
    s.outdate("A", "a.txt");
    assert_eq!(s.flags("a.txt"), some(false, false, true, "A"));
    assert_eq!(
        kind(s.commit("A", "a.txt", "cloud")),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(read(s.p("a.txt")), "two");
}

#[test]
fn a_save_between_the_check_and_the_swap_survives() {
    let s = setup();
    for by_rename in [false, true] {
        fs::write(s.p("a.txt"), "synced").unwrap();
        let before = crate::disk::Stat::of(&s.p("a.txt")).unwrap();
        let staged = s.staged("cloud");
        if by_rename {
            fs::write(s.p("save"), "mine").unwrap();
            fs::rename(s.p("save"), s.p("a.txt")).unwrap();
        } else {
            fs::write(s.p("a.txt"), "mine").unwrap();
        }
        let r = crate::tree::replace(&staged, &s.p("a.txt"), &before);
        assert_eq!(kind(r), io::ErrorKind::AlreadyExists);
        assert_eq!(read(s.p("a.txt")), "mine");
        assert_eq!(read(&staged), "cloud");

        let before = crate::disk::Stat::of(&s.p("a.txt")).unwrap();
        crate::tree::replace(&staged, &s.p("a.txt"), &before).unwrap();
        assert_eq!(read(s.p("a.txt")), "cloud");
        assert!(!staged.exists());
    }
}

#[test]
fn newer_cloud_version_pending() {
    let s = setup();
    s.file("A", "a.txt", "one");
    s.outdate("A", "a.txt");
    assert_eq!(s.flags("a.txt"), some(true, true, false, "A"));
    assert_eq!(s.tree.hash(&s.p("a.txt"), HashAlgo::Md5).unwrap(), None);

    fs::write(s.p("a.txt"), "edited").unwrap();
    assert_eq!(s.flags("a.txt"), some(false, false, true, "A"));
    assert!(s.tree.hash(&s.p("a.txt"), HashAlgo::Md5).unwrap().is_some());

    // Deleted: the newer version is still to come.
    fs::remove_file(s.p("a.txt")).unwrap();
    assert_eq!(s.flags("a.txt"), some(true, true, false, "A"));
}

#[test]
fn expected_file_is_virtual_until_downloaded() {
    let s = setup();
    s.expected("A", CLOUD_ROOT, "a.txt");
    assert!(!s.p("a.txt").exists());
    let st = s.state("a.txt").unwrap();
    assert_eq!((st.is_dir, st.size, st.modified), (false, 7, when(100)));
    assert_eq!(s.flags("a.txt"), some(true, true, false, "A"));
    assert_eq!(s.tree.read_text(&s.p("a.txt")).unwrap(), None);
    assert_eq!(s.tree.hash(&s.p("a.txt"), HashAlgo::Md5).unwrap(), None);

    // The user creates a file there first, even an empty one from 1970.
    fs::write(s.p("a.txt"), "").unwrap();
    let f = fs::File::options().write(true).open(s.p("a.txt")).unwrap();
    f.set_modified(std::time::UNIX_EPOCH).unwrap();
    assert_eq!(s.flags("a.txt"), some(false, false, true, ""));
}

#[test]
fn expected_file_goes_with_its_folder() {
    let s = setup();
    s.folder("D", CLOUD_ROOT, "d");
    s.expected("A", "D", "d/a.txt");
    assert!(s.state("d/a.txt").is_some());
    fs::remove_dir(s.p("d")).unwrap();
    assert!(s.state("d/a.txt").is_none());
    // Also when a file takes the folder's place.
    fs::write(s.p("d"), "x").unwrap();
    assert!(s.state("d/a.txt").is_none());
    assert_eq!(s.flags("d"), None, "a file is never the folder item");
}

#[test]
fn folders_are_recognized_wherever_they_are() {
    let s = setup();
    s.folder("D", CLOUD_ROOT, "d");
    assert_eq!(s.flags("d"), some(true, false, false, "D"));
    fs::write(s.p("d/x"), "x").unwrap();
    assert_eq!(s.flags("d"), some(true, false, false, "D"));

    fs::create_dir(s.p("other")).unwrap();
    assert_eq!(s.flags("other"), None);

    fs::rename(s.p("d"), s.p("moved")).unwrap();
    assert_eq!(s.flags("moved"), some(true, false, false, "D"));
    fs::rename(s.p("other"), s.p("d")).unwrap();
    assert_eq!(s.flags("moved"), some(true, false, false, "D"));
    // Without creation times there is only the path to go by.
    if fs::metadata(s.p("d")).unwrap().created().is_ok() {
        assert_eq!(s.flags("d"), None, "another folder in its place");
    }
}

#[test]
fn moved_files_and_folders_keep_their_identity() {
    let s = setup();
    s.folder("D", CLOUD_ROOT, "d");
    s.file("A", "d/a.txt", "one");
    s.file("B", "b.txt", "two");

    fs::rename(s.p("d"), s.p("e")).unwrap();
    assert!(s.state("d").is_none());
    assert!(s.state("d/a.txt").is_none());
    assert_eq!(s.flags("e"), some(true, false, false, "D"));
    assert_eq!(s.flags("e/a.txt"), some(true, false, false, "A"));

    // Moved, edited, and another file put in its old place.
    fs::rename(s.p("b.txt"), s.p("e/c.txt")).unwrap();
    fs::write(s.p("e/c.txt"), "two and more").unwrap();
    fs::write(s.p("b.txt"), "unrelated").unwrap();
    assert_eq!(s.flags("e/c.txt"), some(false, false, false, "B"));
    assert_eq!(s.flags("b.txt"), None);
}

#[test]
fn swapped_files_swap_identities() {
    let s = setup();
    s.file("A", "a", "one");
    s.file("B", "b", "two");
    fs::rename(s.p("a"), s.p("t")).unwrap();
    fs::rename(s.p("b"), s.p("a")).unwrap();
    fs::rename(s.p("t"), s.p("b")).unwrap();
    assert_eq!(s.flags("a"), some(true, false, false, "B"));
    assert_eq!(s.flags("b"), some(true, false, false, "A"));
}

#[test]
fn reused_inode_is_a_different_file() {
    let s = setup();
    s.file("A", "a.txt", "one");
    let mut row = s.row("a.txt");
    fs::rename(s.p("a.txt"), s.p("new.txt")).unwrap();
    assert_eq!(s.flags("new.txt"), some(true, false, false, "A"));

    // As if a.txt had been deleted and new.txt had got its inode.
    let id = RemoteItemId::new("A");
    let birth = row.birth_ns;
    row.birth_ns = Some(12345);
    s.store.set_local_file(ROOT_ID, &id, &row).unwrap();
    if birth.is_some() {
        assert_eq!(s.flags("new.txt"), None);
    }

    // Without a birth time, size and mtime decide.
    row.birth_ns = None;
    s.store.set_local_file(ROOT_ID, &id, &row).unwrap();
    assert_eq!(s.flags("new.txt"), some(true, false, false, "A"));
    row.size += 1;
    s.store.set_local_file(ROOT_ID, &id, &row).unwrap();
    assert_eq!(s.flags("new.txt"), None);
}

#[test]
fn unstable_inodes_fall_back_to_the_path() {
    let s = setup();
    s.file("A", "a.txt", "one");
    let mut row = s.row("a.txt");
    row.file_id = Some(1);
    let id = RemoteItemId::new("A");
    s.store.set_local_file(ROOT_ID, &id, &row).unwrap();
    assert_eq!(s.flags("a.txt"), some(true, false, false, "A"));
    row.mtime_ns += 1;
    s.store.set_local_file(ROOT_ID, &id, &row).unwrap();
    assert_eq!(s.flags("a.txt"), None);
}

#[test]
fn hard_link_is_a_file_of_its_own() {
    let s = setup();
    s.file("A", "a.txt", "one");
    fs::hard_link(s.p("a.txt"), s.p("b.txt")).unwrap();
    assert_eq!(s.flags("a.txt"), some(true, false, false, "A"));
    assert_eq!(s.flags("b.txt"), None);
    // Both synced: each its own item.
    s.file("B", "b.txt", "one");
    s.tree.mark_synced(&s.p("a.txt"), b"A", None).unwrap();
    assert_eq!(s.flags("a.txt"), some(true, false, false, "A"));
    assert_eq!(s.flags("b.txt"), some(true, false, false, "B"));
}

#[test]
fn atomic_save_is_an_unknown_file_at_a_known_path() {
    let s = setup();
    s.file("A", "a.txt", "one");
    fs::write(s.p("a.txt~"), "saved").unwrap();
    fs::rename(s.p("a.txt~"), s.p("a.txt")).unwrap();
    assert_eq!(s.flags("a.txt"), None);

    // With a newer cloud version on its way, both must be kept.
    s.file("B", "b.txt", "one");
    s.outdate("B", "b.txt");
    fs::write(s.p("b.txt~"), "saved").unwrap();
    fs::rename(s.p("b.txt~"), s.p("b.txt")).unwrap();
    assert_eq!(s.flags("b.txt"), some(false, false, true, ""));
}

#[test]
fn case_follows_the_filesystem() {
    let s = setup();
    s.file("A", "a.txt", "one");
    fs::rename(s.p("a.txt"), s.p("A.txt")).unwrap();
    assert_eq!(s.flags("A.txt"), some(true, false, false, "A"));
    if s.tree.case_sensitive() {
        assert!(s.state("a.txt").is_none());
        fs::write(s.p("a.txt"), "other").unwrap();
        s.expected("B", CLOUD_ROOT, "b.txt");
        assert!(s.state("B.txt").is_none());
    } else {
        assert_eq!(s.flags("a.txt"), some(true, false, false, "A"));
        s.expected("B", CLOUD_ROOT, "b.txt");
        assert_eq!(s.flags("B.txt"), some(true, true, false, "B"));
        assert_eq!(
            kind(s.tree.state(&s.p(".HOLO"))),
            io::ErrorKind::Unsupported
        );
    }
}

#[test]
#[cfg(target_os = "macos")]
fn accents_may_be_encoded_either_way() {
    let s = setup();
    s.file("A", "caf\u{e9}", "one");
    assert_eq!(s.flags("cafe\u{301}"), some(true, false, false, "A"));
}

#[test]
fn links_and_pipes_are_errors_not_deletions() {
    let s = setup();
    s.file("A", "a.txt", "one");
    s.folder("D", CLOUD_ROOT, "d");
    s.file("B", "d/b.txt", "two");
    symlink(s.p("a.txt"), s.p("link")).unwrap();
    symlink("nowhere", s.p("dangling")).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(s.p("pipe"))
        .status();
    assert!(made.unwrap().success());
    for name in ["link", "dangling", "pipe"] {
        assert_eq!(kind(s.tree.state(&s.p(name))), io::ErrorKind::Unsupported);
    }
    let mut names = s.tree.read_dir(&s.root).unwrap();
    names.sort();
    assert_eq!(names, ["a.txt", "d"]);

    // A folder replaced by a link: nothing below it is known, there or not.
    fs::rename(s.p("d"), s.dir.path().join("moved-out")).unwrap();
    symlink(s.dir.path().join("moved-out"), s.p("d")).unwrap();
    assert_eq!(
        kind(s.tree.state(&s.p("d/b.txt"))),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        kind(s.tree.state(&s.p("d/gone"))),
        io::ErrorKind::Unsupported
    );
    assert!(s.tree.remove_file(&s.p("d/b.txt")).is_err());
    assert!(s.dir.path().join("moved-out/b.txt").exists());
}

#[test]
fn the_root_itself() {
    let s = setup();
    let st = s.tree.state(&s.root).unwrap().unwrap();
    assert!(st.is_dir && !st.needs_upload());
    assert!(!s.tree.on_demand());
    assert_eq!(
        kind(s.tree.state(s.dir.path())),
        io::ErrorKind::InvalidInput
    );
    assert!(s.tree.remove_dir(&s.root).is_err());
    assert!(s.tree.trash(&s.root, &s.dir.path().join("t")).is_err());
}

#[test]
fn without_the_marker_nothing_passes_for_deleted() {
    let s = setup();
    s.file("A", "a.txt", "one");
    s.expected("B", CLOUD_ROOT, "b.txt");
    fs::write(s.p("local"), "x").unwrap();
    let staged = s.staged("new");
    let kept = s.dir.path().join("staged");
    fs::rename(staged, &kept).unwrap();
    s.unmount();
    fs::remove_file(s.p("a.txt")).unwrap();

    let err = s.tree.state(&s.p("a.txt")).unwrap_err();
    assert!(err.to_string().contains("mkdir -p"), "{err}");
    assert_ne!(err.kind(), io::ErrorKind::NotFound);
    let t = &s.tree;
    let trash = s.dir.path().join("trash");
    assert!(t.state(&s.root).is_err());
    assert!(t.state(&s.p("b.txt")).is_err());
    assert!(t.state(&s.p("never/was")).is_err());
    assert!(t.read_text(&s.p("a.txt")).is_err());
    assert!(t.read_dir(&s.root).is_err());
    assert!(t.usn(&s.p("a.txt")).is_err());
    assert!(t.detach(&s.p("a.txt")).is_err());
    assert!(t.staging_file().is_err());
    assert!(
        t.commit_download(&kept, &s.p("b.txt"), &spec("B", false))
            .is_err()
    );
    assert!(
        t.create_placeholder(&s.root, "c", &spec("C", true))
            .is_err()
    );
    assert!(
        t.create_placeholder(&s.root, "c", &spec("C", false))
            .is_err()
    );
    assert!(t.rename(&s.p("local"), &s.p("z")).is_err());
    assert!(t.rename(&s.p("b.txt"), &s.p("z")).is_err());
    assert!(t.remove_file(&s.p("local")).is_err());
    assert!(t.remove_file(&s.p("a.txt")).is_err());
    assert!(t.trash(&s.p("local"), &trash).is_err());
    assert!(s.backend.connect(Arc::new(Events::default()), 0).is_err());
    assert!(s.p("local").exists() && kept.exists());

    // Nor when the root is gone altogether.
    fs::remove_dir_all(&s.root).unwrap();
    assert!(t.state(&s.root).is_err());
    assert!(t.state(&s.p("a.txt")).is_err());

    init_root(&s.root).unwrap();
    assert!(s.state("a.txt").is_none());
}

// ------------------------------------------------------------------- operations

#[test]
fn control_folder_is_invisible() {
    let s = setup();
    assert!(s.tree.read_dir(&s.root).unwrap().is_empty());
    assert!(s.tree.state(&s.p(".holo")).is_err());
    assert!(s.tree.state(&s.p(".holo/root")).is_err());
    assert!(s.tree.remove_file(&s.p(".holo/root")).is_err());
    assert!(
        s.tree
            .create_placeholder(&s.root, ".holo", &spec("X", true))
            .is_err()
    );
    // Only at the top.
    s.folder("D", CLOUD_ROOT, "d");
    s.folder("E", "D", "d/.holo");
    assert_eq!(s.tree.read_dir(&s.p("d")).unwrap(), [".holo"]);
    // Setting up again keeps what is there.
    fs::write(s.p(".holo/root"), "mine").unwrap();
    init_root(&s.root).unwrap();
    assert_eq!(read(s.p(".holo/root")), "mine");
}

#[test]
fn create_placeholder_never_replaces() {
    let s = setup();
    fs::write(s.p("a"), "x").unwrap();
    fs::create_dir(s.p("d")).unwrap();
    for name in ["a", "d"] {
        for dir in [true, false] {
            let r = s.tree.create_placeholder(&s.root, name, &spec("X", dir));
            assert_eq!(kind(r), io::ErrorKind::AlreadyExists);
        }
    }
    let r = s
        .tree
        .create_placeholder(&s.p("no/such"), "x", &spec("X", false));
    assert_eq!(kind(r), io::ErrorKind::NotFound);
    let r = s
        .tree
        .create_placeholder(&s.root, "../x", &spec("X", false));
    assert_eq!(kind(r), io::ErrorKind::InvalidInput);
}

#[test]
fn update_placeholder_only_touches_the_right_item() {
    let s = setup();
    s.file("A", "a.txt", "one");
    let t = &s.tree;
    assert!(
        !t.update_placeholder(&s.p("a.txt"), &spec("A", false), false)
            .unwrap()
    );
    assert_eq!(s.flags("a.txt"), some(true, false, false, "A"));
    assert!(
        t.update_placeholder(&s.p("a.txt"), &spec("B", false), true)
            .is_err()
    );
    fs::write(s.p("new"), "x").unwrap();
    assert!(
        t.update_placeholder(&s.p("new"), &spec("A", false), true)
            .is_err()
    );
    s.expected("C", CLOUD_ROOT, "c");
    assert!(
        t.update_placeholder(&s.p("c"), &spec("C", false), true)
            .unwrap()
    );
    assert_eq!(s.flags("c"), some(true, true, false, "C"));
}

#[test]
fn mark_synced_refuses_a_file_that_changed() {
    let s = setup();
    let p = s.p("a.txt");
    fs::write(&p, "one").unwrap();
    s.item("A", CLOUD_ROOT, "a.txt", false);
    let usn = s.tree.usn(&p).unwrap();
    read(&p);
    assert_eq!(s.tree.usn(&p).unwrap(), usn, "reading isn't a change");

    // Same size and mtime put back: only ctime gives it away.
    let mtime = fs::metadata(&p).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(15));
    fs::write(&p, "two").unwrap();
    let f = fs::File::options().write(true).open(&p).unwrap();
    f.set_modified(mtime).unwrap();
    assert!(s.tree.mark_synced(&p, b"A", usn).is_err());
    assert_eq!(s.flags("a.txt"), None);

    s.tree
        .mark_synced(&p, b"A", s.tree.usn(&p).unwrap())
        .unwrap();
    assert_eq!(s.flags("a.txt"), some(true, false, false, "A"));
    assert_eq!(
        kind(s.tree.mark_synced(&s.p("gone"), b"A", None)),
        io::ErrorKind::NotFound
    );
    assert!(s.tree.mark_synced(&p, b"", None).is_err());
}

#[test]
fn detach_makes_a_new_file() {
    let s = setup();
    s.file("A", "a.txt", "one");
    s.tree.detach(&s.p("a.txt")).unwrap();
    assert_eq!(s.flags("a.txt"), None);
    s.tree.detach(&s.p("a.txt")).unwrap();
    s.tree.detach(&s.p("missing")).unwrap();

    // Moved aside, as in a conflict: the item is free to come back at its path.
    s.file("B", "b.txt", "one");
    s.tree
        .rename(&s.p("b.txt"), &s.p("b (conflict).txt"))
        .unwrap();
    s.tree.detach(&s.p("b (conflict).txt")).unwrap();
    assert_eq!(s.flags("b (conflict).txt"), None);
    assert!(s.state("b.txt").is_none());
}

#[test]
fn detach_keeps_expected_downloads() {
    let s = setup();
    s.expected("A", CLOUD_ROOT, "a.txt");
    s.tree.detach(&s.p("a.txt")).unwrap();
    assert_eq!(s.flags("a.txt"), some(true, true, false, "A"));
    fs::write(s.p("a.txt"), "mine").unwrap();
    s.tree.detach(&s.p("a.txt")).unwrap();
    assert_eq!(s.flags("a.txt"), some(false, false, true, ""));

    // An old version that was moved away while the newer one is on its way.
    s.file("B", "b.txt", "old");
    s.outdate("B", "b.txt");
    fs::rename(s.p("b.txt"), s.p("c.txt")).unwrap();
    assert_eq!(s.flags("c.txt"), some(true, true, false, "B"));
    s.tree.detach(&s.p("c.txt")).unwrap();
    assert_eq!(s.flags("c.txt"), None);
    assert_eq!(s.flags("b.txt"), some(true, true, false, "B"));
}

#[test]
fn rename_never_overwrites() {
    let s = setup();
    s.file("A", "a.txt", "one");
    fs::write(s.p("b.txt"), "two").unwrap();
    fs::create_dir(s.p("d")).unwrap();
    fs::create_dir(s.p("empty")).unwrap();
    let t = &s.tree;
    for (from, to) in [("a.txt", "b.txt"), ("a.txt", "d"), ("d", "empty")] {
        assert_eq!(
            kind(t.rename(&s.p(from), &s.p(to))),
            io::ErrorKind::AlreadyExists
        );
    }
    fs::hard_link(s.p("a.txt"), s.p("hard")).unwrap();
    assert_eq!(
        kind(t.rename(&s.p("a.txt"), &s.p("hard"))),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(read(s.p("b.txt")), "two");
    assert_eq!(
        kind(t.rename(&s.p("gone"), &s.p("x"))),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        kind(t.rename(&s.p("a.txt"), &s.p("no/x"))),
        io::ErrorKind::NotFound
    );
    t.rename(&s.p("a.txt"), &s.p("d/a.txt")).unwrap();
    assert_eq!(s.flags("d/a.txt"), some(true, false, false, "A"));
}

#[test]
fn rename_can_change_only_the_case() {
    let s = setup();
    s.file("A", "a.txt", "one");
    s.folder("D", CLOUD_ROOT, "d");
    s.tree.rename(&s.p("a.txt"), &s.p("A.TXT")).unwrap();
    s.tree.rename(&s.p("d"), &s.p("D")).unwrap();
    let mut names = s.tree.read_dir(&s.root).unwrap();
    names.sort();
    assert_eq!(names, ["A.TXT", "D"]);
}

#[test]
fn virtual_files_take_part_in_operations() {
    let s = setup();
    s.expected("A", CLOUD_ROOT, "a.txt");
    let a = s.p("a.txt");
    s.tree.rename(&a, &s.p("b.txt")).unwrap();
    s.tree.remove_file(&a).unwrap();
    s.tree.trash(&a, &s.dir.path().join("trash")).unwrap();
    assert!(!a.exists() && !s.p("b.txt").exists());
}

#[test]
fn read_dir_lists_expected_files() {
    let s = setup();
    s.folder("D", CLOUD_ROOT, "d");
    s.expected("A", "D", "d/a.txt");
    s.expected("B", "D", "d/b.txt");
    s.expected("C", CLOUD_ROOT, "c.txt");
    fs::write(s.p("d/a.txt"), "mine").unwrap();
    fs::write(s.p("d/z"), "z").unwrap();
    let ls = |p: &str| {
        let mut v = s.tree.read_dir(&s.p(p)).unwrap();
        v.sort();
        v
    };
    assert_eq!(ls("d"), ["a.txt", "b.txt", "z"]);
    assert_eq!(ls(""), ["c.txt", "d"]);
    assert_eq!(kind(s.tree.read_dir(&s.p("no"))), io::ErrorKind::NotFound);
}

#[test]
fn folder_with_only_system_junk_is_empty() {
    let s = setup();
    fs::create_dir(s.p("d")).unwrap();
    fs::write(s.p("d/.DS_Store"), "x").unwrap();
    fs::write(s.p("d/._a"), "x").unwrap();
    fs::write(s.p("d/real"), "x").unwrap();
    assert_eq!(
        kind(s.tree.remove_dir(&s.p("d"))),
        io::ErrorKind::DirectoryNotEmpty
    );
    assert_eq!(
        fs::read_dir(s.p("d")).unwrap().count(),
        3,
        "nothing removed"
    );
    fs::remove_file(s.p("d/real")).unwrap();
    s.tree.remove_dir(&s.p("d")).unwrap();
    assert!(!s.p("d").exists());
    s.tree.remove_dir(&s.p("d")).unwrap();
}

#[test]
fn rename_without_kernel_support_never_overwrites() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, d, e) = (
        dir.path().join("a"),
        dir.path().join("b"),
        dir.path().join("d"),
        dir.path().join("e"),
    );
    fs::write(&a, "a").unwrap();
    fs::write(&b, "b").unwrap();
    fs::create_dir(&d).unwrap();
    fs::create_dir(&e).unwrap();
    let rename = crate::disk::rename_noreplace_fallback;
    assert_eq!(kind(rename(&a, &b)), io::ErrorKind::AlreadyExists);
    assert_eq!(kind(rename(&d, &e)), io::ErrorKind::AlreadyExists);
    assert_eq!((read(&a), read(&b)), ("a".into(), "b".into()));
    rename(&a, &e.join("a")).unwrap();
    rename(&d, &e.join("d")).unwrap();
    assert!(!a.exists() && !d.exists() && e.join("d").is_dir());
    assert_eq!(read(e.join("a")), "a");
}

#[test]
fn trash_keeps_every_version() {
    let s = setup();
    let trash = s.dir.path().join("trash");
    let long = format!("{}.txt", "x".repeat(250));
    for i in 0..5 {
        fs::write(s.p("a.txt"), i.to_string()).unwrap();
        s.tree.trash(&s.p("a.txt"), &trash).unwrap();
        assert!(!s.p("a.txt").exists());
    }
    fs::write(s.p(&long), "long").unwrap();
    s.tree.trash(&s.p(&long), &trash).unwrap();
    fs::create_dir(s.p("d")).unwrap();
    fs::write(s.p("d/x"), "in dir").unwrap();
    s.tree.trash(&s.p("d"), &trash).unwrap();
    let mut kept: Vec<_> = fs::read_dir(&trash)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .map(read)
        .collect();
    kept.sort();
    assert_eq!(kept, ["0", "1", "2", "3", "4", "long"]);
}

#[test]
fn moving_by_copy_is_complete_before_it_deletes() {
    use crate::disk::move_by_copy;
    let dir = tempfile::tempdir().unwrap();
    let (src, tmp, dst) = (
        dir.path().join("src"),
        dir.path().join("tmp"),
        dir.path().join("dst"),
    );
    let fill = || {
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/f"), "content").unwrap();
        fs::set_permissions(src.join("sub/f"), fs::Permissions::from_mode(0o750)).unwrap();
        let f = fs::File::open(src.join("sub/f")).unwrap();
        f.set_modified(when(3).into()).unwrap();
        let _ = symlink("nowhere", src.join("link"));
    };

    // Failing to place the copy leaves the source alone.
    fill();
    let r = move_by_copy(&src, &tmp, |_| Err(io::Error::other("no")));
    assert!(r.is_err() && !tmp.exists());
    assert_eq!(read(src.join("sub/f")), "content");

    // So does a file that changes, or appears, after it was copied.
    let r = move_by_copy(&src, &tmp, |t| {
        fs::write(src.join("sub/late"), "late").unwrap();
        fs::rename(t, &dst)
    });
    assert!(r.is_err());
    assert_eq!(read(src.join("sub/late")), "late");
    fs::remove_dir_all(&dst).unwrap();

    fill();
    move_by_copy(&src, &tmp, |t| fs::rename(t, &dst)).unwrap();
    assert!(!src.exists());
    assert_eq!(read(dst.join("sub/f")), "content");
    let md = fs::metadata(dst.join("sub/f")).unwrap();
    assert_eq!(
        (md.mode() & 0o777, md.mtime()),
        (0o750, when(3).timestamp())
    );
    assert_eq!(
        fs::read_link(dst.join("link")).unwrap(),
        Path::new("nowhere")
    );
}

/// Real cross-device case, where the machine has a second filesystem at hand.
#[test]
#[cfg(target_os = "linux")]
fn trash_on_another_filesystem() {
    let s = setup();
    let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    if fs::metadata(other.path()).unwrap().dev() == fs::metadata(&s.root).unwrap().dev() {
        return;
    }
    fs::create_dir(s.p("d")).unwrap();
    fs::write(s.p("d/x"), "x").unwrap();
    fs::write(s.p("f"), "f").unwrap();
    s.tree.trash(&s.p("d"), other.path()).unwrap();
    s.tree.trash(&s.p("f"), other.path()).unwrap();
    assert!(!s.p("d").exists() && !s.p("f").exists());
    let names: Vec<_> = fs::read_dir(other.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.iter().all(|n| !n.ends_with(".holo-tmp")), "{names:?}");
}

#[test]
fn unsupported_and_trivial_operations() {
    let s = setup();
    s.file("A", "a.txt", "one");
    let p = s.p("a.txt");
    for r in [
        s.tree.set_pin(&p, PinState::Unpinned),
        s.tree.hydrate(&p),
        s.tree.dehydrate(&p),
    ] {
        assert_eq!(kind(r), io::ErrorKind::Unsupported);
    }
    assert!(!s.tree.in_use(&p).unwrap());
    assert_eq!(s.tree.read_text(&p).unwrap().as_deref(), Some("one"));
    assert_eq!(s.tree.read_text(&s.p("no")).unwrap(), None);
    assert!(s.tree.hash(&p, HashAlgo::Md5).unwrap().is_some());
}

// -------------------------------------------------------------- commit_download

#[test]
fn download_of_a_new_file() {
    let s = setup();
    s.expected("A", CLOUD_ROOT, "a.txt");
    let staged = s.staged("content");
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o600)).unwrap();
    s.tree
        .commit_download(&staged, &s.p("a.txt"), &spec("A", false))
        .unwrap();
    assert!(!staged.exists());
    assert_eq!(read(s.p("a.txt")), "content");
    assert_eq!(s.flags("a.txt"), some(true, false, false, "A"));
    assert_eq!(s.state("a.txt").unwrap().modified, when(100));
    fs::write(s.p("ordinary"), "").unwrap();
    let mode = |p: &str| fs::metadata(s.p(p)).unwrap().mode();
    assert_eq!(mode("a.txt"), mode("ordinary"));
    assert_eq!(
        fs::read_dir(s.p(".holo/tmp")).unwrap().count(),
        0,
        "no leftovers"
    );

    // Still recognized after a move.
    fs::rename(s.p("a.txt"), s.p("b.txt")).unwrap();
    assert_eq!(s.flags("b.txt"), some(true, false, false, "A"));
}

#[test]
fn download_of_a_newer_version_keeps_the_mode() {
    let s = setup();
    s.file("A", "run.sh", "old");
    for (mode, content) in [(0o755, "new"), (0o500, "newer")] {
        fs::set_permissions(s.p("run.sh"), fs::Permissions::from_mode(mode)).unwrap();
        s.outdate("A", "run.sh");
        s.commit("A", "run.sh", content).unwrap();
        assert_eq!(read(s.p("run.sh")), content);
        assert_eq!(fs::metadata(s.p("run.sh")).unwrap().mode() & 0o777, mode);
        assert_eq!(s.flags("run.sh"), some(true, false, false, "A"));
    }
}

#[test]
fn download_never_replaces_local_work() {
    let s = setup();
    let refused = |id: &str, path: &str, kept: &str| {
        let staged = s.staged("cloud");
        let r = s
            .tree
            .commit_download(&staged, &s.p(path), &spec(id, false));
        assert_eq!(kind(r), io::ErrorKind::AlreadyExists, "{path}");
        assert_eq!(read(s.p(path)), kept);
        assert_eq!(read(&staged), "cloud");
    };
    // Created where a download was expected.
    s.expected("A", CLOUD_ROOT, "a.txt");
    fs::write(s.p("a.txt"), "mine").unwrap();
    refused("A", "a.txt", "mine");
    // Edited in place while the newer version was being downloaded.
    s.file("B", "b.txt", "old");
    s.outdate("B", "b.txt");
    fs::write(s.p("b.txt"), "edited").unwrap();
    refused("B", "b.txt", "edited");
    assert_eq!(s.flags("b.txt"), some(false, false, true, "B"));
    // Replaced by an editor.
    s.file("C", "c.txt", "old");
    s.outdate("C", "c.txt");
    fs::write(s.p("c~"), "saved").unwrap();
    fs::rename(s.p("c~"), s.p("c.txt")).unwrap();
    refused("C", "c.txt", "saved");
    // Another synced file was moved there.
    s.file("E", "e.txt", "other");
    s.expected("D", CLOUD_ROOT, "d.txt");
    fs::rename(s.p("e.txt"), s.p("d.txt")).unwrap();
    refused("D", "d.txt", "other");
    assert_eq!(s.flags("d.txt"), some(true, false, false, "E"));
    // A folder.
    s.expected("F", CLOUD_ROOT, "f");
    fs::create_dir(s.p("f")).unwrap();
    assert_eq!(kind(s.commit("F", "f", "x")), io::ErrorKind::AlreadyExists);
}

#[test]
fn download_without_its_folder() {
    let s = setup();
    s.folder("D", CLOUD_ROOT, "d");
    s.expected("A", "D", "d/a.txt");
    fs::remove_dir(s.p("d")).unwrap();
    assert_eq!(kind(s.commit("A", "d/a.txt", "x")), io::ErrorKind::NotFound);
    assert!(!s.p("d").exists());
}

/// Edits, saves and reads race with commits: no local content may ever be lost, and a
/// finished download may never look deleted or foreign.
#[test]
fn commits_racing_with_edits_and_scans() {
    let s = setup();
    for i in 0..30 {
        let (id, name) = (format!("I{i}"), format!("f{i}"));
        s.expected(&id, CLOUD_ROOT, &name);
        let staged = s.staged("cloud");
        let scan = i % 2 == 0;
        std::thread::scope(|t| {
            let other = t.spawn(|| {
                if scan {
                    for _ in 0..50 {
                        let ph = s.placeholder(&name).unwrap();
                        assert!(ph.in_sync && ph.identity == id.as_bytes(), "{ph:?}");
                    }
                    None
                } else {
                    // `create_new`: what an app creating the file would do.
                    let made = fs::File::create_new(s.p(&name));
                    Some(made.map(|mut f| io::Write::write_all(&mut f, b"mine").unwrap()))
                }
            });
            let committed = s
                .tree
                .commit_download(&staged, &s.p(&name), &spec(&id, false));
            match other.join().unwrap() {
                None => committed.unwrap(),
                Some(Ok(())) => {
                    assert_eq!(kind(committed), io::ErrorKind::AlreadyExists);
                    assert_eq!(read(s.p(&name)), "mine");
                }
                Some(Err(_)) => {
                    committed.unwrap();
                    assert_eq!(read(s.p(&name)), "cloud");
                }
            }
        });
    }
}

/// A filesystem mounted inside the root (needs a privileged container to set up).
#[test]
#[cfg(target_os = "linux")]
fn download_into_another_filesystem() {
    let s = setup();
    s.folder("D", CLOUD_ROOT, "d");
    let mounted = std::process::Command::new("mount")
        .args(["-t", "tmpfs", "tmpfs"])
        .arg(s.p("d"))
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !mounted {
        eprintln!("skipped: can't mount");
        return;
    }
    s.expected("A", "D", "d/a.txt");
    let run = || {
        s.commit("A", "d/a.txt", "one")?;
        assert_eq!(s.flags("d/a.txt"), some(true, false, false, "A"));
        s.outdate("A", "d/a.txt");
        s.commit("A", "d/a.txt", "two")?;
        assert_eq!(s.flags("d/a.txt"), some(true, false, false, "A"));
        fs::write(s.p("d/a.txt"), "edited")?;
        s.commit("A", "d/a.txt", "three")
    };
    let r = run();
    let names = s.tree.read_dir(&s.p("d"));
    let content = fs::read_to_string(s.p("d/a.txt"));
    let _ = std::process::Command::new("umount").arg(s.p("d")).status();
    assert_eq!(kind(r), io::ErrorKind::AlreadyExists);
    assert_eq!(content.unwrap(), "edited");
    assert_eq!(names.unwrap(), ["a.txt"]);
}

// ------------------------------------------------------------------------ events

#[derive(Default)]
struct Events(Mutex<Vec<LocalEvent>>);

impl CallbackHandler for Events {
    fn hydrate(&self, _: HydrationRequest, _: &mut dyn HydrationSink) -> Result<(), HydrateError> {
        unreachable!()
    }
    fn notify(&self, event: LocalEvent) {
        self.0.lock().unwrap().push(event);
    }
}

#[test]
fn reconnecting_leaves_running_downloads_alone() {
    let s = setup();
    let leftover = s.staged("of an earlier run");
    let events = Arc::new(Events::default());
    let first = s.backend.connect(events.clone(), 0).unwrap();
    assert!(!leftover.exists());
    let running = s.staged("half a down");
    drop(first);
    let _second = s.backend.connect(events, 0).unwrap();
    assert!(running.exists());
}

impl Events {
    fn wait(&self, what: &str, mut hit: impl FnMut(&LocalEvent) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if self.0.lock().unwrap().iter().any(&mut hit) {
                self.0.lock().unwrap().clear();
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{what}: only got {:?}",
                self.0.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_changed(&self, path: &Path) {
        self.wait(
            &path.display().to_string(),
            |e| matches!(e, LocalEvent::Changed(p) if p.iter().any(|p| p == path)),
        );
    }
}

#[test]
fn watcher_reports_changes_under_the_configured_path() {
    let s = setup();
    // Reached through a link, on top of macOS's own /var -> /private/var.
    let link = s.dir.path().join("link");
    symlink(&s.root, &link).unwrap();
    let backend = MirrorBackend::new(
        &link,
        ROOT_ID,
        RemoteItemId::new(CLOUD_ROOT),
        s.store.clone(),
    );
    let leftover = s.staged("half");
    let ev = Arc::new(Events::default());
    let connection = backend.connect(ev.clone(), 0).unwrap();
    assert!(!leftover.exists());

    fs::write(link.join("a"), "x").unwrap();
    ev.wait_changed(&link.join("a"));
    fs::write(link.join("a"), "changed").unwrap();
    ev.wait_changed(&link.join("a"));
    fs::rename(link.join("a"), link.join("b")).unwrap();
    ev.wait_changed(&link.join("b"));
    fs::remove_file(link.join("b")).unwrap();
    ev.wait_changed(&link.join("b"));

    fs::create_dir(link.join("d")).unwrap();
    ev.wait_changed(&link.join("d"));
    // Folders created and renamed while watching are watched too, under their new name.
    fs::rename(link.join("d"), link.join("e")).unwrap();
    ev.wait_changed(&link.join("e"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let nested =
        |e: &LocalEvent| matches!(e, LocalEvent::Changed(p) if p.contains(&link.join("e/x")));
    while !ev.0.lock().unwrap().iter().any(nested) {
        assert!(Instant::now() < deadline);
        // The watch on a renamed folder is set up shortly after its event.
        fs::write(link.join("e/x"), "x").unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }

    drop(connection);
    ev.0.lock().unwrap().clear();
    fs::write(link.join("after"), "x").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(ev.0.lock().unwrap().is_empty());
}

#[test]
fn watcher_ignores_our_own_files() {
    let s = setup();
    let ev = Arc::new(Events::default());
    let _connection = s.backend.connect(ev.clone(), 0).unwrap();
    s.staged("x");
    fs::write(s.p(".x.holo-tmp"), "x").unwrap();
    fs::write(s.p("last"), "x").unwrap();
    let seen = Mutex::new(Vec::new());
    ev.wait("last", |e| {
        if let LocalEvent::Changed(p) = e {
            seen.lock().unwrap().extend(p.clone());
        }
        matches!(e, LocalEvent::Changed(p) if p.contains(&s.p("last")))
    });
    assert!(seen.into_inner().unwrap().iter().all(|p| *p == s.p("last")));
}

#[test]
fn watcher_stops_when_the_root_is_deleted() {
    let s = setup();
    let ev = Arc::new(Events::default());
    let _connection = s.backend.connect(ev.clone(), 0).unwrap();
    fs::remove_dir_all(&s.root).unwrap();
    ev.wait("stop", |e| matches!(e, LocalEvent::WatcherStopped(_)));
    assert!(s.tree.state(&s.p("a")).is_err());
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "needs a low limit: unshare -Ur, then echo 3 > /proc/sys/user/max_inotify_watches"]
fn watcher_out_of_watches_is_not_fatal() {
    let s = setup();
    for i in 0..10 {
        fs::create_dir(s.p(&i.to_string())).unwrap();
    }
    let ev = Arc::new(Events::default());
    let _connection = s.backend.connect(ev.clone(), 0).unwrap();
    ev.wait(
        "limit",
        |e| matches!(e, LocalEvent::WatcherStopped(m) if m.contains("fs.inotify.max_user_watches")),
    );
}

#[test]
fn a_plain_folder_can_be_looked_at_without_marker() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), b"a").unwrap();
    let state = Arc::new(StateStore::open_in_memory().unwrap());
    let tree = crate::MirrorTree::plain(dir.path(), state.clone());
    let st = tree.state(&dir.path().join("a.txt")).unwrap().unwrap();
    assert!(st.placeholder.is_none());
    assert!(tree.state(&dir.path().join("b.txt")).unwrap().is_none());
    assert_eq!(tree.read_dir(dir.path()).unwrap(), ["a.txt"]);
    let missing = crate::MirrorTree::plain(dir.path().join("new"), state);
    assert!(missing.state(&dir.path().join("new")).unwrap().is_none());
}

#[test]
fn forgetting_a_root_removes_only_the_marker() {
    let dir = tempfile::tempdir().unwrap();
    crate::init_root(dir.path()).unwrap();
    fs::write(dir.path().join("a.txt"), b"a").unwrap();
    crate::forget_root(dir.path()).unwrap();
    crate::forget_root(dir.path()).unwrap();
    assert!(!dir.path().join(".holo").exists());
    assert!(dir.path().join("a.txt").exists());
}
