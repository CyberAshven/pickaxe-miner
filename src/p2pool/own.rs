//! Your own BCH P2Pool node as the ASIC server's pool. The
//! server starts it (installing or updating P2Pool as its settings say),
//! mines at it as at any SV2 pool under your share address, and shows its
//! light and your node's.
use super::autoupdate::UpdateState;
use super::launch::{self, Light};
use super::screen::{node_light, prepare, NodeWatch, Update};
use super::slot::Target;
use super::worker::{self, Live, Report};
use super::{home, owner, Settings};
use crate::config::RuntimeConfig;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// What the server's flags set in P2Pool beyond its node
/// and payout (`launch::Plan`'s fields after `plan()`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// The operator's fee, signature and P2Pool's own donation.
    pub operator: Option<launch::Operator>,
    /// The Non-custodial Pool: P2Pool's own share chain, alone.
    pub standalone: bool,
    /// `--node-p2p`: the node's P2P port, for block notices without ZMQ.
    pub node_p2p: Option<String>,
}

/// What `current()` says about the P2Pool of the `OwnNode` that runs in
/// this process.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnStatus {
    /// The version that runs now; it changes when an update is swapped in.
    pub tag: String,
    pub signed: bool,
    pub state: launch::State,
    pub report: Report,
}

/// The running `OwnNode`'s P2Pool, while one lives in this process.
struct Current {
    id: u64,
    target: Arc<dyn Target>,
    report: Arc<Mutex<Report>>,
}

static CURRENT: Mutex<Option<Current>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The P2Pool of the `OwnNode` that runs in this process, read live from
/// its slot and its worker's report; `None` when none runs.
pub fn current() -> Option<OwnStatus> {
    let (target, report) = {
        let current = lock(&CURRENT);
        let current = current.as_ref()?;
        (current.target.clone(), current.report.clone())
    };
    let installed = target.installed();
    let report = lock(&report).clone();
    Some(OwnStatus {
        tag: installed.tag,
        signed: installed.signed,
        state: target.state(),
        report,
    })
}

/// Holds a P2Pool in `CURRENT` until it is dropped. A newer registration
/// replaces it, and dropping the older one then leaves the newer in place.
struct Registration(u64);

impl Registration {
    fn new(target: Arc<dyn Target>, report: Arc<Mutex<Report>>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        *lock(&CURRENT) = Some(Current { id, target, report });
        Self(id)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut current = lock(&CURRENT);
        if current.as_ref().is_some_and(|current| current.id == self.0) {
            *current = None;
        }
    }
}

/// A running P2Pool node of your own and what the server needs from it.
/// Its fields drop in order: `current()` stops naming it, the update worker
/// stops, then P2Pool, and the owner lock goes last.
pub struct OwnNode {
    _current: Registration,
    /// P2Pool in its slot and the worker that updates it while it runs.
    live: Live,
    node: NodeWatch,
    /// Where the server's devices reach it: SV2 with its key pinned.
    pub url: String,
    /// The identity it pays shares to: `<payout>,p2p=<share address>`.
    pub identity: String,
    /// A newer release left waiting at start, or why updates are unknown.
    pub update_note: Option<String>,
    /// The saved sentence about the last update when this node started.
    started_with: Option<String>,
    /// P2Pool runs alone on its own share chain.
    pub standalone: bool,
    /// Held while P2Pool runs; declared last so the child stops first.
    _owner: owner::OwnerLock,
}

impl OwnNode {
    /// Installs or updates P2Pool as `config_path`'s P2Pool settings say,
    /// then starts it with `cfg`'s network, node and payout, and the
    /// operator's `options`.
    pub fn start(
        cfg: &RuntimeConfig,
        config_path: &Path,
        options: &Options,
    ) -> Result<Self, String> {
        if let Some(operator) = &options.operator {
            operator.validate()?;
        }
        let node_p2p = options
            .node_p2p
            .as_deref()
            .map(launch::validate_node_p2p)
            .transpose()?;
        let home = home(config_path);
        let owner_lock =
            owner::take(&home, owner::process_kind()).map_err(|error| error.message())?;
        let settings = Settings::load(&home)?;
        let (installed, update) = prepare(&home)?;
        let mut plan = launch::plan(cfg, &home, &installed, &settings)?;
        plan.operator = options.operator.clone();
        plan.standalone = options.standalone;
        plan.with_tor_from_env()?;
        if node_p2p.is_some() {
            plan.node_p2p = node_p2p;
        }
        let payout = cfg.payout_address.trim();
        let share = crate::tx::p2pool_share_address(payout)?;
        let node = cfg
            .custom_node_endpoints()
            .first()
            .map(|node| (*node).to_owned())
            .ok_or("your own P2Pool node needs your BCH node")?;
        let url = plan.device_url()?;
        // Read before the worker starts and may write it.
        let started_with = UpdateState::load(&home).last_update;
        // The worker reads `auto_update` at each check, so it runs with
        // auto-update off too and starts updating once it is turned on.
        let back =
            matches!(&update, Update::Available(release) if installed.went_back_from(release));
        let live = worker::start_live(
            plan,
            installed,
            launch::API_PORT,
            Some(worker::Updates::github()),
        )?;
        Ok(Self {
            _current: Registration::new(live.slot.clone(), live.report.clone()),
            live,
            url,
            identity: format!("{payout},p2p={share}"),
            standalone: options.standalone,
            started_with,
            update_note: match update {
                // The update worker installs it once P2Pool serves.
                Update::Available(release) if settings.auto_update && !back => Some(format!(
                    "P2Pool {} is available and installs by itself",
                    release.tag
                )),
                Update::Available(release) => Some(format!(
                    "P2Pool {} is available: `pickaxe p2pool update`",
                    release.tag
                )),
                Update::Unsigned(release) => Some(Update::unsigned_text(&release)),
                Update::Failed(error) => Some(format!("P2Pool update failed: {error}")),
                Update::Unknown(error) => Some(format!("P2Pool updates unknown: {error}")),
                Update::UpToDate => None,
            },
            node: NodeWatch::start(node, cfg.network),
            _owner: owner_lock,
        })
    }

    /// The P2Pool version that runs now; it changes when an update is
    /// swapped in.
    pub fn tag(&self) -> String {
        self.live.slot.installed().tag
    }

    /// Whether P2Pool serves work now (its light is
    /// green), for the fallback pools' grace and return.
    pub fn serving(&self) -> bool {
        self.live.slot.state().is_running()
    }

    /// The lights the server's dashboard shows: P2Pool's, then the node's.
    /// P2Pool's note is `light_note`. P2Pool stops when this is dropped.
    pub fn lights(&self) -> Vec<(&'static str, Light, String)> {
        let state = self.live.slot.state();
        let tag = self.tag();
        let note = light_note(
            &lock(&self.live.report),
            self.started_with.as_deref(),
            self.update_note.as_deref(),
        );
        let (node, text) = node_light(self.node.check().as_ref());
        vec![
            (
                "P2Pool",
                state.light(),
                match note {
                    Some(note) => format!("{tag} · {} · {note}", state.summary()),
                    None => format!("{tag} · {}", state.summary()),
                },
            ),
            ("Node", node, text),
        ]
    }
}

/// The note beside P2Pool's light: the worker's sentence about the last
/// update once it differs from the one saved when this node started, else
/// what the check at start found. So an earlier run's sentence, which the
/// saved state keeps across restarts, never hides a newer release on offer.
fn light_note(
    report: &Report,
    started_with: Option<&str>,
    update_note: Option<&str>,
) -> Option<String> {
    report
        .last_update
        .as_deref()
        .filter(|sentence| Some(*sentence) != started_with)
        .or(update_note)
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::super::release::Installed;
    use super::super::worker::tests::FakeTarget;
    use super::*;

    fn installed(tag: &str) -> Installed {
        Installed {
            tag: tag.into(),
            binary: "p2poolv2".into(),
            sha256: "ab".repeat(32),
            installed_at: 0,
            signed: true,
            store_format: Some(14),
            previous: None,
        }
    }

    // What: the light's note with an earlier run's sentence, a new one,
    // and none.
    // Why: an old "Updated" sentence must not hide a release on offer.
    // Look here if: the start note is hidden by the saved sentence.
    #[test]
    fn the_light_shows_a_new_update_sentence_else_the_note_from_start() {
        let old = "Updated P2Pool v0.0.1 to v0.0.2";
        let offer = "P2Pool v0.0.3 is available: `pickaxe p2pool update`";
        let report = |sentence: Option<&str>| Report {
            last_update: sentence.map(str::to_owned),
            ..Report::default()
        };
        assert_eq!(
            light_note(&report(Some(old)), Some(old), Some(offer)).as_deref(),
            Some(offer)
        );
        assert_eq!(light_note(&report(Some(old)), Some(old), None), None);
        let new = "v0.0.3 did not start; back on v0.0.2";
        assert_eq!(
            light_note(&report(Some(new)), Some(old), Some(offer)).as_deref(),
            Some(new)
        );
        assert_eq!(
            light_note(&report(None), None, Some(offer)).as_deref(),
            Some(offer)
        );
        assert_eq!(
            light_note(&report(Some(new)), None, None).as_deref(),
            Some(new)
        );
    }

    // What: `current()` reads the registered P2Pool live and forgets it
    // when its registration drops.
    // Why: the service's status shows the version that runs now, after a
    // swap too, and nothing once the own node stopped.
    // Look here if: the tag stays old after a swap, or a stale node shows.
    #[test]
    fn current_reads_the_own_p2pool_live_while_it_is_registered() {
        let target = Arc::new(FakeTarget::new(Path::new("unused"), installed("v0.0.1")));
        *target.state.lock().unwrap() = launch::State::Running {
            tip: Some(5),
            peers: Some(1),
        };
        let report = Arc::new(Mutex::new(Report {
            updating: true,
            rolled_back: false,
            last_update: None,
        }));
        let first = Registration::new(target.clone(), report.clone());
        assert_eq!(
            current(),
            Some(OwnStatus {
                tag: "v0.0.1".into(),
                signed: true,
                state: launch::State::Running {
                    tip: Some(5),
                    peers: Some(1),
                },
                report: report.lock().unwrap().clone(),
            })
        );
        target.set_installed(installed("v0.0.2"));
        lock(&report).last_update = Some("Updated P2Pool v0.0.1 to v0.0.2".into());
        let status = current().unwrap();
        assert_eq!(status.tag, "v0.0.2");
        assert_eq!(
            status.report.last_update.as_deref(),
            Some("Updated P2Pool v0.0.1 to v0.0.2")
        );
        // A newer registration stays when the older one drops.
        let second = Registration::new(target.clone(), report.clone());
        drop(first);
        assert!(current().is_some());
        drop(second);
        assert_eq!(current(), None);
    }
}
