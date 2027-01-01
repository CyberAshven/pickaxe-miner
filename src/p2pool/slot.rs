//! The P2Pool child in a slot that can be swapped: the update worker stops
//! the running P2Pool gracefully, readies the share-chain store for the new
//! version, and starts the new binary, all behind one call.
use super::launch::{Command, Plan, State, Supervisor};
use super::release::Installed;
use std::sync::{Arc, Mutex, MutexGuard};

/// What the update worker needs from the running P2Pool.
pub trait Target: Send + Sync {
    /// The installed record of the version that runs now.
    fn installed(&self) -> Installed;
    /// True once the P2Pool API answered since the last start.
    fn api_answered(&self) -> bool;
    fn state(&self) -> State;
    /// Writes the configuration of `installed`, stops the current child
    /// gracefully, runs `between` (which readies the store) and starts
    /// `installed`. When the configuration cannot be written, the current
    /// child runs on. Nothing can fail after `between`, so any other error is
    /// its own, and the previous version is started again. A new binary that
    /// cannot run is not caught here: the supervisor keeps retrying it, and
    /// the caller's health check (`api_answered`) decides whether to roll
    /// back. After `Slot::stop` it returns an error and runs nothing.
    fn replace(
        &self,
        installed: Installed,
        between: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), String>;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Slot {
    plan: Mutex<Plan>,
    installed: Mutex<Installed>,
    api_port: u16,
    supervisor: Mutex<Option<Supervisor>>,
    /// One replace at a time; `state()` and the others stay answerable
    /// while it waits for the old child to stop.
    replacing: Mutex<()>,
    /// Set by `stop`, read under `replacing`: a stopped slot stays closed.
    stopped: Mutex<bool>,
}

impl Slot {
    /// Writes the configuration and starts `installed` from `plan`.
    pub fn start(plan: Plan, installed: Installed, api_port: u16) -> Result<Arc<Self>, String> {
        let command = plan.command()?;
        let supervisor = Supervisor::start(command, Some(api_port));
        Ok(Arc::new(Self {
            plan: Mutex::new(plan),
            installed: Mutex::new(installed),
            api_port,
            supervisor: Mutex::new(Some(supervisor)),
            replacing: Mutex::new(()),
            stopped: Mutex::new(false),
        }))
    }

    /// Stops the child gracefully and closes the slot for good: a later
    /// `replace` fails and starts nothing.
    pub fn stop(&self) {
        // Set before waiting for a replace under way: once its old child
        // has stopped, it starts nothing, so a stop during a swap waits for
        // one child's grace, not two.
        *lock(&self.stopped) = true;
        let _replacing = lock(&self.replacing);
        let supervisor = lock(&self.supervisor).take();
        if let Some(supervisor) = supervisor {
            supervisor.stop();
        }
    }

    /// The plan of the version that runs now, its peers already chosen.
    pub fn plan(&self) -> Plan {
        lock(&self.plan).clone()
    }

    /// How long the running version has been running (green), if it is.
    pub fn running_for(&self) -> Option<std::time::Duration> {
        lock(&self.supervisor)
            .as_ref()
            .and_then(Supervisor::running_for)
    }

    /// The restarts of the version that runs now (a swap starts at 0).
    pub fn restarts(&self) -> u32 {
        lock(&self.supervisor)
            .as_ref()
            .map_or(0, Supervisor::restarts)
    }

    /// The newest `count` lines the running version printed, oldest first.
    pub fn log(&self, count: usize) -> Vec<String> {
        lock(&self.supervisor)
            .as_ref()
            .map(|supervisor| supervisor.log(count))
            .unwrap_or_default()
    }

    /// Stops P2Pool and starts the same version again now.
    pub fn restart(&self) {
        if let Some(supervisor) = lock(&self.supervisor).as_ref() {
            supervisor.restart();
        }
    }
}

impl Target for Slot {
    fn installed(&self) -> Installed {
        lock(&self.installed).clone()
    }

    fn api_answered(&self) -> bool {
        lock(&self.supervisor)
            .as_ref()
            .is_some_and(Supervisor::api_answered)
    }

    fn state(&self) -> State {
        lock(&self.supervisor)
            .as_ref()
            .map_or(State::Stopped, Supervisor::state)
    }

    fn replace(
        &self,
        installed: Installed,
        between: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        let _replacing = lock(&self.replacing);
        if *lock(&self.stopped) {
            return Err("P2Pool is stopping".into());
        }
        let old = lock(&self.plan).clone();
        let mut next = old.clone();
        next.binary = installed.binary.clone();
        next.tag = installed.tag.clone();
        // On a full disk this fails, and then P2Pool must not be down: the
        // configuration of the previous version could not be written either.
        let command = next.command()?;
        // Stopping joins the supervise thread, which ends the child with
        // SIGTERM and a kill after the grace.
        let supervisor = lock(&self.supervisor).take();
        if let Some(supervisor) = supervisor {
            supervisor.stop();
        }
        if *lock(&self.stopped) {
            return Err("P2Pool is stopping".into());
        }
        let done = between();
        let command = if done.is_ok() {
            *lock(&self.plan) = next;
            *lock(&self.installed) = installed;
            command
        } else {
            // The configuration that lies there now differs only in the tag it
            // names, so the previous version starts on a full disk, too.
            old.command().unwrap_or(Command {
                program: old.binary,
                ..command
            })
        };
        *lock(&self.supervisor) = Some(Supervisor::start(command, Some(self.api_port)));
        done
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::launch::STOP_GRACE;
    use super::super::{test_dir, Settings, ShareChain};
    use super::*;
    use crate::config::MiningNetwork;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A child that records its start, records TERM and exits on it.
    fn well_behaved(dir: &Path, name: &str) -> PathBuf {
        let (start, term) = (
            dir.join(format!("{name}.start")),
            dir.join(format!("{name}.term")),
        );
        script(
            dir,
            name,
            &format!(
                "trap 'touch {}; exit 0' TERM\ntouch {}\nwhile :; do sleep 0.1; done",
                term.display(),
                start.display()
            ),
        )
    }

    fn wait_for(path: &Path) {
        let until = Instant::now() + Duration::from_secs(10);
        while !path.exists() {
            assert!(Instant::now() < until, "{} never appeared", path.display());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Runs the script through `/bin/sh` (see the ETXTBSY note above).
    fn sh_command(dir: &Path, script: PathBuf) -> Command {
        Command {
            program: "/bin/sh".into(),
            args: vec![script.display().to_string()],
            env: vec![],
            dir: dir.to_owned(),
            learner: None,
        }
    }

    fn plan(home: &Path, binary: PathBuf) -> Plan {
        Plan {
            binary,
            tag: "v1".into(),
            home: home.to_owned(),
            network: MiningNetwork::Chipnet,
            settings: Settings {
                auto_update: true,
                share_chain: ShareChain::Mini,
                peers: vec![],
            },
            node_url: "https://node.example:48332".into(),
            login: None,
            zmq: "tcp://node.example:28332".into(),
            bootstrap_address: "bchtest:qrzq5f9ltv70u4su7d40agd4nlnp8qlgqcma6x2tvp".into(),
            authority_secret: [7; 32],
            node_p2p: None,
            operator: None,
            standalone: false,
            tor: None,
            dial: OnceLock::new(),
        }
    }

    fn installed(tag: &str, binary: PathBuf) -> Installed {
        Installed {
            tag: tag.into(),
            binary,
            sha256: "00".repeat(32),
            installed_at: 0,
            signed: false,
            store_format: None,
            previous: None,
        }
    }

    // What: stopping a Supervisor sends the child SIGTERM and waits for it.
    // Why: the share-chain store must close cleanly before it is moved.
    // Look here if: the TERM marker is missing, or the stop takes the grace.
    #[test]
    fn stop_sends_term_and_waits_for_the_child_to_exit() {
        let dir = test_dir("slot-term");
        let binary = well_behaved(&dir, "p2poolv2");
        let supervisor = Supervisor::start(sh_command(&dir, binary), None);
        wait_for(&dir.join("p2poolv2.start"));
        let began = Instant::now();
        supervisor.stop();
        assert!(dir.join("p2poolv2.term").exists());
        assert!(began.elapsed() < STOP_GRACE);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // What: a child that ignores SIGTERM is killed once the grace passes.
    // Why: a stuck P2Pool must not hold the update forever.
    // Look here if: terminate returns early or leaves the child running.
    #[test]
    fn a_child_that_ignores_term_is_killed_after_the_grace() {
        let dir = test_dir("slot-kill");
        let started = dir.join("stubborn.start");
        let binary = script(
            &dir,
            "stubborn",
            &format!(
                "trap '' TERM\ntouch {}\nwhile :; do sleep 0.1; done",
                started.display()
            ),
        );
        // Run through sh: the written script is never exec'd directly, so
        // a descriptor another test thread's fork holds cannot make the
        // exec fail with "Text file busy".
        let mut child = std::process::Command::new("/bin/sh")
            .arg(&binary)
            .spawn()
            .unwrap();
        wait_for(&started);
        let began = Instant::now();
        crate::p2pool::launch::terminate(&mut child, Duration::from_millis(300));
        assert!(began.elapsed() >= Duration::from_millis(300));
        assert!(child.try_wait().unwrap().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // What: a child that already exited makes terminate return at once.
    // Why: stopping a child that crashed first must not wait the grace.
    // Look here if: the call takes a second.
    #[test]
    fn terminate_returns_at_once_for_a_child_that_already_exited() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        let began = Instant::now();
        crate::p2pool::launch::terminate(&mut child, Duration::from_secs(5));
        assert!(began.elapsed() < Duration::from_secs(1));
    }

    // What: api_answered stays false while nothing answers /health.
    // Why: the update worker counts the health window from the first answer.
    // Look here if: it is true with no API.
    #[test]
    fn api_answered_is_false_while_nothing_answers() {
        let dir = test_dir("slot-api");
        let binary = well_behaved(&dir, "p2poolv2");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let supervisor = Supervisor::start(sh_command(&dir, binary), Some(port));
        wait_for(&dir.join("p2poolv2.start"));
        std::thread::sleep(Duration::from_secs(1));
        assert!(!supervisor.api_answered());
        supervisor.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // What: replace stops the old child, runs `between`, then starts the new.
    // Why: the store move must happen with no P2Pool running.
    // Look here if: `between` sees the old child alive or the new one up.
    #[test]
    fn replace_runs_between_after_the_old_child_stopped_and_before_the_new_one_starts() {
        let dir = test_dir("slot-replace");
        let old = well_behaved(&dir, "old");
        let new = well_behaved(&dir, "new");
        let slot = Slot::start(plan(&dir, old.clone()), installed("v1", old), 1).unwrap();
        wait_for(&dir.join("old.start"));
        let mut seen = (false, true);
        slot.replace(installed("v2", new), &mut || {
            seen = (
                dir.join("old.term").exists(),
                dir.join("new.start").exists(),
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, (true, false));
        wait_for(&dir.join("new.start"));
        assert_eq!(slot.installed().tag, "v2");
        slot.stop();
        assert!(dir.join("new.term").exists());
        assert_eq!(slot.state(), State::Stopped);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // What: after stop, replace fails and runs neither `between` nor a start.
    // Why: shutdown must not move the store or start P2Pool again.
    // Look here if: `between` ran or the new marker file exists.
    #[test]
    fn replace_after_stop_fails_and_starts_nothing() {
        let dir = test_dir("slot-after-stop");
        let old = well_behaved(&dir, "old");
        let new = well_behaved(&dir, "new");
        let slot = Slot::start(plan(&dir, old.clone()), installed("v1", old), 1).unwrap();
        wait_for(&dir.join("old.start"));
        slot.stop();
        let mut called = false;
        let error = slot
            .replace(installed("v2", new), &mut || {
                called = true;
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error, "P2Pool is stopping");
        assert!(!called);
        std::thread::sleep(Duration::from_millis(500));
        assert!(!dir.join("new.start").exists());
        assert_eq!(slot.state(), State::Stopped);
        assert_eq!(slot.installed().tag, "v1");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // What: the configuration of the new version cannot be written.
    // Why: `between` gives the store away, so the previous version would run on
    // one that is not its own any more. And once stopped it stayed down, since
    // its own configuration could not be written either.
    // Look here if: `between` was called, or P2Pool is down after an update on
    // a full disk.
    #[test]
    fn p2pool_runs_on_when_the_configuration_cannot_be_written() {
        let dir = test_dir("slot-no-config");
        let old = well_behaved(&dir, "old");
        let plan = plan(&dir, old.clone());
        let config = dir.join("chipnet.toml");
        let slot = Slot::start(plan, installed("v1", old.clone()), 1).unwrap();
        wait_for(&dir.join("old.start"));
        std::fs::remove_file(&config).unwrap();
        std::fs::create_dir_all(config.join("in the way")).unwrap();
        let mut called = false;
        let replaced = slot.replace(installed("v2", old), &mut || {
            called = true;
            Ok(())
        });
        assert!(replaced.is_err() && !called, "{replaced:?} {called}");
        assert_eq!(slot.installed().tag, "v1");
        assert!(!dir.join("old.term").exists());
        assert_ne!(slot.state(), State::Stopped);
        slot.stop();
        assert!(dir.join("old.term").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // What: when `between` fails, the old version starts again, also when no
    // configuration can be written any more.
    // Why: the running version must not stay down after a failed move, and
    // what stops the move is often a full disk.
    // Look here if: the slot is empty or reports the new version.
    #[test]
    fn a_failed_between_starts_the_previous_version_again() {
        for writable in [true, false] {
            let dir = test_dir("slot-between-fails");
            let old = well_behaved(&dir, "old");
            let new = well_behaved(&dir, "new");
            let slot = Slot::start(plan(&dir, old.clone()), installed("v1", old), 1).unwrap();
            wait_for(&dir.join("old.start"));
            std::fs::remove_file(dir.join("old.start")).unwrap();
            let config = dir.join("chipnet.toml");
            let error = slot
                .replace(installed("v2", new), &mut || {
                    if !writable {
                        std::fs::remove_file(&config).unwrap();
                        std::fs::create_dir_all(config.join("in the way")).unwrap();
                    }
                    Err("disk full".into())
                })
                .unwrap_err();
            assert_eq!(error, "disk full");
            wait_for(&dir.join("old.start"));
            assert!(!dir.join("new.start").exists());
            assert_eq!(slot.installed().tag, "v1");
            slot.stop();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
