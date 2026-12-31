//! The decisions of a live P2Pool update, as pure functions over a small
//! saved state. The worker (`worker.rs`) runs them against the P2Pool
//! child: it asks `decide` what to do with a release it found, `health`
//! whether the new build came up, and `housekeeping` when to drop the
//! share-chain store it put aside. Only `load`, `save` and the store
//! functions touch the disk.

use super::release::{Installed, Release, ReleaseInfo, Verified};
use crate::update::release::Version;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often the worker looks for a newer release.
pub const CHECK_EVERY: Duration = Duration::from_secs(600);
/// How long a new build has to answer before it is rolled back.
pub const HEALTH_WINDOW: Duration = Duration::from_secs(120);
/// Seconds a healthy update keeps the old share-chain store before it is
/// deleted.
pub const KEEP_ASIDE: u64 = 86_400;

/// One P2Pool build: its tag and the SHA-256 of its archive in lowercase
/// hex. P2Pool moves tags, so the tag alone does not name a build.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Build {
    pub tag: String,
    pub sha256: String,
}

impl Build {
    pub fn of_installed(installed: &Installed) -> Self {
        Self {
            tag: installed.tag.clone(),
            sha256: installed.sha256.to_ascii_lowercase(),
        }
    }

    pub fn of_release(release: &Release, verified: &Verified) -> Self {
        Self {
            tag: release.tag.clone(),
            sha256: hex::encode(verified.sha256),
        }
    }

    /// The same build: the same tag and SHA-256, in any case.
    pub fn same(&self, other: &Build) -> bool {
        self.tag == other.tag && self.sha256.eq_ignore_ascii_case(&other.sha256)
    }
}

/// An update that has started and has not yet been judged healthy.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Swap {
    pub from: Build,
    pub to: Build,
    /// Unix seconds when the new build was installed.
    pub started_at: u64,
    /// The share-chain store from before it lies aside, moved or as a copy.
    pub aside: bool,
}

impl Swap {
    /// What the status says when the new build did not start and the old
    /// one runs again.
    pub fn did_not_start(&self) -> String {
        format!("{} did not start; back on {}", self.to.tag, self.from.tag)
    }
}

/// Which builds a share-chain store and the one that lies aside belong to.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StoreUse {
    /// The build that ran on the store last.
    pub ran: Option<Build>,
    /// The build whose store lies aside. Going back to it, by hand too, puts
    /// that store back.
    pub aside_of: Option<Build>,
}

/// What the worker keeps between runs, in `update-state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateState {
    /// The last build that did not start; it is not tried again, but a
    /// rebuild on the same tag is.
    pub failed: Option<Build>,
    pub swap: Option<Swap>,
    /// Unix seconds when a healthy update left an aside store behind.
    pub aside_since: Option<u64>,
    /// By the name of the store: each network and share chain has its own.
    pub stores: BTreeMap<String, StoreUse>,
    /// The sentence the screen and status line show about the last update.
    pub last_update: Option<String>,
}

impl UpdateState {
    fn path(home: &Path) -> PathBuf {
        home.join("update-state.json")
    }

    /// The saved state. A missing, unreadable or corrupt file gives the
    /// default, with nothing logged: this is only a memory of the last
    /// update, and the worker must keep running without it.
    pub fn load(home: &Path) -> Self {
        std::fs::read_to_string(Self::path(home))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn store(&mut self, store: &Path) -> &mut StoreUse {
        let name = store.file_name().unwrap_or(store.as_os_str());
        let name = name.to_string_lossy().into_owned();
        self.stores.entry(name).or_default()
    }

    /// Notes that `swap`'s new build takes the store over, and whether the
    /// store of the build before it lies aside.
    pub fn taken_over(&mut self, store: &Path, swap: &Swap, aside: bool) {
        let used = self.store(store);
        used.ran = Some(swap.to.clone());
        if aside {
            used.aside_of = Some(swap.from.clone());
            self.aside_since = None;
        }
        if let Some(open) = self.swap.as_mut() {
            open.aside = aside;
        }
    }

    pub fn save(&self, home: &Path) -> Result<(), String> {
        std::fs::create_dir_all(home).map_err(|error| format!("{}: {error}", home.display()))?;
        let text = serde_json::to_string_pretty(self).map_err(|error| error.to_string())?;
        super::write_atomically(&Self::path(home), text.as_bytes())
    }
}

/// What a check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Offer {
    Signed {
        release: Release,
        verified: Verified,
    },
    Unsigned(Release),
    NeedsPickaxe {
        release: Release,
        min: String,
    },
    UpToDate,
    RateLimited(Duration),
    Failed(String),
}

/// What the worker should do. One action at a time is made, so the size of
/// the install variant costs nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Install {
        release: Release,
        verified: Verified,
        /// The new build starts without the store of the one before.
        set_aside: bool,
    },
    Rollback {
        restore_store: bool,
    },
    DeleteAside,
    AskPickaxeUpdate,
    Wait(Duration),
}

/// Sorts a verified newer release. One that states a minimum Pickaxe newer
/// than `running` needs Pickaxe first, and so does one whose minimum cannot
/// be read: a P2Pool that states a requirement we cannot read is not
/// installed.
pub fn classify(release: Release, verified: Verified, running: Version) -> Offer {
    if let Some(min) = verified
        .info
        .as_ref()
        .and_then(|info| info.min_pickaxe.clone())
    {
        match Version::parse(&min) {
            Some(version) if version <= running => {}
            _ => return Offer::NeedsPickaxe { release, min },
        }
    }
    if verified.trust.is_signed() {
        Offer::Signed { release, verified }
    } else {
        Offer::Unsigned(release)
    }
}

/// Whether the share-chain store must be set aside for the new build, which
/// then starts without one: yes unless both store formats are known and
/// equal. With equal ones the new build goes on with the store, and a copy
/// lies aside.
pub fn needs_aside(installed: &Installed, info: Option<&ReleaseInfo>) -> bool {
    other_format(installed.store_format, info.map(|info| info.store_format))
}

/// `needs_aside` for two store formats.
pub fn other_format(have: Option<u32>, new: Option<u32>) -> bool {
    have.is_none() || have != new
}

/// What to do with `offer`. A signed one installs, unless this very build
/// failed before; nothing else installs by itself. With `auto_update` off,
/// or while a swap is open (the worker runs `health`, not this, until the
/// swap is judged), nothing changes and nothing is done, whatever the offer.
pub fn decide(
    state: &UpdateState,
    installed: &Installed,
    offer: Offer,
    auto_update: bool,
    now: u64,
) -> (UpdateState, Vec<Action>) {
    let mut next = state.clone();
    if !auto_update || state.swap.is_some() {
        return (next, Vec::new());
    }
    match offer {
        Offer::Signed { release, verified } => {
            let to = Build::of_release(&release, &verified);
            if state.failed.as_ref().is_some_and(|failed| failed.same(&to)) {
                return (next, Vec::new());
            }
            let set_aside = needs_aside(installed, verified.info.as_ref());
            next.swap = Some(Swap {
                from: Build::of_installed(installed),
                to,
                started_at: now,
                aside: set_aside,
            });
            next.failed = None;
            let action = Action::Install {
                release,
                verified,
                set_aside,
            };
            (next, vec![action])
        }
        Offer::Unsigned(release) => {
            next.last_update = Some(format!(
                "P2Pool {} is unsigned; it installs only by hand",
                release.tag
            ));
            (next, Vec::new())
        }
        Offer::NeedsPickaxe { release, min } => {
            next.last_update = Some(format!(
                "P2Pool {} needs Pickaxe {min}; updating Pickaxe first",
                release.tag
            ));
            (next, vec![Action::AskPickaxeUpdate])
        }
        Offer::RateLimited(wait) => (next, vec![Action::Wait(wait)]),
        Offer::UpToDate | Offer::Failed(_) => (next, Vec::new()),
    }
}

/// Judges a swap in progress: settled once P2Pool `answered`, rolled back
/// when it has not within the health window.
pub fn health(state: &UpdateState, answered: bool, now: u64) -> (UpdateState, Vec<Action>) {
    let mut next = state.clone();
    let Some(swap) = &state.swap else {
        return (next, Vec::new());
    };
    if answered {
        next.swap = None;
        if swap.aside {
            next.aside_since = Some(now);
        }
        next.last_update = Some(format!(
            "Updated P2Pool {} to {}",
            swap.from.tag, swap.to.tag
        ));
        return (next, Vec::new());
    }
    if now.saturating_sub(swap.started_at) >= HEALTH_WINDOW.as_secs() {
        next.swap = None;
        next.failed = Some(swap.to.clone());
        next.last_update = Some(swap.did_not_start());
        let action = Action::Rollback {
            restore_store: swap.aside,
        };
        return (next, vec![action]);
    }
    (next, Vec::new())
}

/// Drops the aside store once the update has run healthy for a day.
pub fn housekeeping(state: &UpdateState, now: u64) -> (UpdateState, Vec<Action>) {
    let mut next = state.clone();
    match state.aside_since {
        Some(since) if now.saturating_sub(since) >= KEEP_ASIDE => {
            next.aside_since = None;
            (next, vec![Action::DeleteAside])
        }
        _ => (next, Vec::new()),
    }
}

/// A swap found at start (Pickaxe or the machine stopped during it) gets a
/// fresh health window, since the new build has had no time to answer.
pub fn resume(mut state: UpdateState, now: u64) -> UpdateState {
    if let Some(swap) = state.swap.as_mut() {
        swap.started_at = now;
    }
    state
}

/// Where the share-chain store goes aside: `<store>.previous`.
pub fn aside_path(store: &Path) -> PathBuf {
    beside(store, ".previous")
}

/// Where a store is while it is copied or changes places.
fn partial_path(store: &Path) -> PathBuf {
    beside(store, ".previous.partial")
}

/// `path` with `ending` after its name.
fn beside(path: &Path, ending: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(ending);
    PathBuf::from(name)
}

pub fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn rename(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::rename(from, to)
        .map_err(|error| format!("{} to {}: {error}", from.display(), to.display()))
}

pub fn remove_any(path: &Path) -> Result<(), String> {
    let result = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => Err(error),
    };
    result.map_err(|error| format!("{}: {error}", path.display()))
}

/// What `put_aside` left aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aside {
    /// Nothing: there was no store.
    Nothing,
    /// A copy; the next build goes on with the store itself.
    Copy,
    /// The store itself; the next build starts without one.
    Store,
}

/// Puts the store aside before another build starts, with no P2Pool running:
/// the store itself when that build needs an empty one, else a copy.
///
/// What: a copy also when both builds name the same store format.
/// Why: the number does not cover everything. The P2Pool of 31 December 2026
/// kept format 15 and added a table, and the program before it does not open
/// a store that has one table more.
/// Look here if: after a failed update the old P2Pool ends with "Column
/// families not opened".
pub fn put_aside(store: &Path, needs_empty: bool) -> Result<Aside, String> {
    if !exists(store) {
        Ok(Aside::Nothing)
    } else if needs_empty {
        store_aside(store).map(|()| Aside::Store)
    } else {
        store_copy(store).map(|()| Aside::Copy)
    }
}

/// Moves the store aside, replacing an older aside store. No store is
/// nothing to set aside. The old aside store is removed first, so when the
/// rename then fails the store stays where it was and no aside store is left.
pub fn store_aside(store: &Path) -> Result<(), String> {
    if !exists(store) {
        return Ok(());
    }
    let aside = aside_path(store);
    remove_any(&aside)?;
    rename(store, &aside)
}

/// Copies the store aside, replacing an older aside store. The copy gets its
/// name only once it is whole, so a Pickaxe that is stopped meanwhile leaves
/// no half of one to go back to. The older one goes only then too.
fn store_copy(store: &Path) -> Result<(), String> {
    let (aside, partial) = (aside_path(store), partial_path(store));
    remove_any(&partial)?;
    if let Err(error) = copy_store(store, &partial) {
        // A full disk gets its space back.
        let _ = remove_any(&partial);
        return Err(error);
    }
    remove_any(&aside)?;
    rename(&partial, &aside)
}

/// What: `from` copied to the new folder `to`, its `.sst` and `.blob` files
/// as hard links where the file system has them.
/// Why: these files hold nearly the whole store, and RocksDB never changes
/// one once it is written, so a link takes neither time nor space; RocksDB's
/// own checkpoints are made the same way. The files beside them (`MANIFEST`,
/// `CURRENT`, the log) do change and need a copy of their own.
/// Look here if: an update takes long while P2Pool is down, or a store that
/// was put back does not open.
fn copy_store(from: &Path, to: &Path) -> Result<(), String> {
    let failed = |path: &Path, error: std::io::Error| format!("{}: {error}", path.display());
    std::fs::create_dir(to).map_err(|error| failed(to, error))?;
    for entry in std::fs::read_dir(from).map_err(|error| failed(from, error))? {
        let entry = entry.map_err(|error| failed(from, error))?;
        let (path, copy) = (entry.path(), to.join(entry.file_name()));
        if path.is_dir() {
            copy_store(&path, &copy)?;
            continue;
        }
        let never_changes = path
            .extension()
            .is_some_and(|ending| ending == "sst" || ending == "blob");
        if never_changes && std::fs::hard_link(&path, &copy).is_ok() {
            continue;
        }
        std::fs::copy(&path, &copy)
            .and_then(|_| std::fs::OpenOptions::new().append(true).open(&copy))
            .and_then(|file| file.sync_all())
            .map_err(|error| failed(&copy, error))?;
    }
    Ok(())
}

/// The store and the one that lies aside change places. False when there was
/// no store, so nothing lies aside any more. When it fails, the store is where
/// it was.
pub fn store_exchange(store: &Path) -> Result<bool, String> {
    let (aside, partial) = (aside_path(store), partial_path(store));
    let had = exists(store);
    if had {
        remove_any(&partial)?;
        rename(store, &partial)?;
    }
    if let Err(error) = rename(&aside, store) {
        if had {
            let _ = rename(&partial, store);
        }
        return Err(error);
    }
    if had {
        rename(&partial, &aside)?;
    }
    Ok(had)
}

/// Puts the aside store back in place of the store. With no aside store it
/// fails and leaves the store alone. The store is removed before the rename,
/// so when the rename fails there is no store, and the aside store is still
/// there to restore by hand.
pub fn store_restore(store: &Path) -> Result<(), String> {
    let aside = aside_path(store);
    if !exists(&aside) {
        return Err(format!("{}: no store was set aside", aside.display()));
    }
    remove_any(store)?;
    rename(&aside, store)
}

#[cfg(test)]
mod tests {
    use super::super::release::tests::feed_release;
    use super::super::test_dir;
    use super::*;
    use crate::update::trust::{Trust, Unsigned};

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn installed(tag: &str, sha: &str, store_format: Option<u32>) -> Installed {
        Installed {
            tag: tag.into(),
            binary: PathBuf::from("p2poolv2"),
            sha256: sha.into(),
            installed_at: 0,
            signed: true,
            store_format,
            previous: None,
        }
    }

    fn signed_trust() -> Trust {
        Trust::SignedSigstore {
            identity: "test".into(),
        }
    }

    fn verified(sha: u8, store_format: Option<u32>, min: Option<&str>) -> Verified {
        Verified {
            trust: signed_trust(),
            sha256: [sha; 32],
            info: store_format.map(|store_format| ReleaseInfo {
                tag: "v0.0.2".into(),
                store_format,
                min_pickaxe: min.map(str::to_string),
            }),
        }
    }

    fn signed(sha: u8, store_format: Option<u32>) -> Offer {
        Offer::Signed {
            release: feed_release(Some([sha; 32]), true),
            verified: verified(sha, store_format, None),
        }
    }

    fn swapping(aside: bool) -> UpdateState {
        UpdateState {
            swap: Some(Swap {
                from: Build {
                    tag: "v0.0.1".into(),
                    sha256: A.into(),
                },
                to: Build {
                    tag: "v0.0.2".into(),
                    sha256: B.into(),
                },
                started_at: 1000,
                aside,
            }),
            ..UpdateState::default()
        }
    }

    #[test]
    fn auto_update_off_does_nothing() {
        let state = UpdateState::default();
        let current = installed("v0.0.1", A, Some(14));
        let (next, actions) = decide(&state, &current, signed(0xbb, Some(14)), false, 5);
        assert_eq!(next, state);
        assert!(actions.is_empty());
    }

    #[test]
    fn a_signed_newer_release_installs_and_sets_the_store_aside_when_formats_differ() {
        let state = UpdateState {
            failed: Some(Build {
                tag: "v0.0.9".into(),
                sha256: A.into(),
            }),
            ..UpdateState::default()
        };
        let current = installed("v0.0.1", A, Some(13));
        let (next, actions) = decide(&state, &current, signed(0xbb, Some(14)), true, 77);
        assert_eq!(
            next.swap,
            Some(Swap {
                from: Build {
                    tag: "v0.0.1".into(),
                    sha256: A.into()
                },
                to: Build {
                    tag: "v0.0.2".into(),
                    sha256: B.into()
                },
                started_at: 77,
                aside: true,
            })
        );
        assert_eq!(next.failed, None);
        assert!(matches!(
            actions.as_slice(),
            [Action::Install {
                set_aside: true,
                ..
            }]
        ));
    }

    #[test]
    fn the_same_store_format_keeps_the_store_in_place() {
        let current = installed("v0.0.1", A, Some(14));
        let (next, actions) = decide(
            &UpdateState::default(),
            &current,
            signed(0xbb, Some(14)),
            true,
            1,
        );
        assert_eq!(next.swap.map(|swap| swap.aside), Some(false));
        assert!(matches!(
            actions.as_slice(),
            [Action::Install {
                set_aside: false,
                ..
            }]
        ));
    }

    #[test]
    fn an_unknown_store_format_sets_the_store_aside() {
        let info = ReleaseInfo {
            tag: "v0.0.2".into(),
            store_format: 14,
            min_pickaxe: None,
        };
        assert!(needs_aside(&installed("v0.0.1", A, None), Some(&info)));
        assert!(needs_aside(&installed("v0.0.1", A, Some(14)), None));
        assert!(!needs_aside(&installed("v0.0.1", A, Some(14)), Some(&info)));
        let current = installed("v0.0.1", A, None);
        let (_, actions) = decide(
            &UpdateState::default(),
            &current,
            signed(0xbb, Some(14)),
            true,
            1,
        );
        assert!(matches!(
            actions.as_slice(),
            [Action::Install {
                set_aside: true,
                ..
            }]
        ));
    }

    #[test]
    fn an_open_swap_starts_and_changes_nothing() {
        let state = swapping(true);
        let current = installed("v0.0.2", B, Some(14));
        let unsigned = Offer::Unsigned(feed_release(Some([0xcc; 32]), false));
        let needs = Offer::NeedsPickaxe {
            release: feed_release(Some([0xcc; 32]), true),
            min: "9.9.9".into(),
        };
        for offer in [signed(0xcc, Some(13)), unsigned, needs] {
            let (next, actions) = decide(&state, &current, offer, true, 5000);
            assert_eq!(next, state);
            assert!(actions.is_empty());
        }
    }

    #[test]
    fn a_failed_build_is_not_tried_again_but_a_rebuilt_tag_is() {
        let state = UpdateState {
            failed: Some(Build {
                tag: "v0.0.2".into(),
                sha256: "aa".repeat(32),
            }),
            ..UpdateState::default()
        };
        let current = installed("v0.0.1", B, Some(14));
        let (next, actions) = decide(&state, &current, signed(0xaa, Some(14)), true, 1);
        assert!(actions.is_empty());
        assert_eq!(next, state);
        let (next, actions) = decide(&state, &current, signed(0xbb, Some(14)), true, 1);
        assert!(matches!(actions.as_slice(), [Action::Install { .. }]));
        assert_eq!(next.failed, None);
    }

    #[test]
    fn an_unsigned_release_is_never_installed_by_itself() {
        let release = feed_release(Some([0xbb; 32]), false);
        let current = installed("v0.0.1", A, Some(14));
        let (next, actions) = decide(
            &UpdateState::default(),
            &current,
            Offer::Unsigned(release),
            true,
            1,
        );
        assert!(actions.is_empty());
        assert_eq!(next.swap, None);
        assert_eq!(
            next.last_update.as_deref(),
            Some("P2Pool v0.0.2 is unsigned; it installs only by hand")
        );
    }

    #[test]
    fn a_release_that_needs_a_newer_pickaxe_asks_pickaxe_to_update_first() {
        let running = Version(0, 0, 9);
        let release = feed_release(Some([0xbb; 32]), true);
        let offer = classify(
            release.clone(),
            verified(0xbb, Some(14), Some("0.1.0")),
            running,
        );
        assert!(matches!(&offer, Offer::NeedsPickaxe { min, .. } if min == "0.1.0"));
        let current = installed("v0.0.1", A, Some(14));
        let (next, actions) = decide(&UpdateState::default(), &current, offer, true, 1);
        assert_eq!(actions, vec![Action::AskPickaxeUpdate]);
        assert_eq!(
            next.last_update.as_deref(),
            Some("P2Pool v0.0.2 needs Pickaxe 0.1.0; updating Pickaxe first")
        );
        let offer = classify(
            release.clone(),
            verified(0xbb, Some(14), Some("0.0.9")),
            running,
        );
        assert!(matches!(offer, Offer::Signed { .. }));
        // A minimum that cannot be read is not installed past.
        let offer = classify(
            release.clone(),
            verified(0xbb, Some(14), Some("soon")),
            running,
        );
        assert!(matches!(offer, Offer::NeedsPickaxe { .. }));
        // No minimum, and an unsigned verdict.
        assert!(matches!(
            classify(release.clone(), verified(0xbb, Some(14), None), running),
            Offer::Signed { .. }
        ));
        let mut unsigned = verified(0xbb, None, None);
        unsigned.trust = Trust::Unsigned(Unsigned::NoSignature);
        assert!(matches!(
            classify(release, unsigned, running),
            Offer::Unsigned(_)
        ));
    }

    #[test]
    fn a_rate_limit_waits_as_long_as_github_asks() {
        let state = UpdateState::default();
        let current = installed("v0.0.1", A, Some(14));
        let wait = Duration::from_secs(1234);
        let (next, actions) = decide(&state, &current, Offer::RateLimited(wait), true, 1);
        assert_eq!(next, state);
        assert_eq!(actions, vec![Action::Wait(wait)]);
        for offer in [Offer::UpToDate, Offer::Failed("offline".into())] {
            let (next, actions) = decide(&state, &current, offer, true, 1);
            assert_eq!(next, state);
            assert!(actions.is_empty());
        }
    }

    #[test]
    fn health_inside_the_window_settles_and_remembers_when_the_store_went_aside() {
        let (next, actions) = health(&swapping(true), true, 1050);
        assert!(actions.is_empty());
        assert_eq!(next.swap, None);
        assert_eq!(next.aside_since, Some(1050));
        assert_eq!(
            next.last_update.as_deref(),
            Some("Updated P2Pool v0.0.1 to v0.0.2")
        );
        let (next, _) = health(&swapping(false), true, 1050);
        assert_eq!(next.aside_since, None);
    }

    #[test]
    fn no_answer_for_120_seconds_rolls_back_and_remembers_the_failed_build() {
        let state = swapping(true);
        let (next, actions) = health(&state, false, 1000 + 119);
        assert_eq!(next, state);
        assert!(actions.is_empty());
        let (next, actions) = health(&state, false, 1000 + 120);
        assert_eq!(
            actions,
            vec![Action::Rollback {
                restore_store: true
            }]
        );
        assert_eq!(next.swap, None);
        assert_eq!(
            next.failed,
            Some(Build {
                tag: "v0.0.2".into(),
                sha256: B.into()
            })
        );
        assert_eq!(
            next.last_update.as_deref(),
            Some("v0.0.2 did not start; back on v0.0.1")
        );
        let (_, actions) = health(&swapping(false), false, 1200);
        assert_eq!(
            actions,
            vec![Action::Rollback {
                restore_store: false
            }]
        );
        // A clock that stepped back is not a panic, and not a rollback.
        let (next, actions) = health(&state, false, 10);
        assert_eq!(next, state);
        assert!(actions.is_empty());
    }

    #[test]
    fn the_aside_store_is_deleted_after_a_day_healthy() {
        let state = UpdateState {
            aside_since: Some(500),
            ..UpdateState::default()
        };
        let (next, actions) = housekeeping(&state, 500 + 86_399);
        assert_eq!(next, state);
        assert!(actions.is_empty());
        let (next, actions) = housekeeping(&state, 500 + 86_400);
        assert_eq!(actions, vec![Action::DeleteAside]);
        assert_eq!(next.aside_since, None);
        let (_, actions) = housekeeping(&UpdateState::default(), u64::MAX);
        assert!(actions.is_empty());
    }

    #[test]
    fn a_swap_interrupted_by_a_crash_restarts_its_health_window() {
        let resumed = resume(swapping(true), 5000);
        assert_eq!(
            resumed.swap.as_ref().map(|swap| swap.started_at),
            Some(5000)
        );
        let (_, actions) = health(&resumed, false, 5000 + 119);
        assert!(actions.is_empty());
        let (_, actions) = health(&resumed, false, 5000 + 120);
        assert_eq!(actions.len(), 1);
        assert_eq!(resume(UpdateState::default(), 9), UpdateState::default());
    }

    #[test]
    fn store_aside_and_restore_round_trip_and_a_new_aside_replaces_the_old_one() {
        let home = test_dir("autoupdate-store");
        let store = home.join("store-chipnet-mini.db");
        let aside = aside_path(&store);
        assert_eq!(aside, home.join("store-chipnet-mini.db.previous"));
        // Nothing to set aside is fine; nothing to restore is an error.
        store_aside(&store).unwrap();
        let error = store_restore(&store).unwrap_err();
        assert!(error.contains("store-chipnet-mini.db.previous"), "{error}");
        std::fs::create_dir_all(store.join("sub")).unwrap();
        std::fs::write(store.join("sub/one"), b"one").unwrap();
        store_aside(&store).unwrap();
        assert!(!store.exists());
        assert_eq!(std::fs::read(aside.join("sub/one")).unwrap(), b"one");
        // A new store goes aside over the old aside one.
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("two"), b"two").unwrap();
        store_aside(&store).unwrap();
        assert!(!aside.join("sub").exists());
        assert_eq!(std::fs::read(aside.join("two")).unwrap(), b"two");
        // Restore replaces whatever the new build left in the store.
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("junk"), b"junk").unwrap();
        store_restore(&store).unwrap();
        assert_eq!(std::fs::read(store.join("two")).unwrap(), b"two");
        assert!(!store.join("junk").exists());
        assert!(!aside.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    // What: a copy keeps what the store held, whatever the next build does to
    // the store, and holds the big files without a second copy.
    // Why: RocksDB writes new files and removes old ones, but goes on writing
    // in MANIFEST and the log; a link to one of those would change with it.
    // Look here if: the copy shows what the new build wrote.
    #[test]
    fn a_copy_of_the_store_stays_as_it_was_while_the_next_build_writes() {
        let home = test_dir("autoupdate-copy");
        let store = home.join("store-chipnet-mini.db");
        let aside = aside_path(&store);
        assert_eq!(put_aside(&store, false), Ok(Aside::Nothing));
        assert_eq!(put_aside(&store, true), Ok(Aside::Nothing));
        std::fs::create_dir_all(store.join("archive")).unwrap();
        let files = [
            ("000007.sst", "shares"),
            ("000009.blob", "blocks"),
            ("MANIFEST-000005", "15 tables"),
            ("CURRENT", "MANIFEST-000005"),
            ("000012.log", "newest share"),
            ("archive/000003.log", "older share"),
        ];
        let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();
        for (name, text) in files {
            std::fs::write(store.join(name), text).unwrap();
        }
        assert_eq!(put_aside(&store, false), Ok(Aside::Copy));
        // Both are there, and the big files are one file with two names.
        for (name, text) in files {
            assert_eq!(read(store.join(name)), text);
            assert_eq!(read(aside.join(name)), text);
        }
        #[cfg(unix)]
        for (name, _) in files {
            use std::os::unix::fs::MetadataExt;
            let links = std::fs::metadata(store.join(name)).unwrap().nlink();
            let shared = name.ends_with(".sst") || name.ends_with(".blob");
            assert_eq!(links, if shared { 2 } else { 1 }, "{name}");
        }
        // The next build adds a table and drops a file it no longer needs.
        for name in ["MANIFEST-000005", "000012.log"] {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(store.join(name))
                .unwrap();
            file.write_all(b", mined_payloads").unwrap();
        }
        std::fs::remove_file(store.join("000007.sst")).unwrap();
        std::fs::write(store.join("000020.sst"), b"new table").unwrap();
        for (name, text) in files {
            assert_eq!(read(aside.join(name)), text);
        }
        // Changing places loses neither store, and twice is as before.
        assert_eq!(store_exchange(&store), Ok(true));
        assert_eq!(read(store.join("MANIFEST-000005")), "15 tables");
        assert_eq!(read(aside.join("000020.sst")), "new table");
        assert_eq!(store_exchange(&store), Ok(true));
        assert!(store.join("000020.sst").exists());
        store_restore(&store).unwrap();
        for (name, text) in files {
            assert_eq!(read(store.join(name)), text);
        }
        assert!(!store.join("000020.sst").exists());
        assert!(!aside.exists());
        // Nothing aside: the store stays. No store: the aside one takes its
        // place.
        assert!(store_exchange(&store).is_err());
        assert_eq!(read(store.join("CURRENT")), "MANIFEST-000005");
        store_aside(&store).unwrap();
        assert_eq!(store_exchange(&store), Ok(false));
        assert_eq!(read(store.join("CURRENT")), "MANIFEST-000005");
        assert!(!aside.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    // What: a copy that was cut short, and one that cannot be made.
    // Why: half a store must never be there to go back to, and a full disk
    // must get its space back.
    // Look here if: `.previous` is half a store, or `.partial` stays.
    #[test]
    fn half_a_copy_is_never_there_to_go_back_to() {
        let home = test_dir("autoupdate-partial");
        let store = home.join("store-chipnet-mini.db");
        let (aside, partial) = (aside_path(&store), partial_path(&store));
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("CURRENT"), b"whole").unwrap();
        // Pickaxe was stopped in the middle of the last one.
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(partial.join("000007.sst"), b"half").unwrap();
        assert_eq!(put_aside(&store, false), Ok(Aside::Copy));
        assert!(!partial.exists());
        assert!(!aside.join("000007.sst").exists());
        assert_eq!(std::fs::read(aside.join("CURRENT")).unwrap(), b"whole");
        // One that fails leaves the copy before it and the store alone.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(home.join("gone"), store.join("000008.log")).unwrap();
            let error = put_aside(&store, false).unwrap_err();
            assert!(error.contains("000008.log"), "{error}");
            assert!(!partial.exists());
            assert_eq!(std::fs::read(aside.join("CURRENT")).unwrap(), b"whole");
            assert_eq!(std::fs::read(store.join("CURRENT")).unwrap(), b"whole");
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn update_state_round_trips_and_ignores_unknown_fields() {
        let home = test_dir("autoupdate-state");
        assert_eq!(UpdateState::load(&home), UpdateState::default());
        let mut state = swapping(true);
        state.aside_since = Some(7);
        let store = state.store(&home.join("store-chipnet-mini.db"));
        store.ran = Some(Build {
            tag: "v0.0.2".into(),
            sha256: B.into(),
        });
        state.last_update = Some("Updated".into());
        state.failed = Some(Build {
            tag: "v0.0.3".into(),
            sha256: A.into(),
        });
        state.save(&home).unwrap();
        assert_eq!(UpdateState::load(&home), state);
        std::fs::write(
            home.join("update-state.json"),
            r#"{"aside_since": 3, "from_a_newer_pickaxe": {"x": 1}}"#,
        )
        .unwrap();
        assert_eq!(
            UpdateState::load(&home),
            UpdateState {
                aside_since: Some(3),
                ..UpdateState::default()
            }
        );
        // A corrupt file reads as the default.
        std::fs::write(home.join("update-state.json"), b"{not json").unwrap();
        assert_eq!(UpdateState::load(&home), UpdateState::default());
        std::fs::remove_dir_all(home).unwrap();
    }
}
