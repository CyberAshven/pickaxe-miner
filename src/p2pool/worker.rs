//! The worker that updates a running P2Pool: a thread that runs the
//! decisions of `autoupdate` against the P2Pool in its slot. Every ten
//! minutes, while the running P2Pool answers its API, it looks for a newer
//! release. A signed one is downloaded and unpacked beside the running
//! version, then swapped in, and rolled back when its API does not answer
//! within the health window. `OwnNode` (the window, `stratum-v2 serve` and
//! the service) and `pickaxe p2pool run` start P2Pool through `start_live`,
//! so each of them runs one.
use super::autoupdate::{self, Action, Build, Offer, Swap, UpdateState};
use super::feed::{Feed, FeedError, GitHub};
use super::launch::Plan;
use super::release::{self, Check, Installed, Release, Verified};
use super::slot::{Slot, Target};
use super::{store, Settings};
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
    /// P2Pool's share-chain store. Every swap readies it for the next build
    /// (`store::hand_over`).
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
    tick_every(ctx, state, &|| now, autoupdate::CHECK_EVERY, &running)
}

/// `tick` with the worker's own interval and its `stop` flag. A worker
/// stopped before an install begins, or before its swap, keeps nothing of
/// the step: installed.json is as it was, the state file keeps at most the
/// swap saved before the download (which the next start drops, since
/// installed.json does not name its build), and the `None` wait ends the
/// thread.
fn tick_every(
    ctx: &Context,
    state: UpdateState,
    clock: &dyn Fn() -> u64,
    every: Duration,
    stop: &AtomicBool,
) -> (UpdateState, Option<Duration>) {
    let now = clock();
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
            let mut state = state;
            // Gone back by hand, the build that starts next needs it, too.
            let running = Build::of_installed(&ctx.target.installed());
            let named = release::installed(&ctx.home).ok().flatten();
            let stays = named.is_none_or(|named| Build::of_installed(&named).same(&running));
            let tidied = if stays {
                store::tidy(&ctx.store, now)
            } else {
                Ok(())
            };
            if let Err(error) = tidied {
                state.last_update = Some(format!(
                    "The old share-chain store was not deleted: {error}"
                ));
            }
            if auto_update {
                autoupdate::decide(&state, &ctx.target.installed(), offer(ctx), true, now)
            } else {
                (state, Vec::new())
            }
        }
    };
    let mut wait = every;
    for action in actions {
        match action {
            Action::Install { release, verified } => {
                if !install(ctx, &mut state, &release, &verified, stop) {
                    state.swap = None;
                    return (state, None);
                }
                // The new build gets its whole window, however long the
                // download and the copy of the store took.
                if let Some(swap) = state.swap.as_mut() {
                    swap.started_at = clock();
                }
            }
            Action::Rollback => {
                let Some(swap) = &swap else { continue };
                if let Err(error) = roll_back(ctx, swap) {
                    state.last_update = Some(format!(
                        "{} did not start, and going back to {} failed: {error}",
                        swap.to.tag, swap.from.tag
                    ));
                    // The new build still runs, or the slot started it again.
                    // It gets another window, and then this is tried again.
                    state.swap = Some(Swap {
                        started_at: clock(),
                        ..swap.clone()
                    });
                    continue;
                }
                let runs = ctx.target.installed();
                if !Build::of_installed(&runs).same(&swap.from) {
                    // Installed by hand meanwhile.
                    let (failed, runs) = (&swap.to.tag, runs.tag);
                    state.last_update = Some(format!("{failed} did not start; now on {runs}"));
                }
            }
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
    let verified = match (ctx.verify)(&release, ctx.feed.as_ref()) {
        Ok(verified) => verified,
        Err(error) => return Offer::Failed(error),
    };
    // The verified checksum names the build, also when GitHub gives none.
    let release = Release {
        digest: Some(verified.sha256),
        ..release
    };
    // The file, not the running build: `pickaxe p2pool rollback` changes only
    // that until P2Pool starts again.
    let installed = release::installed(&ctx.home).ok().flatten();
    if installed.is_some_and(|installed| installed.went_back_from(&release)) {
        return Offer::UpToDate;
    }
    autoupdate::classify(release, verified, Version::running())
}

/// Downloads the release `decide` chose beside the running one, then swaps it
/// in. A failed download changes nothing: the swap `decide` opened is closed
/// again, and the next check retries. False when `stop` was set before the
/// download began or before the swap: nothing of the install is kept then but
/// its unused version folder.
fn install(
    ctx: &Context,
    state: &mut UpdateState,
    release: &Release,
    verified: &Verified,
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
    // it does not.
    let _ = state.save(&ctx.home);
    let new = match release::fetch(&ctx.home, release, verified, ctx.feed.as_ref()) {
        // The way back leads to the build that runs now, which is not always
        // the one installed.json names: somebody may have gone back by hand.
        Ok(new) => new.after(ctx.target.installed()),
        Err(error) => {
            state.swap = None;
            state.last_update = Some(format!("P2Pool {} did not download: {error}", release.tag));
            return true;
        }
    };
    if stop.load(Ordering::SeqCst) {
        return false;
    }
    lock(&ctx.report).updating = true;
    match change_over(ctx, new, &swap.from, true, || Ok(())) {
        Ok(()) => true,
        // Stopped before the store changed hands. The next start drops the
        // swap saved above.
        Err(_) if stop.load(Ordering::SeqCst) => false,
        // The slot started the running build again.
        Err(error) => {
            state.last_update = Some(format!("{} ({error})", swap.did_not_start()));
            state.swap = None;
            state.failed = Some(swap.to.clone());
            lock(&ctx.report).rolled_back = true;
            true
        }
    }
}

/// Goes back to the build before `swap`'s new one, which did not answer, and
/// to its store.
fn roll_back(ctx: &Context, swap: &Swap) -> Result<(), String> {
    let named = recorded(ctx)?;
    // Changed meanwhile (a rollback or an install by hand), what it names now
    // runs.
    let next = if Build::of_installed(&named).same(&swap.to) {
        named.clone().the_one_before()?
    } else {
        named.clone()
    };
    let wanted = next.clone();
    // Also changed while the new build stopped, which takes up to 10 seconds.
    change_over(ctx, next, &swap.to, false, || match recorded(ctx)? {
        now if now == named || now == wanted => Ok(()),
        now => Err(format!("installed.json names {} by now", now.tag)),
    })?;
    lock(&ctx.report).rolled_back = true;
    Ok(())
}

/// What installed.json names: what runs, when it is missing.
fn recorded(ctx: &Context) -> Result<Installed, String> {
    Ok(release::installed(&ctx.home)?.unwrap_or_else(|| ctx.target.installed()))
}

/// Puts `next` in place of `ran`.
///
/// What: once P2Pool has stopped and `check` has nothing against it,
/// installed.json names `next`, and the store becomes the one of `next`
/// (`store::hand_over`, also for `fresh`). On an error both are as they were,
/// and `ran` runs on.
/// Why: written earlier, installed.json had to be put back whenever a download
/// broke off, Pickaxe was stopped or the slot failed, and that undid what
/// somebody did by hand meanwhile.
/// Look here if: installed.json names another build than the one that runs, or
/// a rollback by hand does not last.
fn change_over(
    ctx: &Context,
    next: Installed,
    ran: &Build,
    fresh: bool,
    check: impl Fn() -> Result<(), String>,
) -> Result<(), String> {
    let build = Build::of_installed(&next);
    ctx.target.replace(next.clone(), &mut || {
        check()?;
        let named = recorded(ctx)?;
        release::save(&ctx.home, &next)?;
        store::hand_over(&ctx.store, ran, &build, fresh).map_err(|error| {
            match release::save(&ctx.home, &named) {
                Err(again) => format!("{error}; installed.json was not put back: {again}"),
                Ok(()) => error,
            }
        })
    })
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
        let (next, after) = tick_every(ctx, state, &unix_now, every, stop);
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
        state.swap = None;
        let _ = state.save(home);
    }
    state
}

/// Readies the share-chain store for `installed`, before it starts.
///
/// What: what a swap does, for a build that came in another way.
/// Why: somebody went back by hand or installed a release by hand, or Pickaxe
/// was stopped in the middle of a swap or a rollback. A P2Pool does not start
/// on a store that a newer one has added a table to.
/// Look here if: P2Pool ends with "Column families not opened" after `pickaxe
/// p2pool rollback`, or shares are missing after it.
fn ready_store(home: &Path, store: &Path, installed: &Installed) -> Result<(), String> {
    let build = Build::of_installed(installed);
    let state = UpdateState::load(home);
    if let Some(other) = installed.previous.as_deref() {
        // The other one was installed later when somebody went back by hand.
        let (older, newer) = if other.installed_at > installed.installed_at {
            (installed, other)
        } else {
            (other, installed)
        };
        let (first, last) = (older.installed_at, newer.installed_at);
        let (older, newer) = (Build::of_installed(older), Build::of_installed(newer));
        // v0.0.9 went back by itself from a build that did not answer.
        let failed = state.failed.is_some_and(|failed| failed.same(&newer));
        let ran = if failed { &build } else { &newer };
        store::label_old(store, (&older, first), (ran, last))?;
    }
    let swap = state.swap.filter(|swap| swap.to.same(&build));
    // By hand, a build without a known store format runs on with the store, as
    // one that somebody built themselves does.
    let fresh = swap.is_some();
    let ran = swap.map_or(build.clone(), |swap| swap.from);
    store::hand_over(store, &ran, &build, fresh)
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
/// run` both start P2Pool here; `--no-update` passes no `updates`. Nothing
/// starts when the store cannot be readied: on the store of another build
/// there is no way back.
pub fn start_live(
    plan: Plan,
    installed: Installed,
    api_port: u16,
    updates: Option<Updates>,
) -> Result<Live, String> {
    let (home, store) = (plan.home.clone(), plan.store_path());
    ready_store(&home, &store, &installed).map_err(|error| {
        format!(
            "P2Pool {} did not start, its share-chain store is not ready: {error}",
            installed.tag
        )
    })?;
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
    use super::super::autoupdate::{Build, Swap, CHECK_EVERY};
    use super::super::feed::tests::FakeFeed;
    use super::super::feed::FeedError;
    use super::super::launch::State;
    use super::super::release::tests::archive;
    use super::super::release::{self, ReleaseInfo, BINARY};
    use super::super::screen::tests::unsigned_feed;
    use super::super::store::tests::{opened_at, run as p2pool, with, Fault};
    use super::super::store::{aside_path, belongs};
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
        /// The next `replace` fails with this before `between`, as the slot
        /// does when the new configuration cannot be written.
        fail_next: Mutex<Option<String>>,
        /// The next `replace` sets this and starts nothing, as the slot does
        /// when Pickaxe is stopped.
        stop_next: Mutex<Option<Arc<AtomicBool>>>,
        /// Runs in the next `replace`, while the old child stops.
        while_it_stops: Mutex<Option<Box<dyn FnOnce() + Send>>>,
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
                stop_next: Mutex::new(None),
                while_it_stops: Mutex::new(None),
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
            if let Some(stop) = self.stop_next.lock().unwrap().take() {
                stop.store(true, Ordering::SeqCst);
                return Err("P2Pool is stopping".into());
            }
            if let Some(error) = self.fail_next.lock().unwrap().take() {
                return Err(error);
            }
            if let Some(run) = self.while_it_stops.lock().unwrap().take() {
                run();
            }
            between()?;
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

    // What: a check finds a newer signed release, unpacks it beside the
    // running one, then asks the slot to swap it in.
    // Why: the running P2Pool must keep serving through the download, and
    // installed.json names it until the swap.
    // Look here if: installed.json names a build before its swap.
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
        // Downloaded before the swap, beside the running one.
        assert_eq!(named.as_deref(), Some("v0.0.1"));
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
        // No store yet, so none went aside; the new build has its own.
        assert!(belongs(&s.ctx.store, &swap.to));
        assert!(!aside_path(&s.ctx.store).exists());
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
        assert!(!store.join("shares").exists());
        assert_eq!(
            std::fs::read(aside_path(&store).join("shares")).unwrap(),
            b"old chain"
        );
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
        // The new build's store lies aside for a day, as any other.
        assert!(!belongs(
            &store,
            &Build::of_installed(&s.target.replaced()[0].0)
        ));
        assert!(belongs(
            &aside_path(&store),
            &Build::of_installed(&s.target.replaced()[0].0)
        ));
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
    // be written), or the store cannot be kept for the running one.
    // Why: the slot starts the running build again, which needs its store, and
    // installed.json has to name it.
    // Look here if: the store lies aside or installed.json names v0.0.2.
    #[cfg(unix)]
    #[test]
    fn a_new_build_the_slot_cannot_start_leaves_the_running_one_and_its_store() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        for configured in [false, true] {
            let s = on_a_store("worker-replace-fails", STORE_FORMAT);
            let store = s.ctx.store.clone();
            let why = if configured {
                // A file that cannot be copied.
                std::os::unix::fs::symlink(s.home.join("gone"), store.join("000008.log")).unwrap();
                "000008.log"
            } else {
                *s.target.fail_next.lock().unwrap() = Some("chipnet.toml: disk full".into());
                "disk full"
            };
            let (state, wait) = tick(&s.ctx, UpdateState::default(), 1000);
            assert_eq!(s.target.replaced().len(), 1);
            assert_eq!(s.target.installed(), s.running);
            assert_eq!(installed_now(&s), s.running);
            assert!(belongs(&store, &Build::of_installed(&s.running)));
            assert!(!aside_path(&store).exists());
            assert_eq!(p2pool("a", &store).as_deref(), Ok("aa"));
            assert_eq!(
                state.failed.as_ref().map(|build| build.tag.as_str()),
                Some("v0.0.2")
            );
            assert_eq!(state.swap, None);
            let note = state.last_update.clone().unwrap();
            assert!(
                note.starts_with("v0.0.2 did not start; back on v0.0.1") && note.contains(why),
                "{note}"
            );
            let report = report(&s.ctx);
            assert!(report.rolled_back && !report.updating);
            assert_eq!(wait, Some(CHECK_EVERY));
            // The failed build is not tried again at the next check.
            let (_, _) = tick(&s.ctx, state, 1600);
            assert_eq!(s.target.replaced().len(), 1);
            std::fs::remove_dir_all(&s.home).unwrap();
        }
    }

    /// `setup` with a running build that names `format` as its store format,
    /// on a store that it ran on once. `p2pool("a", ..)` is the running one
    /// from here on and `p2pool("b", ..)` the new one, which adds a table.
    fn on_a_store(name: &str, format: impl Into<Option<u32>>) -> Setup {
        let mut s = setup(name, |feed| feed);
        s.running.store_format = format.into();
        write_installed(&s.home, &s.running);
        s.target.set_installed(s.running.clone());
        ready_store(&s.home, &s.ctx.store, &s.running).unwrap();
        assert_eq!(p2pool("a", &s.ctx.store).as_deref(), Ok("a"));
        s
    }

    fn write_installed(home: &Path, installed: &Installed) {
        let text = serde_json::to_string(installed).unwrap();
        std::fs::write(home.join("installed.json"), text).unwrap();
    }

    fn installed_now(s: &Setup) -> Installed {
        release::installed(&s.home).unwrap().unwrap()
    }

    // What: a new build with the store format of the running one adds a table
    // to the store, and then does not answer, or the slot cannot start it.
    // Why: the program before it does not open that store, so going back
    // needs the store from before the swap.
    // Look here if: P2Pool stays down after a rollback.
    #[test]
    fn going_back_gets_the_store_from_before_also_with_the_same_format() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        for starts in [true, false] {
            let s = on_a_store("worker-same-format", STORE_FORMAT);
            let store = s.ctx.store.clone();
            if !starts {
                *s.target.fail_next.lock().unwrap() = Some("chipnet.toml: disk full".into());
            }
            let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
            if starts {
                // The new build goes on with the store.
                assert_eq!(p2pool("b", &store).as_deref(), Ok("ab"));
                s.target.answered.store(false, Ordering::SeqCst);
                let (state, _) = tick(&s.ctx, state, 1120);
                assert!(state.failed.is_some());
            }
            assert_eq!(s.target.installed().tag, "v0.0.1");
            assert_eq!(installed_now(&s).tag, "v0.0.1");
            assert!(belongs(&store, &Build::of_installed(&s.running)));
            assert_eq!(p2pool("a", &store).as_deref(), Ok("aa"));
            std::fs::remove_dir_all(&s.home).unwrap();
        }
    }

    // What: Pickaxe is stopped in the middle of a swap: after the store was
    // handed over, or before, when installed.json names the new build already.
    // Why: the new build starts on the store at the next start of Pickaxe, and
    // may add a table to it just the same.
    // Look here if: P2Pool stays down after an update that a power cut hit.
    #[test]
    fn a_swap_cut_short_still_goes_back_to_the_store_from_before() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let same = Some(STORE_FORMAT);
        for (format, before) in [
            (same, false),
            (same, true),
            (Some(13), false),
            (Some(13), true),
            (None, false),
            (None, true),
        ] {
            let s = on_a_store("worker-cut", format);
            let store = s.ctx.store.clone();
            let (_, _) = tick(&s.ctx, UpdateState::default(), 1000);
            let new = installed_now(&s);
            assert_eq!(new.tag, "v0.0.2");
            let (from, to) = (Build::of_installed(&s.running), Build::of_installed(&new));
            if before {
                store::hand_over(&store, &to, &from, false).unwrap();
                std::fs::remove_dir_all(aside_path(&store)).unwrap();
            }
            // Pickaxe starts again, with the build installed.json names.
            ready_store(&s.home, &store, &new).unwrap();
            let again = resumed(&s.home, 2000);
            assert!(again.swap.is_some());
            let own = if format == same { "ab" } else { "b" };
            assert_eq!(
                p2pool("b", &store).as_deref(),
                Ok(own),
                "{format:?} {before}"
            );
            s.target.answered.store(false, Ordering::SeqCst);
            let (_, _) = tick(&s.ctx, again, 2120);
            assert_eq!(s.target.installed().tag, "v0.0.1");
            assert_eq!(p2pool("a", &store).as_deref(), Ok("aa"));
            std::fs::remove_dir_all(&s.home).unwrap();
        }
    }

    // What: `pickaxe p2pool rollback` and `pickaxe p2pool update` between two
    // starts of P2Pool, with no update worker.
    // Why: they change only installed.json, and the program from before does
    // not open a store with a table more.
    // Look here if: P2Pool does not start after a rollback by hand, or the
    // store of the other build does not come back.
    #[test]
    fn each_build_gets_its_own_store_back_when_somebody_goes_back_by_hand() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = on_a_store("worker-by-hand", STORE_FORMAT);
        let store = s.ctx.store.clone();
        let start = || ready_store(&s.home, &store, &installed_now(&s)).unwrap();
        start();
        assert!(
            !aside_path(&store).exists(),
            "the same build again needs no copy"
        );
        let new = archive(&[(BINARY, b"node two")]);
        release::install_archive(&s.home, "v0.0.2", asset(), &new, release::sha256(&new)).unwrap();
        start();
        assert_eq!(p2pool("b", &store).as_deref(), Ok("ab"));
        // Back by hand, forward by hand: each goes on with its own store.
        for (name, shares) in [("a", "aa"), ("b", "abb"), ("a", "aaa")] {
            release::rollback(&s.home).unwrap();
            start();
            start();
            assert_eq!(p2pool(name, &store).as_deref(), Ok(shares));
        }
        // The store of another network has nothing to do with it.
        let other = s.home.join("store-mainnet-main.db");
        ready_store(&s.home, &other, &installed_now(&s)).unwrap();
        assert!(other.exists() && !aside_path(&other).exists());
        assert_eq!(p2pool("b", &aside_path(&store)).as_deref(), Ok("abbb"));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    /// Installs `archive` as `tag` by hand: no swap, and P2Pool runs on.
    fn by_hand(s: &Setup, tag: &str, archive: &[u8], store_format: Option<u32>) -> Installed {
        let sha256 = release::sha256(archive);
        let mut installed =
            release::install_archive(&s.home, tag, asset(), archive, sha256).unwrap();
        installed.store_format = store_format;
        write_installed(&s.home, &installed);
        installed
    }

    // What: updates by hand to a release with another store format, also one
    // after another while the store of this network was not in use.
    // Why: no swap is open then, and P2Pool refuses a store of another format.
    // Look here if: P2Pool stays down after `pickaxe p2pool update`, or after a
    // change of network some updates later.
    #[test]
    fn an_update_by_hand_to_another_store_format_starts_with_an_empty_store() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        for (formats, shares) in [(&[14][..], "b"), (&[13], "ab"), (&[14, 14], "b")] {
            let s = on_a_store("worker-by-hand-format", 13);
            let store = s.ctx.store.clone();
            for (at, format) in formats.iter().enumerate() {
                let new = archive(&[(BINARY, format!("node {at}").as_bytes())]);
                by_hand(&s, &format!("v0.1.{at}"), &new, Some(*format));
            }
            ready_store(&s.home, &store, &installed_now(&s)).unwrap();
            assert_eq!(p2pool("b", &store).as_deref(), Ok(shares), "{formats:?}");
            assert_eq!(p2pool("a", &aside_path(&store)).as_deref(), Ok("aa"));
            std::fs::remove_dir_all(&s.home).unwrap();
        }
    }

    // What: an update by hand before the first start with this Pickaxe, whose
    // store Pickaxe v0.0.9 left without a label, and back by hand.
    // Why: the new build took the store for its own, without a copy.
    // Look here if: a rollback right after an update of Pickaxe fails.
    #[test]
    fn a_store_without_a_label_is_kept_before_an_update_by_hand() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-no-label", |feed| feed);
        let store = s.ctx.store.clone();
        p2pool("a", &store).unwrap();
        opened_at(&store, s.running.installed_at - 1);
        by_hand(&s, "v0.0.2", &archive(&[(BINARY, b"node two")]), None);
        ready_store(&s.home, &store, &installed_now(&s)).unwrap();
        assert_eq!(p2pool("b", &store).as_deref(), Ok("ab"));
        release::rollback(&s.home).unwrap();
        ready_store(&s.home, &store, &installed_now(&s)).unwrap();
        assert_eq!(p2pool("a", &store).as_deref(), Ok("aa"));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: somebody goes back by hand while the newer build runs on, and then
    // the next release comes and does not answer, or the slot cannot start it.
    // Why: installed.json named the older build, so the way back led to it and
    // not to the one that ran, whose store lies aside.
    // Look here if: P2Pool stays down after a rollback, or the status names
    // another build than the one that runs.
    #[test]
    fn the_way_back_leads_to_the_build_that_ran() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        for starts in [true, false] {
            let s = on_a_store("worker-way-back", STORE_FORMAT);
            let store = s.ctx.store.clone();
            let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
            assert_eq!(p2pool("b", &store).as_deref(), Ok("ab"));
            let (state, _) = tick(&s.ctx, state, 1005);
            let second = installed_now(&s);
            release::rollback(&s.home).unwrap();
            let third = archive(&[(BINARY, b"node three")]);
            let feed = Arc::new(unsigned_feed("v0.0.3", &third));
            let ctx = context(&s.home, s.target.clone(), feed);
            if !starts {
                *s.target.fail_next.lock().unwrap() = Some("chipnet.toml: disk full".into());
            }
            let (state, _) = tick(&ctx, state, 2000);
            if starts {
                assert_eq!(installed_now(&s).tag, "v0.0.3");
                assert_eq!(p2pool("c", &store).as_deref(), Ok("abc"));
                s.target.answered.store(false, Ordering::SeqCst);
                let (_, _) = tick(&ctx, state, 2120);
            }
            assert_eq!(s.target.installed().tag, "v0.0.2");
            // A swap that never came leaves the rollback by hand as it was.
            let named = if starts { "v0.0.2" } else { "v0.0.1" };
            assert_eq!(installed_now(&s).tag, named);
            assert!(belongs(&store, &Build::of_installed(&second)));
            assert_eq!(p2pool("b", &store).as_deref(), Ok("abb"));
            std::fs::remove_dir_all(&s.home).unwrap();
        }
    }

    // What: a new build is swapped in, and each change on the disk fails in
    // turn, also while a rollback by hand waits for the next start.
    // Why: the running build goes on. Its store must be its own, and the record
    // must say what it said before: the rollback by hand is still to come.
    // Look here if: after an update that failed, P2Pool runs on a store labelled
    // for another build, or a rollback by hand does not last.
    #[test]
    fn a_swap_that_fails_changes_neither_the_store_nor_the_record() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        for back in [false, true] {
            for good in 0.. {
                let s = on_a_store("worker-each-change", STORE_FORMAT);
                let store = s.ctx.store.clone();
                let (mut ctx, mut state) = (
                    context(&s.home, s.target.clone(), s.feed.clone()),
                    UpdateState::default(),
                );
                if back {
                    state = tick(&ctx, tick(&ctx, state, 1000).0, 1005).0;
                    p2pool("b", &store).unwrap();
                    release::rollback(&s.home).unwrap();
                    let third = archive(&[(BINARY, b"node three")]);
                    ctx.feed = Arc::new(unsigned_feed("v0.0.3", &third));
                }
                let (ran, named) = (s.target.installed(), installed_now(&s));
                let (done, came) = with(Fault::Fail(1), good, || tick(&ctx, state, 2000));
                let (state, _) = done.unwrap();
                let at = format!("back {back}, {good}: {:?}", state.last_update);
                if state.swap.is_none() {
                    assert_eq!(s.target.installed(), ran, "{at}");
                    assert_eq!(installed_now(&s), named, "{at}");
                }
                let runs = Build::of_installed(&s.target.installed());
                assert!(belongs(&store, &runs), "{at}");
                std::fs::remove_dir_all(&s.home).unwrap();
                if !came {
                    assert!(state.swap.is_some() && good > 5, "{at}");
                    break;
                }
            }
        }
    }

    // What: installed.json is gone when a new build does not answer.
    // Why: the way back is known from the build that runs, too.
    // Look here if: P2Pool stays down because installed.json is missing.
    #[test]
    fn going_back_needs_no_record() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = on_a_store("worker-no-record", STORE_FORMAT);
        let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
        std::fs::remove_file(s.home.join("installed.json")).unwrap();
        s.target.answered.store(false, Ordering::SeqCst);
        let (_, _) = tick(&s.ctx, state, 1120);
        assert_eq!(s.target.installed().tag, "v0.0.1");
        assert_eq!(installed_now(&s).tag, "v0.0.1");
        assert_eq!(p2pool("a", &s.ctx.store).as_deref(), Ok("aa"));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: a new build does not answer, and while it is stopped somebody
    // installs the next release by hand.
    // Why: the way back wrote the older build over it in installed.json, and
    // the install by hand was gone without a word.
    // Look here if: P2Pool is on an older build after `pickaxe p2pool update`,
    // or the status names another build than the one that runs.
    #[test]
    fn an_update_by_hand_while_the_silent_build_stops_is_not_undone() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = on_a_store("worker-by-hand-meanwhile", STORE_FORMAT);
        let store = s.ctx.store.clone();
        let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
        let second = Build::of_installed(&installed_now(&s));
        assert_eq!(p2pool("b", &store).as_deref(), Ok("ab"));
        s.target.answered.store(false, Ordering::SeqCst);
        let home = s.home.clone();
        *s.target.while_it_stops.lock().unwrap() = Some(Box::new(move || {
            let third = archive(&[(BINARY, b"node three")]);
            let sha256 = release::sha256(&third);
            release::install_archive(&home, "v0.0.3", asset(), &third, sha256).unwrap();
        }));
        let (state, _) = tick(&s.ctx, state, 1120);
        // The silent build runs on, and the next try follows the record.
        assert_eq!(installed_now(&s).tag, "v0.0.3");
        assert_eq!(s.target.installed().tag, "v0.0.2");
        assert!(belongs(&store, &second));
        let note = state.last_update.clone().unwrap();
        assert!(note.contains("installed.json names v0.0.3"), "{note}");
        let (state, _) = tick(&s.ctx, state, 1240);
        assert_eq!(s.target.installed().tag, "v0.0.3");
        assert_eq!(installed_now(&s).tag, "v0.0.3");
        assert_eq!(p2pool("c", &store).as_deref(), Ok("abc"));
        let note = Some("v0.0.2 did not start; now on v0.0.3");
        assert_eq!((state.last_update.as_deref(), state.swap), (note, None));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: somebody goes back by hand while the silent build stops.
    // Why: that is where the way back leads anyway.
    // Look here if: P2Pool takes two minutes more to come back.
    #[test]
    fn a_rollback_by_hand_while_the_silent_build_stops_costs_no_time() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = on_a_store("worker-back-meanwhile", STORE_FORMAT);
        let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
        s.target.answered.store(false, Ordering::SeqCst);
        let home = s.home.clone();
        *s.target.while_it_stops.lock().unwrap() = Some(Box::new(move || {
            release::rollback(&home).unwrap();
        }));
        let (state, _) = tick(&s.ctx, state, 1120);
        assert_eq!(s.target.installed().tag, "v0.0.1");
        assert_eq!(installed_now(&s).tag, "v0.0.1");
        let note = Some("v0.0.2 did not start; back on v0.0.1");
        assert_eq!(state.last_update.as_deref(), note);
        assert_eq!(p2pool("a", &s.ctx.store).as_deref(), Ok("aa"));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: a release is withdrawn, and the one before it is the newest again.
    // Why: nobody went back from that one, and the withdrawn one is to go.
    // Look here if: a computer stays on a release that was withdrawn.
    #[test]
    fn a_withdrawn_release_gives_way_to_the_one_before_it() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let mut s = on_a_store("worker-withdrawn", STORE_FORMAT);
        s.running.installed_at = 10;
        write_installed(&s.home, &s.running);
        s.target.set_installed(s.running.clone());
        let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
        let (state, _) = tick(&s.ctx, state, 1005);
        assert_eq!(s.target.installed().tag, "v0.0.2");
        let feed = Arc::new(unsigned_feed("v0.0.1", &s.old));
        let ctx = context(&s.home, s.target.clone(), feed);
        let (_, _) = tick(&ctx, state, 2000);
        assert_eq!(s.target.installed().tag, "v0.0.1");
        assert_eq!(p2pool("a", &s.ctx.store).as_deref(), Ok("aa"));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: Pickaxe is stopped in the middle of a swap, while the running
    // build still stops.
    // Why: nobody went back from the new build, so the next start runs the old
    // one on its store and then installs the new one.
    // Look here if: an update never comes after Pickaxe was stopped during it.
    #[test]
    fn a_stop_during_the_swap_only_puts_the_update_off() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = on_a_store("worker-stopped-swap", STORE_FORMAT);
        let (store, stop) = (s.ctx.store.clone(), Arc::new(AtomicBool::new(false)));
        *s.target.stop_next.lock().unwrap() = Some(stop.clone());
        let clock = || 1000;
        let (_, wait) = tick_every(&s.ctx, UpdateState::default(), &clock, CHECK_EVERY, &stop);
        assert_eq!((wait, s.target.replaced().len()), (None, 1));
        assert_eq!(installed_now(&s), s.running);
        ready_store(&s.home, &store, &s.running).unwrap();
        assert_eq!(p2pool("a", &store).as_deref(), Ok("aa"));
        let (_, _) = tick(&s.ctx, resumed(&s.home, 2000), 2000);
        assert_eq!(s.target.installed().tag, "v0.0.2");
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: in a swap the store went aside, but the new build's did not come
    // and the old one's did not come back. The old build made a new one, and
    // Pickaxe was stopped.
    // Why: the new one gives way to the store with all the shares.
    // Look here if: shares are gone after an update that failed half way.
    #[test]
    fn a_store_made_in_a_failed_swap_gives_way_at_the_next_start() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = on_a_store("worker-made-anew", STORE_FORMAT);
        let store = s.ctx.store.clone();
        assert_eq!(p2pool("a", &store).as_deref(), Ok("aa"));
        let (_, _) = tick(&s.ctx, UpdateState::default(), 1000);
        std::fs::remove_dir_all(&store).unwrap();
        assert_eq!(p2pool("a", &store).as_deref(), Ok("a"));
        ready_store(&s.home, &store, &installed_now(&s)).unwrap();
        assert_eq!(p2pool("b", &store).as_deref(), Ok("aab"));
        assert_eq!(p2pool("a", &aside_path(&store)).as_deref(), Ok("aaa"));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: somebody goes back by hand, while the newer build still runs or
    // before the next start, with auto-update on.
    // Why: the worker put the newer one in again ten minutes later.
    // Look here if: a rollback by hand does not last, or a rebuilt release is
    // not installed after one.
    #[test]
    fn the_worker_does_not_undo_a_rollback_by_hand() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = on_a_store("worker-not-undone", STORE_FORMAT);
        let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
        let (state, _) = tick(&s.ctx, state, 1005);
        assert_eq!((s.target.replaced().len(), &state.swap), (1, &None));
        release::rollback(&s.home).unwrap();
        let (state, _) = tick(&s.ctx, state, 1605);
        s.target.set_installed(installed_now(&s));
        let (state, _) = tick(&s.ctx, state, 2205);
        assert_eq!(s.target.replaced().len(), 1);
        assert_eq!(installed_now(&s).tag, "v0.0.1");
        // The same tag rebuilt is another build.
        let rebuilt = archive(&[(BINARY, b"node three")]);
        let feed = Arc::new(unsigned_feed("v0.0.2", &rebuilt));
        let ctx = context(&s.home, s.target.clone(), feed);
        let (_, _) = tick(&ctx, state, 2805);
        assert_eq!(s.target.replaced().len(), 2);
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: the stores that an update by Pickaxe v0.0.9 left, with somebody
    // going back by hand after it: before this Pickaxe starts, or later.
    // Why: v0.0.9 wrote nothing down about them, and the older build's store
    // must neither be given to the newer one nor deleted.
    // Look here if: shares are lost at the first start after an update of
    // Pickaxe.
    #[test]
    fn stores_that_an_older_pickaxe_left_go_to_their_builds() {
        for (tag, back_later) in [("v0.0.1", false), ("v0.0.2", true)] {
            let home = test_dir("worker-v009");
            let store = home.join("store-chipnet-mini.db");
            p2pool("a", &aside_path(&store)).unwrap();
            p2pool("b", &store).unwrap();
            let record = |tag: &str, installed_at, previous| Installed {
                tag: tag.into(),
                binary: home.join("installed.json"),
                sha256: tag.into(),
                installed_at,
                signed: true,
                store_format: None,
                previous,
            };
            let (old, new) = (record("v0.0.1", 10, None), record("v0.0.2", 20, None));
            let mut installed = match tag {
                "v0.0.1" => record(tag, 10, Some(Box::new(new))),
                _ => record(tag, 20, Some(Box::new(old))),
            };
            write_installed(&home, &installed);
            ready_store(&home, &store, &installed).unwrap();
            if back_later {
                assert_eq!(p2pool("b", &store).as_deref(), Ok("bb"));
                installed = release::rollback(&home).unwrap();
                ready_store(&home, &store, &installed).unwrap();
            }
            assert_eq!(p2pool("a", &store).as_deref(), Ok("aa"), "{tag}");
            assert!(p2pool("b", &aside_path(&store)).unwrap().starts_with('b'));
            std::fs::remove_dir_all(&home).unwrap();
        }
    }

    // What: the store cannot be kept before another build starts.
    // Why: the other build would change the only store there is, and the user
    // has to know why P2Pool does not run.
    // Look here if: P2Pool starts all the same, or nothing says why not.
    #[cfg(unix)]
    #[test]
    fn nothing_starts_on_a_store_that_cannot_be_kept() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = on_a_store("worker-not-kept", STORE_FORMAT);
        let store = s.ctx.store.clone();
        std::os::unix::fs::symlink(s.home.join("gone"), store.join("000008.log")).unwrap();
        let new = archive(&[(BINARY, b"node two")]);
        release::install_archive(&s.home, "v0.0.2", asset(), &new, release::sha256(&new)).unwrap();
        let error = ready_store(&s.home, &store, &installed_now(&s)).unwrap_err();
        assert!(error.contains("000008.log"), "{error}");
        release::rollback(&s.home).unwrap();
        ready_store(&s.home, &store, &installed_now(&s)).unwrap();
        assert_eq!(p2pool("a", &store).as_deref(), Ok("aa"));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: the download takes longer than a new build has to answer.
    // Why: the window began at the check, so after a slow download a good
    // build was taken back at the first look.
    // Look here if: an update over Tor is rolled back at once.
    #[test]
    fn the_new_build_has_its_whole_window_after_a_slow_download() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = setup("worker-slow", |feed| feed);
        let time = Arc::new(std::sync::atomic::AtomicU64::new(1000));
        let clock = time.clone();
        let feed = Arc::new(HookFeed {
            inner: s.feed.clone(),
            url: url(asset()),
            hook: Box::new(move || {
                clock.fetch_add(300, Ordering::SeqCst);
            }),
        });
        let ctx = context(&s.home, s.target.clone(), feed);
        let (now, stop) = (|| time.load(Ordering::SeqCst), AtomicBool::new(false));
        let (state, _) = tick_every(&ctx, UpdateState::default(), &now, CHECK_EVERY, &stop);
        assert_eq!(state.swap.as_ref().map(|swap| swap.started_at), Some(1300));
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
                    ..Build::default()
                },
                to: Build::of_installed(&s.running),
                started_at: 5,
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
    // went back, and P2Pool must not stay down for good after one that failed.
    // Look here if: the report says rolled back, the reason is missing, or
    // P2Pool stays on a build that does not answer.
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
        assert!(!report(&s.ctx).rolled_back);
        // The slot runs the new build again. After its window the worker tries
        // once more.
        assert_eq!(wait, Some(HEALTH_POLL));
        std::fs::write(&s.running.binary, b"node one").unwrap();
        let (state, _) = tick(&s.ctx, state, 1120 + 119);
        assert_eq!(s.target.installed().tag, "v0.0.2");
        let (state, _) = tick(&s.ctx, state, 1120 + 120);
        assert_eq!(s.target.installed().tag, "v0.0.1");
        assert_eq!(state.swap, None);
        let report = report(&s.ctx);
        assert!(report.rolled_back && !report.updating);
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: somebody goes back by hand while the next release downloads, and
    // the download fails, or Pickaxe is stopped.
    // Why: what somebody chose by hand stays, and the newer build runs on
    // until the next start.
    // Look here if: a rollback by hand did nothing.
    #[test]
    fn a_download_that_breaks_off_does_not_undo_a_rollback_by_hand() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        for stopped in [false, true] {
            let s = on_a_store("worker-hand-download", STORE_FORMAT);
            let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
            let (state, _) = tick(&s.ctx, state, 1005);
            let third = archive(&[(BINARY, b"node three")]);
            let broken = FeedError::Failed("connection reset".into());
            let feed = match unsigned_feed("v0.0.3", &third) {
                whole if stopped => whole,
                feed => feed.with_error(&url(asset()), broken),
            };
            let stop = Arc::new(AtomicBool::new(false));
            let (home, flag) = (s.home.clone(), stop.clone());
            let feed = Arc::new(HookFeed {
                inner: Arc::new(feed),
                url: url(asset()),
                hook: Box::new(move || {
                    release::rollback(&home).unwrap();
                    flag.store(stopped, Ordering::SeqCst);
                }),
            });
            let ctx = context(&s.home, s.target.clone(), feed);
            let (_, _) = tick_every(&ctx, state, &|| 2000, CHECK_EVERY, &stop);
            assert_eq!(installed_now(&s).tag, "v0.0.1", "{stopped}");
            assert_eq!(s.target.installed().tag, "v0.0.2");
            std::fs::remove_dir_all(&s.home).unwrap();
        }
    }

    // What: going back fails in the slot, and then the new build answers.
    // Why: installed.json named the build before it, so the next start went
    // back although the status said "Updated", and the build that runs counted
    // as one that does not start.
    // Look here if: another version runs after a restart than before it.
    #[test]
    fn a_build_that_answers_after_going_back_failed_stays() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = on_a_store("worker-late", STORE_FORMAT);
        let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
        assert_eq!(p2pool("b", &s.ctx.store).as_deref(), Ok("ab"));
        s.target.answered.store(false, Ordering::SeqCst);
        *s.target.fail_next.lock().unwrap() = Some("chipnet.toml: disk full".into());
        let (state, _) = tick(&s.ctx, state, 1120);
        assert!(state.failed.is_some() && state.swap.is_some());
        assert!(!report(&s.ctx).rolled_back);
        assert_eq!(installed_now(&s), s.target.installed());
        s.target.answered.store(true, Ordering::SeqCst);
        let (state, _) = tick(&s.ctx, state, 1130);
        assert_eq!((&state.swap, &state.failed), (&None, &None));
        assert_eq!(
            state.last_update.as_deref(),
            Some("Updated P2Pool v0.0.1 to v0.0.2")
        );
        assert_eq!(installed_now(&s).tag, "v0.0.2");
        ready_store(&s.home, &s.ctx.store, &installed_now(&s)).unwrap();
        assert_eq!(p2pool("b", &s.ctx.store).as_deref(), Ok("abb"));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: somebody installs another build by hand while the last one swapped
    // in has not answered yet, and it never does.
    // Why: what somebody chose by hand starts then, not the build before it.
    // Its store format is unknown, so it goes on with the store.
    // Look here if: an update by hand during an automatic one is lost.
    #[test]
    fn a_build_installed_by_hand_during_a_swap_runs_when_the_new_one_fails() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = on_a_store("worker-hand-swap", STORE_FORMAT);
        let store = s.ctx.store.clone();
        let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
        assert_eq!(p2pool("b", &store).as_deref(), Ok("ab"));
        by_hand(&s, "v0.0.3", &archive(&[(BINARY, b"node three")]), None);
        s.target.answered.store(false, Ordering::SeqCst);
        let (state, _) = tick(&s.ctx, state, 1120);
        assert_eq!(state.swap, None);
        assert_eq!(s.target.installed().tag, "v0.0.3");
        assert_eq!(installed_now(&s).tag, "v0.0.3");
        assert_eq!(p2pool("c", &store).as_deref(), Ok("abc"));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: somebody goes back by hand, and the newer build runs on for more
    // than a day before the next start.
    // Why: its day was over, and the store went that the next start needs.
    // Look here if: P2Pool does not start after a rollback by hand.
    #[test]
    fn the_store_aside_waits_for_a_rollback_by_hand() {
        if !release::tests::p2pool_ships_here() {
            return;
        }
        let s = on_a_store("worker-hand-day", STORE_FORMAT);
        let store = s.ctx.store.clone();
        let (state, _) = tick(&s.ctx, UpdateState::default(), 1000);
        assert_eq!(p2pool("b", &store).as_deref(), Ok("ab"));
        let (state, _) = tick(&s.ctx, state, 1005);
        let (state, _) = tick(&s.ctx, state, 1605);
        release::rollback(&s.home).unwrap();
        let (_, _) = tick(&s.ctx, state, 1605 + 86_400);
        ready_store(&s.home, &store, &installed_now(&s)).unwrap();
        assert_eq!(p2pool("a", &store).as_deref(), Ok("aa"));
        std::fs::remove_dir_all(&s.home).unwrap();
    }

    // What: with Pickaxe v0.0.9 somebody went back by hand, or v0.0.9 did it
    // by itself, to a build with another store format, and no store lies aside.
    // Why: after the first the store is still the newer build's, and the older
    // one does not open it. After the second it is the older one's again.
    // Look here if: P2Pool does not start after an update of Pickaxe, or its
    // shares are gone.
    #[test]
    fn a_single_store_from_an_older_pickaxe_goes_to_the_build_that_ran() {
        for (by_itself, shares) in [(false, "a"), (true, "aa")] {
            let home = test_dir("worker-v009-single");
            let store = home.join("store-chipnet-mini.db");
            p2pool(if by_itself { "a" } else { "b" }, &store).unwrap();
            let record = |tag: &str, installed_at, format, previous| Installed {
                tag: tag.into(),
                binary: home.join("installed.json"),
                sha256: tag.into(),
                installed_at,
                signed: true,
                store_format: Some(format),
                previous,
            };
            let newer = record("v0.0.2", 20, 14, None);
            if by_itself {
                let failed = Some(Build::of_installed(&newer));
                let state = UpdateState::default();
                UpdateState { failed, ..state }.save(&home).unwrap();
            }
            let older = record("v0.0.1", 10, 13, Some(Box::new(newer)));
            write_installed(&home, &older);
            ready_store(&home, &store, &older).unwrap();
            assert_eq!(p2pool("a", &store).as_deref(), Ok(shares));
            assert_eq!(aside_path(&store).exists(), !by_itself);
            std::fs::remove_dir_all(&home).unwrap();
        }
    }

    // What: the store aside is deleted a day after the running build first
    // answered, never while a swap is open or P2Pool does not answer, and a
    // failed delete is reported.
    // Why: somebody may still need to go back to it; after a day it only
    // takes disk.
    // Look here if: the aside store goes during a swap or stays after a day.
    #[test]
    fn the_store_aside_goes_after_a_day_but_never_during_a_swap() {
        let s = setup("worker-aside", |feed| feed);
        Settings {
            auto_update: false,
            ..Settings::default()
        }
        .save(&s.home)
        .unwrap();
        let aside = aside_path(&s.ctx.store);
        p2pool("a", &aside).unwrap();
        let healthy = UpdateState::default();
        let swapping = UpdateState {
            swap: Some(Swap {
                started_at: 500 + 86_400,
                ..Swap::default()
            }),
            ..healthy.clone()
        };
        let (_, _) = tick(&s.ctx, healthy.clone(), 500);
        s.target.answered.store(false, Ordering::SeqCst);
        let (_, _) = tick(&s.ctx, healthy.clone(), 500 + 86_400);
        let (_, _) = tick(&s.ctx, swapping, 500 + 86_400);
        s.target.answered.store(true, Ordering::SeqCst);
        let (_, _) = tick(&s.ctx, healthy.clone(), 500 + 86_399);
        assert!(aside.exists());
        let (state, _) = tick(&s.ctx, healthy.clone(), 500 + 86_400);
        assert!(!aside.exists());
        assert_eq!(state.last_update, None);
        // Something there that is not a store directory is not removed.
        std::fs::write(&aside, b"a file").unwrap();
        let (state, _) = tick(&s.ctx, healthy, 500 + 86_400);
        let note = state.last_update.unwrap();
        assert!(note.starts_with("The old share-chain store "), "{note}");
        assert!(aside.exists());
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
                    ..Build::default()
                },
                to,
                started_at: 5,
            }),
            ..UpdateState::default()
        };
        let replaced = open(Build {
            tag: "v0.0.2".into(),
            sha256: "bb".repeat(32),
            ..Build::default()
        });
        replaced.save(&s.home).unwrap();
        assert_eq!(resumed(&s.home, 5000), UpdateState::default());
        assert_eq!(UpdateState::load(&s.home), UpdateState::default());
        // The same tag rebuilt is another build too.
        let rebuilt = open(Build {
            tag: "v0.0.1".into(),
            sha256: "bb".repeat(32),
            ..Build::default()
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
        let (_, wait) = tick_every(
            &s.ctx,
            UpdateState::default(),
            &|| 1000,
            CHECK_EVERY,
            &stopped,
        );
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
        let (_, wait) = tick_every(&ctx, UpdateState::default(), &|| 1000, CHECK_EVERY, &stop);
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
        assert_eq!((&next.swap, &next.failed), (&None, &None));
        assert_eq!(report(&ctx), Report::default());
        assert_eq!(
            installed_now(&s),
            serde_json::from_slice::<Installed>(&before).unwrap()
        );
        // And the next start installs it: nobody went back from it.
        let (_, _) = tick(&s.ctx, next, 2000);
        assert_eq!(installed_now(&s).tag, "v0.0.2");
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
        // Nothing starts on a store that is not ready.
        std::fs::write(plan.store_path(), b"a file").unwrap();
        let error = start_live(plan.clone(), running.clone(), port, None).err();
        let error = error.expect("it started on a store that is not ready");
        assert!(error.contains("store is not ready"), "{error}");
        std::fs::remove_file(plan.store_path()).unwrap();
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
