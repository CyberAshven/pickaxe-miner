//! A node's gRPC or Cap'n Proto connection, kept on its own thread
//! What: each node URL gets one thread with its own single-threaded async
//! runtime. The thread keeps the node's connection (an HTTP/2 channel, or a
//! Cap'n Proto session after its login) and answers calls one at a time;
//! callers wait for their answer with a deadline, as a JSON-RPC call waits
//! for its socket. A call that fails drops the connection, and the next one
//! connects again. A new login (a rotated cookie) connects again too.
//! Why: Pickaxe's node code is blocking, and parts of it run on the ASIC
//! server's runtime, which cannot start another; Cap'n Proto's client is not
//! Send. One thread per node also keeps the handshake out of the ASIC
//! server's tip checks, which run every 250 ms.
//! Look here if: gRPC or Cap'n Proto calls hang, or every call reconnects.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::Duration;

/// The largest reply read from a node over gRPC or Cap'n Proto
/// What: 4 GiB, the most one P2P message (so one block) can carry. The
/// libraries' own defaults (gRPC 4 MiB, Cap'n Proto 64 MiB) do not apply.
/// Why: a block or a template is as large as the block size limit, which
/// follows ABLA (CHIP-2023-04) and has no fixed top; at 4 MiB a mainnet
/// template or block over 4 MiB already failed. JSON-RPC replies have no
/// bound of their own either: the node is the one the miner chose.
/// Look here if: a large block or template fails as "too large" over gRPC
/// or Cap'n Proto but not over JSON-RPC.
pub(super) const MAX_REPLY_BYTES: usize = u32::MAX as usize;

/// How to reach a node, as a thread keeps it.
#[derive(Clone)]
pub(super) struct Spec {
    pub host: String,
    pub port: u16,
    /// TLS: the pins and whether only they count (`tls::node_client_config`).
    pub tls: Option<(Vec<[u8; 32]>, bool)>,
    pub connect: Duration,
}

/// A live connection to a node.
pub(super) trait Session: Sized + 'static {
    /// What the node is logged in with; a different one connects again.
    type Login: Clone + PartialEq + Send + 'static;
    async fn open(spec: &Spec, login: &Self::Login) -> Result<Self, String>;
    async fn call(&mut self, method: &str, params: &Value) -> Result<Value, String>;
}

pub(super) struct Request<L> {
    method: String,
    params: Value,
    login: L,
    spec: Spec,
    /// When the caller stops waiting, counted from the send: the worker skips
    /// a request that expired in the queue and gives one it takes in time only
    /// its remaining budget.
    deadline: std::time::Instant,
    reply: mpsc::Sender<Result<Value, String>>,
}

/// Each node's thread, by URL.
pub(super) type Threads<L> = Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<Request<L>>>>;

/// Calls `method` on the node `key` names, through its thread (started on
/// the first call), waiting at most `timeout`.
pub(super) fn call<S: Session>(
    threads: &'static OnceLock<Threads<S::Login>>,
    key: String,
    spec: Spec,
    login: S::Login,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, String> {
    let (reply, answer) = mpsc::channel();
    let mut request = Request {
        method: method.to_owned(),
        params,
        login,
        spec,
        deadline: std::time::Instant::now() + timeout,
        reply,
    };
    let threads = threads.get_or_init(|| Mutex::new(HashMap::new()));
    // A thread that ended (it panicked) is started again once.
    for _ in 0..2 {
        let sender = {
            let mut threads = threads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            threads
                .entry(key.clone())
                .or_insert_with(|| start::<S>(&key))
                .clone()
        };
        match sender.send(request) {
            Ok(()) => {
                return answer
                    .recv_timeout(timeout + Duration::from_secs(1))
                    .unwrap_or_else(|_| Err("the node did not answer in time".into()));
            }
            Err(tokio::sync::mpsc::error::SendError(back)) => {
                request = back;
                threads
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&key);
            }
        }
    }
    Err("the node's connection thread could not start".into())
}

fn start<S: Session>(key: &str) -> tokio::sync::mpsc::UnboundedSender<Request<S::Login>> {
    let (sender, mut requests) = tokio::sync::mpsc::unbounded_channel::<Request<S::Login>>();
    let name = format!("node {}", super::redact_url(key));
    let spawned = std::thread::Builder::new().name(name).spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                while let Some(request) = requests.blocking_recv() {
                    let _ = request.reply.send(Err(format!("node runtime: {error}")));
                }
                return;
            }
        };
        let local = tokio::task::LocalSet::new();
        local.block_on(&runtime, async move {
            let mut session: Option<(S::Login, S)> = None;
            while let Some(request) = requests.recv().await {
                // A caller that gave up while this request waited must not
                // have it sent afterwards (a queued transaction submission
                // could still reach the node); one taken in time gets what is
                // left of its budget, not a fresh one.
                let remaining = request
                    .deadline
                    .saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    let _ = request
                        .reply
                        .send(Err("the node did not answer in time".into()));
                    continue;
                }
                let answer = tokio::time::timeout(remaining, async {
                    let stale = session
                        .as_ref()
                        .is_none_or(|(login, _)| *login != request.login);
                    if stale {
                        session = None;
                        let opened = S::open(&request.spec, &request.login).await?;
                        session = Some((request.login.clone(), opened));
                    }
                    let (_, live) = session.as_mut().ok_or("no connection")?;
                    live.call(&request.method, &request.params).await
                })
                .await
                .unwrap_or_else(|_| Err("the node did not answer in time".into()));
                if answer.as_ref().is_err_and(|error| {
                    !super::interface::is_not_offered(error) && !answered(error)
                }) {
                    session = None;
                }
                let _ = request.reply.send(answer);
            }
        });
    });
    if spawned.is_err() {
        // The sender's receiver is gone: calls fail and try again.
        let (dead, _) = tokio::sync::mpsc::unbounded_channel();
        return dead;
    }
    sender
}

/// Errors that are the node's answer, not a broken connection.
fn answered(error: &str) -> bool {
    [
        "not found",
        "Not found",
        "out of range",
        "No such",
        "needs a query by height",
    ]
    .iter()
    .any(|mark| error.contains(mark))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Every call that reached the node, so a skipped request is visible.
    static CALLED: AtomicUsize = AtomicUsize::new(0);

    /// A node that takes `spec.connect` to open and `spec.port` ms to answer.
    static OPEN_STARTED: OnceLock<(std::sync::Mutex<bool>, std::sync::Condvar)> = OnceLock::new();
    static OPEN_RELEASE: OnceLock<tokio::sync::watch::Sender<bool>> = OnceLock::new();

    struct Slow {
        call: Duration,
    }

    impl Session for Slow {
        type Login = ();

        async fn open(spec: &Spec, _: &()) -> Result<Self, String> {
            if !spec.connect.is_zero() {
                let (lock, ready) = OPEN_STARTED
                    .get_or_init(|| (std::sync::Mutex::new(false), std::sync::Condvar::new()));
                let mut rx = OPEN_RELEASE
                    .get_or_init(|| tokio::sync::watch::channel(false).0)
                    .subscribe();
                {
                    let mut started = lock.lock().unwrap();
                    *started = true;
                    ready.notify_all();
                }
                let _ = rx.wait_for(|released| *released).await;
            }
            Ok(Self {
                call: Duration::from_millis(u64::from(spec.port)),
            })
        }

        async fn call(&mut self, _method: &str, _params: &Value) -> Result<Value, String> {
            CALLED.fetch_add(1, Ordering::SeqCst);
            if !self.call.is_zero() {
                tokio::time::sleep(self.call).await;
            }
            Ok(json!(null))
        }
    }

    fn spec(open_ms: u64, call_ms: u16) -> Spec {
        Spec {
            host: "127.0.0.1".into(),
            port: call_ms,
            tls: None,
            connect: Duration::from_millis(open_ms),
        }
    }

    // What: a call whose caller gave up while it waited in the queue never
    // reaches the node, while one taken in time runs and keeps its budget.
    // Why: the worker used to start a fresh timeout on dequeue, so a
    // transaction submission could still be sent after its caller reported a
    // timeout (and had moved to the next endpoint).
    // Look here if: a timed-out call still reaches the node.
    #[test]
    fn a_request_that_expired_in_the_queue_never_reaches_the_node() {
        static THREADS: OnceLock<Threads<()>> = OnceLock::new();
        let key = "session-test-expired".to_string();
        let (lock, ready) =
            OPEN_STARTED.get_or_init(|| (std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let release = OPEN_RELEASE.get_or_init(|| tokio::sync::watch::channel(false).0);

        // Holds the node's thread inside `Slow::open` until released.
        let first = std::thread::spawn({
            let key = key.clone();
            move || {
                call::<Slow>(
                    &THREADS,
                    key,
                    spec(1, 0),
                    (),
                    "getblockcount",
                    json!([]),
                    Duration::from_secs(5),
                )
            }
        });
        {
            let mut started = lock.lock().unwrap();
            while !*started {
                started = ready.wait(started).unwrap();
            }
        }
        // Queued behind `first`, and guaranteed to expire before `first` is released.
        let second = call::<Slow>(
            &THREADS,
            key.clone(),
            spec(0, 0),
            (),
            "sendrawtransaction",
            json!([]),
            Duration::from_millis(50),
        );
        assert!(second.is_err(), "{second:?}");
        let _ = release.send(true);
        assert!(first.join().unwrap().is_ok());
        assert_eq!(
            CALLED.load(Ordering::SeqCst),
            1,
            "the expired request reached the node"
        );

        // One taken in time still runs.
        let third = call::<Slow>(
            &THREADS,
            key,
            spec(0, 0),
            (),
            "getblockcount",
            json!([]),
            Duration::from_secs(2),
        );
        assert!(third.is_ok(), "{third:?}");
        assert_eq!(CALLED.load(Ordering::SeqCst), 2);
    }
}
