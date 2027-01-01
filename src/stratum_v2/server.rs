//! Bounded native SV2 server. One worker owns the node/template and submissions;
//! device connections only see immutable jobs and cannot select chain payouts.

use super::{
    channel::TokenWin,
    jd::{
        client::{JdClientSummary, UplinkHandle},
        server::{Context, Declarator, DeclaratorSession},
    },
    journal::{Journal, PendingBlock},
    merge::hub::TokenHub,
    provider::{NodeRpc, SourceKind, SubmissionOutcome, TemplateProvider, TemplateSource},
    tdp,
    telemetry::Devices,
    template::{BchTemplate, Hash},
    transport::{Limits, Receiver, Sender, Session},
    wire::MiningSession,
    work_allocation::WorkAllocation,
};
use crate::config::{validate_payout_address, MiningNetwork};
use crate::donation::bch::{BchDonation, BchPayout};
use std::{
    collections::{HashMap, VecDeque},
    io,
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex, RwLock,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use stratum_core::bitcoin::secp256k1::{Keypair, Secp256k1, SecretKey};

const MAX_CONNECTIONS: usize = 64;
/// Also how long your own P2Pool node may serve no work
/// before devices leave it for a fallback pool (`sv1::Preferred::down`).
pub(super) const TEMPLATE_RECOVERY_GRACE: Duration = Duration::from_secs(3);

// No Debug: contains a local authority secret and payout configuration.
pub struct ServerConfig {
    pub network: MiningNetwork,
    pub payout: String,
    pub authority_secret: [u8; 32],
    pub share_target: Hash,
    pub journal_path: PathBuf,
    /// The configured nodes' identities, so a journal written
    /// when journals were bound to one node still opens (and is rebound).
    pub legacy_sources: Vec<[u8; 32]>,
    pub donation: Arc<RwLock<BchDonation>>,
    /// A public pool, where each miner's blocks pay them.
    pub public: Option<super::payout::PublicPool>,
    /// A launcher's host fee, BCH solo only: a coinbase output of its rate
    /// of what the donation leaves (`MiningSession::set_host`).
    pub host: Option<crate::donation::host::HostFee>,
    /// The pool's name, written into every block's coinbase
    /// (empty for none).
    pub pool_tag: Vec<u8>,
    /// The merge-mined tokens jobs carry, and where their wins
    /// are proven; none unless a token is merge-mined.
    pub tokens: Option<Arc<TokenHub>>,
    /// Where blocks found on this server's templates by
    /// Template Distribution clients are saved until the node answers.
    pub relay_journal_path: Option<PathBuf>,
    /// A public pool's Job Declaration rules, when it accepts
    /// miners' own templates.
    pub declarator: Option<Arc<Declarator>>,
    /// Where a pool that accepts Full-Template Job Declaration
    /// saves the blocks found on miners' declared templates until its node
    /// answers.
    pub declared_journal_path: Option<PathBuf>,
    /// A Job Declaration client's uplink, when this server is
    /// the local server that mines its own templates at a pool.
    pub uplink: Option<UplinkHandle>,
    /// Marked while this server has work to give, so devices
    /// on a fallback pool come back to it.
    pub preferred: Option<Arc<super::sv1::Preferred>>,
    /// An ASIC-exclusive token mined instead of BCH: its wins
    /// go to the token worker, and its donation is a share of the work.
    pub header_work: Option<Arc<super::merge::source::HeaderWork>>,
    pub token_donation: Option<crate::donation::TokenDonation>,
    /// The node's ZMQ block notices (tcp://HOST:PORT).
    pub node_zmq: Option<String>,
    /// A public pool's leaf log for its standard
    /// channels (owner-only JSON lines, capped; see `LeafLog`).
    pub leaf_log_path: Option<PathBuf>,
    #[cfg(test)]
    pub allocation_phase: Option<u64>,
}

// The leaf log
// What: a public pool's standard-channel jobs that commit a token root are
// logged as JSON lines (time, channel, job, output 0 and the leaf
// disclosure, never an address) to `<config>.sv2-leaves.jsonl`, readable by
// the owner alone. A writer thread takes them through a bounded queue the
// device threads never wait on; past 8 MiB the log moves to `.1` and starts
// again.
// Why: a standard channel's device cannot take the disclosure frames; the
// operator can publish this log so those miners can check their leaves.
// Look here if: the log is missing lines, grows without bound, or a device
// thread waits on it.
/// The leaf log's writer, fed without waiting.
struct LeafLog {
    lines: SyncSender<String>,
}

/// Where the leaf log moves to, past its cap.
const LEAF_LOG_BYTES: u64 = 8 << 20;

impl LeafLog {
    fn start(path: PathBuf, stop: Arc<AtomicBool>) -> Self {
        let (lines, receive) = mpsc::sync_channel::<String>(1_024);
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let Ok(line) = receive.recv_timeout(Duration::from_millis(250)) else {
                    continue;
                };
                let _ = append_private(&path, &line);
            }
        });
        Self { lines }
    }

    fn add(&self, lines: Vec<String>) {
        for line in lines {
            if self.lines.try_send(line).is_err() {
                break;
            }
        }
    }
}

/// Appends one line to an owner-only file, moving a file past the cap to
/// `.1` first.
fn append_private(path: &std::path::Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() >= LEAF_LOG_BYTES) {
        std::fs::rename(path, path.with_extension("jsonl.1"))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")
}

#[derive(Default, Clone, Debug)]
pub struct ServerStats {
    pub connections: usize,
    pub shares_accepted: u64,
    pub shares_rejected: u64,
    pub blocks_accepted: u64,
    pub blocks_pending: usize,
    pub blocks_rejected: u64,
    pub block_retries: u64,
    pub last_block_result: Option<&'static str>,
    pub connection_errors: u64,
    pub sv1_connection_errors: u64,
    pub sv1_local_rejected: u64,
    pub sessions_started: u64,
    pub device_stats: Devices,
    /// Remote upstream sessions connected now, in pool mode.
    pub upstream_sessions: usize,
    pub template_ready: bool,
    pub template_failures: u64,
    pub last_template_error: Option<&'static str>,
    /// The node's ZMQ block notices, for the dashboard.
    pub block_notices: Option<String>,
    pub height: Option<u32>,
    /// The node templates come from (0 is the first in failover
    /// order), how many nodes there are, and how often the server moved on.
    pub active_node: usize,
    pub nodes: usize,
    pub node_switches: u64,
    /// The highest share difficulty since start, and its worker.
    pub best_share: Option<(f64, String)>,
    /// The latest blocks found, newest last.
    pub recent_blocks: VecDeque<FoundBlock>,
    /// Merge-mined token wins handed to the claim worker, those
    /// dropped because its queue was full, the latest proven (newest last),
    /// and why token claims are off, if they are.
    pub token_wins: u64,
    pub token_wins_dropped: u64,
    pub recent_token_wins: VecDeque<FoundTokenWin>,
    pub tokens_off: Option<String>,
    /// Why the latest job refused token merge mining
    /// (its coinbase's output 0 is not this server's commitment).
    pub tokens_refused: Option<&'static str>,
    /// What the tSAFA claimer did, when tSAFA is
    /// merge-mined.
    pub token_claims: Option<super::merge::hub::ClaimCounts>,
    /// The Template Distribution server's counts, when it
    /// serves templates or still holds relayed blocks.
    pub template_server: Option<TemplateServerStats>,
    /// The Job Declaration server's counts, when the pool
    /// accepts miners' own templates.
    pub jd_server: Option<JdServerStats>,
    /// The Job Declaration client's state and counts.
    pub jd_client: Option<JdClientSummary>,
    /// What kind of source the active one is (`active_node` is
    /// its place in failover order).
    pub template_source: Option<SourceKind>,
    /// An ASIC-exclusive token's wins, when one is mined.
    pub header_token: Option<super::merge::source::HeaderSummary>,
    /// Validated BCH work by the payout of the job it was mined
    /// on, for checking the donation and fee shares of work over a session:
    /// this server's own jobs (solo or a public pool, where the donation's
    /// work share applies), and apart from them the shares a remote pool
    /// acknowledged (pool mode and fallback pools, where the whole setting is
    /// work).
    pub work: WorkSplit,
    pub pool_work: WorkSplit,
}

/// Validated work in expected hashes (`2^256 / (target + 1)` per accepted
/// share), split by its job's payout: the miner's own, the donation's or a
/// public pool operator's fee. Counted where the work balance is credited,
/// but tallied separately from that balance, so a session's split shows what
/// the scheduler actually gave each payout. Not counted for an ASIC-exclusive
/// token (its donation is time-based) or as a Job Declaration client (the
/// pool's coinbase carries the donation).
#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct WorkSplit {
    pub personal: f64,
    pub donation: f64,
    pub fee: f64,
}

impl WorkSplit {
    pub fn add(&mut self, target: &super::template::Hash, donation: bool, fee: bool) {
        let hashes = super::telemetry::expected_hashes(target);
        if donation {
            self.donation += hashes;
        } else if fee {
            self.fee += hashes;
        } else {
            self.personal += hashes;
        }
    }

    pub fn merge(&mut self, other: WorkSplit) {
        self.personal += other.personal;
        self.donation += other.donation;
        self.fee += other.fee;
    }

    pub fn total(&self) -> f64 {
        self.personal + self.donation + self.fee
    }

    /// The donation's and the fee's fractions of all validated work, once
    /// there is any.
    pub fn shares(&self) -> Option<(f64, f64)> {
        let total = self.total();
        (total > 0.0).then_some((self.donation / total, self.fee / total))
    }
}

/// What the Job Declaration server did. No count names a
/// client, an identity, a token or an address.
#[derive(Default, Clone, Debug)]
pub struct JdServerStats {
    /// Job Declaration sessions open now.
    pub clients: usize,
    pub tokens: u64,
    pub custom_jobs: u64,
    pub refused: u64,
    pub last_refusal: Option<&'static str>,
    /// Blocks found on custom jobs: a Coinbase-only client's node submits
    /// them; a Full-Template client's the pool's node gets too.
    pub blocks: u64,
    /// Full-Template: declarations accepted, rounds of missing transactions
    /// asked for, node checks made and what makes them, solutions pushed and
    /// those no declared job matched, and the JD journal's counts.
    pub declared: u64,
    pub missing_rounds: u64,
    pub validations: u64,
    pub validator: Option<&'static str>,
    pub pushed: u64,
    pub push_unmatched: u64,
    pub declared_pending: usize,
    pub declared_accepted: u64,
    pub declared_rejected: u64,
}

/// What the Template Distribution server did. No count names a
/// client or an address.
#[derive(Default, Clone, Debug)]
pub struct TemplateServerStats {
    /// Clients connected now.
    pub clients: usize,
    pub sent: u64,
    /// Templates a client's coinbase reserve did not fit.
    pub withheld: u64,
    pub solutions: u64,
    /// Solutions with no block to send: an unknown template or a malformed
    /// coinbase.
    pub invalid: u64,
    /// Solutions Pickaxe's own checks refused; one per 10 s still goes to
    /// the node.
    pub refused_locally: u64,
    /// Solutions the relay journal could not save; each still goes to the
    /// node once.
    pub unsaved: u64,
    pub relay_pending: usize,
    pub relay_accepted: u64,
    pub relay_rejected: u64,
    /// Blocks sent to the node once, outside the journal, and those it
    /// accepted.
    pub once_sent: u64,
    pub once_accepted: u64,
}

/// A proven merge-mined token win.
#[derive(Clone, Debug)]
pub struct FoundTokenWin {
    pub token: &'static str,
    pub height: u32,
    pub worker: String,
    pub found: Instant,
}

/// A block a device found: when, by which worker, and the node's answer once
/// it has one.
#[derive(Clone, Debug)]
pub struct FoundBlock {
    pub height: u32,
    pub hash: String,
    pub worker: String,
    pub found: Instant,
    pub result: Option<&'static str>,
}

/// How many found blocks the dashboard keeps.
const RECENT_BLOCKS: usize = 10;

#[derive(Clone)]
pub(super) struct PublishedJob {
    pub(super) generation: u64,
    /// The token set's serial; a change re-issues jobs on the
    /// same parent.
    serial: u64,
    pub(super) template: Arc<BchTemplate>,
    valid_until: Instant,
}

pub(super) struct Shared {
    pub(super) job: RwLock<Option<PublishedJob>>,
    stats: Arc<Mutex<ServerStats>>,
    pub(super) wake: SyncSender<()>,
    journal: Mutex<Journal>,
    fatal: Mutex<Option<&'static str>>,
    pub(super) stop: Arc<AtomicBool>,
    solved: Mutex<SolvedParents>,
    /// The claim worker's queue, bounded; device threads never
    /// wait on it.
    claims: Option<SyncSender<(TokenWin, String)>>,
    /// The leaf log, on a public pool.
    leaf_log: Option<LeafLog>,
    /// What Template Distribution sessions share with the node
    /// worker, when templates are served or relayed blocks wait.
    pub(super) relay: Option<Relay>,
    /// The lanes a Job Declaration client's local channels take.
    lanes: Arc<super::wire::Lanes>,
    /// Blocks found on Full-Template declared jobs.
    declared: Option<DeclaredBlocks>,
    /// The latest published templates with different
    /// transactions, newest first, whose transactions a declaration may name.
    recent: Option<Mutex<VecDeque<Arc<BchTemplate>>>>,
    /// See `ServerConfig::preferred`.
    preferred: Option<Arc<super::sv1::Preferred>>,
    /// Under P2Pool's own templates, until when devices
    /// without work wait for a failing preparation, connected.
    hold: Mutex<Option<Instant>>,
}

/// The JD journal and one block per parent.
pub(super) struct DeclaredBlocks {
    journal: Mutex<Journal>,
    solved: Mutex<SolvedParents>,
}

/// Published templates a declaration's transactions are looked up in.
const RECENT_TEMPLATES: usize = 3;

impl Shared {
    /// Changes the Job Declaration counts.
    fn jd_stats(&self, change: impl FnOnce(&mut JdServerStats)) {
        if let Ok(mut stats) = self.stats.lock() {
            change(stats.jd_server.get_or_insert_with(Default::default));
        }
    }

    /// Changes the Template Distribution counts.
    pub(super) fn template_stats(&self, change: impl FnOnce(&mut TemplateServerStats)) {
        if let Ok(mut stats) = self.stats.lock() {
            change(stats.template_server.get_or_insert_with(Default::default));
        }
    }
}

/// The relay side of the Template Distribution server.
pub(super) struct Relay {
    pub(super) journal: Mutex<Journal>,
    /// One relayed block per parent, as for this server's own blocks.
    pub(super) solved: Mutex<SolvedParents>,
    /// Blocks the node worker submits once, outside the journal: those the
    /// journal could not save, and at most one a check refused per 10 s.
    once: Mutex<VecDeque<PendingBlock>>,
    pub(super) unchecked_at: Mutex<Option<Instant>>,
    last_id: AtomicU64,
}

/// Blocks waiting for their one submission outside the journal.
const ONCE_QUEUE: usize = 8;

impl Relay {
    fn new(journal: Journal) -> Self {
        Self {
            journal: Mutex::new(journal),
            solved: Mutex::new(SolvedParents::default()),
            once: Mutex::new(VecDeque::new()),
            unchecked_at: Mutex::new(None),
            last_id: AtomicU64::new(0),
        }
    }

    /// A new template id: `max(last + 1, unix milliseconds)`, so ids rise
    /// within a session and across restarts, as the spec allows.
    pub(super) fn next_id(&self) -> u64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            });
        let mut last = self.last_id.load(Ordering::Relaxed);
        loop {
            let next = last.saturating_add(1).max(now);
            match self.last_id.compare_exchange_weak(
                last,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => last = actual,
            }
        }
    }

    /// Hands `block` (its hash and bytes) to the node worker for one
    /// submission outside the journal; the oldest waiting one gives way.
    pub(super) fn submit_once(&self, hash: String, block: &[u8]) {
        if let Ok(mut once) = self.once.lock() {
            if once.len() >= ONCE_QUEUE {
                once.pop_front();
            }
            once.push_back(PendingBlock {
                hash,
                block: hex::encode(block),
                payout: None,
                miner: None,
                operator: None,
            });
        }
    }
}

/// How many token wins wait for the claim worker before more are dropped.
const CLAIM_QUEUE: usize = 64;
/// How many proven token wins the dashboard keeps.
const RECENT_TOKEN_WINS: usize = 10;

/// The template with the pool's name and the current token
/// set, and that set's serial (0 without tokens).
fn with_tokens(
    mut template: BchTemplate,
    tag: &[u8],
    tokens: Option<&TokenHub>,
) -> (BchTemplate, u64) {
    template.tag(tag);
    // TSAFA's thread depends on the job's height.
    match tokens.and_then(|hub| hub.current_for(template.height)) {
        Some(set) => {
            let serial = set.serial();
            template.commit(set);
            (template, serial)
        }
        None => (template, 0),
    }
}

// Only the first solved block on a parent can win; later solutions on the same
// parent would only compete with it. Chipnet allows difficulty-1 blocks after
// a gap of twice the block interval (2 minutes since one-minute blocks), and
// then every share is a solution: an Avalon Nano sends
// about 930 a second. Saving each one filled the 64-block journal within a
// fraction of a second, and a refused save stops the server. Keep one per
// parent, for the most recent parents only.
#[derive(Default)]
pub(super) struct SolvedParents(VecDeque<Hash>);

impl SolvedParents {
    const RECENT: usize = 64;

    /// Records `parent`; false when a block on it was already saved.
    pub(super) fn first(&mut self, parent: &Hash) -> bool {
        if self.0.contains(parent) {
            return false;
        }
        if self.0.len() >= Self::RECENT {
            self.0.pop_front();
        }
        self.0.push_back(*parent);
        true
    }
}

/// The listeners a server serves: devices, and Template
/// Distribution clients when asked (`--tp-listen`).
pub struct Listeners {
    pub devices: TcpListener,
    pub templates: Option<TcpListener>,
}

/// Bind the listener before calling this function. The caller owns the stop
/// flag and display, so native TUI and CPU tests use the same server lifecycle.
/// `nodes` are the BCH nodes in failover order, the one to start with first.
pub fn run<R: NodeRpc + Send + 'static>(
    listener: TcpListener,
    nodes: Vec<R>,
    config: ServerConfig,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<ServerStats>>,
) -> Result<(), String> {
    let sources = rpc_sources(nodes, config.network);
    run_with(
        Listeners {
            devices: listener,
            templates: None,
        },
        sources,
        config,
        stop,
        stats,
    )
}

/// Nodes as template sources, in failover order.
pub fn rpc_sources<R: NodeRpc + Send + 'static>(
    nodes: Vec<R>,
    network: MiningNetwork,
) -> Vec<Box<dyn TemplateSource>> {
    nodes
        .into_iter()
        .map(|rpc| Box::new(TemplateProvider::new(rpc, network)) as Box<dyn TemplateSource>)
        .collect()
}

/// `run` with any template sources (nodes and template providers, in
/// failover order), also serving templates when `listeners` has a template
/// listener.
pub fn run_with(
    listeners: Listeners,
    sources: Vec<Box<dyn TemplateSource>>,
    config: ServerConfig,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<ServerStats>>,
) -> Result<(), String> {
    let Listeners {
        devices: listener,
        templates,
    } = listeners;
    let total = sources.len();
    if total == 0 {
        return Err("no BCH node configured".into());
    }
    // Each source keeps its place in failover order.
    let mut sources: VecDeque<(usize, Box<dyn TemplateSource>)> =
        sources.into_iter().enumerate().collect();
    validate_payout_address(config.network, &config.payout)
        .map_err(|_| "invalid payout for selected network")?;
    if config.share_target == [0; 32] {
        return Err("share target cannot be zero".into());
    }
    let public = authority_public(&config.authority_secret)?;
    listener
        .set_nonblocking(true)
        .map_err(|_| "cannot configure mining listener")?;
    // A Job Declaration client's blocks pay the pool's outputs.
    let journal = if config.uplink.is_some() {
        Journal::open_declared(&config.journal_path, config.network)?
    } else {
        Journal::open(
            &config.journal_path,
            config.network,
            &config.payout,
            &config.legacy_sources,
        )?
    };
    // The relay journal opens with the template listener, and
    // also without it while its file exists, so blocks a pool found before a
    // restart without --tp-listen still reach the node.
    let relay = match (&templates, config.relay_journal_path.as_deref()) {
        (Some(_), None) => return Err("the template server needs a relay journal".into()),
        (Some(_), Some(path)) => Some(Relay::new(Journal::open_relay(path, config.network)?)),
        (None, Some(path)) if path.exists() => {
            Some(Relay::new(Journal::open_relay(path, config.network)?))
        }
        _ => None,
    };
    if let Some(templates) = &templates {
        templates
            .set_nonblocking(true)
            .map_err(|_| "cannot configure template listener")?;
    }
    // The JD journal opens when the pool accepts Full-Template
    // Job Declaration, and also without it while its file exists, so blocks
    // found before a restart still reach the node.
    let full_template = config
        .declarator
        .as_ref()
        .is_some_and(|declarator| declarator.accept.allows(true));
    let declared = match (
        full_template,
        config
            .declared_journal_path
            .as_deref()
            .filter(|_| config.uplink.is_none()),
    ) {
        (true, None) => return Err("Full-Template Job Declaration needs a JD journal".into()),
        (true, Some(path)) => Some(path),
        (false, Some(path)) if path.exists() => Some(path),
        _ => None,
    }
    .map(|path| -> Result<DeclaredBlocks, String> {
        Ok(DeclaredBlocks {
            journal: Mutex::new(Journal::open_declared(path, config.network)?),
            solved: Mutex::new(SolvedParents::default()),
        })
    })
    .transpose()?;
    if let Ok(mut stats) = stats.lock() {
        stats.nodes = total;
        stats.active_node = 0;
        stats.template_source = Some(sources[0].1.kind());
        if relay.is_some() {
            stats.template_server = Some(TemplateServerStats::default());
        }
        if let Some(declarator) = &config.declarator {
            stats.jd_server = Some(JdServerStats {
                validator: full_template.then(|| declarator.validator_kind()),
                ..JdServerStats::default()
            });
        }
    }
    let (wake, receive_blocks) = mpsc::sync_channel::<()>(1);
    // The node's block notices wake the node worker (see
    // `zmq`).
    let notices = match config.node_zmq.as_deref() {
        Some(url) => Some(super::zmq::subscribe(url, wake.clone(), stop.clone())?),
        None => None,
    };
    // The claim worker
    // What: proves each token win the device threads hand on (through a
    // bounded queue they never wait on), saves the proofs and lists them on
    // the dashboard.
    // Why: proofs and their journal take disk time; a share's
    // acknowledgement and BCH mining must never wait for them.
    // Look here if: token wins are dropped while the queue is not full, or
    // proofs stop appearing.
    let (claims, claim_worker) = match config.tokens.clone() {
        Some(hub) => {
            let (send, receive) = mpsc::sync_channel::<(TokenWin, String)>(CLAIM_QUEUE);
            let stats = stats.clone();
            let stop = stop.clone();
            let worker = thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match receive.recv_timeout(Duration::from_millis(250)) {
                        Ok((win, worker)) => {
                            let proven = hub.record(&win);
                            if let Ok(mut stats) = stats.lock() {
                                for found in proven {
                                    stats.recent_token_wins.push_back(FoundTokenWin {
                                        token: found.token,
                                        height: found.height,
                                        worker: worker.clone(),
                                        found: Instant::now(),
                                    });
                                    while stats.recent_token_wins.len() > RECENT_TOKEN_WINS {
                                        stats.recent_token_wins.pop_front();
                                    }
                                }
                                stats.tokens_off = hub.off();
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => (),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
            (Some(send), Some(worker))
        }
        None => (None, None),
    };
    // The tSAFA claimer
    // What: every 20 seconds (60 after a failure), one round of
    // `TokenHub::safa_tick` through Fulcrum: the vaults jobs mine, then the
    // claims of proven wins; its counts reach the dashboard.
    // Why: the claimer waits on the network; devices and templates never
    // wait on it.
    // Look here if: tSAFA claims or vaults never update on the dashboard.
    let safa_claimer = config
        .tokens
        .clone()
        .filter(|hub| hub.is_safa())
        .map(|hub| {
            let stats = stats.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                let Some(mut chain) = hub.safa_chain() else {
                    return;
                };
                let mut next = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    if Instant::now() >= next {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_or(0, |elapsed| elapsed.as_secs());
                        let round = hub.safa_tick(&mut chain, now);
                        if let Ok(mut stats) = stats.lock() {
                            stats.token_claims = hub.claim_counts();
                        }
                        let wait = if round.is_ok() { 20 } else { 60 };
                        next = Instant::now() + Duration::from_secs(wait);
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            })
        });
    let shared = Arc::new(Shared {
        job: RwLock::new(None),
        stats: stats.clone(),
        wake,
        journal: Mutex::new(journal),
        fatal: Mutex::new(None),
        stop: stop.clone(),
        solved: Mutex::new(SolvedParents::default()),
        claims,
        leaf_log: config
            .leaf_log_path
            .clone()
            .map(|path| LeafLog::start(path, stop.clone())),
        relay,
        lanes: Arc::default(),
        declared,
        recent: full_template.then(|| Mutex::new(VecDeque::new())),
        preferred: config.preferred.clone(),
        hold: Mutex::new(None),
    });
    update_journal_stats(&shared)?;
    update_relay_stats(&shared)?;
    update_declared_stats(&shared)?;
    let node_shared = shared.clone();
    let node_header_work = config.header_work.clone();
    let tag = config.pool_tag.clone();
    let node_tokens = config.tokens.clone();
    let node_uplink = config.uplink.clone();
    if let Some(uplink) = node_uplink.as_ref() {
        uplink.set_wake(node_shared.wake.clone());
    }
    let node_notices = notices.clone();
    let node_donation = config.donation.clone();
    let node = thread::spawn(move || -> Result<(), String> {
        // What was last offered under Job Declaration.
        let mut offered = Offered::default();
        // Server-owned generations
        // What: the server counts its own template generations: a new one
        // whenever the active source or its generation changes, the same one
        // when a template is published again (a token set or a plan change).
        // Why: each source counts its own generations, and after a failover
        // an equal number would look like the same template, so devices
        // would get no new jobs.
        // Look here if: devices keep old jobs after the server moves to its
        // next source.
        let mut generations = Generations::default();
        let mut refreshed = Instant::now() - Duration::from_secs(60);
        let mut tip_asked = Instant::now() - Duration::from_secs(60);
        let mut retries = RetrySchedule::default();
        let mut relay_retries = RetrySchedule::default();
        let mut declared_retries = RetrySchedule::default();
        while !node_shared.stop.load(Ordering::Relaxed) {
            match receive_blocks.recv_timeout(Duration::from_millis(250)) {
                Ok(()) => (),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            // The journal is authoritative; a coalesced wake cannot lose work.
            // Release its lock before RPC so another device can persist a block
            // while a reply is delayed. Retry old blocks fairly with backoff.
            if let Some((pending, outcome, retry)) =
                submit_next(&node_shared.journal, &mut retries, &mut sources)?
            {
                if let Ok(mut stats) = node_shared.stats.lock() {
                    if retry {
                        stats.block_retries = stats.block_retries.saturating_add(1);
                    }
                    // The node's answer, on the dashboard's list.
                    let result = match outcome {
                        SubmissionOutcome::Accepted => Some("accepted"),
                        SubmissionOutcome::Rejected(_) => Some("rejected"),
                        SubmissionOutcome::Pending(_) => None,
                    };
                    if let Some(found) = stats
                        .recent_blocks
                        .iter_mut()
                        .find(|found| found.hash == pending.hash)
                        .filter(|_| result.is_some())
                    {
                        found.result = result;
                    }
                }
                update_journal_stats(&node_shared)?;
                if let Ok(mut stats) = node_shared.stats.lock() {
                    stats.last_block_result = Some(match outcome {
                        SubmissionOutcome::Accepted => "accepted",
                        SubmissionOutcome::Rejected(reason)
                        | SubmissionOutcome::Pending(reason) => reason,
                    });
                }
                // Refresh even when RPC acceptance is unknown. Saved bytes
                // survive tip changes; no response is treated as acceptance.
                refreshed = Instant::now() - Duration::from_secs(60);
            }
            // Relayed blocks
            // What: blocks Template Distribution clients found go to the node
            // like this server's own: from the relay journal, retried with
            // backoff until the node answers exactly. A block the journal
            // could not save, or one Pickaxe's checks refused (one per 10 s),
            // is sent once.
            // Why: an SRI pool sends its blocks only to its template
            // provider; this is their only way to the chain.
            // Look here if: a pool's block is missing on chain, or the relay
            // counts on the dashboard do not move.
            if let Some(relay) = node_shared.relay.as_ref() {
                let once = relay.once.lock().ok().and_then(|mut once| once.pop_front());
                if let Some(block) = once {
                    let accepted =
                        submit_saved(&mut sources, &block) == SubmissionOutcome::Accepted;
                    node_shared.template_stats(|stats| {
                        stats.once_sent = stats.once_sent.saturating_add(1);
                        stats.once_accepted =
                            stats.once_accepted.saturating_add(u64::from(accepted));
                    });
                    refreshed = Instant::now() - Duration::from_secs(60);
                }
                if submit_next(&relay.journal, &mut relay_retries, &mut sources)?.is_some() {
                    update_relay_stats(&node_shared)?;
                    refreshed = Instant::now() - Duration::from_secs(60);
                }
            }
            // A declared job's block is propagated by the pool
            // What: blocks found on Full-Template declared jobs (a client's
            // share on its custom job, or its PushSolution) go to the node
            // from the JD journal, retried with backoff until the node answers
            // exactly; the dashboard's list shows the answer.
            // Why: Full-Template lets the pool propagate its miners' blocks as
            // well as their own nodes; the PR #38 rule applies: saved first,
            // then submitted.
            // Look here if: a declared job's block is missing on chain, or its
            // result on the dashboard never comes.
            if let Some(declared) = node_shared.declared.as_ref() {
                if let Some((pending, outcome, _)) =
                    submit_next(&declared.journal, &mut declared_retries, &mut sources)?
                {
                    if let Ok(mut stats) = node_shared.stats.lock() {
                        let result = match outcome {
                            SubmissionOutcome::Accepted => Some("accepted"),
                            SubmissionOutcome::Rejected(_) => Some("rejected"),
                            SubmissionOutcome::Pending(_) => None,
                        };
                        if let Some(found) = stats
                            .recent_blocks
                            .iter_mut()
                            .find(|found| found.hash == pending.hash)
                            .filter(|_| result.is_some())
                        {
                            found.result = result;
                        }
                    }
                    update_declared_stats(&node_shared)?;
                    refreshed = Instant::now() - Duration::from_secs(60);
                }
            }
            // What: when a merge-mined token's state changes, the current
            // template is published again with the new token set, without
            // asking the node; devices get new jobs on the same parent.
            // Why: a win moves the token's baton, and work on the old state
            // can no longer win it. Asking the node again could fail and
            // revoke all work.
            // Look here if: jobs do not change after a token win, or a token
            // win revokes work.
            // A Job Declaration plan that came or went re-offers
            // the current template (see `offer`).
            // The token worker's counts, for the dashboard.
            if let Some(work) = node_header_work.as_ref() {
                if let Ok(mut stats) = node_shared.stats.lock() {
                    stats.header_token = Some(work.summary());
                }
            }
            // The donation setting can change while serving.
            let donating = node_donation.read().is_ok_and(|rate| u16::from(*rate) != 0);
            let plan_changed = node_uplink.as_ref().is_some_and(|uplink| {
                if let Ok(mut stats) = node_shared.stats.lock() {
                    stats.jd_client = uplink.status.summary.lock().ok().map(|s| s.clone());
                }
                current_plan(uplink).map(|plan| plan.serial) != offered.plan
                    || donation_plan(uplink, donating).map(|plan| plan.serial)
                        != offered.donation_plan
            });
            // A finished P2Pool preparation is published, and a
            // failed one offered again when due (see `finish_preparations`).
            if let Some(uplink) = node_uplink.as_ref() {
                let template = sources[0].1.current().map(|(_, template)| template);
                if stale_tips(&mut offered, uplink, template, Instant::now()) {
                    tip_asked = Instant::now() - Duration::from_secs(60);
                }
            }
            let retry = node_uplink.as_ref().is_some_and(|uplink| {
                finish_preparations(&node_shared, uplink, &mut offered, Instant::now())
            });
            if node_tokens.as_ref().is_some_and(|hub| hub.take_changed()) || plan_changed || retry {
                let slot = sources[0].0;
                if let Some((generation, template)) = sources[0].1.current() {
                    let generation = generations.of(slot, generation);
                    let (template, serial) =
                        with_tokens(template.clone(), &tag, node_tokens.as_deref());
                    offer(
                        &node_shared,
                        node_uplink.as_ref(),
                        &mut offered,
                        generation,
                        serial,
                        template,
                        donating,
                    );
                }
            }
            // A block notice refreshes at once; while notices
            // flow, the node is asked for its tip every 2 s instead of at
            // every wake (the safety net).
            let notified = node_notices
                .as_ref()
                .is_some_and(|notices| notices.take_fresh());
            if let Some(notices) = node_notices.as_ref() {
                if let Ok(mut stats) = node_shared.stats.lock() {
                    stats.block_notices = Some(notices.summary());
                }
            }
            let current = if notified {
                false
            } else if super::zmq::should_ask_tip(node_notices.as_deref(), tip_asked.elapsed()) {
                tip_asked = Instant::now();
                sources[0].1.tip_is_current().unwrap_or(false)
            } else {
                true
            };
            // Chipnet's minimum-difficulty point refreshes too (see
            // `min_difficulty_due`).
            let wall = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs());
            let min_difficulty = min_difficulty_due(
                sources[0].1.current().map(|(_, template)| template),
                wall,
                refreshed.elapsed(),
            );
            if !current || min_difficulty || refreshed.elapsed() >= Duration::from_secs(15) {
                let slot = sources[0].0;
                match sources[0].1.refresh() {
                    Ok((generation, template)) => {
                        // The node answers again: its old error no longer
                        // explains why devices wait. The count stays.
                        if let Ok(mut stats) = node_shared.stats.lock() {
                            stats.last_template_error = None;
                        }
                        let generation = generations.of(slot, generation);
                        let (template, serial) =
                            with_tokens(template.clone(), &tag, node_tokens.as_deref());
                        offer(
                            &node_shared,
                            node_uplink.as_ref(),
                            &mut offered,
                            generation,
                            serial,
                            template,
                            donating,
                        );
                        refreshed = Instant::now();
                    }
                    Err(error) => {
                        if let Ok(mut stats) = node_shared.stats.lock() {
                            stats.template_failures = stats.template_failures.saturating_add(1);
                            stats.last_template_error = Some(template_reason(&error));
                        }
                        publish(&node_shared, None);
                        // A preparation still running was for a
                        // template this node no longer serves; it must not
                        // publish an old parent once it finishes.
                        offered.preparing = None;
                        offered.in_flight = None;
                        offered.waiting = None;
                        offered.last = None;
                        // What: with more than one node, move to the next in
                        // failover order when this one gives no template, and
                        // try it at once; the failed node waits at the back.
                        // Why: one node down stopped the whole server while
                        // its other nodes were fine. Saved blocks are whole
                        // blocks, so they go to the next node too.
                        // Look here if: the node number on the dashboard keeps
                        // changing, which means every node is failing.
                        // Across nodes and template providers
                        // alike (see `TemplateSource`).
                        if total > 1 {
                            if let Some((slot, mut failed)) = sources.pop_front() {
                                failed.reset();
                                sources.push_back((slot, failed));
                            }
                            if let Ok(mut stats) = node_shared.stats.lock() {
                                stats.active_node = sources[0].0;
                                stats.template_source = Some(sources[0].1.kind());
                                stats.node_switches = stats.node_switches.saturating_add(1);
                            }
                            refreshed = Instant::now() - Duration::from_secs(60);
                        }
                    }
                }
            }
        }
        publish(&node_shared, None);
        Ok(())
    });
    let config = Arc::new(config);
    let mut devices: Vec<(u64, thread::JoinHandle<()>)> = Vec::new();
    let mut template_clients: Vec<thread::JoinHandle<()>> = Vec::new();
    let mut listener_error = None;
    while !stop.load(Ordering::Relaxed) {
        if node.is_finished() {
            listener_error = Some("template worker stopped unexpectedly".to_owned());
            break;
        }
        let mut remaining = Vec::new();
        for (id, device) in devices.drain(..) {
            if device.is_finished() {
                if device.join().is_err() {
                    device_ended(&shared, id, Some("device worker panicked"));
                }
            } else {
                remaining.push((id, device));
            }
        }
        devices = remaining;
        let mut waiting = Vec::new();
        for client in template_clients.drain(..) {
            if !client.is_finished() {
                waiting.push(client);
            } else if client.join().is_err() {
                shared.template_stats(|stats| stats.clients = stats.clients.saturating_sub(1));
            }
        }
        template_clients = waiting;
        let mut idle = true;
        match listener.accept() {
            Ok((stream, peer)) => {
                idle = false;
                // What: accepted sockets block again before the handshake.
                // Why: on Windows an accepted socket inherits the listener's
                // non-blocking mode, so the Noise handshake's first read
                // failed at once whenever the client's first bytes came a
                // moment after the connection (under load, or from a device
                // on the network), and the server dropped it. Linux does not
                // inherit the mode, which is why the live ASIC never showed it.
                // Check: SV2 devices and the SV1 adapter connect on a Windows
                // host under load (the release-mode server tests).
                if devices.len() < MAX_CONNECTIONS && stream.set_nonblocking(false).is_ok() {
                    let shared = shared.clone();
                    let config = config.clone();
                    let id = if let Ok(mut stats) = shared.stats.lock() {
                        stats.connections += 1;
                        stats.sessions_started = stats.sessions_started.saturating_add(1);
                        let id = stats.device_stats.connect(peer, false, Instant::now());
                        stats.device_stats.set_address(id, peer.ip());
                        id
                    } else {
                        0
                    };
                    devices.push((
                        id,
                        thread::spawn(move || {
                            let mut served = Served::Device;
                            let result =
                                serve_device(stream, public, &config, &shared, id, &mut served);
                            match served {
                                Served::Device => device_ended(
                                    &shared,
                                    id,
                                    result.as_ref().err().map(String::as_str),
                                ),
                                Served::JobDeclaration => shared.jd_stats(|stats| {
                                    stats.clients = stats.clients.saturating_sub(1)
                                }),
                            }
                        }),
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            Err(_) => {
                listener_error = Some("mining listener failed".to_owned());
                break;
            }
        }
        // The template listener
        // What: Template Distribution clients (SV2 pools, Job Declaration
        // clients, P2Pool, another Pickaxe) connect here, at most 8 at once,
        // each on its own thread with the mining listener's key. The
        // accepted socket blocks again before the handshake (the PR #40
        // rule above).
        // Why: SRI's pool takes its templates from a template provider; this
        // node's templates reach it without the node's RPC login.
        // Look here if: a template client is dropped at connect, or a ninth
        // is accepted.
        if let Some(templates) = templates.as_ref() {
            match templates.accept() {
                Ok((stream, _)) => {
                    idle = false;
                    if template_clients.len() < tdp::MAX_TP_CLIENTS
                        && stream.set_nonblocking(false).is_ok()
                    {
                        let shared = shared.clone();
                        let config = config.clone();
                        shared.template_stats(|stats| stats.clients += 1);
                        template_clients.push(thread::spawn(move || {
                            let _ = tdp::server::serve(
                                stream,
                                public,
                                &config.authority_secret,
                                &shared,
                            );
                            shared.template_stats(|stats| {
                                stats.clients = stats.clients.saturating_sub(1)
                            });
                        }));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                Err(_) => {
                    listener_error = Some("template listener failed".to_owned());
                    break;
                }
            }
        }
        if idle {
            thread::sleep(Duration::from_millis(20));
        }
    }
    stop.store(true, Ordering::Relaxed);
    for client in template_clients {
        let _ = client.join();
    }
    for (id, device) in devices {
        if device.join().is_err() {
            device_ended(&shared, id, Some("device worker panicked"));
        }
    }
    node.join()
        .map_err(|_| "template worker stopped unexpectedly")??;
    if let Some(worker) = claim_worker {
        let _ = worker.join();
    }
    if let Some(claimer) = safa_claimer {
        let _ = claimer.join();
    }
    if let Some(reason) = *shared
        .fatal
        .lock()
        .map_err(|_| "server failure state unavailable")?
    {
        return Err(reason.into());
    }
    if let Some(error) = listener_error {
        Err(error)
    } else {
        Ok(())
    }
}

#[derive(Default)]
struct RetrySchedule(HashMap<String, (u32, Instant)>);

impl RetrySchedule {
    fn next(&mut self, pending: &[String], now: Instant) -> Option<String> {
        self.0.retain(|hash, _| pending.contains(hash));
        pending
            .iter()
            .find(|hash| self.0.get(*hash).is_none_or(|(_, due)| now >= *due))
            .cloned()
    }
    fn is_retry(&self, hash: &str) -> bool {
        self.0.contains_key(hash)
    }
    fn defer(&mut self, hash: &str, now: Instant) {
        let attempts = self.0.get(hash).map_or(0, |(n, _)| *n).saturating_add(1);
        let delay = (1u64 << attempts.saturating_sub(1).min(5)).min(30);
        self.0.insert(
            hash.to_owned(),
            (attempts, now + Duration::from_secs(delay)),
        );
    }
    fn remove(&mut self, hash: &str) {
        self.0.remove(hash);
    }
}

/// How often, and for how long past Chipnet's minimum-difficulty point,
/// the node thread asks again while its template keeps normal bits.
const MIN_DIFFICULTY_RETRY: Duration = Duration::from_secs(1);
const MIN_DIFFICULTY_WINDOW: u64 = 15;

// The minimum-difficulty refresh
// What: on Chipnet, once the server's clock passes the current template's
// parent time plus its minimum-difficulty gap (`BchTemplate::stale_from`:
// 1200 s for a ten-minute block, 120 s for a one-minute one) while the
// template is on normal bits, the node thread refreshes at once, and again
// each second while the template stays on normal bits, for at most 15
// seconds; then the usual refresh
// every 15 seconds takes over. Mainnet templates have no parent time, so
// nothing changes there.
// Why: getblocktemplate recomputes the bits for the node's time, so the
// first template fetched after that point carries the limit's bits, but the
// next regular refresh could be 15 seconds away, and every share in between
// was only a share (see `BchTemplate::stale_bits`). Retrying covers a node
// clock a few seconds behind the server's; a Template Provider source only
// returns a new template once its provider announces one.
// Look here if: devices get the minimum-difficulty job late on Chipnet, or
// the node is asked for templates every second.
fn min_difficulty_due(template: Option<&BchTemplate>, wall: u64, since_refresh: Duration) -> bool {
    since_refresh >= MIN_DIFFICULTY_RETRY
        && template
            .and_then(BchTemplate::stale_from)
            .and_then(|from| wall.checked_sub(u64::from(from)))
            .is_some_and(|past| past < MIN_DIFFICULTY_WINDOW)
}

/// The server's own generation numbers (see the node thread).
#[derive(Default)]
struct Generations {
    count: u64,
    last: Option<(usize, u64)>,
}

impl Generations {
    /// The server generation of `source`'s generation `generation`.
    fn of(&mut self, source: usize, generation: u64) -> u64 {
        if self.last != Some((source, generation)) {
            self.count += 1;
            self.last = Some((source, generation));
        }
        self.count
    }
}

// The whole-block fallback
// What: a saved block goes to the active source; when that is a template
// provider and its answer is not final, the first node among the other
// sources gets the whole block too.
// Why: a template provider's template is full, so the journal holds a whole
// block any node of the network takes (PR #40's rule), and a provider may
// relay a block slowly or not at all.
// Look here if: a block found on a provider's template is missing on chain
// while a node is configured.
fn submit_saved(
    sources: &mut VecDeque<(usize, Box<dyn TemplateSource>)>,
    pending: &PendingBlock,
) -> SubmissionOutcome {
    let Some((_, active)) = sources.front_mut() else {
        return SubmissionOutcome::Pending("no template source");
    };
    let outcome = active.submit_saved(pending);
    if active.kind() == SourceKind::TemplateProvider
        && matches!(outcome, SubmissionOutcome::Pending(_))
    {
        if let Some((_, node)) = sources
            .iter_mut()
            .skip(1)
            .find(|(_, source)| source.kind() == SourceKind::NodeRpc)
        {
            let fallback = node.submit_saved(pending);
            if !matches!(fallback, SubmissionOutcome::Pending(_)) {
                return fallback;
            }
        }
    }
    outcome
}

/// One saved block from `journal` to the node: the oldest one
/// due, retried with backoff until the node answers exactly. The journal's
/// lock is released during the RPC. Returns the block, the node's answer and
/// whether it was a retry.
fn submit_next(
    journal: &Mutex<Journal>,
    retries: &mut RetrySchedule,
    sources: &mut VecDeque<(usize, Box<dyn TemplateSource>)>,
) -> Result<Option<(PendingBlock, SubmissionOutcome, bool)>, String> {
    let pending = {
        let journal = journal.lock().map_err(|_| "block journal unavailable")?;
        retries
            .next(&journal.pending_hashes(), Instant::now())
            .and_then(|hash| journal.pending(&hash))
    };
    let Some(pending) = pending else {
        return Ok(None);
    };
    let retry = retries.is_retry(&pending.hash);
    let outcome = submit_saved(sources, &pending);
    match outcome {
        SubmissionOutcome::Accepted | SubmissionOutcome::Rejected(_) => {
            journal
                .lock()
                .map_err(|_| "block journal unavailable")?
                .finish(&pending.hash, outcome == SubmissionOutcome::Accepted)?;
            retries.remove(&pending.hash);
        }
        SubmissionOutcome::Pending(_) => retries.defer(&pending.hash, Instant::now()),
    }
    Ok(Some((pending, outcome, retry)))
}

/// The relay journal's counts, for the dashboard.
pub(super) fn update_relay_stats(shared: &Shared) -> Result<(), String> {
    let Some(relay) = shared.relay.as_ref() else {
        return Ok(());
    };
    let (pending, accepted, rejected) = relay
        .journal
        .lock()
        .map_err(|_| "relay journal unavailable")?
        .counts();
    shared.template_stats(|stats| {
        stats.relay_pending = pending;
        stats.relay_accepted = accepted;
        stats.relay_rejected = rejected;
    });
    Ok(())
}

/// The JD journal's counts, for the dashboard.
fn update_declared_stats(shared: &Shared) -> Result<(), String> {
    let Some(declared) = shared.declared.as_ref() else {
        return Ok(());
    };
    let (pending, accepted, rejected) = declared
        .journal
        .lock()
        .map_err(|_| "JD journal unavailable")?
        .counts();
    shared.jd_stats(|stats| {
        stats.declared_pending = pending;
        stats.declared_accepted = accepted;
        stats.declared_rejected = rejected;
    });
    Ok(())
}

/// Saves a block found on a declared job, the first on its
/// parent, in the JD journal and lists it, then wakes the node worker. A
/// journal that cannot save it stops the server, as for its own blocks.
fn save_declared(
    shared: &Shared,
    parent: &Hash,
    hash: Hash,
    block: &[u8],
    size_limit: u64,
    height: u32,
    worker: String,
) -> Result<(), String> {
    let Some(declared) = shared.declared.as_ref() else {
        return Ok(());
    };
    let first = declared
        .solved
        .lock()
        .map_err(|_| "block state unavailable")?
        .first(parent);
    if !first {
        return Ok(());
    }
    let saved = declared
        .journal
        .lock()
        .map_err(|_| "JD journal unavailable")?
        .enqueue_declared(block, size_limit);
    let Ok(saved) = saved else {
        if let Ok(mut fatal) = shared.fatal.lock() {
            *fatal = Some("cannot persist solved block; mining stopped");
        }
        shared.stop.store(true, Ordering::Relaxed);
        return Err("cannot persist solved block; mining stopped".into());
    };
    if saved {
        if let Ok(mut stats) = shared.stats.lock() {
            let mut display = hash;
            display.reverse();
            stats.recent_blocks.push_back(FoundBlock {
                height,
                hash: hex::encode(display),
                worker,
                found: Instant::now(),
                result: None,
            });
            while stats.recent_blocks.len() > RECENT_BLOCKS {
                stats.recent_blocks.pop_front();
            }
            if let Some(jd) = stats.jd_server.as_mut() {
                jd.blocks += 1;
            }
        }
    }
    update_declared_stats(shared)?;
    let _ = shared.wake.try_send(());
    Ok(())
}

fn update_journal_stats(shared: &Shared) -> Result<(), String> {
    let journal = shared
        .journal
        .lock()
        .map_err(|_| "block journal unavailable")?;
    let (pending, accepted, rejected) = journal.counts();
    let mut stats = shared
        .stats
        .lock()
        .map_err(|_| "mining statistics unavailable")?;
    stats.blocks_pending = pending;
    stats.blocks_accepted = accepted;
    stats.blocks_rejected = rejected;
    Ok(())
}

pub fn authority_public(secret: &[u8; 32]) -> Result<[u8; 32], String> {
    let key = SecretKey::from_slice(secret).map_err(|_| "invalid SV2 authority secret")?;
    Ok(Keypair::from_secret_key(&Secp256k1::new(), &key)
        .x_only_public_key()
        .0
        .serialize())
}

fn device_ended(shared: &Shared, id: u64, error: Option<&str>) {
    if let Ok(mut stats) = shared.stats.lock() {
        stats.connections = stats.connections.saturating_sub(1);
        // Closing sockets during the operator's shutdown is expected.
        let error = error.filter(|_| !shared.stop.load(Ordering::Relaxed));
        if error.is_some() {
            stats.connection_errors = stats.connection_errors.saturating_add(1);
        }
        stats.device_stats.close(id, false, error, Instant::now());
    }
}

/// The Job Declaration plan the uplink holds now.
/// The miner's own session's; the donation session's state
/// never gates it (see `donation_plan`).
fn current_plan(uplink: &UplinkHandle) -> Option<Arc<super::jd::plan::JdPlan>> {
    uplink.status.plan.read().ok().and_then(|plan| plan.clone())
}

/// The P2Pool donation session's plan, while the donation is
/// above 0% (`donating`).
fn donation_plan(uplink: &UplinkHandle, donating: bool) -> Option<Arc<super::jd::plan::JdPlan>> {
    if !donating {
        return None;
    }
    uplink.donation.as_ref()?.status.plan.read().ok()?.clone()
}

// The JD plan gates local jobs
// What: a Job Declaration client's local server publishes a template only
// while the uplink holds a plan: the template carries the plan (the pool's
// outputs, the nested extranonce) and goes to the uplink to declare. Without
// a plan nothing is published, so devices fall back to the pool's own jobs
// through the SV1 adapter. A plan change gives new jobs on the same
// template (its serial joins the token set's).
// Why: a custom job the pool has not accepted earns the miner nothing.
// Look here if: devices get no work while Job Declaration is active, or keep
// mining local jobs after a fallback.
/// What the node thread last offered under Job Declaration.
#[derive(Default)]
struct Offered {
    /// The plan serial jobs were last published with.
    plan: Option<u64>,
    donation_plan: Option<u64>,
    cohort: u32,
    issued: u32,
    /// The parent, bits and plan of the last template sent to the uplink,
    /// and when.
    last: Option<(Hash, u32, u64, Instant)>,
    /// The P2Pool preparation running, and the newest offer
    /// waiting for it (see `start_preparation`).
    preparing: Option<mpsc::Receiver<Prepared>>,
    /// The running preparation's template, plan and lease, so a worker that
    /// never reports (a failed spawn or a panic) fails like any other.
    in_flight: Option<(BchTemplate, u64, Instant)>,
    waiting: Option<Preparation>,
    /// The shortest coinbase length among the connected Stratum V1 devices
    /// when the preparation started that runs, or failed last.
    length: Option<u32>,
    /// Failed P2Pool preparations in a row, the parent and bits they failed
    /// on, when the next try is due, and until when devices wait for one to
    /// succeed (the first failed offer's lease).
    failures: u32,
    failed_on: Option<(Hash, u32)>,
    retry: Option<Instant>,
    hold: Option<Instant>,
    /// Each session's `stale-chain-tip` answers (see `stale_tips`).
    personal_stale: StaleTip,
    donation_stale: StaleTip,
}

/// One session's `stale-chain-tip` answers in a row on the current parent
/// and bits, and when its job is declared again.
#[derive(Default)]
struct StaleTip {
    /// The newest declaration this session's pool accepted.
    acknowledged: u64,
    failures: u32,
    on: Option<(Hash, u32)>,
    retry: Option<Instant>,
}

impl StaleTip {
    fn since(acknowledged: u64) -> Self {
        Self {
            acknowledged,
            ..Self::default()
        }
    }

    /// An acceptance ends this session's wait.
    fn observe(&mut self, acknowledged: u64) {
        if acknowledged > self.acknowledged {
            *self = Self::since(acknowledged);
        }
    }

    fn answered(&mut self, key: (Hash, u32), retry_from: Option<Instant>) {
        if self.on != Some(key) {
            self.failures = 0;
            self.on = Some(key);
        }
        self.failures = self.failures.saturating_add(1);
        self.retry = retry_from.map(|now| now + prepare_retry(self.failures));
    }
}

// Each session waits for its own stale answers
// What: a session whose pool answered `stale-chain-tip` has the job declared
// again after 0.25, 0.5, 0.5, 1, 2, then every 5 s. Only that session's own
// acceptance, a new session, a new parent or new bits start its wait over.
// Any newer offer replaces the retry. True when a pool gave that answer: the
// node is then asked for its tip at once.
// Why: both sessions declare every job. When the personal pool's acceptance
// reset the donation pool's wait, a lagging donation pool caused a new
// declaration every 0.25 s.
// Look here if: jobs are declared several times a second on one parent, or
// a stale answer waits for the 15-second refresh.
fn stale_tips(
    offered: &mut Offered,
    uplink: &UplinkHandle,
    template: Option<&BchTemplate>,
    now: Instant,
) -> bool {
    // The answers are taken before the acceptances are read, so that an
    // older acceptance cannot cancel the retry of a newer stale answer.
    let (personal, donation) = uplink.take_stale_tip();
    offered.personal_stale.observe(uplink.acknowledged());
    if let Some((_, acknowledged)) = uplink.donation_acknowledged() {
        offered.donation_stale.observe(acknowledged);
    }
    if let Some(template) = template {
        let key = (template.previous_hash, template.bits);
        // A job still being prepared is declared when it is ready.
        let idle = offered.preparing.is_none() && offered.waiting.is_none();
        let retry_from = idle.then_some(now);
        if personal {
            offered.personal_stale.answered(key, retry_from);
        }
        if donation {
            offered.donation_stale.answered(key, retry_from);
        }
    }
    personal || donation
}

impl Offered {
    /// Whether `template` on plan `plan` is skipped (see `offer`); if not,
    /// it is recorded as the last one offered.
    fn coalesce(&mut self, template: &BchTemplate, plan: u64, now: Instant) -> bool {
        let key = (template.previous_hash, template.bits, plan);
        if self.last.is_some_and(|(parent, bits, last_plan, at)| {
            (parent, bits, last_plan) == key && now.saturating_duration_since(at) < COALESCE
        }) {
            return true;
        }
        self.last = Some((key.0, key.1, key.2, now));
        false
    }
}

/// Under Job Declaration, templates on one parent and plan go to the
/// uplink at most once in this long.
const COALESCE: Duration = Duration::from_secs(5);

/// Publishes a refreshed template, or under Job Declaration offers it.
/// `donating`: the donation setting is above 0%.
fn offer(
    shared: &Shared,
    uplink: Option<&UplinkHandle>,
    offered: &mut Offered,
    generation: u64,
    serial: u64,
    mut template: BchTemplate,
    donating: bool,
) {
    let valid_until = Instant::now() + JOB_LEASE;
    let Some(uplink) = uplink else {
        publish(
            shared,
            Some(PublishedJob {
                generation,
                serial,
                template: Arc::new(template),
                valid_until,
            }),
        );
        return;
    };
    let plan = current_plan(uplink);
    let personal_serial = plan.as_ref().map(|plan| plan.serial);
    let donation = donation_plan(uplink, donating);
    let donation_serial = donation.as_ref().map(|plan| plan.serial);
    // Only a new personal session starts a new cohort; a
    // donation session that comes or goes leaves the miner's accepted work
    // alone (its donation jobs pause, see `donation_readiness`), and its
    // next declaration goes at once.
    if offered.plan != personal_serial {
        offered.last = None;
        offered.personal_stale = StaleTip::since(uplink.acknowledged());
        let Some(cohort) = offered.cohort.checked_add(1) else {
            publish(shared, None);
            return;
        };
        offered.cohort = cohort;
        offered.plan = personal_serial;
    }
    if offered.donation_plan != donation_serial {
        offered.last = None;
        offered.donation_plan = donation_serial;
        offered.donation_stale = StaleTip::since(
            uplink
                .donation_acknowledged()
                .map_or(0, |(_, newest)| newest),
        );
    }
    let Some(plan) = plan else {
        offered.waiting = None;
        offered.failures = 0;
        offered.failed_on = None;
        offered.retry = None;
        offered.hold = None;
        offered.personal_stale = StaleTip::since(uplink.acknowledged());
        offered.donation_stale = StaleTip::default();
        set_hold(shared, None);
        publish(shared, None);
        return;
    };
    let plan_serial = plan.serial;
    // Coalescing
    // What: under Job Declaration a template on the same parent and plan as
    // one offered less than 5 seconds ago is skipped; a new parent or plan
    // goes at once, and the next refresh catches up.
    // Why: each offer is a declaration and a custom job at the pool, which
    // limits a client to 30 declarations a minute; token changes and
    // refreshes must not spend them.
    // Look here if: a pool refuses declarations for their rate, or devices
    // keep a template's job for over 15 seconds.
    // New bits on the same parent (Chipnet's limit at the
    // minimum-difficulty point) go at once too, as a new parent does.
    if offered.coalesce(&template, plan_serial, Instant::now()) {
        return;
    }
    offered.personal_stale.retry = None;
    offered.donation_stale.retry = None;
    let donation_template = donation.map(|plan| {
        let mut own = template.clone();
        own.declare(plan);
        own
    });
    template.declare(plan);
    // P2Pool coinbases (and the pool's payout outputs, 0x5052)
    // are prepared off this thread (see
    // `start_preparation`); the offer ends when they are.
    if template.needs_preparation() {
        if offered.failed_on != Some((template.previous_hash, template.bits)) {
            offered.failures = 0;
            offered.failed_on = None;
        }
        offered.retry = None;
        offered.waiting = Some(Preparation {
            generation,
            plan: plan_serial,
            cohort: offered.cohort,
            valid_until,
            personal: template,
            donation: donation_template,
        });
        start_preparation(shared, uplink, offered);
        return;
    }
    if let Some(own) = donation_template {
        template.set_p2pool_donation(own);
    }
    let template = Arc::new(template);
    if uplink.publish(generation, template.clone()).is_err() {
        failed_offer(shared, offered, &template, plan_serial);
        return;
    }
    publish(
        shared,
        Some(PublishedJob {
            generation,
            serial: (plan_serial << 32) | (serial & 0xffff_ffff),
            template,
            valid_until,
        }),
    );
}

/// How long a published job may be issued to devices.
const JOB_LEASE: Duration = Duration::from_secs(30);

// P2Pool preparation off the node thread
// What: an offer under P2Pool's own templates hands its templates to a
// preparation thread, which asks the helper for the personal and donation
// coinbases at once (each request within its 2 s deadline) and wakes the
// node thread; the node thread finishes the offer (declaration id, uplink,
// publication) in `finish_preparations`. One preparation runs at a time; a
// newer offer waits for it, replacing an older waiting one, and a result
// on another parent than the one waiting is dropped. A personal preparation
// that fails is offered again after 0.25, 0.5, 0.5, 1, 2, then every 5 s (always
// 0.25 s when only a new token was missing), and devices wait for it connected for the first failed offer's lease; a donation
// preparation that fails publishes the miner's own job alone.
// Why: blocks found by devices waited behind the helper's HTTP calls on
// the node thread, a failed preparation was retried only at the next
// 15-second refresh, and a failing donation stopped the miner's own work.
// Look here if: blocks wait while the helper is slow, devices idle long
// after the helper recovers, or donation jobs stop while the personal ones
// go on.
/// An offer whose P2Pool coinbases are being prepared.
struct Preparation {
    generation: u64,
    /// The personal plan's serial and the cohort it was offered in.
    plan: u64,
    cohort: u32,
    valid_until: Instant,
    personal: BchTemplate,
    donation: Option<BchTemplate>,
}

/// A preparation and how each of its coinbases went.
struct Prepared {
    preparation: Preparation,
    personal: Result<(), String>,
    donation: Option<Result<(), String>>,
}

/// The waits before offering again after failed preparations in a row.
const PREPARE_RETRY: [Duration; 6] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
];

fn prepare_retry(failures: u32) -> Duration {
    PREPARE_RETRY[(failures.max(1) - 1).min(PREPARE_RETRY.len() as u32 - 1) as usize]
}

/// Asks the helper for both coinbases at once.
fn prepare(mut preparation: Preparation) -> Prepared {
    let Preparation {
        personal, donation, ..
    } = &mut preparation;
    let (personal, donation) = thread::scope(|scope| {
        let donation = donation
            .as_mut()
            .map(|own| scope.spawn(move || own.prepare_p2pool()));
        let personal = personal.prepare_p2pool();
        let donation = donation.map(|handle| {
            handle
                .join()
                .unwrap_or_else(|_| Err("P2Pool donation preparation failed".into()))
        });
        (personal, donation)
    });
    Prepared {
        preparation,
        personal,
        donation,
    }
}

/// Starts the waiting preparation when none is running.
fn start_preparation(shared: &Shared, uplink: &UplinkHandle, offered: &mut Offered) {
    if offered.preparing.is_some() {
        return;
    }
    let Some(preparation) = offered.waiting.take() else {
        return;
    };
    offered.length = shortest_length(uplink);
    let key = (
        preparation.personal.clone(),
        preparation.plan,
        preparation.valid_until,
    );
    let (send, receive) = mpsc::sync_channel(1);
    let wake = shared.wake.clone();
    let started = thread::Builder::new()
        .name("p2pool-prepare".into())
        .spawn(move || {
            let _ = send.send(prepare(preparation));
            let _ = wake.try_send(());
        });
    match started {
        Ok(_) => {
            offered.preparing = Some(receive);
            offered.in_flight = Some(key);
        }
        Err(_) => {
            if let Ok(mut summary) = uplink.status.summary.lock() {
                summary.state = "preparing";
                summary.last_error = Some("cannot start the P2Pool preparation".into());
            }
            let (incoming, plan, valid_until) = key;
            failed_preparation(shared, offered, &incoming, plan, valid_until);
        }
    }
}

/// The shortest coinbase length among the Stratum V1 devices that mine the
/// uplink's P2Pool jobs.
fn shortest_length(uplink: &UplinkHandle) -> Option<u32> {
    current_plan(uplink)?.p2pool.as_ref()?.devices.shortest()
}

// A device that reads less than the job has
// What: when a Stratum V1 device comes that cannot read the coinbase of the
// published P2Pool job, its own or the donation's, the current template is
// offered again at once, and its new tokens name the shorter length. That is
// once for each length a job was asked for with, so a node that ignores the
// option is not asked again and again: the job keeps the length of its token,
// and a preparation that fails keeps its own times.
// Why: the next offer is up to 15 seconds away, and until then the device
// would wait or mine for nothing (see `sv1::Reads`).
// Look here if: an older ASIC behind Job Declaration gets no job, or a pool
// refuses declarations for their rate.
/// Whether the published job is too long for a connected device and none that
/// it can read has been asked for.
fn too_long(shared: &Shared, uplink: &UplinkHandle, offered: &Offered) -> bool {
    let Some(shortest) = shortest_length(uplink) else {
        return false;
    };
    if offered.length.is_some_and(|length| length <= shortest) {
        return false;
    }
    let job = shared.job.read().ok().and_then(|job| job.clone());
    job.is_some_and(|job| {
        [Some(&job.template), job.template.p2pool_donation()]
            .into_iter()
            .flatten()
            .filter(|template| {
                template
                    .prepared_length()
                    .is_none_or(|named| named > shortest)
            })
            .filter_map(|template| template.prepared_coinbase())
            .any(|coinbase| coinbase.size() > shortest as usize)
    })
}

/// Finishes the preparation that is done and starts the waiting one; true
/// when a failed one is due to be offered again, or the published job is too
/// long for a new device (the caller offers the current template).
fn finish_preparations(
    shared: &Shared,
    uplink: &UplinkHandle,
    offered: &mut Offered,
    now: Instant,
) -> bool {
    if let Some(receive) = offered.preparing.as_ref() {
        match receive.try_recv() {
            Ok(prepared) => {
                offered.preparing = None;
                offered.in_flight = None;
                let superseded = offered.waiting.as_ref().is_some_and(|waiting| {
                    let done = &prepared.preparation.personal;
                    (waiting.personal.previous_hash, waiting.personal.bits)
                        != (done.previous_hash, done.bits)
                });
                if !superseded {
                    finish_offer(shared, uplink, offered, prepared);
                }
            }
            Err(mpsc::TryRecvError::Empty) => (),
            Err(mpsc::TryRecvError::Disconnected) => {
                offered.preparing = None;
                if let Some((incoming, plan, valid_until)) = offered.in_flight.take() {
                    failed_preparation(shared, offered, &incoming, plan, valid_until);
                } else {
                    offered.failures = offered.failures.saturating_add(1);
                    offered.retry = Some(now + prepare_retry(offered.failures));
                }
            }
        }
    }
    start_preparation(shared, uplink, offered);
    let due = offered.preparing.is_none()
        && offered.waiting.is_none()
        && ([
            offered.retry,
            offered.personal_stale.retry,
            offered.donation_stale.retry,
        ]
        .into_iter()
        .flatten()
        .any(|at| now >= at)
            || too_long(shared, uplink, offered));
    if due {
        offered.retry = None;
        offered.last = None; // A retry must not be coalesced.
    }
    due
}

/// The rest of `offer` once the coinbases are prepared.
fn finish_offer(shared: &Shared, uplink: &UplinkHandle, offered: &mut Offered, prepared: Prepared) {
    let Prepared {
        preparation,
        personal,
        donation,
    } = prepared;
    let Preparation {
        generation,
        plan,
        cohort,
        valid_until,
        personal: mut template,
        donation: own,
    } = preparation;
    // A new session since; its own offer follows.
    if cohort != offered.cohort || current_plan(uplink).map(|plan| plan.serial) != Some(plan) {
        return;
    }
    if let Err(error) = personal {
        // A missing token is no failure of the helper. The next try has to
        // come while the token on its way is still new, however many failures
        // came before.
        let failures = (error == crate::p2pool::jd::NO_TOKEN).then_some(offered.failures);
        if let Ok(mut summary) = uplink.status.summary.lock() {
            summary.state = "preparing";
            summary.last_error = Some(error);
        }
        failed_preparation(shared, offered, &template, plan, valid_until);
        if let Some(failures) = failures {
            offered.failures = failures;
            offered.retry = Some(Instant::now() + prepare_retry(1));
        }
        return;
    }
    let own = match (own, donation) {
        (Some(own), Some(Ok(()))) => Some(own),
        (Some(_), Some(Err(error))) => {
            if let Some(donation) = uplink.donation.as_ref() {
                if let Ok(mut summary) = donation.status.summary.lock() {
                    summary.last_error = Some(error);
                }
            }
            None
        }
        _ => None,
    };
    let Some(issued) = offered.issued.checked_add(1) else {
        publish(shared, None);
        return;
    };
    let declaration = u64::from(issued);
    template.set_declaration_id(declaration);
    let alone = Arc::new(template.clone());
    let paired = own.map(|mut own| {
        own.set_declaration_id(declaration);
        let mut paired = template;
        paired.set_p2pool_donation(own);
        Arc::new(paired)
    });
    // A donation queue that refuses the pair leaves the miner's own job to
    // go alone.
    let template = match paired.filter(|paired| uplink.publish(declaration, paired.clone()).is_ok())
    {
        Some(paired) => paired,
        None if uplink.publish(declaration, alone.clone()).is_ok() => alone,
        None => {
            failed_preparation(shared, offered, &alone, plan, valid_until);
            return;
        }
    };
    offered.issued = issued;
    offered.length = None;
    offered.failures = 0;
    offered.failed_on = None;
    offered.retry = None;
    offered.hold = None;
    set_hold(shared, None);
    publish(
        shared,
        Some(PublishedJob {
            generation,
            serial: (u64::from(cohort) << 32) | declaration,
            template,
            valid_until,
        }),
    );
}

/// A preparation (or its queueing) failed: `failed_offer`, then a retry
/// soon, and devices wait for it within the first failed offer's lease.
fn failed_preparation(
    shared: &Shared,
    offered: &mut Offered,
    incoming: &BchTemplate,
    plan: u64,
    valid_until: Instant,
) {
    failed_offer(shared, offered, incoming, plan);
    offered.failures = offered.failures.saturating_add(1);
    offered.failed_on = Some((incoming.previous_hash, incoming.bits));
    offered.retry = Some(Instant::now() + prepare_retry(offered.failures));
    let hold = *offered.hold.get_or_insert(valid_until);
    set_hold(shared, Some(hold));
}

/// Until when devices without work wait for P2Pool
/// preparations, connected (see `JobAvailability::update`).
fn set_hold(shared: &Shared, until: Option<Instant>) {
    if let Ok(mut hold) = shared.hold.lock() {
        *hold = until;
    }
}

/// A failed refresh cannot revoke still-fresh work on the same
/// parent and sessions. Its original lease and ACK checks remain authoritative.
fn failed_offer(shared: &Shared, offered: &mut Offered, incoming: &BchTemplate, plan: u64) {
    offered.last = None; // Not a declaration: its retry must not be coalesced.
    let keep = shared
        .job
        .read()
        .ok()
        .and_then(|job| job.clone())
        .is_some_and(|job| {
            job.template.previous_hash == incoming.previous_hash
                && job.template.bits == incoming.bits
                && job.serial >> 32
                    == if job.template.needs_preparation() {
                        u64::from(offered.cohort)
                    } else {
                        plan
                    }
                && Instant::now() < job.valid_until
        });
    if !keep {
        publish(shared, None);
    }
}

fn publish(shared: &Shared, job: Option<PublishedJob>) {
    // Devices on a fallback pool come back while this server
    // has work (see `sv1::Preferred`).
    if let Some(preferred) = shared.preferred.as_ref() {
        preferred.set(job.is_some(), Instant::now());
    }
    // The latest templates with other transactions, for
    // Full-Template declarations.
    if let (Some(job), Some(recent)) = (job.as_ref(), shared.recent.as_ref()) {
        if let Ok(mut recent) = recent.lock() {
            if recent
                .front()
                .is_none_or(|last| last.transaction_ids() != job.template.transaction_ids())
            {
                recent.push_front(job.template.clone());
                recent.truncate(RECENT_TEMPLATES);
            }
        }
    }
    let ready = job.is_some();
    let height = job.as_ref().map(|job| job.template.height);
    if let Ok(mut current) = shared.job.write() {
        *current = job;
    }
    if let Ok(mut stats) = shared.stats.lock() {
        stats.template_ready = ready;
        stats.height = height;
    }
}

// A brief template failure is not a failed device transport. Revoke all work
// immediately, reject submissions while unavailable, then cleanly activate a
// fresh job on the same channel. The grace is bounded; never extend a job's
// original freshness lease just to keep a connection alive.
/// The donation a session's jobs rotate to: the BCH donation,
/// or on an ASIC-exclusive token that token's share of the work.
#[derive(Clone, Copy, Debug)]
enum JobDonation {
    Bch(BchDonation),
    P2Pool(BchDonation),
    Token(crate::donation::TokenDonation),
}

/// Under Job Declaration, what the pools accepted so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Acknowledged {
    /// The newest declaration the miner's own session's pool accepted.
    personal: u64,
    /// P2Pool: the donation session's plan serial and newest accepted
    /// declaration, while it holds a plan.
    donation: Option<(u64, u64)>,
    /// P2Pool: until when a device without work waits for a failing
    /// preparation, connected (see `failed_preparation`).
    hold: Option<Instant>,
}

#[cfg(test)]
impl Acknowledged {
    fn personal(personal: u64) -> Self {
        Self {
            personal,
            ..Self::default()
        }
    }
}

// P2Pool donation work follows its own session
// What: a P2Pool job's donation job is mined only once the donation
// session accepted it. While that session still has to, donation work is
// done on the miner's own job and stays owed (it is repaid once accepted);
// while the donation is paused (0%, its session down, a session that
// replaced the one it was declared on, or its preparation failed) the job
// carries no donation, so nothing is owed for that time.
// Why: the miner's own work stopped whenever the donation session did, and
// a donation that is down must neither stop mining nor pile up a debt that
// would take more than the configured share once it is back.
// Look here if: donation jobs reach devices before their session accepted
// them, or the donation's share drifts after a donation outage.
/// Some(true) when `job`'s donation job may be mined, Some(false) while its
/// session has yet to accept it, None while the donation is paused. A
/// donation not accepted within `DONATION_ACK_WAIT` of the job (one the pool
/// refused while its session stays up) is paused too, so it owes nothing.
fn donation_readiness(
    job: &PublishedJob,
    acknowledged: Option<Acknowledged>,
    now: Instant,
) -> Option<bool> {
    let own = job.template.p2pool_donation()?;
    let (plan, accepted) = acknowledged?.donation?;
    if own.jd_plan()?.serial != plan {
        return None;
    }
    if accepted >= own.declaration_id(job.generation) {
        return Some(true);
    }
    let published = job.valid_until.checked_sub(JOB_LEASE)?;
    (now.saturating_duration_since(published) < DONATION_ACK_WAIT).then_some(false)
}

/// How long a P2Pool job's donation may wait for its session's acceptance
/// while the miner's own work counts as owed to it.
const DONATION_ACK_WAIT: Duration = Duration::from_secs(5);

struct JobAvailability {
    generation: Option<u64>,
    /// The token set's serial of the job issued last (and the
    /// plan's, under Job Declaration), and its parent (and
    /// bits).
    serial: Option<u64>,
    parent: Option<(Hash, u32)>,
    unavailable_since: Option<Instant>,
    /// The published job issued last, until it is revoked.
    held: Option<PublishedJob>,
    payout: Option<BchPayout>,
    next_id: u32,
    allocation: WorkAllocation,
}

impl JobAvailability {
    fn new(phase: u64) -> Self {
        Self {
            generation: None,
            serial: None,
            parent: None,
            unavailable_since: None,
            held: None,
            payout: None,
            next_id: 0,
            allocation: WorkAllocation::new(phase),
        }
    }

    /// `acknowledged`: under Job Declaration, the newest declarations whose
    /// custom jobs the pools accepted.
    fn update(
        &mut self,
        mining: &mut MiningSession,
        mut current: Option<PublishedJob>,
        now: Instant,
        donation: JobDonation,
        fee: Option<crate::donation::bch::PoolFee>,
        acknowledged: Option<Acknowledged>,
    ) -> Result<Vec<stratum_core::codec_sv2::SerializedFrame>, String> {
        let personal = acknowledged.map(|acknowledged| acknowledged.personal);
        let accepted = |job: &PublishedJob| {
            personal.is_some_and(|ack| ack >= job.template.declaration_id(job.generation))
        };
        if let Some(job) = current
            .as_ref()
            .filter(|job| job.template.is_p2pool() && !accepted(job))
        {
            // Keep already accepted same-parent work during preparation, but
            // never extend its original lease or use a replaced pool session.
            let held = self
                .held
                .as_ref()
                .filter(|held| {
                    (held.template.previous_hash, held.template.bits)
                        == (job.template.previous_hash, job.template.bits)
                        && held.serial >> 32 == job.serial >> 32
                        && now < held.valid_until
                })
                .cloned();
            match held {
                Some(held) => current = Some(held),
                // Waiting for the pool's acceptance
                // What: a device whose work the new job replaces (a new
                // block, or a new session) waits idle on its connection
                // until the pool accepts the job or the job's lease ends.
                // Why: devices were disconnected at every new block unless
                // the pool answered within the 3 s grace.
                // Look here if: devices reconnect at new blocks, or mine
                // a job its session has not accepted.
                None if now < job.valid_until => {
                    self.allocation.update(now, false);
                    self.revoke(mining);
                    self.unavailable_since = None;
                    return Ok(Vec::new());
                }
                None => current = None,
            }
        }
        if let Some(mut job) = current
            .filter(|job| now < job.valid_until && (!job.template.is_p2pool() || accepted(job)))
        {
            self.allocation.update(now, !mining.channels.is_empty());
            // A token's donation is all work (see
            // `WorkAllocation::token_donation_work`).
            let p2pool = matches!(donation, JobDonation::P2Pool(_));
            // A job that merge-mines a root of its own
            // (solo, or a public pool miner's; not under Job Declaration)
            // with a token without split support pays that token's donation,
            // and a public pool's fee, in work at the whole rate (see
            // `WorkAllocation::merge_token_donation_work` and
            // `merge_token_fee_work`). Split tokens take their coinbase share
            // from each win and only BCH's work share.
            let merged = matches!(donation, JobDonation::Bch(_))
                && job
                    .template
                    .tokens()
                    .is_some_and(|set| set.entries().iter().any(|entry| !entry.token.split))
                && job.template.jd_plan().is_none();
            let (donation, donation_work) = match donation {
                JobDonation::Bch(rate) => (rate, self.allocation.donation_work(rate)),
                // See `donation_readiness`.
                JobDonation::P2Pool(rate) => match donation_readiness(&job, acknowledged, now) {
                    Some(true) => (rate, self.allocation.pool_donation_work(rate)),
                    Some(false) => (rate, false),
                    None => (BchDonation::try_from(0)?, false),
                },
                JobDonation::Token(rate) => (
                    BchDonation::try_from(0)?,
                    self.allocation.token_donation_work(rate),
                ),
            };
            let payout = BchPayout {
                donation,
                donation_work,
                // A public pool's fee, after the donation.
                fee,
                fee_work: !donation_work
                    && fee.is_some_and(|fee| self.allocation.fee_work(donation, fee)),
                token_donation_work: merged
                    .then(|| donation_work || self.allocation.merge_token_donation_work(donation)),
                token_fee_work: None,
            };
            // The token's fee work, when its donation work does not take
            // the job.
            let token_fee_work = match (merged, fee) {
                (true, Some(fee)) => Some(
                    payout.fee_work
                        || (payout.token_donation_work != Some(true)
                            && self.allocation.merge_token_fee_work(donation, fee)),
                ),
                _ => None,
            };
            let payout = BchPayout {
                token_fee_work,
                ..payout
            };
            let published = job.clone();
            if donation_work && p2pool {
                job.template = job
                    .template
                    .p2pool_donation()
                    .cloned()
                    .ok_or("P2Pool donation job is not available")?;
            }
            self.unavailable_since = None;
            if self.generation == Some(job.generation)
                && self.serial == Some(job.serial)
                && self.payout == Some(payout)
            {
                return Ok(Vec::new());
            }
            // Same-parent gating (Job Declaration)
            // What: under Job Declaration a new template on the parent and
            // plan of the job devices have reaches them only once the pool
            // accepted its custom job; a new parent or plan goes at once.
            // Why: shares on a custom job the pool has not accepted wait in
            // the uplink and are lost if it refuses the job, while the job
            // devices have stays valid on its parent.
            // Look here if: devices keep one job on a parent while the pool
            // accepts newer ones, or shares wait in the uplink's cache.
            // New bits on the parent (Chipnet's limit at the
            // minimum-difficulty point) go at once too: the job devices have can no
            // longer make a block (see `BchTemplate::stale_bits`).
            if !job.template.is_p2pool()
                && personal.is_some_and(|acknowledged| {
                    self.generation.is_some()
                        && self.parent == Some((job.template.previous_hash, job.template.bits))
                        && self.serial.map(|serial| serial >> 32) == Some(job.serial >> 32)
                        && job.template.declaration_id(job.generation) > acknowledged
                })
            {
                return Ok(Vec::new());
            }
            // Policy rotations need unique search space even with the same
            // template generation. The provider still receives its original
            // generation, while the wire ID commits a distinct coinbase.
            self.next_id = self
                .next_id
                .checked_add(1)
                .ok_or("job identifiers exhausted")?;
            let parent = (job.template.previous_hash, job.template.bits);
            let frames =
                mining.set_job_with_payout(self.next_id, job.generation, job.template, payout)?;
            self.generation = Some(job.generation);
            self.serial = Some(job.serial);
            self.parent = Some(parent);
            self.payout = Some(payout);
            self.held = Some(published);
            return Ok(frames);
        }
        self.allocation.update(now, false);
        self.revoke(mining);
        // Under P2Pool's own templates a failing preparation
        // is retried within moments; devices wait for it connected, until
        // the first failed offer's lease ends.
        if acknowledged
            .and_then(|acknowledged| acknowledged.hold)
            .is_some_and(|until| now < until)
        {
            self.unavailable_since = None;
            return Ok(Vec::new());
        }
        let since = *self.unavailable_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= TEMPLATE_RECOVERY_GRACE {
            return Err("template source unavailable; reconnect when healthy".into());
        }
        Ok(Vec::new())
    }

    /// Revokes the job issued last, if any.
    fn revoke(&mut self, mining: &mut MiningSession) {
        if self.generation.take().is_some() {
            self.held = None;
            self.serial = None;
            mining.revoke_job();
        }
    }
}

impl JobAvailability {
    /// Vardiff runs only while a job is live. A new target reuses this
    /// session's job counter, so a re-issued job never repeats an ID.
    fn retarget(
        &mut self,
        mining: &mut MiningSession,
    ) -> Result<Vec<stratum_core::codec_sv2::SerializedFrame>, String> {
        if self.generation.is_none() {
            return Ok(Vec::new());
        }
        mining.retarget(&mut self.next_id)
    }
}

pub(super) fn template_reason(error: &str) -> &'static str {
    match error {
        crate::node::NODE_RPC_LOGIN_REFUSED => "node refused the RPC login",
        "node tip changed while fetching the template" => "tip changed during refresh",
        "node is on the wrong network" => "wrong network",
        "node is not fully synchronized" => "node not synchronized",
        "node omitted height" | "node omitted tip" | "node returned an invalid tip hash" => {
            "invalid node tip"
        }
        "invalid block template" => "invalid block template",
        "template generation exhausted" => "template generation exhausted",
        // Template providers' reasons, as they are.
        "template provider closed the connection" => "template provider closed the connection",
        "template provider broke the protocol" => "template provider broke the protocol",
        "template provider sent an invalid template" => {
            "template provider sent an invalid template"
        }
        "template provider's network is not confirmed" => {
            "template provider's network is not confirmed"
        }
        "template provider sent no transaction data in time" => {
            "template provider sent no transaction data in time"
        }
        "template too large for SV2" => "template too large for SV2",
        "template provider sent no template" => "template provider sent no template",
        "cannot reach the template provider" => "cannot reach the template provider",
        "template provider requires coinbase outputs (a Bitcoin template?)" => {
            "template provider requires coinbase outputs (a Bitcoin template?)"
        }
        _ => "node RPC unavailable",
    }
}

/// What a connection on the SV2 listener turned out to be.
enum Served {
    Device,
    JobDeclaration,
}

/// Whether `frame` sets up a Job Declaration session.
fn job_declaration_setup(frame: &mut stratum_core::codec_sv2::SerializedFrame) -> bool {
    let header = frame.header();
    header.msg_type() == stratum_core::common_messages_sv2::MESSAGE_TYPE_SETUP_CONNECTION
        && !header.channel_msg()
        && frame.payload().first()
            == Some(&(stratum_core::common_messages_sv2::Protocol::JobDeclarationProtocol as u8))
}

// JD sessions on the SV2 listener
// What: a connection whose first SetupConnection names Job Declaration is a
// client's JD session when this pool accepts miners' own templates: it
// leaves the device table (its row goes, and the rows it took over on its
// address come back) and is counted as a JD client. Tokens it allocated go
// when it closes. Without Job Declaration the mining session refuses it with
// unsupported-protocol, as before.
// Why: Job Declaration shares the pool's SV2 port and key (D17); the client
// pins one key for both its sessions.
// Look here if: a JD client shows up as a device, or its tokens outlive it.
fn serve_declarator(
    sender: &mut Sender,
    receiver: &mut Receiver,
    first: stratum_core::codec_sv2::SerializedFrame,
    declarator: &Declarator,
    peer: &str,
    shared: &Shared,
) -> Result<(), String> {
    let mut session = DeclaratorSession::new(declarator);
    session.set_peer(peer.to_owned());
    let result = (|| {
        let mut next = Some(first);
        let mut raised = false;
        while !shared.stop.load(Ordering::Relaxed) {
            let frame = match next.take() {
                Some(frame) => Some(frame),
                None => receiver.receive(Duration::from_millis(100))?,
            };
            let now = Instant::now();
            let mut responses = match frame {
                Some(mut frame) => {
                    // A declaration is checked against the
                    // pool's current template and its latest few.
                    let current = shared
                        .job
                        .read()
                        .map_err(|_| "template state unavailable")?
                        .as_ref()
                        .map(|job| job.template.clone());
                    let recent: Vec<Arc<BchTemplate>> = shared
                        .recent
                        .as_ref()
                        .and_then(|recent| recent.lock().ok().map(|r| r.iter().cloned().collect()))
                        .unwrap_or_default();
                    let context = Context {
                        current: current.as_ref(),
                        recent: &recent,
                    };
                    session.receive(&mut frame, declarator, &context, now)?
                }
                None => Default::default(),
            };
            let expired = session.expire(now)?;
            responses.frames.extend(expired.frames);
            responses.refused = expired.refused.or(responses.refused);
            // Requested Payout Outputs (0x5052): PayoutOutputsStale once
            // the pool's donation or fee changes (`DeclaratorSession::poll`).
            responses.frames.extend(session.poll(declarator)?.frames);
            // A session that declares templates or negotiates 0x4C54 may take
            // 16 MiB frames (`Limits::JD`).
            if (session.full_template() || session.large_templates()) && !raised {
                sender.set_limits(Limits::JD);
                receiver.set_limits(Limits::JD);
                raised = true;
            }
            if let Some(at) = responses.not_before {
                while Instant::now() < at && !shared.stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(100));
                }
            }
            for frame in responses.frames {
                sender.send(frame)?;
            }
            shared.jd_stats(|stats| {
                stats.tokens += responses.allocated;
                stats.declared += responses.declared;
                stats.missing_rounds += responses.missing_rounds;
                stats.validations += responses.validations;
                stats.pushed += responses.blocks.len() as u64 + responses.unmatched;
                stats.push_unmatched += responses.unmatched;
                if let Some(code) = responses.refused {
                    stats.refused += 1;
                    stats.last_refusal = Some(code);
                }
                stats.validator = stats.validator.map(|_| declarator.validator_kind());
            });
            for pushed in &responses.blocks {
                save_declared(
                    shared,
                    &pushed.parent,
                    pushed.hash,
                    &pushed.block,
                    pushed.size_limit,
                    pushed.height,
                    "Job Declaration".to_owned(),
                )?;
            }
            if responses.close {
                break;
            }
        }
        Ok(())
    })();
    session.close(declarator);
    result
}

fn serve_device(
    stream: TcpStream,
    public: [u8; 32],
    config: &ServerConfig,
    shared: &Shared,
    device: u64,
    served: &mut Served,
) -> Result<(), String> {
    let peer = stream
        .peer_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| "unknown".to_owned());
    let session = Session::accept(stream, &public, &config.authority_secret)?;
    let (mut sender, mut receiver) = session.split();
    let result = (|| {
        let mut mining = MiningSession::new(
            config.network,
            config.payout.clone(),
            rand::random(),
            config.share_target,
        )?;
        mining.set_peer(peer.clone());
        mining.set_public(config.public.clone());
        mining.set_host(config.host.map(crate::donation::host::HostFee::address));
        mining.set_declarator(config.declarator.clone());
        // A token that fixes its version slot (see
        // `MiningSession::set_fixed_version`).
        mining.set_fixed_version(config.header_work.as_ref().is_some_and(|work| {
            work.token().params.version == super::merge::safa::VersionRule::Fixed
        }));
        mining.set_lanes(config.uplink.as_ref().map(|_| shared.lanes.clone()));
        // A public pool's fee, or in solo a launcher's host fee.
        let fee = config
            .public
            .as_ref()
            .and_then(|public| public.fee)
            .or(config
                .host
                .map(crate::donation::host::HostFee::coinbase_fee));
        let phase = rand::random();
        #[cfg(test)]
        let phase = config.allocation_phase.unwrap_or(phase);
        let mut availability = JobAvailability::new(phase);
        let mut accepted = 0u64;
        let mut rejected = 0u64;
        let mut raised = false;
        while !shared.stop.load(Ordering::Relaxed) {
            let current_job = || {
                shared
                    .job
                    .read()
                    .map(|job| job.clone())
                    .map_err(|_| "template state unavailable")
            };
            // Under Job Declaration the custom job's coinbase
            // pays the donation, so no local job is donation work; on an
            // ASIC-exclusive token the donation is that token's share of work.
            // A public pool miner's own donation choice
            // sets this connection's rate (see `MiningSession::donation_choice`).
            // The connection's rate is
            // the higher of the pool's and the login's, less the miner's own
            // visible donation (see `MiningSession::public_donation`).
            let donation = |mining: &mut MiningSession| -> Result<JobDonation, String> {
                if let Some(rate) = config.token_donation {
                    return Ok(JobDonation::Token(rate));
                }
                if config.public.is_some() {
                    let server = *config
                        .donation
                        .read()
                        .map_err(|_| "donation setting unavailable".to_owned())?;
                    return Ok(JobDonation::Bch(mining.public_donation(server)));
                }
                if config
                    .uplink
                    .as_ref()
                    .is_some_and(|uplink| uplink.donation.is_some())
                {
                    return config
                        .donation
                        .read()
                        .map(|value| JobDonation::P2Pool(*value))
                        .map_err(|_| "donation setting unavailable".to_owned());
                }
                if config.uplink.is_some() {
                    return BchDonation::try_from(0).map(JobDonation::Bch);
                }
                config
                    .donation
                    .read()
                    .map(|value| JobDonation::Bch(*value))
                    .map_err(|_| "donation setting unavailable".to_owned())
            };
            let acknowledged = || {
                config.uplink.as_ref().map(|uplink| Acknowledged {
                    personal: uplink.acknowledged(),
                    donation: uplink.donation_acknowledged(),
                    hold: shared.hold.lock().ok().and_then(|hold| *hold),
                })
            };
            let job_donation = donation(&mut mining)?;
            for frame in availability.update(
                &mut mining,
                current_job()?,
                Instant::now(),
                job_donation,
                fee,
                acknowledged(),
            )? {
                sender.send(frame)?;
            }
            for frame in availability.retarget(&mut mining)? {
                sender.send(frame)?;
            }
            // The leaf log's lines (see `LeafLog`).
            if !mining.leaf_log.is_empty() {
                let lines = std::mem::take(&mut mining.leaf_log);
                if let Some(log) = shared.leaf_log.as_ref() {
                    log.add(lines);
                }
            }
            if let Some(mut frame) = receiver.receive(Duration::from_millis(100))? {
                // JD sessions on the SV2 listener (see
                // `serve_declarator`).
                if let Some(declarator) = config
                    .declarator
                    .as_deref()
                    .filter(|_| !mining.is_set_up() && job_declaration_setup(&mut frame))
                {
                    *served = Served::JobDeclaration;
                    if let Ok(mut stats) = shared.stats.lock() {
                        stats.connections = stats.connections.saturating_sub(1);
                        stats.device_stats.forget(device);
                        stats.jd_server.get_or_insert_with(Default::default).clients += 1;
                    }
                    return serve_declarator(
                        &mut sender,
                        &mut receiver,
                        frame,
                        declarator,
                        &peer,
                        shared,
                    );
                }
                // A node failure or tip change may have occurred while waiting
                // for a device frame; resample before validating that frame.
                let job_donation = donation(&mut mining)?;
                for update in availability.update(
                    &mut mining,
                    current_job()?,
                    Instant::now(),
                    job_donation,
                    fee,
                    acknowledged(),
                )? {
                    sender.send(update)?;
                }
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| "invalid system clock")?
                    .as_secs();
                let now = u32::try_from(now).map_err(|_| "system time exceeds header range")?;
                let responses = mining.receive(frame, now)?;
                if mining.large_templates() && !raised {
                    sender.set_limits(Limits::JD);
                    receiver.set_limits(Limits::JD);
                    raised = true;
                }
                // Validated BCH work repays the original job's quota.
                if config.token_donation.is_none() {
                    if let Some((target, payout)) = responses.accepted_work {
                        if config
                            .uplink
                            .as_ref()
                            .is_some_and(|uplink| uplink.donation.is_some())
                        {
                            availability.allocation.pool_accepted(
                                &target,
                                payout.donation,
                                payout.donation_work,
                            );
                        } else {
                            availability.allocation.accepted(&target, payout);
                        }
                        if config.uplink.is_none() {
                            if let Ok(mut stats) = shared.stats.lock() {
                                stats
                                    .work
                                    .add(&target, payout.donation_work, payout.fee_work);
                            }
                        }
                    }
                    // A donation
                    // channel's share is donation work in the work split,
                    // and repays no quota of the miner's own jobs.
                    if let Some(target) = mining.donation_share.take() {
                        if let Ok(mut stats) = shared.stats.lock() {
                            stats.work.add(&target, true, false);
                        }
                    }
                }
                // Shares for the pool, handed over without
                // waiting (see `jd::client::forward`).
                if let Some(uplink) = config.uplink.as_ref() {
                    for share in &responses.forward {
                        uplink.forward(share.clone());
                    }
                }
                // Header-token wins go to the token worker,
                // which checks and saves them on its own thread; a full
                // queue drops (and counts) a win instead of waiting.
                if let Some(work) = config.header_work.as_ref() {
                    for share in &responses.header_wins {
                        work.submit(super::merge::source::HeaderShare {
                            header: share.header,
                            script: share.coinbase.bytes.clone(),
                        });
                    }
                }
                // A custom job's outcome on the dashboard.
                if let Some(outcome) = responses.custom_job {
                    shared.jd_stats(|stats| match outcome {
                        Ok(()) => stats.custom_jobs += 1,
                        Err(code) => {
                            stats.refused += 1;
                            stats.last_refusal = Some(code);
                        }
                    });
                }
                // Persist the complete solved block before acknowledging it.
                // Storage failure stops the service rather than acknowledging
                // work which would disappear on a restart.
                for block in responses.blocks {
                    // A Coinbase-only custom job's block
                    // What: it is listed on the dashboard as submitted by
                    // the miner's node, never journaled, and does not mark
                    // its parent solved.
                    // Why: the pool never sees a custom job's transactions,
                    // so only the client's node can build and submit the
                    // block; the pool's own block on the same parent must
                    // still be saved in case the client's fails.
                    // Look here if: the server stops with "cannot persist
                    // solved block" while JD clients mine.
                    // A declared job's block (Full-Template) goes
                    // to the JD journal, then the pool's node.
                    if block.template.is_declared() {
                        let bytes = block.template.block(&block.coinbase, block.header)?;
                        let worker = shared
                            .stats
                            .lock()
                            .ok()
                            .and_then(|stats| stats.device_stats.label(device))
                            .unwrap_or_default();
                        save_declared(
                            shared,
                            &block.template.previous_hash,
                            block.hash,
                            &bytes,
                            block.template.size_limit,
                            block.template.height,
                            worker,
                        )?;
                        continue;
                    }
                    if block.template.is_header_only() {
                        if let Ok(mut stats) = shared.stats.lock() {
                            let mut hash = super::template::double_sha256(&block.header);
                            hash.reverse();
                            let worker = stats.device_stats.label(device).unwrap_or_default();
                            stats.recent_blocks.push_back(FoundBlock {
                                height: block.template.height,
                                hash: hex::encode(hash),
                                worker,
                                found: Instant::now(),
                                result: Some("submitted by the miner's node"),
                            });
                            while stats.recent_blocks.len() > RECENT_BLOCKS {
                                stats.recent_blocks.pop_front();
                            }
                            if let Some(jd) = stats.jd_server.as_mut() {
                                jd.blocks += 1;
                            }
                        }
                        continue;
                    }
                    // The share is still acknowledged and counted; only a
                    // repeat solution on an already solved parent is not saved.
                    let first = shared
                        .solved
                        .lock()
                        .map_err(|_| "block state unavailable")?
                        .first(&block.template.previous_hash);
                    if !first {
                        continue;
                    }
                    let saved = shared
                        .journal
                        .lock()
                        .map_err(|_| "block journal unavailable")?
                        .enqueue(&block);
                    if saved.is_err() {
                        if let Ok(mut fatal) = shared.fatal.lock() {
                            *fatal = Some("cannot persist solved block; mining stopped");
                        }
                        shared.stop.store(true, Ordering::Relaxed);
                        return Err("cannot persist solved block; mining stopped".into());
                    }
                    // The dashboard lists the blocks found.
                    if saved == Ok(true) {
                        if let Ok(mut stats) = shared.stats.lock() {
                            let mut hash = super::template::double_sha256(&block.header);
                            hash.reverse();
                            let worker = stats.device_stats.label(device).unwrap_or_default();
                            stats.recent_blocks.push_back(FoundBlock {
                                height: block.template.height,
                                hash: hex::encode(hash),
                                worker,
                                found: Instant::now(),
                                result: None,
                            });
                            while stats.recent_blocks.len() > RECENT_BLOCKS {
                                stats.recent_blocks.pop_front();
                            }
                        }
                    }
                    update_journal_stats(shared)?;
                    // A full wake slot already guarantees the worker wakes;
                    // it also scans pending disk work on its bounded timeout.
                    let _ = shared.wake.try_send(());
                }
                // What: a share's token wins go to the claim worker, each
                // token state once; a full queue drops the win (counted)
                // instead of waiting.
                // Why: the acknowledgement below must never wait on disk, and
                // a failing token journal must never stop BCH mining.
                // Look here if: shares are acknowledged late while tokens are
                // merge-mined, or the dropped count grows.
                if let (Some(hub), Some(claims)) = (config.tokens.as_ref(), shared.claims.as_ref())
                {
                    for win in responses.token_wins {
                        if !hub.first(&win) {
                            continue;
                        }
                        let worker = shared
                            .stats
                            .lock()
                            .ok()
                            .and_then(|stats| stats.device_stats.label(device))
                            .unwrap_or_default();
                        let sent = claims.try_send((win, worker)).is_ok();
                        if let Ok(mut stats) = shared.stats.lock() {
                            if sent {
                                stats.token_wins = stats.token_wins.saturating_add(1);
                            } else {
                                stats.token_wins_dropped =
                                    stats.token_wins_dropped.saturating_add(1);
                            }
                        }
                    }
                }
                let next_accepted = mining.accepted;
                let next_rejected = mining.rejected;
                if let Ok(mut stats) = shared.stats.lock() {
                    stats.shares_accepted = stats
                        .shares_accepted
                        .saturating_add(next_accepted.saturating_sub(accepted));
                    stats.shares_rejected = stats
                        .shares_rejected
                        .saturating_add(next_rejected.saturating_sub(rejected));
                    stats.device_stats.channels(device, mining.channels.len());
                    // Best shares, the device's and the pool's.
                    if let Some(difficulty) = mining.share_difficulty.take() {
                        if let Some(worker) = stats.device_stats.best_share(device, difficulty) {
                            if stats
                                .best_share
                                .as_ref()
                                .is_none_or(|(best, _)| difficulty > *best)
                            {
                                stats.best_share = Some((difficulty, worker));
                            }
                        }
                    }
                    // Named by its channel's user identity.
                    if let Some(identity) = mining.identity.take() {
                        stats.device_stats.set_worker(device, &identity);
                    }
                    // The miner's
                    // effective rate and own Pickaxe credit, on a public
                    // pool.
                    stats
                        .device_stats
                        .set_donation(device, mining.donation_terms());
                    // A job refused token merge
                    // mining (the own-root check) says so on the dashboard.
                    if let Some(reason) = mining.token_refusal.take() {
                        stats.tokens_refused = Some(reason);
                    }
                    // A share naming its worker (extension 0x0002) counts
                    // on that worker's row (`Devices::worker_share`).
                    if let Some(event) = responses.share_event {
                        match responses.worker.as_deref() {
                            Some(worker) => stats.device_stats.worker_share(
                                device,
                                worker,
                                event,
                                Instant::now(),
                            ),
                            None => stats
                                .device_stats
                                .share(device, event, false, Instant::now()),
                        }
                    }
                }
                accepted = next_accepted;
                rejected = next_rejected;
                // Publish validation counters before the peer can observe its
                // acknowledgement. The node worker may already have accepted
                // the block; delayed socket scheduling must not leave the
                // acknowledged share missing from the dashboard snapshot.
                for frame in responses.frames {
                    sender.send(frame)?;
                }
                if responses.close {
                    break;
                }
            }
        }
        Ok(())
    })();
    sender.close();
    receiver.close();
    result
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn only_the_first_solution_on_a_parent_is_saved() {
        let mut solved = SolvedParents::default();
        assert!(solved.first(&[1; 32]));
        assert!(!solved.first(&[1; 32]));
        assert!(solved.first(&[2; 32]));
        for parent in 3..=70u8 {
            assert!(solved.first(&[parent; 32]));
        }
        // Old parents age out, so the record stays small.
        assert_eq!(solved.0.len(), SolvedParents::RECENT);
        assert!(solved.first(&[1; 32]));
    }

    #[test]
    fn payout_rotation_issues_unique_jobs_without_changing_template_generation() {
        use super::super::channel::{Channel, ChannelKind};
        let start = Instant::now();
        let payout = super::super::template_tests::payout();
        let salt = rand::random();
        let mut mining =
            MiningSession::new(MiningNetwork::Chipnet, payout.clone(), salt, [255; 32]).unwrap();
        mining.insert_channel(
            Channel::new(
                1,
                ChannelKind::Standard,
                [255; 32],
                salt,
                MiningNetwork::Chipnet,
                &payout,
            )
            .unwrap(),
            [255; 32],
        );
        let job = PublishedJob {
            generation: 99,
            serial: 0,
            template: Arc::new(
                BchTemplate::from_rpc(&super::super::template_tests::rpc_template()).unwrap(),
            ),
            valid_until: start + Duration::from_secs(30),
        };
        let mut availability = JobAvailability::new(0);
        for (seconds, rate, expected_work, expected_id) in [
            (0, "1.5", true, 1),
            (3, "1.5", false, 2),
            (5, "2", false, 3),
        ] {
            availability
                .update(
                    &mut mining,
                    Some(job.clone()),
                    start + Duration::from_secs(seconds),
                    JobDonation::Bch(rate.parse().unwrap()),
                    None,
                    None,
                )
                .unwrap();
            let current = mining.channels[&1].job().unwrap();
            assert_eq!(current.id, expected_id);
            assert_eq!(current.generation, 99);
            assert_eq!(current.payout.donation_work, expected_work);
            assert_eq!(current.payout.donation, rate.parse().unwrap());
        }
        assert!(availability
            .update(
                &mut mining,
                Some(job.clone()),
                start + Duration::from_secs(6),
                JobDonation::Bch("2".parse().unwrap()),
                None,
                None,
            )
            .unwrap()
            .is_empty());

        // Accepted work changes the job even when the clock and tip stay fixed.
        let rate = "2".parse().unwrap();
        availability.allocation = WorkAllocation::new(0);
        for expected in [true, false] {
            let old = mining.channels[&1].job().unwrap();
            let old_id = old.id;
            availability.allocation.accepted(&old.target, old.payout);
            availability
                .update(
                    &mut mining,
                    Some(job.clone()),
                    start + Duration::from_secs(6),
                    JobDonation::Bch(rate),
                    None,
                    None,
                )
                .unwrap();
            let next = mining.channels[&1].job().unwrap();
            assert!(next.id > old_id);
            assert_eq!(next.generation, 99);
            assert_eq!(next.payout.donation_work, expected);
        }
    }

    // A token without split support donates in work
    // What: on a solo template with such a token, a job pays its donation
    // in BCH's donation window, then on its own (BCH pays the miner, the
    // leaves the donation) until the whole 1% of the cycle, then neither;
    // a split token's jobs take only BCH's work third, with the default's
    // reward share of each win in their split; a public pool's job takes no
    // token donation work.
    // Look here if: `token_donation_work` or `merge_token_donation_work`
    // changes.
    #[test]
    fn merge_mined_token_donation_work_follows_the_whole_setting() {
        use super::super::channel::{Channel, ChannelKind};
        use super::super::merge::{
            set::tests::{plain_test_set, test_set},
            split::Split,
        };
        let start = Instant::now();
        let payout = super::super::template_tests::payout();
        let scripts = super::super::payout::scripts(MiningNetwork::Chipnet, &payout, None).unwrap();
        let published = |set| {
            let mut template =
                BchTemplate::from_rpc(&super::super::template_tests::rpc_template()).unwrap();
            template.commit(Arc::new(set));
            PublishedJob {
                generation: 99,
                serial: 1,
                template: Arc::new(template),
                valid_until: start + Duration::from_secs(30),
            }
        };
        let job = published(plain_test_set());
        let session = || {
            let salt = rand::random();
            let mut mining =
                MiningSession::new(MiningNetwork::Chipnet, payout.clone(), salt, [255; 32])
                    .unwrap();
            mining.insert_channel(
                Channel::new(
                    1,
                    ChannelKind::Standard,
                    [255; 32],
                    salt,
                    MiningNetwork::Chipnet,
                    &payout,
                )
                .unwrap(),
                [255; 32],
            );
            mining
        };
        let mut mining = session();
        let mut availability = JobAvailability::new(0);
        // 1% of the 10-minute cycle is 6 s; BCH's third of it, 2 s.
        for (seconds, bch, token, leaf) in [
            (0, true, true, &scripts[1]),
            (5, false, true, &scripts[1]),
            (10, false, false, &scripts[0]),
        ] {
            availability
                .update(
                    &mut mining,
                    Some(job.clone()),
                    start + Duration::from_secs(seconds),
                    JobDonation::Bch(BchDonation::default()),
                    None,
                    None,
                )
                .unwrap();
            let current = mining.channels[&1].job().unwrap();
            assert_eq!(current.payout.donation_work, bch, "{seconds}");
            assert_eq!(current.payout.token_donation_work, Some(token), "{seconds}");
            let leaf_payout = current.aux.as_ref().unwrap().entries[0].leaf.payout_hash;
            assert_eq!(
                leaf_payout,
                super::super::template::double_sha256(leaf),
                "{seconds}"
            );
            let tx: stratum_core::bitcoin::Transaction =
                stratum_core::bitcoin::consensus::deserialize(&current.standard_coinbase.bytes)
                    .unwrap();
            let first_payout = if bch { &scripts[1] } else { &scripts[0] };
            assert_eq!(tx.output[1].script_pubkey.as_bytes(), &first_payout[..]);
        }
        // A split token: only BCH's donation work, the reward share otherwise.
        let split_job = published(test_set());
        let mut mining = session();
        let mut availability = JobAvailability::new(0);
        for (seconds, bch) in [(0, true), (5, false)] {
            availability
                .update(
                    &mut mining,
                    Some(split_job.clone()),
                    start + Duration::from_secs(seconds),
                    JobDonation::Bch(BchDonation::default()),
                    None,
                    None,
                )
                .unwrap();
            let current = mining.channels[&1].job().unwrap();
            assert_eq!(current.payout.donation_work, bch, "{seconds}");
            assert_eq!(current.payout.token_donation_work, None, "{seconds}");
            let entry = &current.aux.as_ref().unwrap().entries[0];
            let (payout, split) = if bch {
                (&scripts[1], Split::NONE)
            } else {
                (
                    &scripts[0],
                    Split::donation(BchDonation::default().reward_bps(), &scripts[1]).unwrap(),
                )
            };
            assert_eq!(
                entry.leaf.payout_hash,
                super::super::template::double_sha256(payout)
            );
            assert_eq!(entry.split, split, "{seconds}");
        }
        // A public pool's miner takes it too, at their own donation.
        let mut public = session();
        public.set_public(Some(super::super::payout::PublicPool {
            fee: None,
            address: payout.clone(),
        }));
        JobAvailability::new(0)
            .update(
                &mut public,
                Some(job.clone()),
                start,
                JobDonation::Bch(BchDonation::default()),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            public.channels[&1]
                .job()
                .unwrap()
                .payout
                .token_donation_work,
            Some(true)
        );
    }

    #[test]
    fn expired_template_is_revoked_and_repeated_failures_do_not_extend_grace() {
        let start = Instant::now();
        let mut mining = MiningSession::new(
            MiningNetwork::Chipnet,
            super::super::template_tests::payout(),
            rand::random(),
            [255; 32],
        )
        .unwrap();
        let job = PublishedJob {
            generation: 1,
            serial: 0,
            template: Arc::new(
                BchTemplate::from_rpc(&super::super::template_tests::rpc_template()).unwrap(),
            ),
            valid_until: start + Duration::from_secs(30),
        };
        let mut availability = JobAvailability::new(300_000_000_000);
        availability
            .update(
                &mut mining,
                Some(job.clone()),
                start,
                JobDonation::Bch(BchDonation::default()),
                None,
                None,
            )
            .unwrap();
        assert_eq!(availability.generation, Some(1));
        availability
            .update(
                &mut mining,
                Some(job.clone()),
                job.valid_until,
                JobDonation::Bch(BchDonation::default()),
                None,
                None,
            )
            .unwrap();
        assert_eq!(availability.generation, None);
        availability
            .update(
                &mut mining,
                None,
                job.valid_until + Duration::from_secs(2),
                JobDonation::Bch(BchDonation::default()),
                None,
                None,
            )
            .unwrap();
        assert!(availability
            .update(
                &mut mining,
                Some(job.clone()),
                job.valid_until + TEMPLATE_RECOVERY_GRACE,
                JobDonation::Bch(BchDonation::default()),
                None,
                None,
            )
            .is_err());
        assert_eq!(
            template_reason("private://user:secret@node/?key=secret"),
            "node RPC unavailable"
        );
        assert_eq!(
            template_reason("node tip changed while fetching the template"),
            "tip changed during refresh"
        );
    }

    // What: under Job Declaration a newer template on the same parent and
    // plan reaches the channel only once the pool accepted its generation's
    // custom job; a new parent goes at once, and without Job Declaration
    // nothing waits.
    // Look here if: the same-parent gating in JobAvailability changes.
    #[test]
    fn same_parent_publishes_wait_for_the_pool_and_new_parents_go_at_once() {
        use super::super::channel::{Channel, ChannelKind};
        let start = Instant::now();
        let payout = super::super::template_tests::payout();
        let session = || {
            let salt = rand::random();
            let mut mining =
                MiningSession::new(MiningNetwork::Chipnet, payout.clone(), salt, [255; 32])
                    .unwrap();
            mining.insert_channel(
                Channel::new(
                    1,
                    ChannelKind::Standard,
                    [255; 32],
                    salt,
                    MiningNetwork::Chipnet,
                    &payout,
                )
                .unwrap(),
                [255; 32],
            );
            mining
        };
        let template =
            Arc::new(BchTemplate::from_rpc(&super::super::template_tests::rpc_template()).unwrap());
        let mut next = super::super::template_tests::rpc_template();
        next["previousblockhash"] = serde_json::json!("cd".repeat(32));
        let moved = Arc::new(BchTemplate::from_rpc(&next).unwrap());
        let job = |generation: u64, template: &Arc<BchTemplate>| PublishedJob {
            generation,
            serial: 1 << 32,
            template: template.clone(),
            valid_until: start + Duration::from_secs(30),
        };
        let none = BchDonation::try_from(0).unwrap();
        let mut mining = session();
        let mut availability = JobAvailability::new(0);
        let offer = |availability: &mut JobAvailability,
                     mining: &mut MiningSession,
                     job: PublishedJob,
                     acknowledged: Option<u64>| {
            availability
                .update(
                    mining,
                    Some(job),
                    start,
                    JobDonation::Bch(none),
                    None,
                    acknowledged.map(Acknowledged::personal),
                )
                .unwrap();
            mining.channels[&1].job().unwrap().generation
        };
        assert_eq!(
            offer(&mut availability, &mut mining, job(1, &template), Some(0)),
            1,
            "the first job goes at once"
        );
        assert_eq!(
            offer(&mut availability, &mut mining, job(2, &template), Some(1)),
            1,
            "a newer template on the parent waits for the pool"
        );
        assert_eq!(
            offer(&mut availability, &mut mining, job(2, &template), Some(2)),
            2
        );
        assert_eq!(
            offer(&mut availability, &mut mining, job(3, &moved), Some(2)),
            3,
            "a new parent goes at once"
        );
        // New bits on the parent go at once too.
        next["bits"] = serde_json::json!("1d00ffff");
        next["target"] = serde_json::json!(format!("00000000ffff{}", "00".repeat(26)));
        let limit = Arc::new(BchTemplate::from_rpc(&next).unwrap());
        assert_eq!(
            offer(&mut availability, &mut mining, job(4, &limit), Some(3)),
            4,
            "new bits on the parent go at once"
        );
        let mut plain = session();
        let mut alone = JobAvailability::new(0);
        offer(&mut alone, &mut plain, job(1, &template), None);
        assert_eq!(offer(&mut alone, &mut plain, job(2, &template), None), 2);
    }

    // What: the node thread refreshes for Chipnet's minimum-difficulty point from the
    // parent's time plus 1201 s, once a second at most, for 15 seconds,
    // while the template is on normal bits; never for the limit's bits or a
    // template without the parent's time (mainnet), nor before the point.
    // Look here if: min_difficulty_due or BchTemplate::stale_from changes.
    #[test]
    fn the_minimum_difficulty_refresh_starts_at_the_twenty_minute_point() {
        let mut template =
            BchTemplate::from_rpc(&super::super::template_tests::rpc_template()).unwrap();
        let parent = 1_700_000_000u32;
        let second = Duration::from_secs(1);
        assert!(!min_difficulty_due(
            Some(&template),
            u64::from(parent) + 1201,
            second
        ));
        template.parent_time = Some(parent);
        assert_eq!(template.stale_from(), Some(parent + 1201));
        let due = |template: &BchTemplate, past: u64, since: Duration| {
            min_difficulty_due(Some(template), u64::from(parent) + 1201 + past, since)
        };
        assert!(!min_difficulty_due(
            Some(&template),
            u64::from(parent) + 1200,
            second
        ));
        assert!(due(&template, 0, second));
        assert!(due(&template, 14, Duration::from_secs(60)));
        assert!(!due(&template, 15, Duration::from_secs(60)), "15 s at most");
        assert!(
            !due(&template, 0, Duration::from_millis(999)),
            "once a second"
        );
        assert!(!min_difficulty_due(None, u64::from(parent) + 1201, second));
        let mut limit = template.clone();
        limit.bits = super::super::template::MIN_DIFFICULTY_BITS;
        assert_eq!(limit.stale_from(), None);
        assert!(!due(&limit, 0, second));
        template.parent_time = Some(u32::MAX - 1200);
        assert_eq!(template.stale_from(), None);
    }

    /// The node thread's part of P2Pool preparations, until the
    /// one running and the one waiting are done.
    fn settle(shared: &Shared, uplink: &UplinkHandle, offered: &mut Offered) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while offered.preparing.is_some() || offered.waiting.is_some() {
            assert!(
                !finish_preparations(shared, uplink, offered, Instant::now()),
                "no retry is due while a preparation runs"
            );
            assert!(Instant::now() < deadline, "the preparation must end");
            thread::sleep(Duration::from_millis(5));
        }
    }

    // What: under Job Declaration, a template on the parent, bits and plan
    // offered less than 5 s ago is skipped; new bits on the same parent go
    // at once, as a new parent or plan does.
    // Look here if: Offered::coalesce changes.
    #[test]
    fn failed_p2pool_prepare_keeps_the_original_lease_but_revokes_changed_or_expired_work() {
        use super::super::jd::{
            client::{JdClientSummary, JdStatus},
            plan::{JdPlan, PoolTarget},
            token::PoolRates,
        };
        let dir = super::super::journal::TestDirectory::new();
        let plan = Arc::new(JdPlan {
            serial: 1,
            upstream_prefix: vec![0; 4],
            pad: Vec::new(),
            compact: false,
            scripts: vec![vec![0x51]],
            rates: PoolRates {
                donation_bps: 0,
                fee_bps: 0,
                donation_output: None,
                fee_output: None,
            },
            pool_target: PoolTarget::new([0xff; 32]),
            p2pool: Some(Arc::new(crate::p2pool::jd::Plan {
                api: "http://127.0.0.1:1/jd_prepare".into(),
                payout: String::new(),
                share_owner: String::new(),
                operator_name: String::new(),
                tokens: Mutex::new(VecDeque::new()),
                consumed: std::sync::atomic::AtomicUsize::new(0),
                devices: Default::default(),
            })),
            payouts: None,
            full_template: true,
        });
        let (events, _receive) = mpsc::sync_channel(1);
        let status = Arc::new(JdStatus {
            plan: RwLock::new(Some(plan.clone())),
            summary: Mutex::new(JdClientSummary::default()),
            acknowledged: std::sync::atomic::AtomicU64::new(1),
            stale_tip: AtomicBool::new(false),
            wake: Mutex::new(None),
        });
        let uplink = UplinkHandle {
            events,
            status,
            donation: None,
        };
        let shared = Shared {
            job: RwLock::new(None),
            stats: Arc::default(),
            wake: mpsc::sync_channel(1).0,
            journal: Mutex::new(
                Journal::open_declared(&dir.0.join("blocks.json"), MiningNetwork::Chipnet).unwrap(),
            ),
            fatal: Mutex::new(None),
            stop: Arc::default(),
            solved: Mutex::default(),
            claims: None,
            leaf_log: None,
            relay: None,
            lanes: Arc::default(),
            declared: None,
            recent: None,
            preferred: None,
            hold: Mutex::new(None),
        };
        let mut template =
            BchTemplate::from_rpc(&super::super::template_tests::rpc_template()).unwrap();
        template.declare(plan.clone());
        template.set_declaration_id(1);
        for case in 0..5 {
            let until = if case == 3 {
                Instant::now() - Duration::from_secs(1)
            } else {
                Instant::now() + Duration::from_secs(30)
            };
            let previous = PublishedJob {
                generation: 1,
                serial: (1u64 << 32) | 1,
                template: Arc::new(template.clone()),
                valid_until: until,
            };
            *shared.job.write().unwrap() = Some(previous.clone());
            let mut offered = Offered {
                plan: Some(1),
                cohort: 1,
                issued: 1,
                ..Default::default()
            };
            let mut next = template.clone();
            if case == 1 {
                next.previous_hash[0] ^= 1;
            }
            if case == 2 {
                next.bits ^= 1;
            }
            if case == 4 {
                offered.cohort = 2;
            }
            offer(&shared, Some(&uplink), &mut offered, 2, 2, next, true);
            settle(&shared, &uplink, &mut offered);
            let failed = Instant::now();
            assert!(
                offered
                    .retry
                    .is_some_and(|at| at <= failed + Duration::from_secs(1)),
                "a failed preparation is retried within a second"
            );
            assert!(shared.hold.lock().unwrap().is_some());
            let current = shared.job.read().unwrap();
            if case == 0 {
                let retained = current
                    .as_ref()
                    .expect("accepted same-parent work must remain");
                assert_eq!(retained.serial, previous.serial);
                assert_eq!(
                    retained.valid_until, until,
                    "a failed refresh cannot extend its lease"
                );
                assert!(Arc::ptr_eq(&retained.template, &previous.template));
            } else {
                assert!(current.is_none(), "case {case} must revoke unsafe work");
            }
            assert!(
                offered.last.is_none(),
                "failed preparation must not coalesce the retry"
            );
        }
    }

    #[test]
    fn full_personal_or_donation_queues_do_not_drop_fresh_accepted_work() {
        use super::super::jd::{
            client::{JdClientSummary, JdStatus},
            plan::{JdPlan, PoolTarget},
            token::PoolRates,
        };
        for donation_full in [false, true] {
            let dir = super::super::journal::TestDirectory::new();
            let plan = Arc::new(JdPlan {
                serial: 1,
                upstream_prefix: vec![0; 4],
                pad: Vec::new(),
                compact: false,
                scripts: vec![vec![0x51]],
                rates: PoolRates {
                    donation_bps: 0,
                    fee_bps: 0,
                    donation_output: None,
                    fee_output: None,
                },
                pool_target: PoolTarget::new([0xff; 32]),
                p2pool: None,
                payouts: None,
                full_template: true,
            });
            let mut template =
                BchTemplate::from_rpc(&super::super::template_tests::rpc_template()).unwrap();
            template.declare(plan.clone());
            let template = Arc::new(template);
            let status = || {
                Arc::new(JdStatus {
                    plan: RwLock::new(Some(plan.clone())),
                    summary: Mutex::new(JdClientSummary::default()),
                    acknowledged: std::sync::atomic::AtomicU64::new(1),
                    stale_tip: AtomicBool::new(false),
                    wake: Mutex::new(None),
                })
            };
            let (events, _receive) = mpsc::sync_channel(1);
            let (donation_events, _donation_receive) = mpsc::sync_channel(1);
            let donation = Some(Arc::new(UplinkHandle {
                events: donation_events.clone(),
                status: status(),
                donation: None,
            }));
            let uplink = UplinkHandle {
                events,
                status: status(),
                donation,
            };
            let queued = super::super::jd::ForwardShare {
                donation: donation_full,
                serial: 0,
                version: 2,
                ntime: 1,
                nonce: 2,
                extranonce: vec![0; 8],
                hash: [0; 32],
                block: false,
            };
            if donation_full {
                uplink.donation.as_ref().unwrap().forward(queued);
            } else {
                uplink.forward(queued);
            }
            let until = Instant::now() + Duration::from_secs(30);
            let shared = Shared {
                job: RwLock::new(Some(PublishedJob {
                    generation: 1,
                    serial: (1u64 << 32) | 1,
                    template: template.clone(),
                    valid_until: until,
                })),
                stats: Arc::default(),
                wake: mpsc::sync_channel(1).0,
                journal: Mutex::new(
                    Journal::open_declared(&dir.0.join("blocks.json"), MiningNetwork::Chipnet)
                        .unwrap(),
                ),
                fatal: Mutex::new(None),
                stop: Arc::default(),
                solved: Mutex::default(),
                claims: None,
                leaf_log: None,
                relay: None,
                lanes: Arc::default(),
                declared: None,
                recent: None,
                preferred: None,
                hold: Mutex::new(None),
            };
            let mut offered = Offered {
                plan: Some(1),
                donation_plan: Some(1),
                cohort: 1,
                issued: 1,
                ..Default::default()
            };
            offer(
                &shared,
                Some(&uplink),
                &mut offered,
                2,
                2,
                (*template).clone(),
                true,
            );
            let current = shared.job.read().unwrap();
            let current = current
                .as_ref()
                .expect("backpressure must not erase the accepted job");
            assert_eq!(current.generation, 1);
            assert_eq!(current.valid_until, until);
            assert!(offered.last.is_none());
        }
    }

    #[test]
    fn offers_coalesce_by_parent_bits_and_plan() {
        let template =
            BchTemplate::from_rpc(&super::super::template_tests::rpc_template()).unwrap();
        let mut limit = template.clone();
        limit.bits = super::super::template::MIN_DIFFICULTY_BITS;
        let start = Instant::now();
        let mut offered = Offered::default();
        assert!(!offered.coalesce(&template, 1, start));
        assert!(offered.coalesce(&template, 1, start + Duration::from_secs(4)));
        assert!(!offered.coalesce(&limit, 1, start + Duration::from_secs(4)));
        assert!(offered.coalesce(&limit, 1, start + Duration::from_secs(5)));
        assert!(!offered.coalesce(&limit, 2, start + Duration::from_secs(5)));
        assert!(!offered.coalesce(&limit, 2, start + Duration::from_secs(10)));
    }

    #[test]
    fn pending_retry_backoff_is_bounded_and_does_not_block_new_work() {
        let mut schedule = RetrySchedule::default();
        let mut now = Instant::now();
        let hashes = vec!["old".to_owned(), "new".to_owned()];
        assert_eq!(schedule.next(&hashes, now).as_deref(), Some("old"));
        for expected in [1, 2, 4, 8, 16, 30, 30] {
            schedule.defer("old", now);
            assert_eq!(schedule.next(&hashes, now).as_deref(), Some("new"));
            assert_eq!(
                schedule.0["old"].1.duration_since(now),
                Duration::from_secs(expected)
            );
            now += Duration::from_secs(expected);
            assert_eq!(schedule.next(&hashes, now).as_deref(), Some("old"));
        }
        schedule.next(&["new".to_owned()], now);
        assert!(!schedule.is_retry("old"));
    }
}

// P2Pool own templates: preparation, retries, the donation
// session and acknowledgement waits.
#[cfg(test)]
mod p2pool_tests {
    use super::super::{
        channel::{Channel, ChannelKind, Job},
        jd::{
            client::{JdStatus, UplinkEvent},
            plan::{JdPlan, PoolTarget},
            token::PoolRates,
        },
        journal::TestDirectory,
        template_tests::{payout, rpc_template},
    };
    use super::*;
    use crate::p2pool::jd::{
        fake::{serve, Answer},
        PREPARE_DEADLINE,
    };

    /// A P2Pool plan whose helper is at `url`, for `owner`.
    fn p2pool_plan(serial: u64, url: &str, owner: &str, tokens: usize) -> Arc<JdPlan> {
        Arc::new(JdPlan {
            serial,
            upstream_prefix: vec![0; 4],
            pad: Vec::new(),
            compact: true,
            scripts: vec![vec![0x51]],
            rates: PoolRates {
                donation_bps: 0,
                fee_bps: 0,
                donation_output: None,
                fee_output: None,
            },
            pool_target: PoolTarget::new([0xff; 32]),
            p2pool: Some(Arc::new(crate::p2pool::jd::fake::plan(url, owner, tokens))),
            payouts: None,
            full_template: true,
        })
    }

    /// A session holding `plan`, without a donation session; its queue.
    fn handle(plan: Option<Arc<JdPlan>>) -> (UplinkHandle, mpsc::Receiver<UplinkEvent>) {
        let (events, receive) = mpsc::sync_channel(16);
        let handle = UplinkHandle {
            events,
            status: Arc::new(JdStatus {
                plan: RwLock::new(plan),
                summary: Mutex::default(),
                acknowledged: AtomicU64::new(0),
                stale_tip: AtomicBool::new(false),
                wake: Mutex::new(None),
            }),
            donation: None,
        };
        (handle, receive)
    }

    fn shared(dir: &TestDirectory) -> (Shared, mpsc::Receiver<()>) {
        let (wake, woken) = mpsc::sync_channel(1);
        let shared = Shared {
            job: RwLock::new(None),
            stats: Arc::default(),
            wake,
            journal: Mutex::new(
                Journal::open_declared(&dir.0.join("blocks.json"), MiningNetwork::Chipnet).unwrap(),
            ),
            fatal: Mutex::new(None),
            stop: Arc::default(),
            solved: Mutex::default(),
            claims: None,
            leaf_log: None,
            relay: None,
            lanes: Arc::default(),
            declared: None,
            recent: None,
            preferred: None,
            hold: Mutex::new(None),
        };
        (shared, woken)
    }

    /// The node thread's part of preparations, until none runs or waits.
    fn settle(shared: &Shared, uplink: &UplinkHandle, offered: &mut Offered) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while offered.preparing.is_some() || offered.waiting.is_some() {
            finish_preparations(shared, uplink, offered, Instant::now());
            assert!(Instant::now() < deadline, "the preparation must end");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// A published P2Pool job on parent `[parent; 32]`, prepared through the
    /// fake helper, with its donation job when `donation` is given.
    fn p2pool_job(
        plan: &Arc<JdPlan>,
        donation: Option<&Arc<JdPlan>>,
        parent: u8,
        declaration: u64,
        valid_until: Instant,
    ) -> PublishedJob {
        let mut template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        template.previous_hash = [parent; 32];
        let own = donation.map(|plan| {
            let mut own = template.clone();
            own.declare(plan.clone());
            own.prepare_p2pool().unwrap();
            own.set_declaration_id(declaration);
            own
        });
        template.declare(plan.clone());
        template.prepare_p2pool().unwrap();
        template.set_declaration_id(declaration);
        if let Some(own) = own {
            template.set_p2pool_donation(own);
        }
        PublishedJob {
            generation: declaration,
            serial: (1 << 32) | declaration,
            template: Arc::new(template),
            valid_until,
        }
    }

    /// A device on one standard channel in the compact P2Pool layout.
    struct Device {
        availability: JobAvailability,
        mining: MiningSession,
    }

    impl Device {
        fn new() -> Self {
            let salt = rand::random();
            let mut mining =
                MiningSession::new(MiningNetwork::Chipnet, payout(), salt, [255; 32]).unwrap();
            let mut channel = Channel::new(
                1,
                ChannelKind::Standard,
                [255; 32],
                salt,
                MiningNetwork::Chipnet,
                &payout(),
            )
            .unwrap();
            channel.set_lane(7, true);
            mining.insert_channel(channel, [255; 32]);
            Self {
                availability: JobAvailability::new(0),
                mining,
            }
        }

        fn update(
            &mut self,
            job: Option<&PublishedJob>,
            now: Instant,
            rate: u16,
            acknowledged: Acknowledged,
        ) -> Result<usize, String> {
            self.availability
                .update(
                    &mut self.mining,
                    job.cloned(),
                    now,
                    JobDonation::P2Pool(BchDonation::try_from(rate)?),
                    None,
                    Some(acknowledged),
                )
                .map(|frames| frames.len())
        }

        fn job(&self) -> Option<&Job> {
            self.mining.channels[&1].job()
        }
    }

    // What: an offer under P2Pool's own templates returns at once while the
    // helper hangs; the preparation ends at its deadline on its own thread
    // and wakes the node thread, which counts it as a failure to retry.
    // Look here if: offer, start_preparation or PREPARE_DEADLINE changes.
    #[test]
    fn a_hung_helper_never_holds_the_node_thread() {
        let dir = TestDirectory::new();
        let (url, requests) = serve(vec![Answer::Hang]);
        let (uplink, _events) = handle(Some(p2pool_plan(1, &url, "owner", 4)));
        let (shared, woken) = shared(&dir);
        let mut offered = Offered::default();
        let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        let start = Instant::now();
        offer(&shared, Some(&uplink), &mut offered, 1, 0, template, true);
        let returned = start.elapsed();
        assert!(returned < Duration::from_millis(500), "{returned:?}");
        assert!(offered.preparing.is_some());
        woken
            .recv_timeout(PREPARE_DEADLINE + Duration::from_secs(2))
            .expect("the preparation wakes the node thread");
        let took = start.elapsed();
        assert!(took < PREPARE_DEADLINE + Duration::from_secs(1), "{took:?}");
        assert!(!finish_preparations(
            &shared,
            &uplink,
            &mut offered,
            Instant::now()
        ));
        assert!(offered.preparing.is_none());
        assert_eq!(offered.failures, 1);
        assert!(offered.retry.is_some());
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert!(shared.job.read().unwrap().is_none());
    }

    // What: a preparation the helper refuses is offered again within a
    // second, as the node thread does, and that one is published and
    // queued for the pool; the waits are 0.25, 0.5, 0.5, 1, 2, then 5 s.
    // Look here if: finish_preparations or PREPARE_RETRY changes.
    #[test]
    fn a_failed_preparation_is_offered_again_within_a_second() {
        let dir = TestDirectory::new();
        let (url, requests) = serve(vec![Answer::Refuse, Answer::Valid]);
        let (uplink, events) = handle(Some(p2pool_plan(1, &url, "owner", 4)));
        let (shared, _woken) = shared(&dir);
        let mut offered = Offered::default();
        let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        offer(
            &shared,
            Some(&uplink),
            &mut offered,
            1,
            0,
            template.clone(),
            true,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while shared.job.read().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the retry must be published");
            if finish_preparations(&shared, &uplink, &mut offered, Instant::now()) {
                offer(
                    &shared,
                    Some(&uplink),
                    &mut offered,
                    1,
                    0,
                    template.clone(),
                    true,
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let gap = requests[1].0 - requests[0].0;
        assert!(
            gap >= Duration::from_millis(200) && gap < Duration::from_secs(1),
            "{gap:?}"
        );
        let job = shared.job.read().unwrap().clone().unwrap();
        assert!(job.template.is_p2pool());
        assert_eq!(job.template.declaration_id(job.generation), 1);
        assert_eq!(job.serial, (1 << 32) | 1);
        assert_eq!(offered.failures, 0);
        assert!(shared.hold.lock().unwrap().is_none());
        match events.try_recv().unwrap() {
            UplinkEvent::Published { serial, .. } => assert_eq!(serial, 1),
            UplinkEvent::Share(_) => panic!("expected the declaration"),
        }
        let waits: Vec<Duration> = (1..=7).map(prepare_retry).collect();
        assert_eq!(
            waits,
            [250, 500, 500, 1000, 2000, 5000, 5000].map(Duration::from_millis)
        );
    }

    /// A token that the session asked for with `length`, new for an hour.
    fn token(length: Option<u32>) -> crate::p2pool::jd::Token {
        crate::p2pool::jd::Token {
            came: Instant::now() + Duration::from_secs(3_600),
            length,
            bytes: vec![1; 76],
        }
    }

    /// A session at a helper that gives `answers`, and its offers.
    struct Offers {
        _dir: TestDirectory,
        _events: mpsc::Receiver<UplinkEvent>,
        _woken: mpsc::Receiver<()>,
        plan: Arc<JdPlan>,
        requests: crate::p2pool::jd::fake::Requests,
        uplink: UplinkHandle,
        shared: Shared,
        offered: Offered,
    }

    impl Offers {
        fn new(answers: Vec<Answer>) -> Self {
            let dir = TestDirectory::new();
            let (url, requests) = serve(answers);
            let plan = p2pool_plan(1, &url, "owner", 0);
            let (uplink, _events) = handle(Some(plan.clone()));
            let (shared, _woken) = shared(&dir);
            Self {
                _dir: dir,
                _events,
                _woken,
                plan,
                requests,
                uplink,
                shared,
                offered: Offered::default(),
            }
        }

        fn p2pool(&self) -> &crate::p2pool::jd::Plan {
            self.plan.p2pool.as_ref().unwrap()
        }

        fn connect(&self, bytes: u32) -> super::super::coinbase_limit::Device {
            self.p2pool().devices.connect(bytes)
        }

        /// The session brings a token that it asked for with `length`.
        fn token(&self, length: Option<u32>) {
            let mut tokens = self.p2pool().tokens.lock().unwrap();
            tokens.push_back(token(length));
        }

        fn start(&mut self) {
            let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
            let Self {
                shared,
                uplink,
                offered,
                ..
            } = self;
            offer(shared, Some(uplink), offered, 1, 0, template, true);
            assert!(offered.preparing.is_some());
        }

        /// The requests the helper has had once the offer that runs is done.
        fn done(&mut self) -> usize {
            settle(&self.shared, &self.uplink, &mut self.offered);
            self.requests.lock().unwrap().len()
        }

        /// An offer with a token asked for with `length`.
        fn offer(&mut self, length: Option<u32>) -> usize {
            self.token(length);
            self.start();
            self.done()
        }

        fn due_at(&mut self, now: Instant) -> bool {
            finish_preparations(&self.shared, &self.uplink, &mut self.offered, now)
        }

        fn due(&mut self) -> bool {
            self.due_at(Instant::now())
        }

        /// The length of the published job's coinbase.
        fn size(&self) -> u32 {
            let job = self.shared.job.read().unwrap().clone().unwrap();
            job.template.prepared_coinbase().unwrap().size() as u32
        }
    }

    // What: the current template is offered again when a device comes that
    // reads one byte less than the published coinbase, and not when it reads
    // all of it. Each length does so once, also at a node whose coinbase
    // stays as long as it was.
    // Look here if: `too_long` or `start_preparation` changes.
    #[test]
    fn a_device_that_reads_less_than_the_job_gets_a_new_offer_once() {
        let mut offers = Offers::new(vec![Answer::Valid]);
        assert_eq!(offers.offer(None), 1);
        assert!(!offers.due(), "no device");
        let size = offers.size();
        let _reads_it = offers.connect(size);
        assert!(!offers.due(), "it reads all of the job");
        let less = offers.connect(size - 1);
        assert!(offers.due());
        assert_eq!(offers.offer(Some(size - 1)), 2);
        assert!(!offers.due(), "asked for it already");
        let still_less = offers.connect(size - 2);
        assert!(offers.due());
        assert_eq!(offers.offer(Some(size - 2)), 3);
        // The next offer without them is for the longer length again.
        drop((less, still_less));
        assert!(!offers.due());
        offers.offered.last = None;
        assert_eq!(offers.offer(Some(size)), 4);
        let _again = offers.connect(size - 1);
        assert!(offers.due());
        // A preparation that has its token does not name the length of a
        // device that comes now.
        offers.token(Some(size - 1));
        offers.start();
        while !offers.p2pool().tokens.lock().unwrap().is_empty() {
            thread::sleep(Duration::from_millis(1));
        }
        let _meanwhile = offers.connect(size - 2);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !offers.due() {
            assert!(Instant::now() < deadline, "the device waits for its job");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(offers.done(), 5);
    }

    // What: a device leaves after a preparation started and before its token
    // is asked for, so the job is for a longer length. The template is
    // offered again when that device, or one that reads a little more, comes.
    // Why: the length noted at the start hid it until the next regular offer.
    // Look here if: an ASIC that reconnects waits up to 15 seconds for a job.
    #[test]
    fn a_device_that_comes_back_to_a_job_for_a_longer_length_gets_a_new_offer() {
        for more in [None, Some(u32::MAX)] {
            let mut offers = Offers::new(vec![Answer::Valid]);
            offers.offer(None);
            let size = offers.size();
            let device = offers.connect(size - 2);
            offers.offered.last = None;
            let plan = offers.plan.clone();
            let mut tokens = plan.p2pool.as_ref().unwrap().tokens.lock().unwrap();
            offers.start();
            drop(device);
            tokens.push_back(token(more));
            drop(tokens);
            assert_eq!(offers.done(), 2);
            assert!(!offers.due(), "no device");
            let _back = offers.connect(size - 1);
            assert!(offers.due(), "{more:?}");
        }
    }

    // What: while the preparation for a shorter length fails, the next try
    // comes at its own time and not at once.
    // Why: the published job stays too long for the device all the while.
    // Look here if: P2Pool is asked many times a second.
    #[test]
    fn a_preparation_for_a_shorter_length_that_fails_waits_for_its_retry() {
        let mut offers = Offers::new(vec![Answer::Valid, Answer::Refuse]);
        offers.offer(None);
        let _device = offers.connect(offers.size() - 1);
        assert!(offers.due());
        let before = Instant::now();
        assert_eq!(offers.offer(Some(1)), 2);
        assert!(!offers.due_at(before));
        assert!(offers.due_at(Instant::now() + Duration::from_secs(1)));
    }

    // What: the donation's job is too long for a device that reads the
    // miner's, also when only the miner's token named a length.
    // Look here if: a device gets no work in the donation's share of the time.
    #[test]
    fn a_device_that_reads_less_than_the_donations_job_gets_a_new_offer() {
        for named in [None, Some(1)] {
            let dir = TestDirectory::new();
            let (url, _requests) = serve(vec![Answer::Valid]);
            let plan = p2pool_plan(1, &url, "owner", 0);
            let p2pool = plan.p2pool.as_ref().unwrap();
            p2pool.tokens.lock().unwrap().push_back(token(named));
            let own = p2pool_plan(2, &url, "the donation's owner", 1);
            let job = p2pool_job(&plan, Some(&own), 1, 1, Instant::now() + JOB_LEASE);
            let size = |template: &BchTemplate| template.prepared_coinbase().unwrap().size() as u32;
            let (personal, donation) = (
                size(&job.template),
                size(job.template.p2pool_donation().unwrap()),
            );
            assert!(personal < donation);
            let (uplink, _events) = handle(Some(plan.clone()));
            let (shared, _woken) = shared(&dir);
            *shared.job.write().unwrap() = Some(job);
            let due =
                || finish_preparations(&shared, &uplink, &mut Offered::default(), Instant::now());
            let _reads_both = p2pool.devices.connect(donation);
            assert!(!due());
            let _reads_one = p2pool.devices.connect(personal);
            assert!(due(), "{named:?}");
        }
    }

    // What: after many failures, a pool that takes longer than a second to
    // give a token still gets its token used: the offer goes out again while
    // the token is new, and the wait for it counts as no failure.
    // Why: with a retry only every five seconds each token was too old again.
    // Look here if: TOKEN_FRESH, TOKEN_WAIT or finish_offer changes.
    #[test]
    fn a_token_that_comes_late_is_used_while_it_is_new() {
        let dir = TestDirectory::new();
        let (url, _requests) = serve(vec![Answer::Valid]);
        let plan = p2pool_plan(1, &url, "owner", 0);
        let (uplink, _events) = handle(Some(plan.clone()));
        let (shared, _woken) = shared(&dir);
        let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        let mut offered = Offered {
            failures: 6,
            failed_on: Some((template.previous_hash, template.bits)),
            ..Offered::default()
        };
        let start = Instant::now();
        let mut due = true;
        let mut given = false;
        while shared.job.read().unwrap().is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(4),
                "the token must be used"
            );
            if due {
                offer(
                    &shared,
                    Some(&uplink),
                    &mut offered,
                    1,
                    0,
                    template.clone(),
                    true,
                );
            }
            if !given && start.elapsed() > Duration::from_millis(1_150) {
                assert_eq!(offered.failures, 6);
                let tokens = &plan.p2pool.as_ref().unwrap().tokens;
                tokens.lock().unwrap().push_back(crate::p2pool::jd::Token {
                    came: Instant::now(),
                    length: None,
                    bytes: vec![1; 76],
                });
                given = true;
            }
            thread::sleep(Duration::from_millis(10));
            due = finish_preparations(&shared, &uplink, &mut offered, Instant::now());
        }
        assert!(given);
    }

    // What: a P2Pool job carries the scriptSig the helper answered, the
    // template's head and the tag P2Pool wrote after it: the custom job
    // declares it, and the coinbase split for devices puts their extranonce
    // right after it.
    // Why: P2Pool writes the coinbase tag; a prefix rebuilt from the
    // template's own head would leave the tag out of the declaration and cut
    // devices' coinbases in the wrong place.
    // Look here if: P2Pool refuses the custom job's prefix, or shares on a
    // P2Pool job fail its check.
    #[test]
    fn a_p2pool_job_carries_the_scriptsig_p2pool_answered() {
        let (url, _requests) = serve(vec![Answer::Valid]);
        let mut template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        template.declare(p2pool_plan(1, &url, "owner", 1));
        template.prepare_p2pool().unwrap();
        let prepared = template.prepared_coinbase().unwrap().clone();
        let head = template.script_head();
        assert!(prepared.head.len() > head.len() && prepared.head.starts_with(&head));
        assert_eq!(template.coinbase_script_prefix(), prepared.head);
        let parts = template
            .coinbase_parts(MiningNetwork::Chipnet, &payout(), 12)
            .unwrap();
        assert_eq!(
            (parts.prefix, parts.suffix),
            (prepared.prefix, prepared.suffix)
        );
    }

    // What: with the donation session down the miner's own job is published
    // alone; at 0% nothing is prepared or declared for the donation even
    // with its session up; above 0% both coinbases are prepared, each for
    // its own share owner, and declared together; a donation preparation
    // that fails publishes the miner's own job alone.
    // Look here if: offer, finish_offer or donation_plan changes.
    #[test]
    fn the_donation_never_gates_the_miners_own_job() {
        let dir = TestDirectory::new();
        let (url, requests) = serve(vec![Answer::Valid]);
        let (refusing, _) = serve(vec![Answer::Refuse]);
        let (mut uplink, events) = handle(Some(p2pool_plan(1, &url, "owner", 8)));
        let (donor, donor_events) = handle(None);
        uplink.donation = Some(Arc::new(donor));
        let donor = uplink.donation.clone().unwrap();
        let (shared, _woken) = shared(&dir);
        let mut offered = Offered::default();
        let mut template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        let mut published = |offered: &mut Offered, donating: bool| {
            template.previous_hash[0] = template.previous_hash[0].wrapping_add(1);
            offer(
                &shared,
                Some(&uplink),
                offered,
                1,
                0,
                template.clone(),
                donating,
            );
            settle(&shared, &uplink, offered);
            shared
                .job
                .read()
                .unwrap()
                .clone()
                .expect("the miner's own job is published")
        };
        let owners = || -> Vec<String> {
            let mut owners: Vec<String> = requests
                .lock()
                .unwrap()
                .drain(..)
                .map(|(_, body)| body["share_owner"].as_str().unwrap_or_default().to_owned())
                .collect();
            owners.sort();
            owners
        };
        // The donation session is down.
        let job = published(&mut offered, true);
        assert!(job.template.p2pool_donation().is_none());
        assert_eq!(owners(), ["owner"]);
        assert!(events.try_recv().is_ok());
        assert!(donor_events.try_recv().is_err());
        // At 0%, with its session up.
        *donor.status.plan.write().unwrap() = Some(p2pool_plan(5, &url, "donation", 8));
        let job = published(&mut offered, false);
        assert!(job.template.p2pool_donation().is_none());
        assert_eq!(owners(), ["owner"]);
        assert!(events.try_recv().is_ok());
        assert!(donor_events.try_recv().is_err());
        // Above 0%.
        let job = published(&mut offered, true);
        let own = job.template.p2pool_donation().expect("the donation job");
        assert_eq!(owners(), ["donation", "owner"]);
        assert_ne!(
            job.template.declared_outputs().unwrap(),
            own.declared_outputs().unwrap()
        );
        assert_eq!(
            own.declaration_id(0),
            job.template.declaration_id(job.generation)
        );
        assert!(events.try_recv().is_ok());
        match donor_events.try_recv().unwrap() {
            UplinkEvent::Published { template, .. } => assert!(Arc::ptr_eq(&template, own)),
            UplinkEvent::Share(_) => panic!("expected the donation declaration"),
        }
        // The donation's preparation fails.
        *donor.status.plan.write().unwrap() = Some(p2pool_plan(6, &refusing, "donation", 8));
        let job = published(&mut offered, true);
        assert!(job.template.p2pool_donation().is_none());
        assert_eq!(owners(), ["owner"]);
        assert!(events.try_recv().is_ok());
        assert!(donor_events.try_recv().is_err());
        assert!(donor.status.summary.lock().unwrap().last_error.is_some());
        assert_eq!(offered.failures, 0, "the miner's own job went out");
    }

    // What: on a P2Pool job with a donation job, a donation session that is
    // down (or replaced) leaves the device on the miner's own job with no
    // donation owed; one that has yet to accept leaves it there with the
    // donation owed; once accepted the donation job is mined. A newer job
    // waiting for the pool keeps the accepted one, still re-evaluated.
    // Look here if: donation_readiness or JobAvailability::update changes.
    #[test]
    fn a_donation_outage_keeps_personal_work_and_pauses_only_donation_work() {
        let (url, _requests) = serve(vec![Answer::Valid]);
        let personal = p2pool_plan(1, &url, "owner", 8);
        let donation = p2pool_plan(5, &url, "donation", 8);
        let start = Instant::now();
        let lease = start + Duration::from_secs(30);
        let job = p2pool_job(&personal, Some(&donation), 0x11, 1, lease);
        let own = job.template.p2pool_donation().unwrap().clone();
        let mut device = Device::new();
        let all = 10_000;
        let ack = |personal: u64, donation: Option<(u64, u64)>| Acknowledged {
            personal,
            donation,
            hold: None,
        };
        let mined = |device: &Device| {
            let current = device.job().expect("the device has work");
            (
                Arc::ptr_eq(&current.template, &own),
                u16::from(current.payout.donation),
                current.payout.donation_work,
            )
        };
        device.update(Some(&job), start, all, ack(1, None)).unwrap();
        assert_eq!(mined(&device), (false, 0, false), "donation down");
        device
            .update(Some(&job), start, all, ack(1, Some((5, 0))))
            .unwrap();
        assert_eq!(mined(&device), (false, all, false), "not accepted yet");
        device
            .update(Some(&job), start, all, ack(1, Some((5, 1))))
            .unwrap();
        assert_eq!(mined(&device), (true, all, true), "accepted");
        device
            .update(Some(&job), start, all, ack(1, Some((6, 9))))
            .unwrap();
        assert_eq!(mined(&device), (false, 0, false), "a replaced session");
        device
            .update(Some(&job), start, all, ack(1, Some((5, 1))))
            .unwrap();
        assert_eq!(mined(&device), (true, all, true));
        let newer = p2pool_job(&personal, Some(&donation), 0x11, 2, lease);
        device
            .update(Some(&newer), start, all, ack(1, None))
            .unwrap();
        assert_eq!(
            mined(&device),
            (false, 0, false),
            "the held job, re-evaluated"
        );
        assert_eq!(device.job().unwrap().generation, 1);
        device
            .update(Some(&newer), start, all, ack(2, Some((5, 2))))
            .unwrap();
        assert_eq!(device.job().unwrap().generation, 2);
        assert!(device.job().unwrap().payout.donation_work);
        // A donation the pool never accepts (refused while its session stays
        // up) stops counting as owed after DONATION_ACK_WAIT.
        let refused = p2pool_job(&personal, Some(&donation), 0x11, 3, lease);
        device
            .update(
                Some(&refused),
                start + Duration::from_secs(6),
                all,
                ack(3, Some((5, 2))),
            )
            .unwrap();
        assert_eq!(device.job().unwrap().generation, 3);
        assert_eq!(mined(&device), (false, 0, false), "never accepted");
    }

    // What: at a new block the device waits connected for the pool's
    // acceptance far past the 3 s grace, until the job's lease ends, then
    // mines the job at once; a job never accepted ends with its lease and
    // then the grace. Without a job, a failing preparation's hold keeps the
    // device connected until it ends.
    // Look here if: JobAvailability::update or the hold changes.
    #[test]
    fn a_slow_acknowledgement_keeps_devices_connected_until_the_lease_ends() {
        let (url, _requests) = serve(vec![Answer::Valid]);
        let plan = p2pool_plan(1, &url, "owner", 8);
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let ack = |personal: u64| Acknowledged::personal(personal);
        let on_a = p2pool_job(&plan, None, 0xa1, 1, at(30));
        let on_b = p2pool_job(&plan, None, 0xb2, 2, at(30));
        let on_c = p2pool_job(&plan, None, 0xc3, 3, at(40));
        let mut device = Device::new();
        device.update(Some(&on_a), at(0), 0, ack(1)).unwrap();
        assert_eq!(device.job().unwrap().generation, 1);
        for seconds in [1, 4, 10, 29] {
            device
                .update(Some(&on_b), at(seconds), 0, ack(1))
                .expect("waiting for the pool is not a failure");
            assert!(device.job().is_none(), "the old block's work is revoked");
        }
        assert!(device.update(Some(&on_b), at(29), 0, ack(2)).unwrap() > 0);
        assert_eq!(device.job().unwrap().generation, 2);
        device.update(Some(&on_c), at(30), 0, ack(2)).unwrap();
        device.update(Some(&on_c), at(39), 0, ack(2)).unwrap();
        device.update(Some(&on_c), at(40), 0, ack(2)).unwrap();
        assert!(
            device.update(Some(&on_c), at(43), 0, ack(2)).is_err(),
            "a job never accepted ends with its lease, then the grace"
        );
        let mut device = Device::new();
        let hold = Acknowledged {
            hold: Some(at(60)),
            ..ack(2)
        };
        for seconds in [50, 55, 59] {
            device.update(None, at(seconds), 0, hold).unwrap();
        }
        device.update(None, at(60), 0, hold).unwrap();
        assert!(device.update(None, at(63), 0, hold).is_err());
    }

    // What: with a token set registered, a P2Pool template still prepares
    // and its job reaches the device, mining BCH alone with no token
    // commitment, and the dashboard is told why.
    // Look here if: `BchTemplate::tokens_refused`, `prepare_p2pool` or the
    // channel's job install changes.
    #[test]
    fn registered_tokens_never_stop_p2pool_jobs() {
        use super::super::merge::set::tests::test_set;
        let (url, _requests) = serve(vec![Answer::Valid]);
        let start = Instant::now();
        let mut template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        template.commit(Arc::new(test_set()));
        template.declare(p2pool_plan(1, &url, "owner", 8));
        template
            .prepare_p2pool()
            .expect("a token set does not stop the preparation");
        template.set_declaration_id(1);
        assert!(template.declared_aux().unwrap().is_none());
        let job = PublishedJob {
            generation: 1,
            serial: (1 << 32) | 1,
            template: Arc::new(template),
            valid_until: start + Duration::from_secs(30),
        };
        let mut device = Device::new();
        assert!(
            device
                .update(Some(&job), start, 0, Acknowledged::personal(1))
                .unwrap()
                > 0
        );
        let mined = device.job().expect("the device mines BCH");
        assert!(mined.aux.is_none());
        assert_eq!(
            device.mining.token_refusal,
            Some("P2Pool's coinbase does not carry the token commitment yet")
        );
    }

    // What: after a parent backs off to repeated preparation failures, a
    // template on a new parent resets the failure count so it retries at the
    // initial delay instead of waiting 5 seconds.
    // Look here if: Offered::failed_on or offer changes.
    #[test]
    fn a_new_parent_resets_preparation_failure_backoff() {
        let dir = TestDirectory::new();
        let (url, _requests) = serve(vec![Answer::Refuse]);
        let (uplink, _events) = handle(Some(p2pool_plan(1, &url, "owner", 8)));
        let (shared, _woken) = shared(&dir);
        let mut offered = Offered::default();
        let mut template = BchTemplate::from_rpc(&rpc_template()).unwrap();

        for _ in 0..4 {
            offer(
                &shared,
                Some(&uplink),
                &mut offered,
                1,
                0,
                template.clone(),
                false,
            );
            settle(&shared, &uplink, &mut offered);
        }
        assert!(offered.failures >= 4, "failures={}", offered.failures);

        template.previous_hash[0] = template.previous_hash[0].wrapping_add(1);
        offer(&shared, Some(&uplink), &mut offered, 2, 0, template, false);
        assert_eq!(
            offered.failures, 0,
            "a new parent must reset preparation failure backoff"
        );
        settle(&shared, &uplink, &mut offered);
        assert_eq!(
            offered.failures, 1,
            "the first failure on the new parent must start at failure 1"
        );
        let remaining = offered
            .retry
            .unwrap()
            .saturating_duration_since(Instant::now());
        assert!(
            remaining <= Duration::from_millis(300),
            "expected first retry on new parent within 250 ms, got {remaining:?}"
        );
    }

    /// Sessions with a plan each; personal first.
    fn stale_sessions(url: &str) -> (UplinkHandle, Vec<mpsc::Receiver<UplinkEvent>>) {
        let (mut uplink, personal) = handle(Some(p2pool_plan(1, url, "owner", 8)));
        let (own, donation) = handle(Some(p2pool_plan(2, url, "donor", 8)));
        uplink.donation = Some(Arc::new(own));
        (uplink, vec![personal, donation])
    }

    const STALE_WAITS: [u64; 7] = [250, 500, 500, 1_000, 2_000, 5_000, 5_000];

    // What: each stale answer waits longer, up to 5 s; the session's own
    // acceptance, new bits or a new parent start over.
    // Look here if: `stale_tips` or `StaleTip` changes.
    #[test]
    fn stale_tip_wait_grows_to_five_seconds_and_starts_over_on_ack_or_new_bits() {
        let (uplink, _events) = handle(Some(p2pool_plan(1, "http://127.0.0.1:1", "owner", 8)));
        let mut offered = Offered::default();
        let mut template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        let now = Instant::now();
        let stale = |offered: &mut Offered, template: &BchTemplate| {
            uplink.status.stale_tip.store(true, Ordering::Release);
            assert!(stale_tips(offered, &uplink, Some(template), now));
            offered.personal_stale.retry
        };
        for wait in STALE_WAITS {
            assert_eq!(
                stale(&mut offered, &template),
                Some(now + Duration::from_millis(wait))
            );
        }
        assert!(!stale_tips(&mut offered, &uplink, Some(&template), now));

        let first = Some(now + Duration::from_millis(250));
        uplink.status.acknowledged.store(2, Ordering::Relaxed);
        assert!(!stale_tips(&mut offered, &uplink, Some(&template), now));
        assert_eq!(offered.personal_stale.retry, None, "accepted since");
        assert_eq!(stale(&mut offered, &template), first);

        stale(&mut offered, &template);
        template.bits = template.bits.wrapping_add(1);
        assert_eq!(stale(&mut offered, &template), first);

        stale(&mut offered, &template);
        template.previous_hash[0] ^= 1;
        assert_eq!(stale(&mut offered, &template), first);
    }

    // What: a donation pool that stays stale waits longer each time although
    // the personal pool accepts every job, and the other way round.
    // Why: one shared wait was reset by the healthy session, which gave a new
    // declaration on both sessions every 0.25 s.
    // Look here if: `stale_tips` changes.
    #[test]
    fn one_sessions_acceptance_never_resets_the_other_sessions_stale_wait() {
        let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        for donation_lags in [true, false] {
            let (uplink, _events) = stale_sessions("http://127.0.0.1:1");
            let donor = uplink.donation.clone().unwrap();
            let (healthy, lagging) = if donation_lags {
                (&uplink.status, &donor.status)
            } else {
                (&donor.status, &uplink.status)
            };
            let mut offered = Offered::default();
            let now = Instant::now();
            for (round, wait) in STALE_WAITS.into_iter().enumerate() {
                healthy
                    .acknowledged
                    .store(round as u64 + 1, Ordering::Relaxed);
                lagging.stale_tip.store(true, Ordering::Release);
                assert!(stale_tips(&mut offered, &uplink, Some(&template), now));
                let (waits, none) = if donation_lags {
                    (&offered.donation_stale, &offered.personal_stale)
                } else {
                    (&offered.personal_stale, &offered.donation_stale)
                };
                assert_eq!(waits.retry, Some(now + Duration::from_millis(wait)));
                assert_eq!(none.retry, None);
            }
        }
    }

    // What: a due retry is offered although the last offer was under 5 s
    // ago, any newer offer replaces it, and a successful preparation alone
    // does not start the wait over.
    // Look here if: `offer` or `finish_preparations` changes.
    #[test]
    fn a_due_stale_tip_retry_passes_coalescing_and_a_newer_offer_replaces_it() {
        let dir = TestDirectory::new();
        let (url, _requests) = serve(vec![Answer::Valid, Answer::Valid]);
        let (uplink, _events) = handle(Some(p2pool_plan(1, &url, "owner", 8)));
        let (shared, _woken) = shared(&dir);
        let mut offered = Offered::default();
        let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        let send = |offered: &mut Offered| {
            offer(
                &shared,
                Some(&uplink),
                offered,
                1,
                0,
                template.clone(),
                false,
            );
        };
        send(&mut offered);
        settle(&shared, &uplink, &mut offered);
        assert_eq!(offered.issued, 1);

        let now = Instant::now();
        uplink.status.stale_tip.store(true, Ordering::Release);
        assert!(stale_tips(&mut offered, &uplink, Some(&template), now));
        send(&mut offered);
        assert!(
            offered.preparing.is_none(),
            "coalesced until the retry is due"
        );
        let due = now + Duration::from_millis(250);
        let early = due - Duration::from_millis(1);
        assert!(!finish_preparations(&shared, &uplink, &mut offered, early));
        assert!(finish_preparations(&shared, &uplink, &mut offered, due));
        send(&mut offered);
        assert_eq!(offered.personal_stale.retry, None);
        settle(&shared, &uplink, &mut offered);
        assert_eq!(offered.issued, 2);
        assert_eq!(offered.personal_stale.failures, 1);
        let late = due + Duration::from_secs(60);
        assert!(!finish_preparations(&shared, &uplink, &mut offered, late));
    }
}
