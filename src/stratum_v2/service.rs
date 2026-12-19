//! The always-on P2Pool service a node starts (contracts C2):
//! `stratum-v2 serve --own-p2pool --service`. It runs the saved ASIC
//! server with your own P2Pool and no screen, holds the P2Pool owner lock,
//! updates P2Pool and Pickaxe in the background, prints one
//! `pickaxe-status <json>` line on stdout on every change (and at least
//! every 60 s), and stops when the pipe on its stdin closes.
//!
//! Exit codes: 0 stopped on request, 73 another P2Pool owner runs, 75
//! Pickaxe updated itself (start it again now), 1 failed.

use crate::cli::StratumV2Command;
use crate::config::{RuntimeConfig, SavedConfig, SavedMode, SavedP2Pool, SavedServer};
use crate::p2pool::autoupdate::UpdateState;
use crate::p2pool::own::{self, OwnStatus};
use crate::p2pool::{launch, owner, release};
use crate::tui::{asic_serve_command, ServerOptions, ServerSetup};
use crate::update;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What starts each status line on stdout.
pub const STATUS_PREFIX: &str = "pickaxe-status ";
/// A status line is printed at least this often, changed or not.
const STATUS_EVERY: Duration = Duration::from_secs(60);
/// How often a ready Pickaxe update looks again at what may block it.
const BLOCKED_EVERY: Duration = Duration::from_secs(10);

/// The status a node shows, with exactly the keys of contracts C2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    /// The running Pickaxe, such as `0.0.9`.
    pub pickaxe: String,
    /// The P2Pool version that runs, or is installed while it starts;
    /// `None` until P2Pool is installed.
    pub p2pool: Option<String>,
    pub signed: bool,
    pub state: ServiceState,
    /// P2Pool's and Pickaxe's auto-update settings are both on.
    pub auto_update: bool,
    /// One sentence about the last P2Pool update.
    pub last_update: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServiceState {
    Starting,
    Running,
    Updating,
    RolledBack,
    Stopping,
}

impl ServiceState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Updating => "updating",
            Self::RolledBack => "rolled back",
            Self::Stopping => "stopping",
        }
    }
}

/// How the service ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceExit {
    /// Stopped on request: stdin closed, or a signal.
    Stopped,
    /// Another Pickaxe owns P2Pool in this home.
    Busy,
    /// A new Pickaxe is installed; start the service again to run it.
    Updated,
    Failed(String),
}

impl ServiceExit {
    pub fn code(&self) -> i32 {
        match self {
            Self::Stopped => 0,
            Self::Busy => 73,
            Self::Updated => 75,
            Self::Failed(_) => 1,
        }
    }
}

/// The server the service runs: the saved ASIC setup's ports, fallback
/// pools and, for an ASIC pool with its own P2Pool, the pool's fee,
/// address, name and share chain; any other setup runs your own P2Pool
/// for your devices alone.
pub fn service_action(
    saved: Option<&SavedServer>,
    p2pool: Option<&SavedP2Pool>,
) -> StratumV2Command {
    let text = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let server = match (saved, p2pool) {
        (Some(saved), Some(p2pool)) if saved.mode == SavedMode::AsicPool => {
            ServerSetup::P2PoolPool {
                // The setup's default fee, as `SetupFlow::server_defaults`.
                fee: saved
                    .pool_fee
                    .unwrap_or_else(|| "1".parse().expect("a fee of 1%")),
                address: text(&saved.fee_address),
                tag: text(&saved.pool_tag),
                standalone: p2pool.standalone,
            }
        }
        _ => ServerSetup::OwnP2Pool,
    };
    let defaults = ServerOptions::default();
    let options = ServerOptions {
        sv1_port: saved
            .and_then(|saved| saved.sv1_port)
            .unwrap_or(defaults.sv1_port),
        sv2_port: saved
            .and_then(|saved| saved.sv2_port)
            .unwrap_or(defaults.sv2_port),
        fallback_pools: saved.map_or_else(Vec::new, |saved| saved.fallback_pools.clone()),
        ..defaults
    };
    asic_serve_command(&server, &options).expect("an ASIC setup has a serve command")
}

/// The state the status shows for the own node's P2Pool.
pub fn state_of(own: Option<&OwnStatus>, stopping: bool) -> ServiceState {
    if stopping {
        return ServiceState::Stopping;
    }
    let Some(own) = own else {
        return ServiceState::Starting;
    };
    if own.report.updating {
        return ServiceState::Updating;
    }
    match own.state {
        launch::State::Running { .. } if own.report.rolled_back => ServiceState::RolledBack,
        launch::State::Running { .. } => ServiceState::Running,
        _ => ServiceState::Starting,
    }
}

/// One status line: the prefix and the status as JSON, with no line end
/// inside (JSON escapes every line end in a string).
pub fn status_line(status: &ServiceStatus) -> String {
    let json = serde_json::to_string(status).expect("a status is plain JSON");
    format!("{STATUS_PREFIX}{json}")
}

/// What the service's stdin is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdinKind {
    Pipe,
    Terminal,
    /// `/dev/null`, a file, or anything else that is not a pipe.
    Other,
}

pub fn stdin_kind() -> StdinKind {
    use std::io::IsTerminal;
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return StdinKind::Terminal;
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        use std::os::unix::fs::FileTypeExt;
        let pipe = stdin
            .as_fd()
            .try_clone_to_owned()
            .ok()
            .map(std::fs::File::from)
            .and_then(|file| file.metadata().ok())
            .is_some_and(|metadata| metadata.file_type().is_fifo());
        if pipe {
            StdinKind::Pipe
        } else {
            StdinKind::Other
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_PIPE};
        // SAFETY: GetFileType only reads the type of this process's own
        // stdin handle.
        if unsafe { GetFileType(stdin.as_raw_handle() as _) } == FILE_TYPE_PIPE {
            StdinKind::Pipe
        } else {
            StdinKind::Other
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        StdinKind::Other
    }
}

/// Only a pipe's end stops the service: a node closes it to stop it, while
/// a terminal, `/dev/null` or a file (systemd, Start9, a shell) never ends
/// the service.
pub fn watches_stdin(kind: StdinKind) -> bool {
    kind == StdinKind::Pipe
}

/// The service exits 75 for a ready Pickaxe update only when nothing
/// blocks the swap: with the window open, the update waits, so the node
/// does not restart the service in a loop.
pub fn exit_for_update(ready: bool, blocked: Option<&str>) -> bool {
    ready && blocked.is_none()
}

/// Whether this run may exit 75 for an update at all: not when an update
/// was already ready at start and nothing blocked it, because then the
/// start could not put it in place, and each restart would fail the same
/// way.
fn may_restart_for_update(ready_at_start: bool, blocked_at_start: bool) -> bool {
    !ready_at_start || blocked_at_start
}

/// Runs the service until it is stopped; the caller exits with `code()`.
pub fn run(cfg: &RuntimeConfig, config_path: &Path, saved: Option<&SavedConfig>) -> ServiceExit {
    owner::set_process_kind(owner::OwnerKind::Service);
    // A pending Pickaxe update takes this program's place here when
    // nothing blocks it.
    let waiting = update::at_start(config_path, false);
    let home = crate::p2pool::home(config_path);
    if let Some(holder) = owner::busy(&home) {
        log(owner::TakeError::Busy(holder).message());
        return ServiceExit::Busy;
    }
    let action = service_action(
        saved.and_then(|saved| saved.server.as_ref()),
        saved.and_then(|saved| saved.p2pool.as_ref()),
    );
    super::command::keep_stdout_for_status();
    // Bound to no session yet: a stop asked for while P2Pool installs or
    // starts waits for the server, which stops as soon as it binds.
    if let Err(error) = crate::session_control::install_stop(&Arc::new(AtomicBool::new(false))) {
        return ServiceExit::Failed(error);
    }
    let stopping = Arc::new(AtomicBool::new(false));
    if watches_stdin(stdin_kind()) {
        let stopping = stopping.clone();
        let _ = std::thread::Builder::new()
            .name("pickaxe-service-stdin".into())
            .spawn(move || {
                read_to_end(std::io::stdin().lock());
                // Stop first: a node that died closed stderr too.
                stopping.store(true, Ordering::SeqCst);
                crate::session_control::request_stop();
                log("stdin closed: stopping");
            });
    }
    let updater = update::start_every(config_path, true, waiting, update::SERVICE_CHECK_EVERY);
    let ready_at_start = updater.is_some_and(update::Updater::is_ready);
    let may_restart = may_restart_for_update(
        ready_at_start,
        ready_at_start && update::blocked(config_path).is_some(),
    );
    if !may_restart {
        log(
            "the installed Pickaxe update did not take this program's place at the start; \
             it is tried again at the next start",
        );
    }
    let updated = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let reporter = {
        let watch = Watch {
            home: home.clone(),
            config_path: config_path.to_path_buf(),
            stopping: stopping.clone(),
            updated: updated.clone(),
            done: done.clone(),
            restart: may_restart.then_some(updater).flatten(),
        };
        std::thread::Builder::new()
            .name("pickaxe-service-status".into())
            .spawn(move || watch.run())
    };
    let result = super::command::run(action, cfg, config_path, true, false, None);
    stopping.store(true, Ordering::SeqCst);
    done.store(true, Ordering::SeqCst);
    if let Ok(reporter) = reporter {
        let _ = reporter.join();
    }
    match result {
        _ if updated.load(Ordering::SeqCst) => ServiceExit::Updated,
        Ok(()) => ServiceExit::Stopped,
        // Another owner took the lock between the check above and the
        // server's start; a lock seen busy only for a moment (the window
        // looking) is a failure, which the node retries.
        Err(_) if owner::busy(&home).is_some() => ServiceExit::Busy,
        Err(error) => ServiceExit::Failed(error),
    }
}

/// One line on stderr. A closed stderr (the node died) is ignored rather
/// than a panic, so the service still stops when its stdin closes.
fn log(line: impl std::fmt::Display) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// Whether a stop was asked for: stdin closed, an update restart, or a
/// signal (SIGTERM, Ctrl+C) that reached the running server.
fn stop_asked(stopping: &AtomicBool) -> bool {
    stopping.load(Ordering::SeqCst) || crate::session_control::stop_signalled()
}

/// Reads until the end of input or an error, which both mean the node
/// closed the pipe.
fn read_to_end(mut input: impl std::io::Read) {
    let mut buffer = [0u8; 256];
    loop {
        match input.read(&mut buffer) {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// The status thread's view of the service.
struct Watch {
    home: PathBuf,
    config_path: PathBuf,
    stopping: Arc<AtomicBool>,
    updated: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    /// The updater whose ready update makes the service exit 75.
    restart: Option<&'static update::Updater>,
}

impl Watch {
    fn run(self) {
        let pickaxe = {
            let version = update::release::Version::running();
            format!("{}.{}.{}", version.0, version.1, version.2)
        };
        let mut shown: Option<ServiceStatus> = None;
        let mut printed = Instant::now();
        let mut looked: Option<Instant> = None;
        loop {
            // Read before the status, so the last line says stopping.
            let done = self.done.load(Ordering::SeqCst);
            let status = self.status(&pickaxe);
            if shown.as_ref() != Some(&status) || printed.elapsed() >= STATUS_EVERY {
                if let Some(event) = event(shown.as_ref(), &status) {
                    log(event);
                }
                let mut stdout = std::io::stdout().lock();
                let _ = writeln!(stdout, "{}", status_line(&status));
                let _ = stdout.flush();
                if let Ok(json) = serde_json::to_vec(&status) {
                    let _ = crate::p2pool::write_atomically(
                        &self.home.join("service-status.json"),
                        &json,
                    );
                }
                shown = Some(status);
                printed = Instant::now();
            }
            if done {
                return;
            }
            if let Some(updater) = self.restart {
                // A service already stopping exits as asked, never 75.
                if !self.updated.load(Ordering::SeqCst)
                    && !stop_asked(&self.stopping)
                    && updater.is_ready()
                    && looked.is_none_or(|at| at.elapsed() >= BLOCKED_EVERY)
                {
                    looked = Some(Instant::now());
                    let blocked = update::blocked(&self.config_path);
                    if exit_for_update(true, blocked.as_deref()) {
                        log("a new Pickaxe is installed: restarting into it");
                        self.updated.store(true, Ordering::SeqCst);
                        self.stopping.store(true, Ordering::SeqCst);
                        crate::session_control::request_stop();
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    fn status(&self, pickaxe: &str) -> ServiceStatus {
        let own = own::current();
        let (p2pool, signed) = match &own {
            Some(own) => (Some(own.tag.clone()), own.signed),
            None => match release::installed(&self.home).ok().flatten() {
                Some(installed) => (Some(installed.tag), installed.signed),
                None => (None, false),
            },
        };
        let auto_update = crate::p2pool::Settings::load(&self.home)
            .map(|settings| settings.auto_update)
            .unwrap_or(false)
            && update::settings().auto_update();
        ServiceStatus {
            pickaxe: pickaxe.to_owned(),
            p2pool,
            signed,
            state: state_of(own.as_ref(), stop_asked(&self.stopping)),
            auto_update,
            last_update: match &own {
                Some(own) => own.report.last_update.clone(),
                None => UpdateState::load(&self.home).last_update,
            },
        }
    }
}

/// The log line for a change worth one: the state or the update sentence.
fn event(before: Option<&ServiceStatus>, now: &ServiceStatus) -> Option<String> {
    let version = now.p2pool.as_deref().unwrap_or("not installed");
    let state = before.is_none_or(|before| before.state != now.state);
    let sentence = now
        .last_update
        .as_deref()
        .filter(|_| before.is_some_and(|before| before.last_update != now.last_update));
    match (state, sentence) {
        (_, Some(sentence)) => Some(format!(
            "P2Pool {version}: {}; {sentence}",
            now.state.as_str()
        )),
        (true, None) => Some(format!("P2Pool {version}: {}", now.state.as_str())),
        (false, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p2pool::worker::Report;

    fn saved_server(json: serde_json::Value) -> SavedServer {
        serde_json::from_value(json).unwrap()
    }

    /// The fields of a serve command these tests look at.
    struct Served {
        listen: Option<std::net::SocketAddr>,
        sv1_listen: Option<std::net::SocketAddr>,
        own_p2pool: bool,
        public: bool,
        fallback_pool: Vec<String>,
        pool_fee: Option<crate::donation::bch::BchDonation>,
        pool_fee_address: Option<String>,
        pool_tag: Option<String>,
    }

    fn served(action: StratumV2Command) -> Served {
        let StratumV2Command::Serve {
            listen,
            sv1_listen,
            own_p2pool,
            public,
            fallback_pool,
            pool_fee,
            pool_fee_address,
            pool_tag,
            ..
        } = action
        else {
            panic!("not a serve command")
        };
        Served {
            listen,
            sv1_listen,
            own_p2pool,
            public,
            fallback_pool,
            pool_fee,
            pool_fee_address,
            pool_tag,
        }
    }

    // What: the service runs on the saved ASIC setup's ports, with its
    // fallback pools, as your own P2Pool for your devices.
    // Why: devices keep the address the window's server gave them.
    // Look here if: devices cannot find the service a node started.
    #[test]
    fn service_action_uses_the_saved_asic_ports_and_fallback_pools() {
        let saved = saved_server(serde_json::json!({
            "mode": "asic-join",
            "sv1_port": 3400,
            "sv2_port": 3401,
            "fallback_pools": ["stratum2+tcp://a.example:3336/KEY"],
        }));
        let served = served(service_action(Some(&saved), Some(&SavedP2Pool::default())));
        // Your own P2Pool binds SV1 alone, as the window's server does.
        assert_eq!(served.listen, None);
        assert_eq!(served.sv1_listen, Some("0.0.0.0:3400".parse().unwrap()));
        assert!(served.own_p2pool);
        assert!(!served.public);
        assert_eq!(served.fallback_pool, ["stratum2+tcp://a.example:3336/KEY"]);
    }

    #[test]
    fn service_action_defaults_to_sv1_3333_with_nothing_saved() {
        let served = served(service_action(None, None));
        assert_eq!(served.listen, None);
        assert_eq!(served.sv1_listen, Some("0.0.0.0:3333".parse().unwrap()));
        assert!(served.own_p2pool);
        assert!(!served.public);
        assert!(served.fallback_pool.is_empty());
    }

    // What: a saved ASIC pool with its own P2Pool stays a public pool with
    // its fee, fee address and name; without a saved P2Pool it is your own
    // P2Pool for your devices.
    // Look here if: a Non-custodial Pool loses its fee under the service.
    #[test]
    fn service_action_keeps_a_saved_p2pool_pool_public_with_its_fee() {
        let saved = saved_server(serde_json::json!({
            "mode": "asic-pool",
            "pool_fee": 250,
            "fee_address": "bchtest:pq0000000000000000000000000000000000000",
            "pool_tag": " MyPool ",
        }));
        let p2pool = SavedP2Pool {
            standalone: true,
            ..SavedP2Pool::default()
        };
        let pool = served(service_action(Some(&saved), Some(&p2pool)));
        assert_eq!(pool.listen, Some("0.0.0.0:3336".parse().unwrap()));
        assert!(pool.own_p2pool && pool.public);
        assert_eq!(pool.pool_fee.map(u16::from), Some(250));
        assert_eq!(
            pool.pool_fee_address.as_deref(),
            Some("bchtest:pq0000000000000000000000000000000000000")
        );
        assert_eq!(pool.pool_tag.as_deref(), Some("MyPool"));
        let own = served(service_action(Some(&saved), None));
        assert!(own.own_p2pool && !own.public);
    }

    #[test]
    fn exit_codes_match_the_contract() {
        assert_eq!(ServiceExit::Stopped.code(), 0);
        assert_eq!(ServiceExit::Busy.code(), 73);
        assert_eq!(ServiceExit::Updated.code(), 75);
        assert_eq!(ServiceExit::Failed("x".into()).code(), 1);
    }

    // What: a status line is the prefix and one JSON object with exactly
    // the contract's keys, and nothing breaks it over two lines.
    // Why: the node reads stdout line by line and parses what follows the
    // prefix.
    // Look here if: the node shows no status, or a key is missing there.
    #[test]
    fn a_status_line_is_one_prefixed_line_with_the_contract_keys() {
        let status = ServiceStatus {
            pickaxe: "0.0.9".into(),
            p2pool: None,
            signed: false,
            state: ServiceState::RolledBack,
            auto_update: true,
            last_update: Some("v0.0.2-alpha did not start;\nback on v0.0.1-alpha".into()),
        };
        let line = status_line(&status);
        assert!(line.starts_with("pickaxe-status "), "{line}");
        assert!(!line.contains('\n'), "{line}");
        let json: serde_json::Value =
            serde_json::from_str(line.strip_prefix(STATUS_PREFIX).unwrap()).unwrap();
        let mut keys: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "auto_update",
                "last_update",
                "p2pool",
                "pickaxe",
                "signed",
                "state"
            ]
        );
        assert_eq!(json["state"], "rolled-back");
        assert!(json["p2pool"].is_null());
        assert_eq!(
            serde_json::from_value::<ServiceStatus>(json).unwrap(),
            status
        );
        for (state, text) in [
            (ServiceState::Starting, "starting"),
            (ServiceState::Running, "running"),
            (ServiceState::Updating, "updating"),
            (ServiceState::Stopping, "stopping"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), text);
        }
    }

    // What: the service's state from the own node's P2Pool and its update
    // report.
    // Look here if: the node shows running while an update is judged, or
    // starting while P2Pool serves.
    #[test]
    fn the_service_state_follows_the_p2pool_report() {
        let own = |state: launch::State, updating: bool, rolled_back: bool| OwnStatus {
            tag: "v0.0.2-alpha".into(),
            signed: true,
            state,
            report: Report {
                updating,
                rolled_back,
                last_update: None,
            },
        };
        let running = || launch::State::Running {
            tip: Some(1),
            peers: Some(2),
        };
        assert_eq!(state_of(None, false), ServiceState::Starting);
        assert_eq!(state_of(None, true), ServiceState::Stopping);
        assert_eq!(
            state_of(Some(&own(running(), false, false)), true),
            ServiceState::Stopping
        );
        assert_eq!(
            state_of(Some(&own(launch::State::Stopped, true, false)), false),
            ServiceState::Updating
        );
        assert_eq!(
            state_of(Some(&own(running(), false, true)), false),
            ServiceState::RolledBack
        );
        assert_eq!(
            state_of(Some(&own(running(), false, false)), false),
            ServiceState::Running
        );
        assert_eq!(
            state_of(
                Some(&own(launch::State::SyncingShareChain, false, false)),
                false
            ),
            ServiceState::Starting
        );
    }

    // What: only a pipe on stdin is watched for its end.
    // Why: started by systemd, Start9 or a shell, stdin is /dev/null, a
    // file or a terminal, and the service must keep running.
    // Look here if: the service stops at once when started without a node.
    #[test]
    fn only_a_pipe_on_stdin_is_watched() {
        assert!(watches_stdin(StdinKind::Pipe));
        assert!(!watches_stdin(StdinKind::Terminal));
        assert!(!watches_stdin(StdinKind::Other));
    }

    // What: a ready Pickaxe update exits 75 only when nothing blocks it,
    // and never again in a run that started with it ready and unblocked.
    // Why: with the window open the update waits, and an update the start
    // could not apply would otherwise restart the service in a loop.
    // Look here if: the node restarts the service over and over.
    #[test]
    fn a_ready_update_exits_75_only_when_nothing_blocks_it() {
        assert!(exit_for_update(true, None));
        assert!(!exit_for_update(true, Some("another Pickaxe is running")));
        assert!(!exit_for_update(false, None));
        assert!(may_restart_for_update(false, false));
        assert!(may_restart_for_update(true, true));
        assert!(!may_restart_for_update(true, false));
    }

    // What: the stdin watcher ends on the end of input and on an error.
    // Look here if: the service does not stop when the node closes stdin.
    #[test]
    fn the_stdin_watch_ends_when_the_pipe_closes() {
        read_to_end(std::io::Cursor::new(b"ignored\n".to_vec()));
        struct Broken;
        impl std::io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("closed"))
            }
        }
        read_to_end(Broken);
    }

    // What: one log line on stderr when the state or the update sentence
    // changes, none for the minute's repeat.
    #[test]
    fn a_log_line_marks_each_change_of_state_or_update() {
        let status = |state, last_update: Option<&str>| ServiceStatus {
            pickaxe: "0.0.9".into(),
            p2pool: Some("v0.0.2-alpha".into()),
            signed: true,
            state,
            auto_update: true,
            last_update: last_update.map(str::to_owned),
        };
        let first = status(ServiceState::Starting, Some("old"));
        assert_eq!(
            event(None, &first).as_deref(),
            Some("P2Pool v0.0.2-alpha: starting")
        );
        assert_eq!(event(Some(&first), &first), None);
        let updated = status(
            ServiceState::Running,
            Some("Updated P2Pool v0.0.1-alpha to v0.0.2-alpha"),
        );
        assert_eq!(
            event(Some(&first), &updated).as_deref(),
            Some("P2Pool v0.0.2-alpha: running; Updated P2Pool v0.0.1-alpha to v0.0.2-alpha")
        );
    }
}
