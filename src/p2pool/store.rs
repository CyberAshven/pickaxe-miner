//! P2Pool's share-chain stores on disk, and which build each belongs to.
//!
//! A P2Pool does not open a store that a newer one has added a table to. So
//! each build keeps its own: the store in use, and beside it, as
//! `<store>.previous`, the one of the build before. `hand_over` readies the
//! store for the build that starts next, whether the update worker swaps it
//! in, goes back from it, or somebody installed it by hand.
//!
//! Each folder names its build in a file of its own (`LABEL`). The label moves
//! with the folder, so a Pickaxe that is stopped at any point leaves nothing
//! behind that says something else than the disk does. RocksDB passes over
//! file names it does not know.

use super::autoupdate::Build;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// The file in a store's folder that names its build.
const LABEL: &str = "pickaxe-build.json";
/// Seconds a store lies aside once a build has answered without it.
const KEEP_ASIDE: u64 = 86_400;
/// How long a P2Pool may still need to close the store: its grace and the
/// kill after it.
const CLOSING: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
struct Label {
    /// The build that ran on the store last, or is about to.
    build: Build,
    /// Unix seconds when a build first answered while this store lay aside.
    aside_since: Option<u64>,
}

impl Label {
    fn of(build: &Build) -> Self {
        Self {
            build: build.clone(),
            aside_since: None,
        }
    }
}

/// Where the store of the build before lies: `<store>.previous`.
pub fn aside_path(store: &Path) -> PathBuf {
    beside(store, ".previous")
}

/// A store in the making. Nothing in it counts yet.
fn partial_path(store: &Path) -> PathBuf {
    beside(store, ".previous.partial")
}

/// A store on its way out. Nothing in it counts any more.
fn old_path(store: &Path) -> PathBuf {
    beside(store, ".previous.old")
}

/// The store while it changes places with the one aside.
fn moving_path(store: &Path) -> PathBuf {
    beside(store, ".previous.moving")
}

/// `path` with `ending` after its name.
fn beside(path: &Path, ending: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(ending);
    PathBuf::from(name)
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn label(store: &Path) -> Option<Label> {
    let text = std::fs::read_to_string(store.join(LABEL)).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_label(store: &Path, label: &Label) -> Result<(), String> {
    step(store)?;
    let text = serde_json::to_string_pretty(label).map_err(|error| error.to_string())?;
    super::write_atomically(&store.join(LABEL), text.as_bytes())
}

pub fn belongs(store: &Path, build: &Build) -> bool {
    label(store).is_some_and(|label| label.build.same(build))
}

/// Comes before each change on the disk. A test stops or fails them in turn.
#[cfg(not(test))]
pub(super) fn step(_: &Path) -> Result<(), String> {
    Ok(())
}
#[cfg(test)]
pub(super) use tests::step;

/// Runs one change on the disk and names `path` when it fails.
fn change<T>(path: &Path, run: impl FnOnce() -> std::io::Result<T>) -> Result<T, String> {
    step(path)?;
    run().map_err(|error| format!("{}: {error}", path.display()))
}

fn rename(from: &Path, to: &Path) -> Result<(), String> {
    change(from, || std::fs::rename(from, to))
}

/// Deletes what is at `path`, a store in the making or on its way out.
fn clear(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Err(_) => Ok(()),
        Ok(meta) if !meta.is_dir() => change(path, || std::fs::remove_file(path)),
        Ok(_) => {
            #[cfg(test)]
            tests::half_deleted(path)?;
            change(path, || std::fs::remove_dir_all(path))
        }
    }
}

/// Deletes `folder`, which is `store` or lies beside it. It loses its name
/// first, so half of one is never there to go back to. Files that cannot be
/// deleted do not stop this change, nor the way back from it. `tidy` tries them
/// again and says so; while they lie there, no other store is deleted, and an
/// update that needs the place aside is called off.
fn drop_store(store: &Path, folder: &Path) -> Result<(), String> {
    if exists(folder) {
        let old = old_path(store);
        clear(&old)?;
        rename(folder, &old)?;
        let _ = clear(&old);
    }
    Ok(())
}

/// Readies `store` for the build `to`, with no P2Pool running.
///
/// What: when the store of `to` lies aside, the two change places. Otherwise
/// the store that is there goes aside first: a copy, and `to` runs on with the
/// store, or, when its label names another store format than `to`, the store
/// itself, and `to` starts with an empty one. `fresh` says whether it does so
/// too when one of the two formats is unknown.
/// Why: P2Pool refuses a store of another format. It is a copy also when both
/// name the same one, because the number does not cover everything: the P2Pool
/// of 31 December 2026 kept format 15 and added a table, and the program before
/// it does not open a store that has one table more.
/// Look here if: after an update, a rollback or a power cut P2Pool ends with
/// "Column families not opened", or shares are missing.
///
/// `from` is the build that ran last; a store without a label is taken as its
/// own. When this fails, the store is the one it was, and `from` can go on
/// with it.
pub fn hand_over(store: &Path, from: &Build, to: &Build, fresh: bool) -> Result<(), String> {
    wait_until_closed(store, to)?;
    let (aside, partial) = (aside_path(store), partial_path(store));
    let whole = put_back(store, from);
    if belongs(store, to) {
        return Ok(());
    }
    whole?;
    if belongs(&aside, to) {
        return exchange(store, to);
    }
    let had = exists(store);
    if had && label(store).is_none() {
        write_label(store, &Label::of(from))?;
        if belongs(store, to) {
            return Ok(());
        }
    }
    let format = label(store).and_then(|label| label.build.store_format);
    let empty = match (format, to.store_format) {
        (Some(format), Some(next)) => format != next,
        _ => fresh,
    };
    let copied = had && !empty;
    clear(&partial)?;
    let made = if copied {
        copy(store, &partial)
    } else {
        change(&partial, || std::fs::create_dir(&partial))
            .and_then(|()| write_label(&partial, &Label::of(to)))
    };
    if let Err(error) = made {
        // A full disk gets its space back.
        let _ = clear(&partial);
        return Err(error);
    }
    if had {
        drop_store(store, &aside)?;
    }
    if copied {
        rename(&partial, &aside)?;
        return write_label(store, &Label::of(to));
    }
    if had {
        rename(store, &aside)?;
    }
    let placed = rename(&partial, store);
    if placed.is_err() && had {
        let _ = rename(&aside, store);
    }
    placed
}

/// Ends a change of places that was cut short, by a stop or because a folder
/// could not be renamed. P2Pool makes a store where it finds none, so one
/// without a label, while the one of the build that `ran` still lies there,
/// is a new one and gives way.
fn put_back(store: &Path, ran: &Build) -> Result<(), String> {
    let (aside, moving) = (aside_path(store), moving_path(store));
    let new = exists(store) && label(store).is_none();
    if exists(&moving) {
        if new || !exists(store) {
            drop_store(store, store)?;
            return rename(&moving, store);
        }
        if !exists(&aside) {
            return rename(&moving, &aside);
        }
    } else if new && belongs(&aside, ran) {
        return exchange(store, ran);
    }
    Ok(())
}

/// The store and the one aside, which is `to`'s, change places.
fn exchange(store: &Path, to: &Build) -> Result<(), String> {
    let (aside, moving) = (aside_path(store), moving_path(store));
    // It no longer lies aside, and its day starts again when it does.
    write_label(&aside, &Label::of(to))?;
    let had = exists(store);
    if had {
        drop_store(store, &moving)?;
        rename(store, &moving)?;
    }
    if let Err(error) = rename(&aside, store) {
        if had {
            let _ = rename(&moving, store);
        }
        return Err(error);
    }
    if had {
        // `to` has its store. `put_back` tries this again.
        let _ = rename(&moving, &aside);
    }
    Ok(())
}

/// What: `from` copied to the new folder `to`, its `.sst` and `.blob` files
/// as hard links where the file system has them.
/// Why: these files hold nearly the whole store, and RocksDB never changes
/// one once it is written, so a link takes neither time nor space; RocksDB's
/// own checkpoints are made the same way. The files beside them (`MANIFEST`,
/// `CURRENT`, the write-ahead log) do change and need a copy of their own. Its
/// diary (`LOG`) and its lock are left out.
/// Look here if: an update takes long while P2Pool is down, or a store that
/// was put back does not open.
fn copy(from: &Path, to: &Path) -> Result<(), String> {
    change(to, || std::fs::create_dir(to))?;
    let entries = std::fs::read_dir(from).and_then(Iterator::collect::<Result<Vec<_>, _>>);
    for entry in entries.map_err(|error| format!("{}: {error}", from.display()))? {
        let (path, target) = (entry.path(), to.join(entry.file_name()));
        if path.is_dir() {
            copy(&path, &target)?;
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("LOG") || name == "LOCK" {
            continue;
        }
        let never_changes = name.ends_with(".sst") || name.ends_with(".blob");
        change(&target, || {
            if never_changes && std::fs::hard_link(&path, &target).is_ok() {
                return Ok(());
            }
            std::fs::copy(&path, &target)?;
            std::fs::OpenOptions::new()
                .append(true)
                .open(&target)?
                .sync_all()
        })?;
    }
    Ok(())
}

/// Labels what Pickaxe v0.0.9 left, which knew no labels.
///
/// What: the last build was installed at `last`, and `ran` is the one that ran
/// since; `older` is the one before it, installed at `first`. A store that
/// nobody has opened since `last` is `older`'s, any other one is `ran`'s. The
/// one aside is `older`'s too, unless it has the other one already or never
/// opened this one; then nobody knows whose it is, and no build gets it.
/// Why: after an update by hand before the first start with this version, the
/// new build would take the store for its own and leave no way back. And
/// v0.0.9 left the store of the build before last aside when two updates came
/// within a day.
/// Look here if: a rollback right after an update of Pickaxe fails.
pub fn label_old(
    store: &Path,
    (older, first): (&Build, u64),
    (ran, last): (&Build, u64),
) -> Result<(), String> {
    let aside = aside_path(store);
    if label(&aside).is_some() {
        return Ok(());
    }
    let unknown = Build::default();
    let (here, beside) = if exists(store) && !opened_since(store, last) {
        (older, &unknown)
    } else if opened_since(&aside, first) {
        (ran, older)
    } else {
        (ran, &unknown)
    };
    // The one aside last: until it has its label, this is done again.
    for (folder, build) in [(store, here), (&aside, beside)] {
        if exists(folder) && label(folder).is_none() {
            write_label(folder, &Label::of(build))?;
        }
    }
    Ok(())
}

/// Whether a P2Pool has opened the store since `time` (Unix seconds): RocksDB
/// writes `CURRENT` anew each time it opens one.
fn opened_since(store: &Path, time: u64) -> bool {
    std::fs::metadata(store.join("CURRENT"))
        .and_then(|current| current.modified())
        .ok()
        .and_then(|opened| opened.duration_since(UNIX_EPOCH).ok())
        .is_some_and(|opened| opened.as_secs() >= time)
}

/// Deletes the store aside once a build has answered for a day without it.
/// Called while P2Pool answers and no update is under way.
pub fn tidy(store: &Path, now: u64) -> Result<(), String> {
    let aside = aside_path(store);
    // What a stop left half made or half deleted.
    clear(&partial_path(store))?;
    clear(&old_path(store))?;
    if !exists(&aside) {
        return Ok(());
    }
    let mut known = label(&aside).unwrap_or_default();
    match known.aside_since {
        Some(since) if now.saturating_sub(since) >= KEEP_ASIDE => drop_store(store, &aside),
        Some(_) => Ok(()),
        None => {
            known.aside_since = Some(now);
            write_label(&aside, &known)
        }
    }
}

/// Waits until no P2Pool has the store open, if `build` needs another one.
///
/// What: asks for the lock that RocksDB holds on an open store.
/// Why: a Pickaxe killed by force leaves its P2Pool behind for some seconds,
/// on macOS for good, and a store that is written to cannot be copied.
/// Look here if: P2Pool does not start after Pickaxe was killed.
fn wait_until_closed(store: &Path, build: &Build) -> Result<(), String> {
    if belongs(store, build) {
        return Ok(());
    }
    let until = Instant::now() + CLOSING;
    while is_open(&store.join("LOCK")) {
        if Instant::now() >= until {
            return Err(format!("another P2Pool still runs on {}", store.display()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

#[cfg(unix)]
fn is_open(lock: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock)
    else {
        return false;
    };
    // SAFETY: `flock` is a plain C structure of numbers, for which zero is a
    // value, and `fcntl` only reads and writes the one it is given. F_GETLK
    // takes no lock, it says who would be in the way of one.
    unsafe {
        let mut asked: libc::flock = std::mem::zeroed();
        asked.l_type = libc::F_WRLCK as _;
        asked.l_whence = libc::SEEK_SET as _;
        let free: libc::c_short = libc::F_UNLCK as _;
        libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut asked) == 0 && asked.l_type != free
    }
}

/// RocksDB opens its lock on Windows so that nobody else can open it.
#[cfg(not(unix))]
fn is_open(lock: &Path) -> bool {
    let opened = std::fs::OpenOptions::new().write(true).open(lock);
    opened.is_err_and(|error| error.kind() != std::io::ErrorKind::NotFound)
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::test_dir;
    use super::*;
    use std::cell::Cell;

    /// What happens at a change on the disk.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub(in super::super) enum Fault {
        /// Pickaxe is stopped before it.
        Stop,
        /// It fails, and so do the changes after it, this many together.
        Fail(u32),
        /// What lost its name cannot be deleted, however often.
        Undeletable,
    }

    thread_local! {
        /// The fault and how many changes go well before it.
        static NEXT: Cell<Option<(Fault, usize)>> = const { Cell::new(None) };
    }

    pub(in super::super) fn step(path: &Path) -> Result<(), String> {
        let Some((fault, good)) = NEXT.get() else {
            return Ok(());
        };
        if good > 0 {
            NEXT.set(Some((fault, good - 1)));
            return Ok(());
        }
        match fault {
            Fault::Stop => std::panic::resume_unwind(Box::new("stopped")),
            Fault::Undeletable if path.to_string_lossy().ends_with(".previous.old") => {
                Err(format!("{}: permission denied", path.display()))
            }
            Fault::Undeletable => Ok(()),
            Fault::Fail(times) => {
                NEXT.set((times > 1).then_some((Fault::Fail(times - 1), 0)));
                Err(format!("{}: no space left", path.display()))
            }
        }
    }

    /// A folder is deleted file by file.
    pub(super) fn half_deleted(folder: &Path) -> Result<(), String> {
        step(folder)?;
        let _ = std::fs::remove_file(folder.join("CURRENT"));
        Ok(())
    }

    /// Runs `what` with `fault` after `good` changes. None when it was stopped.
    /// The flag says whether the fault came at all.
    pub(in super::super) fn with<T>(
        fault: Fault,
        good: usize,
        what: impl FnOnce() -> T,
    ) -> (Option<T>, bool) {
        NEXT.set(Some((fault, good)));
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(what)).ok();
        let came = done.is_none() || NEXT.get().is_none_or(|(left, _)| left != fault);
        NEXT.set(None);
        (done, came)
    }

    pub(in super::super) fn build(name: &str) -> Build {
        Build {
            tag: "v0.0.1".into(),
            sha256: name.repeat(64),
            store_format: None,
        }
    }

    /// A stand-in for P2Pool on a store: `a` knows 15 tables, the others one
    /// more. It adds its tables and a share, and does not open a store with a
    /// table it does not know, or half of one. Gives the shares in the store.
    pub(in super::super) fn run(name: &str, store: &Path) -> Result<String, String> {
        std::fs::create_dir_all(store).unwrap();
        let read = |file: &str| std::fs::read_to_string(store.join(file)).unwrap_or_default();
        let (had, known) = (read("MANIFEST"), if name == "a" { 15 } else { 16 });
        if had.is_empty() != read("CURRENT").is_empty() {
            return Err("half a store".into());
        }
        if had.parse().unwrap_or(0) > known {
            return Err(format!("column families not opened: {had} tables"));
        }
        let shares = format!("{}{name}", read("1.log"));
        std::fs::write(store.join("MANIFEST"), known.to_string()).unwrap();
        std::fs::write(store.join("CURRENT"), "MANIFEST").unwrap();
        std::fs::write(store.join("1.log"), &shares).unwrap();
        Ok(shares)
    }

    fn give(store: &Path, from: &str, to: &str, empty: bool) -> Result<(), String> {
        hand_over(store, &build(from), &build(to), empty)
    }

    /// `run`, with a mark that the shares of a store made later do not have.
    fn run_marked(name: &str, store: &Path) -> String {
        let shares = format!("{}!", run(name, store).unwrap());
        std::fs::write(store.join("1.log"), &shares).unwrap();
        shares
    }

    /// A store on which `a` ran and, when the way `back` is tried, `b` after
    /// it. With it who runs, who is next, and the shares of both.
    fn begin(back: bool, empty: bool) -> (PathBuf, [(&'static str, String); 2]) {
        let store = test_dir("store").join("store-chipnet-mini.db");
        give(&store, "a", "a", false).unwrap();
        let a = ("a", run_marked("a", &store));
        if !back {
            return (store, [a, ("b", String::new())]);
        }
        give(&store, "a", "b", empty).unwrap();
        let b = ("b", run_marked("b", &store));
        (store, [b, a])
    }

    /// Each of the two gets the store in turn, opens it and has its shares.
    fn both_go_on(store: &Path, [first, second]: &[(&str, String); 2], at: &str) {
        let mut ran = second.0;
        for (name, shares) in [first, second, first] {
            give(store, ran, name, false).unwrap();
            let has = run(name, store).unwrap_or_else(|error| panic!("{at}: {name}: {error}"));
            assert!(has.starts_with(shares.as_str()), "{at}: {name} has {has}");
            ran = name;
        }
        assert!(!moving_path(store).exists(), "{at}");
        std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
    }

    const WAYS: [(bool, bool); 4] = [(false, false), (false, true), (true, false), (true, true)];

    // What: Pickaxe is stopped at each change on the disk, and at each one of
    // the start after it, while `a`'s store goes to `b` and while it goes back.
    // Why: a power cut comes when it wants, and each build must find a store
    // that it opens, with all its shares.
    // Look here if: P2Pool does not start after a power cut in an update.
    #[test]
    fn stopped_at_any_point_each_build_still_finds_its_own_store() {
        for (back, empty) in WAYS {
            for first in 0.. {
                let mut hit = false;
                for second in 0.. {
                    let (store, [from, to]) = begin(back, empty);
                    let at = format!("back {back}, empty {empty}, {first}, {second}");
                    let go = || give(&store, from.0, to.0, empty);
                    (_, hit) = with(Fault::Stop, first, go);
                    let (_, again) = with(Fault::Stop, second, go);
                    both_go_on(&store, &[to, from], &at);
                    if !again {
                        break;
                    }
                }
                if !hit {
                    assert!(first > 3, "{first} changes");
                    break;
                }
            }
        }
    }

    // What: each change on the disk fails, alone and with the one after it, as
    // on a full disk or with a folder that Windows holds open.
    // Why: after an error the build before runs on, so it needs the store it
    // had. When not even that could be put back, P2Pool makes a new one, and
    // the next change of builds must find the old one again.
    // Look here if: P2Pool stays down after an update that could not be made.
    #[test]
    fn a_change_that_fails_leaves_the_store_to_the_build_before() {
        for (back, empty) in WAYS {
            for times in [1, 2] {
                for good in 0.. {
                    let (store, [from, to]) = begin(back, empty);
                    let at = format!("back {back}, empty {empty}, {times} after {good}");
                    let (done, came) = with(Fault::Fail(times), good, || {
                        give(&store, from.0, to.0, empty)
                    });
                    let runs = if done.unwrap().is_ok() { &to } else { &from };
                    if times == 1 || exists(&store) {
                        assert!(belongs(&store, &build(runs.0)), "{at}");
                    }
                    run(runs.0, &store).unwrap_or_else(|error| panic!("{at}: {error}"));
                    let next = if runs.0 == to.0 {
                        [from, to]
                    } else {
                        [to, from]
                    };
                    both_go_on(&store, &next, &at);
                    if !came {
                        break;
                    }
                }
            }
        }
    }

    // What: a third build comes, and the copy for it cannot be made.
    // Why: the running build goes on, and the way back to the one before it
    // must still be there.
    // Look here if: a full disk takes the store of the build before.
    #[test]
    fn what_lies_aside_goes_only_once_the_next_copy_is_whole() {
        let (store, _) = begin(true, false);
        let (done, _) = with(Fault::Fail(1), 2, || give(&store, "b", "c", false));
        let error = done.unwrap().unwrap_err();
        assert!(error.contains(".previous.partial"), "{error}");
        assert!(belongs(&store, &build("b")) && belongs(&aside_path(&store), &build("a")));
        assert!(!partial_path(&store).exists());
        give(&store, "b", "c", false).unwrap();
        assert!(belongs(&store, &build("c")) && belongs(&aside_path(&store), &build("b")));
        std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
        // Once it has lost its name it is gone, so files of it that cannot be
        // deleted are no reason to call the change off.
        for good in 0.. {
            let (store, _) = begin(true, false);
            let (done, came) = with(Fault::Fail(1), good, || give(&store, "b", "c", false));
            let error = done.unwrap().err().unwrap_or_default();
            let old = old_path(&store).display().to_string();
            assert!(!error.contains(&old), "{good}: {error}");
            std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
            if !came {
                assert!(good > 5, "{good} changes");
                break;
            }
        }
    }

    // What: files of a store that went cannot be deleted, at any try.
    // Why: each way back asked for them to go first, so P2Pool stayed on a
    // build that did not answer.
    // Look here if: going back fails with ".previous.old" in the error.
    #[test]
    fn files_that_cannot_be_deleted_do_not_block_the_way_back() {
        let (store, _) = begin(true, false);
        let give = |from, to| {
            let (done, _) = with(Fault::Undeletable, 0, || give(&store, from, to, false));
            done.unwrap()
        };
        give("b", "c").unwrap();
        assert!(belongs(&store, &build("c")) && exists(&old_path(&store)));
        give("c", "b").unwrap();
        assert_eq!(run("b", &store).as_deref(), Ok("a!b!b"));
        // The place for the next one is taken until `tidy` has cleared it.
        assert!(give("b", "d").unwrap_err().contains(".previous.old"));
        assert!(belongs(&store, &build("b")) && belongs(&aside_path(&store), &build("c")));
        tidy(&store, 5).unwrap();
        give("b", "d").unwrap();
        std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
    }

    // What: two builds whose releases name their store formats, or do not.
    // Why: P2Pool refuses a store of another format, and a build that comes in
    // by hand may name none.
    // Look here if: P2Pool stays down after an update to a new store format.
    #[test]
    fn a_build_with_another_store_format_starts_with_an_empty_store() {
        let named = |name: &str, store_format| Build {
            store_format,
            ..build(name)
        };
        for (old, new, fresh, shares) in [
            (Some(14), Some(14), true, "ab"),
            (Some(14), Some(15), false, "b"),
            (Some(14), None, false, "ab"),
            (Some(14), None, true, "b"),
            (None, Some(14), false, "ab"),
            (None, Some(14), true, "b"),
        ] {
            let home = test_dir("store-formats");
            let store = home.join("store-chipnet-mini.db");
            let (a, b) = (named("a", old), named("b", new));
            hand_over(&store, &a, &a, false).unwrap();
            run("a", &store).unwrap();
            // The label of the store says its format, not who ran last.
            hand_over(&store, &build("c"), &b, fresh).unwrap();
            assert_eq!(run("b", &store).as_deref(), Ok(shares), "{old:?} {new:?}");
            hand_over(&store, &b, &a, false).unwrap();
            assert_eq!(run("a", &store).as_deref(), Ok("aa"), "{old:?} {new:?}");
            std::fs::remove_dir_all(home).unwrap();
        }
    }

    // What: what a copy holds, and what the next build does to the store.
    // Why: RocksDB writes new files and removes old ones, but goes on writing
    // in MANIFEST and the write-ahead log; a link to one of those would change
    // with it.
    // Look here if: the copy shows what the next build wrote, or takes as much
    // space as the store.
    #[test]
    fn a_copy_shares_the_large_files_and_nothing_that_changes() {
        let home = test_dir("store-copy");
        let store = home.join("store-chipnet-mini.db");
        let aside = aside_path(&store);
        give(&store, "b", "a", false).unwrap();
        std::fs::create_dir_all(store.join("archive")).unwrap();
        let files = [
            ("000007.sst", "shares"),
            ("000009.blob", "blocks"),
            ("MANIFEST-000005", "15 tables"),
            ("CURRENT", "MANIFEST-000005"),
            ("000012.log", "newest share"),
            ("archive/000003.log", "older share"),
        ];
        for (name, text) in files {
            std::fs::write(store.join(name), text).unwrap();
        }
        for name in ["LOG", "LOG.old.1767000000000000", "LOCK"] {
            std::fs::write(store.join(name), "diary").unwrap();
        }
        give(&store, "a", "b", false).unwrap();
        #[cfg(unix)]
        for (name, _) in files {
            use std::os::unix::fs::MetadataExt;
            let links = std::fs::metadata(store.join(name)).unwrap().nlink();
            let shared = name.ends_with(".sst") || name.ends_with(".blob");
            assert_eq!(links, if shared { 2 } else { 1 }, "{name}");
        }
        for name in ["MANIFEST-000005", "000012.log"] {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(store.join(name))
                .unwrap();
            file.write_all(b", mined_payloads").unwrap();
        }
        std::fs::remove_file(store.join("000007.sst")).unwrap();
        for (name, text) in files {
            let kept = std::fs::read_to_string(aside.join(name)).unwrap();
            assert_eq!(kept, text, "{name}");
        }
        assert!(!aside.join("LOG").exists() && !aside.join("LOCK").exists());
        assert!(!aside.join("LOG.old.1767000000000000").exists());
        assert!(belongs(&store, &build("b")) && belongs(&aside, &build("a")));
        std::fs::remove_dir_all(home).unwrap();
    }

    // What: the day a store lies aside counts from the first answer of the
    // build that runs, and starts again when the stores change places.
    // Why: a build that never answered is no reason to delete the way back.
    // Look here if: the store aside goes too early or never.
    #[test]
    fn the_store_aside_goes_a_day_after_a_build_first_answered() {
        let home = test_dir("store-tidy");
        let store = home.join("store-chipnet-mini.db");
        let aside = aside_path(&store);
        tidy(&store, 5).unwrap();
        give(&store, "b", "a", false).unwrap();
        give(&store, "a", "b", false).unwrap();
        tidy(&store, 1000).unwrap();
        tidy(&store, 1000 + KEEP_ASIDE - 1).unwrap();
        // A clock that stepped back is no panic and deletes nothing.
        tidy(&store, 10).unwrap();
        assert!(belongs(&aside, &build("a")));
        // `a` runs again: now `b`'s has its day.
        give(&store, "b", "a", false).unwrap();
        tidy(&store, 1000 + KEEP_ASIDE).unwrap();
        assert!(belongs(&aside, &build("b")));
        give(&store, "a", "b", false).unwrap();
        tidy(&store, 5000 + KEEP_ASIDE).unwrap();
        assert!(belongs(&aside, &build("a")));
        tidy(&store, 5000 + 2 * KEEP_ASIDE).unwrap();
        assert!(!aside.exists() && !partial_path(&store).exists());
        assert!(belongs(&store, &build("b")));
        std::fs::remove_dir_all(home).unwrap();
    }

    // What: Pickaxe is stopped while the store aside is deleted after its day.
    // Why: half of it must not be what somebody gets who goes back later.
    // Look here if: P2Pool says that its store is corrupt after a rollback.
    #[test]
    fn half_of_a_deleted_store_is_never_there_to_go_back_to() {
        let (mut whole, mut gone) = (0, 0);
        for good in 0.. {
            let (store, _) = begin(true, false);
            tidy(&store, 1000).unwrap();
            let (_, came) = with(Fault::Stop, good, || tidy(&store, 1000 + KEEP_ASIDE));
            give(&store, "b", "a", false).unwrap();
            match run("a", &store) {
                Ok(shares) => {
                    assert_eq!(shares, "a!a");
                    whole += 1;
                }
                Err(error) => {
                    assert!(error.contains("not opened"), "{good}: {error}");
                    gone += 1;
                }
            }
            tidy(&store, 5000).unwrap();
            assert!(!old_path(&store).exists());
            std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
            if !came {
                break;
            }
        }
        assert!(whole > 0 && gone > 1, "{whole} whole, {gone} gone");
    }

    /// Makes the store look as if P2Pool opened it at `time` the last time.
    pub(in super::super) fn opened_at(store: &Path, time: u64) {
        let mut options = std::fs::File::options();
        let current = options.write(true).open(store.join("CURRENT")).unwrap();
        let time = UNIX_EPOCH + Duration::from_secs(time);
        current.set_modified(time).unwrap();
    }

    // What: stores that Pickaxe v0.0.9 left, which wrote no labels. "b" was
    // installed at 100 and "c" after it at 200.
    // Why: no build may get one that it cannot open, and the first start with
    // this version must not take the store aside for one that nobody needs.
    // Look here if: a rollback right after an update of Pickaxe fails.
    #[test]
    fn stores_without_a_label_go_to_the_builds_that_left_them() {
        let home = test_dir("store-unlabelled");
        let store = home.join("store-chipnet-mini.db");
        let aside = aside_path(&store);
        let (first, last) = (100, 200);
        // When each was opened last, and whose the two are. 0: not there.
        for (here, beside, owners) in [
            // "c" was swapped in and took the store of "b" aside.
            (200, 100, (Some("c"), Some("b"))),
            (210, 199, (Some("c"), Some("b"))),
            // "c" was swapped in and left the one aside, which is older.
            (210, 99, (Some("c"), None)),
            // "c" came by hand and never ran: the store is that of "b".
            (199, 99, (Some("b"), None)),
            (199, 150, (Some("b"), None)),
            // Pickaxe was stopped before "c" made its store.
            (0, 150, (None, Some("b"))),
            // Only one store.
            (199, 0, (Some("b"), None)),
            (200, 0, (Some("c"), None)),
        ] {
            for (folder, opened) in [(&store, here), (&aside, beside)] {
                let _ = std::fs::remove_dir_all(folder);
                if opened > 0 {
                    run("a", folder).unwrap();
                    opened_at(folder, opened);
                }
            }
            label_old(&store, (&build("b"), first), (&build("c"), last)).unwrap();
            let owner = |folder: &Path| {
                let known = label(folder)?.build;
                ["b", "c"].into_iter().find(|name| known.same(&build(name)))
            };
            assert_eq!((owner(&store), owner(&aside)), owners, "{here} {beside}");
            // Stopped before one label was written, it is done again.
            for (folder, opened) in [(&store, here), (&aside, beside)] {
                let _ = std::fs::remove_file(folder.join(LABEL));
                if opened > 0 {
                    opened_at(folder, opened);
                }
            }
            let go = || label_old(&store, (&build("b"), first), (&build("c"), last));
            let (_, _) = with(Fault::Stop, 1, go);
            go().unwrap();
            assert_eq!((owner(&store), owner(&aside)), owners, "{here} {beside}");
            // Whatever has a label now keeps it.
            assert_eq!(label(&aside).is_some(), beside > 0);
            if beside > 0 {
                label_old(&store, (&build("x"), 0), (&build("y"), 0)).unwrap();
                assert_eq!((owner(&store), owner(&aside)), owners);
            }
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    /// Not a test: the test below starts this one as a process of its own, to
    /// hold a lock as the P2Pool of a killed Pickaxe does. One that this
    /// process held would not count.
    #[cfg(unix)]
    #[test]
    fn holds_the_lock_it_is_given() {
        use std::os::fd::AsRawFd;
        let Ok(lock) = std::env::var("PICKAXE_TEST_HOLD_LOCK") else {
            return;
        };
        let file = std::fs::File::create(&lock).unwrap();
        // SAFETY: as in `is_open`; this one takes the lock.
        unsafe {
            let mut wanted: libc::flock = std::mem::zeroed();
            wanted.l_type = libc::F_WRLCK as _;
            assert_eq!(libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &wanted), 0);
        }
        std::fs::write(format!("{lock}.held"), b"").unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }

    // What: another process has the store open, as RocksDB does.
    // Why: a store that is written to cannot be copied.
    // Look here if: P2Pool does not start after Pickaxe was killed.
    #[cfg(unix)]
    #[test]
    fn a_store_that_is_open_is_waited_for() {
        let (store, _) = begin(false, false);
        let (lock, held) = (store.join("LOCK"), store.join("LOCK.held"));
        assert!(!is_open(&lock), "nobody has it open");
        let name = "p2pool::store::tests::holds_the_lock_it_is_given";
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env("PICKAXE_TEST_HOLD_LOCK", &lock)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while !held.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(is_open(&lock));
        // The build that has it needs no other one.
        give(&store, "a", "a", false).unwrap();
        let waiting = store.clone();
        let waits = std::thread::spawn(move || give(&waiting, "a", "b", false));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waits.is_finished() && !aside_path(&store).exists());
        child.kill().unwrap();
        child.wait().unwrap();
        waits.join().unwrap().unwrap();
        assert!(belongs(&store, &build("b")) && belongs(&aside_path(&store), &build("a")));
        std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
    }
}
