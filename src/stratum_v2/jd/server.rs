//! The pool side of Job Declaration: the shared `Declarator` (the token book,
//! the pool's rules, the transactions clients provided and the node check)
//! and one client's JD session: SetupConnection, AllocateMiningJobToken, and
//! for Full-Template clients DeclareMiningJob with its missing transactions,
//! and PushSolution. The custom jobs themselves arrive on the client's
//! mining connection (`wire.rs`).

use super::{
    codec::serialize_outputs,
    declared::{ctor_ordered, CoinbaseShape, DeclaredJob, Solution},
    policy::PayoutRule,
    token::{PoolRates, PxToken, Redeemed, TokenBook},
    AcceptJd, Refusal, ALLOCATIONS_PER_MINUTE, DECLARATIONS_PER_MINUTE, DECLARED_BLOCKS,
    DECLARED_BYTES_FLOOR, DECLARED_KEPT, FULL_CHECK_EVERY, PENDING_EXPIRY, VALIDATIONS_IN_FLIGHT,
    VALIDATION_WAIT,
};
use crate::{
    config::MiningNetwork,
    donation::bch::BchDonation,
    stratum_v2::{
        channel::VERSION_ROLLING_MASK,
        chunks::{self, Pages, Sequences, PENDING_DECLARATIONS},
        extensions::{
            format_extensions, negotiation_answer, printable_ascii, requirement_refusal,
            setup_strings, ungranted, AllocateMiningJobTokenCoinbaseOutputs,
            DeclareMiningJobCoinbaseSuffix, DeclareMiningJobTransactions, ExtensionMessage,
            PayoutOutputsChunk, PayoutOutputsStale, ProvideMissingTransactionsPositions,
            RequestExtensions, RequestPayoutOutputs, RequestPayoutOutputsError,
            RequestPayoutOutputsSuccess, TemplateLimits, VerifyPayoutOutputs,
            VerifyPayoutOutputsError, VerifyPayoutOutputsSuccess, CORE_FIELD_MAX,
            DECLARE_MINING_JOB_COINBASE_SUFFIX, DECLARE_MINING_JOB_TRANSACTIONS, EXACT_OUTPUTS,
            INVALID_MINING_JOB_TOKEN, INVALID_REQUEST, LARGE_TEMPLATES, MAX_COINBASE_SCRIPT_HEAD,
            NEGOTIATION, PAYOUT_OUTPUTS, PAYOUT_OUTPUTS_TOO_LARGE, REQUEST_EXTENSIONS,
            REQUEST_PAYOUT_OUTPUTS, SEQ_MAX, STALE_PAYOUT_OUTPUTS, UNKNOWN_ANCHOR,
            VERIFY_PAYOUT_OUTPUTS, VERIFY_RATE_LIMITED,
        },
        payout::PublicPool,
        provider::NodeRpc,
        template::{checked_transaction, height_script, BchTemplate, Hash},
        wire::encoded,
    },
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Condvar, Mutex, RwLock,
    },
    time::{Duration, Instant},
};
use stratum_core::{
    binary_sv2,
    codec_sv2::SerializedFrame,
    common_messages_sv2::{
        self as common, Protocol, SetupConnection, SetupConnectionError, SetupConnectionSuccess,
    },
    job_declaration_sv2::{
        AllocateMiningJobToken, AllocateMiningJobTokenSuccess, DeclareMiningJob,
        DeclareMiningJobError, DeclareMiningJobSuccess, ProvideMissingTransactionsSuccess,
        PushSolution, MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
        MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS, MESSAGE_TYPE_DECLARE_MINING_JOB,
        MESSAGE_TYPE_DECLARE_MINING_JOB_ERROR, MESSAGE_TYPE_DECLARE_MINING_JOB_SUCCESS,
        MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS_SUCCESS, MESSAGE_TYPE_PUSH_SOLUTION,
    },
};

/// Why the pool's node did not pass a declared block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The node refused it, with its reason.
    Invalid(String),
    /// The node could not be asked.
    Unavailable,
}

/// Checks a declared template's block the way the node would take it,
/// without proof of work.
pub trait Validator: Send + Sync {
    fn check(&self, block: &[u8]) -> Result<(), Verdict>;
    /// What the dashboard calls it.
    fn kind(&self) -> &'static str;
}

/// BCHN's `validateblocktemplate`: the whole block against the node's tip,
/// with the merkle root, CTOR, the coinbase's value and every transaction's
/// inputs checked. A node without it (Knuth) leaves structural checks only.
pub struct NodeValidator<R> {
    rpc: Mutex<R>,
    structural_only: AtomicBool,
}

impl<R> NodeValidator<R> {
    pub fn new(rpc: R) -> Self {
        Self {
            rpc: Mutex::new(rpc),
            structural_only: AtomicBool::new(false),
        }
    }
}

impl<R: NodeRpc + Send> Validator for NodeValidator<R> {
    fn check(&self, block: &[u8]) -> Result<(), Verdict> {
        if self.structural_only.load(Ordering::Relaxed) {
            return Ok(());
        }
        let result = self
            .rpc
            .lock()
            .map_err(|_| Verdict::Unavailable)?
            .call("validateblocktemplate", json!([hex::encode(block)]));
        match result {
            Ok(Value::Bool(true)) => Ok(()),
            Ok(_) => Err(Verdict::Invalid("the node did not accept the block".into())),
            Err(error) => match node_error(&error) {
                // Method not found: this node has no validateblocktemplate.
                Some((-32601, _)) => {
                    self.structural_only.store(true, Ordering::Relaxed);
                    Ok(())
                }
                Some((_, message)) => Err(Verdict::Invalid(message)),
                None => Err(Verdict::Unavailable),
            },
        }
    }

    fn kind(&self) -> &'static str {
        if self.structural_only.load(Ordering::Relaxed) {
            "structural only"
        } else {
            "validateblocktemplate"
        }
    }
}

/// A node's JSON-RPC error (`rpc error: {"code":…,"message":…}`): its code
/// and its message, printable and at most 200 characters; `None` when the
/// node did not answer.
fn node_error(error: &str) -> Option<(i64, String)> {
    let value: Value = serde_json::from_str(error.strip_prefix("rpc error: ")?).ok()?;
    let message: String = value
        .get("message")?
        .as_str()?
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(200)
        .collect();
    Some((
        value.get("code").and_then(Value::as_i64).unwrap_or(0),
        message,
    ))
}

// The tip-race mapping
// What: a node refusal that only means the client and the pool are on
// different tips (no longer the tip, an unknown parent, a coinbase height or
// time for another tip) is answered stale-chain-tip; any other is
// invalid-job. Either way error_details carries the node's reason verbatim.
// Why: SRI clients fall back to another pool on any other error; a race at a
// new block must only drop that one declaration (ckpool maps them the same
// way).
// Look here if: clients fall back at every new block, or a template the
// node refused is answered stale-chain-tip.
fn node_refusal(reason: &str) -> Refusal {
    const RACES: [&str; 7] = [
        "does not build on chain tip",
        "unknown parent",
        "bad-cb-height",
        "prev-blk-not-found",
        "inconclusive-not-best-prevblk",
        "time-too-old",
        "time-too-new",
    ];
    let code = if RACES.iter().any(|race| reason.contains(race)) {
        "stale-chain-tip"
    } else {
        "invalid-job"
    };
    Refusal::new(code, reason)
}

/// The transactions clients provided, newest kept, up to the declared
/// transaction memory (`declared_bytes_limit`).
#[derive(Default)]
pub struct ProvidedTxs {
    by_id: HashMap<Hash, Arc<[u8]>>,
    order: VecDeque<Hash>,
    bytes: usize,
}

impl ProvidedTxs {
    /// Keeps `tx`, dropping the oldest past `limit` bytes.
    pub fn insert(&mut self, txid: Hash, tx: Arc<[u8]>, limit: usize) {
        if self.by_id.contains_key(&txid) {
            return;
        }
        self.bytes += tx.len();
        self.order.push_back(txid);
        self.by_id.insert(txid, tx);
        while self.bytes > limit {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(tx) = self.by_id.remove(&oldest) {
                self.bytes -= tx.len();
            }
        }
    }

    pub fn get(&self, txid: &Hash) -> Option<Arc<[u8]>> {
        self.by_id.get(txid).cloned()
    }
}

// Declared transaction memory
// What: the bytes pending declarations hold across all connections (their
// transaction ids and the transactions clients revealed for them) are one
// shared count. Each pending declaration holds its share in a `Held`, which
// gives it back when the declaration is dropped: accepted, refused, expired,
// or with its session. A declaration that would take the count past
// `declared_bytes_limit` is refused.
// Why: a declaration may now ask for any number of missing transactions,
// so the bound on what they cost the pool follows the block size limit
// (two blocks, at least 64 MiB) instead of a fixed count of rounds.
// Look here if: declarations are refused for the pool's memory, or the count
// does not fall back to zero once a client is gone.
/// One pending declaration's share of the declared transaction memory.
struct Held {
    all: Arc<AtomicUsize>,
    bytes: usize,
}

impl Held {
    fn new(all: &Arc<AtomicUsize>) -> Self {
        Self {
            all: all.clone(),
            bytes: 0,
        }
    }

    /// Takes `bytes` more, unless every connection's would then pass
    /// `limit`.
    fn take(&mut self, bytes: usize, limit: usize) -> Result<(), Refusal> {
        let mut held = self.all.load(Ordering::Relaxed);
        loop {
            let total = held.checked_add(bytes).filter(|total| *total <= limit);
            let Some(total) = total else {
                return Err(Refusal::new(
                    "internal-error",
                    "the pool holds as many declared transactions as it allows",
                ));
            };
            match self
                .all
                .compare_exchange_weak(held, total, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(now) => held = now,
            }
        }
        self.bytes += bytes;
        Ok(())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.all.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// Node checks running now, across the pool.
#[derive(Default)]
struct Slots {
    busy: Mutex<usize>,
    freed: Condvar,
}

struct Slot<'a>(&'a Slots);

impl Slots {
    /// A slot within `wait`, or `None`.
    fn acquire(&self, wait: Duration) -> Option<Slot<'_>> {
        let deadline = Instant::now() + wait;
        let mut busy = self.busy.lock().ok()?;
        while *busy >= VALIDATIONS_IN_FLIGHT {
            let left = deadline.checked_duration_since(Instant::now())?;
            busy = self.freed.wait_timeout(busy, left).ok()?.0;
        }
        *busy += 1;
        Some(Slot(self))
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if let Ok(mut busy) = self.0.busy.lock() {
            *busy = busy.saturating_sub(1);
        }
        self.0.freed.notify_one();
    }
}

/// What a pool shares among its Job Declaration sessions and mining
/// connections.
pub struct Declarator {
    pub accept: AcceptJd,
    pub network: MiningNetwork,
    pub public: PublicPool,
    pub donation: Arc<RwLock<BchDonation>>,
    pub book: Mutex<TokenBook>,
    pub provided: Mutex<ProvidedTxs>,
    /// Bytes pending declarations hold across connections (`Held`).
    held: Arc<AtomicUsize>,
    validator: Option<Arc<dyn Validator>>,
    slots: Slots,
    next_owner: AtomicU64,
    /// The rollable bytes a work-selection channel is granted;
    /// tests lower it to stand in for a pool that grants fewer.
    grant: AtomicUsize,
}

/// What a custom job's token sets.
pub enum Custom {
    /// A Coinbase-only job, whose coinbase must meet this rule.
    CoinbaseOnly(PayoutRule),
    /// A Full-Template job, which must match this declaration.
    Declared(Arc<DeclaredJob>),
}

impl Declarator {
    pub fn new(
        accept: AcceptJd,
        network: MiningNetwork,
        public: PublicPool,
        donation: Arc<RwLock<BchDonation>>,
    ) -> Self {
        Self {
            accept,
            network,
            public,
            donation,
            book: Mutex::new(TokenBook::default()),
            provided: Mutex::new(ProvidedTxs::default()),
            held: Arc::new(AtomicUsize::new(0)),
            validator: None,
            slots: Slots::default(),
            next_owner: AtomicU64::new(0),
            grant: AtomicUsize::new(super::JD_ROLLABLE),
        }
    }

    /// The rollable bytes a client's work-selection channel
    /// gets: 16.
    pub fn grant(&self) -> usize {
        self.grant.load(Ordering::Relaxed)
    }

    /// Grants `bytes` instead, as a pool such as BCH P2Pool
    /// grants 8.
    #[cfg(test)]
    pub fn set_grant(&self, bytes: usize) {
        self.grant.store(bytes, Ordering::Relaxed);
    }

    /// The node check for Full-Template declarations; without one, only
    /// the structural checks run.
    pub fn with_validator(mut self, validator: Arc<dyn Validator>) -> Self {
        self.validator = Some(validator);
        self
    }

    /// What the dashboard calls the node check.
    pub fn validator_kind(&self) -> &'static str {
        self.validator
            .as_ref()
            .map_or("structural only", |validator| validator.kind())
    }

    /// What a custom job whose token is `token` sets, on a channel paying
    /// `payout`; the token is spent.
    pub fn redeem(&self, token: &[u8], payout: &str, now: Instant) -> Result<Custom, &'static str> {
        let redeemed = self
            .book
            .lock()
            .map_err(|_| "invalid-mining-job-token")?
            .redeem(token, payout, now)?;
        match redeemed {
            Redeemed::Allocated(rates) => {
                PayoutRule::from_rates(self.network, payout, &self.public, rates)
                    .map(Custom::CoinbaseOnly)
                    .map_err(|_| "invalid-mining-job-token")
            }
            Redeemed::Declared(job) => Ok(Custom::Declared(job)),
        }
    }
}

/// The pool's templates a declaration is checked against: the one published
/// now (its parent, height, bits and limits) and the latest few, whose
/// transactions a declaration may name.
pub struct Context<'a> {
    pub current: Option<&'a Arc<BchTemplate>>,
    pub recent: &'a [Arc<BchTemplate>],
}

/// What a session's frame asks of the connection.
#[derive(Default)]
pub struct JdResponses {
    pub frames: Vec<SerializedFrame>,
    /// Send `frames` no earlier than this: an allocation over the rate is
    /// answered late, never dropped.
    pub not_before: Option<Instant>,
    /// Tokens allocated by this frame.
    pub allocated: u64,
    /// The session ends once `frames` are sent (a refused setup).
    pub close: bool,
    /// Declarations accepted, and the code of one refused.
    pub declared: u64,
    pub refused: Option<&'static str>,
    /// Rounds of missing transactions asked for, and node checks made.
    pub missing_rounds: u64,
    pub validations: u64,
    /// Blocks PushSolution named, to save and submit, and solutions no
    /// declared job matched.
    pub blocks: Vec<Pushed>,
    pub unmatched: u64,
}

/// A block a PushSolution named.
pub struct Pushed {
    pub parent: Hash,
    pub hash: Hash,
    pub height: u32,
    pub block: Vec<u8>,
    /// The block size limit of the job's template, for the JD journal.
    pub size_limit: u64,
}

/// A declaration waiting for its missing transactions.
struct Pending {
    /// When the latest request for them was sent.
    started: Instant,
    payout: String,
    rates: PoolRates,
    version: u32,
    shape: CoinbaseShape,
    context: Arc<BchTemplate>,
    txids: Vec<Hash>,
    found: Vec<Option<Arc<[u8]>>>,
    /// Bytes of the transactions found so far, at most the template's size
    /// limit.
    bytes: u64,
    /// This declaration's share of the declared transaction memory.
    held: Held,
    /// The positions asked for in the latest request, in order.
    asked: Vec<u32>,
    provided: bool,
}

/// Tokens a Job Declaration connection may hold payout outputs for at once
/// (CHIP "Requested Payout Outputs", "Limits and Error Codes" rule 1).
const OPEN_PAYOUT_TOKENS: usize = 8;
/// VerifyPayoutOutputs a connection may send per second (rule 2).
const VERIFIES_PER_SECOND: usize = 4;
/// How far below the pool's current template a VerifyPayoutOutputs anchor
/// (its parent) may lie: the pool serves its current parent and the one it
/// replaced, a tip race (rule 3).
const MAX_VERIFY_ANCHOR_DEPTH: u32 = 1;

/// One client's Job Declaration session.
pub struct DeclaratorSession {
    owner: u64,
    set_up: bool,
    full_template: bool,
    allocations: VecDeque<Instant>,
    declarations: VecDeque<Instant>,
    pending: HashMap<u32, Pending>,
    /// The latest declared jobs, newest last, for PushSolution.
    declared: VecDeque<Arc<DeclaredJob>>,
    /// The parent the node last checked a declaration on, and when.
    checked: Option<(Hash, Instant)>,
    /// Requested Payout Outputs (0x5052) was granted; the pool's donation
    /// and fee when the client was last told its payouts; tokens up to this
    /// serial were allocated before the latest PayoutOutputsStale.
    payout_outputs: bool,
    terms: Option<(u16, u16)>,
    stale_before: u64,
    /// BCH large templates (0x4C54) were granted; the declarations' pages
    /// (0x01) and coinbase suffix chunks (0x05) received so far; the bounds
    /// of the pool's latest template.
    large_templates: bool,
    pages: Pages,
    suffixes: Sequences<u32>,
    bounds: Option<TemplateLimits>,
    /// Tokens this connection was told payout outputs for, and when its
    /// latest VerifyPayoutOutputs were answered.
    payout_tokens: VecDeque<Vec<u8>>,
    verifies: VecDeque<Instant>,
    peer: Option<String>,
}

impl DeclaratorSession {
    pub fn new(declarator: &Declarator) -> Self {
        Self {
            owner: declarator.next_owner.fetch_add(1, Ordering::Relaxed),
            set_up: false,
            full_template: false,
            allocations: VecDeque::new(),
            declarations: VecDeque::new(),
            pending: HashMap::new(),
            declared: VecDeque::new(),
            checked: None,
            payout_outputs: false,
            terms: None,
            stale_before: 0,
            large_templates: false,
            pages: Pages::default(),
            suffixes: Sequences::new(Some(PENDING_DECLARATIONS)),
            bounds: None,
            payout_tokens: VecDeque::new(),
            verifies: VecDeque::new(),
            peer: None,
        }
    }

    pub fn set_peer(&mut self, peer: String) {
        self.peer = Some(peer);
    }

    fn peer_label(&self) -> &str {
        self.peer.as_deref().unwrap_or("unknown")
    }

    /// Whether the client negotiated 0x4C54 (its frames may then take 16 MiB).
    pub fn large_templates(&self) -> bool {
        self.large_templates
    }

    /// Whether the client declares its templates (its frames may then take
    /// 16 MiB).
    pub fn full_template(&self) -> bool {
        self.full_template
    }

    /// Answers one frame. An error ends the session: a protocol violation,
    /// or an identity that is not a payout address (the spec has no
    /// AllocateMiningJobToken.Error).
    pub fn receive(
        &mut self,
        frame: &mut SerializedFrame,
        declarator: &Declarator,
        context: &Context<'_>,
        now: Instant,
    ) -> Result<JdResponses, String> {
        if let Some(current) = context.current {
            self.bounds = Some(current.limits(0));
        }
        let header = frame.header();
        if header.ext_type_without_channel_msg() != 0 {
            return self.extension(frame, declarator, context, now);
        }
        if header.channel_msg() {
            return Err("unexpected Job Declaration frame".into());
        }
        let mut responses = JdResponses::default();
        match header.msg_type() {
            common::MESSAGE_TYPE_SETUP_CONNECTION if !self.set_up => {
                let setup: SetupConnection = binary_sv2::from_bytes(frame.payload())
                    .map_err(|_| "malformed setup message")?;
                setup_strings(&setup)?;
                // What: bit 0 (DECLARE_TX_DATA) asks for Full-Template, bit
                // 0 clear for Coinbase-Only. A mode the pool does not accept
                // is refused with unsupported-feature-flags and flags 1
                // (DECLARE_TX_DATA), and the connection closes.
                // Why: CHIP "Coinbase-Only Job Declaration", "Refusal and
                // Fallback" rule 1 (CO-01): a refused Coinbase-Only client
                // then retries Full-Template on a new connection.
                // Look here if: a client refused one mode does not retry
                // the other.
                let full = setup.flags & 1 != 0;
                let error = if setup.protocol != Protocol::JobDeclarationProtocol {
                    Some((0, "unsupported-protocol"))
                } else if setup.min_version > 2 || setup.max_version < 2 {
                    Some((0, "protocol-version-mismatch"))
                } else if setup.flags & !1 != 0 {
                    Some((setup.flags & !1, "unsupported-feature-flags"))
                } else if !declarator.accept.allows(full) {
                    Some((1, "unsupported-feature-flags"))
                } else {
                    None
                };
                if let Some((flags, code)) = error {
                    responses.frames.push(encoded(
                        SetupConnectionError {
                            flags,
                            error_code: code.try_into().map_err(|_| "error code too long")?,
                        },
                        common::MESSAGE_TYPE_SETUP_CONNECTION_ERROR,
                        false,
                    )?);
                    responses.close = true;
                    return Ok(responses);
                }
                self.set_up = true;
                self.full_template = full;
                responses.frames.push(encoded(
                    SetupConnectionSuccess {
                        used_version: 2,
                        flags: 0,
                    },
                    common::MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                    false,
                )?);
            }
            MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN if self.set_up => {
                let request: AllocateMiningJobToken = binary_sv2::from_bytes(frame.payload())
                    .map_err(|_| "malformed token request")?;
                // What: every Job Declaration client (Full-Template or
                // Coinbase-Only) must negotiate 0x4C54 before allocating a
                // token; one that does not gets RequestExtensions.Error
                // requiring it (request id 0) and the connection closes.
                // Why: CHIP "Serving Bitcoin Cash" rule 2 and "Backward
                // Compatibility" rule 4 (matches P2Pool #337).
                if !self.large_templates {
                    let mode = if self.full_template {
                        "Full-Template"
                    } else {
                        "Coinbase-Only"
                    };
                    eprintln!(
                        "Warning: SV2 JD server refused {}: sent AllocateMiningJobToken ({mode}) before negotiating 0x4C54",
                        self.peer_label()
                    );
                    responses
                        .frames
                        .push(requirement_refusal(0, &[], |_| false, LARGE_TEMPLATES)?);
                    responses.close = true;
                    return Ok(responses);
                }
                if !printable_ascii(request.user_identifier.as_ref()) {
                    return Err("token request identity is not printable ASCII".into());
                }
                // A minute's window of answers; one over it waits for the
                // oldest to leave the window.
                while self
                    .allocations
                    .front()
                    .is_some_and(|at| now.saturating_duration_since(*at) >= Duration::from_secs(60))
                {
                    self.allocations.pop_front();
                }
                let answer_at = if self.allocations.len() >= ALLOCATIONS_PER_MINUTE {
                    let oldest = self.allocations[self.allocations.len() - ALLOCATIONS_PER_MINUTE];
                    oldest + Duration::from_secs(60)
                } else {
                    now
                };
                self.allocations.push_back(answer_at);
                responses.not_before = (answer_at > now).then_some(answer_at);
                let identity = request.user_identifier.as_utf8_or_hex();
                // The miner's own donation choice
                // (`,donation=`) can raise the token's donation rate; the
                // pool's fee stays as it is.
                let login =
                    crate::stratum_v2::payout::identity_login(declarator.network, &identity)
                        .map_err(|error| {
                            use crate::stratum_v2::payout::DONATION_OPTION_ERROR;
                            if error == DONATION_OPTION_ERROR {
                                DONATION_OPTION_ERROR
                            } else {
                                "unknown user"
                            }
                        })?;
                let payout = login.payout;
                // The token carries the
                // higher of the pool's rate and the login's, so a custom
                // job's coinbase pays at least that (no work rotates under
                // Job Declaration, and nothing is credited).
                let donation = crate::stratum_v2::payout::effective_donation(
                    *declarator
                        .donation
                        .read()
                        .map_err(|_| "donation setting unavailable")?,
                    login.donation,
                );
                let rule = PayoutRule::public_pool(
                    declarator.network,
                    &payout,
                    &declarator.public,
                    donation,
                )?;
                let (outputs, rates) = rule.allocated_outputs();
                let token = declarator
                    .book
                    .lock()
                    .map_err(|_| "token book unavailable")?
                    .allocate(self.owner, payout, rates, self.full_template, now)?;
                let token = token.encode();
                let outputs = serialize_outputs(&outputs);
                // What: outputs over 65,535 bytes go as
                // AllocateMiningJobToken.CoinbaseOutputs chunks (0x4C54
                // 0x0A) ahead of the Success, which carries the rest; a
                // client without 0x4C54 cannot take them, and the core
                // message has no error, so its connection closes.
                // Why: CHIP "0x0A AllocateMiningJobToken.CoinbaseOutputs".
                // Look here if: a token's outputs do not reach a client.
                if !self.carries(&outputs) {
                    return Err(
                        "the pool's outputs need 0x4C54, which this client did not negotiate"
                            .into(),
                    );
                }
                let outputs = chunked(
                    &outputs,
                    AllocateMiningJobTokenCoinbaseOutputs::HEAD,
                    |chunk| {
                        AllocateMiningJobTokenCoinbaseOutputs {
                            request_id: request.request_id,
                            chunk,
                        }
                        .frame()
                    },
                    &mut responses,
                )?;
                responses.frames.push(encoded(
                    AllocateMiningJobTokenSuccess {
                        request_id: request.request_id,
                        mining_job_token: token
                            .as_slice()
                            .try_into()
                            .map_err(|_| "token too long")?,
                        coinbase_outputs: outputs.try_into().map_err(|_| "outputs too long")?,
                    },
                    MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS,
                    false,
                )?);
                responses.allocated = 1;
            }
            MESSAGE_TYPE_DECLARE_MINING_JOB if self.set_up && self.full_template => {
                let request: DeclareMiningJob =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| "malformed declaration")?;
                let id = request.request_id;
                let rebuilt = self.rebuilt(&request)?;
                if let Err(refusal) =
                    self.declare(&request, rebuilt, declarator, context, now, &mut responses)
                {
                    refuse(id, refusal, &mut responses)?;
                }
            }
            MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS_SUCCESS
                if self.set_up && self.full_template =>
            {
                let reply: ProvideMissingTransactionsSuccess =
                    binary_sv2::from_bytes(frame.payload())
                        .map_err(|_| "malformed missing transactions")?;
                let id = reply.request_id;
                // A reply after its declaration expired finds nothing.
                if let Some(pending) = self.pending.remove(&id) {
                    if let Err(refusal) = self
                        .provide(pending, &reply, declarator, context, now)
                        .and_then(|pending| {
                            self.advance(id, pending, declarator, now, &mut responses)
                        })
                    {
                        refuse(id, refusal, &mut responses)?;
                    }
                }
            }
            // A Coinbase-Only connection's PushSolution matches no
            // declaration: it is ignored without a reply and the connection
            // stays (CHIP "Validation, Broadcast and Merge-Mining" rule 3,
            // CO-05).
            MESSAGE_TYPE_PUSH_SOLUTION if self.set_up && !self.full_template => (),
            MESSAGE_TYPE_PUSH_SOLUTION if self.set_up && self.full_template => {
                let push: PushSolution =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| "malformed solution")?;
                let solution = Solution {
                    extranonce: push.extranonce.as_ref().to_vec(),
                    prev_hash: push
                        .prev_hash
                        .as_ref()
                        .try_into()
                        .map_err(|_| "malformed solution")?,
                    nonce: push.nonce,
                    ntime: push.ntime,
                    nbits: push.nbits,
                    version: push.version,
                };
                // PushSolution
                // What: the newest of the connection's last 8 declared jobs
                // whose coinbase, rebuilt with the pushed extranonce, gives
                // a header on its parent and bits that meets the block
                // target is the block; the pool saves and submits it. No
                // match is only counted.
                // Why: Full-Template lets the pool propagate a client's
                // block too; the message names no job, so the proof of work
                // finds it.
                // Look here if: a client's block reaches only its own node,
                // or unmatched solutions are counted.
                match self.declared.iter().rev().find_map(|job| {
                    job.solved(&solution).map(|(hash, block)| Pushed {
                        parent: job.template.previous_hash,
                        hash,
                        height: job.template.height,
                        block,
                        size_limit: job.template.size_limit,
                    })
                }) {
                    Some(found) => responses.blocks.push(found),
                    None => responses.unmatched += 1,
                }
            }
            _ => return Err("unexpected Job Declaration message".into()),
        }
        Ok(responses)
    }

    // What: the extension frames of a Job Declaration session.
    // RequestExtensions after setup grants Requested Payout Outputs (0x5052)
    // and BCH large templates (0x4C54) on either mode. A Full-Template
    // request without 0x4C54 is refused with RequestExtensions.Error
    // requiring it, and the connection closes: the refusal is final. Once
    // granted, RequestPayoutOutputs and VerifyPayoutOutputs are answered,
    // and on Full-Template DeclareMiningJob.Transactions pages and
    // DeclareMiningJob.CoinbaseSuffix chunks are kept for their
    // DeclareMiningJob. Any other message of 0x4C54 or 0x5052 (the pool's
    // own, or a page or chunk on Coinbase-Only), a frame of 0x4C54, 0x5052
    // or 0x4D4D that was not granted, and one of them with the channel bit
    // close the connection. Every other extension's frame is discarded.
    // Why: CHIP "Handshake Rules" rule 5, "Serving Bitcoin Cash" rule 2,
    // "Job Declaration Mode Granting Rules" rules 2 and 3 (NEG-03, NEG-05,
    // CO-02); sv2-spec 3.2.1 has a receiver ignore what it does not know.
    // Look here if: a client's JD connection closes on an extension frame,
    // or its payout request or pages go unanswered.
    fn extension(
        &mut self,
        frame: &mut SerializedFrame,
        declarator: &Declarator,
        context: &Context<'_>,
        now: Instant,
    ) -> Result<JdResponses, String> {
        let header = frame.header();
        let extension = header.ext_type_without_channel_msg();
        let mut responses = JdResponses::default();
        let (payout_outputs, large) = (self.payout_outputs, self.large_templates);
        if ungranted(extension, |extension| {
            (extension == PAYOUT_OUTPUTS && payout_outputs)
                || (extension == LARGE_TEMPLATES && large)
        }) {
            return Err("a frame of an extension this connection was not granted".into());
        }
        if header.channel_msg() {
            if matches!(extension, LARGE_TEMPLATES | PAYOUT_OUTPUTS) {
                return Err("a Job Declaration extension message with the channel bit".into());
            }
            return Ok(responses);
        }
        match (extension, header.msg_type()) {
            (NEGOTIATION, REQUEST_EXTENSIONS) => {
                if !self.set_up {
                    return Err("extensions requested before setup".into());
                }
                let request = RequestExtensions::decode(frame.payload())
                    .ok_or("malformed extensions request")?;
                let supported =
                    |extension| extension == PAYOUT_OUTPUTS || extension == LARGE_TEMPLATES;
                if !self.large_templates && !request.requested.contains(&LARGE_TEMPLATES) {
                    let mode = if self.full_template {
                        "Full-Template"
                    } else {
                        "Coinbase-Only"
                    };
                    eprintln!(
                        "Warning: SV2 JD server refused {}: RequestExtensions ({mode}) did not include 0x4C54 (requested: {})",
                        self.peer_label(),
                        format_extensions(&request.requested)
                    );
                    responses.frames.push(requirement_refusal(
                        request.request_id,
                        &request.requested,
                        supported,
                        LARGE_TEMPLATES,
                    )?);
                    responses.close = true;
                    return Ok(responses);
                }
                responses
                    .frames
                    .push(negotiation_answer(&request, supported)?);
                if request.requested.contains(&PAYOUT_OUTPUTS) && !self.payout_outputs {
                    self.payout_outputs = true;
                    self.terms = Some(terms(declarator)?);
                }
                self.large_templates |= request.requested.contains(&LARGE_TEMPLATES);
            }
            (PAYOUT_OUTPUTS, REQUEST_PAYOUT_OUTPUTS) => {
                let request = RequestPayoutOutputs::decode(frame.payload())
                    .ok_or("malformed payout outputs request")?;
                self.hold_token(&request.token, declarator, now)?;
                let id = request.request_id;
                match self.payout(&request, declarator, context, now) {
                    Ok(outputs) => {
                        let tail = chunked_outputs(id, &outputs, &mut responses)?;
                        responses
                            .frames
                            .push(payout_success(&request, tail).frame()?);
                    }
                    Err(code) => {
                        // A stale answer is a race, not a refusal.
                        if code != STALE_PAYOUT_OUTPUTS {
                            responses.refused = Some(code);
                        }
                        responses.frames.push(
                            RequestPayoutOutputsError {
                                request_id: id,
                                code: code.into(),
                            }
                            .frame()?,
                        );
                    }
                }
            }
            (PAYOUT_OUTPUTS, VERIFY_PAYOUT_OUTPUTS) => {
                let request = VerifyPayoutOutputs::decode(frame.payload())
                    .ok_or("malformed payout outputs verification")?;
                let id = request.request.request_id;
                match self.verify(&request, declarator, context, now) {
                    Ok(outputs) => {
                        let tail = chunked_outputs(id, &outputs, &mut responses)?;
                        responses.frames.push(
                            VerifyPayoutOutputsSuccess(payout_success(&request.request, tail))
                                .frame()?,
                        );
                    }
                    Err(code) => responses.frames.push(
                        VerifyPayoutOutputsError(RequestPayoutOutputsError {
                            request_id: id,
                            code: code.into(),
                        })
                        .frame()?,
                    ),
                }
            }
            (LARGE_TEMPLATES, DECLARE_MINING_JOB_TRANSACTIONS) if self.full_template => {
                let page = DeclareMiningJobTransactions::decode(frame.payload())
                    .ok_or("malformed transaction page")?;
                self.page(page)?;
            }
            (LARGE_TEMPLATES, DECLARE_MINING_JOB_COINBASE_SUFFIX) if self.full_template => {
                let chunk = DeclareMiningJobCoinbaseSuffix::decode(frame.payload())
                    .ok_or("malformed coinbase suffix chunk")?;
                self.suffix_chunk(chunk)?;
            }
            (PAYOUT_OUTPUTS | LARGE_TEMPLATES, _) => {
                return Err("unexpected Job Declaration message".into());
            }
            _ => (),
        }
        Ok(responses)
    }

    // What: the tokens this connection was told payout outputs for, while
    // the pool still holds each unspent for it; a request for a ninth closes
    // the connection.
    // Why: CHIP "Requested Payout Outputs", "Limits and Error Codes" rule 1.
    // Look here if: a client asking for many tokens' outputs is closed.
    /// Counts `token` among the open tokens asked for.
    fn hold_token(
        &mut self,
        token: &[u8],
        declarator: &Declarator,
        now: Instant,
    ) -> Result<(), String> {
        if self.payout_tokens.iter().any(|held| held == token) {
            return Ok(());
        }
        let owner = self.owner;
        let mut book = declarator
            .book
            .lock()
            .map_err(|_| "token book unavailable")?;
        self.payout_tokens
            .retain(|held| book.peek(held, owner, now).is_ok());
        if book.peek(token, owner, now).is_err() {
            // Answered invalid-mining-job-token; nothing is held.
            return Ok(());
        }
        if self.payout_tokens.len() >= OPEN_PAYOUT_TOKENS {
            return Err("payout outputs asked for a ninth open token".into());
        }
        self.payout_tokens.push_back(token.to_vec());
        Ok(())
    }

    // What: RequestPayoutOutputs (0x5052) for a token this session
    // allocated: refused `invalid-mining-job-token` for an unknown, spent,
    // declared, expired or another connection's token; `stale-payout-outputs`
    // for one allocated before the latest PayoutOutputsStale, and for a
    // height, parent or bits that are not the pool's current template's;
    // otherwise the exact outputs of the token's rule (`exact_outputs`) for
    // the value asked, which the declaration's check then accepts. The token
    // is not spent. The names the request carries are not read: a Pickaxe
    // pool writes no coinbase tag, so its answer's coinbase prefix is the
    // request's head.
    // Why: the client builds its coinbase from these outputs, the same rule
    // the pool checks it against; Knuth's client takes
    // stale-payout-outputs as a race and any other code as a refusal.
    // Look here if: a payout request is refused, or a coinbase built from
    // its outputs is.
    /// The serialized outputs (a count and the outputs) for `request`, or
    /// the error code.
    fn payout(
        &self,
        request: &RequestPayoutOutputs,
        declarator: &Declarator,
        context: &Context<'_>,
        now: Instant,
    ) -> Result<Vec<u8>, &'static str> {
        let (payout, rates, serial) = declarator.book.lock().map_err(|_| "internal-error")?.peek(
            &request.token,
            self.owner,
            now,
        )?;
        checked_request(request)?;
        if serial <= self.stale_before {
            return Err(STALE_PAYOUT_OUTPUTS);
        }
        let current = context.current.ok_or(STALE_PAYOUT_OUTPUTS)?;
        if (request.height, request.prev_hash, request.nbits)
            != (current.height, current.previous_hash, current.bits)
        {
            return Err(STALE_PAYOUT_OUTPUTS);
        }
        let rule = PayoutRule::from_rates(declarator.network, &payout, &declarator.public, rates)
            .map_err(|_| INVALID_MINING_JOB_TOKEN)?;
        let outputs = rule.exact_outputs(request.available_payout_value);
        rule.check(&outputs).map_err(|_| "internal-error")?;
        self.sized(serialize_outputs(&outputs))
    }

    // What: payout outputs over the active max_coinbase_size, or over
    // 65,535 bytes on a connection without 0x4C54 (which could not take
    // their PayoutOutputs.Chunk frames), are payout-outputs-too-large.
    // Why: CHIP "0x07 PayoutOutputs.Chunk" rules 1 and 4 (CB-06).
    // Look here if: a client is refused payout-outputs-too-large.
    /// `outputs` when this connection can be sent them.
    fn sized(&self, outputs: Vec<u8>) -> Result<Vec<u8>, &'static str> {
        let most = self
            .bounds
            .map_or(crate::stratum_v2::template::MAX_TX_SIZE, |bounds| {
                bounds.max_coinbase_size
            });
        if outputs.len() as u64 > most || !self.carries(&outputs) {
            return Err(PAYOUT_OUTPUTS_TOO_LARGE);
        }
        Ok(outputs)
    }

    /// Whether this connection can be sent `outputs`: they fit the core
    /// B0_64K, or it negotiated 0x4C54 and takes them in chunks.
    fn carries(&self, outputs: &[u8]) -> bool {
        outputs.len() <= CORE_FIELD_MAX || self.large_templates
    }

    // What: VerifyPayoutOutputs (0x5052 0x04): the outputs a Pickaxe
    // token's job must pay, recomputed from the request alone, as a node
    // that did not issue the token recomputes them: the token's rates (a PX
    // v1 token carries them), the payout its user identifier names and the
    // value asked, without the token book. At most 4 a second are answered
    // (`verify-rate-limited` past that, the connection stays); a token that
    // does not decode is invalid-mining-job-token; an anchor (parent,
    // height and bits) that is not one of the pool's current or latest
    // templates, or lies more than MAX_VERIFY_ANCHOR_DEPTH below the
    // current one, is unknown-anchor. Requests are answered one at a time,
    // so one is in flight at most.
    // Why: CHIP "Requested Payout Outputs", "Messages 0x02 to 0x06" and
    // "Limits and Error Codes" rules 2 and 3 (P2-01).
    // Look here if: a second node's verification differs from the pool's
    // answer, or is refused.
    /// The serialized outputs `request` verifies to, or the error code.
    fn verify(
        &mut self,
        request: &VerifyPayoutOutputs,
        declarator: &Declarator,
        context: &Context<'_>,
        now: Instant,
    ) -> Result<Vec<u8>, &'static str> {
        while self
            .verifies
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= Duration::from_secs(1))
        {
            self.verifies.pop_front();
        }
        if self.verifies.len() >= VERIFIES_PER_SECOND {
            return Err(VERIFY_RATE_LIMITED);
        }
        self.verifies.push_back(now);
        let ask = &request.request;
        let token = PxToken::decode(&ask.token)
            .filter(|token| !token.declared)
            .ok_or(INVALID_MINING_JOB_TOKEN)?;
        checked_request(ask)?;
        let login =
            crate::stratum_v2::payout::identity_login(declarator.network, &request.user_identifier)
                .map_err(|_| INVALID_REQUEST)?;
        let current = context.current.ok_or(UNKNOWN_ANCHOR)?;
        let anchored = std::iter::once(current)
            .chain(context.recent)
            .any(|template| {
                (template.previous_hash, template.height, template.bits)
                    == (ask.prev_hash, ask.height, ask.nbits)
            });
        if !anchored || ask.height.saturating_add(MAX_VERIFY_ANCHOR_DEPTH) < current.height {
            return Err(UNKNOWN_ANCHOR);
        }
        let rule = PayoutRule::from_rates(
            declarator.network,
            &login.payout,
            &declarator.public,
            token.rates,
        )
        .map_err(|_| INVALID_MINING_JOB_TOKEN)?;
        let outputs = rule.exact_outputs(ask.available_payout_value);
        rule.check(&outputs).map_err(|_| "internal-error")?;
        self.sized(serialize_outputs(&outputs))
    }

    // What: PayoutOutputsStale (0x5052) once the pool's donation or fee
    // setting differs from what the session last saw; tokens allocated
    // before it are stale for RequestPayoutOutputs. Called on every pass of
    // the connection's loop.
    // Why: a client that holds tokens and installed jobs learns its payouts
    // moved, takes new tokens and declares again (Knuth's client does so).
    // Look here if: a client keeps paying the old donation after the setting
    // changed, or is told its payouts moved when they did not.
    /// PayoutOutputsStale when the payouts changed.
    pub fn poll(&mut self, declarator: &Declarator) -> Result<JdResponses, String> {
        let mut responses = JdResponses::default();
        let Some(told) = self.terms.filter(|_| self.payout_outputs) else {
            return Ok(responses);
        };
        let now = terms(declarator)?;
        if now != told {
            self.terms = Some(now);
            self.stale_before = declarator
                .book
                .lock()
                .map_err(|_| "token book unavailable")?
                .last_serial();
            responses.frames.push(PayoutOutputsStale.frame()?);
        }
        Ok(responses)
    }

    // What: a DeclareMiningJob.Transactions page (0x4C54 0x01) joins the
    // declaration with its request id until its DeclareMiningJob; a
    // DeclareMiningJob.CoinbaseSuffix chunk (0x05) joins its suffix. Both are
    // held to the bounds of the pool's latest template (`chunks::Pages`,
    // `chunks::Sequences`): an empty page or chunk, one after its
    // DeclareMiningJob, a ninth pending request id (pages and chunks
    // together), more pages or chunks than the caps, more ids than
    // floor(size_limit / min_tx_size) or more suffix bytes than
    // max_coinbase_size close the connection. So do pages and chunks before
    // the pool has a template to bound them.
    // Why: CHIP "Chunking Rules" 1 and 5 to 8, "0x01" rule 3 (JD-05, JD-06,
    // JD-09, CB-10).
    // Look here if: a large declaration closes the connection.
    fn page(&mut self, page: DeclareMiningJobTransactions) -> Result<(), String> {
        let bounds = self
            .bounds
            .ok_or("transaction pages before the pool has a template")?;
        let others = self
            .suffixes
            .keys()
            .filter(|key| *key != page.request_id && !self.pages.is_open(*key))
            .count();
        self.pages
            .page(
                page.request_id,
                &page.txids,
                bounds.block_size_limit,
                u64::from(bounds.min_tx_size),
                others,
            )
            .map_err(|error| format!("Job Declaration client sent {error}"))
    }

    fn suffix_chunk(&mut self, chunk: DeclareMiningJobCoinbaseSuffix) -> Result<(), String> {
        let bounds = self
            .bounds
            .ok_or("coinbase chunks before the pool has a template")?;
        let others = self
            .pages
            .keys()
            .filter(|key| *key != chunk.request_id && !self.suffixes.is_open(*key))
            .count();
        self.suffixes
            .chunk(
                chunk.request_id,
                &chunk.chunk,
                bounds.max_coinbase_size,
                others,
            )
            .map_err(|error| format!("Job Declaration client sent {error}"))
    }

    // What: a DeclareMiningJob's whole coinbase suffix (its chunks, then its
    // own) and transaction list (its pages, then its own). The whole
    // coinbase (prefix, extranonce and suffix) over max_coinbase_size, or
    // more ids than floor(size_limit / min_tx_size), close the connection
    // before the coinbase's outputs are checked.
    // Why: CHIP "Chunking Rules" rule 6 and "0x01" rule 3 (CB-03, JD-06).
    // Look here if: a declaration closes the connection instead of being
    // refused.
    /// The suffix and ids `request` declares, pages and chunks first.
    fn rebuilt(&mut self, request: &DeclareMiningJob<'_>) -> Result<Rebuilt, String> {
        let id = request.request_id;
        let (most, size_limit, min_tx_size) =
            self.bounds.map_or((u64::MAX, u64::MAX, 1), |bounds| {
                (
                    bounds.max_coinbase_size,
                    bounds.block_size_limit,
                    u64::from(bounds.min_tx_size),
                )
            });
        let suffix = self
            .suffixes
            .end(id, request.coinbase_tx_suffix.as_ref(), most)
            .map_err(|error| format!("Job Declaration client sent {error}"))?;
        let own = request
            .wtxid_list
            .iter()
            .map(|txid| Hash::try_from(txid.as_ref()))
            .collect::<Result<Vec<Hash>, _>>()
            .map_err(|_| "malformed transaction id")?;
        let txids = self
            .pages
            .end(id, &own, size_limit, min_tx_size)
            .map_err(|error| format!("Job Declaration client sent {error}"))?;
        let prefix = request.coinbase_tx_prefix.as_ref();
        let extranonce =
            CoinbaseShape::parse(prefix, &suffix).map_or(0, |shape| shape.extranonce_len());
        if (prefix.len() + extranonce + suffix.len()) as u64 > most {
            return Err("Job Declaration client declared a coinbase over max_coinbase_size".into());
        }
        Ok(Rebuilt { suffix, txids })
    }

    /// Refuses declarations whose latest request for missing transactions
    /// went unanswered for 30 seconds (`missing-txs`).
    pub fn expire(&mut self, now: Instant) -> Result<JdResponses, String> {
        let mut responses = JdResponses::default();
        let expired: Vec<u32> = self
            .pending
            .iter()
            .filter(|(_, pending)| now.saturating_duration_since(pending.started) >= PENDING_EXPIRY)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            self.pending.remove(&id);
            refuse(
                id,
                Refusal::new(
                    "missing-txs",
                    "the missing transactions asked for did not arrive within 30 seconds",
                ),
                &mut responses,
            )?;
        }
        Ok(responses)
    }

    // DeclareMiningJob (Full-Template)
    // What: at most 30 declarations a minute; the token must be one this
    // connection allocated and not yet declared; the coinbase must parse
    // (one null input, a script of at most 100 bytes beginning with the
    // pool's height, a 1 to 32 byte extranonce, no segwit) and pay the
    // token's rule; the list (pages, then this message's) holds at most
    // `size_limit / 65` ids and is in canonical order; the version may
    // differ from the pool's only in the rolling bits. Missing transactions
    // are looked up in the pool's latest templates and in what clients
    // provided, then asked for; their ids count towards the declared
    // transaction memory (`Held`).
    // Why: a declared job is what the pool pays shares on and propagates, so
    // it must be a block the pool would build itself.
    // Look here if: declarations are refused with invalid-coinbase-tx,
    // invalid-job or stale-chain-tip.
    fn declare(
        &mut self,
        request: &DeclareMiningJob<'_>,
        rebuilt: Rebuilt,
        declarator: &Declarator,
        context: &Context<'_>,
        now: Instant,
        responses: &mut JdResponses,
    ) -> Result<(), Refusal> {
        let Rebuilt { suffix, txids } = rebuilt;
        while self
            .declarations
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= Duration::from_secs(60))
        {
            self.declarations.pop_front();
        }
        if self.declarations.len() >= DECLARATIONS_PER_MINUTE {
            return Err(Refusal::new(
                "invalid-job",
                "more than 30 declarations a minute",
            ));
        }
        self.declarations.push_back(now);
        let (payout, rates) = declarator
            .book
            .lock()
            .map_err(|_| Refusal::new("internal-error", "token book unavailable"))?
            .declare(request.mining_job_token.as_ref(), self.owner, now)
            .map_err(|code| Refusal::new(code, "unknown, spent or expired token"))?;
        let current = context
            .current
            .cloned()
            .ok_or_else(|| Refusal::new("stale-chain-tip", "the pool has no template"))?;
        let shape = CoinbaseShape::parse(request.coinbase_tx_prefix.as_ref(), &suffix)?;
        if !shape.head.starts_with(&current.height_push()) {
            // The height of the block before or after the pool's is a race
            // at a new block, not a broken client.
            let race = [current.height.saturating_sub(1), current.height + 1]
                .iter()
                .any(|height| shape.head.starts_with(&height_script(*height)));
            return Err(Refusal::new(
                if race {
                    "stale-chain-tip"
                } else {
                    "invalid-coinbase-tx"
                },
                "wrong height",
            ));
        }
        let rule = PayoutRule::from_rates(declarator.network, &payout, &declarator.public, rates)
            .map_err(|_| Refusal::new("invalid-mining-job-token", "unknown payout"))?;
        rule.check(&shape.outputs)
            .map_err(|why| Refusal::new("invalid-coinbase-tx", why))?;
        // The declared token leaves (see
        // `policy::check_leaves`).
        super::policy::check_leaves(
            declarator.network,
            &rule,
            &shape.outputs,
            request.excess_data.as_ref(),
        )
        .map_err(|why| Refusal::new("invalid-coinbase-tx", why))?;
        // The declared list is every page, then this one's; its count was
        // bounded as it arrived (`rebuilt`).
        if !ctor_ordered(&txids) {
            return Err(Refusal::new(
                "invalid-job",
                "transactions are not in canonical (CTOR) order",
            ));
        }
        if (request.version ^ current.version) & !VERSION_ROLLING_MASK != 0 {
            return Err(Refusal::new(
                "invalid-job",
                "the version differs from the pool's outside the rolling bits",
            ));
        }
        let found: Vec<Option<Arc<[u8]>>> = {
            let provided = declarator
                .provided
                .lock()
                .map_err(|_| Refusal::new("internal-error", "transactions unavailable"))?;
            txids
                .iter()
                .map(|txid| {
                    std::iter::once(&current)
                        .chain(context.recent)
                        .find_map(|template| template.transaction(txid).cloned())
                        .or_else(|| provided.get(txid))
                })
                .collect()
        };
        let bytes = found.iter().flatten().map(|tx| tx.len() as u64).sum();
        if bytes > current.size_limit {
            return Err(Refusal::new(
                "invalid-job",
                "too large for this pool's block size",
            ));
        }
        let mut held = Held::new(&declarator.held);
        held.take(
            txids.len() * size_of::<Hash>(),
            declared_bytes_limit(current.size_limit),
        )?;
        let pending = Pending {
            started: now,
            payout,
            rates,
            version: request.version,
            shape,
            context: current,
            txids,
            found,
            bytes,
            held,
            asked: Vec::new(),
            provided: false,
        };
        self.advance(request.request_id, pending, declarator, now, responses)
    }

    // Missing transactions
    // What: a reply must carry every transaction asked for, each the one at
    // its position and a plain transaction, or (0x4C54, which every
    // Full-Template session has) the first of them only, those that fit one
    // frame; the rest are asked for again. A reply is progress, so the 30-second
    // wait starts over with the next request. The transactions found may not
    // pass the template's size limit, and the bytes revealed count towards
    // the declared transaction memory (`Held`).
    // Why: no count of rounds bounds a declaration: a block of the size
    // limit may miss every transaction the pool's node lacks, and the
    // exchange ends because every reply holds at least one (a BCH
    // transaction is at most 1,000,000 bytes, below one frame).
    // Look here if: a declaration with many missing transactions is refused
    // or never ends.
    fn provide(
        &self,
        mut pending: Pending,
        reply: &ProvideMissingTransactionsSuccess<'_>,
        declarator: &Declarator,
        context: &Context<'_>,
        now: Instant,
    ) -> Result<Pending, Refusal> {
        let count = reply.transaction_list.len();
        let prefix = (1..pending.asked.len()).contains(&count);
        if count != pending.asked.len() && !prefix {
            return Err(Refusal::new(
                "invalid-job",
                "the transactions do not match the request",
            ));
        }
        pending.started = now;
        let revealed: usize = reply.transaction_list.iter().map(|tx| tx.len()).sum();
        pending.bytes += revealed as u64;
        if pending.bytes > pending.context.size_limit {
            return Err(Refusal::new(
                "invalid-job",
                "too large for this pool's block size",
            ));
        }
        let limit = declared_bytes_limit(
            context
                .current
                .map_or(pending.context.size_limit, |template| template.size_limit),
        );
        pending.held.take(revealed, limit)?;
        let mut provided = declarator
            .provided
            .lock()
            .map_err(|_| Refusal::new("internal-error", "transactions unavailable"))?;
        for (position, tx) in pending.asked.iter().zip(reply.transaction_list.iter()) {
            let bytes = tx.as_ref();
            let txid = checked_transaction(bytes).map_err(|_| {
                Refusal::new(
                    "invalid-job",
                    "a provided transaction is malformed, a coinbase or segwit",
                )
            })?;
            let position = *position as usize;
            if pending.txids.get(position) != Some(&txid) {
                return Err(Refusal::new(
                    "invalid-job",
                    "a provided transaction is not the one asked for",
                ));
            }
            let tx: Arc<[u8]> = bytes.into();
            provided.insert(txid, tx.clone(), limit);
            pending.found[position] = Some(tx);
        }
        pending.provided = true;
        Ok(pending)
    }

    /// Asks for what `pending` still misses, or finishes it.
    fn advance(
        &mut self,
        id: u32,
        mut pending: Pending,
        declarator: &Declarator,
        now: Instant,
        responses: &mut JdResponses,
    ) -> Result<(), Refusal> {
        // What: every Full-Template session has BCH large templates (an
        // allocation without them is refused), so it is asked for up to
        // 65,535 transactions at once, always in
        // ProvideMissingTransactions.Positions (U32 positions in the whole
        // list, pages first), even when every position fits a U16, and may
        // answer a prefix of them.
        // Why: CHIP "0x02" rule 3 (JD-04).
        // Look here if: a client is asked for missing transactions in the
        // core message.
        let missing: Vec<u32> = pending
            .found
            .iter()
            .enumerate()
            .filter(|(_, tx)| tx.is_none())
            .map(|(position, _)| position as u32)
            .take(SEQ_MAX)
            .collect();
        if missing.is_empty() {
            return self.finish(id, pending, declarator, now, responses);
        }
        responses.missing_rounds += 1;
        let ask = ProvideMissingTransactionsPositions {
            request_id: id,
            positions: missing.clone(),
        }
        .frame();
        responses
            .frames
            .push(ask.map_err(|_| Refusal::new("internal-error", "cannot ask for transactions"))?);
        pending.asked = missing;
        self.pending.insert(id, pending);
        Ok(())
    }

    // The validator cadence
    // What: a declaration with every transaction is checked by the pool's
    // node (validateblocktemplate, the whole block without proof of work):
    // the connection's first declaration on each parent, then at most once
    // a minute, and always when the client provided a transaction. At most
    // 4 checks run at once across the pool; a declaration waits up to 20 s
    // for one ("validation busy"). The others pass on the structural checks.
    // Why: a node check of a large BCH block takes time and memory; a
    // provided transaction is the one the pool's node has never seen, so it
    // is never taken unchecked.
    // Look here if: the node is busy with validateblocktemplate, or a
    // declaration with a bad transaction is accepted.
    fn finish(
        &mut self,
        id: u32,
        pending: Pending,
        declarator: &Declarator,
        now: Instant,
        responses: &mut JdResponses,
    ) -> Result<(), Refusal> {
        let parent = pending.context.previous_hash;
        let transactions = pending.found.into_iter().flatten().collect();
        let job = DeclaredJob {
            shape: pending.shape,
            template: Arc::new(BchTemplate::declared(
                &pending.context,
                pending.version,
                transactions,
                pending.txids,
            )),
        };
        let due = pending.provided
            || self.checked.is_none_or(|(checked, at)| {
                checked != parent || now.saturating_duration_since(at) >= FULL_CHECK_EVERY
            });
        if let Some(validator) = declarator.validator.as_ref().filter(|_| due) {
            let candidate = job.candidate()?;
            let _slot = declarator
                .slots
                .acquire(VALIDATION_WAIT)
                .ok_or_else(|| Refusal::new("internal-error", "validation busy"))?;
            responses.validations += 1;
            match validator.check(&candidate) {
                Ok(()) => self.checked = Some((parent, now)),
                Err(Verdict::Invalid(reason)) => return Err(node_refusal(&reason)),
                Err(Verdict::Unavailable) => {
                    return Err(Refusal::new("internal-error", "validation unavailable"))
                }
            }
        } else if !job.fits() {
            return Err(Refusal::new(
                "invalid-job",
                "too large for this pool's block size",
            ));
        }
        let job = Arc::new(job);
        let token = declarator
            .book
            .lock()
            .map_err(|_| Refusal::new("internal-error", "token book unavailable"))?
            .declared(self.owner, pending.payout, pending.rates, &job, now)
            .map_err(|_| Refusal::new("internal-error", "the pool holds too many tokens"))?
            .encode();
        self.declared.push_back(job);
        while self.declared.len() > DECLARED_KEPT {
            self.declared.pop_front();
        }
        responses.declared += 1;
        responses.frames.push(
            encoded(
                DeclareMiningJobSuccess {
                    request_id: id,
                    new_mining_job_token: token
                        .as_slice()
                        .try_into()
                        .map_err(|_| Refusal::new("internal-error", "token too long"))?,
                },
                MESSAGE_TYPE_DECLARE_MINING_JOB_SUCCESS,
                false,
            )
            .map_err(|_| Refusal::new("internal-error", "cannot answer"))?,
        );
        Ok(())
    }

    /// Drops this session's tokens once its connection closes.
    pub fn close(&self, declarator: &Declarator) {
        if let Ok(mut book) = declarator.book.lock() {
            book.drop_owner(self.owner);
        }
    }
}

/// The pool's donation and fee settings, in hundredths of a percent.
fn terms(declarator: &Declarator) -> Result<(u16, u16), String> {
    let donation = *declarator
        .donation
        .read()
        .map_err(|_| "donation setting unavailable")?;
    let fee = declarator.public.fee.map_or(0, |fee| u16::from(fee.rate));
    Ok((u16::from(donation), fee))
}

/// The declared transaction memory the pool allows across connections:
/// `DECLARED_BLOCKS` blocks at `size_limit`, the published template's, and
/// at least `DECLARED_BYTES_FLOOR`. It follows the block size limit, as
/// ABLA raises it.
fn declared_bytes_limit(size_limit: u64) -> usize {
    usize::try_from(size_limit)
        .unwrap_or(usize::MAX)
        .saturating_mul(DECLARED_BLOCKS)
        .max(DECLARED_BYTES_FLOOR)
}

/// A declaration's coinbase suffix and transaction ids, its chunks and
/// pages first.
struct Rebuilt {
    suffix: Vec<u8>,
    txids: Vec<Hash>,
}

// What: a RequestPayoutOutputs (or the request a VerifyPayoutOutputs
// carries) is invalid-request for height 0, a coinbase script head over
// 23 bytes or one that does not begin with the push of its height, or a
// value over the money supply.
// Why: CHIP "Requested Payout Outputs", "Limits and Error Codes".
// Look here if: a payout request is refused invalid-request.
/// Whether `request` is well formed past its encoding.
fn checked_request(request: &RequestPayoutOutputs) -> Result<(), &'static str> {
    if request.height == 0
        || request.coinbase_script_head.len() > MAX_COINBASE_SCRIPT_HEAD
        || !request
            .coinbase_script_head
            .starts_with(&height_script(request.height))
        || request.available_payout_value > super::codec::MAX_MONEY
    {
        return Err(INVALID_REQUEST);
    }
    Ok(())
}

/// The Success (layout 0x01, also VerifyPayoutOutputs.Success) for
/// `request` carrying `outputs`, the tail after any chunks.
fn payout_success(request: &RequestPayoutOutputs, outputs: &[u8]) -> RequestPayoutOutputsSuccess {
    RequestPayoutOutputsSuccess {
        request_id: request.request_id,
        flags: EXACT_OUTPUTS,
        version: 2,
        sequence: u32::MAX,
        locktime: 0,
        outputs: outputs.to_vec(),
        // A Pickaxe pool writes no coinbase tag: the job declares the head
        // it asked with.
        coinbase_prefix: request.coinbase_script_head.clone(),
    }
}

/// PayoutOutputs.Chunk frames (0x5052 0x07) for outputs over 65,535 bytes,
/// added to `responses` ahead of the Success; the tail the Success carries.
/// `payout` and `verify` send outputs that size only where 0x4C54 is
/// granted too (`DeclaratorSession::sized`).
fn chunked_outputs<'o>(
    request_id: u32,
    outputs: &'o [u8],
    responses: &mut JdResponses,
) -> Result<&'o [u8], String> {
    chunked(
        outputs,
        PayoutOutputsChunk::HEAD,
        |chunk| PayoutOutputsChunk { request_id, chunk }.frame(),
        responses,
    )
}

/// The chunk frames (`frame` of each chunk) of `outputs` over 65,535 bytes,
/// added to `responses` ahead of the message that ends them; the tail that
/// message carries. `head` is what precedes a chunk in its frame.
fn chunked<'o>(
    outputs: &'o [u8],
    head: usize,
    frame: impl Fn(Vec<u8>) -> Result<SerializedFrame, String>,
    responses: &mut JdResponses,
) -> Result<&'o [u8], String> {
    let (chunks, tail) = chunks::split(outputs, head);
    for chunk in chunks {
        responses.frames.push(frame(chunk.to_vec())?);
    }
    Ok(tail)
}

/// DeclareMiningJob.Error for declaration `id`.
fn refuse(id: u32, refusal: Refusal, responses: &mut JdResponses) -> Result<(), String> {
    responses.refused = Some(refusal.code);
    responses.frames.push(encoded(
        DeclareMiningJobError {
            request_id: id,
            error_code: refusal.code.try_into().map_err(|_| "error code too long")?,
            error_details: refusal
                .details
                .as_bytes()
                .try_into()
                .map_err(|_| "error details too long")?,
        },
        MESSAGE_TYPE_DECLARE_MINING_JOB_ERROR,
        false,
    )?);
    Ok(())
}

#[cfg(test)]
#[path = "server_tests.rs"]
pub(in crate::stratum_v2) mod tests;
