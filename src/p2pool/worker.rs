//! The worker that updates a running P2Pool: a thread that runs the
//! decisions of `autoupdate` against the P2Pool in its slot. Every ten
//! minutes, while the running P2Pool answers its API, it looks for a newer
//! release. A signed one is downloaded and unpacked beside the running
//! version, then swapped in, and rolled back when its API does not answer
//! within the health window. `OwnNode` (the window, `stratum-v2 serve` and
//! the service) and `pickaxe p2pool run` start P2Pool through `start_live`,
//! so each of them runs one.
use super::autoupdate::{self, Action, Aside, Build, Offer, Swap, UpdateState};
use super::feed::{Feed, FeedError, GitHub};
use super::launch::Plan;
use super::release::{self, Check, Installed, Release, Verified};
use super::slot::{Slot, Target};
use super::Settings;
use crate::update::release::Version;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How often a swapped-in build is asked whether its API answered.
const HEALTH_POLL: Duration = Duration::from_secs(5);
/// How long dropping a worker waits for its thread to end before leaving
/// it to end by itself.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// What the screens and the status show about live updates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// A new build is installed and swapped in, and not yet judged.
    pub updating: bool,
    /// The last update was rolled back; the next one that settles clears it.
    pub rolled_back: bool,
    /// The sentence about the last update (`UpdateState::last_update`).
    pub last_update: Option<String>,
}

/// What one worker works with.
pub struct Context {
    pub home: PathBuf,
    /// P2Pool's share-chain store. Every swap puts it aside, itself or a copy.
    pub store: PathBuf,
    pub target: Arc<dyn Target>,
    pub feed: Arc<dyn Feed>,
    /// Checks a release before it installs: `release::verify_with`, except
    /// in tests.
    pub verify: fn(&Release, &dyn Feed) -> Result<Verified, String>,
    pub report: Arc<Mutex<Report>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// One step of the worker at `now` (Unix seconds): a health poll while a
/// swap is open, otherwise, while the running P2Pool answers its API, a
/// check for a newer release when auto-update is on. It runs what
/// `autoupdate` decides, saves the state, writes the report, and returns
/// the state with the wait before the next step: 5 s while a swap is open,
/// otherwise `CHECK_EVERY`, or longer when GitHub asks to wait. The wait is
/// `None` only from a worker stopped during the step, which `tick` never is.
pub fn tick(ctx: &Context, state: UpdateState, now: u64) -> (UpdateState, Option<Duration>) {
    let running = AtomicBool::new(false);
    tick_every(ctx, state, now, autoupdate::CHECK_EVERY, &running)
}

/// `tick` with the worker's own interval and its `stop` flag. A worker
/// stopped before an install begins, or before its swap, keeps nothing of
/// the step: installed.json names the running build, the state file keeps
/// at most the swap saved before the download (which the next start drops,
/// since installed.json does not name its build), and the `None` wait ends
/// the thread.
fn tick_every(
    ctx: &Context,
    state: UpdateState,
    now: u64,
    every: Duration,
    stop: &AtomicBool,
) -> (UpdateState, Option<Duration>) {
    // Settings that cannot be read count as auto-update off: nothing
    // installs on a guess.
    let auto_update = Settings::load(&ctx.home).is_ok_and(|settings| settings.auto_update);
    let swap = state.swap.clone();
    let (mut state, actions) = match &swap {
        Some(_) => {
            let (next, actions) = autoupdate::health(&state, ctx.target.api_answered(), now);
            if next.swap.is_none() && actions.is_empty() {
                // Settled: the new build answered.
                lock(&ctx.report).rolled_back = false;
            }
            (next, actions)
        }
        // A new build can only be judged against one that serves: while
        // the running P2Pool has not answered its API (its node syncs, or
        // it is down), nothing is checked, installed or deleted.
        None if !ctx.target.api_answered() => (state, Vec::new()),
        // With no swap open, the store set aside can go once due; during a
        // swap a rollback may still need it.
        None => {
            let (state, mut actions) = autoupdate::housekeeping(&state, now);
            let (state, more) = if auto_update {
                autoupdate::decide(&state, &ctx.target.installed(), offer(ctx), true, now)
            } else {
                (state, Vec::new())
            };
            actions.extend(more);
            (state, actions)
        }
    };
    let mut wait = every;
    for action in actions {
        match action {
            Action::Install {
                release,
                verified,
                set_aside,
            } => {
                if !install(ctx, &mut state, &release, &verified, set_aside, stop) {
                    state.swap = None;
                    return (state, None);
                }
            }
            Action::Rollback { restore_store } => {
                if let Some(swap) = &swap {
                    roll_back(ctx, &mut state, swap, restore_store);
                }
            }
            Action::DeleteAside => delete_aside(ctx, &mut state),
            Action::AskPickaxeUpdate => {
                if let Some(updater) = crate::update::updater() {
                    updater.check_now();
                }
            }
            Action::Wait(asked) => wait = wait.max(asked),
        }
    }
    // The worker carries the state from tick to tick; the file only keeps
    // it across a restart, so a failed write stops nothing.
    let _ = state.save(&ctx.home);
    {
        let mut report = lock(&ctx.report);
        report.updating = state.swap.is_some();
        report.last_update = state.last_update.clone();
    }
    if state.swap.is_some() {
        wait = HEALTH_POLL;
    }
    (state, Some(wait))
}

/// What a check finds: the newest release, verified and sorted.
fn offer(ctx: &Context) -> Offer {
    let release = match release::check_with(&ctx.home, ctx.feed.as_ref()) {
        Ok(Check::Available { release, .. }) => release,
        Ok(Check::UpToDate(_)) => return Offer::UpToDate,
        Err(FeedError::RateLimited(wait)) => return Offer::RateLimited(wait),
        Err(FeedError::Failed(error)) => return Offer::Failed(error),
    };
    match (ctx.verify)(&release, ctx.feed.as_ref()) {
        Ok(verified) => autoupdate::classify(release, verified, Version::running()),
        Err(error) => Offer::Failed(error),
    }
}

/// Downloads and installs the release `decide` chose beside the running
/// one, then swaps it in. A failed download changes nothing that runs:
/// the swap `decide` opened is closed again, and the next check retries.
/// False when `stop` was set before the download began or before the swap:
/// nothing of the install is kept then but its unused version folder.
fn install(
    ctx: &Context,
    state: &mut UpdateState,
    release: &Release,
    verified: &Verified,
    set_aside: bool,
    stop: &AtomicBool,
) -> bool {
    let Some(swap) = state.swap.clone() else {
        return true;
    };
    if stop.load(Ordering::SeqCst) {
        return false;
    }
    // Saved before anything changes, so a Pickaxe killed during the install
    // or the swap finds the swap at its next start: judged with a fresh
    // health window when installed.json names the new build, dropped when
    // it does not. No store is aside yet.
    if let Some(open) = state.swap.as_mut() {
        open.aside = false;
    }
    let _ = state.save(&ctx.home);
    let new = match release::install_verified(&ctx.home, release, verified, ctx.feed.as_ref()) {
        Ok(new) => new,
        Err(error) => {
            state.swap = None;
            state.last_update = Some(format!("P2Pool {} did not download: {error}", release.tag));
            return true;
        }
    };
    if stop.load(Ordering::SeqCst) {
        // Stopped during the download: installed.json names the running
        // build again.
        let _ = release::rollback(&ctx.home);
        return false;
    }
    lock(&ctx.report).updating = true;
    let before = state.clone();
    let mut aside = Aside::Nothing;
    let swapped = ctx.target.replace(new, &mut || {
        aside = autoupdate::put_aside(&ctx.store, set_aside)?;
        // The swap keeps whether a store really went aside: with none, a
        // rollback has nothing to put back. Saved before the new build
        // starts, so a rollback after a restart puts this store back.
        state.taken_over(&ctx.store, &swap, aside != Aside::Nothing);
        let _ = state.save(&ctx.home);
        Ok(())
    });
    if swapped.is_err() {
        // The new build never ran, and the one before it goes on.
        *state = before;
    }
    let moved = aside == Aside::Store;
    match swapped {
        Ok(()) => return true,
        // Stopped during the swap: the slot started nothing, and no build
        // failed. installed.json names the running build again; the swap
        // saved above is dropped at the next start, or judged there when
        // the new build already ran.
        Err(_) if stop.load(Ordering::SeqCst) => {
            if moved {
                let _ = autoupdate::store_restore(&ctx.store);
            }
            let _ = release::rollback(&ctx.home);
        }
        // The slot started the running build again; its store and
        // installed.json go back to it too.
        Err(error) => {
            state.last_update = Some(went_back(ctx, &swap, moved, &error));
            state.swap = None;
            state.failed = Some(swap.to.clone());
            lock(&ctx.report).rolled_back = true;
        }
    }
    if aside != Aside::Nothing {
        // What lay aside before is gone. A copy has no use, since the store is
        // as it was; a store that could not be put back is, at the next start.
        state.aside_since = None;
        if !moved {
            delete_aside(ctx, state);
        }
        let left = moved && autoupdate::exists(&autoupdate::aside_path(&ctx.store));
        state.store(&ctx.store).aside_of = left.then(|| swap.from.clone());
    }
    if stop.load(Ordering::SeqCst) {
        let _ = state.save(&ctx.home);
        return false;
    }
    true
}

/// After the slot could not start `swap`'s new build: puts the store back
/// when it went aside, names the running build in installed.json again,
/// and says so.
fn went_back(ctx: &Context, swap: &Swap, moved: bool, error: &str) -> String {
    let mut text = format!("{} ({error})", swap.did_not_start());
    if moved {
        let running = ctx.target.installed();
        let restored = ctx
            .target
            .replace(running, &mut || autoupdate::store_restore(&ctx.store));
        if let Err(again) = restored {
            text.push_str(&format!(
                "; its share-chain store was not put back: {again}"
            ));
        }
    }
    if let Err(again) = release::rollback(&ctx.home) {
        text.push_str(&format!("; installed.json was not put back: {again}"));
    }
    text
}

/// Goes back to the build before `swap`'s new one, which did not answer,
/// with its store when it went aside. When that fails, the status says why.
fn roll_back(ctx: &Context, state: &mut UpdateState, swap: &Swap, restore_store: bool) {
    // installed.json steps back only while it names the new build; changed
    // meanwhile (a rollback or an install by hand), what it names now runs.
    let previous = match release::installed(&ctx.home) {
        Ok(Some(installed)) if Build::of_installed(&installed).same(&swap.to) => {
            release::rollback(&ctx.home)
        }
        Ok(Some(installed)) => Ok(installed),
        Ok(None) => Err("installed.json is missing".to_owned()),
        Err(error) => Err(error),
    };
    let back = previous.and_then(|previous| {
        let build = Build::of_installed(&previous);
        ctx.target.replace(previous, &mut || {
            if restore_store {
                autoupdate::store_restore(&ctx.store)?;
                state.store(&ctx.store).aside_of = None;
            }
            state.store(&ctx.store).ran = Some(build.clone());
            Ok(())
        })
    });
    match back {
        Ok(()) => lock(&ctx.report).rolled_back = true,
        Err(error) => {
            state.last_update = Some(format!(
                "{} did not start, and going back to {} failed: {error}",
                swap.to.tag, swap.from.tag
            ));
        }
    }
}

/// Deletes the store set aside a day ago by an update that stayed healthy.
fn delete_aside(ctx: &Context, state: &mut UpdateState) {
    let aside = autoupdate::aside_path(&ctx.store);
    match std::fs::remove_dir_all(&aside) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            state.last_update = Some(format!(
                "The old share-chain store {} was not deleted: {error}",
                aside.display()
            ));
        }
    }
}

/// The thread that runs `tick`. Dropping it stops the thread and waits at
/// most 2 s for it to end, then leaves it to end by itself, so a download
/// never holds up a stop (the service has 15 s to stop, and P2Pool itself
/// may take 10 s of them). A stopped thread starts no new install and no
/// swap. A download already under way still finishes or times out in it
/// (each step through the feed waits at most 30 s); its version folder is
/// then left unused, and installed.json and the state file stay as they
/// were.
pub struct Worker {
    stop: Arc<AtomicBool>,
    wake: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Starts the thread. A swap left open is judged at once with a fresh
    /// health window (or dropped, when an install by hand replaced its
    /// build); otherwise the first check comes as soon as P2Pool first
    /// answers its API (the start offers a newer release but installs none
    /// over a running build), then every `every`.
    pub fn start(ctx: Context, every: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (wake, woken) = mpsc::channel();
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("pickaxe-p2pool-update".into())
                .spawn(move || run(&ctx, every, &stop, &woken))
                .ok()
        };
        Self {
            stop,
            wake: Some(wake),
            thread,
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Closing the channel wakes the thread from its wait.
        drop(self.wake.take());
        let Some(thread) = self.thread.take() else {
            return;
        };
        let until = Instant::now() + STOP_WAIT;
        while !thread.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        if thread.is_finished() {
            let _ = thread.join();
        }
    }
}

fn run(ctx: &Context, every: Duration, stop: &AtomicBool, woken: &Receiver<()>) {
    let mut state = resumed(&ctx.home, unix_now());
    if state.swap.is_none() {
        while !ctx.target.api_answered() {
            if !matches!(
                woken.recv_timeout(HEALTH_POLL),
                Err(RecvTimeoutError::Timeout)
            ) {
                return;
            }
        }
    }
    let mut wait = Duration::ZERO;
    while let Err(RecvTimeoutError::Timeout) = woken.recv_timeout(wait) {
        let (next, after) = tick_every(ctx, state, unix_now(), every, stop);
        let Some(after) = after else {
            return;
        };
        state = next;
        wait = after;
    }
}

/// The saved state as a worker starts. A swap left open gets a fresh
/// health window, unless installed.json no longer names its new build: an
/// install by hand or at start replaced it, so that swap is dropped and the
/// file saved, with nothing marked failed.
fn resumed(home: &Path, now: u64) -> UpdateState {
    let mut state = autoupdate::resume(UpdateState::load(home), now);
    let superseded = match (&state.swap, release::installed(home)) {
        (Some(swap), Ok(Some(installed))) => !Build::of_installed(&installed).same(&swap.to),
        _ => false,
    };
    if superseded {
        // A store it set aside goes after a day, as after a healthy update.
        if state.swap.as_ref().is_some_and(|swap| swap.aside) {
            state.aside_since.get_or_insert(now);
        }
        state.swap = None;
        let _ = state.save(home);
    }
    state
}

/// Readies the share-chain store for `installed`, before it starts and with
/// no P2Pool running.
///
/// What: when the store of this very build lies aside, the two change places.
/// Otherwise, when another build ran on the store last, a copy goes aside
/// first, as in a swap.
/// Why: somebody went back by hand or installed a release by hand, or Pickaxe
/// was stopped in the middle of a swap or a rollback. A P2Pool does not start
/// on a store that a newer one has added a table to.
/// Look here if: P2Pool ends with "Column families not opened" after `pickaxe
/// p2pool rollback`, or shares are missing after it.
///
/// Without an update worker nobody else deletes what lies aside for more than
/// a day, so that happens here too. What fails is said in the status, and
/// P2Pool starts all the same.
fn ready_store(home: &Path, store: &Path, installed: &Installed, now: u64) {
    let mut state = UpdateState::load(home);
    let saved = state.clone();
    let build = Build::of_installed(installed);
    let aside = autoupdate::aside_path(store);
    let swap = state.swap.take().filter(|swap| swap.to.same(&build));
    state.swap = swap.clone();
    let used = state.store(store).clone();
    let is_this = |other: &Option<Build>| other.as_ref().is_some_and(|other| other.same(&build));
    let ran_before = used.ran.clone().filter(|ran| !ran.same(&build));
    let mut failed = None;
    if is_this(&used.aside_of) && autoupdate::exists(&aside) {
        match autoupdate::store_exchange(store) {
            Ok(lies_aside) => {
                let used = state.store(store);
                used.aside_of = ran_before.filter(|_| lies_aside);
                used.ran = Some(build);
                state.aside_since = Some(now);
                state.last_update = Some(format!(
                    "P2Pool {} runs on its own share-chain store again",
                    installed.tag
                ));
            }
            // It still belongs to this build, so the next start tries again.
            Err(error) => failed = Some(error),
        }
    } else if let Some(from) = ran_before {
        let previous = installed.previous.as_deref();
        let had = previous.filter(|previous| Build::of_installed(previous).same(&from));
        let had = had.and_then(|previous| previous.store_format);
        let needs_empty = swap.is_some() && autoupdate::other_format(had, installed.store_format);
        let kept = autoupdate::put_aside(store, needs_empty);
        // Moved aside already, and Pickaxe was stopped before it wrote so.
        let moved = swap.is_some() && !autoupdate::exists(store) && autoupdate::exists(&aside);
        let lies_aside = moved || matches!(kept, Ok(Aside::Copy | Aside::Store));
        failed = kept.err();
        let swap = swap.unwrap_or(Swap {
            from,
            to: build,
            ..Swap::default()
        });
        state.taken_over(store, &swap, lies_aside);
    } else {
        state.store(store).ran = Some(build);
    }
    if state.swap.is_none() && autoupdate::exists(&aside) {
        state.aside_since.get_or_insert(now);
        let (next, due) = autoupdate::housekeeping(&state, now);
        if !due.is_empty() {
            failed = autoupdate::remove_any(&aside).err().or(failed);
        }
        state = next;
    }
    if let Some(error) = failed {
        state.last_update = Some(format!(
            "P2Pool {} started, but the share-chain store from before was not kept or put back: {error}",
            installed.tag
        ));
    }
    if state != saved {
        let _ = state.save(home);
    }
}

/// Where a worker reads releases, how it checks them, and how often.
pub struct Updates {
    pub feed: Arc<dyn Feed>,
    pub verify: fn(&Release, &dyn Feed) -> Result<Verified, String>,
    pub every: Duration,
}

impl Updates {
    /// GitHub, checked by `release::verify_with`, every `CHECK_EVERY`.
    pub fn github() -> Self {
        Self {
            feed: Arc::new(GitHub),
            verify: release::verify_with,
            every: autoupdate::CHECK_EVERY,
        }
    }
}

/// A P2Pool running in its slot, with the worker that updates it. Dropping
/// it stops the worker first, then P2Pool.
pub struct Live {
    pub worker: Option<Worker>,
    pub slot: Arc<Slot>,
    pub report: Arc<Mutex<Report>>,
}

impl Drop for Live {
    fn drop(&mut self) {
        drop(self.worker.take());
        self.slot.stop();
    }
}

/// Starts `installed` from `plan` in a slot whose API is on `api_port` and,
/// with `updates`, the worker that updates it while it runs (the worker
/// itself reads `auto_update` at each check). `OwnNode` and `pickaxe p2pool
/// run` both start P2Pool here; `--no-update` passes no `updates`.
pub fn start_live(
    plan: Plan,
    installed: Installed,
    api_port: u16,
    updates: Option<Updates>,
) -> Result<Live, String> {
    let (home, store) = (plan.home.clone(), plan.store_path());
    ready_store(&home, &store, &installed, unix_now());
    let slot = Slot::start(plan, installed, api_port)?;
    // The sentence about the last update, kept across restarts.
    let report = Arc::new(Mutex::new(Report {
        last_update: UpdateState::load(&home).last_update,
        ..Report::default()
    }));
    let worker = updates.map(|updates| {
        let ctx = Context {
            home,
            store,
            target: slot.clone(),
            feed: updates.feed,
            verify: updates.verify,
            report: report.clone(),
        };
        Worker::start(ctx, updates.every)
    });
    Ok(Live {
        worker,
        slot,
        report,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::autoupdate::{aside_path, Build, Swap, CHECK_EVERY};
    use super::super::feed::tests::FakeFeed;
    use super::super::feed::FeedError;
    use super::super::launch::State;
    use super::super::release::tests::archive;
    use super::super::release::{self, ReleaseInfo, BINARY};
    use super::super::screen::tests::unsigned_feed;
    use super::super::{test_dir, Settings};
    use super::*;
    use crate::update::trust::Trust;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    /// A running P2Pool that records each `replace` and runs its `between`
    /// as the slot does, with a settable answer (it answers at first) and
    /// state.
    pub(crate) struct FakeTarget {
        installed: Mutex<Installed>,
        pub(crate) answered: AtomicBool,
        pub(crate) state: Mutex<State>,
        home: PathBuf,
        /// Each `replace`: the build asked for, and the tag `installed.json`
        /// named at that moment.
        replaced: Mutex<Vec<(Installed, Option<String>)>>,
        /// The next `replace` runs `between`, then fails with this, as the
        /// slot does when the new configuration cannot be written.
        fail_next: Mutex<Option<String>>,
    }

    impl FakeTarget {
        pub(crate) fn new(home: &Path, installed: Installed) -> Self {
            Self {
                installed: Mutex::new(installed),
                answered: AtomicBool::new(true),
                state: Mutex::new(State::Starting),
                home: home.to_owned(),
                replaced: Mutex::new(Vec::new()),
                fail_next: Mutex::new(None),
            }
        }

        pub(crate) fn set_installed(&self, installed: Installed) {
            *self.installed.lock().unwrap() = installed;
        }

        fn replaced(&self) -> Vec<(Installed, Option<String>)> {
            self.replaced.lock().unwrap().clone()
        }
    }

    impl Target for FakeTarget {
        fn installed(&self) -> Installed {
            self.installed.lock().unwrap().clone()
        }

        fn api_answered(&self) -> bool {
            self.answered.load(Ordering::SeqCst)
        }

        fn state(&self) -> State {
            self.state.lock().unwrap().clone()
        }

        fn replace(
            &self,
            installed: Installed,
            between: &mut dyn FnMut() -> Result<(), String>,
        ) -> Result<(), String> {
            let named = release::installed(&self.home)
                .ok()
                .flatten()
                .map(|record| record.tag);
            self.replaced
                .lock()
                .unwrap()
                .push((installed.clone(), named));
            between()?;
            if let Some(error) = self.fail_next.lock().unwrap().take() {
                return Err(error);
            }
            self.set_installed(installed);
            Ok(())
        }
    }

    const STORE_FORMAT: u32 = 14;

    fn asset() -> &'static str {
        release::asset_name().unwrap_or("p2poolv2_node.tar.xz")
    }

    fn url(file: &str) -> String {
        format!("https://example.test/{file}")
    }

    /// `verify` for tests: the published SHA-256, vouched for as signed,
    /// with a store format.
    fn signed(release: &Release, feed: &dyn Feed) -> Result<Verified, String> {
        let published = feed.get(&release.sha256_url, "*/*", 64 << 10)?;
        Ok(Verified {
            trust: Trust::SignedSigstore {
                identity: "test".into(),
            },
            sha256: release::parse_sha256(&String::from_utf8_lossy(&published), &release.asset)?,
            info: Some(ReleaseInfo {
                tag: release.tag.clone(),
                store_format: STORE_FORMAT,
                min_pickaxe: None,
            }),
        })
    }

    fn context(home: &Path, target: Arc<FakeTarget>, feed: Arc<dyn Feed>) -> Context {
        Context {
            home: home.to_owned(),
            store: home.join("store-chipnet-mini.db"),
            target,
            feed,
            verify: signed,
            report: Arc::default(),
        }
    }

    /// P2Pool v0.0.1 installed and running, and a feed whose newest
    /// release is v0.0.2 (`signed` vouches for it), changed by `change`.
    struct Setup {
        home: PathBuf,
        old: Vec<u8>,
        running: Installed,
        feed: Arc<FakeFeed>,
        target: Arc<FakeTarget>,
        ctx: Context,
    }

    fn setup(name: &str, change: impl FnOnce(FakeFeed) -> FakeFeed) -> Setup {
        let home = test_dir(name);
        let old = archive(&[(BINARY, b"node one")]);
        let running =
            release::install_archive(&home, "v0.0.1", asset(), &old, release::sha256(&old))
                .unwrap();
        let new = archive(&[(BINARY, b"node two")]);
        let feed = Arc::new(change(unsigned_feed("v0.0.2", &new)));
        let target = Arc::new(FakeTarget::new(&home, running.clone()));
        let ctx = context(&home, target.clone(), feed.clone());
        Setup {
            home,
            old,
            running,
            feed,
            target,
            ctx,
        }
    }

    fn report(ctx: &Context) -> Report {
        ctx.report.lock().unwrap().clone()
    }

    fn wait_until(what: &str, test: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !test() {
            assert!(Instant::now() < until, "{what} never happened");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    // What: a check finds a newer signed release, installs it beside the
    // running one, then asks the slot to swap it in.
    // Why: the running P2Pool must keep serving through the download.
    // Look here if: replace runs before installed.json names the new tag.
    #[test]
    fn a_signed_release_is_downloaded_beside_the_running_one_then_swapped() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-swap", |feed| feed);
        let (state, wait) = tick(&s.ctx, UpdateState::default(), 1000);
        let replaced = s.target.replaced();
        assert_eq!(replaced.len(), 1);
        let (new, named) = &replaced[0];
        assert_eq!(new.tag, "v0.0.2");
        // Downloaded and installed before the swap, beside the running one.
        assert_eq!(named.as_deref(), Some("v0.0.2"));
        assert!(s.feed.requests().contains(&url(asset())));
        assert_eq!(std::fs::read(&new.binary).unwrap(), b"node two");
        assert_eq!(std::fs::read(&s.running.binary).unwrap(), b"node one");
        assert!(new.signed);
        assert_eq!(new.store_format, Some(STORE_FORMAT));
        assert_eq!(release::installed(&s.home).unwrap().as_ref(), Some(new));
        assert_eq!(s.target.installed(), *new);
        let report = report(&s.ctx);
        assert!(report.updating);
        assert!(!report.rolled_back);
        let swap = state.swap.clone().unwrap();
        assert_eq!(
            (swap.from.tag.as_str(), swap.to.tag.as_str()),
            ("v0.0.1", "v0.0.2")
        );
        assert_eq!(swap.started_at, 1000);
        // No store yet, so none went aside and a rollback restores none.
        assert!(!swap.aside);
        assert_eq!(UpdateState::load(&s.home), state);
        // While the swap is open, the next tick is a health poll.
        assert_eq!(wait, Some(Duration::from_secs(5)));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: the archive download fails partway.
    // Why: a dropped download must not touch the running P2Pool or
    // installed.json, and the status must say why.
    // Look here if: replace was called or installed.json changed.
    #[test]
    fn a_failed_download_leaves_the_running_version_untouched() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-dropped", |feed| {
            feed.with_error(
                &url(asset()),
                FeedError::Failed("connection reset after 3 MB".into()),
            )
        });
        let before = std::fs::read(s.home.join("installed.json")).unwrap();
        let (state, wait) = tick(&s.ctx, UpdateState::default(), 1000);
        assert!(s.target.replaced().is_empty());
        assert_eq!(
            std::fs::read(s.home.join("installed.json")).unwrap(),
            before
        );
        assert_eq!(s.target.installed(), s.running);
        assert_eq!(
            state.last_update.as_deref(),
            Some("P2Pool v0.0.2 did not download: connection reset after 3 MB")
        );
        assert_eq!(state.swap, None);
        assert_eq!(state.failed, None);
        let report = report(&s.ctx);
        assert!(!report.updating);
        assert!(!report.rolled_back);
        assert_eq!(report.last_update, state.last_update);
        // The next check, ten minutes on, tries again.
        assert_eq!(wait, Some(CHECK_EVERY));
        let (state, _) = tick(&s.ctx, state, 1600);
        assert_eq!(s.target.replaced().len(), 0);
        assert!(state.last_update.unwrap().contains("did not download"));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: the new build's API does not answer for 120 s.
    // Why: a build that does not start must not keep the node down, and the
    // share chain set aside for it must come back.
    // Look here if: the rollback fires at 119 s, or the store is missing.
    #[test]
    fn no_answer_rolls_back_to_the_previous_version_and_restores_the_store() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-rollback", |feed| feed);
        let store = s.ctx.store.clone();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("shares"), b"old chain").unwrap();
        let t = 1000;
        let (state, _) = tick(&s.ctx, UpdateState::default(), t);
        // The new build does not answer.
        s.target.answered.store(false, Ordering::SeqCst);
        // The running build's store format is unknown: the store went aside
        // and the new build starts an empty one.
        assert_eq!(state.swap.as_ref().map(|swap| swap.aside), Some(true));
        assert!(!store.exists());
        assert_eq!(
            std::fs::read(aside_path(&store).join("shares")).unwrap(),
            b"old chain"
        );
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("shares"), b"new chain").unwrap();
        let (state, wait) = tick(&s.ctx, state, t + 119);
        assert_eq!(s.target.replaced().len(), 1);
        assert_eq!(wait, Some(Duration::from_secs(5)));
        assert!(report(&s.ctx).updating);
        let (state, wait) = tick(&s.ctx, state, t + 120);
        let replaced = s.target.replaced();
        assert_eq!(replaced.len(), 2);
        assert_eq!(replaced[1].0.tag, "v0.0.1");
        assert_eq!(replaced[1].0.binary, s.running.binary);
        assert_eq!(s.target.installed().tag, "v0.0.1");
        assert_eq!(std::fs::read(store.join("shares")).unwrap(), b"old chain");
        assert!(!aside_path(&store).exists());
        assert_eq!(release::installed(&s.home).unwrap().unwrap().tag, "v0.0.1");
        assert_eq!(
            state.failed.as_ref().map(|build| build.tag.as_str()),
            Some("v0.0.2")
        );
        assert_eq!(state.swap, None);
        let report = report(&s.ctx);
        assert!(report.rolled_back);
        assert!(!report.updating);
        assert_eq!(
            report.last_update.as_deref(),
            Some("v0.0.2 did not start; back on v0.0.1")
        );
        assert_eq!(wait, Some(CHECK_EVERY));
        // The failed build is not tried again at the next check.
        let (_, _) = tick(&s.ctx, state, t + 800);
        assert_eq!(s.target.replaced().len(), 2);
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: the slot cannot start the new build (its configuration cannot
    // be written) after the store went aside.
    // Why: the slot starts the running build again; its store and
    // installed.json must name it again too.
    // Look here if: the store stays aside or installed.json names v0.0.2.
    #[test]
    fn a_new_build_the_slot_cannot_start_leaves_the_running_one_and_its_store() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-replace-fails", |feed| feed);
        let store = s.ctx.store.clone();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("shares"), b"old chain").unwrap();
        *s.target.fail_next.lock().unwrap() = Some("chipnet.toml: disk full".into());
        let (state, wait) = tick(&s.ctx, UpdateState::default(), 1000);
        let tags: Vec<String> = s
            .target
            .replaced()
            .into_iter()
            .map(|(installed, _)| installed.tag)
            .collect();
        assert_eq!(tags, ["v0.0.2", "v0.0.1"]);
        assert_eq!(s.target.installed().tag, "v0.0.1");
        assert_eq!(std::fs::read(store.join("shares")).unwrap(), b"old chain");
        assert!(!aside_path(&store).exists());
        assert_eq!(release::installed(&s.home).unwrap().unwrap().tag, "v0.0.1");
        assert_eq!(
            state.failed.as_ref().map(|build| build.tag.as_str()),
            Some("v0.0.2")
        );
        assert_eq!(state.swap, None);
        let note = state.last_update.clone().unwrap();
        assert!(
            note.starts_with("v0.0.2 did not start; back on v0.0.1"),
            "{note}"
        );
        assert!(note.contains("disk full"), "{note}");
        let report = report(&s.ctx);
        assert!(report.rolled_back);
        assert!(!report.updating);
        assert_eq!(wait, Some(CHECK_EVERY));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    /// `setup` with a running build that names the store format of the new
    /// one, on a store.
    fn same_format(name: &str) -> Setup {
        let mut s = setup(name, |feed| feed);
        s.running.store_format = Some(STORE_FORMAT);
        let text = serde_json::to_string(&s.running).unwrap();
        std::fs::write(s.home.join("installed.json"), text).unwrap();
        s.target.set_installed(s.running.clone());
        std::fs::create_dir_all(&s.ctx.store).unwrap();
        std::fs::write(s.ctx.store.join("MANIFEST-000005"), b"15 tables").unwrap();
        s
    }

    /// The new program adds a table, as the P2Pool of 31 December 2026 did.
    fn add_a_table(store: &Path) {
        std::fs::write(store.join("MANIFEST-000005"), b"16 tables").unwrap();
        std::fs::write(store.join("000020.sst"), b"mined_payloads").unwrap();
    }

    fn tables(store: &Path) -> String {
        std::fs::read_to_string(store.join("MANIFEST-000005")).unwrap()
    }

    fn installed_now(s: &Setup) -> Installed {
        release::installed(&s.home).unwrap().unwrap()
    }

    // What: a new build with the store format of the running one adds a table
    // to the store and then does not answer.
    // Why: the program before it does not open that store, so going back
    // needs the store from before the swap.
    // Look here if: P2Pool stays down after a rollback.
    #[test]
    fn a_rollback_gets_the_store_from_before_also_with_the_same_format() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = same_format("worker-same-format");
        let store = s.ctx.store.clone();
        let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
        // The new build goes on with the store, and a copy lies aside.
        assert_eq!(state.swap.as_ref().map(|swap| swap.aside), Some(true));
        assert_eq!(UpdateState::load(&s.home), state);
        assert_eq!(tables(&store), "15 tables");
        assert_eq!(tables(&aside_path(&store)), "15 tables");
        add_a_table(&store);
        s.target.answered.store(false, Ordering::SeqCst);
        let (mut state, _) = tick(&s.ctx, state, 1120);
        assert_eq!(s.target.installed().tag, "v0.0.1");
        assert_eq!(tables(&store), "15 tables");
        assert!(!store.join("000020.sst").exists());
        assert!(!aside_path(&store).exists());
        let used = state.store(&store).clone();
        assert_eq!(used.ran, Some(Build::of_installed(&s.running)));
        assert_eq!(used.aside_of, None);
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: the slot cannot start a new build with the same store format.
    // Why: the running build is back on its store, unchanged, so it needs no
    // second restart, and a copy left there would be put back later.
    // Look here if: the copy stays, or P2Pool restarts twice.
    #[test]
    fn a_new_build_the_slot_cannot_start_leaves_no_copy() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = same_format("worker-same-format-fails");
        let store = s.ctx.store.clone();
        *s.target.fail_next.lock().unwrap() = Some("chipnet.toml: disk full".into());
        let (mut state, _) = tick(&s.ctx, UpdateState::default(), 1000);
        assert_eq!(s.target.replaced().len(), 1);
        assert_eq!(s.target.installed().tag, "v0.0.1");
        assert_eq!(tables(&store), "15 tables");
        assert!(!aside_path(&store).exists());
        assert_eq!(installed_now(&s).tag, "v0.0.1");
        assert_eq!((state.swap.clone(), state.aside_since), (None, None));
        assert_eq!(state.store(&store).aside_of, None);
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: Pickaxe is stopped in the middle of a swap: after the store went
    // aside, or before, when installed.json names the new build already.
    // Why: the new build starts on the store at the next start of Pickaxe, and
    // may add a table to it just the same.
    // Look here if: P2Pool stays down after an update that a power cut hit.
    #[test]
    fn a_swap_cut_short_still_goes_back_to_the_store_from_before() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        for (cut, set_aside) in [("after", false), ("before", false), ("moved", true)] {
            let s = same_format(&format!("worker-cut-{cut}"));
            let store = s.ctx.store.clone();
            ready_store(&s.home, &store, &s.running, 900);
            let begun = UpdateState::load(&s.home);
            assert!(!aside_path(&store).exists());
            let (state, _) = tick(&s.ctx, begun.clone(), 1000);
            if cut != "after" {
                // Nothing of the store was written down yet.
                let mut state = begun;
                state.swap = UpdateState::load(&s.home).swap;
                state.swap.as_mut().unwrap().aside = false;
                state.save(&s.home).unwrap();
                std::fs::remove_dir_all(aside_path(&store)).unwrap();
            }
            if set_aside {
                autoupdate::store_aside(&store).unwrap();
            }
            // Pickaxe starts again, with the build installed.json names.
            let new = installed_now(&s);
            assert_eq!(new.tag, "v0.0.2");
            ready_store(&s.home, &store, &new, 2000);
            let again = resumed(&s.home, 2000);
            let aside = |state: &UpdateState| state.swap.as_ref().map(|swap| swap.aside);
            assert_eq!((aside(&state), aside(&again)), (Some(true), Some(true)));
            assert_eq!(tables(&aside_path(&store)), "15 tables", "{cut}");
            assert_eq!(store.exists(), !set_aside, "{cut}");
            std::fs::create_dir_all(&store).unwrap();
            add_a_table(&store);
            s.target.answered.store(false, Ordering::SeqCst);
            let (_, _) = tick(&s.ctx, again, 2120);
            assert_eq!(s.target.installed().tag, "v0.0.1");
            assert_eq!(tables(&store), "15 tables", "{cut}");
            std::fs::remove_dir_all(&s.home).unwrap();
        }
    }

    // What: `pickaxe p2pool rollback` and `pickaxe p2pool update` between two
    // starts of P2Pool, with no update worker.
    // Why: they change only installed.json, and the program from before does
    // not open a store with a table more.
    // Look here if: P2Pool does not start after a rollback by hand, or the
    // store of the other build does not come back or never goes.
    #[test]
    fn each_build_gets_its_own_store_back_when_somebody_goes_back_by_hand() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = same_format("worker-by-hand");
        let store = s.ctx.store.clone();
        let aside = aside_path(&store);
        let start = |now| ready_store(&s.home, &store, &installed_now(&s), now);
        start(1000);
        start(1100);
        assert!(!aside.exists(), "the same build again needs no copy");
        let new = archive(&[(BINARY, b"node two")]);
        release::install_archive(&s.home, "v0.0.2", asset(), &new, release::sha256(&new)).unwrap();
        start(2000);
        assert_eq!((tables(&store), tables(&aside)), {
            let both = "15 tables".to_owned();
            (both.clone(), both)
        });
        add_a_table(&store);
        // Back by hand, forward by hand: each on its own store.
        for (tag, own, other) in [
            ("v0.0.1", "15 tables", "16 tables"),
            ("v0.0.2", "16 tables", "15 tables"),
            ("v0.0.1", "15 tables", "16 tables"),
        ] {
            release::rollback(&s.home).unwrap();
            assert_eq!(installed_now(&s).tag, tag);
            start(3000);
            assert_eq!(
                (tables(&store).as_str(), tables(&aside).as_str()),
                (own, other)
            );
            // The same build again stays where it is.
            start(3001);
            assert_eq!(tables(&store), own);
            let note = UpdateState::load(&s.home).last_update.unwrap();
            assert!(note.starts_with(&format!("P2Pool {tag} runs on")), "{note}");
        }
        // The store of another network has nothing to do with it.
        let other = s.home.join("store-mainnet-main.db");
        ready_store(&s.home, &other, &installed_now(&s), 3002);
        assert!(!aside_path(&other).exists());
        // After a day it goes, also without a worker.
        start(3000 + 86_399);
        assert!(aside.exists());
        start(3000 + 86_400);
        assert!(!aside.exists());
        assert_eq!(tables(&store), "15 tables");
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: the store cannot be kept before another build starts.
    // Why: P2Pool must come up all the same, and the user has to know that
    // there is no way back.
    // Look here if: P2Pool does not start on a full disk, or nothing says so.
    #[cfg(unix)]
    #[test]
    fn a_store_that_cannot_be_kept_is_said_and_p2pool_starts() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = same_format("worker-not-kept");
        let store = s.ctx.store.clone();
        ready_store(&s.home, &store, &s.running, 1000);
        std::os::unix::fs::symlink(s.home.join("gone"), store.join("000008.log")).unwrap();
        let new = archive(&[(BINARY, b"node two")]);
        release::install_archive(&s.home, "v0.0.2", asset(), &new, release::sha256(&new)).unwrap();
        ready_store(&s.home, &store, &installed_now(&s), 2000);
        let mut state = UpdateState::load(&s.home);
        let note = state.last_update.clone().unwrap();
        assert!(note.contains("not kept or put back"), "{note}");
        assert!(note.contains("000008.log"), "{note}");
        assert_eq!(state.store(&store).aside_of, None);
        assert_eq!(tables(&store), "15 tables");
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: auto-update is off, or its settings do not read.
    // Why: off must stop the loop at the next check, with no request.
    // Look here if: the feed saw a request.
    #[test]
    fn turning_auto_update_off_stops_the_next_check() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-off", |feed| feed);
        Settings {
            auto_update: false,
            ..Settings::default()
        }
        .save(&s.home)
        .unwrap();
        let (state, wait) = tick(&s.ctx, UpdateState::default(), 1000);
        assert!(s.feed.requests().is_empty());
        assert!(s.target.replaced().is_empty());
        assert_eq!(state, UpdateState::default());
        assert_eq!(wait, Some(CHECK_EVERY));
        // Settings that cannot be read count as off: nothing installs on a
        // guess.
        std::fs::write(s.home.join("settings.json"), b"{not json").unwrap();
        let (state, _) = tick(&s.ctx, state, 1600);
        assert!(s.feed.requests().is_empty());
        // Back on, the next check runs.
        Settings::default().save(&s.home).unwrap();
        let (_, _) = tick(&s.ctx, state, 2200);
        assert!(!s.feed.requests().is_empty());
        assert_eq!(s.target.replaced().len(), 1);
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: a tick's wait after a check, and when the worker's first
    // check comes: once P2Pool first answers, not before, then every ten
    // minutes; dropping it stops it at once.
    // Why: the start installs nothing over a running build, so the worker
    // checks as soon as P2Pool serves; a new build can only be judged
    // against one that serves.
    // Look here if: the worker checks while P2Pool is down, waits ten
    // minutes for its first check, or dropping takes seconds.
    #[test]
    fn the_first_check_comes_once_p2pool_answers_then_every_ten_minutes() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-first", |feed| feed);
        let feed = Arc::new(unsigned_feed("v0.0.1", &s.old));
        let ctx = context(&s.home, s.target.clone(), feed.clone());
        let (_, wait) = tick(&ctx, UpdateState::default(), 1000);
        assert_eq!(wait, Some(Duration::from_secs(600)));
        assert!(s.target.replaced().is_empty());
        let asked = feed.requests().len();
        s.target.answered.store(false, Ordering::SeqCst);
        let worker = Worker::start(
            context(&s.home, s.target.clone(), feed.clone()),
            CHECK_EVERY,
        );
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            feed.requests().len(),
            asked,
            "no check before P2Pool answers"
        );
        s.target.answered.store(true, Ordering::SeqCst);
        // A check asks for the release list, then the .sha256: the
        // worker's check asks what the tick above asked, so it is whole
        // only at twice `asked`. Counting at its first request lets its
        // second land after the count.
        let checked = asked * 2;
        let until = Instant::now() + HEALTH_POLL * 2;
        while feed.requests().len() < checked && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            feed.requests().len(),
            checked,
            "checked once P2Pool answered"
        );
        let began = Instant::now();
        drop(worker);
        assert!(began.elapsed() < Duration::from_secs(1));
        assert_eq!(feed.requests().len(), checked, "one check, not a loop");
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: Pickaxe stopped during a swap; the worker starts again.
    // Why: the swap left open is judged at once, not ten minutes on.
    // Look here if: the report never says the update settled.
    #[test]
    fn a_swap_left_open_is_judged_as_soon_as_the_worker_starts() {
        let s = setup("worker-resume", |feed| feed);
        // The swap's new build is the one installed.json names.
        UpdateState {
            swap: Some(Swap {
                from: Build {
                    tag: "v0.0.0".into(),
                    sha256: "aa".repeat(32),
                },
                to: Build::of_installed(&s.running),
                started_at: 5,
                aside: false,
            }),
            ..UpdateState::default()
        }
        .save(&s.home)
        .unwrap();
        s.target.answered.store(true, Ordering::SeqCst);
        let ctx = context(&s.home, s.target.clone(), s.feed.clone());
        let report = ctx.report.clone();
        let worker = Worker::start(ctx, CHECK_EVERY);
        wait_until("the swap settled", || {
            report.lock().unwrap().last_update.as_deref() == Some("Updated P2Pool v0.0.0 to v0.0.1")
        });
        drop(worker);
        assert!(!report.lock().unwrap().updating);
        assert_eq!(UpdateState::load(&s.home).swap, None);
        assert!(s.feed.requests().is_empty());
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: going back fails (the previous binary is gone).
    // Why: a rollback that cannot run must say why, not panic or claim it
    // went back.
    // Look here if: the report says rolled back, or the reason is missing.
    #[test]
    fn a_rollback_that_cannot_run_says_why() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-rollback-fails", |feed| feed);
        let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
        s.target.answered.store(false, Ordering::SeqCst);
        std::fs::remove_file(&s.running.binary).unwrap();
        let (state, wait) = tick(&s.ctx, state, 1120);
        assert_eq!(s.target.replaced().len(), 1);
        assert_eq!(s.target.installed().tag, "v0.0.2");
        let note = state.last_update.clone().unwrap();
        assert!(
            note.starts_with("v0.0.2 did not start, and going back to v0.0.1 failed: "),
            "{note}"
        );
        assert!(note.contains("is gone"), "{note}");
        assert_eq!(state.swap, None);
        let report = report(&s.ctx);
        assert!(!report.rolled_back);
        assert!(!report.updating);
        assert_eq!(wait, Some(CHECK_EVERY));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: the store set aside is deleted a day after a healthy update,
    // never while a swap is open, and a failed delete is reported.
    // Why: a rollback may still need the store during a swap; after a day
    // it only takes disk.
    // Look here if: the aside store goes during a swap or stays after a day.
    #[test]
    fn the_store_set_aside_goes_after_a_day_but_never_during_a_swap() {
        let s = setup("worker-aside", |feed| feed);
        Settings {
            auto_update: false,
            ..Settings::default()
        }
        .save(&s.home)
        .unwrap();
        let aside = aside_path(&s.ctx.store);
        std::fs::create_dir_all(aside.join("sub")).unwrap();
        let healthy = UpdateState {
            aside_since: Some(500),
            ..UpdateState::default()
        };
        let swapping = UpdateState {
            swap: Some(Swap::default()),
            ..healthy.clone()
        };
        let (state, _) = tick(&s.ctx, swapping, 500 + 86_400);
        assert!(aside.exists());
        assert_eq!(state.aside_since, Some(500));
        let (state, _) = tick(&s.ctx, healthy.clone(), 500 + 86_399);
        assert!(aside.exists());
        assert_eq!(state.aside_since, Some(500));
        let (state, _) = tick(&s.ctx, healthy.clone(), 500 + 86_400);
        assert!(!aside.exists());
        assert_eq!(state.aside_since, None);
        assert_eq!(state.last_update, None);
        // Something there that is not a store directory is not removed.
        std::fs::write(&aside, b"a file").unwrap();
        let (state, _) = tick(&s.ctx, healthy, 500 + 86_400);
        let note = state.last_update.unwrap();
        assert!(note.starts_with("The old share-chain store "), "{note}");
        assert!(s.feed.requests().is_empty());
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    fn verify_fails(_: &Release, _: &dyn Feed) -> Result<Verified, String> {
        Err("SHA256SUMS: bad signature; nothing was installed".into())
    }

    fn needs_pickaxe(release: &Release, feed: &dyn Feed) -> Result<Verified, String> {
        let mut verified = signed(release, feed)?;
        if let Some(info) = verified.info.as_mut() {
            info.min_pickaxe = Some("999.0.0".into());
        }
        Ok(verified)
    }

    // What: a check that fails, a release whose signature does not verify,
    // and one that needs a newer Pickaxe.
    // Why: none of them may download or swap anything.
    // Look here if: the archive was fetched or replace was called.
    #[test]
    fn nothing_installs_when_the_check_or_the_signature_fails_or_pickaxe_is_too_old() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-refused", |feed| feed);
        let offline = Arc::new(FakeFeed::new());
        let ctx = context(&s.home, s.target.clone(), offline);
        let (state, wait) = tick(&ctx, UpdateState::default(), 1000);
        assert_eq!(state, UpdateState::default());
        assert_eq!(wait, Some(CHECK_EVERY));
        let mut ctx = context(&s.home, s.target.clone(), s.feed.clone());
        ctx.verify = verify_fails;
        let (state, _) = tick(&ctx, UpdateState::default(), 1000);
        assert_eq!(state, UpdateState::default());
        ctx.verify = needs_pickaxe;
        let (state, _) = tick(&ctx, UpdateState::default(), 1000);
        assert_eq!(
            state.last_update.as_deref(),
            Some("P2Pool v0.0.2 needs Pickaxe 999.0.0; updating Pickaxe first")
        );
        assert_eq!(state.swap, None);
        assert!(!s.feed.requests().contains(&url(asset())));
        assert!(s.target.replaced().is_empty());
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: the running P2Pool has not answered its API (its BCH node
    // syncs, or it is down).
    // Why: a new build can only be judged against one that serves, so no
    // check is made and nothing installs until it answers.
    // Look here if: the feed saw a request while nothing answered.
    #[test]
    fn nothing_is_checked_while_the_running_p2pool_does_not_answer() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-not-serving", |feed| feed);
        s.target.answered.store(false, Ordering::SeqCst);
        let (state, wait) = tick(&s.ctx, UpdateState::default(), 1000);
        assert!(s.feed.requests().is_empty());
        assert!(s.target.replaced().is_empty());
        assert_eq!(state, UpdateState::default());
        assert_eq!(wait, Some(CHECK_EVERY));
        s.target.answered.store(true, Ordering::SeqCst);
        let (_, wait) = tick(&s.ctx, state, 1600);
        assert!(s.feed.requests().contains(&release::RELEASES.to_string()));
        assert_eq!(s.target.replaced().len(), 1);
        assert_eq!(wait, Some(Duration::from_secs(5)));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: a swap saved open whose new build installed.json no longer
    // names, and one whose new build it does name.
    // Why: an install by hand or at start replaced the first; judging it
    // would roll back or mark the wrong build.
    // Look here if: the replaced swap is judged, or a build marked failed.
    #[test]
    fn a_swap_replaced_by_another_install_is_dropped_when_the_worker_starts() {
        let s = setup("worker-superseded", |feed| feed);
        let open = |to: Build| UpdateState {
            swap: Some(Swap {
                from: Build {
                    tag: "v0.0.0".into(),
                    sha256: "aa".repeat(32),
                },
                to,
                started_at: 5,
                aside: true,
            }),
            ..UpdateState::default()
        };
        let replaced = open(Build {
            tag: "v0.0.2".into(),
            sha256: "bb".repeat(32),
        });
        replaced.save(&s.home).unwrap();
        // Its store set aside goes a day later, as after a healthy update.
        let dropped = UpdateState {
            aside_since: Some(5000),
            ..UpdateState::default()
        };
        let state = resumed(&s.home, 5000);
        assert_eq!(state, dropped);
        assert_eq!(UpdateState::load(&s.home), dropped);
        // The same tag rebuilt is another build too.
        let rebuilt = open(Build {
            tag: "v0.0.1".into(),
            sha256: "bb".repeat(32),
        });
        rebuilt.save(&s.home).unwrap();
        assert_eq!(resumed(&s.home, 5000).swap, None);
        // Its very build (the SHA-256 in either case) stays, with a fresh
        // window.
        let mut build = Build::of_installed(&s.running);
        build.sha256 = build.sha256.to_ascii_uppercase();
        open(build.clone()).save(&s.home).unwrap();
        let state = resumed(&s.home, 5000);
        let swap = state.swap.unwrap();
        assert_eq!((swap.to, swap.started_at), (build, 5000));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    /// A feed that runs `hook` before it serves `url`.
    struct HookFeed {
        inner: Arc<FakeFeed>,
        url: String,
        hook: Box<dyn Fn() + Send + Sync>,
    }

    impl Feed for HookFeed {
        fn get(&self, url: &str, accept: &str, limit: usize) -> Result<Vec<u8>, FeedError> {
            if url == self.url {
                (self.hook)();
            }
            self.inner.get(url, accept, limit)
        }
    }

    // What: the worker is stopped before an install begins, and during
    // the download.
    // Why: a stopped worker starts no install and no swap, and leaves
    // installed.json and the state file as they were.
    // Look here if: the archive was fetched, replace was called, or
    // installed.json names v0.0.2.
    #[test]
    fn a_stopped_worker_starts_no_install_and_no_swap() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-stopped", |feed| feed);
        let before = std::fs::read(s.home.join("installed.json")).unwrap();
        let stopped = AtomicBool::new(true);
        let (_, wait) = tick_every(&s.ctx, UpdateState::default(), 1000, CHECK_EVERY, &stopped);
        assert_eq!(wait, None);
        assert!(s.feed.requests().contains(&release::RELEASES.to_string()));
        assert!(!s.feed.requests().contains(&url(asset())));
        // Stopped while the archive downloads.
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let feed = Arc::new(HookFeed {
            inner: s.feed.clone(),
            url: url(asset()),
            hook: Box::new(move || flag.store(true, Ordering::SeqCst)),
        });
        let ctx = context(&s.home, s.target.clone(), feed);
        let (_, wait) = tick_every(&ctx, UpdateState::default(), 1000, CHECK_EVERY, &stop);
        assert_eq!(wait, None);
        assert!(s.feed.requests().contains(&url(asset())));
        assert!(s.target.replaced().is_empty());
        assert_eq!(release::installed(&s.home).unwrap().unwrap().tag, "v0.0.1");
        assert_eq!(s.target.installed(), s.running);
        // The swap saved before the install names a build installed.json
        // does not: the next start drops it and marks nothing failed.
        let saved = UpdateState::load(&s.home);
        assert_eq!(
            saved.swap.as_ref().map(|swap| swap.to.tag.as_str()),
            Some("v0.0.2")
        );
        let next = resumed(&s.home, 2000);
        assert_eq!((next.swap, next.failed), (None, None));
        assert_eq!(report(&ctx), Report::default());
        assert_ne!(std::fs::read(s.home.join("installed.json")).unwrap(), b"");
        assert_eq!(
            release::installed(&s.home).unwrap().unwrap().binary,
            serde_json::from_slice::<Installed>(&before).unwrap().binary
        );
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: the worker is dropped while its check hangs in the feed.
    // Why: the service has 15 s to stop and P2Pool itself may take 10 s;
    // the worker must not hold the stop for a download.
    // Look here if: the drop takes the feed's whole delay.
    #[test]
    fn dropping_the_worker_does_not_wait_for_a_hanging_check() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-hang", |feed| feed);
        let feed = Arc::new(HookFeed {
            inner: s.feed.clone(),
            url: release::RELEASES.into(),
            hook: Box::new(|| std::thread::sleep(Duration::from_secs(4))),
        });
        let worker = Worker::start(
            context(&s.home, s.target.clone(), feed),
            Duration::from_millis(10),
        );
        std::thread::sleep(Duration::from_millis(200));
        let began = Instant::now();
        drop(worker);
        let took = began.elapsed();
        assert!(took >= Duration::from_secs(1), "{took:?}");
        assert!(took < Duration::from_secs(3), "{took:?}");
        // The detached check finds the worker stopped and writes nothing.
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: GitHub's rate limit sets the next check.
    // Why: Tor exits hit the limit often; the worker must wait as asked,
    // and never check more often than every ten minutes.
    // Look here if: the wait is shorter than the interval.
    #[test]
    fn a_rate_limit_waits_as_asked_but_never_less_than_the_interval() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-limited", |feed| feed);
        for (asked, waits) in [(3600, 3600), (601, 601), (599, 600), (60, 600)] {
            let feed = Arc::new(FakeFeed::new().with_error(
                release::RELEASES,
                FeedError::RateLimited(Duration::from_secs(asked)),
            ));
            let ctx = context(&s.home, s.target.clone(), feed);
            let (_, wait) = tick(&ctx, UpdateState::default(), 1000);
            assert_eq!(wait, Some(Duration::from_secs(waits)), "{asked}");
        }
        assert!(s.target.replaced().is_empty());
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: `start_live`, the setup `pickaxe p2pool run` and `OwnNode`
    // share, runs P2Pool in a slot with a worker that swaps in a newer
    // signed release while it runs; with no updates it starts no worker.
    // Why: any running P2Pool updates in the background when auto-update
    // is on.
    // Look here if: the new script never starts, or a worker runs with
    // `--no-update`.
    #[cfg(unix)]
    #[test]
    fn p2pool_run_starts_a_worker_like_own_node() {
        let home = test_dir("worker-live");
        let script = |started: &str| {
            format!(
                "#!/bin/sh\ntrap 'exit 0' TERM\ntouch {}\nwhile :; do sleep 0.1; done\n",
                home.join(started).display()
            )
        };
        let old = archive(&[(BINARY, script("one.started").as_bytes())]);
        let running =
            release::install_archive(&home, "v0.0.1", asset(), &old, release::sha256(&old))
                .unwrap();
        let new = archive(&[(BINARY, script("two.started").as_bytes())]);
        let feed = Arc::new(unsigned_feed("v0.0.2", &new));
        let plan = Plan {
            binary: running.binary.clone(),
            tag: running.tag.clone(),
            home: home.clone(),
            network: crate::config::MiningNetwork::Chipnet,
            settings: Settings::default(),
            node_url: "https://node.example:48332".into(),
            login: None,
            zmq: "tcp://node.example:28332".into(),
            bootstrap_address: "bchtest:qrzq5f9ltv70u4su7d40agd4nlnp8qlgqcma6x2tvp".into(),
            authority_secret: [7; 32],
            node_p2p: None,
            operator: None,
            standalone: true,
            tor: None,
            dial: std::sync::OnceLock::new(),
        };
        // The API answers, for each version: the worker checks only while
        // the running P2Pool serves.
        let port = crate::http::tests::serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK"
                .to_vec();
            60
        ]);
        let updates = Updates {
            feed: feed.clone(),
            verify: signed,
            every: Duration::from_millis(200),
        };
        let live = start_live(plan, running, port, Some(updates)).unwrap();
        assert!(live.worker.is_some());
        wait_until("v0.0.1 started", || home.join("one.started").exists());
        wait_until("v0.0.2 swapped in", || {
            home.join("two.started").exists() && live.slot.installed().tag == "v0.0.2"
        });
        assert!(live.report.lock().unwrap().updating);
        assert_eq!(release::installed(&home).unwrap().unwrap().tag, "v0.0.2");
        let (plan, installed, slot) = (live.slot.plan(), live.slot.installed(), live.slot.clone());
        drop(live);
        assert_eq!(slot.state(), State::Stopped);
        // `--no-update`: P2Pool runs in its slot and no worker starts.
        let live = start_live(plan, installed, port, None).unwrap();
        assert!(live.worker.is_none());
        drop(live);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
