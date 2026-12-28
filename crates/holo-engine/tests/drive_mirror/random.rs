//! Random changes on both sides, with restarts and network faults in between.

use super::*;

/// Small deterministic generator, so a failing seed can be run again.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % sides
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> Option<&'a T> {
        (!from.is_empty()).then(|| &from[self.roll(from.len())])
    }
}

fn contents_under(tree: &Tree, path: &str) -> Vec<Vec<u8>> {
    tree.iter()
        .filter(|(p, _)| *p == path || p.starts_with(&format!("{path}/")))
        .filter_map(|(_, c)| c.clone())
        .collect()
}

/// Contents of files written right before they went to our trash: between seeing that a
/// file wasn't edited and moving it, there is always an instant.
fn edited_when_trashed(w: &World) -> Vec<Vec<u8>> {
    use std::os::unix::fs::MetadataExt;
    let Ok(files) = fs::read_dir(w.dir.path().join("trash")) else {
        return vec![];
    };
    files
        .flatten()
        .filter(|f| {
            f.metadata().is_ok_and(|m| {
                let ns = |s: i64, ns: i64| i128::from(s) * 1_000_000_000 + i128::from(ns);
                let kept = ns(m.ctime(), m.ctime_nsec()) - ns(m.mtime(), m.mtime_nsec());
                kept < 50_000_000
            })
        })
        .filter_map(|f| fs::read(f.path()).ok())
        .collect()
}

fn inside(folders: &[String], path: &str) -> bool {
    folders.iter().any(|f| path.starts_with(&format!("{f}/")))
}

/// Random changes on both sides at once. In the end both are the same, and every content
/// that nobody replaced or deleted still exists.
async fn random_changes(seed: u64) {
    println!("seed {seed}");
    let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut w = World::new().await;
    w.cfg.poll_interval = Duration::from_millis(70);
    w.cfg.debounce = Duration::from_millis(40);
    w.cfg.settle_time = Duration::from_millis(40);
    let mut alive: Vec<Vec<u8>> = Vec::new();
    for d in 0..3 {
        let folder = w.drive.add_folder(ROOT, &format!("d{d}"));
        for f in 0..3 {
            let content = format!("start {d} {f}").into_bytes();
            w.drive.add_file(&folder, &format!("f{d}{f}"), &content);
            alive.push(content);
        }
    }
    w.start().await;
    let mut log = Vec::new();
    // Folders deleted here. What the cloud adds to one before it hears of that ends up
    // in its trash along with the folder.
    let mut dying: Vec<String> = Vec::new();
    let mut deleted_here: Vec<String> = Vec::new();
    for n in 0..40 {
        match dice.roll(40) {
            0 | 1 => {
                log.push(format!("{n} restart"));
                w.stop().await;
                w.start().await;
            }
            2..=5 => {
                let (method, target) = [
                    ("POST", ""),
                    ("PATCH", ""),
                    ("GET", "alt=media"),
                    ("GET", "/changes"),
                ][dice.roll(4)];
                let fault = [Fault::DropBefore, Fault::DropAfter, Fault::rate_limit()]
                    [dice.roll(3)]
                .clone();
                log.push(format!("{n} fault: {method} {target} {fault:?}"));
                w.drive.fail(method, target, 1, fault);
            }
            _ => {}
        }
        let here = dice.roll(2) == 0;
        // Deletions and replacements also hit what the other side has there.
        let (local, remote) = (w.local(), w.remote());
        let side = if here { &local } else { &remote };
        let folders: Vec<String> = side
            .iter()
            .filter(|(_, c)| c.is_none())
            .map(|(p, _)| p.clone())
            .chain([String::new()])
            .collect();
        let files: Vec<String> = side
            .iter()
            .filter(|(_, c)| c.is_some())
            .map(|(p, _)| p.clone())
            .collect();
        let into = dice.pick(&folders).unwrap().clone();
        let join = |name: String| {
            if into.is_empty() {
                name
            } else {
                format!("{into}/{name}")
            }
        };
        let remote_id = |path: &str| match path {
            "" => Some(ROOT.to_owned()),
            p => w.drive.find(p).map(|f| f.id),
        };
        let content = format!("{seed} step {n}");
        let what = dice.roll(12);
        // `None` if the target vanished meanwhile, which is fine.
        let done: Option<String> = (|| match what {
            0..=2 => {
                let to = join(format!("n{n}"));
                if here {
                    fs::write(w.path(&to), &content).ok()?;
                } else {
                    w.drive
                        .add_file(&remote_id(&into)?, &format!("n{n}"), &content);
                }
                if here || !inside(&deleted_here, &to) {
                    alive.push(content.clone().into_bytes());
                }
                Some(format!("create {to}"))
            }
            3..=5 => {
                let at = dice.pick(&files)?;
                let old = if here {
                    let mut f = fs::OpenOptions::new().write(true).open(w.path(at)).ok()?;
                    let old = fs::read(w.path(at)).ok()?;
                    f.set_len(0).ok()?;
                    std::io::Write::write_all(&mut f, content.as_bytes()).ok()?;
                    if fs::read(w.path(at)).ok().as_deref() != Some(content.as_bytes()) {
                        // Went to the trash, or became a conflict copy, between opening
                        // and writing.
                        alive.retain(|c| *c != old);
                        return None;
                    }
                    old
                } else {
                    let id = remote_id(at)?;
                    let old = w.drive.content(&id)?;
                    w.drive.edit(&id, &content);
                    old
                };
                alive.retain(|c| *c != old);
                if here || !inside(&deleted_here, at) {
                    alive.push(content.clone().into_bytes());
                }
                Some(format!("edit {at}"))
            }
            6 => {
                let to = join(format!("m{n}"));
                if here {
                    fs::create_dir(w.path(&to)).ok()?;
                } else {
                    w.drive.add_folder(&remote_id(&into)?, &format!("m{n}"));
                }
                Some(format!("mkdir {to}"))
            }
            7 | 8 => {
                let all: Vec<_> = side.keys().collect();
                let from = (*dice.pick(&all)?).clone();
                if format!("{into}/").starts_with(&format!("{from}/")) {
                    return None;
                }
                let to = join(format!("r{n}"));
                if here {
                    fs::rename(w.path(&from), w.path(&to)).ok()?;
                } else {
                    let (id, parent) = (remote_id(&from)?, remote_id(&into)?);
                    if inside(&deleted_here, &to) {
                        let doomed = contents_under(&remote, &from);
                        alive.retain(|c| !doomed.contains(c));
                    }
                    w.drive.move_to(&id, &parent);
                    w.drive.rename(&id, &format!("r{n}"));
                }
                Some(format!("move {from} -> {to}"))
            }
            // Swap names, or replace a file by renaming another over it.
            9 if here => {
                let all: Vec<_> = side.keys().collect();
                let (a, b) = (dice.pick(&all)?.as_str(), dice.pick(&all)?.as_str());
                if format!("{a}/").starts_with(&format!("{b}/"))
                    || format!("{b}/").starts_with(&format!("{a}/"))
                {
                    return None;
                }
                let both_files = local[a].is_some() && local[b].is_some();
                if both_files && dice.roll(2) == 0 {
                    let mut gone = contents_under(&w.local(), b);
                    gone.extend(contents_under(&w.remote(), b));
                    fs::rename(w.path(a), w.path(b)).ok()?;
                    alive.retain(|c| !gone.contains(c));
                    return Some(format!("replace {b} by {a}"));
                }
                let aside = w.dir.path().join("aside");
                fs::rename(w.path(a), &aside).ok()?;
                let first = fs::rename(w.path(b), w.path(a));
                let to = if first.is_ok() { b } else { a };
                fs::rename(&aside, w.path(to)).unwrap();
                Some(format!("swap {a} and {b}"))
            }
            _ => {
                let all: Vec<_> = side.keys().collect();
                let at = (*dice.pick(&all)?).clone();
                let id = remote_id(&at);
                let mut gone = contents_under(&w.local(), &at);
                gone.extend(contents_under(&w.remote(), &at));
                if !here {
                    w.drive.trash(&id?);
                } else if w.path(&at).is_dir() {
                    deleted_here.push(at.clone());
                    // Wherever the cloud has it: it may not know of a move here yet, nor
                    // the other way round.
                    for item in w.items_in(&w.path(&at)) {
                        gone.extend(w.contents_of(&item));
                        dying.push(item);
                    }
                    let path = RelPath::parse(&at).unwrap();
                    let known = w.state.item_by_path("root", &path).unwrap();
                    dying.extend(known.map(|i| i.remote_id.as_str().to_owned()).or(id));
                    // What it contains may be deleted one by one, newer versions included.
                    let below = w.state.subtree("root", &path).unwrap();
                    dying.extend(below.iter().map(|i| i.remote_id.as_str().to_owned()));
                    fs::remove_dir_all(w.path(&at)).ok();
                } else {
                    fs::remove_file(w.path(&at)).ok()?;
                }
                alive.retain(|c| !gone.contains(c));
                Some(format!("delete {at}"))
            }
        })();
        if let Some(done) = done {
            tracing::info!(n, here, "TEST {done}");
            log.push(format!(
                "{n} {}: {done}",
                if here { "here" } else { "cloud" }
            ));
        }
        tokio::time::sleep(Duration::from_millis([0, 5, 30, 150, 400][dice.roll(5)])).await;
    }
    let start = Instant::now();
    let mut since: Option<Instant> = None;
    loop {
        let (local, remote) = (w.local(), w.remote());
        if local == remote && w.queue().is_empty() {
            if since.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(600) {
                // Drive can't replace a file only if it is unchanged: an edit between our
                // check and the upload is left in its version history.
                let mut trashed = w.drive.overwritten_within(Duration::from_millis(50));
                trashed.extend(edited_when_trashed(&w));
                while let Some(id) = dying.pop() {
                    trashed.extend(w.drive.file(&id).filter(|f| f.trashed).map(|f| f.content));
                    for f in w.drive.children(&id) {
                        trashed.push(f.content);
                        dying.push(f.id);
                    }
                }
                let missing: Vec<_> = alive
                    .iter()
                    .filter(|c| !trashed.contains(c))
                    .filter(|c| !local.values().flatten().any(|l| l == *c))
                    .map(|c| String::from_utf8_lossy(c))
                    .collect();
                assert!(
                    missing.is_empty(),
                    "seed {seed} lost {missing:?}\n{log:#?}\n{}",
                    show(&local)
                );
                break;
            }
        } else {
            since = None;
        }
        assert!(
            start.elapsed() < TIMEOUT,
            "seed {seed} doesn't settle\n{log:#?}\nlocal: {}\nremote: {}\nqueue: {:#?}",
            show(&local),
            show(&remote),
            w.queue()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    w.stop().await;
}

/// More with `HOLO_SEEDS=100..150`; `RUST_LOG=holo_engine=debug` tells what happens.
#[tokio::test(flavor = "multi_thread")]
async fn random_changes_on_both_sides_converge() {
    let seeds = match std::env::var("HOLO_SEEDS") {
        Ok(s) => {
            let (a, b) = s.split_once("..").expect("HOLO_SEEDS=from..to");
            a.parse().unwrap()..b.parse().unwrap()
        }
        Err(_) => 0..4,
    };
    futures::future::join_all(seeds.map(random_changes)).await;
}
