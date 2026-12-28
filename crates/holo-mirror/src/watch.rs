//! Change events for one root. They are hints ("look at this path again"): what really
//! happened is worked out from inodes, so a missed or repeated one does no harm.

use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use holo_local::{CallbackHandler, Connection, LocalEvent};
use notify::{ErrorKind, Event, RecommendedWatcher, RecursiveMode, Watcher};
use rustix::io::Errno;

use crate::control;

/// How often to check that the watched folder is still there. Unmounting a drive isn't
/// reported as an event everywhere.
pub const ROOT_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Folders can vanish while the initial walk sets up their watches.
const WATCH_ATTEMPTS: usize = 5;

pub struct MirrorConnection {
    /// `None`: the system can't watch the folder.
    _watcher: Option<RecommendedWatcher>,
    stop: Option<mpsc::Sender<()>>,
    root_check: Option<thread::JoinHandle<()>>,
}

impl Connection for MirrorConnection {}

impl Drop for MirrorConnection {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.root_check.take() {
            let _ = t.join();
        }
    }
}

pub fn start(
    root: &Path,
    handler: Arc<dyn CallbackHandler>,
    root_check: Duration,
) -> io::Result<MirrorConnection> {
    // Events carry real paths (`/private/var/…`), the engine wants them as configured.
    let real = fs::canonicalize(root)?;
    let sink = Arc::new(Sink {
        root: root.to_owned(),
        folder: folder_id(&real)?,
        real,
        handler,
        stopped: AtomicBool::new(false),
    });

    let on_event = {
        let sink = sink.clone();
        move |r: notify::Result<Event>| match r {
            Ok(event) => sink.event(event),
            Err(e) => sink.stopped(explain(&e)),
        }
    };
    let watcher = match notify::recommended_watcher(on_event) {
        Ok(mut w) => match watch(&mut w, &sink) {
            Ok(()) => Some(w),
            Err(e) => {
                sink.stopped(explain(&e));
                // At the limit, give back the watches it did get: they are shared by
                // everything the user runs. Otherwise events from a part are welcome.
                (!is_limit(&e)).then_some(w)
            }
        },
        Err(e) if is_limit(&e) => {
            sink.stopped(explain(&e));
            None
        }
        Err(e) => return Err(io::Error::other(e)),
    };

    let (stop, stopped) = mpsc::channel();
    let check = thread::Builder::new()
        .name("holo-root-check".into())
        .spawn(move || {
            while stopped.recv_timeout(root_check) == Err(mpsc::RecvTimeoutError::Timeout) {
                if !sink.check_root() {
                    return;
                }
            }
        })?;
    Ok(MirrorConnection {
        _watcher: watcher,
        stop: Some(stop),
        root_check: Some(check),
    })
}

fn watch(watcher: &mut RecommendedWatcher, sink: &Sink) -> notify::Result<()> {
    let mut attempt = 1;
    loop {
        match watcher.watch(&sink.real, RecursiveMode::Recursive) {
            Err(e) if is_gone(&e) && attempt < WATCH_ATTEMPTS && sink.root_is_there() => {
                attempt += 1;
            }
            r => return r,
        }
    }
}

struct Sink {
    /// As configured, and with symlinks resolved.
    root: PathBuf,
    real: PathBuf,
    /// Device and inode of the folder being watched.
    folder: (u64, u64),
    handler: Arc<dyn CallbackHandler>,
    stopped: AtomicBool,
}

impl Sink {
    fn event(&self, event: Event) {
        if event.need_rescan() {
            tracing::debug!(root = %self.root.display(), "file events were lost");
            self.handler.notify(LocalEvent::Rescan);
            return;
        }
        if event.kind.is_access() {
            return;
        }
        let mut changed: Vec<PathBuf> = Vec::new();
        for path in &event.paths {
            let Ok(rel) = path.strip_prefix(&self.real) else {
                tracing::debug!(path = %path.display(), "event outside the synced folder");
                continue;
            };
            if rel.as_os_str().is_empty() {
                self.check_root();
                continue;
            }
            // Only this spelling exists: Holo created it.
            if rel.starts_with(control::CONTROL_DIR) {
                if !rel.starts_with(control::tmp_dir(Path::new(""))) {
                    self.check_root();
                }
                continue;
            }
            if rel.as_os_str().as_encoded_bytes().ends_with(b".holo-tmp") {
                continue;
            }
            let path = self.root.join(rel);
            if !changed.contains(&path) {
                changed.push(path);
            }
        }
        if !changed.is_empty() {
            self.handler.notify(LocalEvent::Changed(changed));
        }
    }

    fn root_is_there(&self) -> bool {
        control::check(&self.real).is_ok()
            && folder_id(&self.real).is_ok_and(|id| id == self.folder)
    }

    /// `false` once the watched folder is gone, even if another took its place.
    fn check_root(&self) -> bool {
        let there = self.root_is_there();
        if !there {
            self.stopped(format!(
                "{} is no longer there (moved, deleted or unmounted)",
                self.root.display()
            ));
        }
        there
    }

    /// Reported once: from the first failure on, events can't be relied upon.
    fn stopped(&self, why: String) {
        if !self.stopped.swap(true, Ordering::Relaxed) {
            self.handler.notify(LocalEvent::WatcherStopped(why));
        }
    }
}

fn folder_id(path: &Path) -> io::Result<(u64, u64)> {
    let md = fs::metadata(path)?;
    Ok((md.dev(), md.ino()))
}

fn os_error(e: &notify::Error) -> Option<Errno> {
    match &e.kind {
        ErrorKind::Io(e) => Errno::from_io_error(e),
        _ => None,
    }
}

fn is_gone(e: &notify::Error) -> bool {
    matches!(e.kind, ErrorKind::PathNotFound) || os_error(e) == Some(Errno::NOENT)
}

fn is_limit(e: &notify::Error) -> bool {
    matches!(e.kind, ErrorKind::MaxFilesWatch)
        || matches!(os_error(e), Some(Errno::NOSPC | Errno::MFILE))
}

fn explain(e: &notify::Error) -> String {
    if os_error(e) == Some(Errno::MFILE) {
        "too many programs are watching files; raise the limit with: \
         sudo sysctl fs.inotify.max_user_instances=1024"
            .into()
    } else if is_limit(e) {
        "the folder has more subfolders than the system lets programs watch; raise the limit \
         with: sudo sysctl fs.inotify.max_user_watches=1048576"
            .into()
    } else {
        e.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use holo_local::{HydrateError, HydrationRequest, HydrationSink};
    use notify::{
        EventKind,
        event::{AccessKind, CreateKind, Flag},
    };

    use super::*;

    #[derive(Default)]
    struct Log(Mutex<Vec<LocalEvent>>);

    impl CallbackHandler for Log {
        fn hydrate(
            &self,
            _: HydrationRequest,
            _: &mut dyn HydrationSink,
        ) -> Result<(), HydrateError> {
            unreachable!()
        }
        fn notify(&self, event: LocalEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    impl Log {
        fn take(&self) -> Vec<LocalEvent> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
        fn wait_for_stop(&self) -> String {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                for e in self.take() {
                    if let LocalEvent::WatcherStopped(why) = e {
                        return why;
                    }
                }
                assert!(std::time::Instant::now() < deadline, "never stopped");
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn sink(root: &Path, log: &Arc<Log>) -> Sink {
        control::init_root(root).unwrap();
        let real = fs::canonicalize(root).unwrap();
        Sink {
            root: root.to_owned(),
            folder: folder_id(&real).unwrap(),
            real,
            handler: log.clone(),
            stopped: AtomicBool::new(false),
        }
    }

    #[test]
    fn events_are_filtered_mapped_and_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        fs::create_dir(dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), &link).unwrap();
        let log = Arc::new(Log::default());
        let s = sink(&link, &log);

        let mut ev = Event::new(EventKind::Create(CreateKind::File));
        for p in ["a", "a", ".holo/tmp/x", ".holo/root", ".q.holo-tmp", "d/b"] {
            ev = ev.add_path(s.real.join(p));
        }
        s.event(ev);
        let got = log.take();
        assert!(
            matches!(&got[..], [LocalEvent::Changed(p)] if *p == [link.join("a"), link.join("d/b")]),
            "{got:?}"
        );

        s.event(Event::new(EventKind::Access(AccessKind::Read)).add_path(s.real.join("a")));
        s.event(Event::new(EventKind::Create(CreateKind::File)).add_path(s.real.join(".holo/tmp")));
        assert!(log.take().is_empty());

        s.event(Event::new(EventKind::Other).set_flag(Flag::Rescan));
        assert!(matches!(&log.take()[..], [LocalEvent::Rescan]));
    }

    #[test]
    fn running_out_of_watches_names_the_setting() {
        for e in [
            notify::Error::new(ErrorKind::MaxFilesWatch),
            notify::Error::io(io::Error::from(Errno::NOSPC)),
        ] {
            assert!(is_limit(&e));
            assert!(explain(&e).contains("fs.inotify.max_user_watches"));
        }
        let e = notify::Error::io(io::Error::from(Errno::MFILE));
        assert!(is_limit(&e) && explain(&e).contains("max_user_instances"));
    }

    #[test]
    fn losing_the_root_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let log = Arc::new(Log::default());
        let s = sink(&root, &log);
        assert!(s.check_root());
        // Unmounted: the folder is there, but it isn't ours.
        fs::rename(root.join(".holo"), dir.path().join("elsewhere")).unwrap();
        assert!(!s.check_root());
        assert!(!s.check_root());
        assert!(matches!(&log.take()[..], [LocalEvent::WatcherStopped(_)]));
    }

    #[test]
    fn root_replaced_by_another_folder_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        control::init_root(&root).unwrap();
        let log = Arc::new(Log::default());
        let _c = start(&root, log.clone(), Duration::from_millis(20)).unwrap();
        fs::rename(&root, dir.path().join("old")).unwrap();
        control::init_root(&root).unwrap();
        assert!(log.wait_for_stop().contains("no longer there"));
    }
}
