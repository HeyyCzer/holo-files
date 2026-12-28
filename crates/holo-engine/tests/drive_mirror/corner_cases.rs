//! Things that went wrong once, or nearly.

use holo_core::ignore_rules::IgnoreRules;
use holo_engine::preview::{Kind, PreviewInput, preview};
use holo_mirror::MirrorTree;

use super::*;

const LISTING: &str = "/drive/v3/files?";

impl World {
    fn conflict_copy(&self, name: &str) -> Option<String> {
        let start = format!("{name} (conflict");
        self.local().into_keys().find(|p| p.starts_with(&start))
    }

    fn set_modified(&self, rel: &str, to: std::time::SystemTime) {
        let f = fs::File::options()
            .write(true)
            .open(self.path(rel))
            .unwrap();
        f.set_modified(to).unwrap();
    }

    fn trashed(&self, id: &str) -> bool {
        self.drive.file(id).unwrap().trashed
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn folders_that_swap_names_stay_the_same_items() {
    let mut w = World::new().await;
    let docs = w.drive.add_folder(ROOT, "docs");
    let papers = w.drive.add_folder(ROOT, "papers");
    let d = w.drive.add_file(&docs, "d.txt", "d");
    let p = w.drive.add_file(&papers, "p.txt", "p");
    w.start().await;
    w.until("first sync", |w| {
        w.local().len() == 4 && w.queue().is_empty()
    })
    .await;

    w.write("papers/p.txt", "p edited");
    w.rename("docs", "t");
    w.rename("papers", "docs");
    w.rename("t", "papers");
    w.settles_as(&[
        ("docs", None),
        ("docs/p.txt", Some("p edited")),
        ("papers", None),
        ("papers/d.txt", Some("d")),
    ])
    .await;
    assert_eq!(id(&w, "docs"), papers);
    assert_eq!(id(&w, "papers"), docs);
    assert_eq!(id(&w, "docs/p.txt"), p);
    assert_eq!(id(&w, "papers/d.txt"), d);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_deleted_after_another_took_its_place_is_deleted() {
    let (w, docs) = synced().await;
    let papers = w.drive.add_folder(ROOT, "papers");
    w.drive.add_file(&papers, "p.txt", "p");
    w.until("the other folder", |w| w.path("papers/p.txt").exists())
        .await;

    w.rename("docs", "t");
    w.rename("papers", "docs");
    fs::remove_dir_all(w.path("t")).unwrap();
    w.settles_as(&[
        ("docs", None),
        ("docs/p.txt", Some("p")),
        ("top.txt", Some("top")),
    ])
    .await;
    assert_eq!(id(&w, "docs"), papers);
    assert!(w.trashed(&docs));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_beats_the_deletion_in_a_folder_that_moved() {
    for offline in [false, true] {
        let (mut w, _) = synced().await;
        let a = id(&w, "docs/a.txt");
        if offline {
            w.stop().await;
        }
        fs::remove_file(w.path("docs/a.txt")).unwrap();
        w.rename("docs", "papers");
        w.drive.edit(&a, "newer in the cloud");
        if offline {
            w.start().await;
        }
        w.settles_as(&[
            ("papers", None),
            ("papers/a.txt", Some("newer in the cloud")),
            ("papers/b.txt", Some("bbb")),
            ("top.txt", Some("top")),
        ])
        .await;
        assert_eq!(id(&w, "papers/a.txt"), a);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn folders_moved_into_each_other_end_up_as_in_the_cloud() {
    for deep in [false, true] {
        let mut w = World::new().await;
        let a = w.drive.add_folder(ROOT, "a");
        let sub = w.drive.add_folder(&a, "sub");
        let b = w.drive.add_folder(ROOT, "b");
        w.drive.add_file(&a, "x", "x");
        w.drive.add_file(&b, "y", "y");
        w.start().await;
        w.until("first sync", |w| {
            w.local().len() == 5 && w.queue().is_empty()
        })
        .await;

        let (drive, to) = (w.drive.clone(), if deep { sub } else { a.clone() });
        w.drive.before("PATCH", &format!("files/{a}?"), 0, move || {
            drive.move_to(&b, &to);
        });
        w.rename("a", "b/a");
        let b = if deep { "a/sub/b" } else { "a/b" };
        w.settles_as(&[
            ("a", None),
            ("a/sub", None),
            ("a/x", Some("x")),
            (b, None),
            (&format!("{b}/y"), Some("y")),
        ])
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_deleted_here_comes_back_for_what_the_cloud_puts_in_it() {
    let (mut w, docs) = synced().await;
    let (a, b) = (id(&w, "docs/a.txt"), id(&w, "docs/b.txt"));
    w.stop().await;
    fs::remove_dir_all(w.path("docs")).unwrap();
    w.drive.add_file(&docs, "new.txt", "new");
    let new = w.drive.add_folder(&docs, "folder");
    w.drive.move_to(&id(&w, "top.txt"), &new);
    w.drive.edit(&b, "edited in the cloud");
    w.start().await;
    w.settles_as(&[
        ("docs", None),
        ("docs/b.txt", Some("edited in the cloud")),
        ("docs/folder", None),
        ("docs/folder/top.txt", Some("top")),
        ("docs/new.txt", Some("new")),
    ])
    .await;
    assert_eq!(id(&w, "docs"), docs);
    assert!(w.trashed(&a));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_the_cloud_deletes_stays_where_it_was_moved_unnoticed() {
    let (w, docs) = synced().await;
    let sub = w.drive.add_folder(&docs, "sub");
    w.drive.add_folder(&sub, "empty");
    w.drive.add_folder(ROOT, "papers");
    w.until("first sync", |w| {
        w.local() == w.remote() && w.local().len() == 7 && w.queue().is_empty()
    })
    .await;
    // A change from the cloud makes the engine look at these paths only seconds later.
    w.drive.rename(&docs, "docs2");
    w.until("renamed", |w| w.path("docs2/sub/empty").exists())
        .await;
    w.rename("docs2", "t");
    w.rename("papers", "docs2");
    w.rename("t", "papers");
    w.drive.trash(&docs);
    w.settles_as(&[
        ("docs2", None),
        ("papers", None),
        ("papers/a.txt", Some("aaa")),
        ("papers/b.txt", Some("bbb")),
        ("papers/sub", None),
        ("papers/sub/empty", None),
        ("top.txt", Some("top")),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_or_folder_can_move_into_a_new_folder_with_its_name() {
    let (w, _) = synced().await;
    let top = id(&w, "top.txt");
    w.rename("top.txt", "t");
    fs::create_dir(w.path("top.txt")).unwrap();
    w.rename("t", "top.txt/inner");
    w.rename("docs", "t");
    fs::create_dir(w.path("docs")).unwrap();
    w.rename("t", "docs/docs");
    w.settles_as(&[
        ("docs", None),
        ("docs/docs", None),
        ("docs/docs/a.txt", Some("aaa")),
        ("docs/docs/b.txt", Some("bbb")),
        ("top.txt", None),
        ("top.txt/inner", Some("top")),
    ])
    .await;
    assert_eq!(id(&w, "top.txt/inner"), top);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_edited_while_uploading_and_then_deleted_is_deleted() {
    let (w, _) = synced().await;
    let file = w.path("new.txt");
    w.drive.before("POST", "/upload/", 0, move || {
        fs::write(file, "edited").unwrap();
    });
    w.write("new.txt", "new");
    w.until("uploaded", |w| w.remote().contains_key("new.txt"))
        .await;
    fs::remove_file(w.path("new.txt")).unwrap();
    w.settles_as(&[
        ("docs", None),
        ("docs/a.txt", Some("aaa")),
        ("docs/b.txt", Some("bbb")),
        ("top.txt", Some("top")),
    ])
    .await;
}

/// Which of the two is noticed first makes no difference.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_moved_here_while_the_cloud_deletes_it_stays() {
    let moved = |delay: u64| async move {
        let (w, docs) = synced().await;
        let top = id(&w, "top.txt");
        let sub = w.drive.add_folder(&docs, "sub");
        w.drive.add_folder(&sub, "empty");
        w.drive.add_file(&sub, "s.txt", "s");
        w.drive.add_folder(ROOT, "new");
        w.until("first sync", |w| {
            w.local() == w.remote() && w.local().len() == 8 && w.queue().is_empty()
        })
        .await;
        w.rename("top.txt", "new/top.txt");
        w.rename("docs/a.txt", "new/a.txt");
        w.rename("docs/sub", "docs/moved");
        tokio::time::sleep(Duration::from_millis(delay)).await;
        w.drive.trash(&top);
        w.drive.trash(&docs);
        if w.drive.count("PATCH", "") > 0 {
            return; // The cloud heard of a move first, and deleted what was moved.
        }
        w.settles(
            |w| {
                let local = w.local();
                local == w.remote()
                    && local.contains_key("new/top.txt")
                    && local.contains_key("new/a.txt")
                    && local.contains_key("docs/moved/s.txt")
                    && local.contains_key("docs/moved/empty")
            },
            &Tree::new(),
        )
        .await;
    };
    futures::future::join_all((0..12).map(|n| moved(n * 40))).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn files_that_swap_names_stay_the_same_items() {
    let (w, _) = synced().await;
    let (a, b) = (id(&w, "docs/a.txt"), id(&w, "docs/b.txt"));
    w.rename("docs/a.txt", "docs/t");
    w.rename("docs/b.txt", "docs/a.txt");
    w.rename("docs/t", "docs/b.txt");
    w.settles_as(&[
        ("docs", None),
        ("docs/a.txt", Some("bbb")),
        ("docs/b.txt", Some("aaa")),
        ("top.txt", Some("top")),
    ])
    .await;
    assert_eq!(id(&w, "docs/a.txt"), b);
    assert_eq!(id(&w, "docs/b.txt"), a);
}

#[tokio::test(flavor = "multi_thread")]
async fn deletions_held_for_confirmation_stay_held() {
    let mut w = World::new().await;
    w.cfg.mass_delete_threshold = 5;
    w.cfg.full_scan_interval = Duration::from_millis(400);
    let docs = w.drive.add_folder(ROOT, "docs");
    for i in 0..8 {
        w.drive.add_file(&docs, &format!("{i}.txt"), format!("{i}"));
    }
    w.start().await;
    w.until("all files", |w| {
        w.local().len() == 9 && w.queue().is_empty()
    })
    .await;
    for i in 0..4 {
        fs::remove_file(w.path(&format!("docs/{i}.txt"))).unwrap();
    }
    w.until("the first four are deleted", |w| w.remote().len() == 5)
        .await;
    for i in 4..8 {
        fs::remove_file(w.path(&format!("docs/{i}.txt"))).unwrap();
    }
    w.until("the others are held", |w| w.queue().len() == 4)
        .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    // Not even when it has forgotten about the first four, or by way of their folder.
    w.stop().await;
    w.start().await;
    fs::remove_dir(w.path("docs")).unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(w.remote().len(), 5, "{:#?}", w.queue());
    let ops = w.state.ops(None).unwrap();
    assert!(ops.iter().all(|o| o.state == OpState::Held), "{ops:#?}");

    w.state.release_held_ops(None).unwrap();
    w.engine.as_ref().unwrap().sync_now();
    w.settles_as(&[]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn files_from_the_future_are_uploaded() {
    let (w, _) = synced().await;
    let next_year = std::time::SystemTime::now() + Duration::from_secs(365 * 24 * 3600);
    w.write("camera.jpg", "jpg");
    w.set_modified("camera.jpg", next_year);
    w.write("top.txt", "top edited");
    w.set_modified("top.txt", next_year);
    w.settles_as(&[
        ("camera.jpg", Some("jpg")),
        ("docs", None),
        ("docs/a.txt", Some("aaa")),
        ("docs/b.txt", Some("bbb")),
        ("top.txt", Some("top edited")),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_renamed_to_what_the_cloud_adds_stays_the_same_item() {
    let (mut w, _) = synced().await;
    let top = id(&w, "top.txt");
    w.stop().await;
    w.rename("top.txt", "new.txt");
    w.drive.add_file(ROOT, "new.txt", "from the cloud");
    w.start().await;
    w.settles(
        |w| {
            let local = w.local();
            local == w.remote()
                && local.len() == 5
                && local.get("new.txt") == Some(&Some(b"from the cloud".to_vec()))
        },
        &Tree::new(),
    )
    .await;
    let copy = w.conflict_copy("new").unwrap();
    assert_eq!(w.local()[&copy], Some(b"top".to_vec()));
    assert_eq!(id(&w, &copy), top);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_renamed_over_one_edited_in_the_cloud_replaces_nothing() {
    for offline in [false, true] {
        let (mut w, _) = synced().await;
        let b = id(&w, "docs/b.txt");
        if offline {
            w.stop().await;
        }
        w.drive.edit(&b, "newer in the cloud");
        w.rename("docs/a.txt", "docs/b.txt");
        if offline {
            w.start().await;
        }
        w.settles(
            |w| {
                let local = w.local();
                local == w.remote()
                    && local.len() == 4
                    && local.get("docs/b.txt") == Some(&Some(b"newer in the cloud".to_vec()))
            },
            &Tree::new(),
        )
        .await;
        let copy = w.conflict_copy("docs/b").unwrap();
        assert_eq!(w.local()[&copy], Some(b"aaa".to_vec()));
        assert_eq!(id(&w, "docs/b.txt"), b);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ignore_rules_from_the_cloud_apply_before_the_first_upload() {
    for slow in [false, true] {
        let mut w = World::new().await;
        w.drive.add_file(ROOT, ".holoignore", ".env\n*.log\n");
        let deep = w.drive.add_folder(ROOT, "deep");
        w.drive.add_file(&deep, ".holoignore", "secret\n");
        fs::create_dir(w.path("deep")).unwrap();
        w.write(".env", "password");
        w.write("deep/secret", "password");
        w.write("deep/x.log", "log");
        w.write("fine.txt", "fine");
        if slow {
            w.drive.fail("GET", "alt=media", 6, Fault::DropBefore);
        }
        w.start().await;
        w.until("the rest is uploaded", |w| {
            w.remote().contains_key("fine.txt") && w.queue().is_empty()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let there: Vec<_> = w.remote().into_keys().collect();
        assert_eq!(
            there,
            [".holoignore", "deep", "deep/.holoignore", "fine.txt"]
        );
        assert_eq!(w.drive.count("POST", "/upload/"), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_saved_while_everything_is_listed_stays() {
    let (mut w, docs) = synced().await;
    w.stop().await;
    w.drive.expire_change_tokens();
    // Once the top folder has been listed.
    let (file, drive, x) = (w.path("mine.txt"), w.drive.clone(), id(&w, "docs/a.txt"));
    w.drive.before("GET", LISTING, 1, move || {
        fs::write(file, "mine").unwrap();
        // Also moved from where it hasn't been yet to where it has.
        drive.move_to(&x, ROOT);
        let start = Instant::now();
        while drive.find("mine.txt").is_none() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    w.write("docs/a.txt", "aaa edited");
    w.start().await;
    w.settles_as(&[
        ("a.txt", Some("aaa edited")),
        ("docs", None),
        ("docs/b.txt", Some("bbb")),
        ("mine.txt", Some("mine")),
        ("top.txt", Some("top")),
    ])
    .await;
    assert!(!w.trashed(&docs));
    let trash = fs::read_dir(w.dir.path().join("trash"));
    assert_eq!(trash.map_or(0, |t| t.count()), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_moved_while_everything_is_listed_keeps_its_contents() {
    let mut w = World::new().await;
    let deep = w.drive.add_folder(ROOT, "deep");
    let moved = w.drive.add_folder(&deep, "moved");
    w.drive.add_file(&moved, "x.txt", "x");
    w.start().await;
    let all = [("deep", None), ("deep/moved", None)];
    w.settles_as(&[all[0], all[1], ("deep/moved/x.txt", Some("x"))])
        .await;
    w.stop().await;
    w.drive.expire_change_tokens();
    let (drive, m) = (w.drive.clone(), moved.clone());
    w.drive
        .before("GET", LISTING, 1, move || drive.move_to(&m, ROOT));
    w.start().await;
    w.settles_as(&[("deep", None), ("moved", None), ("moved/x.txt", Some("x"))])
        .await;
    let trash = fs::read_dir(w.dir.path().join("trash"));
    assert_eq!(trash.map_or(0, |t| t.count()), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_an_ignore_rule_syncs_what_it_excluded() {
    for running in [true, false] {
        let mut w = World::new().await;
        w.drive.add_file(ROOT, "x.log", "x from the cloud");
        w.drive.add_file(ROOT, "y.log", "y");
        w.write(".holoignore", "*.log\n");
        w.write("x.log", "x");
        w.start().await;
        w.until("the rules are uploaded", |w| {
            w.remote().contains_key(".holoignore") && w.queue().is_empty()
        })
        .await;
        if !running {
            w.stop().await;
        }
        w.write(".holoignore", "# nothing\n");
        if !running {
            w.start().await;
        }
        w.settles(
            |w| {
                let local = w.local();
                local == w.remote()
                    && local.len() == 4
                    && local.get("y.log") == Some(&Some(b"y".to_vec()))
                    && local.get("x.log") == Some(&Some(b"x from the cloud".to_vec()))
            },
            &Tree::new(),
        )
        .await;
        assert_eq!(
            w.local()[&w.conflict_copy("x").unwrap()],
            Some(b"x".to_vec())
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_the_cloud_deleted_does_not_come_back_for_its_ignored_files() {
    let (w, docs) = synced().await;
    fs::create_dir_all(w.path("docs/.git/objects")).unwrap();
    w.write("docs/.git/HEAD", "ref");
    w.drive.trash(&docs);
    w.until("its files are gone", |w| {
        !w.local().contains_key("docs/a.txt")
    })
    .await;
    // Longer than our own changes are ignored for.
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(w.remote().into_keys().collect::<Vec<_>>(), ["top.txt"]);
    assert!(w.path("docs/.git/HEAD").exists());

    // Until there is something to sync in it.
    w.write("docs/new.txt", "new");
    w.until("the new file is uploaded", |w| {
        w.remote().contains_key("docs/new.txt")
    })
    .await;
    assert_eq!(w.remote().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rename_during_the_download_is_kept() {
    let (w, _) = synced().await;
    let top = id(&w, "top.txt");
    let (from, to) = (w.path("top.txt"), w.path("renamed.txt"));
    w.drive.before("GET", "alt=media", 0, move || {
        fs::rename(from, to).unwrap();
    });
    w.drive.edit(&top, "newer");
    w.settles_as(&[
        ("docs", None),
        ("docs/a.txt", Some("aaa")),
        ("docs/b.txt", Some("bbb")),
        ("renamed.txt", Some("newer")),
    ])
    .await;
    assert_eq!(id(&w, "renamed.txt"), top);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_and_a_file_can_take_each_others_place() {
    let (w, docs) = synced().await;
    fs::remove_dir_all(w.path("docs")).unwrap();
    w.write("docs", "now a file");
    fs::remove_file(w.path("top.txt")).unwrap();
    fs::create_dir(w.path("top.txt")).unwrap();
    w.write("top.txt/inside", "in");
    w.settles_as(&[
        ("docs", Some("now a file")),
        ("top.txt", None),
        ("top.txt/inside", Some("in")),
    ])
    .await;
    assert!(w.trashed(&docs));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_with_the_same_times_is_uploaded() {
    let (mut w, _) = synced().await;
    for running in [true, false] {
        if !running {
            w.stop().await;
        }
        let to = format!("backup{running}.txt");
        let mtime = fs::metadata(w.path("top.txt")).unwrap().modified();
        w.rename("top.txt", &to);
        fs::copy(w.path(&to), w.path("top.txt")).unwrap();
        w.set_modified("top.txt", mtime.unwrap());
        if !running {
            w.start().await;
        }
    }
    w.settles_as(&[
        ("backupfalse.txt", Some("top")),
        ("backuptrue.txt", Some("top")),
        ("docs", None),
        ("docs/a.txt", Some("aaa")),
        ("docs/b.txt", Some("bbb")),
        ("top.txt", Some("top")),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_that_keeps_size_and_time_is_uploaded() {
    let (w, _) = synced().await;
    let mtime = fs::metadata(w.path("top.txt")).unwrap().modified();
    w.write("top.txt", "TOP");
    w.set_modified("top.txt", mtime.unwrap());
    w.settles_as(&[
        ("docs", None),
        ("docs/a.txt", Some("aaa")),
        ("docs/b.txt", Some("bbb")),
        ("top.txt", Some("TOP")),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_go_up_even_if_the_cloud_refuses_the_rename() {
    let (mut w, _) = synced().await;
    w.stop().await;
    w.cfg.max_op_attempts = 1;
    w.cfg.full_scan_interval = Duration::from_millis(500);
    w.start().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (top, a) = (id(&w, "top.txt"), id(&w, "docs/a.txt"));
    let refused = || Fault::status(400, "invalid");
    w.drive
        .fail("PATCH", &format!("files/{top}?"), 1, refused());
    let docs = id(&w, "docs");
    w.drive
        .fail("PATCH", &format!("files/{docs}?"), 1, refused());
    w.rename("top.txt", "~top.txt");
    w.rename("docs", "~docs");
    let failed = |w: &World| {
        let ops = w.state.ops(None).unwrap();
        ops.len() == 2 && ops.iter().all(|o| o.state == OpState::Failed)
    };
    w.until("both renames failed", failed).await;
    w.write("~top.txt", "top edited");
    w.write("~docs/a.txt", "aaa edited");
    w.write("~docs/new.txt", "new");
    w.until("the edits are uploaded", |w| {
        w.drive.content(&top).unwrap() == b"top edited"
            && w.drive.content(&a).unwrap() == b"aaa edited"
            && w.remote().contains_key("docs/new.txt")
    })
    .await;
    // The failures stay visible, and nothing else happens.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(failed(&w), "{:#?}", w.queue());
    assert_eq!(w.remote().len(), 5);
    assert!(w.path("~docs/new.txt").exists());

    // Trying again is up to the user.
    for op in w.state.ops(None).unwrap() {
        w.state.set_op_state(op.id, OpState::Pending, None).unwrap();
    }
    w.engine.as_ref().unwrap().sync_now();
    w.settles_as(&[
        ("~docs", None),
        ("~docs/a.txt", Some("aaa edited")),
        ("~docs/b.txt", Some("bbb")),
        ("~docs/new.txt", Some("new")),
        ("~top.txt", Some("top edited")),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn someone_elses_file_is_taken_out_or_comes_back() {
    let (w, docs) = synced().await;
    let (a, b) = (id(&w, "docs/a.txt"), id(&w, "docs/b.txt"));
    w.drive.give_away(&a, true);
    w.drive.give_away(&b, false);
    fs::remove_file(w.path("docs/a.txt")).unwrap();
    fs::remove_file(w.path("docs/b.txt")).unwrap();
    w.until("the first is taken out", |w| {
        !w.remote().contains_key("docs/a.txt")
    })
    .await;
    w.until("the other comes back", |w| {
        w.local().get("docs/b.txt") == Some(&Some(b"bbb".to_vec()))
    })
    .await;
    assert!(!w.trashed(&a) && !w.trashed(&docs));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_renamed_or_deleted_while_uploading_leaves_nothing_behind() {
    let (w, _) = synced().await;
    let (from, to) = (w.path("film.mov"), w.path("holiday.mov"));
    w.drive.before("POST", "/upload/", 0, move || {
        fs::rename(from, to).unwrap();
    });
    w.write("film.mov", "film");
    w.until("renamed", |w| w.path("holiday.mov").exists()).await;
    let gone = w.path("gone.txt");
    w.drive.before("POST", "/upload/", 0, move || {
        let _ = fs::remove_file(gone);
    });
    w.write("gone.txt", "gone");
    w.settles_as(&[
        ("docs", None),
        ("docs/a.txt", Some("aaa")),
        ("docs/b.txt", Some("bbb")),
        ("holiday.mov", Some("film")),
        ("top.txt", Some("top")),
    ])
    .await;
}

/// Whether the disk tells `a` from `A`.
fn case_sensitive(w: &World) -> bool {
    !w.path(&holo_mirror::CONTROL_DIR.to_uppercase()).exists()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_clouds_spelling_wins_when_folders_are_joined() {
    let mut w = World::new().await;
    if case_sensitive(&w) {
        return;
    }
    let docs = w.drive.add_folder(ROOT, "Documentos");
    w.drive.add_file(&docs, "Nota.txt", "nota");
    fs::create_dir(w.path("documentos")).unwrap();
    w.write("documentos/nota.txt", "nota");
    w.start().await;
    w.settles_as(&[("Documentos", None), ("Documentos/Nota.txt", Some("nota"))])
        .await;
    assert_eq!(w.drive.count("PATCH", ""), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn made_anew_in_another_case_is_a_rename() {
    let (w, docs) = synced().await;
    if !case_sensitive(&w) {
        return;
    }
    let top = id(&w, "top.txt");
    fs::create_dir(w.path("Docs")).unwrap();
    w.write("Docs/a.txt", "aaa");
    w.write("Docs/b.txt", "bbb edited");
    fs::remove_dir_all(w.path("docs")).unwrap();
    w.write("Top.txt", "top");
    fs::remove_file(w.path("top.txt")).unwrap();
    w.settles_as(&[
        ("Docs", None),
        ("Docs/a.txt", Some("aaa")),
        ("Docs/b.txt", Some("bbb edited")),
        ("Top.txt", Some("top")),
    ])
    .await;
    assert_eq!(id(&w, "Docs"), docs);
    assert_eq!(id(&w, "Top.txt"), top);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(target_os = "macos")]
async fn another_encoding_of_the_same_accent_is_no_conflict() {
    let mut w = World::new().await;
    let cafe = w.drive.add_folder(ROOT, "caf\u{e9}");
    w.drive.add_file(&cafe, "x.txt", "x");
    w.start().await;
    w.until("first sync", |w| {
        w.local().len() == 2 && w.queue().is_empty()
    })
    .await;
    w.drive.rename(&cafe, "cafe\u{301}");
    // Two that the cloud, but not the disk, can tell apart.
    w.drive.add_file(ROOT, "z\u{e9}", "one");
    w.drive.add_file(ROOT, "ze\u{301}", "two");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let local = w.local();
    let mut contents: Vec<_> = local.values().flatten().cloned().collect();
    contents.sort();
    assert_eq!(contents, [b"one".to_vec(), b"two".to_vec(), b"x".to_vec()]);
    assert_eq!(local.len(), 4, "{}", show(&local));
    assert_eq!(w.remote().len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_folder_that_swaps_names_with_a_synced_one_is_uploaded_whole() {
    let (w, docs) = synced().await;
    fs::create_dir_all(w.path("new/inner")).unwrap();
    w.write("new/inner/n.txt", "n");
    w.rename("docs", "t");
    w.rename("new", "docs");
    w.rename("t", "new");
    w.settles_as(&[
        ("docs", None),
        ("docs/inner", None),
        ("docs/inner/n.txt", Some("n")),
        ("new", None),
        ("new/a.txt", Some("aaa")),
        ("new/b.txt", Some("bbb")),
        ("top.txt", Some("top")),
    ])
    .await;
    assert_eq!(id(&w, "new"), docs);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_appears_on_both_sides_at_once_is_uploaded_whole() {
    let (w, _) = synced().await;
    let aside = w.dir.path().join("aside");
    fs::create_dir_all(aside.join("inner")).unwrap();
    fs::write(aside.join("inner/here.txt"), "here").unwrap();
    let both = w.drive.add_folder(ROOT, "both");
    w.drive.add_file(&both, "there.txt", "there");
    fs::rename(aside, w.path("both")).unwrap();
    w.settles_as(&[
        ("both", None),
        ("both/inner", None),
        ("both/inner/here.txt", Some("here")),
        ("both/there.txt", Some("there")),
        ("docs", None),
        ("docs/a.txt", Some("aaa")),
        ("docs/b.txt", Some("bbb")),
        ("top.txt", Some("top")),
    ])
    .await;
    assert_eq!(id(&w, "both"), both);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_renamed_over_one_being_downloaded_replaces_nothing() {
    let (w, _) = synced().await;
    let (a, b) = (id(&w, "docs/a.txt"), id(&w, "docs/b.txt"));
    let (from, to) = (w.path("docs/a.txt"), w.path("docs/b.txt"));
    w.drive.before("GET", "alt=media", 0, move || {
        fs::rename(from, to).unwrap();
    });
    w.drive.edit(&b, "newer in the cloud");
    w.settles(
        |w| {
            let local = w.local();
            local == w.remote()
                && local.len() == 4
                && local.get("docs/b.txt") == Some(&Some(b"newer in the cloud".to_vec()))
        },
        &Tree::new(),
    )
    .await;
    let copy = w.conflict_copy("docs/b").unwrap();
    assert_eq!(w.local()[&copy], Some(b"aaa".to_vec()));
    assert_eq!(id(&w, &copy), a);
    assert_eq!(id(&w, "docs/b.txt"), b);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_moved_on_while_its_first_move_waits_is_not_deleted() {
    let (w, docs) = synced().await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    w.drive.fail("PATCH", "/files/", 1, Fault::DropBefore);
    w.rename("docs", "once");
    // The move failed and is due again in a while. Look for the folder just when it
    // moves on.
    w.until("the move is queued", |w| !w.queue().is_empty())
        .await;
    for i in 0..12 {
        let from = if i == 0 { "once" } else { &format!("r{i}") };
        w.rename(from, &format!("r{}", i + 1));
        tokio::time::sleep(Duration::from_millis(35)).await;
    }
    w.settles_as(&[
        ("r12", None),
        ("r12/a.txt", Some("aaa")),
        ("r12/b.txt", Some("bbb")),
        ("top.txt", Some("top")),
    ])
    .await;
    assert_eq!(id(&w, "r12"), docs);
    assert!(!w.trashed(&docs));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_moved_into_one_that_is_still_being_renamed_is_not_deleted() {
    let (w, docs) = synced().await;
    let papers = w.drive.add_folder(ROOT, "papers");
    w.drive.add_file(&papers, "p.txt", "p");
    w.until("papers are here", |w| {
        w.local().len() == 6 && w.queue().is_empty()
    })
    .await;
    // Changes to what we just wrote ourselves are looked at later.
    tokio::time::sleep(Duration::from_secs(6)).await;
    w.drive.fail("PATCH", "/files/", 1, Fault::DropBefore);
    w.rename("docs", "renamed");
    w.until("the move is queued", |w| !w.queue().is_empty())
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    w.rename("papers", "renamed/papers");
    w.settles_as(&[
        ("renamed", None),
        ("renamed/a.txt", Some("aaa")),
        ("renamed/b.txt", Some("bbb")),
        ("renamed/papers", None),
        ("renamed/papers/p.txt", Some("p")),
        ("top.txt", Some("top")),
    ])
    .await;
    assert_eq!(id(&w, "renamed"), docs);
    assert_eq!(id(&w, "renamed/papers"), papers);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_folder_of_ignored_files_is_neither_previewed_nor_uploaded() {
    let (mut w, _) = synced().await;
    w.stop().await;
    for dir in ["ignored", "mixed", "empty"] {
        fs::create_dir(w.path(dir)).unwrap();
    }
    w.write(".holoignore", "*.log\n");
    w.write("ignored/x.log", "x");
    w.write("mixed/x.log", "x");
    w.write("mixed/y.txt", "y");

    let tree = MirrorTree::plain(w.folder(), w.state.clone());
    let items = w.state.all_items("root").unwrap();
    let known = items.into_iter().map(|i| (i.remote_id.clone(), i));
    let ignore = IgnoreRules::load_tree(&w.folder(), false, &[]).unwrap();
    let report = preview(&PreviewInput {
        tree: &tree,
        ignore: &ignore,
        local_root: &w.folder(),
        remote_root: &RemoteItemId(ROOT.into()),
        known: &known.collect(),
        changes: &[],
        full: false,
        partial: false,
        hash: false,
        mass_delete_threshold: 200,
    })
    .unwrap();
    let mut folders: Vec<_> = report
        .entries
        .iter()
        .filter(|e| e.kind == Kind::CreateRemoteFolder)
        .map(|e| e.path.to_string())
        .collect();
    folders.sort();
    assert_eq!(folders, ["empty", "mixed"]);

    w.start().await;
    w.until("uploaded", |w| {
        w.remote().contains_key("mixed/y.txt") && w.remote().contains_key("empty")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!w.remote().contains_key("ignored"));
}
