//! The decisions of a live P2Pool update, as pure functions over a small
//! saved state. The worker (`worker.rs`) runs them against the P2Pool
//! child: it asks `decide` what to do with a release it found, and `health`
//! whether the new build came up. Only `load` and `save` touch the disk; the
//! share-chain stores are `store.rs`'s.

use super::release::{Installed, Release, ReleaseInfo, Verified};
use crate::update::release::Version;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often the worker looks for a newer release.
pub const CHECK_EVERY: Duration = Duration::from_secs(600);
/// How long a new build has to answer before it is rolled back.
pub const HEALTH_WINDOW: Duration = Duration::from_secs(120);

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
    /// Unix seconds when the new build was started.
    pub started_at: u64,
}

impl Swap {
    /// What the status says when the new build did not start and the old
    /// one runs again.
    pub fn did_not_start(&self) -> String {
        format!("{} did not start; back on {}", self.to.tag, self.from.tag)
    }
}

/// What the worker keeps between runs, in `update-state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateState {
    /// The last build that did not start; it is not tried again, but a
    /// rebuild on the same tag is.
    pub failed: Option<Build>,
    pub swap: Option<Swap>,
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
    Rollback,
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
        return (next, vec![Action::Rollback]);
    }
    (next, Vec::new())
}

/// A swap found at start (Pickaxe or the machine stopped during it) gets a
/// fresh health window, since the new build has had no time to answer.
pub fn resume(mut state: UpdateState, now: u64) -> UpdateState {
    if let Some(swap) = state.swap.as_mut() {
        swap.started_at = now;
    }
    state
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

    fn swapping() -> UpdateState {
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
        assert!(next.swap.is_some());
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
        let state = swapping();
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
    fn health_inside_the_window_settles() {
        let (next, actions) = health(&swapping(), true, 1050);
        assert!(actions.is_empty());
        assert_eq!((next.swap, next.failed), (None, None));
        assert_eq!(
            next.last_update.as_deref(),
            Some("Updated P2Pool v0.0.1 to v0.0.2")
        );
    }

    #[test]
    fn no_answer_for_120_seconds_rolls_back_and_remembers_the_failed_build() {
        let state = swapping();
        let (next, actions) = health(&state, false, 1000 + 119);
        assert_eq!(next, state);
        assert!(actions.is_empty());
        let (next, actions) = health(&state, false, 1000 + 120);
        assert_eq!(actions, vec![Action::Rollback]);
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
        // A clock that stepped back is not a panic, and not a rollback.
        let (next, actions) = health(&state, false, 10);
        assert_eq!(next, state);
        assert!(actions.is_empty());
    }

    #[test]
    fn a_swap_interrupted_by_a_crash_restarts_its_health_window() {
        let resumed = resume(swapping(), 5000);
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
    fn update_state_round_trips_and_ignores_unknown_fields() {
        let home = test_dir("autoupdate-state");
        assert_eq!(UpdateState::load(&home), UpdateState::default());
        let mut state = swapping();
        state.last_update = Some("Updated".into());
        state.failed = Some(Build {
            tag: "v0.0.3".into(),
            sha256: A.into(),
        });
        state.save(&home).unwrap();
        assert_eq!(UpdateState::load(&home), state);
        std::fs::write(
            home.join("update-state.json"),
            r#"{"aside_since": 3, "last_update": "Updated"}"#,
        )
        .unwrap();
        assert_eq!(
            UpdateState::load(&home),
            UpdateState {
                last_update: Some("Updated".into()),
                ..UpdateState::default()
            }
        );
        // A corrupt file reads as the default.
        std::fs::write(home.join("update-state.json"), b"{not json").unwrap();
        assert_eq!(UpdateState::load(&home), UpdateState::default());
        std::fs::remove_dir_all(home).unwrap();
    }
}
