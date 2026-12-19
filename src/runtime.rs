//! Presentation-neutral live PHOTON runtime supervision.
//!
//! The supervisor reads BCH height and the mutable PHOTON baton when its
//! server reports a change (every 2 s on a node) while GPU batches continue
//! back-to-back. It keeps network reads independent of the GPU hot path and
//! applies an immutable generation change at the worker's next batch boundary.

use crate::donation::require_direct_reward_policy;

use crate::backend::{BackendKind, GpuDevice};
use crate::config::{JobSource, MiningNetwork, RuntimeConfig};
use crate::electrum::{ElectrumSession, LiveJob, LiveStateSnapshot};
use crate::reward;
use crate::rigs::{RigHub, RigSummary};
use crate::search::VerifiedWinner;
use crate::search::{
    MiningState, RuntimeCommand as SearchCommand, SearchHandle, SearchPauseHandle, SearchStats,
};
use crate::telemetry::{GpuTelemetry, LiveTelemetrySampler};
use crate::tx;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[path = "source_pool.rs"]
#[allow(dead_code)]
mod source_pool;

use self::source_pool::{
    SourceCapability, SourceCatalog, SourceKind, AUTO_PROBE_LIMIT, DEFAULT_CAPABILITY_TTL_MS,
};

/// The backend name a coordinator with no GPU of its own shows: its rigs mine.
pub const RIGS_ONLY: &str = "rigs only";

const COMMAND_CAP: usize = 16;
const EVENT_CAP: usize = 32;
const SUPERVISOR_POLL: Duration = Duration::from_millis(10);
// What: a Fulcrum session subscribed to the PHOTON covenant reads the live
// state (tip, baton, tip) as soon as the server reports a change (a claim or
// a new block), looking for its notices every 100 ms, and otherwise once
// every 30 s. A node, or a server that refuses the subscription, is read
// every 2 s, and a claim waiting for its accepted baton re-checks every 2 s.
// Why: this miner's own wins switch to their successor locally, so only
// another miner's claim or a new block needs a read.
// Look here if: another miner's claim or a block is noticed late.
const PHOTON_STATE_RECHECK: Duration = Duration::from_secs(2);
const PHOTON_WATCHED_RECHECK: Duration = Duration::from_secs(30);
const NOTICE_CHECK: Duration = Duration::from_millis(100);
/// The least time between two reads brought forward by notices.
const NOTICE_REFRESH_GAP: Duration = Duration::from_secs(1);
const ACCEPTED_BATON_RECHECK: Duration = PHOTON_STATE_RECHECK;
/// How long an indexer may keep listing a baton this miner already spent
/// before its view is trusted again.
const UNINDEXED_SPEND_GRACE: Duration = Duration::from_secs(30);
const UNINDEXED_SPEND_CAP: usize = 64;
/// Extra Fulcrum servers that receive each claim alongside the active one.
const CLAIM_RELAY_ENDPOINTS: usize = 2;
const CLAIM_RELAY_CAP: usize = 16;
const CLAIM_RELAY_RETRY: Duration = Duration::from_secs(60);
/// Public servers drop idle WebSocket clients within about a minute.
const CLAIM_RELAY_KEEPALIVE: Duration = Duration::from_secs(30);
const RECONNECT_MIN: Duration = Duration::from_millis(400);
const RECONNECT_MAX: Duration = Duration::from_secs(8);
const REFRESH_RECONNECT_THRESHOLD: u8 = 3;
/// What: the shortest time between two manual reconnects (Reconnect in the
/// window, `R` or `/reconnect` in the terminal).
/// Why: each accepted press drops the session and dials at once, so repeated
/// presses must not become a stream of connections to someone's server.
/// Look here if: Reconnect answers "reconnect again in N s".
const MANUAL_RECONNECT_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshFailureKind {
    Transient,
    Transport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshFailureAction {
    RetainGeneration,
    ReconnectCurrent,
    RotateSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReconnectPreference {
    /// Keep the current peer first, but still allow one backup in the same dial.
    PreferActive,
    /// Dial only the current peer. A backup inside this attempt is a rotation.
    SamePeer,
    RotateAway,
}

#[derive(Debug, Default)]
struct RefreshFailureTracker {
    transient_total: u64,
    transport_total: u64,
    consecutive: u8,
    same_source_timeout_reconnect_pending: bool,
}

impl RefreshFailureTracker {
    /// Resets refresh failure tracking after obtaining a valid live job.
    fn refresh_success(&mut self) {
        self.consecutive = 0;
        self.same_source_timeout_reconnect_pending = false;
    }

    /// Resets reconnect failures and records whether the endpoint rotated.
    fn reconnect_success(&mut self, rotated: bool) {
        self.consecutive = 0;
        if rotated {
            self.same_source_timeout_reconnect_pending = false;
        }
    }

    /// Advances refresh failure tracking and chooses the next recovery action.
    fn failure(&mut self, kind: RefreshFailureKind) -> RefreshFailureAction {
        match kind {
            RefreshFailureKind::Transient => {
                self.transient_total = self.transient_total.saturating_add(1);
                self.consecutive = self
                    .consecutive
                    .saturating_add(1)
                    .min(REFRESH_RECONNECT_THRESHOLD);
                if self.consecutive >= REFRESH_RECONNECT_THRESHOLD {
                    if self.same_source_timeout_reconnect_pending {
                        RefreshFailureAction::RotateSource
                    } else {
                        self.same_source_timeout_reconnect_pending = true;
                        RefreshFailureAction::ReconnectCurrent
                    }
                } else {
                    RefreshFailureAction::RetainGeneration
                }
            }
            RefreshFailureKind::Transport => {
                self.transport_total = self.transport_total.saturating_add(1);
                self.consecutive = self
                    .consecutive
                    .saturating_add(1)
                    .min(REFRESH_RECONNECT_THRESHOLD);
                // A dead socket has to be replaced, but the first replacement
                // stays on the same peer. Rotate only if that peer fails again.
                if self.same_source_timeout_reconnect_pending {
                    RefreshFailureAction::RotateSource
                } else {
                    self.same_source_timeout_reconnect_pending = true;
                    RefreshFailureAction::ReconnectCurrent
                }
            }
        }
    }

    /// Reports whether refresh failures have degraded the live source.
    fn degraded(&self) -> bool {
        self.consecutive != 0
    }
}

/// Classifies a refresh error for backoff and recovery decisions.
fn classify_refresh_failure(error: &str) -> RefreshFailureKind {
    let error = error.to_ascii_lowercase();
    let transport_failure = error.contains("transport:")
        || error.contains("send:")
        || error.contains("json:")
        || error.contains("socket closed")
        || error.contains("connection closed")
        || error.contains("connection reset")
        || error.contains("forcibly closed")
        || error.contains("broken pipe")
        || error.contains("unexpected eof")
        || error.contains("tls error")
        || error.contains("protocol error");
    if transport_failure {
        RefreshFailureKind::Transport
    } else {
        RefreshFailureKind::Transient
    }
}

/// The periodic PHOTON refresh interval: the safety read for a session that
/// receives change notices, the short check otherwise.
fn photon_refresh_interval(session: Option<&ElectrumSession>) -> Duration {
    if session.is_some_and(ElectrumSession::watching) {
        PHOTON_WATCHED_RECHECK
    } else {
        PHOTON_STATE_RECHECK
    }
}

/// Advances the periodic refresh deadline past the current instant.
fn next_periodic_deadline(previous_deadline: Instant, now: Instant, interval: Duration) -> Instant {
    debug_assert!(!interval.is_zero());
    if previous_deadline > now {
        return previous_deadline;
    }

    let elapsed_ticks = now.duration_since(previous_deadline).as_nanos() / interval.as_nanos();
    let ticks = elapsed_ticks.saturating_add(1).min(u128::from(u32::MAX)) as u32;
    previous_deadline
        .checked_add(interval.saturating_mul(ticks))
        .filter(|deadline| *deadline > now)
        .unwrap_or_else(|| now + interval)
}

/// Batons spent by this miner's accepted or in-flight winners that the
/// indexer may still list while its mempool view catches up.
#[derive(Debug, Default)]
struct UnindexedSpends {
    spent: Vec<(String, u32, Instant)>,
}

impl UnindexedSpends {
    /// Records a baton consumed by a winner this miner is submitting.
    fn record(&mut self, txid: &str, vout: u32, now: Instant) {
        if self.spent.len() == UNINDEXED_SPEND_CAP {
            self.spent.remove(0);
        }
        self.spent.push((txid.to_ascii_lowercase(), vout, now));
    }

    /// Reports whether `job` is a baton this miner already spent recently,
    /// meaning the indexer lags rather than reporting a competing chain.
    fn indexer_lags(&self, job: &LiveJob, now: Instant) -> bool {
        self.spent.iter().any(|(txid, vout, at)| {
            txid.eq_ignore_ascii_case(&job.baton_txid)
                && *vout == job.baton_vout
                && now.saturating_duration_since(*at) < UNINDEXED_SPEND_GRACE
        })
    }

    /// Forgets recorded spends once the indexer view is authoritative again.
    fn clear(&mut self) {
        self.spent.clear();
    }
}

/// Best-effort background broadcast of claims to extra Fulcrum servers, so a
/// claim reaches more of the network at once. It never decides a claim's
/// outcome; the active session's broadcast and checks still do.
struct ClaimRelay {
    claims: SyncSender<String>,
}

impl ClaimRelay {
    /// Starts the relay thread; `None` when there is no other server.
    fn spawn(
        endpoints: Vec<String>,
        deployment: &'static crate::protocol::PhotonDeployment,
    ) -> Option<Self> {
        if endpoints.is_empty() {
            return None;
        }
        let (claims, inbox) = mpsc::sync_channel::<String>(CLAIM_RELAY_CAP);
        thread::Builder::new()
            .name("pickaxe-claim-relay".into())
            .spawn(move || {
                let connect = |url: &String| {
                    ElectrumSession::connect_failover_for_deployment(
                        std::slice::from_ref(url),
                        deployment,
                    )
                    .ok()
                };
                let mut sessions: Vec<Option<ElectrumSession>> =
                    endpoints.iter().map(connect).collect();
                let mut retry_at: Vec<Instant> = sessions
                    .iter()
                    .map(|session| {
                        Instant::now()
                            + if session.is_some() {
                                Duration::ZERO
                            } else {
                                CLAIM_RELAY_RETRY
                            }
                    })
                    .collect();
                loop {
                    let raw_tx_hex = match inbox.recv_timeout(CLAIM_RELAY_KEEPALIVE) {
                        Ok(raw_tx_hex) => raw_tx_hex,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            // Keep every relay connection ready, and replace
                            // a dropped one now rather than while a claim races.
                            let now = Instant::now();
                            for ((url, slot), retry) in endpoints
                                .iter()
                                .zip(sessions.iter_mut())
                                .zip(retry_at.iter_mut())
                            {
                                if let Some(session) = slot.as_mut() {
                                    if session.rpc("server.ping", serde_json::json!([])).is_err() {
                                        *slot = None;
                                    }
                                }
                                if slot.is_none() && now >= *retry {
                                    *slot = connect(url);
                                    if slot.is_none() {
                                        *retry = Instant::now() + CLAIM_RELAY_RETRY;
                                    }
                                }
                            }
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    // Connected servers first, so one unreachable server
                    // cannot delay the claim on the others.
                    for slot in sessions.iter_mut() {
                        if let Some(session) = slot.as_mut() {
                            if let Err(error) = session.broadcast_raw(&raw_tx_hex) {
                                if !error.starts_with("rpc error") {
                                    *slot = None;
                                }
                            }
                        }
                    }
                    let now = Instant::now();
                    for ((url, slot), retry) in endpoints
                        .iter()
                        .zip(sessions.iter_mut())
                        .zip(retry_at.iter_mut())
                    {
                        if slot.is_some() || now < *retry {
                            continue;
                        }
                        *slot = connect(url);
                        match slot.as_mut() {
                            Some(session) => {
                                let _ = session.broadcast_raw(&raw_tx_hex);
                            }
                            None => *retry = Instant::now() + CLAIM_RELAY_RETRY,
                        }
                    }
                }
            })
            .ok()?;
        Some(Self { claims })
    }

    /// Queues a claim for the extra servers without blocking the miner.
    fn submit(&self, raw_tx_hex: &str) {
        let _ = self.claims.try_send(raw_tx_hex.to_owned());
    }
}

/// Picks enabled Fulcrum servers of the mining network, other than the active
/// one, to receive relayed claims.
fn relay_fulcrum_endpoints(sources: &SourceCatalog, active_endpoint: &str) -> Vec<String> {
    sources
        .entries()
        .iter()
        .filter(|entry| {
            entry.kind == SourceKind::Fulcrum
                && entry.enabled
                && !entry.banned
                && !entry.endpoint.eq_ignore_ascii_case(active_endpoint)
        })
        .map(|entry| entry.endpoint.clone())
        .take(CLAIM_RELAY_ENDPOINTS)
        .collect()
}

/// Supervisor state that lets a direct claim broadcast first and hand its
/// successor baton to the GPU without waiting for the indexer.
#[derive(Clone, Copy)]
struct ClaimContext<'a> {
    unindexed: &'a UnindexedSpends,
    live: &'a LiveJob,
    relay: Option<&'a ClaimRelay>,
}

/// Reports whether a broadcast error says the node already has the claim,
/// for example because a relayed copy reached it first.
fn broadcast_reports_known(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "txn-already-known",
        "txn-already-in-mempool",
        "already in block chain",
        "already in the block chain",
    ]
    .iter()
    .any(|known| lower.contains(known))
}

// What: a node that refuses a claim's parent because it is not final yet
// answers with one of these reasons: `non-BIP68-final` (the baton it spends
// needs a confirmation first), `bad-txns-nonfinal` or `non-final` (a lock
// time not reached yet). Fulcrum passes it on as `rpc error: {"code":1,
// "message":"the transaction was rejected by network rules.\n\n
// non-BIP68-final (code 64)\n"}`, a node's `sendrawtransaction` as
// `rpc error: {"code":-26,"message":"non-BIP68-final (code 64)"}`, and
// `testmempoolaccept` as that `reject-reason`.
// Why: such a refusal is an answer, not a lost reply: no server holds the
// claim, and the same bytes become valid after the next block. The claim waits
// for that block on the same connection and is sent again; a timeout, a lost
// connection or any other refusal keeps the attempted-and-unknown handling.
// Look here if: a claim refused as not final is never sent again, or a lost
// reply is treated as a refusal.
const NOT_FINAL_REASONS: [&str; 3] = ["non-bip68-final", "bad-txns-nonfinal", "non-final"];

/// Reports whether a node's reason text says the transaction is not final yet.
fn reason_is_not_final(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    NOT_FINAL_REASONS
        .iter()
        .any(|not_final| lower.contains(not_final))
}

/// Reports whether one server's JSON-RPC error answer refuses a transaction
/// as not final yet. `answer` is the error object (or its bare message).
fn rpc_answer_is_not_final(answer: &str) -> bool {
    match serde_json::from_str::<serde_json::Value>(answer.trim()) {
        Ok(serde_json::Value::String(message)) => reason_is_not_final(&message),
        Ok(value) => value
            .get("message")
            .and_then(serde_json::Value::as_str)
            .is_some_and(reason_is_not_final),
        Err(_) => false,
    }
}

/// Reports whether a broadcast error is a not-final refusal from every server
/// that was asked: a Fulcrum or node `rpc error`, or the node failover's list
/// with one such answer per node. A transport failure, a timeout or any other
/// answer anywhere in it makes the outcome unknown.
fn refused_as_not_final(error: &str) -> bool {
    let error = error.trim();
    if let Some(answers) = error.strip_prefix(crate::node::SENDRAW_FAILED) {
        let mut answers = answers
            .lines()
            .filter(|line| !line.trim().is_empty())
            .peekable();
        return answers.peek().is_some()
            && answers.all(|line| {
                line.split_once(": rpc error: ")
                    .is_some_and(|(_, answer)| rpc_answer_is_not_final(answer))
            });
    }
    error
        .strip_prefix("rpc error: ")
        .is_some_and(rpc_answer_is_not_final)
}

const DIRECT_SUBMISSION_JOURNAL_VERSION: u8 = 5;
const DIRECT_SUBMISSION_RESOLUTION_VERSION: u8 = 3;
const SUBMISSION_JOURNAL_VERSION: u8 = 3;
/// Claim journal written by the retired Chipnet batch-payout preview.
const RETIRED_CHIPNET_JOURNAL_VERSION: u8 = 4;
const SUBMISSION_RESOLUTION_VERSION: u8 = 1;
const BATON_LINEAGE_MAX_STEPS: usize = 256;
const VERIFIED_WINNER_DURABILITY_READY: bool = true;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct NativePhotonWorkIdentity {
    height: u32,
    baton_txid: String,
    baton_vout: u32,
    baton_height: u32,
    baton_value_sats: u64,
    commitment_hex: String,
    token_amount: u128,
    age: u32,
    target_le_hex: String,
    reward_raw: u128,
}

impl From<&LiveJob> for NativePhotonWorkIdentity {
    /// Captures the baton identity and generation from a live job.
    fn from(job: &LiveJob) -> Self {
        Self {
            height: job.height,
            baton_txid: job.baton_txid.clone(),
            baton_vout: job.baton_vout,
            baton_height: job.baton_height,
            baton_value_sats: job.baton_value_sats,
            commitment_hex: job.commitment_hex.clone(),
            token_amount: job.token_amount,
            age: job.age,
            target_le_hex: job.target_le_hex.clone(),
            reward_raw: job.reward_raw,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativePhotonEquivalenceProof {
    endpoint: String,
    tip_hash: String,
    proven_work: NativePhotonWorkIdentity,
}

impl NativePhotonEquivalenceProof {
    /// Creates a continuation proof from a verified live snapshot.
    fn from_verified_snapshot(
        endpoint: &str,
        snapshot: &LiveStateSnapshot,
    ) -> Result<Self, String> {
        let endpoint = endpoint.trim();
        if endpoint.is_empty() {
            return Err("native PHOTON equivalence proof requires an endpoint".into());
        }
        if snapshot.tip_hash.len() != 64
            || !snapshot
                .tip_hash
                .chars()
                .all(|character| character.is_ascii_hexdigit())
        {
            return Err(
                "native PHOTON equivalence proof requires a valid same-tip block hash".into(),
            );
        }
        Ok(Self {
            endpoint: endpoint.to_string(),
            tip_hash: snapshot.tip_hash.to_ascii_lowercase(),
            proven_work: NativePhotonWorkIdentity::from(&snapshot.job),
        })
    }

    /// Rejects a snapshot that breaks the verified baton lineage.
    fn validate_continuation(&self, snapshot: &LiveStateSnapshot) -> Result<(), String> {
        if snapshot.job.url.trim() != self.endpoint {
            return Err(format!(
                "native PHOTON proof endpoint changed: proven={} current={}",
                self.endpoint, snapshot.job.url
            ));
        }
        if !snapshot.tip_hash.eq_ignore_ascii_case(&self.tip_hash) {
            return Err(format!(
                "native PHOTON tip changed outside canonical proof: proven={} current={}",
                self.tip_hash, snapshot.tip_hash
            ));
        }
        if self.proven_work != NativePhotonWorkIdentity::from(&snapshot.job) {
            return Err(
                "native PHOTON work changed outside canonical proof; canonical re-proof is required"
                    .into(),
            );
        }
        Ok(())
    }
}

/// Converts elapsed time to the capability clock in milliseconds.
fn source_capability_now_ms(epoch: Instant) -> u64 {
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// What: how long a manual reconnect must still wait, or `None` when it may
/// dial now.
/// Why: see [`MANUAL_RECONNECT_INTERVAL`].
/// Look here if: a press is refused, or presses dial too often.
fn manual_reconnect_wait(last: Option<Instant>, now: Instant) -> Option<Duration> {
    let elapsed = now.saturating_duration_since(last?);
    MANUAL_RECONNECT_INTERVAL
        .checked_sub(elapsed)
        .filter(|wait| !wait.is_zero())
}

/// What: where a manual reconnect goes. A public server is moved to the end,
/// so the next eligible server is dialed first and the current one only if
/// no other answers. A server the miner added (their own Fulcrum) stays
/// first.
/// Why: Reconnect used to dial the current server first, so a miner on a
/// slow or stuck public server pressed it and stayed on the same server.
/// Look here if: Reconnect stays on one public server, or leaves the
/// miner's own server.
fn manual_reconnect_preference(sources: &SourceCatalog, active: &str) -> ReconnectPreference {
    if sources.is_user(SourceKind::Fulcrum, active) {
        ReconnectPreference::PreferActive
    } else {
        ReconnectPreference::RotateAway
    }
}

/// Filters configured Fulcrum endpoints by current source capability.
fn eligible_fulcrum_endpoints(
    sources: &SourceCatalog,
    now_ms: u64,
    rotation_key: u64,
    active_endpoint: Option<&str>,
    preference: ReconnectPreference,
) -> Vec<String> {
    let mut endpoints = sources
        .probe_candidates(SourceKind::Fulcrum, now_ms, AUTO_PROBE_LIMIT, rotation_key)
        .into_iter()
        .map(|entry| entry.endpoint.clone())
        .collect::<Vec<_>>();
    let Some(active) = active_endpoint else {
        return endpoints;
    };
    let active_available = sources.available_at(SourceKind::Fulcrum, active, now_ms);
    match preference {
        ReconnectPreference::PreferActive if active_available => {
            endpoints.retain(|endpoint| !endpoint.eq_ignore_ascii_case(active));
            endpoints.insert(0, active.to_string());
            endpoints.truncate(AUTO_PROBE_LIMIT.max(1));
        }
        ReconnectPreference::SamePeer if active_available => {
            return vec![active.to_string()];
        }
        ReconnectPreference::SamePeer => {
            // In backoff or unknown. Do not quietly substitute another peer.
            return Vec::new();
        }
        ReconnectPreference::RotateAway => {
            endpoints.sort_by_key(|endpoint| endpoint.eq_ignore_ascii_case(active));
        }
        ReconnectPreference::PreferActive => {}
    }
    endpoints
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SettlementState {
    generation_id: u64,
    baton_txid: String,
    baton_vout: u32,
}

impl SettlementState {
    /// Creates a SettlementState for the live mining runtime.
    fn new(generation_id: u64, live: &LiveJob) -> Result<Self, String> {
        if live.baton_vout != 0 {
            return Err(format!(
                "PHOTON settlement requires baton output 0, got {}",
                live.baton_vout
            ));
        }
        Ok(Self {
            generation_id,
            baton_txid: live.baton_txid.clone(),
            baton_vout: live.baton_vout,
        })
    }

    /// Updates the job stamp for a newly verified generation.
    fn restamp(&self, generation_id: u64, live: &LiveJob) -> Result<Self, String> {
        self.ensure_current(self.generation_id, live)?;
        Self::new(generation_id, live)
    }

    /// Rejects a job stamp that no longer matches the current generation.
    fn ensure_current(&self, generation_id: u64, live: &LiveJob) -> Result<(), String> {
        if self.generation_id != generation_id
            || self.baton_txid != live.baton_txid
            || self.baton_vout != live.baton_vout
        {
            return Err("settlement state is stale for the current PHOTON generation".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingSubmission {
    version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    funding_outpoint: Option<String>,
    generation_id: u64,
    expected_height: u32,
    expected_baton_txid: String,
    expected_baton_vout: u32,
    parent_txid: String,
    parent_hex: String,
    settlement_txid: String,
    settlement_hex: String,
    resulting_baton_txid: String,
    resulting_baton_vout: u32,
    resulting_baton_value_sats: u64,
    miner_token_amount: u128,
    donation_token_amount: u128,
    /// A launcher's host win (`direct_host`); absent in every other journal.
    #[serde(default, skip_serializing_if = "is_zero")]
    host_token_amount: u128,
}

fn is_zero(amount: &u128) -> bool {
    *amount == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ResolvedSubmission {
    version: u8,
    journal_version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    funding_outpoint: Option<String>,
    generation_id: u64,
    expected_height: u32,
    expected_baton_txid: String,
    expected_baton_vout: u32,
    parent_txid: String,
    settlement_txid: String,
    parent_attempted: bool,
    parent_accepted: bool,
    observed_height: u32,
    observed_baton_txid: String,
    observed_baton_vout: u32,
    reason: String,
}

impl PendingSubmission {
    /// Derives a durable submission marker path from the journal path.
    fn marker_path(journal_path: &Path, suffix: &str) -> PathBuf {
        let mut path = journal_path.as_os_str().to_os_string();
        path.push(suffix);
        PathBuf::from(path)
    }

    /// Returns the marker path for an attempted parent broadcast.
    fn parent_attempted_path(journal_path: &Path) -> PathBuf {
        Self::marker_path(journal_path, ".parent-attempted")
    }

    /// Returns the marker path for an accepted parent broadcast.
    fn parent_accepted_path(journal_path: &Path) -> PathBuf {
        Self::marker_path(journal_path, ".parent-accepted")
    }

    /// Returns the record path for a parent refused as not final yet.
    fn parent_not_final_path(journal_path: &Path) -> PathBuf {
        Self::marker_path(journal_path, ".parent-not-final")
    }

    /// Checks whether a durable marker names the expected parent transaction.
    fn marker_present(path: &Path, expected_parent_txid: &str) -> Result<bool, String> {
        let marker = match fs::read_to_string(path) {
            Ok(marker) => marker,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(format!(
                    "read pending-submission progress marker {}: {error}",
                    path.display()
                ))
            }
        };
        if marker.trim().eq_ignore_ascii_case(expected_parent_txid) {
            Ok(true)
        } else {
            Err(format!(
                "pending-submission progress marker {} does not match parent txid",
                path.display()
            ))
        }
    }

    /// Durably records a parent transaction identifier in a marker file.
    fn persist_marker(path: &Path, parent_txid: &str) -> Result<(), String> {
        let parent = path
            .parent()
            .ok_or("pending-submission progress marker has no parent directory")?;
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "create pending-submission progress directory {}: {error}",
                parent.display()
            )
        })?;
        if Self::marker_present(path, parent_txid)? {
            return Self::sync_committed(path, parent);
        }

        let temporary = Self::marker_path(path, ".tmp");
        if temporary.exists() {
            fs::remove_file(&temporary).map_err(|error| {
                format!(
                    "remove stale pending-submission progress temporary file {}: {error}",
                    temporary.display()
                )
            })?;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| {
                format!(
                    "create pending-submission progress temporary file {}: {error}",
                    temporary.display()
                )
            })?;
        if let Err(error) = file
            .write_all(parent_txid.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_all())
        {
            let _ = fs::remove_file(&temporary);
            return Err(format!(
                "write pending-submission progress marker {}: {error}",
                temporary.display()
            ));
        }
        drop(file);
        if let Err(error) = fs::rename(&temporary, path) {
            let _ = fs::remove_file(&temporary);
            return Err(format!(
                "commit pending-submission progress marker {}: {error}",
                path.display()
            ));
        }
        Self::sync_committed(path, parent)
    }

    /// Checks whether the parent broadcast attempt was durably recorded.
    fn parent_attempted(&self, journal_path: &Path) -> Result<bool, String> {
        Self::marker_present(
            &Self::parent_attempted_path(journal_path),
            &self.parent_txid,
        )
    }

    /// Checks whether acceptance of the parent was durably recorded.
    fn parent_accepted(&self, journal_path: &Path) -> Result<bool, String> {
        Self::marker_present(&Self::parent_accepted_path(journal_path), &self.parent_txid)
    }

    /// Persists the parent-attempt marker before broadcasting.
    fn mark_parent_attempted(&self, journal_path: &Path) -> Result<(), String> {
        Self::persist_marker(
            &Self::parent_attempted_path(journal_path),
            &self.parent_txid,
        )
    }

    /// Persists the parent-acceptance marker after broadcasting.
    fn mark_parent_accepted(&self, journal_path: &Path) -> Result<(), String> {
        self.mark_parent_attempted(journal_path)?;
        Self::persist_marker(&Self::parent_accepted_path(journal_path), &self.parent_txid)
    }

    // The journal record
    // What: `<journal>.parent-not-final` says the latest send (or node
    // mempool check) of the journaled parent was refused as not final yet,
    // so no server holds it. It is one line, `<parent txid> <tip height>`,
    // the height the refusal was seen at; the same bytes go out again once
    // the tip is higher. It is removed before every send and written again
    // only after another such refusal, so a crash or lost reply during a
    // send leaves the claim attempted and unknown, as before. The journal
    // itself and `.parent-attempted` keep their format and meaning: an older
    // Pickaxe ignores this file, and a record naming another parent, or one
    // that cannot be read, allows nothing.
    // Look here if: a claim waiting for a block is sent again too early, or
    // never.
    /// The tip height of the parent's latest not-final refusal, when that
    /// refusal is its latest outcome.
    fn parent_not_final(&self, journal_path: &Path) -> Result<Option<u32>, String> {
        let path = Self::parent_not_final_path(journal_path);
        let record = match fs::read_to_string(&path) {
            Ok(record) => record,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "read pending-submission not-final record {}: {error}",
                    path.display()
                ))
            }
        };
        let mut fields = record.split_whitespace();
        Ok(
            match (
                fields.next(),
                fields.next().map(str::parse::<u32>),
                fields.next(),
            ) {
                (Some(txid), Some(Ok(height)), None)
                    if txid.eq_ignore_ascii_case(&self.parent_txid) =>
                {
                    Some(height)
                }
                _ => None,
            },
        )
    }

    /// Durably records that the parent was refused as not final at `height`.
    fn mark_parent_not_final(&self, journal_path: &Path, height: u32) -> Result<(), String> {
        let path = Self::parent_not_final_path(journal_path);
        let parent = path
            .parent()
            .ok_or("pending-submission not-final record has no parent directory")?;
        let temporary = Self::marker_path(&path, ".tmp");
        let _ = fs::remove_file(&temporary);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| {
                format!(
                    "create pending-submission not-final record {}: {error}",
                    temporary.display()
                )
            })?;
        if let Err(error) = file
            .write_all(format!("{} {height}\n", self.parent_txid).as_bytes())
            .and_then(|()| file.sync_all())
        {
            let _ = fs::remove_file(&temporary);
            return Err(format!(
                "write pending-submission not-final record {}: {error}",
                temporary.display()
            ));
        }
        drop(file);
        Self::clear_parent_not_final(journal_path)?;
        if let Err(error) = fs::rename(&temporary, &path) {
            let _ = fs::remove_file(&temporary);
            return Err(format!(
                "commit pending-submission not-final record {}: {error}",
                path.display()
            ));
        }
        Self::sync_committed(&path, parent)
    }

    /// Removes the not-final record before a send whose outcome is not known
    /// yet, or with the journal.
    fn clear_parent_not_final(journal_path: &Path) -> Result<(), String> {
        let path = Self::parent_not_final_path(journal_path);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(format!(
                    "remove pending-submission not-final record {}: {error}",
                    path.display()
                ))
            }
        }
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            fs::File::open(parent)
                .and_then(|directory| directory.sync_all())
                .map_err(|error| {
                    format!(
                        "sync pending-submission journal directory {}: {error}",
                        parent.display()
                    )
                })?;
        }
        Ok(())
    }

    /// Constructs a pending submission from verified winner and baton data.
    #[cfg(test)]
    fn from_verified(
        winner: &VerifiedWinner,
        settlement: &reward::PreparedSelfFundedSettlement,
    ) -> Result<Self, String> {
        let parent_txid = reward::transaction_id(&winner.transaction);
        if parent_txid != settlement.parent_txid {
            return Err("settlement parent txid does not match verified PHOTON winner".into());
        }
        let pending = Self {
            version: SUBMISSION_JOURNAL_VERSION,
            network: None,
            mode: None,
            funding_outpoint: None,
            generation_id: winner.generation_id,
            expected_height: winner.height,
            expected_baton_txid: winner.baton_txid.clone(),
            expected_baton_vout: winner.baton_vout,
            parent_txid,
            parent_hex: hex::encode(&winner.transaction),
            settlement_txid: settlement.settlement_txid.clone(),
            settlement_hex: hex::encode(&settlement.raw_settlement),
            resulting_baton_txid: settlement.settlement_txid.clone(),
            resulting_baton_vout: 0,
            resulting_baton_value_sats: settlement.baton_output_value_sats,
            miner_token_amount: settlement.miner_token_amount,
            donation_token_amount: settlement.donation_token_amount,
            host_token_amount: 0,
        };
        pending.validate()?;
        Ok(pending)
    }

    fn from_direct(
        winner: &VerifiedWinner,
        live: &LiveJob,
        cfg: &RuntimeConfig,
        recipient: crate::donation::Recipient,
    ) -> Result<Self, String> {
        let parent_txid = reward::transaction_id(&winner.transaction);
        let amount =
            tx::t2_parent_reward_amount(&winner.transaction, live.token_amount, live.reward_raw)?;
        let pending = Self {
            version: DIRECT_SUBMISSION_JOURNAL_VERSION,
            network: Some(cfg.network.as_str().into()),
            mode: Some(
                match recipient {
                    crate::donation::Recipient::Miner => "direct_miner",
                    crate::donation::Recipient::Project => "direct_project",
                    crate::donation::Recipient::Collaborator => "direct_collaborator",
                    crate::donation::Recipient::Host => "direct_host",
                }
                .into(),
            ),
            funding_outpoint: None,
            generation_id: winner.generation_id,
            expected_height: winner.height,
            expected_baton_txid: winner.baton_txid.clone(),
            expected_baton_vout: winner.baton_vout,
            parent_txid: parent_txid.clone(),
            parent_hex: hex::encode(&winner.transaction),
            settlement_txid: parent_txid.clone(),
            settlement_hex: hex::encode(&winner.transaction),
            resulting_baton_txid: parent_txid,
            resulting_baton_vout: 0,
            resulting_baton_value_sats: reward::successor_baton(
                &winner.transaction,
                cfg.token.photon_deployment(cfg.network),
            )?
            .value_sats,
            miner_token_amount: if recipient == crate::donation::Recipient::Miner {
                amount
            } else {
                0
            },
            donation_token_amount: if matches!(
                recipient,
                crate::donation::Recipient::Project | crate::donation::Recipient::Collaborator
            ) {
                amount
            } else {
                0
            },
            host_token_amount: if recipient == crate::donation::Recipient::Host {
                amount
            } else {
                0
            },
        };
        pending.validate()?;
        Ok(pending)
    }

    fn is_direct(&self) -> bool {
        self.version == DIRECT_SUBMISSION_JOURNAL_VERSION
            && matches!(self.network.as_deref(), Some("mainnet" | "chipnet"))
            && matches!(
                self.mode.as_deref(),
                Some("direct_miner" | "direct_project" | "direct_collaborator" | "direct_host")
            )
    }

    fn require_network(&self, network: MiningNetwork) -> Result<(), String> {
        if self.is_direct() && self.network.as_deref() == Some(network.as_str()) {
            return Ok(());
        }
        match network {
            MiningNetwork::Mainnet if self.version == SUBMISSION_JOURNAL_VERSION => Ok(()),
            _ => Err(
                "pending PHOTON submission network or mode does not match mining network".into(),
            ),
        }
    }

    /// Validates PendingSubmission state before use by the live mining runtime.
    fn validate(&self) -> Result<(), String> {
        if self.version == RETIRED_CHIPNET_JOURNAL_VERSION {
            return Err(
                "this pending claim comes from the retired Chipnet batch-payout preview; it can only hold Chipnet test rewards, so delete pending-reward-chipnet.json and its markers to continue"
                    .into(),
            );
        }
        if self.version != SUBMISSION_JOURNAL_VERSION
            && self.version != DIRECT_SUBMISSION_JOURNAL_VERSION
        {
            return Err(format!(
                "unsupported pending-submission journal version {}",
                self.version
            ));
        }
        if self.expected_baton_txid.len() != 64
            || !self
                .expected_baton_txid
                .chars()
                .all(|value| value.is_ascii_hexdigit())
        {
            return Err("pending submission has invalid PHOTON baton txid".into());
        }
        if self.generation_id == 0 {
            return Err("pending submission has invalid generation id".into());
        }
        if self.resulting_baton_vout != 0 {
            return Err("pending submission resulting PHOTON baton must be output 0".into());
        }
        if self.version == SUBMISSION_JOURNAL_VERSION
            && self.resulting_baton_txid != self.settlement_txid
        {
            return Err(
                "pending submission resulting baton txid must equal settlement txid".into(),
            );
        }
        if self.version == DIRECT_SUBMISSION_JOURNAL_VERSION {
            if !self.is_direct()
                || self.funding_outpoint.is_some()
                || self.resulting_baton_txid != self.parent_txid
                || self.settlement_txid != self.parent_txid
                || self.settlement_hex != self.parent_hex
                || (self.mode.as_deref() == Some("direct_miner") && self.donation_token_amount != 0)
                || (self.mode.as_deref() != Some("direct_miner") && self.miner_token_amount != 0)
                || (self.mode.as_deref() == Some("direct_host")) != (self.host_token_amount != 0)
                || (self.mode.as_deref() == Some("direct_host") && self.donation_token_amount != 0)
            {
                return Err("invalid direct-reward journal".into());
            }
        } else if self.network.is_some()
            || self.mode.is_some()
            || self.funding_outpoint.is_some()
            || self.host_token_amount != 0
        {
            return Err("legacy mainnet journal cannot select chipnet funding".into());
        }
        let reward_amount = self
            .miner_token_amount
            .checked_add(self.donation_token_amount)
            .and_then(|amount| amount.checked_add(self.host_token_amount))
            .ok_or("pending submission reward token amount overflow")?;
        let expected_donation =
            reward_amount.saturating_mul(u128::from(crate::config::DONATION_BPS)) / 10_000;
        if !self.is_direct()
            && (self.donation_token_amount != expected_donation
                || self.miner_token_amount != reward_amount - expected_donation)
        {
            return Err("pending submission does not encode the exact 98/2 reward split".into());
        }
        for (label, expected, raw_hex) in [
            (
                "parent",
                self.parent_txid.as_str(),
                self.parent_hex.as_str(),
            ),
            (
                "settlement",
                self.settlement_txid.as_str(),
                self.settlement_hex.as_str(),
            ),
        ] {
            if expected.len() != 64 || !expected.chars().all(|value| value.is_ascii_hexdigit()) {
                return Err(format!("pending submission has invalid {label} txid"));
            }
            let raw = hex::decode(raw_hex)
                .map_err(|error| format!("pending submission {label} hex: {error}"))?;
            if raw.is_empty() {
                return Err(format!("pending submission {label} transaction is empty"));
            }
            let actual = reward::transaction_id(&raw);
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(format!(
                    "pending submission {label} txid does not match journaled bytes"
                ));
            }
        }
        if self.is_direct() {
            let network = MiningNetwork::parse(
                self.network
                    .as_deref()
                    .ok_or("direct journal has no network")?,
            )?;
            reward::validate_direct_reward_record(
                &hex::decode(&self.parent_hex).map_err(|e| e.to_string())?,
                crate::config::MiningToken::Photon.photon_deployment(network),
                self.resulting_baton_value_sats,
                reward_amount,
            )?;
            let (txid, vout) = first_input_outpoint(&self.parent_hex)?;
            if !txid.eq_ignore_ascii_case(&self.expected_baton_txid)
                || vout != self.expected_baton_vout
            {
                return Err("direct reward journal spends a different baton".into());
            }
        }
        Ok(())
    }

    /// Checks whether the pending submission still targets the live baton.
    /// Reports whether the live baton is still the one this winner spends or
    /// the parent's own output: the source has not caught up with the
    /// settlement yet, and no lineage walk can prove anything from there.
    fn live_baton_precedes_settlement(&self, live: &LiveJob) -> bool {
        self.expected_baton_is_current(live)
            || (live.baton_vout == 0 && live.baton_txid.eq_ignore_ascii_case(&self.parent_txid))
    }

    fn expected_baton_is_current(&self, live: &LiveJob) -> bool {
        self.expected_baton_txid
            .eq_ignore_ascii_case(&live.baton_txid)
            && self.expected_baton_vout == live.baton_vout
    }

    /// Loads PendingSubmission state needed by the live mining runtime.
    fn load(path: &Path) -> Result<Option<Self>, String> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "read pending-submission journal {}: {error}",
                    path.display()
                ))
            }
        };
        let pending: Self = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "parse pending-submission journal {}: {error}",
                path.display()
            )
        })?;
        pending.validate()?;
        Ok(Some(pending))
    }

    /// Atomically stores a newly prepared submission journal.
    fn persist_new(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        let parent = path
            .parent()
            .ok_or("pending-submission journal path has no parent directory")?;
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "create pending-submission journal directory {}: {error}",
                parent.display()
            )
        })?;
        if path.exists() {
            if Self::load(path)?.as_ref() == Some(self) {
                return Self::sync_committed(path, parent);
            }
            return Err(format!(
                "different pending-submission journal already exists at {}",
                path.display()
            ));
        }
        for marker in [
            Self::parent_attempted_path(path),
            Self::parent_accepted_path(path),
        ] {
            if marker.exists() {
                return Err(format!(
                    "orphan pending-submission progress marker exists at {}",
                    marker.display()
                ));
            }
        }
        // A not-final record left by an earlier claim (an older Pickaxe
        // removes a resolved journal without it) only ever allows resending
        // that claim's own bytes; this new claim has never been sent.
        Self::clear_parent_not_final(path)?;

        let temporary = path.with_extension("json.tmp");
        if temporary.exists() {
            fs::remove_file(&temporary).map_err(|error| {
                format!(
                    "remove stale pending-submission temporary file {}: {error}",
                    temporary.display()
                )
            })?;
        }
        let bytes = serde_json::to_vec(self)
            .map_err(|error| format!("serialize pending-submission journal: {error}"))?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| {
                format!(
                    "create pending-submission temporary file {}: {error}",
                    temporary.display()
                )
            })?;
        if let Err(error) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
            let _ = fs::remove_file(&temporary);
            return Err(format!(
                "write pending-submission journal {}: {error}",
                temporary.display()
            ));
        }
        drop(file);
        if let Err(error) = fs::rename(&temporary, path) {
            let _ = fs::remove_file(&temporary);
            return Err(format!(
                "commit pending-submission journal {}: {error}",
                path.display()
            ));
        }
        Self::sync_committed(path, parent)
    }

    /// Syncs the committed journal and its parent directory to storage.
    fn sync_committed(path: &Path, _parent: &Path) -> Result<(), String> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .and_then(|file| file.sync_all())
            .map_err(|error| {
                format!(
                    "sync committed pending-submission journal {}: {error}",
                    path.display()
                )
            })?;
        #[cfg(unix)]
        fs::File::open(_parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| {
                format!(
                    "sync pending-submission journal directory {}: {error}",
                    _parent.display()
                )
            })?;
        Ok(())
    }

    /// Removes the durable journal after submission resolution.
    fn remove(path: &Path) -> Result<(), String> {
        Self::clear_parent_not_final(path)?;
        for marker in [
            Self::parent_accepted_path(path),
            Self::parent_attempted_path(path),
        ] {
            match fs::remove_file(&marker) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "remove pending-submission progress marker {}: {error}",
                        marker.display()
                    ))
                }
            }
        }
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "remove pending-submission journal {}: {error}",
                path.display()
            )),
        }
    }
}

impl ResolvedSubmission {
    /// Derives the stale-resolution record path from the journal path.
    fn path(journal_path: &Path) -> PathBuf {
        let mut path = journal_path.as_os_str().to_os_string();
        path.push(".resolved");
        PathBuf::from(path)
    }

    /// Captures the evidence required to resolve a stale submission.
    fn from_stale(
        pending: &PendingSubmission,
        fresh: &LiveJob,
        journal_path: &Path,
    ) -> Result<Self, String> {
        pending.validate()?;
        let parent_attempted = pending.parent_attempted(journal_path)?;
        let parent_accepted = pending.parent_accepted(journal_path)?;
        // A direct claim pays its reward inside the parent itself, so if it
        // still confirms, the recipient is paid regardless of this record.
        // The caller only reports it stale once the server does not know the
        // parent and the baton it spent belongs to another transaction.
        let conflicted = pending.is_direct() && parent_attempted;
        if parent_accepted && !conflicted {
            return Err(
                "refusing to resolve a PHOTON winner as stale after parent acceptance".into(),
            );
        }
        if parent_attempted && !conflicted {
            return Err(
                "refusing to resolve a PHOTON winner as stale after a parent broadcast attempt; the durable journal must be retained until the parent outcome is proven"
                    .into(),
            );
        }
        if fresh.baton_txid.eq_ignore_ascii_case(&pending.parent_txid) && fresh.baton_vout == 0 {
            return Err(
                "refusing to resolve a PHOTON winner as stale while its parent baton is live"
                    .into(),
            );
        }
        if pending.expected_baton_is_current(fresh) {
            return Err(
                "refusing to resolve a PHOTON winner as stale while its expected baton is live"
                    .into(),
            );
        }

        Ok(Self {
            version: if pending.is_direct() {
                DIRECT_SUBMISSION_RESOLUTION_VERSION
            } else {
                SUBMISSION_RESOLUTION_VERSION
            },
            journal_version: pending.version,
            network: pending.network.clone(),
            mode: pending.mode.clone(),
            funding_outpoint: pending.funding_outpoint.clone(),
            generation_id: pending.generation_id,
            expected_height: pending.expected_height,
            expected_baton_txid: pending.expected_baton_txid.clone(),
            expected_baton_vout: pending.expected_baton_vout,
            parent_txid: pending.parent_txid.clone(),
            settlement_txid: pending.settlement_txid.clone(),
            parent_attempted,
            parent_accepted,
            observed_height: fresh.height,
            observed_baton_txid: fresh.baton_txid.clone(),
            observed_baton_vout: fresh.baton_vout,
            reason: if conflicted {
                "conflicted"
            } else {
                "stale-unbroadcast"
            }
            .into(),
        })
    }

    /// Captures a confirmed submission and its resulting live baton.
    fn from_confirmed(pending: &PendingSubmission, fresh: &LiveJob) -> Result<Self, String> {
        pending.validate()?;
        Ok(Self {
            version: if pending.is_direct() {
                DIRECT_SUBMISSION_RESOLUTION_VERSION
            } else {
                SUBMISSION_RESOLUTION_VERSION
            },
            journal_version: pending.version,
            network: pending.network.clone(),
            mode: pending.mode.clone(),
            funding_outpoint: pending.funding_outpoint.clone(),
            generation_id: pending.generation_id,
            expected_height: pending.expected_height,
            expected_baton_txid: pending.expected_baton_txid.clone(),
            expected_baton_vout: pending.expected_baton_vout,
            parent_txid: pending.parent_txid.clone(),
            settlement_txid: pending.settlement_txid.clone(),
            parent_attempted: true,
            parent_accepted: true,
            observed_height: fresh.height,
            observed_baton_txid: fresh.baton_txid.clone(),
            observed_baton_vout: fresh.baton_vout,
            reason: "confirmed".into(),
        })
    }

    /// Validates ResolvedSubmission state before use by the live mining runtime.
    fn validate(&self) -> Result<(), String> {
        if self.version != SUBMISSION_RESOLUTION_VERSION
            && self.version != DIRECT_SUBMISSION_RESOLUTION_VERSION
        {
            return Err(format!(
                "unsupported resolved-submission version {}",
                self.version
            ));
        }
        if self.journal_version != SUBMISSION_JOURNAL_VERSION
            && self.journal_version != DIRECT_SUBMISSION_JOURNAL_VERSION
        {
            return Err(format!(
                "resolved submission references unsupported journal version {}",
                self.journal_version
            ));
        }
        if (self.journal_version == DIRECT_SUBMISSION_JOURNAL_VERSION
            && (self.version != DIRECT_SUBMISSION_RESOLUTION_VERSION
                || !matches!(self.network.as_deref(), Some("mainnet" | "chipnet"))
                || !matches!(
                    self.mode.as_deref(),
                    Some("direct_miner" | "direct_project" | "direct_collaborator" | "direct_host")
                )
                || self.funding_outpoint.is_some()
                || self.parent_txid != self.settlement_txid))
            || (self.journal_version == SUBMISSION_JOURNAL_VERSION
                && (self.version != SUBMISSION_RESOLUTION_VERSION
                    || self.network.is_some()
                    || self.mode.is_some()
                    || self.funding_outpoint.is_some()))
        {
            return Err("resolved submission network, mode, or version mismatch".into());
        }
        for (label, txid) in [
            ("expected baton", self.expected_baton_txid.as_str()),
            ("parent", self.parent_txid.as_str()),
            ("settlement", self.settlement_txid.as_str()),
            ("observed baton", self.observed_baton_txid.as_str()),
        ] {
            if txid.len() != 64 || !txid.chars().all(|value| value.is_ascii_hexdigit()) {
                return Err(format!("resolved submission has invalid {label} txid"));
            }
        }
        match self.reason.as_str() {
            "stale-unbroadcast" => {
                if self.parent_accepted {
                    return Err("resolved stale submission cannot have an accepted parent".into());
                }
            }
            "conflicted" => {
                if self.journal_version != DIRECT_SUBMISSION_JOURNAL_VERSION
                    || !self.parent_attempted
                {
                    return Err("only an attempted direct claim can resolve as conflicted".into());
                }
            }
            "confirmed" => {
                if !self.parent_attempted || !self.parent_accepted {
                    return Err(
                        "confirmed submission must record an attempted and accepted parent".into(),
                    );
                }
            }
            _ => return Err("resolved submission has an unsupported resolution reason".into()),
        }
        Ok(())
    }

    /// Loads ResolvedSubmission state needed by the live mining runtime.
    fn load(journal_path: &Path) -> Result<Option<Self>, String> {
        let path = Self::path(journal_path);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "read resolved-submission record {}: {error}",
                    path.display()
                ))
            }
        };
        let resolved: Self = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "parse resolved-submission record {}: {error}",
                path.display()
            )
        })?;
        resolved.validate()?;
        Ok(Some(resolved))
    }

    /// Atomically stores the latest stale-resolution evidence.
    fn persist_latest(&self, journal_path: &Path) -> Result<(), String> {
        self.validate()?;
        let path = Self::path(journal_path);
        let parent = path
            .parent()
            .ok_or("resolved-submission record has no parent directory")?;
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "create resolved-submission directory {}: {error}",
                parent.display()
            )
        })?;
        if Self::load(journal_path)?.as_ref() == Some(self) {
            return PendingSubmission::sync_committed(&path, parent);
        }

        let temporary = PendingSubmission::marker_path(&path, ".tmp");
        if temporary.exists() {
            fs::remove_file(&temporary).map_err(|error| {
                format!(
                    "remove stale resolved-submission temporary file {}: {error}",
                    temporary.display()
                )
            })?;
        }
        let bytes = serde_json::to_vec(self)
            .map_err(|error| format!("serialize resolved-submission record: {error}"))?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| {
                format!(
                    "create resolved-submission temporary file {}: {error}",
                    temporary.display()
                )
            })?;
        if let Err(error) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
            let _ = fs::remove_file(&temporary);
            return Err(format!(
                "write resolved-submission record {}: {error}",
                temporary.display()
            ));
        }
        drop(file);

        if path.exists() {
            fs::remove_file(&path).map_err(|error| {
                format!(
                    "replace resolved-submission record {}: {error}",
                    path.display()
                )
            })?;
        }
        if let Err(error) = fs::rename(&temporary, &path) {
            let _ = fs::remove_file(&temporary);
            return Err(format!(
                "commit resolved-submission record {}: {error}",
                path.display()
            ));
        }
        PendingSubmission::sync_committed(&path, parent)
    }
}

/// Records and resolves a submission whose baton became stale.
fn resolve_stale_submission(
    pending: &PendingSubmission,
    fresh: &LiveJob,
    journal_path: &Path,
) -> Result<(), String> {
    let resolved = ResolvedSubmission::from_stale(pending, fresh, journal_path)?;
    resolved.persist_latest(journal_path)?;
    PendingSubmission::remove(journal_path)
}

/// Records a confirmed settlement before resuming search.
fn resolve_confirmed_submission(
    pending: &PendingSubmission,
    fresh: &LiveJob,
    journal_path: &Path,
) -> Result<(), String> {
    let resolved = ResolvedSubmission::from_confirmed(pending, fresh)?;
    resolved.persist_latest(journal_path)?;
    PendingSubmission::remove(journal_path)
}

/// Returns the durable path used for pending submission recovery.
fn submission_journal_path(network: MiningNetwork) -> PathBuf {
    let file = match network {
        MiningNetwork::Mainnet => "pending-reward.json",
        MiningNetwork::Chipnet => "pending-reward-chipnet.json",
    };
    #[cfg(target_os = "windows")]
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(base).join("Pickaxe Miner").join(file);
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Some(base) = std::env::var_os("XDG_STATE_HOME") {
            return PathBuf::from(base).join("pickaxe-miner").join(file);
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("pickaxe-miner")
                .join(file);
        }
    }

    std::env::temp_dir().join("pickaxe-miner").join(file)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubmissionDecision {
    BroadcastSettlement,
    BroadcastParentThenSettlement,
    AwaitParentResolution,
    StaleUnbroadcast,
}

/// Chooses a recovery action from journal and live-chain evidence.
fn submission_decision(
    parent_known: bool,
    parent_attempted: bool,
    live_matches_expected: bool,
) -> SubmissionDecision {
    if parent_known {
        SubmissionDecision::BroadcastSettlement
    } else if live_matches_expected {
        SubmissionDecision::BroadcastParentThenSettlement
    } else if parent_attempted {
        SubmissionDecision::AwaitParentResolution
    } else {
        SubmissionDecision::StaleUnbroadcast
    }
}

enum SubmissionAttempt {
    Complete(Box<LiveJob>),
    StaleUnbroadcast(Box<LiveJob>),
    AwaitingBaton(String),
    /// The parent was refused as not final at this tip height and no server
    /// holds it; the same bytes are sent again after the next block.
    AwaitingBlock(u32),
}

/// Describes a claim that waits for a block, for logs and the TUI.
fn not_final_wait_message(parent_txid: &str, height: u32) -> String {
    format!(
        "PHOTON claim {parent_txid} is not final until its baton confirms (refused at height {height}); the same transaction is sent again after the next block"
    )
}

/// Checks whether the live job directly names the resulting baton.
fn resulting_baton_is_authoritative(pending: &PendingSubmission, fresh: &LiveJob) -> bool {
    fresh
        .baton_txid
        .eq_ignore_ascii_case(&pending.resulting_baton_txid)
        && fresh.baton_vout == pending.resulting_baton_vout
}

/// Decodes a compact-size integer and advances the byte offset.
fn read_compact_size(bytes: &[u8], offset: &mut usize) -> Result<u64, String> {
    let marker = *bytes
        .get(*offset)
        .ok_or("transaction ended before CompactSize")?;
    *offset += 1;
    let (value, width) = match marker {
        0x00..=0xfc => (u64::from(marker), 0usize),
        0xfd => {
            let slice = bytes
                .get(*offset..*offset + 2)
                .ok_or("transaction ended inside CompactSize u16")?;
            (u64::from(u16::from_le_bytes([slice[0], slice[1]])), 2)
        }
        0xfe => {
            let slice = bytes
                .get(*offset..*offset + 4)
                .ok_or("transaction ended inside CompactSize u32")?;
            (
                u64::from(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])),
                4,
            )
        }
        0xff => {
            let slice = bytes
                .get(*offset..*offset + 8)
                .ok_or("transaction ended inside CompactSize u64")?;
            (
                u64::from_le_bytes([
                    slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
                ]),
                8,
            )
        }
    };
    *offset += width;
    Ok(value)
}

/// Extracts the first input outpoint from a raw transaction.
pub(crate) fn first_input_outpoint(raw_tx_hex: &str) -> Result<(String, u32), String> {
    let raw = hex::decode(raw_tx_hex.trim())
        .map_err(|error| format!("decode PHOTON lineage transaction: {error}"))?;
    if raw.len() < 5 {
        return Err("PHOTON lineage transaction is too short".into());
    }
    let mut offset = 4usize;
    let input_count = read_compact_size(&raw, &mut offset)?;
    if input_count == 0 {
        return Err("PHOTON lineage transaction has no inputs".into());
    }
    let prev_hash = raw
        .get(offset..offset + 32)
        .ok_or("PHOTON lineage transaction is truncated before input 0 txid")?;
    offset += 32;
    let prev_vout = raw
        .get(offset..offset + 4)
        .ok_or("PHOTON lineage transaction is truncated before input 0 vout")?;
    let mut display_hash = prev_hash.to_vec();
    display_hash.reverse();
    Ok((
        hex::encode(display_hash),
        u32::from_le_bytes([prev_vout[0], prev_vout[1], prev_vout[2], prev_vout[3]]),
    ))
}

/// Follows transaction ancestry to prove descent from the expected baton.
///
/// `boundaries` are batons older than the ancestor on its own lineage (the
/// winner's parent and the baton that parent spent). Reaching one without
/// passing through the ancestor proves a different lineage, so the walk
/// stops there instead of searching further back through history.
fn prove_baton_descends_from<F>(
    current_txid: &str,
    current_vout: u32,
    ancestor_txid: &str,
    ancestor_vout: u32,
    boundaries: &[&str],
    mut fetch_raw: F,
) -> Result<bool, String>
where
    F: FnMut(&str) -> Result<String, String>,
{
    if current_vout != 0 || ancestor_vout != 0 {
        return Ok(false);
    }
    if current_txid.eq_ignore_ascii_case(ancestor_txid) {
        return Ok(true);
    }

    let mut cursor = current_txid.to_string();
    for _ in 0..BATON_LINEAGE_MAX_STEPS {
        let raw = fetch_raw(&cursor)?;
        let raw_bytes = hex::decode(raw.trim())
            .map_err(|error| format!("decode PHOTON lineage transaction: {error}"))?;
        let actual_txid = reward::transaction_id(&raw_bytes);
        if !actual_txid.eq_ignore_ascii_case(&cursor) {
            return Err(format!(
                "PHOTON baton lineage transaction bytes do not match requested txid {cursor}"
            ));
        }
        let (previous_txid, previous_vout) = first_input_outpoint(&raw)?;
        if previous_vout != 0 {
            return Ok(false);
        }
        if previous_txid.eq_ignore_ascii_case(ancestor_txid) {
            return Ok(previous_vout == ancestor_vout);
        }
        if boundaries
            .iter()
            .any(|boundary| previous_txid.eq_ignore_ascii_case(boundary))
        {
            return Ok(false);
        }
        if previous_txid.eq_ignore_ascii_case(&cursor) {
            return Err("PHOTON baton lineage contains a transaction cycle".into());
        }
        cursor = previous_txid;
    }

    Err(format!(
        "PHOTON baton lineage exceeded the bounded {BATON_LINEAGE_MAX_STEPS}-transaction recovery window: live_baton={current_txid}:{current_vout} expected_ancestor={ancestor_txid}:{ancestor_vout} last_cursor={cursor}:0"
    ))
}

/// Accepts only a live baton matching or proven descended from the result.
fn resulting_baton_is_authoritative_or_descendant(
    session: &mut ElectrumSession,
    pending: &PendingSubmission,
    fresh: &LiveJob,
) -> Result<bool, String> {
    if resulting_baton_is_authoritative(pending, fresh) {
        return Ok(true);
    }
    prove_baton_descends_from(
        &fresh.baton_txid,
        fresh.baton_vout,
        &pending.resulting_baton_txid,
        pending.resulting_baton_vout,
        &[&pending.parent_txid, &pending.expected_baton_txid],
        |txid| {
            match session.rpc(
                "blockchain.transaction.get",
                serde_json::json!([txid, false]),
            )? {
                serde_json::Value::String(raw) => Ok(raw),
                other => Err(format!(
                    "Fulcrum returned non-hex transaction data while proving PHOTON baton lineage: {other}"
                )),
            }
        },
    )
}

/// Builds the job for the baton a journaled direct winner creates. `chain`
/// supplies the tip context; the baton fields come from the signed parent, so
/// they match what an indexer reports once it lists the unconfirmed parent.
fn successor_live_job(
    pending: &PendingSubmission,
    chain: &LiveJob,
    cfg: &RuntimeConfig,
) -> Result<LiveJob, String> {
    if !pending.is_direct() {
        return Err("only direct PHOTON rewards can mine their successor baton early".into());
    }
    let raw = hex::decode(&pending.parent_hex)
        .map_err(|error| format!("pending submission parent hex: {error}"))?;
    let baton = reward::successor_baton(&raw, cfg.token.photon_deployment(cfg.network))?;
    if baton.value_sats != pending.resulting_baton_value_sats {
        return Err("successor baton value disagrees with the journaled winner".into());
    }
    // An unconfirmed baton has age 0 regardless of the current tip height.
    let derived = crate::protocol::derive_photon_state(
        &baton.commitment_hex,
        baton.token_amount,
        chain.height,
        0,
        None,
    )?;
    Ok(LiveJob {
        url: chain.url.clone(),
        server_version: chain.server_version.clone(),
        height: chain.height,
        tip_hash: chain.tip_hash.clone(),
        baton_txid: pending.parent_txid.to_ascii_lowercase(),
        baton_vout: pending.resulting_baton_vout,
        baton_height: 0,
        baton_value_sats: baton.value_sats,
        relay_fee_sats_per_kb: chain.relay_fee_sats_per_kb,
        commitment_hex: baton.commitment_hex,
        token_amount: baton.token_amount,
        age: derived.age,
        target_le_hex: derived.target_le_hex,
        reward_raw: derived.reward_raw,
    })
}

/// Classifies a refreshed job after broadcast without walking ancestry from
/// the still-live input baton toward a transaction that has just spent it.
fn resolve_post_broadcast_baton<F>(
    pending: &PendingSubmission,
    fresh: LiveJob,
    waiting_message: &str,
    unproven_message: &str,
    prove_result: F,
) -> Result<SubmissionAttempt, String>
where
    F: FnOnce(&LiveJob) -> Result<bool, String>,
{
    if resulting_baton_is_authoritative(pending, &fresh) {
        return Ok(SubmissionAttempt::Complete(Box::new(fresh)));
    }
    if pending.live_baton_precedes_settlement(&fresh) {
        return Ok(SubmissionAttempt::AwaitingBaton(waiting_message.into()));
    }
    if prove_result(&fresh)? {
        Ok(SubmissionAttempt::Complete(Box::new(fresh)))
    } else {
        Err(unproven_message.into())
    }
}

/// Rejects a broadcast result whose transaction ID differs from the expected ID.
fn ensure_broadcast_txid(label: &str, expected: &str, returned: &str) -> Result<(), String> {
    if returned.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(format!(
            "{label} broadcast returned unexpected txid {returned}; expected {expected}"
        ))
    }
}

/// Why a broadcast through the preferred source and its fallback failed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BroadcastFailure {
    message: String,
    /// Every source that was asked refused the transaction as not final yet.
    not_final: bool,
}

impl BroadcastFailure {
    /// A failure of the one source that was asked.
    fn from_source(message: String) -> Self {
        Self {
            not_final: refused_as_not_final(&message),
            message,
        }
    }

    /// A failure of the preferred source and of its fallback.
    fn from_both(message: String, first: &str, fallback: &str) -> Self {
        Self {
            not_final: refused_as_not_final(first) && refused_as_not_final(fallback),
            message,
        }
    }
}

/// Broadcasts through the preferred source with the configured fallback.
fn broadcast_with_preference<F, N>(
    source: JobSource,
    node_configured: bool,
    mut fulcrum: F,
    mut node: N,
) -> Result<String, BroadcastFailure>
where
    F: FnMut() -> Result<String, String>,
    N: FnMut() -> Result<String, String>,
{
    match source {
        JobSource::Node if node_configured => match node() {
            Ok(txid) => Ok(txid),
            Err(node_error) => fulcrum().map_err(|fulcrum_error| {
                BroadcastFailure::from_both(
                    format!(
                        "native-node broadcast failed: {node_error}; Fulcrum fallback failed: {fulcrum_error}"
                    ),
                    &node_error,
                    &fulcrum_error,
                )
            }),
        },
        JobSource::Node => fulcrum().map_err(BroadcastFailure::from_source),
        JobSource::Fulcrum => match fulcrum() {
            Ok(txid) => Ok(txid),
            Err(fulcrum_error) if node_configured => node().map_err(|node_error| {
                BroadcastFailure::from_both(
                    format!(
                        "Fulcrum broadcast failed: {fulcrum_error}; native-node fallback failed: {node_error}"
                    ),
                    &fulcrum_error,
                    &node_error,
                )
            }),
            Err(fulcrum_error) => Err(BroadcastFailure::from_source(fulcrum_error)),
        },
    }
}

/// Broadcasts a prepared transaction and checks its returned ID.
fn broadcast_pending_transaction(
    session: &mut ElectrumSession,
    cfg: &RuntimeConfig,
    raw_tx_hex: &str,
) -> Result<String, String> {
    broadcast_classified(session, cfg, raw_tx_hex).map_err(|failure| failure.message)
}

/// Broadcasts a prepared transaction, telling a not-final refusal apart.
fn broadcast_classified(
    session: &mut ElectrumSession,
    cfg: &RuntimeConfig,
    raw_tx_hex: &str,
) -> Result<String, BroadcastFailure> {
    // What: a Chipnet claim is broadcast as a mainnet one: Fulcrum or the
    // miner's node by the source preference, falling back to the other.
    // Why: the Chipnet-only shortcut was left from the retired Chipnet
    // batch-payout preview; Chipnet and mainnet are one code path.
    // Look here if: a Chipnet claim goes to a different place than a
    // mainnet one would.
    let node_endpoints = cfg.node_endpoints();
    let node_configured = !node_endpoints.is_empty();
    broadcast_with_preference(
        cfg.source,
        node_configured,
        || session.broadcast_raw(raw_tx_hex),
        || crate::node::broadcast_raw(&node_endpoints, raw_tx_hex).map(|(_, txid)| txid),
    )
}

/// Checks the native node mempool acceptance result before broadcast.
fn validate_node_mempool_acceptance(
    label: &str,
    expected_txid: &str,
    endpoint: &str,
    acceptance: &crate::node::MempoolAcceptance,
) -> Result<(), String> {
    if !acceptance.txid.eq_ignore_ascii_case(expected_txid) {
        return Err(format!(
            "{label} mempool preflight via {endpoint} returned unexpected txid {}; expected {expected_txid}",
            acceptance.txid
        ));
    }
    if acceptance.allowed {
        return Ok(());
    }

    let reason = acceptance
        .reject_reason
        .as_deref()
        .unwrap_or("node did not provide a rejection reason");
    let details = acceptance
        .reject_details
        .as_deref()
        .map(|value| format!(" ({value})"))
        .unwrap_or_default();
    Err(format!(
        "{label} rejected by native-node mempool preflight via {endpoint}: {reason}{details}"
    ))
}

/// Validates a pending transaction against the current relay policy.
fn preflight_pending_transaction(
    cfg: &RuntimeConfig,
    label: &str,
    expected_txid: &str,
    raw_tx_hex: &str,
) -> Result<(), String> {
    match preflight_not_final(cfg, label, expected_txid, raw_tx_hex)? {
        None => Ok(()),
        Some(refusal) => Err(refusal),
    }
}

/// Runs the node mempool gate. `Ok(Some(refusal))` when the node refuses the
/// exact transaction only because it is not final yet.
fn preflight_not_final(
    cfg: &RuntimeConfig,
    label: &str,
    expected_txid: &str,
    raw_tx_hex: &str,
) -> Result<Option<String>, String> {
    // What: a Chipnet claim takes the same node mempool gate as a mainnet
    // one when the miner saved a node.
    // Why: the Chipnet-only skip was left from the retired Chipnet
    // batch-payout preview; Chipnet and mainnet are one code path.
    // Look here if: a Chipnet miner with a saved node now waits on
    // testmempoolaccept.
    // Bootstrap node RPCs stay off this gate. A public node that lacks
    // testmempoolaccept, or rejects a valid PHOTON tx, must not block the
    // Fulcrum broadcast the miner already uses.
    if cfg.node_url.is_none() {
        return Ok(None);
    }
    let endpoints = cfg.node_endpoints();
    if endpoints.is_empty() {
        return Ok(None);
    }
    let (endpoint, acceptance) = crate::node::test_mempool_accept(&endpoints, raw_tx_hex)?;
    match validate_node_mempool_acceptance(label, expected_txid, &endpoint, &acceptance) {
        Ok(()) => Ok(None),
        Err(refusal)
            if acceptance.txid.eq_ignore_ascii_case(expected_txid)
                && !acceptance.allowed
                && acceptance
                    .reject_reason
                    .as_deref()
                    .is_some_and(reason_is_not_final) =>
        {
            Ok(Some(refusal))
        }
        Err(error) => Err(error),
    }
}

/// Broadcasts the self-funded settlement after parent acceptance.
fn broadcast_settlement(
    session: &mut ElectrumSession,
    cfg: &RuntimeConfig,
    pending: &PendingSubmission,
) -> Result<SubmissionAttempt, String> {
    preflight_pending_transaction(
        cfg,
        "PHOTON settlement",
        &pending.settlement_txid,
        &pending.settlement_hex,
    )?;
    let returned = broadcast_pending_transaction(session, cfg, &pending.settlement_hex)?;
    ensure_broadcast_txid("PHOTON settlement", &pending.settlement_txid, &returned)?;
    let fresh = session.fetch_live_job()?;
    resolve_post_broadcast_baton(
        pending,
        fresh,
        "settlement broadcast is known; waiting for the live PHOTON baton to advance past this winner",
        "settlement broadcast is known but the resulting PHOTON baton is neither authoritative nor a proven ancestor of the live baton",
        |fresh| resulting_baton_is_authoritative_or_descendant(session, pending, fresh),
    )
}

/// How one send of a claim's parent ended.
enum ParentSend {
    /// A server returned its txid or reported that it already has it.
    Accepted,
    /// Every server that answered refused it as not final yet.
    NotFinal,
    /// Anything else, a lost reply included: whether a server holds it is
    /// unknown.
    Unknown(String),
}

/// Sends the journaled parent through the preferred source, and a copy
/// through the relay.
fn send_parent(
    session: &mut ElectrumSession,
    cfg: &RuntimeConfig,
    pending: &PendingSubmission,
    relay: Option<&ClaimRelay>,
) -> Result<ParentSend, String> {
    if let Some(relay) = relay {
        relay.submit(&pending.parent_hex);
    }
    match broadcast_classified(session, cfg, &pending.parent_hex) {
        Ok(returned) => {
            ensure_broadcast_txid("PHOTON parent", &pending.parent_txid, &returned)?;
            Ok(ParentSend::Accepted)
        }
        Err(failure) if broadcast_reports_known(&failure.message) => Ok(ParentSend::Accepted),
        Err(failure) if failure.not_final => Ok(ParentSend::NotFinal),
        Err(failure) => Ok(ParentSend::Unknown(failure.message)),
    }
}

/// Sends the parent once the state checks found its baton still live: a
/// claim never sent, or one refused as not final before the current tip.
fn send_parent_after_checks(
    session: &mut ElectrumSession,
    cfg: &RuntimeConfig,
    pending: &PendingSubmission,
    journal_path: &Path,
    claim: Option<ClaimContext<'_>>,
    fresh: LiveJob,
) -> Result<SubmissionAttempt, String> {
    if preflight_not_final(
        cfg,
        "PHOTON parent",
        &pending.parent_txid,
        &pending.parent_hex,
    )?
    .is_some()
    {
        pending.mark_parent_not_final(journal_path, fresh.height)?;
        return Ok(SubmissionAttempt::AwaitingBlock(fresh.height));
    }
    // Both before the send: a lost reply or a crash leaves the claim
    // attempted and unknown, never recorded as refused.
    pending.mark_parent_attempted(journal_path)?;
    PendingSubmission::clear_parent_not_final(journal_path)?;
    match send_parent(
        session,
        cfg,
        pending,
        claim.and_then(|context| context.relay),
    )? {
        ParentSend::Accepted => {}
        ParentSend::NotFinal => {
            pending.mark_parent_not_final(journal_path, fresh.height)?;
            return Ok(SubmissionAttempt::AwaitingBlock(fresh.height));
        }
        ParentSend::Unknown(error) => {
            return Err(format!("PHOTON parent broadcast was not accepted: {error}"));
        }
    }
    pending.mark_parent_accepted(journal_path)?;
    if claim.is_some() {
        // The server accepted the parent, so its output-0 baton is spendable.
        let successor = successor_live_job(pending, &fresh, cfg)?;
        return Ok(SubmissionAttempt::Complete(Box::new(successor)));
    }
    let next = session.fetch_live_job()?;
    resolve_post_broadcast_baton(
        pending,
        next,
        "PHOTON parent was accepted; waiting for authoritative baton advance",
        "PHOTON parent was accepted but live baton is not proven descendant",
        |fresh| resulting_baton_is_authoritative_or_descendant(session, pending, fresh),
    )
}

fn attempt_parent_only_submission(
    session: &mut ElectrumSession,
    cfg: &RuntimeConfig,
    pending: &PendingSubmission,
    journal_path: &Path,
    claim: Option<ClaimContext<'_>>,
) -> Result<SubmissionAttempt, String> {
    if !pending.is_direct() {
        return Err("parent-only submission requires a direct-reward journal".into());
    }
    // With a claim context, a direct claim broadcasts first and hands its
    // successor baton straight to the GPU instead of waiting for the indexer.
    let claim = claim.filter(|_| pending.is_direct());
    let mut broadcast_error = None;
    if let Some(context) = claim {
        // A claim refused as not final has raced already: it goes out again
        // only after the state checks below.
        if !pending.parent_attempted(journal_path)?
            && pending.parent_not_final(journal_path)?.is_none()
        {
            // A never-broadcast claim cannot be known yet, and a stale one is
            // rejected by the server anyway, so no state round trip is needed
            // before racing it onto the network.
            if preflight_not_final(
                cfg,
                "PHOTON parent",
                &pending.parent_txid,
                &pending.parent_hex,
            )?
            .is_some()
            {
                pending.mark_parent_not_final(journal_path, context.live.height)?;
            } else {
                pending.mark_parent_attempted(journal_path)?;
                match send_parent(session, cfg, pending, context.relay)? {
                    ParentSend::Accepted => {
                        pending.mark_parent_accepted(journal_path)?;
                        let successor = successor_live_job(pending, context.live, cfg)?;
                        return Ok(SubmissionAttempt::Complete(Box::new(successor)));
                    }
                    ParentSend::NotFinal => {
                        pending.mark_parent_not_final(journal_path, context.live.height)?;
                    }
                    ParentSend::Unknown(error) => broadcast_error = Some(error),
                }
            }
            // Refused or unknown outcome: the checks below prove acceptance
            // or a conflicting spend, wait for a block, or keep the journal
            // for retry.
        }
    }
    let parent_known = session.transaction_known(&pending.parent_txid)?;
    let fresh = session.fetch_live_job()?;
    let mine_successor = claim.is_some();
    let indexer_lags =
        claim.is_some_and(|context| context.unindexed.indexer_lags(&fresh, Instant::now()));
    if parent_known || resulting_baton_is_authoritative(pending, &fresh) {
        pending.mark_parent_accepted(journal_path)?;
        if pending.expected_baton_is_current(&fresh) || indexer_lags {
            if mine_successor {
                let successor = successor_live_job(pending, &fresh, cfg)?;
                return Ok(SubmissionAttempt::Complete(Box::new(successor)));
            }
            return Ok(SubmissionAttempt::AwaitingBaton(
                "PHOTON parent is known; waiting for authoritative baton advance".into(),
            ));
        }
        if resulting_baton_is_authoritative_or_descendant(session, pending, &fresh)? {
            return Ok(SubmissionAttempt::Complete(Box::new(fresh)));
        }
        return Err("PHOTON parent is known but live baton is not proven descendant".into());
    }
    // The server does not know this direct claim and the baton it spends now
    // belongs to another transaction, so it cannot confirm; its reward output
    // pays the recipient directly if it ever does. A lagging indexer that
    // still lists an older baton this miner spent is not such a change: the
    // expected baton is then this miner's own unconfirmed successor.
    if !pending.expected_baton_is_current(&fresh) && !indexer_lags {
        return Ok(SubmissionAttempt::StaleUnbroadcast(Box::new(fresh)));
    }
    match pending.parent_not_final(journal_path)? {
        // No block since the refusal: there is nothing to send yet.
        Some(refused_at) if fresh.height <= refused_at => {
            Ok(SubmissionAttempt::AwaitingBlock(refused_at))
        }
        // A block since the refusal: the same bytes go out again.
        Some(_) => send_parent_after_checks(session, cfg, pending, journal_path, claim, fresh),
        None if pending.parent_attempted(journal_path)? => Err(match broadcast_error {
            Some(error) => format!("PHOTON parent broadcast was not accepted: {error}"),
            None => {
                "PHOTON parent broadcast was attempted; awaiting authoritative acceptance".into()
            }
        }),
        None => send_parent_after_checks(session, cfg, pending, journal_path, claim, fresh),
    }
}

/// Attempts the journaled parent and settlement submission safely.
fn attempt_pending_submission(
    session: &mut ElectrumSession,
    cfg: &RuntimeConfig,
    pending: &PendingSubmission,
    journal_path: &Path,
    claim: Option<ClaimContext<'_>>,
) -> Result<SubmissionAttempt, String> {
    pending.validate()?;
    pending.require_network(cfg.network)?;

    if pending.is_direct() {
        return attempt_parent_only_submission(session, cfg, pending, journal_path, claim);
    }

    let settlement_known = session.transaction_known(&pending.settlement_txid)?;
    if settlement_known {
        let fresh = session.fetch_live_job()?;
        if pending.live_baton_precedes_settlement(&fresh) {
            return Ok(SubmissionAttempt::AwaitingBaton(
                "settlement transaction is known; waiting for the live PHOTON baton to advance past this winner"
                    .into(),
            ));
        }
        if resulting_baton_is_authoritative_or_descendant(session, pending, &fresh)? {
            return Ok(SubmissionAttempt::Complete(Box::new(fresh)));
        }
        return Err(
            "settlement transaction is known but the journaled resulting PHOTON baton is neither authoritative nor a proven ancestor of the live baton".into(),
        );
    }

    if pending.parent_accepted(journal_path)? {
        return broadcast_settlement(session, cfg, pending);
    }

    let parent_known = session.transaction_known(&pending.parent_txid)?;
    if parent_known {
        pending.mark_parent_accepted(journal_path)?;
        return broadcast_settlement(session, cfg, pending);
    }

    let parent_attempted = pending.parent_attempted(journal_path)?;
    let fresh = session.fetch_live_job()?;
    if fresh.baton_txid.eq_ignore_ascii_case(&pending.parent_txid) && fresh.baton_vout == 0 {
        pending.mark_parent_accepted(journal_path)?;
        return broadcast_settlement(session, cfg, pending);
    }
    match submission_decision(
        false,
        parent_attempted,
        pending.expected_baton_is_current(&fresh),
    ) {
        SubmissionDecision::StaleUnbroadcast => {
            return Ok(SubmissionAttempt::StaleUnbroadcast(Box::new(fresh)));
        }
        SubmissionDecision::AwaitParentResolution => {
            return Err(
                "PHOTON parent broadcast was previously attempted but its acceptance is not yet proven; retaining the durable pending submission for retry"
                    .into(),
            );
        }
        SubmissionDecision::BroadcastParentThenSettlement => {}
        SubmissionDecision::BroadcastSettlement => {
            unreachable!("parent-known submissions are handled before live-state refresh")
        }
    }

    if !parent_attempted {
        preflight_pending_transaction(
            cfg,
            "PHOTON parent",
            &pending.parent_txid,
            &pending.parent_hex,
        )?;
        pending.mark_parent_attempted(journal_path)?;
    }
    let returned_parent = broadcast_pending_transaction(session, cfg, &pending.parent_hex)?;
    ensure_broadcast_txid("PHOTON parent", &pending.parent_txid, &returned_parent)?;
    pending.mark_parent_accepted(journal_path)?;

    broadcast_settlement(session, cfg, pending)
}

/// Builds and journals a settlement for a verified GPU winner.
#[cfg(test)]
fn prepare_pending_submission(
    winner: &VerifiedWinner,
    cfg: &RuntimeConfig,
    live: &LiveJob,
    reward_secret: &[u8; 32],
    reward_public_key: &[u8; 33],
    settlement: &SettlementState,
    journal_path: &Path,
) -> Result<PendingSubmission, String> {
    if !winner_matches_live(winner, cfg.generation_id, live) {
        return Err("verified winner is stale before settlement preparation".into());
    }
    settlement.ensure_current(cfg.generation_id, live)?;
    validate_verified_parent(winner, live, reward_public_key)?;
    let actual_reward =
        tx::t2_parent_reward_amount(&winner.transaction, live.token_amount, live.reward_raw)?;
    let relay_fee_sats_per_kb = production_relay_fee_sats_per_kb(cfg)?;
    let split = reward::build_self_funded_settlement_with_relay_fee(
        &winner.transaction,
        reward_secret,
        reward_public_key,
        &cfg.payout_address,
        actual_reward,
        relay_fee_sats_per_kb,
    )?;
    let pending = PendingSubmission::from_verified(winner, &split)?;
    pending.persist_new(journal_path)?;
    Ok(pending)
}

/// Rebuild the winner for the permitted recipient before journaling any broadcast.
fn prepare_submission_for_network(
    winner: &VerifiedWinner,
    cfg: &RuntimeConfig,
    live: &LiveJob,
    settlement: &SettlementState,
    journal_path: &Path,
) -> Result<PendingSubmission, String> {
    if !winner_matches_live(winner, cfg.generation_id, live) {
        return Err("verified winner is stale before direct reward preparation".into());
    }
    settlement.ensure_current(cfg.generation_id, live)?;
    let policy = cfg.fee_policy();
    require_direct_reward_policy(policy.scheme)?;
    // A public GPU pool's winner pays the rig it came from (or
    // the operator in a fee window); the coordinator checked that address.
    let miner = winner.payout.as_deref().unwrap_or(&cfg.payout_address);
    let deployment = cfg.token.photon_deployment(cfg.network);
    let mut accepted = None;
    for (recipient, payout) in policy.authorized(cfg.network, miner)? {
        if validate_verified_parent_to(winner, live, &payout, deployment).is_ok() {
            accepted = Some(recipient);
            break;
        }
    }
    let recipient =
        accepted.ok_or("verified winner does not match an authorized payout and current job")?;
    let amount =
        tx::t2_parent_reward_amount(&winner.transaction, live.token_amount, live.reward_raw)?;
    // A host's win is its own work, paid whole: no reward split applies.
    if recipient != crate::donation::Recipient::Host {
        let split = policy.scheme.split_reward(amount, recipient)?;
        if split[recipient as usize] != amount {
            return Err("direct reward cannot split outputs".into());
        }
    }
    let pending = PendingSubmission::from_direct(winner, live, cfg, recipient)?;
    pending.persist_new(journal_path)?;
    Ok(pending)
}

/// How often a claim waiting for a block is read without a notice: a node at
/// its usual cadence, a Fulcrum server (which pushes each block) every 30 s.
fn not_final_recheck(session: &ElectrumSession) -> Duration {
    if session.is_node() {
        PHOTON_STATE_RECHECK
    } else {
        PHOTON_WATCHED_RECHECK
    }
}

/// When a claim that waits for a block is tried again: one recheck after the
/// last try, or sooner on a pushed notice (a block, or a change to the
/// covenant), but never sooner than `NOTICE_REFRESH_GAP` after the last try.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlockWait {
    last_attempt: Instant,
    next_attempt: Instant,
    recheck: Duration,
}

impl BlockWait {
    /// Starts the wait after a try that ended at `now`.
    fn after_attempt(now: Instant, recheck: Duration) -> Self {
        Self {
            last_attempt: now,
            next_attempt: now + recheck,
            recheck,
        }
    }

    /// Brings the next try forward for a notice seen at `now`.
    fn notice(&mut self, now: Instant) {
        self.next_attempt = self
            .next_attempt
            .min((self.last_attempt + NOTICE_REFRESH_GAP).max(now));
    }

    /// Whether the next try is due at `now`.
    fn due(&self, now: Instant) -> bool {
        now >= self.next_attempt
    }
}

// On a node
// What: a node session has no pushed notices, so a claim waiting there reads
// only the tip height (one `getblockcount`) every 2 s; the transaction lookup,
// the state read and the resend run once the tip is past the refusal height.
// A Fulcrum session's block notices decide instead.
// Why: the lookup costs a node without a transaction index dozens of calls.
// Look here if: a node gets busy while a claim waits for a block.
/// Whether a claim refused at `refused_at` may be tried: on a node, once its
/// tip is higher; on Fulcrum always (its notices and 30 s reads decide).
fn tip_passed_refusal(session: &mut ElectrumSession, refused_at: u32) -> Result<bool, String> {
    Ok(session
        .node_tip_height()?
        .is_none_or(|height| height > refused_at))
}

/// Waits on the same session until the claim refused at `refused_at` is due
/// another try; `false` when stop is requested first. Only notices the server
/// already pushed are read, and on a node only its tip height.
fn wait_for_claim_retry(
    session: &mut ElectrumSession,
    mut wait: BlockWait,
    refused_at: u32,
    stop: &dyn Fn() -> bool,
) -> Result<bool, String> {
    loop {
        if stop() {
            return Ok(false);
        }
        let now = Instant::now();
        if session.take_change()? {
            wait.notice(now);
        }
        if wait.due(now) {
            if tip_passed_refusal(session, refused_at)? {
                return Ok(true);
            }
            wait = BlockWait::after_attempt(Instant::now(), wait.recheck);
            continue;
        }
        thread::sleep(NOTICE_CHECK.min(wait.next_attempt.saturating_duration_since(now)));
    }
}

/// Sleeps for `duration` unless stop is requested first; `false` on stop.
fn sleep_unless_stopped(duration: Duration, stop: &dyn Fn() -> bool) -> bool {
    let end = Instant::now() + duration;
    loop {
        if stop() {
            return false;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        thread::sleep(NOTICE_CHECK.min(left));
    }
}

/// Resolves any outstanding submission before allowing new GPU work.
fn resolve_pending_before_search(
    session: &mut ElectrumSession,
    cfg: &RuntimeConfig,
    journal_path: &Path,
) -> Result<(), String> {
    let recheck = not_final_recheck(session);
    resolve_pending_until_stopped(
        session,
        cfg,
        journal_path,
        recheck,
        &crate::session_control::stop_signalled,
    )
}

// At startup
// What: a journaled claim refused as not final waits for the next block on
// the start's own connection and is sent again, as in a running session;
// waiting for an accepted claim's baton keeps its 2 s cadence. Both waits
// end on Ctrl+C (`stop`), leaving the journal for the next start. A claim
// that was sent with an unknown outcome still fails the start at once, as
// before: nothing here can prove it, and no loop holds the start.
// Look here if: a start waits on a claim and does not stop, or fails on a
// claim that only needs a block.
fn resolve_pending_until_stopped(
    session: &mut ElectrumSession,
    cfg: &RuntimeConfig,
    journal_path: &Path,
    block_recheck: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<(), String> {
    let Some(pending) = PendingSubmission::load(journal_path)? else {
        return Ok(());
    };
    pending.require_network(cfg.network)?;
    let stopped = || {
        format!(
            "stopped while the previous winner's claim {} was pending; its journal is kept and the claim resumes at the next start",
            pending.parent_txid
        )
    };
    let mut next_wait_report = Instant::now();
    let mut reported_block_wait = None;
    loop {
        if stop() {
            return Err(stopped());
        }
        match attempt_pending_submission(session, cfg, &pending, journal_path, None)? {
            SubmissionAttempt::Complete(fresh) => {
                return resolve_confirmed_submission(&pending, &fresh, journal_path);
            }
            SubmissionAttempt::StaleUnbroadcast(fresh) => {
                return resolve_stale_submission(&pending, &fresh, journal_path);
            }
            SubmissionAttempt::AwaitingBaton(message) => {
                let now = Instant::now();
                if now >= next_wait_report {
                    eprintln!("{message}");
                    next_wait_report = now + Duration::from_secs(30);
                }
                if !sleep_unless_stopped(ACCEPTED_BATON_RECHECK, stop) {
                    return Err(stopped());
                }
            }
            SubmissionAttempt::AwaitingBlock(refused_at) => {
                if reported_block_wait != Some(refused_at) {
                    eprintln!(
                        "{}",
                        not_final_wait_message(&pending.parent_txid, refused_at)
                    );
                    reported_block_wait = Some(refused_at);
                }
                let wait = BlockWait::after_attempt(Instant::now(), block_recheck);
                if !wait_for_claim_retry(session, wait, refused_at, stop)? {
                    return Err(stopped());
                }
            }
        }
    }
}

/// Selects a safe production relay fee from live node policy.
fn production_relay_fee_sats_per_kb(cfg: &RuntimeConfig) -> Result<u64, String> {
    let endpoints = cfg.node_endpoints();
    if endpoints.is_empty() {
        return if cfg.source == JobSource::Node {
            Err("native-node broadcast selected but no node RPC endpoint is configured".into())
        } else {
            Ok(reward::MIN_RELAY_FEE_SATS_PER_KB)
        };
    }
    match crate::node::fetch_relay_policy(&endpoints) {
        Ok((_, policy)) => {
            Ok(reward::MIN_RELAY_FEE_SATS_PER_KB.max(policy.mempool_min_fee_sats_per_kb))
        }
        // A configured node is authoritative. Bootstrap-only RPC is optional:
        // a dead public endpoint must not stop Fulcrum mining.
        Err(_) if cfg.node_url.is_none() && cfg.source != JobSource::Node => {
            Ok(reward::MIN_RELAY_FEE_SATS_PER_KB)
        }
        Err(error) => Err(format!(
            "native-node relay-policy preflight failed: {error}"
        )),
    }
}

/// Refresh live policy at most twice a minute. A changed rate is job material:
/// it must reach the GPU and winner reconstruction in the same generation.
fn refresh_live_fee(
    session: &mut ElectrumSession,
    cfg: &RuntimeConfig,
    live: &mut LiveJob,
) -> Result<(), String> {
    let fee = match session.fee_policy {
        Some((checked, fee)) if checked.elapsed() < Duration::from_secs(30) => fee,
        _ => {
            let relay = match session.rpc("mempool.get_info", serde_json::json!([])) {
                Ok(info) => info
                    .get("mempoolminfee")
                    .cloned()
                    .ok_or("mempool.get_info omitted mempoolminfee")?,
                // Older servers expose only the static relay minimum. Do not
                // confuse a failed or malformed dynamic reply with absence.
                Err(error)
                    if error
                        .strip_prefix("rpc error: ")
                        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                        .is_some_and(|value| value["code"].as_i64() == Some(-32601)) =>
                {
                    session.rpc("blockchain.relayfee", serde_json::json!([]))?
                }
                Err(error) => return Err(error),
            };
            let fee =
                crate::node::bch_value_to_sats(&relay)?.max(production_relay_fee_sats_per_kb(cfg)?);
            session.fee_policy = Some((Instant::now(), fee));
            fee
        }
    };
    live.relay_fee_sats_per_kb = fee;
    Ok(())
}

/// Checks the submission journal for recovery hazards on startup.
fn probe_submission_journal(journal_path: &Path) -> Result<(), String> {
    if journal_path.exists() {
        return Err(format!(
            "unresolved previous winner submission exists at {}",
            journal_path.display()
        ));
    }
    for marker in [
        PendingSubmission::parent_attempted_path(journal_path),
        PendingSubmission::parent_accepted_path(journal_path),
    ] {
        if marker.exists() {
            return Err(format!(
                "orphan pending-submission progress marker exists at {}",
                marker.display()
            ));
        }
    }
    let parent = journal_path
        .parent()
        .ok_or("pending-submission journal path has no parent directory")?;
    fs::create_dir_all(parent).map_err(|error| {
        format!(
            "create pending-submission journal directory {}: {error}",
            parent.display()
        )
    })?;

    // Several probes share this parent directory and can read the same
    // clock tick. A repeated name lets one probe delete the other's file
    // before its rename.
    static PREFLIGHT_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = PREFLIGHT_SEQ.fetch_add(1, Ordering::Relaxed);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| format!("submission journal clock error: {error}"))?
        .as_nanos();
    let stem = format!(".pickaxe-preflight-{}-{stamp}-{seq}", std::process::id());
    let temporary = parent.join(format!("{stem}.tmp"));
    let committed = parent.join(format!("{stem}.ok"));

    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| {
                format!(
                    "create submission-journal preflight file {}: {error}",
                    temporary.display()
                )
            })?;
        file.write_all(b"pickaxe submission journal preflight\n")
            .and_then(|()| file.sync_all())
            .map_err(|error| {
                format!(
                    "write submission-journal preflight file {}: {error}",
                    temporary.display()
                )
            })?;
        drop(file);
        fs::rename(&temporary, &committed).map_err(|error| {
            format!(
                "commit submission-journal preflight file {}: {error}",
                committed.display()
            )
        })?;
        fs::remove_file(&committed).map_err(|error| {
            format!(
                "remove submission-journal preflight file {}: {error}",
                committed.display()
            )
        })?;
        Ok(())
    })();

    let _ = fs::remove_file(&temporary);
    let _ = fs::remove_file(&committed);
    result
}

/// Verifies external requirements before starting production mining.
fn production_preflight(
    session: &mut ElectrumSession,
    cfg: &RuntimeConfig,
    live: &LiveJob,
    journal_path: &Path,
) -> Result<(), String> {
    if !session.transaction_known(&live.baton_txid)? {
        return Err(
            "production preflight cannot retrieve the live PHOTON baton transaction".into(),
        );
    }

    production_preflight_local(cfg, live, journal_path, live.relay_fee_sats_per_kb)?;
    Ok(())
}

/// Requires complete winner recovery support before live mining.
fn require_complete_live_winner_lifecycle() -> Result<(), String> {
    if VERIFIED_WINNER_DURABILITY_READY {
        Ok(())
    } else {
        Err(
            "production mining is disabled until every verified GPU winner is durably recoverable before network-dependent settlement; live GPU search was not started"
                .into(),
        )
    }
}

#[allow(clippy::too_many_arguments)]
/// Validates local prerequisites without network access.
fn production_preflight_local(
    cfg: &RuntimeConfig,
    live: &LiveJob,
    journal_path: &Path,
    relay_fee_sats_per_kb: u64,
) -> Result<(), String> {
    preflight_live_job(cfg, live, Some(journal_path), relay_fee_sats_per_kb)
}

/// Validates a job locally. `journal_path` is `None` only for the successor
/// of the winner whose journal is still being submitted.
fn preflight_live_job(
    cfg: &RuntimeConfig,
    live: &LiveJob,
    journal_path: Option<&Path>,
    relay_fee_sats_per_kb: u64,
) -> Result<(), String> {
    if cfg.payout_address.trim().is_empty() {
        return Err("mining payout address is required".into());
    }
    tx::cashaddr_to_p2pkh_locking(&cfg.payout_address)
        .map_err(|error| format!("production payout validation failed: {error}"))?;
    let policy = cfg.fee_policy();
    require_direct_reward_policy(policy.scheme)?;
    for payout in policy.payouts(cfg.network, &cfg.payout_address)? {
        tx::cashaddr_to_p2pkh_locking(&payout)?;
    }

    if let Some(journal_path) = journal_path {
        probe_submission_journal(journal_path)?;
    }

    let context = tx::ReferenceJobContext {
        prev_txid: live.baton_txid.clone(),
        prev_vout: live.baton_vout,
        age: live.age,
        target_le_hex: live.target_le_hex.clone(),
        contract_value_sats: live.baton_value_sats,
        relay_fee_sats_per_kb: live.relay_fee_sats_per_kb,
        contract_token_amount: live.token_amount,
        reward_raw: live.reward_raw,
    };
    let deployment = cfg.token.photon_deployment(cfg.network);
    deployment.verify()?;
    // Standard 1 sat/byte dust floor for the 188-byte PHOTON baton output
    // plus the policy's 148-byte spending input, multiplied by three.
    let baton_floor = 3 * (188 + 148);
    let layout = tx::PhotonLayout::for_age_with_deployment(live.age, deployment)?;
    tx::require_covenant_hash_preimage(live.token_amount, live.reward_raw)?;
    let parent_preview = tx::build_unsigned_reference_preview_for_deployment(
        &context,
        &cfg.payout_address,
        deployment,
    )?;
    if parent_preview.len() != layout.tx_bytes() {
        return Err(format!(
            "PHOTON parent builder produced {} bytes; age {} needs {}",
            parent_preview.len(),
            live.age,
            layout.tx_bytes()
        ));
    }
    let target = crate::search::parse_hex32(&live.target_le_hex)?;
    let target_offset = layout.target_offset();
    if parent_preview[target_offset..target_offset + 32] != target {
        return Err("PHOTON parent builder target placement disagrees with the live target".into());
    }

    if tx::payout_value_sats(&parent_preview)? != reward::TOKEN_OUTPUT_SATS as u16 {
        return Err("PHOTON parent must pay exactly 700 sats to the selected recipient".into());
    }
    let baton = reward::successor_baton(&parent_preview, deployment)?;
    if baton.value_sats < baton_floor {
        return Err("baton BCH value is too small to preserve a spendable baton".into());
    }
    let parent_fee = live
        .baton_value_sats
        .checked_sub(baton.value_sats)
        .and_then(|value| value.checked_sub(reward::TOKEN_OUTPUT_SATS))
        .ok_or("PHOTON parent reward exceeds covenant spend budget")?;
    let minimum_fee = u64::try_from(parent_preview.len())
        .map_err(|_| "parent length overflow")?
        .checked_mul(relay_fee_sats_per_kb)
        .and_then(|value| value.checked_add(999))
        .ok_or("parent relay fee overflow")?
        / 1000;
    if parent_fee < minimum_fee {
        return Err(format!(
            "PHOTON parent relay fee {parent_fee} sats is below required {minimum_fee} sats"
        ));
    }
    Ok(())
}

/// Checks that the parent transaction matches verified baton evidence.
#[cfg(test)]
fn validate_verified_parent(
    winner: &VerifiedWinner,
    live: &LiveJob,
    reward_public_key: &[u8; 33],
) -> Result<(), String> {
    // Only the retired v0 contract admits a self-funded settlement.
    validate_verified_parent_for_deployment(
        winner,
        live,
        reward_public_key,
        &crate::protocol::MAINNET_V0_PHOTON,
    )
}

#[cfg(test)]
fn validate_verified_parent_for_deployment(
    winner: &VerifiedWinner,
    live: &LiveJob,
    reward_public_key: &[u8; 33],
    deployment: &crate::protocol::PhotonDeployment,
) -> Result<(), String> {
    let payout = reward::p2pkh_cashaddr_from_public_key(reward_public_key)?;
    validate_verified_parent_to(winner, live, &payout, deployment)
}

fn validate_verified_parent_to(
    winner: &VerifiedWinner,
    live: &LiveJob,
    payout: &str,
    deployment: &crate::protocol::PhotonDeployment,
) -> Result<(), String> {
    if winner.job_reward_raw != live.reward_raw {
        return Err("verified winner belongs to a different PHOTON reward job".into());
    }
    let actual_reward =
        tx::t2_parent_reward_amount(&winner.transaction, live.token_amount, live.reward_raw)?;
    let context = tx::ReferenceJobContext {
        prev_txid: live.baton_txid.clone(),
        prev_vout: live.baton_vout,
        age: live.age,
        target_le_hex: live.target_le_hex.clone(),
        contract_value_sats: live.baton_value_sats,
        relay_fee_sats_per_kb: live.relay_fee_sats_per_kb,
        contract_token_amount: live.token_amount,
        reward_raw: actual_reward,
    };
    let payout_sats = tx::payout_value_sats(&winner.transaction)?;
    if u64::from(payout_sats) != reward::TOKEN_OUTPUT_SATS {
        return Err(format!(
            "verified PHOTON parent BCH value must remain 700 sats (got {payout_sats})"
        ));
    }
    let rebuilt = tx::apply_reference_signature_for_deployment(
        &context,
        payout,
        &hex::encode(winner.public_key),
        winner.nonce,
        &hex::encode(winner.signature),
        deployment,
    )?;
    if rebuilt != winner.transaction {
        return Err("verified PHOTON parent bytes do not match current live job".into());
    }
    if crate::search::hash256(&rebuilt) != winner.digest {
        return Err("verified PHOTON parent digest does not match reconstructed bytes".into());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorState {
    Mining,
    Paused,
    Reconnecting,
    Error,
    Stopped,
}

/// One mining GPU of the runtime.
#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeGpu {
    pub backend: BackendKind,
    pub device: u32,
    pub name: String,
    pub telemetry: GpuTelemetry,
    /// The GPU's PCI location, which farm systems match by.
    pub pci: Option<crate::backend::PciAddress>,
}

#[derive(Debug, Clone)]
pub struct RuntimeSnapshot {
    pub state: SupervisorState,
    pub network: MiningNetwork,
    pub fee_scheme: crate::donation::Scheme,
    /// The token donation in effect and its default, for
    /// Advanced settings.
    pub token_donation: crate::donation::TokenDonation,
    pub donation_default: crate::donation::TokenDonation,
    // What: a donation chosen in Advanced settings while mining; it is saved
    // to the profile at stop and mines from the next start.
    // Why: the owner's rule (2026-12-12): a donation change takes a restart;
    // the running session keeps the donation it started with.
    // Look here if: a donation change reaches the running GPUs or rigs, or is
    // lost at the next start.
    pub next_donation: Option<crate::donation::TokenDonation>,
    /// The launcher's host fee as Advanced settings lists it: this session's,
    /// or "not used" by a coordinator. `None` when no launcher set one.
    pub host_fee: Option<crate::donation::host::HostShown>,
    /// The first mining GPU; `gpus` lists every one.
    pub gpu_backend: String,
    pub gpu_device: u32,
    /// Every mining GPU, in selection order; `search.gpus` follows the same order.
    pub gpus: Vec<RuntimeGpu>,
    pub generation_id: u64,
    pub payout_address: String,
    pub endpoint: String,
    pub height: u32,
    pub baton_txid: String,
    pub baton_vout: u32,
    /// Little-endian PHOTON target hex from the live baton. Empty means unavailable.
    pub photon_target_le: String,
    pub state_checks: u64,
    pub transient_refresh_failures: u64,
    pub transport_failures: u64,
    pub consecutive_refresh_failures: u8,
    pub source_degraded: bool,
    pub job_changes: u64,
    pub reconnects: u64,
    pub endpoint_rotations: u64,
    pub stale_winners: u64,
    pub verified_winners: u64,
    pub pending_winners: u64,
    pub last_error: Option<String>,
    pub search: SearchStats,
    /// Telemetry of all mining GPUs together; each GPU's is in `gpus`.
    pub gpu_telemetry: GpuTelemetry,
    /// The rigs this miner coordinates, when it runs with --rigs-listen.
    pub rigs: Option<RigSummary>,
    /// Where jobs come from now: the miner's node, Fulcrum,
    /// or Fulcrum while the node is down.
    pub job_source: crate::job_source::JobSourceStatus,
    /// When mining started, in unix seconds.
    pub started_at: u64,
}

impl RuntimeSnapshot {
    /// The donation the next start mines with: the one chosen while mining,
    /// or else this session's.
    pub fn saved_donation(&self) -> crate::donation::TokenDonation {
        self.next_donation.unwrap_or(self.token_donation)
    }
}

#[derive(Debug, Clone)]
pub enum RuntimeEvent {
    JobRefreshed {
        generation_id: u64,
        height: u32,
        baton_txid: String,
        baton_vout: u32,
    },
    StateRefreshFailed {
        error: String,
        consecutive: u8,
    },
    Reconnecting(String),
    Reconnected(String),
    EndpointRotated {
        from: String,
        to: String,
    },
    StaleWinner {
        winner_generation: u64,
        current_generation: u64,
    },
    VerifiedWinner(VerifiedWinner),
    SubmissionAccepted {
        parent_txid: String,
        child_txid: String,
    },
    DirectRewardAccepted {
        txid: String,
        recipient: String,
    },
    /// A claim was refused as not final at `height` (its baton is not
    /// confirmed yet); the same transaction goes out again after the next
    /// block. Repeated once per refusal height.
    ClaimWaitsForBlock {
        txid: String,
        height: u32,
    },
    Error(String),
    /// The job source fell back to Fulcrum while a node is
    /// configured, and why.
    NodeDown {
        reason: String,
    },
    /// The miner's node is the job source again (its address redacted).
    NodeBack {
        endpoint: String,
    },
}

#[allow(dead_code)]
enum SupervisorCommand {
    SetIntensity(u8, SyncSender<Result<(), String>>),
    SetDonation(
        crate::donation::TokenDonation,
        SyncSender<Result<(), String>>,
    ),
    Pause(SyncSender<Result<(), String>>),
    Resume(SyncSender<Result<(), String>>),
    SetPayout(String, SyncSender<Result<(), String>>),
    SetFulcrum(Option<String>, SyncSender<Result<(), String>>),
    Reconnect(SyncSender<Result<(), String>>),
    Stop,
}

#[derive(Clone)]
struct ShutdownSignal {
    requested: Arc<AtomicBool>,
    search_pause: SearchPauseHandle,
}

impl ShutdownSignal {
    /// Creates a ShutdownSignal for the live mining runtime.
    fn new(search_pause: SearchPauseHandle) -> Self {
        Self {
            requested: Arc::new(AtomicBool::new(false)),
            search_pause,
        }
    }

    /// Queues a control request for the live mining runtime.
    fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
        self.search_pause.pause();
    }

    /// Reports whether requested for the live mining runtime.
    fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }
}

/// A runtime's GPUs' hashes a second while each mines (not
/// while held), in the order the GPUs were chosen; 0 before one measured.
#[derive(Clone)]
pub struct GpuRates(Arc<Mutex<RuntimeSnapshot>>);

impl GpuRates {
    pub fn rates(&self) -> Vec<f64> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .search
            .gpus
            .iter()
            .map(|gpu| gpu.active_rate)
            .collect()
    }
}

pub struct RuntimeSupervisor {
    command_tx: SyncSender<SupervisorCommand>,
    event_rx: Receiver<RuntimeEvent>,
    snapshot: Arc<Mutex<RuntimeSnapshot>>,
    shutdown: ShutdownSignal,
    worker: Option<JoinHandle<()>>,
    telemetry: LiveTelemetrySampler,
    /// The hash split's hold on this miner's GPU search.
    hold: crate::search::SearchHold,
}

impl RuntimeSupervisor {
    /// Starts supervised GPU search on every selected GPU after runtime
    /// preflight. The GPUs share one job, pause together on a winner and
    /// claim through this one supervisor.
    pub fn start_on_gpus(cfg: RuntimeConfig, gpus: &[GpuDevice]) -> Result<Self, String> {
        Self::start_on_gpus_with_rigs(cfg, gpus, None)
    }

    /// As `start_on_gpus`, also coordinating GPU rigs: every job this miner
    /// mines is shared with them, and their checked winners join its own at
    /// the claim path. With no GPUs, the rigs do all the mining.
    pub fn start_on_gpus_with_rigs(
        mut cfg: RuntimeConfig,
        gpus: &[GpuDevice],
        rigs: Option<RigHub>,
    ) -> Result<Self, String> {
        cfg.ensure_mining_supported()?;
        // With no GPU here, a coordinator mines through its rigs only
        // (`--rigs-only`); without rigs there is nothing to mine with.
        if gpus.is_empty() && rigs.is_none() {
            return Err("no GPU selected for mining".into());
        }
        for gpu in gpus {
            crate::backend::require_production_mining_backend(gpu.backend)?;
        }
        if cfg.payout_address.trim().is_empty() {
            return Err("mining payout address is required".into());
        }
        // The launcher's host fee: a solo session's, never a coordinator's.
        if rigs.is_none() {
            cfg.apply_launcher_host()?;
        } else {
            cfg.host_fee = None;
        }
        require_complete_live_winner_lifecycle()?;

        let sources = SourceCatalog::configured(&cfg)?;
        let rotation_key = u64::from(std::process::id()).wrapping_add(cfg.generation_id);
        let endpoints = eligible_fulcrum_endpoints(
            &sources,
            0,
            rotation_key,
            None,
            ReconnectPreference::RotateAway,
        );
        let JobSourceConnection {
            mut session,
            node_error,
        } = connect_job_source(&cfg, &endpoints, None)?;
        let journal_path = submission_journal_path(cfg.network);
        resolve_pending_before_search(&mut session, &cfg, &journal_path)?;
        let mut initial = session.fetch_live_job()?;
        refresh_live_fee(&mut session, &cfg, &mut initial)?;
        production_preflight(&mut session, &cfg, &initial, &journal_path)?;
        println!(
            "{}",
            serde_json::json!({
                "event": "preflight",
                "ok": true,
                "job_source": "photon-baton",
                "height": initial.height,
                "baton_txid": initial.baton_txid,
                "baton_vout": initial.baton_vout,
            })
        );
        let _ = std::io::stdout().flush();
        cfg.bump_generation();
        let initial_settlement = SettlementState::new(cfg.generation_id, &initial)?;

        let initial_job =
            initial.to_mining_job_for_network(cfg.generation_id, &cfg.payout_address, cfg.network);
        if let Some(rigs) = rigs.as_ref() {
            rigs.set_donation(cfg.token_donation());
            rigs.publish(initial_job.clone());
        }
        let devices: Vec<(BackendKind, usize)> = gpus
            .iter()
            .map(|gpu| (gpu.backend, gpu.index as usize))
            .collect();
        let search = if devices.is_empty() {
            SearchHandle::start_without_gpus(cfg.intensity, initial_job, cfg.fee_policy())?
        } else {
            SearchHandle::start_devices_with_work_fee(
                &devices,
                cfg.intensity,
                initial_job,
                cfg.fee_policy(),
            )?
        };
        let initial_search = search.snapshot();
        let hold = search.hold_handle();
        let telemetry = LiveTelemetrySampler::start(crate::telemetry::telemetry_sources(gpus));
        let shutdown = ShutdownSignal::new(search.pause_handle());
        let initial_snapshot = RuntimeSnapshot {
            state: SupervisorState::Mining,
            network: cfg.network,
            host_fee: crate::donation::host::HostShown::current(cfg.host_fee),
            fee_scheme: cfg.fee_policy().scheme,
            gpu_backend: gpus
                .first()
                .map_or(RIGS_ONLY, |gpu| gpu.backend.as_str())
                .into(),
            gpu_device: gpus.first().map_or(0, |gpu| gpu.index),
            gpus: gpus
                .iter()
                .map(|gpu| RuntimeGpu {
                    backend: gpu.backend,
                    device: gpu.index,
                    name: gpu.name.clone(),
                    telemetry: GpuTelemetry::default(),
                    pci: gpu.pci,
                })
                .collect(),
            generation_id: cfg.generation_id,
            payout_address: cfg.payout_address.clone(),
            endpoint: initial.url.clone(),
            height: initial.height,
            baton_txid: initial.baton_txid.clone(),
            baton_vout: initial.baton_vout,
            photon_target_le: initial.target_le_hex.clone(),
            state_checks: 0,
            transient_refresh_failures: 0,
            transport_failures: 0,
            consecutive_refresh_failures: 0,
            source_degraded: false,
            job_changes: 0,
            reconnects: 0,
            endpoint_rotations: 0,
            stale_winners: 0,
            verified_winners: 0,
            pending_winners: 0,
            last_error: None,
            search: initial_search,
            gpu_telemetry: telemetry.snapshot(),
            rigs: rigs.as_ref().map(RigHub::summary),
            token_donation: cfg.token_donation(),
            donation_default: cfg.token.donation_default(),
            next_donation: None,
            job_source: if session.is_node() {
                crate::job_source::JobSourceStatus::Node
            } else {
                crate::job_source::JobSourceStatus::Fulcrum
            },
            started_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs()),
        };

        let snapshot = Arc::new(Mutex::new(initial_snapshot));
        let (command_tx, command_rx) = mpsc::sync_channel(COMMAND_CAP);
        let (event_tx, event_rx) = mpsc::sync_channel(EVENT_CAP);
        let worker_snapshot = Arc::clone(&snapshot);
        let worker_shutdown = shutdown.clone();

        let worker = thread::Builder::new()
            .name("pickaxe-live-supervisor".into())
            .spawn(move || {
                run_supervisor(
                    cfg,
                    endpoints,
                    sources,
                    initial,
                    session,
                    node_error,
                    None,
                    Instant::now(),
                    search,
                    initial_settlement,
                    journal_path,
                    None,
                    command_rx,
                    event_tx,
                    worker_snapshot,
                    worker_shutdown,
                    rigs,
                )
            })
            .map_err(|error| format!("start live PHOTON supervisor: {error}"))?;

        Ok(Self {
            command_tx,
            event_rx,
            snapshot,
            shutdown,
            worker: Some(worker),
            telemetry,
            hold,
        })
    }

    /// The hash split's hold on this miner's GPU search.
    pub fn hold_handle(&self) -> crate::search::SearchHold {
        self.hold.clone()
    }

    /// Each GPU's rate, readable from the hash split's
    /// scheduler.
    pub fn gpu_rates(&self) -> GpuRates {
        GpuRates(Arc::clone(&self.snapshot))
    }

    /// Captures the current state of the live mining runtime.
    pub fn snapshot(&self) -> RuntimeSnapshot {
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let each = self.telemetry.snapshot_each();
        snapshot.gpu_telemetry = crate::telemetry::combined_telemetry(&each);
        for (gpu, telemetry) in snapshot.gpus.iter_mut().zip(each) {
            gpu.telemetry = telemetry;
        }
        snapshot
    }

    /// Drains pending runtime events for the user interface.
    pub fn drain_events(&self) -> Vec<RuntimeEvent> {
        self.event_rx.try_iter().collect()
    }

    #[allow(dead_code)]
    /// Requests an updated GPU work intensity.
    pub fn set_intensity(&self, value: u8) -> Result<(), String> {
        self.request(|reply| SupervisorCommand::SetIntensity(value, reply))
    }

    /// Chooses the token donation for the next start from Advanced settings;
    /// the running session keeps its own (see `RuntimeSnapshot::next_donation`).
    pub fn set_donation(&self, value: crate::donation::TokenDonation) -> Result<(), String> {
        self.request(|reply| SupervisorCommand::SetDonation(value, reply))
    }

    #[allow(dead_code)]
    /// Pauses the live mining runtime at a safe boundary.
    pub fn pause(&self) -> Result<(), String> {
        self.request(SupervisorCommand::Pause)
    }

    #[allow(dead_code)]
    /// Resumes the live mining runtime after a safe boundary.
    pub fn resume(&self) -> Result<(), String> {
        self.request(SupervisorCommand::Resume)
    }

    #[allow(dead_code)]
    /// Requests an updated miner payout address.
    pub fn set_payout(&self, payout: String) -> Result<(), String> {
        self.request(|reply| SupervisorCommand::SetPayout(payout, reply))
    }

    #[allow(dead_code)]
    /// Requests a new custom Fulcrum endpoint.
    pub fn set_fulcrum_endpoint(&self, url: String) -> Result<(), String> {
        self.request(|reply| SupervisorCommand::SetFulcrum(Some(url), reply))
    }

    #[allow(dead_code)]
    /// Removes the custom Fulcrum endpoint from the running session.
    pub fn clear_fulcrum_endpoint(&self) -> Result<(), String> {
        self.request(|reply| SupervisorCommand::SetFulcrum(None, reply))
    }

    /// Requests a reconnect to refresh the live job source.
    pub fn reconnect(&self) -> Result<(), String> {
        self.request(SupervisorCommand::Reconnect)
    }

    #[allow(dead_code)]
    /// Queues a control request for the live mining runtime.
    fn request(
        &self,
        build: impl FnOnce(SyncSender<Result<(), String>>) -> SupervisorCommand,
    ) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.command_tx
            .send(build(reply_tx))
            .map_err(|_| "live PHOTON supervisor is not running".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| "timed out waiting for live PHOTON supervisor".to_string())?
    }

    /// Stops the live mining runtime and waits for outstanding work.
    pub fn stop(mut self) -> RuntimeSnapshot {
        self.shutdown.request();
        let _ = self.command_tx.try_send(SupervisorCommand::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let final_snapshot = self.snapshot();
        self.telemetry.stop();
        final_snapshot
    }
}

impl Drop for RuntimeSupervisor {
    /// Releases resources owned by RuntimeSupervisor.
    fn drop(&mut self) {
        self.shutdown.request();
        let _ = self.command_tx.try_send(SupervisorCommand::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.telemetry.stop();
    }
}

#[allow(clippy::too_many_arguments)]
/// Supervises live job refresh, search generations, and winner recovery.
fn run_supervisor(
    mut cfg: RuntimeConfig,
    mut endpoints: Vec<String>,
    mut sources: SourceCatalog,
    mut live: LiveJob,
    initial_session: ElectrumSession,
    initial_node_error: Option<String>,
    mut native_photon_session: Option<crate::node::NativePhotonSession>,
    source_capability_epoch: Instant,
    search: SearchHandle,
    mut settlement: SettlementState,
    journal_path: PathBuf,
    mut pending_submission: Option<PendingSubmission>,
    command_rx: Receiver<SupervisorCommand>,
    event_tx: SyncSender<RuntimeEvent>,
    shared_snapshot: Arc<Mutex<RuntimeSnapshot>>,
    shutdown: ShutdownSignal,
    rigs: Option<RigHub>,
) {
    let mut active_fulcrum_endpoint = initial_session.url.clone();
    // Back to the miner's own node
    // What: when the job source falls back to Fulcrum while a node is
    // configured, a watch asks the node again on its own thread (15 s, then
    // doubling to 300 s; a syncing node 2 min, a setting to fix 30 min) and,
    // once the node follows the mined baton, hands it over at a moment with
    // no winner, claim or winner refresh in flight; the reconnect path
    // installs it as it installs any source. While the node is down, no node
    // call runs on this thread (`skip_native`).
    // Why: the session never went back to the node, and probing it here (an
    // 8 s connect, a scan of up to 180 s) blocked refreshes and claims.
    // Look here if: a miner never returns to its node, or a refresh stalls
    // while the node is down.
    let has_node = !cfg.custom_node_endpoints().is_empty();
    let mut node_watch = crate::job_source::NodeWatch::<(ElectrumSession, LiveJob)>::default();
    let mut node_ready: Option<(ElectrumSession, LiveJob)> = None;
    if has_node && !initial_session.is_node() {
        let reason =
            initial_node_error.unwrap_or_else(|| "the node gave no PHOTON state".to_owned());
        node_watch.down(Instant::now(), &reason);
        emit(&event_tx, RuntimeEvent::NodeDown { reason });
    }
    let mut session = Some(initial_session);
    let mut state = if pending_submission.is_some() {
        SupervisorState::Paused
    } else {
        SupervisorState::Mining
    };
    let mut user_paused = false;
    let mut pending_winner: Option<VerifiedWinner> = None;
    let mut state_checks = 0u64;
    let mut refresh_failures = RefreshFailureTracker::default();
    let mut job_changes = 0u64;
    let mut reconnects = 0u64;
    let mut endpoint_rotations = 0u64;
    let mut reconnect_attempts = 0u64;
    let mut stale_winners = 0u64;
    let mut verified_winners = 0u64;
    let mut pending_winners = u64::from(pending_submission.is_some());
    let mut last_error = None;
    let mut reconnect_backoff = RECONNECT_MIN;
    let mut next_reconnect = Instant::now();
    let mut reconnect_preference = ReconnectPreference::PreferActive;
    let mut last_manual_reconnect: Option<Instant> = None;
    let mut next_state_refresh = Instant::now() + PHOTON_STATE_RECHECK;
    let mut next_notice_check = Instant::now();
    let mut last_state_refresh = Instant::now();
    let mut submission_backoff = RECONNECT_MIN;
    let mut next_submission_retry = Instant::now();
    // The journaled claim was refused as not final at this height and waits
    // for a block on the current session.
    let mut claim_block_wait: Option<(u32, BlockWait)> = None;
    let mut stop = false;
    let initial_search_stats = search.snapshot();
    // This SearchHandle is new for this supervisor. Start at zero so a GPU
    // winner produced after SearchHandle::start but before this supervisor
    // thread is scheduled still triggers the authoritative freshness gate.
    let mut observed_search_winners = 0;
    let mut winner_refresh_pending = false;
    let mut unindexed = UnindexedSpends::default();
    let mut successor_parent: Option<String> = None;
    // The relay draws on the whole network catalog, not the probe-limited
    // connection candidates, so it reaches servers beyond the active one.
    let mut relay = ClaimRelay::spawn(
        relay_fulcrum_endpoints(&sources, &active_fulcrum_endpoint),
        cfg.token.photon_deployment(cfg.network),
    );
    let mut throughput = ThroughputTracker::new(
        Instant::now(),
        initial_search_stats.candidates,
        initial_search_stats.state == MiningState::Mining,
    );

    while !stop {
        if shutdown.is_requested() {
            user_paused = true;
            let _ = search.apply_control(SearchCommand::Pause);
            state = SupervisorState::Paused;
        }
        loop {
            match command_rx.try_recv() {
                Ok(SupervisorCommand::SetIntensity(value, reply)) => {
                    let result = cfg
                        .set_intensity(value)
                        .and_then(|()| search.set_intensity(value));
                    let _ = reply.send(result);
                }
                Ok(SupervisorCommand::SetDonation(value, reply)) => {
                    // Only remembered for the next start; the GPUs and rigs
                    // keep the donation this session started with.
                    let mut shared = shared_snapshot
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    shared.next_donation = (value != cfg.token_donation()).then_some(value);
                    let _ = reply.send(Ok(()));
                }
                Ok(SupervisorCommand::Pause(reply)) => {
                    user_paused = true;
                    let result = search.apply_control(SearchCommand::Pause).map(|_| ());
                    if result.is_ok() {
                        state = SupervisorState::Paused;
                    }
                    let _ = reply.send(result);
                }
                Ok(SupervisorCommand::Resume(reply)) => {
                    let unacknowledged = search.snapshot().winners > observed_search_winners;
                    let result = resume_search_if_safe(
                        &shutdown,
                        session.is_some(),
                        pending_winners,
                        unacknowledged,
                        &mut user_paused,
                        || search.apply_control(SearchCommand::Resume).map(|_| ()),
                    );
                    if result.is_ok() {
                        state = SupervisorState::Mining;
                    }
                    let _ = reply.send(result);
                }
                Ok(SupervisorCommand::SetPayout(payout, reply)) => {
                    if pending_winners != 0 {
                        let _ = reply.send(Err(
                            "payout change unavailable while a verified winner is pending".into(),
                        ));
                        continue;
                    }
                    let mut next_cfg = cfg.clone();
                    let result = next_cfg.set_payout(payout).and_then(|()| {
                        if next_cfg.generation_id == cfg.generation_id {
                            return Ok(());
                        }
                        let relay_fee_sats_per_kb = production_relay_fee_sats_per_kb(&next_cfg)?;
                        production_preflight_local(
                            &next_cfg,
                            &live,
                            &journal_path,
                            relay_fee_sats_per_kb,
                        )?;

                        let next_settlement = settlement.restamp(next_cfg.generation_id, &live)?;
                        search.replace_job(live.to_mining_job_for_network(
                            next_cfg.generation_id,
                            &next_cfg.payout_address,
                            next_cfg.network,
                        ))?;
                        cfg = next_cfg;
                        settlement = next_settlement;
                        job_changes = job_changes.saturating_add(1);
                        Ok(())
                    });
                    let _ = reply.send(result);
                }
                Ok(SupervisorCommand::SetFulcrum(endpoint, reply)) => {
                    if pending_winners != 0 {
                        let _ = reply.send(Err(
                            "endpoint change unavailable while runtime work is pending".into(),
                        ));
                        continue;
                    }
                    let result = match prepare_fulcrum_endpoint_change(&cfg, endpoint.as_deref()) {
                        Err(error) => Err(error),
                        Ok(None) => Ok(()),
                        Ok(Some((next_cfg, next_endpoints))) => {
                            let relay_fee_sats_per_kb = production_relay_fee_sats_per_kb(&next_cfg);
                            let next_settlement = settlement
                                .restamp(next_cfg.generation_id, &live)
                                .and_then(|next_settlement| {
                                    let relay_fee_sats_per_kb = relay_fee_sats_per_kb?;
                                    production_preflight_local(
                                        &next_cfg,
                                        &live,
                                        &journal_path,
                                        relay_fee_sats_per_kb,
                                    )?;

                                    Ok(next_settlement)
                                });
                            next_settlement.and_then(|next_settlement| {
                                let next_sources = SourceCatalog::configured(&next_cfg)?;
                                search.replace_job(live.to_mining_job_for_network(
                                    next_cfg.generation_id,
                                    &next_cfg.payout_address,
                                    next_cfg.network,
                                ))?;
                                cfg = next_cfg;
                                sources = next_sources;
                                settlement = next_settlement;
                                endpoints = next_endpoints;
                                job_changes = job_changes.saturating_add(1);
                                session = None;
                                reconnect_preference = ReconnectPreference::PreferActive;
                                state = SupervisorState::Reconnecting;
                                last_error = None;
                                reconnect_backoff = RECONNECT_MIN;
                                next_reconnect = Instant::now();
                                emit(
                                    &event_tx,
                                    RuntimeEvent::Reconnecting(
                                        "Fulcrum endpoint changed; reconnecting".into(),
                                    ),
                                );
                                Ok(())
                            })
                        }
                    };
                    let _ = reply.send(result);
                }
                Ok(SupervisorCommand::Reconnect(reply)) => {
                    let now = Instant::now();
                    let result = if pending_winners != 0 {
                        Err("reconnect unavailable while runtime work is pending".into())
                    } else if let Some(wait) = manual_reconnect_wait(last_manual_reconnect, now) {
                        Err(format!(
                            "reconnect again in {} s",
                            wait.as_millis().div_ceil(1000)
                        ))
                    } else {
                        last_manual_reconnect = Some(now);
                        session = None;
                        reconnect_preference =
                            manual_reconnect_preference(&sources, &active_fulcrum_endpoint);
                        state = SupervisorState::Reconnecting;
                        last_error = None;
                        reconnect_backoff = RECONNECT_MIN;
                        next_reconnect = Instant::now();
                        node_watch.try_now(Instant::now());
                        emit(
                            &event_tx,
                            RuntimeEvent::Reconnecting("manual Fulcrum reconnect requested".into()),
                        );
                        Ok(())
                    };
                    let _ = reply.send(result);
                }
                Ok(SupervisorCommand::Stop) | Err(TryRecvError::Disconnected) => {
                    shutdown.request();
                    user_paused = true;
                    let _ = search.apply_control(SearchCommand::Pause);
                    state = SupervisorState::Paused;
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        // A checked winner from a rig starts the same claim as a local one.
        let rig_winner = rigs.as_ref().is_some_and(RigHub::has_winner);
        if should_begin_winner_refresh(
            winner_refresh_pending,
            pending_winner.is_some(),
            pending_submission.is_some(),
            observed_search_winners,
            search.snapshot().winners,
        ) || (rig_winner
            && !winner_refresh_pending
            && pending_winner.is_none()
            && pending_submission.is_none())
        {
            // Stop new launches as soon as a host-verified GPU winner is
            // queued. Batches other GPUs still have in flight finish in the
            // background; the claim does not wait for them.
            winner_refresh_pending = true;
            pending_winners = 1;
            let _ = search.apply_control(SearchCommand::Pause);
            state = SupervisorState::Paused;
        }
        if shutdown.is_requested()
            && shutdown_can_exit(
                pending_winner.is_some() || winner_refresh_pending,
                search.batch_in_flight(),
            )
        {
            stop = true;
        }
        if stop {
            break;
        }
        // A reported change (a claim or a new block) brings the next refresh
        // forward; a broken connection shows up in that refresh. A claim
        // waiting for a block takes the block notices of any Fulcrum session.
        if let Some(active) = session
            .as_mut()
            .filter(|active| active.watching() || (claim_block_wait.is_some() && !active.is_node()))
        {
            if Instant::now() >= next_notice_check {
                next_notice_check = Instant::now() + NOTICE_CHECK;
                if active.take_change().unwrap_or(true) {
                    next_state_refresh = next_state_refresh
                        .min((last_state_refresh + NOTICE_REFRESH_GAP).max(Instant::now()));
                    if let Some((_, wait)) = claim_block_wait.as_mut() {
                        wait.notice(Instant::now());
                        next_submission_retry = wait.next_attempt;
                    }
                }
            }
        }
        let force_winner_refresh = winner_refresh_ready(winner_refresh_pending, session.is_some());
        if force_winner_refresh {
            // The winning GPU's batch has ended, since a winner is queued only
            // after its batch. Run the existing authoritative refresh
            // immediately rather than waiting for the next scheduled check.
            next_state_refresh = Instant::now();
        }
        // A ready node takes over through the reconnect path.
        let safe = session.is_some()
            && pending_winners == 0
            && pending_winner.is_none()
            && pending_submission.is_none()
            && !winner_refresh_pending;
        if let crate::job_source::Poll::Ready(ready) = node_watch.poll(Instant::now(), safe, || {
            let nodes: Vec<String> = cfg
                .custom_node_endpoints()
                .into_iter()
                .map(str::to_owned)
                .collect();
            let deployment = cfg.token.photon_deployment(cfg.network);
            let network = cfg.network;
            let mined = live.clone();
            let (send, receive) = mpsc::sync_channel(1);
            let _ = thread::Builder::new()
                .name("pickaxe-node-return".into())
                .spawn(move || {
                    let _ = send.send(crate::job_source::try_node_return(
                        &nodes, deployment, network, &mined,
                    ));
                });
            receive
        }) {
            node_ready = Some(ready);
            session = None;
            next_reconnect = Instant::now();
        }
        if session.is_none() {
            if Instant::now() >= next_reconnect {
                let now_ms = source_capability_now_ms(source_capability_epoch);
                let mut rotation_key =
                    u64::from(std::process::id()).wrapping_add(cfg.generation_id);
                if reconnect_preference == ReconnectPreference::RotateAway {
                    rotation_key = rotation_key.wrapping_add(reconnect_attempts);
                }
                reconnect_attempts = reconnect_attempts.saturating_add(1);
                endpoints = eligible_fulcrum_endpoints(
                    &sources,
                    now_ms,
                    rotation_key,
                    Some(&active_fulcrum_endpoint),
                    reconnect_preference,
                );
                let mut node_error = None;
                let reconnect_result = if let Some(ready) = node_ready.take() {
                    Ok(ready)
                } else if endpoints.is_empty() && cfg.custom_node_endpoints().is_empty() {
                    Err(
                        "no eligible Fulcrum source is currently available under source policy"
                            .to_string(),
                    )
                } else {
                    connect_job_source(&cfg, &endpoints, Some(&live)).and_then(|connection| {
                        node_error = connection.node_error;
                        let mut next = connection.session;
                        next.fetch_live_job().map(|job| (next, job))
                    })
                };
                match reconnect_result {
                    Ok((next_session, next_job)) => {
                        // The watch follows the installed source.
                        if next_session.is_node() {
                            if node_watch.is_down() {
                                emit(
                                    &event_tx,
                                    RuntimeEvent::NodeBack {
                                        endpoint: next_session.url.clone(),
                                    },
                                );
                            }
                            node_watch.up();
                        } else if has_node {
                            let reason = node_error
                                .take()
                                .unwrap_or_else(|| "the node gave no PHOTON state".to_owned());
                            if node_watch.down(Instant::now(), &reason) {
                                emit(&event_tx, RuntimeEvent::NodeDown { reason });
                            }
                        }
                        let connected_endpoint = next_session.url.clone();
                        let rotated =
                            !connected_endpoint.eq_ignore_ascii_case(&active_fulcrum_endpoint);
                        if rotated {
                            endpoint_rotations = endpoint_rotations.saturating_add(1);
                            emit(
                                &event_tx,
                                RuntimeEvent::EndpointRotated {
                                    from: active_fulcrum_endpoint.clone(),
                                    to: connected_endpoint.clone(),
                                },
                            );
                        }
                        active_fulcrum_endpoint = connected_endpoint;
                        // A reconnect may select a different active server or
                        // follow a source-catalog change from Settings.
                        relay = ClaimRelay::spawn(
                            relay_fulcrum_endpoints(&sources, &active_fulcrum_endpoint),
                            cfg.token.photon_deployment(cfg.network),
                        );
                        reconnects = reconnects.saturating_add(1);
                        refresh_failures.reconnect_success(rotated);
                        reconnect_backoff = RECONNECT_MIN;
                        last_error = None;
                        session = Some(next_session);
                        if pending_submission.is_some() {
                            // Finish or resolve the journaled winner on this
                            // session first. The next job's preflight refuses
                            // to start while that journal exists, so applying
                            // it here would drop the session again, forever.
                            emit(
                                &event_tx,
                                RuntimeEvent::Reconnected(active_fulcrum_endpoint.clone()),
                            );
                            next_submission_retry = Instant::now();
                            state = SupervisorState::Paused;
                        } else {
                            let applied = if unindexed.indexer_lags(&next_job, Instant::now()) {
                                Ok(false)
                            } else {
                                unindexed.clear();
                                apply_refreshed_job(
                                    session.as_mut().expect("session was just installed"),
                                    &mut cfg,
                                    &mut live,
                                    &mut settlement,
                                    &search,
                                    &journal_path,
                                    next_job,
                                )
                            };
                            match applied {
                                Ok(changed) => {
                                    if changed {
                                        job_changes = job_changes.saturating_add(1);
                                    }
                                    emit(&event_tx, RuntimeEvent::Reconnected(live.url.clone()));
                                    next_state_refresh = Instant::now() + PHOTON_STATE_RECHECK;
                                    if search_resume_allowed(
                                        &shutdown,
                                        user_paused,
                                        pending_winners,
                                    ) {
                                        let _ = search.apply_control(SearchCommand::Resume);
                                        state = SupervisorState::Mining;
                                    } else {
                                        state = SupervisorState::Paused;
                                    }
                                }
                                Err(error) => {
                                    last_error = Some(error.clone());
                                    state = SupervisorState::Reconnecting;
                                    emit(
                                        &event_tx,
                                        RuntimeEvent::Reconnecting(format!(
                                            "generation settlement preflight retry: {error}"
                                        )),
                                    );
                                    session = None;
                                    reconnect_preference = ReconnectPreference::PreferActive;
                                    next_reconnect = Instant::now() + reconnect_backoff;
                                    reconnect_backoff = reconnect_backoff
                                        .checked_mul(2)
                                        .unwrap_or(RECONNECT_MAX)
                                        .min(RECONNECT_MAX);
                                }
                            }
                        }
                    }
                    Err(error) => {
                        last_error = Some(error.clone());
                        state = SupervisorState::Reconnecting;
                        if reconnect_preference == ReconnectPreference::SamePeer {
                            let now_ms = source_capability_now_ms(source_capability_epoch);
                            let _ = sources.record_failure(
                                SourceKind::Fulcrum,
                                &active_fulcrum_endpoint,
                                now_ms,
                            );
                            reconnect_preference = ReconnectPreference::RotateAway;
                        }
                        emit(&event_tx, RuntimeEvent::Reconnecting(error));
                        next_reconnect = Instant::now() + reconnect_backoff;
                        reconnect_backoff = reconnect_backoff
                            .checked_mul(2)
                            .unwrap_or(RECONNECT_MAX)
                            .min(RECONNECT_MAX);
                    }
                }
            }
        } else if pending_winner.is_some() {
            if Instant::now() >= next_submission_retry {
                let winner = pending_winner.as_ref().expect("checked above");
                match prepare_submission_for_network(
                    winner,
                    &cfg,
                    &live,
                    &settlement,
                    &journal_path,
                ) {
                    Ok(pending) => {
                        pending_submission = Some(pending);
                        pending_winner = None;
                        last_error = None;
                        submission_backoff = RECONNECT_MIN;
                        next_submission_retry = Instant::now();
                        state = SupervisorState::Paused;
                    }
                    Err(error) => {
                        last_error = Some(error.clone());
                        state = SupervisorState::Error;
                        emit(&event_tx, RuntimeEvent::Error(error));
                        next_submission_retry = Instant::now() + submission_backoff;
                        submission_backoff = submission_backoff
                            .checked_mul(2)
                            .unwrap_or(RECONNECT_MAX)
                            .min(RECONNECT_MAX);
                    }
                }
            }
        } else if pending_submission.is_some() {
            let pending = pending_submission.as_ref().expect("checked above").clone();
            if successor_parent.as_deref() != Some(pending.parent_txid.as_str()) {
                // Keep the GPU busy on this winner's own successor baton while
                // the parent is broadcast; the journal still gates recovery.
                successor_parent = Some(pending.parent_txid.clone());
                match begin_successor_generation(
                    &pending,
                    &mut cfg,
                    &mut live,
                    &mut settlement,
                    &search,
                    &mut unindexed,
                ) {
                    Ok(true) => {
                        job_changes = job_changes.saturating_add(1);
                        emit_job_change_if_changed(&event_tx, true, cfg.generation_id, &live);
                        if search_resume_allowed(&shutdown, user_paused, 0) {
                            pending_winners = 0;
                            let _ = search.apply_control(SearchCommand::Resume);
                            state = SupervisorState::Mining;
                        }
                    }
                    Ok(false) => {}
                    Err(error) => emit(
                        &event_tx,
                        RuntimeEvent::Error(format!(
                            "successor mining unavailable until the parent resolves: {error}"
                        )),
                    ),
                }
            }
            // On a node, a claim waiting for a block costs one tip read per
            // recheck until the tip passes the refusal. A failed read leaves
            // the try due, and the try reports the failure as before.
            if Instant::now() >= next_submission_retry {
                if let Some((refused_at, wait)) = claim_block_wait.as_mut() {
                    let active = session.as_mut().expect("checked session above");
                    if let Ok(false) = tip_passed_refusal(active, *refused_at) {
                        *wait = BlockWait::after_attempt(Instant::now(), wait.recheck);
                        next_submission_retry = wait.next_attempt;
                    }
                }
            }
            if Instant::now() >= next_submission_retry {
                let attempt = attempt_pending_submission(
                    session.as_mut().expect("checked session above"),
                    &cfg,
                    &pending,
                    &journal_path,
                    Some(ClaimContext {
                        unindexed: &unindexed,
                        live: &live,
                        relay: relay.as_ref(),
                    }),
                );
                // Only another not-final refusal keeps the claim waiting for
                // a block; every other outcome ends that wait.
                let reported_block_wait = claim_block_wait.take().map(|(height, _)| height);
                match attempt {
                    Ok(SubmissionAttempt::AwaitingBlock(refused_at)) => {
                        // In a session
                        // What: a refusal by node policy is an answer, not a
                        // transport failure, so this session stays: the next
                        // try follows a pushed notice (a block, or another
                        // claim on the covenant), or one read per 30 s on
                        // Fulcrum (2 s on a node), and the same bytes go out
                        // once the tip is past the refusal. The GPUs keep
                        // mining this winner's successor meanwhile.
                        // Look here if: a claim refused as not final makes
                        // the session reconnect, or is not sent again after
                        // a block.
                        if reported_block_wait != Some(refused_at) {
                            emit(
                                &event_tx,
                                RuntimeEvent::ClaimWaitsForBlock {
                                    txid: pending.parent_txid.clone(),
                                    height: refused_at,
                                },
                            );
                        }
                        let active = session.as_ref().expect("checked session above");
                        let wait =
                            BlockWait::after_attempt(Instant::now(), not_final_recheck(active));
                        claim_block_wait = Some((refused_at, wait));
                        next_submission_retry = wait.next_attempt;
                        submission_backoff = RECONNECT_MIN;
                        last_error = None;
                        // `pending_winners` is 0 once the successor
                        // generation is the job; a user pause stays.
                        if search_resume_allowed(&shutdown, user_paused, pending_winners) {
                            let _ = search.apply_control(SearchCommand::Resume);
                            state = SupervisorState::Mining;
                        } else {
                            state = SupervisorState::Paused;
                        }
                    }
                    Ok(SubmissionAttempt::AwaitingBaton(_)) => {
                        last_error = None;
                        state = SupervisorState::Paused;
                        next_submission_retry = Instant::now() + ACCEPTED_BATON_RECHECK;
                    }
                    Ok(SubmissionAttempt::Complete(fresh)) => {
                        match resolve_confirmed_submission(&pending, &fresh, &journal_path) {
                            Ok(()) => {
                                if pending.is_direct() {
                                    emit(
                                        &event_tx,
                                        RuntimeEvent::DirectRewardAccepted {
                                            txid: pending.parent_txid.clone(),
                                            recipient: pending
                                                .mode
                                                .as_deref()
                                                .unwrap_or_default()
                                                .trim_start_matches("direct_")
                                                .into(),
                                        },
                                    );
                                } else {
                                    emit(
                                        &event_tx,
                                        RuntimeEvent::SubmissionAccepted {
                                            parent_txid: pending.parent_txid.clone(),
                                            child_txid: pending.settlement_txid.clone(),
                                        },
                                    );
                                }
                                pending_submission = None;
                                pending_winners = 0;
                                last_error = None;
                                submission_backoff = RECONNECT_MIN;
                                next_submission_retry = Instant::now();

                                match apply_refreshed_job(
                                    session.as_mut().expect("checked session above"),
                                    &mut cfg,
                                    &mut live,
                                    &mut settlement,
                                    &search,
                                    &journal_path,
                                    *fresh,
                                ) {
                                    Ok(changed) => {
                                        if changed {
                                            job_changes = job_changes.saturating_add(1);
                                        }
                                        next_state_refresh = Instant::now() + PHOTON_STATE_RECHECK;
                                        if !search_resume_allowed(
                                            &shutdown,
                                            user_paused,
                                            pending_winners,
                                        ) {
                                            state = SupervisorState::Paused;
                                        } else {
                                            let _ = search.apply_control(SearchCommand::Resume);
                                            state = SupervisorState::Mining;
                                        }
                                    }
                                    Err(error) => {
                                        last_error = Some(error.clone());
                                        state = SupervisorState::Reconnecting;
                                        emit(&event_tx, RuntimeEvent::Reconnecting(error));
                                        session = None;
                                        reconnect_preference = ReconnectPreference::PreferActive;
                                        next_reconnect = Instant::now() + reconnect_backoff;
                                        reconnect_backoff = reconnect_backoff
                                            .checked_mul(2)
                                            .unwrap_or(RECONNECT_MAX)
                                            .min(RECONNECT_MAX);
                                    }
                                }
                            }
                            Err(error) => {
                                last_error = Some(error.clone());
                                state = SupervisorState::Error;
                                emit(&event_tx, RuntimeEvent::Error(error));
                                next_submission_retry = Instant::now() + submission_backoff;
                                submission_backoff = submission_backoff
                                    .checked_mul(2)
                                    .unwrap_or(RECONNECT_MAX)
                                    .min(RECONNECT_MAX);
                            }
                        }
                    }
                    Ok(SubmissionAttempt::StaleUnbroadcast(next_job)) => {
                        match resolve_stale_submission(&pending, &next_job, &journal_path) {
                            Ok(()) => {
                                pending_submission = None;
                                pending_winners = 0;
                                stale_winners = stale_winners.saturating_add(1);
                                last_error = None;
                                // The parent never spent its baton, so the
                                // indexer's view replaces any successor work.
                                unindexed.clear();
                                match apply_refreshed_job(
                                    session.as_mut().expect("checked session above"),
                                    &mut cfg,
                                    &mut live,
                                    &mut settlement,
                                    &search,
                                    &journal_path,
                                    *next_job,
                                ) {
                                    Ok(changed) => {
                                        if changed {
                                            job_changes = job_changes.saturating_add(1);
                                        }
                                        next_state_refresh = Instant::now() + PHOTON_STATE_RECHECK;
                                        if !search_resume_allowed(
                                            &shutdown,
                                            user_paused,
                                            pending_winners,
                                        ) {
                                            state = SupervisorState::Paused;
                                        } else {
                                            let _ = search.apply_control(SearchCommand::Resume);
                                            state = SupervisorState::Mining;
                                        }
                                    }
                                    Err(error) => {
                                        last_error = Some(error.clone());
                                        state = SupervisorState::Reconnecting;
                                        emit(
                                            &event_tx,
                                            RuntimeEvent::Reconnecting(format!(
                                                "generation settlement preflight retry: {error}"
                                            )),
                                        );
                                        session = None;
                                        reconnect_preference = ReconnectPreference::PreferActive;
                                        next_reconnect = Instant::now() + reconnect_backoff;
                                        reconnect_backoff = reconnect_backoff
                                            .checked_mul(2)
                                            .unwrap_or(RECONNECT_MAX)
                                            .min(RECONNECT_MAX);
                                    }
                                }
                            }
                            Err(error) => {
                                last_error = Some(error.clone());
                                state = SupervisorState::Error;
                                emit(&event_tx, RuntimeEvent::Error(error));
                                next_submission_retry = Instant::now() + submission_backoff;
                            }
                        }
                    }
                    Err(error) => {
                        last_error = Some(error.clone());
                        state = SupervisorState::Reconnecting;
                        emit(
                            &event_tx,
                            RuntimeEvent::Reconnecting(format!("winner submission retry: {error}")),
                        );
                        let _ = search.apply_control(SearchCommand::Pause);
                        session = None;
                        reconnect_preference = ReconnectPreference::PreferActive;
                        next_reconnect = Instant::now() + submission_backoff;
                        submission_backoff = submission_backoff
                            .checked_mul(2)
                            .unwrap_or(RECONNECT_MAX)
                            .min(RECONNECT_MAX);
                    }
                }
            }
        } else if Instant::now() >= next_state_refresh {
            let previous_state_refresh = next_state_refresh;
            last_state_refresh = Instant::now();
            let refreshed = if force_winner_refresh {
                // Every new claim is a direct claim, which re-checks the live
                // baton before broadcast while the GPU mines its successor.
                // Match the winner against the current job without another
                // round trip; a stale claim resolves through its journal.
                Ok(PhotonBoundaryRefresh {
                    job: live.clone(),
                    route_warning: None,
                })
            } else {
                refresh_photon_job_on_cadence(
                    &cfg,
                    session.as_mut().expect("checked session above"),
                    &mut sources,
                    &mut native_photon_session,
                    source_capability_epoch,
                    node_watch.is_down(),
                )
            };
            next_state_refresh = next_periodic_deadline(
                previous_state_refresh,
                Instant::now(),
                photon_refresh_interval(session.as_ref()),
            );
            match refreshed {
                Ok(boundary) => {
                    refresh_failures.refresh_success();
                    if let Some(warning) = boundary.route_warning.as_ref() {
                        if last_error.as_deref() != Some(warning.as_str()) {
                            emit(&event_tx, RuntimeEvent::Error(warning.clone()));
                        }
                        last_error = Some(warning.clone());
                    }
                    state_checks = state_checks.saturating_add(1);
                    // An indexer still listing a baton this miner spent keeps
                    // the current successor generation mining.
                    let applied = if unindexed.indexer_lags(&boundary.job, Instant::now()) {
                        Ok(false)
                    } else {
                        unindexed.clear();
                        apply_refreshed_job(
                            session.as_mut().expect("checked session above"),
                            &mut cfg,
                            &mut live,
                            &mut settlement,
                            &search,
                            &journal_path,
                            boundary.job,
                        )
                    };
                    match applied {
                        Ok(changed) => {
                            if changed {
                                job_changes = job_changes.saturating_add(1);
                            }
                            emit_job_change_if_changed(
                                &event_tx,
                                changed,
                                cfg.generation_id,
                                &live,
                            );

                            if force_winner_refresh {
                                let drained = search.drain_winners();
                                let drained_count = drained.len();
                                let from_rigs =
                                    rigs.as_ref().map(RigHub::take_winners).unwrap_or_default();
                                for winner in drained.into_iter().chain(from_rigs) {
                                    if winner_matches_live(&winner, cfg.generation_id, &live) {
                                        verified_winners = verified_winners.saturating_add(1);
                                        pending_winners = 1;
                                        let _ = search.apply_control(SearchCommand::Pause);
                                        state = SupervisorState::Paused;
                                        emit(
                                            &event_tx,
                                            RuntimeEvent::VerifiedWinner(winner.clone()),
                                        );
                                        match prepare_submission_for_network(
                                            &winner,
                                            &cfg,
                                            &live,
                                            &settlement,
                                            &journal_path,
                                        ) {
                                            Ok(pending) => {
                                                pending_submission = Some(pending);
                                                submission_backoff = RECONNECT_MIN;
                                                next_submission_retry = Instant::now();
                                                last_error = None;
                                            }
                                            Err(error) => {
                                                pending_winner = Some(winner);
                                                last_error = Some(error.clone());
                                                state = SupervisorState::Reconnecting;
                                                emit(
                                                    &event_tx,
                                                    RuntimeEvent::Reconnecting(format!(
                                                        "settlement preparation retry: {error}"
                                                    )),
                                                );
                                                session = None;
                                                reconnect_preference =
                                                    ReconnectPreference::PreferActive;
                                                next_reconnect =
                                                    Instant::now() + submission_backoff;
                                                submission_backoff = submission_backoff
                                                    .checked_mul(2)
                                                    .unwrap_or(RECONNECT_MAX)
                                                    .min(RECONNECT_MAX);
                                            }
                                        }
                                        break;
                                    } else {
                                        stale_winners = stale_winners.saturating_add(1);
                                        emit(
                                            &event_tx,
                                            RuntimeEvent::StaleWinner {
                                                winner_generation: winner.generation_id,
                                                current_generation: cfg.generation_id,
                                            },
                                        );
                                    }
                                }
                                observed_search_winners =
                                    acknowledge_drained(observed_search_winners, drained_count);
                                winner_refresh_pending = false;
                                if pending_winner.is_none() && pending_submission.is_none() {
                                    pending_winners = 0;
                                }
                            }

                            if pending_winners == 0 && boundary.route_warning.is_none() {
                                last_error = None;
                            }
                            if (changed || force_winner_refresh)
                                && session.is_some()
                                && search_resume_allowed(&shutdown, user_paused, pending_winners)
                            {
                                let _ = search.apply_control(SearchCommand::Resume);
                                state = SupervisorState::Mining;
                            }
                        }
                        Err(error) => {
                            last_error = Some(error.clone());
                            state = SupervisorState::Reconnecting;
                            emit(
                                &event_tx,
                                RuntimeEvent::Reconnecting(format!(
                                    "generation settlement preflight retry: {error}"
                                )),
                            );
                            session = None;
                            reconnect_preference = ReconnectPreference::PreferActive;
                            next_reconnect = Instant::now() + reconnect_backoff;
                            reconnect_backoff = reconnect_backoff
                                .checked_mul(2)
                                .unwrap_or(RECONNECT_MAX)
                                .min(RECONNECT_MAX);
                        }
                    }
                }
                Err(error) => {
                    last_error = Some(error.clone());
                    let failure_kind = classify_refresh_failure(&error);
                    match refresh_failures.failure(failure_kind) {
                        RefreshFailureAction::RetainGeneration => {
                            emit(
                                &event_tx,
                                RuntimeEvent::StateRefreshFailed {
                                    error,
                                    consecutive: refresh_failures.consecutive,
                                },
                            );
                        }
                        RefreshFailureAction::ReconnectCurrent => {
                            state = SupervisorState::Reconnecting;
                            reconnect_preference = ReconnectPreference::SamePeer;
                            let reconnect_reason = match failure_kind {
                                RefreshFailureKind::Transient => format!(
                                    "PHOTON refresh failed {consecutive} times; reconnecting the same source while this generation keeps mining: {error}",
                                    consecutive = refresh_failures.consecutive
                                ),
                                RefreshFailureKind::Transport => format!(
                                    "source transport failed; reconnecting the same peer before any rotation: {error}"
                                ),
                            };
                            emit(&event_tx, RuntimeEvent::Reconnecting(reconnect_reason));
                            session = None;
                            next_reconnect = Instant::now() + reconnect_backoff;
                            reconnect_backoff = reconnect_backoff
                                .checked_mul(2)
                                .unwrap_or(RECONNECT_MAX)
                                .min(RECONNECT_MAX);
                        }
                        RefreshFailureAction::RotateSource => {
                            let now_ms = source_capability_now_ms(source_capability_epoch);
                            let _ = sources.record_failure(
                                SourceKind::Fulcrum,
                                &active_fulcrum_endpoint,
                                now_ms,
                            );
                            state = SupervisorState::Reconnecting;
                            reconnect_preference = ReconnectPreference::RotateAway;
                            let reconnect_reason = match failure_kind {
                                RefreshFailureKind::Transient => format!(
                                    "PHOTON refresh kept failing after a same-source reconnect; rotating source while this generation keeps mining: {error}"
                                ),
                                RefreshFailureKind::Transport => format!(
                                    "Fulcrum transport lost; rotating source while current generation keeps mining: {error}"
                                ),
                            };
                            emit(&event_tx, RuntimeEvent::Reconnecting(reconnect_reason));
                            session = None;
                            next_reconnect = Instant::now() + reconnect_backoff;
                            reconnect_backoff = reconnect_backoff
                                .checked_mul(2)
                                .unwrap_or(RECONNECT_MAX)
                                .min(RECONNECT_MAX);
                        }
                    }
                }
            }
        }

        // Rigs mine whatever this miner mines: share each new generation.
        if let Some(rigs) = rigs.as_ref() {
            if rigs.published_generation() != Some(cfg.generation_id) {
                rigs.publish(live.to_mining_job_for_network(
                    cfg.generation_id,
                    &cfg.payout_address,
                    cfg.network,
                ));
            }
        }
        write_snapshot(
            &shared_snapshot,
            state,
            &cfg,
            &live,
            &search,
            state_checks,
            &refresh_failures,
            job_changes,
            reconnects,
            endpoint_rotations,
            stale_winners,
            verified_winners,
            pending_winners,
            last_error.clone(),
            &mut throughput,
            node_watch.status(
                Instant::now(),
                session.as_ref().is_some_and(ElectrumSession::is_node),
            ),
        );
        if let Some(rigs) = rigs.as_ref() {
            shared_snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .rigs = Some(rigs.summary());
        }
        thread::sleep(SUPERVISOR_POLL);
    }

    let mut final_stats = search.stop();
    let mut snapshot = shared_snapshot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    final_stats.current_rate = 0.0;
    final_stats.peak_rate = snapshot.search.peak_rate;
    snapshot.state = SupervisorState::Stopped;
    snapshot.search = final_stats;
}

struct PhotonBoundaryRefresh {
    job: LiveJob,
    route_warning: Option<String>,
}

/// Chooses a PHOTON job at the verified source boundary.
fn select_boundary_photon_job(
    _cfg: &RuntimeConfig,
    sources: &SourceCatalog,
    native_snapshot: Option<&LiveStateSnapshot>,
    canonical_snapshot: &LiveStateSnapshot,
    now_ms: u64,
) -> LiveJob {
    if let (Some(native), Some(selected)) = (
        native_snapshot,
        sources.router().select_photon_route(now_ms),
    ) {
        if selected.kind == SourceKind::NativeNode && native.job.url == selected.endpoint {
            return native.job.clone();
        }
    }
    canonical_snapshot.job.clone()
}

fn eligible_native_endpoints(
    cfg: &RuntimeConfig,
    sources: &SourceCatalog,
    now_ms: u64,
) -> Vec<String> {
    cfg.custom_node_endpoints()
        .into_iter()
        .filter(|url| {
            sources.available_at(
                SourceKind::NativeNode,
                &crate::node::redact_url(url),
                now_ms,
            )
        })
        .map(str::to_string)
        .collect()
}

/// Records a canonical Fulcrum capability probe.
fn record_canonical_fulcrum_probe(
    sources: &mut SourceCatalog,
    canonical_snapshot: &LiveStateSnapshot,
    now_ms: u64,
    latency_ms: u32,
) -> Result<(), String> {
    let endpoint = canonical_snapshot.job.url.as_str();
    if !sources
        .entries()
        .iter()
        .any(|entry| entry.kind == SourceKind::Fulcrum && entry.endpoint == endpoint)
    {
        sources.add_user(SourceKind::Fulcrum, endpoint, "Active Fulcrum")?;
    }
    sources.record_success(SourceKind::Fulcrum, endpoint, now_ms, latency_ms)?;
    for capability in [
        SourceCapability::ChainHeight,
        SourceCapability::TokenState,
        SourceCapability::PhotonState,
    ] {
        sources.verify_capability(
            SourceKind::Fulcrum,
            endpoint,
            capability,
            now_ms,
            DEFAULT_CAPABILITY_TTL_MS,
        )?;
    }
    Ok(())
}

/// Records the native node PHOTON equivalence proof.
fn record_native_photon_probe(
    sources: &mut SourceCatalog,
    endpoint: &str,
    canonical_snapshot: &LiveStateSnapshot,
    native_result: Result<LiveStateSnapshot, String>,
    now_ms: u64,
    latency_ms: u32,
) -> (Option<LiveStateSnapshot>, Option<String>) {
    let endpoint_identity = crate::node::redact_url(endpoint);
    let verified = native_result.and_then(|snapshot| {
        crate::node::verify_photon_state_equivalence(&snapshot, canonical_snapshot)?;
        let proof =
            NativePhotonEquivalenceProof::from_verified_snapshot(&endpoint_identity, &snapshot)?;
        sources.record_success(
            SourceKind::NativeNode,
            &endpoint_identity,
            now_ms,
            latency_ms,
        )?;
        sources.verify_native_photon_capability(&proof, now_ms, DEFAULT_CAPABILITY_TTL_MS)?;
        Ok(snapshot)
    });
    match verified {
        Ok(snapshot) => (Some(snapshot), None),
        Err(error) => {
            let _ = sources.revoke_native_photon_capability(&endpoint_identity);
            let _ = sources.record_failure(SourceKind::NativeNode, &endpoint_identity, now_ms);
            (
                None,
                Some(format!(
                    "same-tip BCHN/Fulcrum equivalence proof failed: {error}"
                )),
            )
        }
    }
}

/// Refreshes a native job while enforcing its current proof.
fn refresh_native_with_current_proof(
    sources: &mut SourceCatalog,
    endpoint: &str,
    native_result: Result<LiveStateSnapshot, String>,
    now_ms: u64,
    latency_ms: u32,
) -> Result<LiveStateSnapshot, String> {
    let endpoint_identity = crate::node::redact_url(endpoint);
    let proof = sources
        .native_photon_proof_at(&endpoint_identity, now_ms)
        .cloned()
        .ok_or_else(|| {
            "native-node PHOTON continuity requires a current canonical equivalence proof"
                .to_string()
        })?;

    match native_result {
        Ok(snapshot) => {
            // A native-only refresh proves liveness, not canonical equivalence. Keep the
            // original capability expiry so Fulcrum must be available again before the
            // proof lease can be renewed. The lease remains bound to the exact proven
            // tip/work state; a changed native snapshot requires canonical re-proof.
            if let Err(error) = proof.validate_continuation(&snapshot) {
                let _ = sources.revoke_native_photon_capability(&endpoint_identity);
                let _ = sources.record_failure(SourceKind::NativeNode, &endpoint_identity, now_ms);
                return Err(error);
            }
            sources.record_success(
                SourceKind::NativeNode,
                &endpoint_identity,
                now_ms,
                latency_ms,
            )?;
            Ok(snapshot)
        }
        Err(error) => {
            let _ = sources.revoke_native_photon_capability(&endpoint_identity);
            let _ = sources.record_failure(SourceKind::NativeNode, &endpoint_identity, now_ms);
            Err(format!(
                "proven native-node PHOTON refresh failed during canonical outage: {error}"
            ))
        }
    }
}

/// What: the PHOTON job source. With a BCH node configured, the miner's own
/// node comes first: it finds the baton in its UTXO set, follows it through
/// its mempool and blocks, and sends the claims. The Fulcrum servers are used
/// when no node is configured or none can give the PHOTON state.
/// Why: mining is for nodes. Before, a node was trusted only after Fulcrum
/// confirmed its view, so mining needed Fulcrum to start and stopped after a
/// claim whenever Fulcrum was unreachable.
/// Look here if: a miner with a node mines from Fulcrum (its node failed the
/// scan or the RPC login; the error names it), or a node mines a stale baton.
fn connect_job_source(
    cfg: &RuntimeConfig,
    fulcrum: &[String],
    mining: Option<&LiveJob>,
) -> Result<JobSourceConnection, String> {
    let deployment = cfg.token.photon_deployment(cfg.network);
    let nodes: Vec<String> = cfg
        .custom_node_endpoints()
        .into_iter()
        .map(str::to_owned)
        .collect();
    if nodes.is_empty() {
        return ElectrumSession::connect_failover_for_deployment(fulcrum, deployment).map(
            |session| JobSourceConnection {
                session,
                node_error: None,
            },
        );
    }
    // A baton to start from: the job being mined on a reconnect, or at start
    // a Fulcrum server's answer, which the node checks for itself; without
    // either the node scans its UTXO set.
    let mut fallback = None;
    let known = match mining {
        Some(job) => Some(job.clone()),
        None if fulcrum.is_empty() => None,
        None => match ElectrumSession::connect_failover_for_deployment(fulcrum, deployment) {
            Ok(mut session) => {
                let job = session.fetch_live_job().ok();
                fallback = Some(session);
                job
            }
            Err(_) => None,
        },
    };
    match ElectrumSession::connect_node_failover(&nodes, deployment, known.as_ref()) {
        Ok(session) => Ok(JobSourceConnection {
            session,
            node_error: None,
        }),
        Err(node_error) => match fallback {
            Some(session) => Ok(JobSourceConnection {
                session,
                node_error: Some(node_error),
            }),
            None => ElectrumSession::connect_failover_for_deployment(fulcrum, deployment)
                .map(|session| JobSourceConnection {
                    session,
                    node_error: Some(node_error.clone()),
                })
                .map_err(|error| format!("{node_error}\n{error}")),
        },
    }
}

/// The job source connected, and why the node was skipped
/// when a node is configured and the source is Fulcrum.
struct JobSourceConnection {
    session: ElectrumSession,
    node_error: Option<String>,
}

/// Refreshes the PHOTON job on the periodic source cadence;
/// with `skip_native` (the node is down) no node call runs.
fn refresh_photon_job_on_cadence(
    cfg: &RuntimeConfig,
    canonical: &mut ElectrumSession,
    sources: &mut SourceCatalog,
    native_session: &mut Option<crate::node::NativePhotonSession>,
    epoch: Instant,
    skip_native: bool,
) -> Result<PhotonBoundaryRefresh, String> {
    // On the miner's own node, its state is the job.
    if canonical.is_node() {
        *native_session = None;
        return canonical
            .fetch_live_snapshot()
            .map(|snapshot| PhotonBoundaryRefresh {
                job: snapshot.job,
                route_warning: None,
            });
    }
    // Skip_native
    // What: while the node is down, the refresh asks Fulcrum alone: no node
    // connect, scan or proof runs on the loop thread; the node watch asks
    // the node on its own thread.
    // Why: an 8 s connect or a scan of up to 180 s here blocked claims.
    // Look here if: a miner never returns to its node, or Fulcrum refreshes
    // stall while the node is down.
    if skip_native {
        *native_session = None;
        let now_ms = source_capability_now_ms(epoch);
        let started = Instant::now();
        let snapshot = canonical.fetch_live_snapshot()?;
        let latency_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
        record_canonical_fulcrum_probe(sources, &snapshot, now_ms, latency_ms)?;
        return Ok(PhotonBoundaryRefresh {
            job: snapshot.job,
            route_warning: None,
        });
    }
    let now_ms = source_capability_now_ms(epoch);
    let canonical_started = Instant::now();
    let canonical_result = canonical.fetch_live_snapshot();
    let canonical_latency_ms =
        u32::try_from(canonical_started.elapsed().as_millis()).unwrap_or(u32::MAX);
    let canonical_snapshot = match canonical_result {
        Ok(snapshot) => snapshot,
        Err(canonical_error) => {
            let endpoint = cfg.custom_node_endpoints().into_iter().find(|url| {
                sources.supports_at(
                    SourceKind::NativeNode,
                    &crate::node::redact_url(url),
                    SourceCapability::PhotonState,
                    now_ms,
                )
            }).ok_or_else(|| {
                format!(
                    "canonical Fulcrum PHOTON refresh failed and no proven native node is available: {canonical_error}"
                )
            })?;

            let probe_started = Instant::now();
            let native_result = (|| {
                if native_session
                    .as_ref()
                    .is_none_or(|session| session.endpoint() != endpoint)
                {
                    *native_session = Some(crate::node::NativePhotonSession::connect_failover(
                        &[endpoint.to_string()],
                        cfg.token.photon_deployment(cfg.network),
                    )?);
                }
                native_session
                    .as_mut()
                    .expect("native PHOTON session was initialized above")
                    .refresh()
            })();
            let latency_ms = u32::try_from(probe_started.elapsed().as_millis()).unwrap_or(u32::MAX);
            if native_result.is_err() {
                *native_session = None;
            }
            let native_snapshot = refresh_native_with_current_proof(
                sources,
                endpoint,
                native_result,
                now_ms,
                latency_ms,
            )?;
            return Ok(PhotonBoundaryRefresh {
                job: native_snapshot.job,
                route_warning: Some(format!(
                    "canonical Fulcrum PHOTON refresh failed; continuing on current proven native-node lease until re-proof or expiry: {canonical_error}"
                )),
            });
        }
    };
    record_canonical_fulcrum_probe(sources, &canonical_snapshot, now_ms, canonical_latency_ms)?;
    let node_endpoints = eligible_native_endpoints(cfg, sources, now_ms);
    if node_endpoints.is_empty() {
        *native_session = None;
        return Ok(PhotonBoundaryRefresh {
            job: canonical_snapshot.job,
            route_warning: None,
        });
    };

    if native_session.as_ref().is_some_and(|session| {
        !node_endpoints
            .iter()
            .any(|endpoint| endpoint == session.endpoint())
    }) {
        *native_session = None;
    }

    let probe_started = Instant::now();
    let native_result = (|| {
        if native_session.is_none() {
            *native_session = Some(crate::node::NativePhotonSession::connect_failover(
                &node_endpoints,
                cfg.token.photon_deployment(cfg.network),
            )?);
        }
        native_session
            .as_mut()
            .expect("native PHOTON session was initialized above")
            .refresh()
    })();
    let endpoint = native_session
        .as_ref()
        .map(|session| session.endpoint().to_string());
    if native_result.is_err() {
        *native_session = None;
    }
    let latency_ms = u32::try_from(probe_started.elapsed().as_millis()).unwrap_or(u32::MAX);
    let (native_snapshot, native_error) = record_native_photon_probe(
        sources,
        endpoint.as_deref().unwrap_or(&node_endpoints[0]),
        &canonical_snapshot,
        native_result,
        now_ms,
        latency_ms,
    );
    if native_error.is_some() {
        *native_session = None;
    }
    Ok(PhotonBoundaryRefresh {
        job: select_boundary_photon_job(
            cfg,
            sources,
            native_snapshot.as_ref(),
            &canonical_snapshot,
            now_ms,
        ),
        route_warning: native_error.map(|error| {
            format!("native-node PHOTON route fell back to canonical Fulcrum: {error}")
        }),
    })
}

/// Pauses the old search generation before installing a new job.
fn prepare_generation_transition<F>(
    cfg: &RuntimeConfig,
    live: &LiveJob,
    settlement: &SettlementState,
    next: &LiveJob,
    mut preflight_next: F,
) -> Result<Option<(RuntimeConfig, SettlementState)>, String>
where
    F: FnMut(&RuntimeConfig, &LiveJob) -> Result<(), String>,
{
    if !live_job_changed(live, next) {
        return Ok(None);
    }

    settlement.ensure_current(cfg.generation_id, live)?;
    let mut next_cfg = cfg.clone();
    next_cfg.bump_generation();
    preflight_next(&next_cfg, next)?;
    let next_settlement = SettlementState::new(next_cfg.generation_id, next)?;
    Ok(Some((next_cfg, next_settlement)))
}

#[allow(clippy::too_many_arguments)]
/// Installs a verified refreshed job into the active search generation.
fn apply_refreshed_job(
    session: &mut ElectrumSession,
    cfg: &mut RuntimeConfig,
    live: &mut LiveJob,
    settlement: &mut SettlementState,
    search: &SearchHandle,
    journal_path: &Path,
    mut next: LiveJob,
) -> Result<bool, String> {
    if let Err(error) = refresh_live_fee(session, cfg, &mut next) {
        let _ = search.apply_control(SearchCommand::Pause);
        return Err(error);
    }
    if next.relay_fee_sats_per_kb > live.relay_fee_sats_per_kb {
        search.apply_control(SearchCommand::Pause)?;
    }
    let staged =
        prepare_generation_transition(cfg, live, settlement, &next, |next_cfg, next_live| {
            production_preflight(session, next_cfg, next_live, journal_path)
        })?;
    if let Some((next_cfg, next_settlement)) = staged {
        search.replace_job(next.to_mining_job_for_network(
            next_cfg.generation_id,
            &next_cfg.payout_address,
            next_cfg.network,
        ))?;
        *cfg = next_cfg;
        *settlement = next_settlement;
        *live = next;
        Ok(true)
    } else {
        *live = next;
        Ok(false)
    }
}

/// Starts mining the baton a just-journaled direct winner creates while its
/// parent is broadcast. If the parent turns out stale, the next authoritative
/// job replaces this generation and its winners are discarded as stale.
fn begin_successor_generation(
    pending: &PendingSubmission,
    cfg: &mut RuntimeConfig,
    live: &mut LiveJob,
    settlement: &mut SettlementState,
    search: &SearchHandle,
    unindexed: &mut UnindexedSpends,
) -> Result<bool, String> {
    if !pending.is_direct() || !pending.expected_baton_is_current(live) {
        return Ok(false);
    }
    let next = successor_live_job(pending, live, cfg)?;
    let staged =
        prepare_generation_transition(cfg, live, settlement, &next, |next_cfg, next_live| {
            preflight_live_job(next_cfg, next_live, None, next_live.relay_fee_sats_per_kb)
        })?;
    let Some((next_cfg, next_settlement)) = staged else {
        return Ok(false);
    };
    search.replace_job(next.to_mining_job_for_network(
        next_cfg.generation_id,
        &next_cfg.payout_address,
        next_cfg.network,
    ))?;
    unindexed.record(
        &pending.expected_baton_txid,
        pending.expected_baton_vout,
        Instant::now(),
    );
    *cfg = next_cfg;
    *settlement = next_settlement;
    *live = next;
    Ok(true)
}

/// Prepares a safe transition to a different Fulcrum endpoint.
fn prepare_fulcrum_endpoint_change(
    cfg: &RuntimeConfig,
    endpoint: Option<&str>,
) -> Result<Option<(RuntimeConfig, Vec<String>)>, String> {
    let mut next = cfg.clone();
    match endpoint {
        Some(url) => next.set_fulcrum_url(url)?,
        None => next.clear_fulcrum_url(),
    }
    if next.fulcrum_url == cfg.fulcrum_url {
        return Ok(None);
    }
    let sources = SourceCatalog::configured(&next)?;
    let rotation_key = u64::from(std::process::id()).wrapping_add(next.generation_id);
    let endpoints = sources
        .probe_candidates(SourceKind::Fulcrum, 0, AUTO_PROBE_LIMIT, rotation_key)
        .into_iter()
        .map(|entry| entry.endpoint.clone())
        .collect();
    Ok(Some((next, endpoints)))
}

/// Reports whether the refreshed job changes search-relevant material.
fn live_job_changed(current: &LiveJob, next: &LiveJob) -> bool {
    // Tip hash and route metadata are not the resident GPU job. The signed
    // claim depends on the chain only through `age`, so a block that confirms
    // the baton or extends the tip without changing age, target, or baton
    // fields leaves every candidate and every found winner valid.
    current.baton_txid != next.baton_txid
        || current.baton_vout != next.baton_vout
        || current.baton_value_sats != next.baton_value_sats
        || current.age != next.age
        || current.commitment_hex != next.commitment_hex
        || current.target_le_hex != next.target_le_hex
        || current.token_amount != next.token_amount
        || current.reward_raw != next.reward_raw
        || current.relay_fee_sats_per_kb != next.relay_fee_sats_per_kb
}

/// Checks whether a GPU winner belongs to the current live baton. Any change
/// to the signed work bumps the generation; a height-only change does not.
fn winner_matches_live(winner: &VerifiedWinner, generation_id: u64, live: &LiveJob) -> bool {
    winner.generation_id == generation_id
        && winner.baton_txid == live.baton_txid
        && winner.baton_vout == live.baton_vout
}

// Claim a winner without waiting for other GPUs ####
// What: once a GPU queues a host-verified winner, the claim starts at once.
// It no longer waits until every GPU has finished its current batch, and a
// drain acknowledges exactly the winners it took from the queue.
// Why: with several GPUs the claim waited for the slowest GPU's batch (up to
// about 350 ms on wgpu) before it could be broadcast.
// Safe because: a winner is queued only after its own batch ends, so the
// winning work is complete; the shared pause stops every other GPU at its next
// boundary. Counting drained winners, not a counter snapshot, keeps a winner
// that another GPU queues during the claim from being acknowledged unseen: it
// raises the counter above the acknowledged count and triggers its own check.
// Check: `stale_winners` or a winner that is found but never claimed on a rig.
/// Reports whether a pending winner can be reconciled with fresh state.
fn winner_refresh_ready(winner_refresh_pending: bool, session_connected: bool) -> bool {
    winner_refresh_pending && session_connected
}

/// The winner count acknowledged after a drain: exactly the winners taken
/// from the queue.
fn acknowledge_drained(observed: u64, drained: usize) -> u64 {
    observed.saturating_add(drained as u64)
}

/// Checks whether winner recovery needs an immediate job refresh.
fn should_begin_winner_refresh(
    winner_refresh_pending: bool,
    has_pending_winner: bool,
    has_pending_submission: bool,
    observed_winners: u64,
    current_winners: u64,
) -> bool {
    !winner_refresh_pending
        && !has_pending_winner
        && !has_pending_submission
        && current_winners > observed_winners
}

/// Reports whether shutdown may finish without losing a pending winner.
fn shutdown_can_exit(pending_winner: bool, batch_in_flight: bool) -> bool {
    !pending_winner && !batch_in_flight
}

/// Checks whether search can resume without violating recovery gates.
fn search_resume_allowed(
    shutdown: &ShutdownSignal,
    user_paused: bool,
    pending_winners: u64,
) -> bool {
    !shutdown.is_requested() && !user_paused && pending_winners == 0
}

/// Resumes GPU search only when live state and recovery permit it.
fn resume_search_if_safe<F>(
    shutdown: &ShutdownSignal,
    session_connected: bool,
    pending_winners: u64,
    unacknowledged_winner: bool,
    user_paused: &mut bool,
    mut resume_search: F,
) -> Result<(), String>
where
    F: FnMut() -> Result<(), String>,
{
    if shutdown.is_requested() {
        return Err("cannot resume while shutdown is requested".into());
    }
    if !session_connected {
        return Err("cannot resume while authoritative PHOTON state is disconnected".into());
    }
    if pending_winners > 0 {
        return Err("cannot resume while a verified winner is pending handling".into());
    }
    if unacknowledged_winner {
        return Err("cannot resume while a verified winner awaits supervisor refresh".into());
    }

    resume_search()?;
    *user_paused = false;
    Ok(())
}

const THROUGHPUT_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
const THROUGHPUT_CURRENT_WINDOW: Duration = Duration::from_secs(2);
const THROUGHPUT_MIN_HISTORY: Duration = Duration::from_secs(1);
const THROUGHPUT_HISTORY_CAP: usize = 16;

struct ThroughputTracker {
    last_sample: Instant,
    last_progress_at: Instant,
    last_progress_candidates: u64,
    samples: std::collections::VecDeque<(Instant, u64)>,
    current_rate: f64,
    peak_rate: f64,
    was_mining: bool,
    /// When a pause began whose history is still kept. A claim pauses the GPU
    /// for a moment while the next baton loads; that should not read 0.
    paused_since: Option<Instant>,
}

impl ThroughputTracker {
    /// Creates a ThroughputTracker for the live mining runtime.
    fn new(now: Instant, candidates: u64, mining: bool) -> Self {
        let mut samples = std::collections::VecDeque::with_capacity(THROUGHPUT_HISTORY_CAP);
        samples.push_back((now, candidates));
        Self {
            last_sample: now,
            last_progress_at: now,
            last_progress_candidates: candidates,
            samples,
            current_rate: 0.0,
            peak_rate: 0.0,
            was_mining: mining,
            paused_since: None,
        }
    }

    /// Accumulates a batch result into the runtime rate snapshot.
    fn observe(&mut self, stats: &mut SearchStats, now: Instant) {
        let mining = stats.state == MiningState::Mining;
        if !mining {
            if self.was_mining {
                self.paused_since = Some(now);
                self.was_mining = false;
            }
            // Hold the last rate through a short pause such as a claim, and
            // read 0 once the pause lasts the whole current window.
            let short = self.paused_since.is_some_and(|since| {
                now.saturating_duration_since(since) < THROUGHPUT_CURRENT_WINDOW
            });
            if !short {
                self.samples.clear();
                self.samples.push_back((now, stats.candidates));
                self.last_sample = now;
                self.last_progress_at = now;
                self.last_progress_candidates = stats.candidates;
                self.current_rate = 0.0;
                self.paused_since = None;
            }
            stats.current_rate = self.current_rate;
            stats.peak_rate = self.peak_rate;
            return;
        }

        if !self.was_mining && self.paused_since.take().is_some() {
            // Back from a short pause: keep the history, so the rate dips by
            // the time the GPU lost instead of starting again from 0.
            self.was_mining = true;
        }
        if !self.was_mining {
            self.samples.clear();
            self.samples.push_back((now, stats.candidates));
            self.last_sample = now;
            self.last_progress_at = now;
            self.last_progress_candidates = stats.candidates;
            self.current_rate = 0.0;
            self.was_mining = true;
        } else if now.saturating_duration_since(self.last_sample) >= THROUGHPUT_SAMPLE_INTERVAL {
            let made_progress = stats.candidates > self.last_progress_candidates;
            if made_progress {
                self.last_progress_at = now;
                self.last_progress_candidates = stats.candidates;
            }

            if self.samples.len() == THROUGHPUT_HISTORY_CAP {
                self.samples.pop_front();
            }
            self.samples.push_back((now, stats.candidates));

            while self.samples.len() > 2 {
                let Some((sample_time, _)) = self.samples.front() else {
                    break;
                };
                if now.saturating_duration_since(*sample_time) <= THROUGHPUT_CURRENT_WINDOW {
                    break;
                }
                self.samples.pop_front();
            }

            if let Some((sample_time, sample_candidates)) = self.samples.front() {
                let elapsed = now.saturating_duration_since(*sample_time);
                if made_progress && elapsed >= THROUGHPUT_MIN_HISTORY {
                    let completed = stats.candidates.saturating_sub(*sample_candidates);
                    self.current_rate = completed as f64 / elapsed.as_secs_f64();
                    self.peak_rate = self.peak_rate.max(self.current_rate);
                } else if now.saturating_duration_since(self.last_progress_at)
                    >= THROUGHPUT_CURRENT_WINDOW
                {
                    self.current_rate = 0.0;
                }
            }
            self.last_sample = now;
        }

        stats.current_rate = self.current_rate;
        stats.peak_rate = self.peak_rate;
    }
}

#[allow(clippy::too_many_arguments)]
/// Publishes the latest runtime status and measured rates.
fn write_snapshot(
    shared: &Arc<Mutex<RuntimeSnapshot>>,
    state: SupervisorState,
    cfg: &RuntimeConfig,
    live: &LiveJob,
    search: &SearchHandle,
    state_checks: u64,
    refresh_failures: &RefreshFailureTracker,
    job_changes: u64,
    reconnects: u64,
    endpoint_rotations: u64,
    stale_winners: u64,
    verified_winners: u64,
    pending_winners: u64,
    last_error: Option<String>,
    throughput: &mut ThroughputTracker,
    job_source: crate::job_source::JobSourceStatus,
) {
    let mut search_stats = search.snapshot();
    throughput.observe(&mut search_stats, Instant::now());
    let (state, last_error) = present_runtime_status(
        state,
        search_stats.state,
        last_error,
        search_stats.last_error.clone(),
    );
    let mut snapshot = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    snapshot.state = state;
    snapshot.network = cfg.network;
    snapshot.fee_scheme = cfg.fee_policy().scheme;
    snapshot.token_donation = cfg.token_donation();
    snapshot.generation_id = cfg.generation_id;
    snapshot.payout_address.clone_from(&cfg.payout_address);
    snapshot.endpoint.clone_from(&live.url);
    snapshot.height = live.height;
    snapshot.baton_txid.clone_from(&live.baton_txid);
    snapshot.baton_vout = live.baton_vout;
    snapshot.photon_target_le.clone_from(&live.target_le_hex);
    snapshot.state_checks = state_checks;
    snapshot.transient_refresh_failures = refresh_failures.transient_total;
    snapshot.transport_failures = refresh_failures.transport_total;
    snapshot.consecutive_refresh_failures = refresh_failures.consecutive;
    snapshot.source_degraded = refresh_failures.degraded();
    snapshot.job_changes = job_changes;
    snapshot.reconnects = reconnects;
    snapshot.endpoint_rotations = endpoint_rotations;
    snapshot.stale_winners = stale_winners;
    snapshot.verified_winners = verified_winners;
    snapshot.pending_winners = pending_winners;
    snapshot.last_error = last_error;
    snapshot.search = search_stats;
    snapshot.job_source = job_source;
}

fn present_runtime_status(
    supervisor: SupervisorState,
    search_state: MiningState,
    supervisor_error: Option<String>,
    search_error: Option<String>,
) -> (SupervisorState, Option<String>) {
    let state = match (supervisor, search_state) {
        (SupervisorState::Mining, MiningState::Paused) => SupervisorState::Paused,
        (SupervisorState::Mining, MiningState::Stopped) => SupervisorState::Error,
        (supervisor, _) => supervisor,
    };
    (state, supervisor_error.or(search_error))
}

/// Sends a runtime event to the status channel.
fn emit(tx: &SyncSender<RuntimeEvent>, event: RuntimeEvent) {
    match tx.try_send(event) {
        Ok(()) | Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
    }
}

/// Emits a job-change event only when the live job differs.
fn emit_job_change_if_changed(
    tx: &SyncSender<RuntimeEvent>,
    changed: bool,
    generation_id: u64,
    live: &LiveJob,
) {
    if changed {
        emit(
            tx,
            RuntimeEvent::JobRefreshed {
                generation_id,
                height: live.height,
                baton_txid: live.baton_txid.clone(),
                baton_vout: live.baton_vout,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::sync_channel;

    const TEST_PAYOUT: &str = "bitcoincash:zphqsyxwagf5z2mnl66p2e4r6tgvu48pqys3lr2frh";
    static PREFLIGHT_FIXTURE_ID: AtomicU64 = AtomicU64::new(0);

    /// Builds synthetic GPU search statistics for rate-tracking tests.
    fn throughput_stats(candidates: u64, state: MiningState, average_rate: f64) -> SearchStats {
        SearchStats {
            candidates,
            work_candidates: [0; 4],
            batches: 0,
            intensity: 100,
            state,
            elapsed_secs: 0,
            rate: average_rate,
            active_rate: 0.0,
            current_rate: 0.0,
            peak_rate: 0.0,
            winners: 0,
            rejected_winners: 0,
            waiting_for_job: false,
            key_rotations: 0,
            last_error: None,
            gpus: Vec::new(),
        }
    }

    #[test]
    fn search_failure_is_visible_when_the_supervisor_has_no_error() {
        let (state, error) = present_runtime_status(
            SupervisorState::Mining,
            MiningState::Stopped,
            None,
            Some("HIP launch failed".into()),
        );
        assert_eq!(state, SupervisorState::Error);
        assert_eq!(error.as_deref(), Some("HIP launch failed"));
    }

    #[test]
    fn supervisor_error_remains_ahead_of_a_search_error() {
        let (state, error) = present_runtime_status(
            SupervisorState::Reconnecting,
            MiningState::Stopped,
            Some("refresh failed".into()),
            Some("HIP launch failed".into()),
        );
        assert_eq!(state, SupervisorState::Reconnecting);
        assert_eq!(error.as_deref(), Some("refresh failed"));
    }

    #[test]
    fn paused_search_presents_paused_while_the_supervisor_is_mining() {
        let (state, error) =
            present_runtime_status(SupervisorState::Mining, MiningState::Paused, None, None);
        assert_eq!(state, SupervisorState::Paused);
        assert!(error.is_none());
    }

    #[test]
    /// Checks that shared throughput tracks current average peak and resets after a long pause.
    fn shared_throughput_tracks_current_average_peak_and_resets_after_a_long_pause() {
        let start = Instant::now();
        let mut tracker = ThroughputTracker::new(start, 0, true);

        let mut first = throughput_stats(1_000, MiningState::Mining, 900.0);
        tracker.observe(&mut first, start + Duration::from_secs(1));
        assert!((first.current_rate - 1_000.0).abs() < 0.01);
        assert_eq!(first.rate, 900.0);
        assert!((first.peak_rate - 1_000.0).abs() < 0.01);

        let mut faster = throughput_stats(3_000, MiningState::Mining, 1_400.0);
        tracker.observe(&mut faster, start + Duration::from_secs(2));
        assert!((faster.current_rate - 1_500.0).abs() < 0.01);
        assert!((faster.peak_rate - 1_500.0).abs() < 0.01);

        let mut paused = throughput_stats(3_000, MiningState::Paused, 1_200.0);
        tracker.observe(&mut paused, start + Duration::from_millis(2_100));
        assert!((paused.current_rate - 1_500.0).abs() < 0.01);

        tracker.observe(&mut paused, start + Duration::from_millis(4_100));
        assert_eq!(paused.current_rate, 0.0);
        assert!((paused.peak_rate - 1_500.0).abs() < 0.01);

        let mut resumed = throughput_stats(3_000, MiningState::Mining, 1_100.0);
        tracker.observe(&mut resumed, start + Duration::from_secs(5));
        assert_eq!(resumed.current_rate, 0.0);

        resumed.candidates = 4_000;
        tracker.observe(&mut resumed, start + Duration::from_secs(6));
        assert!((resumed.current_rate - 1_000.0).abs() < 0.01);
        assert!((resumed.peak_rate - 1_500.0).abs() < 0.01);
    }

    #[test]
    /// Checks that the short pause while a win is claimed keeps the rate instead of reading 0.
    fn shared_throughput_holds_through_the_short_pause_of_a_claim() {
        let start = Instant::now();
        let mut tracker = ThroughputTracker::new(start, 0, true);
        let mut stats = throughput_stats(0, MiningState::Mining, 0.0);
        for tick in 1..=8_u64 {
            stats.candidates = tick * 250;
            tracker.observe(
                &mut stats,
                start + Duration::from_millis(tick.saturating_mul(250)),
            );
        }
        assert!((stats.current_rate - 1_000.0).abs() < 0.01);

        stats.state = MiningState::Paused;
        tracker.observe(&mut stats, start + Duration::from_millis(2_100));
        assert!((stats.current_rate - 1_000.0).abs() < 0.01);

        stats.state = MiningState::Mining;
        tracker.observe(&mut stats, start + Duration::from_millis(2_150));
        assert!((stats.current_rate - 1_000.0).abs() < 0.01);

        // The window now spans the 150 ms the GPU lost, so the rate dips a
        // little rather than starting again from 0.
        stats.candidates = 2_100;
        tracker.observe(&mut stats, start + Duration::from_millis(2_250));
        assert!(stats.current_rate > 900.0 && stats.current_rate < 1_000.0);
        assert!((stats.peak_rate - 1_000.0).abs() < 0.01);
    }

    #[test]
    /// Checks that shared throughput rejects short batch spikes and holds between batches.
    fn shared_throughput_rejects_short_batch_spikes_and_holds_between_batches() {
        let start = Instant::now();
        let mut tracker = ThroughputTracker::new(start, 0, true);

        let mut stats = throughput_stats(20_000, MiningState::Mining, 0.0);
        tracker.observe(&mut stats, start + Duration::from_millis(250));
        assert_eq!(stats.current_rate, 0.0);
        assert_eq!(stats.peak_rate, 0.0);

        tracker.observe(&mut stats, start + Duration::from_millis(750));
        assert_eq!(stats.current_rate, 0.0);
        assert_eq!(stats.peak_rate, 0.0);

        stats.candidates = 40_000;
        tracker.observe(&mut stats, start + Duration::from_secs(1));
        assert!((stats.current_rate - 40_000.0).abs() < 0.01);
        assert!((stats.peak_rate - 40_000.0).abs() < 0.01);

        tracker.observe(&mut stats, start + Duration::from_millis(1_250));
        assert!((stats.current_rate - 40_000.0).abs() < 0.01);
        assert!((stats.peak_rate - 40_000.0).abs() < 0.01);
    }

    #[test]
    /// Checks that shared throughput history is bounded and real sustained rate updates peak.
    fn shared_throughput_history_is_bounded_and_real_sustained_rate_updates_peak() {
        let start = Instant::now();
        let mut tracker = ThroughputTracker::new(start, 0, true);
        let mut stats = throughput_stats(0, MiningState::Mining, 0.0);

        for tick in 1..=40_u64 {
            stats.candidates = tick * 250;
            tracker.observe(
                &mut stats,
                start + Duration::from_millis(tick.saturating_mul(250)),
            );
            assert!(tracker.samples.len() <= THROUGHPUT_HISTORY_CAP);
        }
        let baseline_peak = stats.peak_rate;
        assert!(baseline_peak >= 1_000.0);

        for tick in 41..=52_u64 {
            stats.candidates = 10_000 + (tick - 40) * 500;
            tracker.observe(
                &mut stats,
                start + Duration::from_millis(tick.saturating_mul(250)),
            );
            assert!(tracker.samples.len() <= THROUGHPUT_HISTORY_CAP);
        }
        assert!(stats.peak_rate > baseline_peak);
        assert!(stats.current_rate > 1_000.0);
    }

    #[test]
    /// Checks that shared throughput reports zero after a real no progress stall.
    fn shared_throughput_reports_zero_after_a_real_no_progress_stall() {
        let start = Instant::now();
        let mut tracker = ThroughputTracker::new(start, 0, true);
        let mut stats = throughput_stats(1_000, MiningState::Mining, 0.0);

        tracker.observe(&mut stats, start + Duration::from_secs(1));
        assert!((stats.current_rate - 1_000.0).abs() < 0.01);

        tracker.observe(&mut stats, start + Duration::from_secs(2));
        assert!((stats.current_rate - 1_000.0).abs() < 0.01);

        tracker.observe(&mut stats, start + Duration::from_secs(3));
        assert_eq!(stats.current_rate, 0.0);
        assert!((stats.peak_rate - 1_000.0).abs() < 0.01);
    }

    /// Creates a fixed Fulcrum PHOTON job for runtime tests.
    fn live_job() -> LiveJob {
        LiveJob {
            url: "wss://one.invalid".into(),
            server_version: serde_json::json!(["Fulcrum", "1.5"]),
            height: 1_000,
            tip_hash: "22".repeat(32),
            baton_txid: "11".repeat(32),
            baton_vout: 0,
            baton_height: 999,
            baton_value_sats: 15_971_500,
            relay_fee_sats_per_kb: 1_000,
            commitment_hex: "00".repeat(101),
            token_amount: 2_099_905_002_035_715,
            age: 1,
            target_le_hex: "ff".repeat(32),
            reward_raw: 4_999_773_813,
        }
    }

    /// Wraps a fixed PHOTON job in a live snapshot for an endpoint.
    fn live_snapshot(url: &str) -> LiveStateSnapshot {
        let mut job = live_job();
        job.url = url.into();
        LiveStateSnapshot {
            tip_hash: "22".repeat(32),
            job,
        }
    }

    #[test]
    /// Checks that unchanged state check emits no job change event.
    fn unchanged_state_check_emits_no_job_change_event() {
        let job = live_job();
        let (event_tx, event_rx) = sync_channel(1);

        emit_job_change_if_changed(&event_tx, false, 7, &job);
        assert!(matches!(event_rx.try_recv(), Err(TryRecvError::Empty)));

        emit_job_change_if_changed(&event_tx, true, 8, &job);
        match event_rx.try_recv().expect("changed state must emit once") {
            RuntimeEvent::JobRefreshed {
                generation_id,
                height,
                baton_txid,
                baton_vout,
            } => {
                assert_eq!(generation_id, 8);
                assert_eq!(height, job.height);
                assert_eq!(baton_txid, job.baton_txid);
                assert_eq!(baton_vout, job.baton_vout);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(matches!(event_rx.try_recv(), Err(TryRecvError::Empty)));
    }

    /// Serializes a test transaction that spends the given outpoint.
    fn transaction_spending(txid: &str, vout: u32) -> String {
        let mut previous = hex::decode(txid).unwrap();
        previous.reverse();
        let mut raw = Vec::new();
        raw.extend_from_slice(&2u32.to_le_bytes());
        raw.push(1);
        raw.extend_from_slice(&previous);
        raw.extend_from_slice(&vout.to_le_bytes());
        raw.push(0);
        raw.extend_from_slice(&u32::MAX.to_le_bytes());
        raw.push(1);
        raw.extend_from_slice(&0u64.to_le_bytes());
        raw.push(0);
        raw.extend_from_slice(&0u32.to_le_bytes());
        hex::encode(raw)
    }

    /// Creates a verified winner tied to a live job generation.
    fn winner(generation_id: u64, job: &LiveJob) -> VerifiedWinner {
        VerifiedWinner {
            generation_id,
            height: job.height,
            baton_txid: job.baton_txid.clone(),
            baton_vout: job.baton_vout,
            job_reward_raw: job.reward_raw,
            nonce: 7,
            digest: [0u8; 32],
            public_key: [0u8; 33],
            signature: [0u8; 64],
            transaction: Vec::new(),
            payout: None,
        }
    }

    /// Creates a signed winner and its self-funded settlement fixture.
    fn signed_winner(
        generation_id: u64,
        job: &LiveJob,
        mining_payout_address: &str,
    ) -> VerifiedWinner {
        let mining_secret = [1u8; 32];
        let mining_public = secp256k1::PublicKey::from_secret_key(
            &secp256k1::SecretKey::from_secret_bytes(mining_secret).unwrap(),
        )
        .serialize();
        let nonce = 7;
        let message = tx::photon_message_sha256(nonce, &job.target_le_hex).unwrap();
        let signature = crate::crypto::bch_schnorr_sign(&mining_secret, &message).unwrap();
        let context = tx::ReferenceJobContext {
            prev_txid: job.baton_txid.clone(),
            prev_vout: job.baton_vout,
            age: job.age,
            target_le_hex: job.target_le_hex.clone(),
            contract_value_sats: job.baton_value_sats,
            relay_fee_sats_per_kb: job.relay_fee_sats_per_kb,
            contract_token_amount: job.token_amount,
            reward_raw: job.reward_raw,
        };
        let transaction = tx::apply_reference_signature(
            &context,
            mining_payout_address,
            &hex::encode(mining_public),
            nonce,
            &hex::encode(signature),
        )
        .unwrap();
        VerifiedWinner {
            generation_id,
            height: job.height,
            baton_txid: job.baton_txid.clone(),
            baton_vout: job.baton_vout,
            job_reward_raw: job.reward_raw,
            nonce,
            digest: crate::search::hash256(&transaction),
            public_key: mining_public,
            signature,
            transaction,
            payout: None,
        }
    }

    /// Prepares a live job, payout identity, and journal path for preflight tests.
    fn preflight_fixture() -> (RuntimeConfig, LiveJob, [u8; 32], [u8; 33], String, PathBuf) {
        let mut cfg = RuntimeConfig::default();
        cfg.set_payout(TEST_PAYOUT.into()).unwrap();
        let job = live_job();
        let reward_secret = [2u8; 32];
        let reward_public = secp256k1::PublicKey::from_secret_key(
            &secp256k1::SecretKey::from_secret_bytes(reward_secret).unwrap(),
        )
        .serialize();
        let mining_payout = reward::p2pkh_cashaddr_from_public_key(&reward_public).unwrap();
        // A random part too: a later test process (the release-profile run
        // in the same CI job) can get the same process id and would find
        // files an earlier one left in the shared temp directory.
        let unique = format!(
            "pickaxe-preflight-{}-{}-{:016x}.json",
            std::process::id(),
            PREFLIGHT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed),
            rand::random::<u64>()
        );
        let journal = std::env::temp_dir().join(unique);
        (
            cfg,
            job,
            reward_secret,
            reward_public,
            mining_payout,
            journal,
        )
    }

    // What: with a launcher's host fee, a winner that pays the host is
    // rebuilt for it, journaled as `direct_host` with its exact bytes and
    // read back; without the host fee, or to an address no recipient has,
    // the same kind of winner is refused.
    // Look here if: `Policy::authorized` or the `direct_host` journal changes.
    #[test]
    fn a_host_win_is_journaled_and_an_unknown_payout_is_refused() {
        use num_bigint::BigUint;
        let network = MiningNetwork::Mainnet;
        let (mut cfg, mut job, _, _, _, journal) = preflight_fixture();
        job.age = 0;
        job.relay_fee_sats_per_kb = 1_000;
        let target: BigUint = (BigUint::from(1u32) << 253u32) * 144u32 / 143u32 * 143u32 / 144u32;
        let mut le = target.to_bytes_le();
        le.resize(32, 0);
        job.target_le_hex = hex::encode(le);
        let host_address =
            crate::tx::p2pkh_hash_to_cashaddr_for_network(&[0x56; 20], network).unwrap();
        let host = crate::donation::host::HostRequest {
            address: host_address.clone(),
            bps: 250,
        }
        .for_network(network)
        .unwrap();
        let deployment = cfg.token.photon_deployment(network);
        let secret = [1u8; 32]; // Synthetic offline signer, never a reward key.
        let public = secp256k1::PublicKey::from_secret_key(
            &secp256k1::SecretKey::from_secret_bytes(secret).unwrap(),
        )
        .serialize();
        let sign_to = |payout: &str, generation_id: u64| {
            let context = tx::ReferenceJobContext {
                prev_txid: job.baton_txid.clone(),
                prev_vout: job.baton_vout,
                age: job.age,
                target_le_hex: job.target_le_hex.clone(),
                contract_value_sats: job.baton_value_sats,
                relay_fee_sats_per_kb: job.relay_fee_sats_per_kb,
                contract_token_amount: job.token_amount,
                reward_raw: job.reward_raw,
            };
            (0..1024)
                .find_map(|nonce| {
                    let message = tx::photon_message_sha256(nonce, &job.target_le_hex).unwrap();
                    let signature = crate::crypto::bch_schnorr_sign(&secret, &message).unwrap();
                    tx::apply_reference_signature_for_deployment(
                        &context,
                        payout,
                        &hex::encode(public),
                        nonce,
                        &hex::encode(signature),
                        deployment,
                    )
                    .ok()
                    .map(|transaction| VerifiedWinner {
                        generation_id,
                        height: job.height,
                        baton_txid: job.baton_txid.clone(),
                        baton_vout: job.baton_vout,
                        job_reward_raw: job.reward_raw,
                        nonce,
                        public_key: public,
                        signature,
                        digest: crate::search::hash256(&transaction),
                        transaction,
                        payout: None,
                    })
                })
                .expect("a winner under the test target")
        };
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let to_host = sign_to(&host_address, cfg.generation_id);
        // Without a host fee the host's address is no recipient.
        assert!(
            prepare_submission_for_network(&to_host, &cfg, &job, &settlement, &journal).is_err()
        );
        cfg.host_fee = Some(host);
        let pending =
            prepare_submission_for_network(&to_host, &cfg, &job, &settlement, &journal).unwrap();
        assert_eq!(pending.mode.as_deref(), Some("direct_host"));
        assert_eq!(pending.host_token_amount, job.reward_raw);
        assert_eq!(pending.miner_token_amount, 0);
        assert_eq!(pending.donation_token_amount, 0);
        assert_eq!(pending.parent_hex, hex::encode(&to_host.transaction));
        assert!(pending.is_direct());
        assert_eq!(PendingSubmission::load(&journal).unwrap().unwrap(), pending);
        // A host journal cannot claim another recipient's amounts.
        let mut wrong = pending.clone();
        wrong.donation_token_amount = wrong.host_token_amount;
        wrong.host_token_amount = 0;
        assert!(wrong.validate().is_err());
        let mut wrong = pending.clone();
        wrong.mode = Some("direct_project".into());
        assert!(wrong.validate().is_err());
        let _ = std::fs::remove_file(&journal);
        // A payout no recipient has is refused, host fee or not.
        let stranger = crate::tx::p2pkh_hash_to_cashaddr_for_network(&[0x99; 20], network).unwrap();
        let unknown = sign_to(&stranger, cfg.generation_id);
        assert!(
            prepare_submission_for_network(&unknown, &cfg, &job, &settlement, &journal).is_err()
        );
        assert!(!journal.exists());
    }

    #[test]
    fn direct_reward_lifecycle_and_recovery() {
        use crate::donation::{Recipient, Scheme};
        use num_bigint::BigUint;
        let mut samples = Vec::new();
        for network in [MiningNetwork::Mainnet, MiningNetwork::Chipnet] {
            let policy = crate::config::MiningToken::Photon.fee_policy(network);
            let ages = if network == MiningNetwork::Mainnet {
                [0, 16, 17, 128, 32767]
            } else {
                [0, 1, 16, 17, 127]
            };
            for age in ages {
                for recipient in Recipient::ALL {
                    if recipient != Recipient::Miner
                        && policy.scheme.work()[recipient as usize - 1] == 0
                    {
                        continue;
                    }
                    let (mut cfg, mut job, _, _, _, journal) = preflight_fixture();
                    cfg.network = network;
                    cfg.payout_address =
                        crate::config::reprefix_p2pkh_payout(TEST_PAYOUT, network).unwrap();
                    job.age = age;
                    job.relay_fee_sats_per_kb = match age {
                        16 => 1_100,
                        17 => 1_200,
                        128 => 1_260,
                        _ => 1_000,
                    };
                    let old_target = (BigUint::from(1u32) << 253) * 144u32 / (age + 143);
                    let target = &old_target * (age + 143) / 144u32;
                    let le32 = |v: &BigUint| {
                        let mut b = v.to_bytes_le();
                        b.resize(32, 0);
                        hex::encode(b)
                    };
                    job.target_le_hex = le32(&target);
                    let deployment = cfg.token.photon_deployment(network);
                    let payout = cfg
                        .token
                        .fee_policy(network)
                        .payouts(network, &cfg.payout_address)
                        .unwrap()[recipient as usize]
                        .clone();
                    let secret = [1u8; 32]; // Synthetic offline signer, never a reward key.
                    let public = secp256k1::PublicKey::from_secret_key(
                        &secp256k1::SecretKey::from_secret_bytes(secret).unwrap(),
                    )
                    .serialize();
                    let sign_winner = |job: &LiveJob, generation_id: u64| {
                        let context = tx::ReferenceJobContext {
                            prev_txid: job.baton_txid.clone(),
                            prev_vout: job.baton_vout,
                            age: job.age,
                            target_le_hex: job.target_le_hex.clone(),
                            contract_value_sats: job.baton_value_sats,
                            relay_fee_sats_per_kb: job.relay_fee_sats_per_kb,
                            contract_token_amount: job.token_amount,
                            reward_raw: job.reward_raw,
                        };
                        let mut last_error = String::new();
                        (0..1024)
                            .find_map(|nonce| {
                                let message =
                                    tx::photon_message_sha256(nonce, &job.target_le_hex).unwrap();
                                let signature =
                                    crate::crypto::bch_schnorr_sign(&secret, &message).unwrap();
                                tx::apply_reference_signature_for_deployment(
                                    &context,
                                    &payout,
                                    &hex::encode(public),
                                    nonce,
                                    &hex::encode(signature),
                                    deployment,
                                )
                                .inspect_err(|error| last_error = error.clone())
                                .ok()
                                .map(|transaction| {
                                    VerifiedWinner {
                                        generation_id,
                                        height: job.height,
                                        baton_txid: job.baton_txid.clone(),
                                        baton_vout: job.baton_vout,
                                        job_reward_raw: job.reward_raw,
                                        nonce,
                                        public_key: public,
                                        signature,
                                        digest: crate::search::hash256(&transaction),
                                        transaction,
                                        payout: None,
                                    }
                                })
                            })
                            .unwrap_or_else(|| {
                                panic!("{network:?} {recipient:?} age={}: {last_error}", job.age)
                            })
                    };
                    let winner = sign_winner(&job, cfg.generation_id);
                    let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
                    production_preflight_local(&cfg, &job, &journal, 1_000).unwrap();
                    // A public GPU pool's winner for a rig's own
                    // payout is claimed only when the hub vouches for it.
                    if recipient == Recipient::Miner {
                        let mut rig_cfg = cfg.clone();
                        rig_cfg.payout_address = crate::config::reprefix_p2pkh_payout(
                            crate::config::DONATION_ADDRESS,
                            network,
                        )
                        .unwrap();
                        let rig_winner = winner.clone();
                        assert!(prepare_submission_for_network(
                            &rig_winner,
                            &rig_cfg,
                            &job,
                            &settlement,
                            &journal
                        )
                        .is_err());
                        let vouched = VerifiedWinner {
                            payout: Some(cfg.payout_address.clone()),
                            ..rig_winner
                        };
                        let pending = prepare_submission_for_network(
                            &vouched,
                            &rig_cfg,
                            &job,
                            &settlement,
                            &journal,
                        )
                        .unwrap();
                        assert_eq!(pending.miner_token_amount, job.reward_raw);
                        let _ = std::fs::remove_file(&journal);
                    }
                    let pending =
                        prepare_submission_for_network(&winner, &cfg, &job, &settlement, &journal)
                            .unwrap();
                    assert!(pending.is_direct());
                    assert_eq!(
                        job.baton_value_sats
                            - pending.resulting_baton_value_sats
                            - reward::TOKEN_OUTPUT_SATS,
                        reward::required_relay_fee_sats(
                            winner.transaction.len(),
                            job.relay_fee_sats_per_kb
                        )
                        .unwrap(),
                    );
                    assert_eq!(pending.parent_hex, pending.settlement_hex);
                    assert_eq!(
                        pending.miner_token_amount,
                        if recipient == Recipient::Miner {
                            job.reward_raw
                        } else {
                            0
                        }
                    );
                    assert_eq!(
                        pending.donation_token_amount,
                        if recipient == Recipient::Miner {
                            0
                        } else {
                            job.reward_raw
                        }
                    );
                    assert_eq!(PendingSubmission::load(&journal).unwrap().unwrap(), pending);
                    assert!(pending
                        .require_network(if network == MiningNetwork::Mainnet {
                            MiningNetwork::Chipnet
                        } else {
                            MiningNetwork::Mainnet
                        })
                        .is_err());
                    // Invalid signatures/digests, stale work and changed beneficiary cannot be journaled.
                    let mut bad = winner.clone();
                    bad.signature[0] ^= 1;
                    assert!(prepare_submission_for_network(
                        &bad,
                        &cfg,
                        &job,
                        &settlement,
                        &journal
                    )
                    .is_err());
                    bad = winner.clone();
                    bad.digest[0] ^= 1;
                    assert!(prepare_submission_for_network(
                        &bad,
                        &cfg,
                        &job,
                        &settlement,
                        &journal
                    )
                    .is_err());
                    bad = winner.clone();
                    bad.generation_id += 1;
                    assert!(prepare_submission_for_network(
                        &bad,
                        &cfg,
                        &job,
                        &settlement,
                        &journal
                    )
                    .is_err());
                    let mut corrupted = pending.clone();
                    corrupted.settlement_hex.push_str("00");
                    assert!(corrupted.validate().is_err());
                    corrupted = pending.clone();
                    corrupted.network = Some(
                        if network == MiningNetwork::Mainnet {
                            "chipnet"
                        } else {
                            "mainnet"
                        }
                        .into(),
                    );
                    assert!(corrupted.validate().is_err());
                    corrupted = pending.clone();
                    corrupted.resulting_baton_value_sats += 1;
                    assert!(corrupted.validate().is_err());
                    corrupted = pending.clone();
                    corrupted.expected_baton_txid = "00".repeat(32);
                    assert!(corrupted.validate().is_err());
                    // Reopening an already-accepted winner keeps its original bytes and recipient.
                    let mut next = job.clone();
                    next.baton_txid = pending.parent_txid.clone();
                    next.baton_value_sats = pending.resulting_baton_value_sats;
                    pending.mark_parent_accepted(&journal).unwrap();
                    resolve_confirmed_submission(&pending, &next, &journal).unwrap();
                    assert!(PendingSubmission::load(&journal).unwrap().is_none());
                    let resolved = ResolvedSubmission::load(&journal).unwrap().unwrap();
                    resolved.validate().unwrap();
                    assert_eq!(resolved.parent_txid, pending.parent_txid);

                    // The successor job built from the signed parent is exactly
                    // what Fulcrum reports once it lists the unconfirmed parent.
                    let successor = successor_live_job(&pending, &job, &cfg).unwrap();
                    assert_eq!(successor.baton_txid, pending.parent_txid);
                    assert_eq!(successor.baton_vout, 0);
                    assert_eq!((successor.baton_height, successor.age), (0, 0));
                    assert_eq!(
                        successor.baton_value_sats,
                        pending.resulting_baton_value_sats
                    );
                    let header = serde_json::json!({
                        "height": job.height,
                        "hex": "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c"
                    });
                    let unspent = serde_json::json!([{
                        "tx_hash": successor.baton_txid,
                        "tx_pos": 0,
                        "height": 0,
                        "value": successor.baton_value_sats,
                        "token_data": {
                            "category": deployment.category_hex,
                            "amount": successor.token_amount.to_string(),
                            "nft": {
                                "capability": "mutable",
                                "commitment": successor.commitment_hex,
                            },
                        },
                    }]);
                    let mut indexed = crate::electrum::live_job_from_fulcrum_values_for_deployment(
                        &job.url,
                        job.server_version.clone(),
                        &header,
                        &unspent,
                        deployment,
                    )
                    .unwrap();
                    // Indexer values do not contain policy; the live session
                    // attaches its cached fee before comparing generations.
                    indexed.relay_fee_sats_per_kb = successor.relay_fee_sats_per_kb;
                    assert!(!live_job_changed(&successor, &indexed));

                    // A winner on the unconfirmed successor passes the job
                    // checks and journals a parent that spends it.
                    preflight_live_job(&cfg, &successor, None, 1_000).unwrap();
                    let mut chained_cfg = cfg.clone();
                    chained_cfg.bump_generation();
                    let chained_settlement =
                        SettlementState::new(chained_cfg.generation_id, &successor).unwrap();
                    let chained_winner = sign_winner(&successor, chained_cfg.generation_id);
                    let chained = prepare_submission_for_network(
                        &chained_winner,
                        &chained_cfg,
                        &successor,
                        &chained_settlement,
                        &journal,
                    )
                    .unwrap();
                    assert!(chained.expected_baton_is_current(&successor));
                    assert!(successor_live_job(&chained, &successor, &chained_cfg).is_ok());

                    // An attempted direct claim whose baton another
                    // transaction spent resolves as conflicted, never stuck.
                    let mut taken = successor.clone();
                    taken.baton_txid = "44".repeat(32);
                    assert!(
                        ResolvedSubmission::from_stale(&chained, &successor, &journal)
                            .unwrap_err()
                            .contains("expected baton is live")
                    );
                    chained.mark_parent_attempted(&journal).unwrap();
                    let conflicted =
                        ResolvedSubmission::from_stale(&chained, &taken, &journal).unwrap();
                    assert_eq!(conflicted.reason, "conflicted");
                    assert!(conflicted.parent_attempted);
                    conflicted.validate().unwrap();
                    let mut legacy = conflicted.clone();
                    legacy.journal_version = SUBMISSION_JOURNAL_VERSION;
                    legacy.version = SUBMISSION_RESOLUTION_VERSION;
                    legacy.network = None;
                    legacy.mode = None;
                    assert!(legacy.validate().is_err());
                    PendingSubmission::remove(&journal).unwrap();
                    samples.push(serde_json::json!({
                        "raw": chained.parent_hex, "network": network.as_str(), "recipient": format!("{recipient:?}"),
                        "payout": payout, "age": successor.age, "old_target_le": &successor.commitment_hex[8..72],
                        "commitment": successor.commitment_hex,
                        "value": successor.baton_value_sats, "amount": successor.token_amount.to_string(),
                        "relay_fee_sats_per_kb": successor.relay_fee_sats_per_kb,
                        "reward": successor.reward_raw.to_string(), "chained": true,
                    }));

                    samples.push(serde_json::json!({
                        "raw": pending.parent_hex, "network": network.as_str(), "recipient": format!("{recipient:?}"),
                        "payout": payout, "age": age, "old_target_le": le32(&old_target),
                        "value": job.baton_value_sats, "amount": job.token_amount.to_string(), "reward": job.reward_raw.to_string(),
                        "relay_fee_sats_per_kb": job.relay_fee_sats_per_kb,
                    }));
                }
            }
        }
        assert!(require_direct_reward_policy(Scheme::RewardSplit([100, 100])).is_err());
        assert!(require_direct_reward_policy(Scheme::Hybrid {
            work: [100, 100],
            reward: [100, 100]
        })
        .is_err());
        if let Ok(path) = std::env::var("PICKAXE_DIRECT_REWARD_PROOF") {
            fs::write(path, serde_json::to_vec(&samples).unwrap()).unwrap();
        }
    }

    // What: while the node is down (`skip_native`), a cadence refresh on
    // Fulcrum asks Fulcrum alone: the configured node, a listener that never
    // accepts, sees no connection, and the refresh returns Fulcrum's job.
    // Look here if: skip_native or the cadence refresh changes.
    #[test]
    fn a_fulcrum_refresh_never_calls_the_node_while_it_is_down() {
        use std::net::TcpListener;
        use tungstenite::Message;
        let node = TcpListener::bind("127.0.0.1:0").unwrap();
        node.set_nonblocking(true).unwrap();
        let mut cfg = RuntimeConfig::default();
        cfg.set_node_url(&format!("http://user:pass@{}", node.local_addr().unwrap()))
            .unwrap();
        let header = "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c";
        let baton = serde_json::json!({
            "tx_hash": "11".repeat(32),
            "tx_pos": 0,
            "height": 9,
            "value": 1000,
            "token_data": {
                "category": crate::protocol::MAINNET_CATEGORY_HEX,
                "amount": "840001",
                "nft": {"capability": "mutable", "commitment": format!("00000000{}", "01".repeat(32))}
            }
        });
        let fulcrum = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}", fulcrum.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = fulcrum.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            for _ in 0..5 {
                let message = ws.read().unwrap();
                let request: serde_json::Value =
                    serde_json::from_str(message.to_text().unwrap().trim()).unwrap();
                let result = match request["method"].as_str().unwrap() {
                    "server.version" => serde_json::json!(["Fulcrum 1.12.0", "1.5"]),
                    "blockchain.scripthash.subscribe" => serde_json::json!(null),
                    "blockchain.headers.subscribe" => {
                        serde_json::json!({"height": 10, "hex": header})
                    }
                    "blockchain.scripthash.listunspent" => serde_json::json!([baton]),
                    other => panic!("unexpected {other}"),
                };
                let reply =
                    serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                ws.send(Message::Text(format!("{reply}\n").into())).unwrap();
            }
        });
        let mut session = ElectrumSession::connect_failover_for_deployment(
            &[url],
            cfg.token.photon_deployment(cfg.network),
        )
        .unwrap();
        let mut sources = SourceCatalog::configured(&cfg).unwrap();
        let mut native = None;
        let refreshed = refresh_photon_job_on_cadence(
            &cfg,
            &mut session,
            &mut sources,
            &mut native,
            Instant::now(),
            true,
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(refreshed.job.height, 10);
        assert!(refreshed.route_warning.is_none());
        assert!(native.is_none());
        assert_eq!(
            node.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "no node call ran"
        );
    }

    #[test]
    /// Checks that claims relay to catalog servers of the same network only.
    fn relay_uses_other_catalog_servers_of_the_mining_network() {
        let mut cfg = RuntimeConfig::default();
        cfg.set_network(MiningNetwork::Chipnet);
        cfg.set_fulcrum_url("wss://custom-chipnet.invalid:50004")
            .unwrap();
        let sources = SourceCatalog::configured(&cfg).unwrap();
        let relay = relay_fulcrum_endpoints(&sources, "wss://custom-chipnet.invalid:50004");
        assert_eq!(
            relay.len(),
            CLAIM_RELAY_ENDPOINTS.min(crate::protocol::CHIPNET_FULCRUM_WSS_BOOTSTRAP.len())
        );
        assert!(relay.iter().all(|endpoint| {
            crate::protocol::CHIPNET_FULCRUM_WSS_BOOTSTRAP.contains(&endpoint.as_str())
        }));
        let active = crate::protocol::CHIPNET_FULCRUM_WSS_BOOTSTRAP[0];
        assert!(!relay_fulcrum_endpoints(&sources, active)
            .iter()
            .any(|endpoint| endpoint == active));
        assert!(ClaimRelay::spawn(Vec::new(), cfg.token.photon_deployment(cfg.network)).is_none());
    }

    #[test]
    /// Checks that only "already have it" broadcast errors count as accepted.
    fn broadcast_known_errors_are_distinguished_from_rejections() {
        for known in [
            "rpc error: {\"code\":1,\"message\":\"txn-already-known\"}",
            "rpc error: the transaction was rejected by network rules.\n\ntxn-already-in-mempool",
            "rpc error: Transaction already in block chain",
        ] {
            assert!(broadcast_reports_known(known), "{known}");
        }
        for rejected in [
            "rpc error: txn-mempool-conflict (code 18)",
            "rpc error: bad-txns-inputs-missingorspent",
            "rpc error: missing-inputs",
            "transport: socket closed",
        ] {
            assert!(!broadcast_reports_known(rejected), "{rejected}");
        }
    }

    #[test]
    /// Checks that only recently spent batons count as indexer lag.
    fn unindexed_spends_mark_recent_own_batons_as_indexer_lag() {
        let start = Instant::now();
        let spent = live_job();
        let mut successor = live_job();
        successor.baton_txid = "33".repeat(32);
        let mut competing = live_job();
        competing.baton_txid = "44".repeat(32);

        let mut unindexed = UnindexedSpends::default();
        assert!(!unindexed.indexer_lags(&spent, start));
        unindexed.record(
            &spent.baton_txid.to_ascii_uppercase(),
            spent.baton_vout,
            start,
        );
        assert!(unindexed.indexer_lags(&spent, start + Duration::from_secs(1)));
        assert!(!unindexed.indexer_lags(&successor, start));
        assert!(!unindexed.indexer_lags(&competing, start));
        let mut other_output = spent.clone();
        other_output.baton_vout = 1;
        assert!(!unindexed.indexer_lags(&other_output, start));
        // A spend the indexer still lists after the grace period is trusted again.
        assert!(!unindexed.indexer_lags(&spent, start + UNINDEXED_SPEND_GRACE));

        for index in 0..UNINDEXED_SPEND_CAP {
            unindexed.record(&format!("{index:064x}"), 0, start);
        }
        assert_eq!(unindexed.spent.len(), UNINDEXED_SPEND_CAP);
        assert!(!unindexed.indexer_lags(&spent, start));
        unindexed.clear();
        assert!(unindexed.spent.is_empty());
    }

    #[test]
    /// Checks that photon work change invalidates generation but route metadata does not.
    fn photon_work_change_invalidates_generation_but_route_metadata_does_not() {
        let current = live_job();
        let mut next = current.clone();
        assert!(!live_job_changed(&current, &next));

        next.url = "http://equivalent-node.invalid".into();
        next.server_version = serde_json::json!(["BCHN", "28.0"]);
        assert!(
            !live_job_changed(&current, &next),
            "verified route metadata must not rebuild identical immutable PHOTON work"
        );

        next = current.clone();
        next.tip_hash = "33".repeat(32);
        assert!(
            !live_job_changed(&current, &next),
            "same-height tip replacement with unchanged baton, height, and target must not replace the GPU job"
        );

        next = current.clone();
        next.height += 1;
        next.age += 1;
        assert!(live_job_changed(&current, &next));

        // A block that confirms an unconfirmed baton, or extends the tip
        // without changing age, leaves the signed work unchanged.
        let mut unconfirmed = current.clone();
        unconfirmed.baton_height = 0;
        unconfirmed.age = 0;
        let mut confirmed = unconfirmed.clone();
        confirmed.height += 1;
        confirmed.baton_height = confirmed.height;
        assert!(
            !live_job_changed(&unconfirmed, &confirmed),
            "confirming the baton without changing age must keep the GPU job"
        );

        let mut baton = current.clone();
        baton.baton_txid = "22".repeat(32);
        assert!(live_job_changed(&current, &baton));
    }

    #[test]
    /// Checks that same height tip reorg does not publish a new generation.
    fn same_height_tip_reorg_does_not_publish_a_new_generation() {
        let (cfg, current, _secret, _public, _mining_payout, _journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &current).unwrap();
        let mut reorged = current.clone();
        reorged.tip_hash = "33".repeat(32);
        let mut preflight_calls = 0;

        let staged = prepare_generation_transition(
            &cfg,
            &current,
            &settlement,
            &reorged,
            |_next_cfg, _next_live| {
                preflight_calls += 1;
                Ok(())
            },
        )
        .unwrap();

        assert!(staged.is_none());
        assert_eq!(preflight_calls, 0);
        assert_eq!(cfg.generation_id, settlement.generation_id);
    }

    #[test]
    /// Checks that native boundary route requires current typed proof.
    fn native_boundary_route_requires_current_typed_proof() {
        let endpoint = "http://node.invalid";
        let mut cfg = RuntimeConfig::default();
        cfg.set_node_url(endpoint).unwrap();
        let mut sources = SourceCatalog::configured(&cfg).unwrap();
        let canonical = live_snapshot("wss://fulcrum.invalid");
        let native = live_snapshot(endpoint);
        record_canonical_fulcrum_probe(&mut sources, &canonical, 1_000, 50).unwrap();

        let (accepted, error) = record_native_photon_probe(
            &mut sources,
            endpoint,
            &canonical,
            Ok(native.clone()),
            1_000,
            2,
        );
        assert!(error.is_none());
        assert!(accepted.is_some());
        let selected =
            select_boundary_photon_job(&cfg, &sources, accepted.as_ref(), &canonical, 1_000);
        assert_eq!(selected.url, endpoint);
        assert!(
            !live_job_changed(&canonical.job, &selected),
            "same-tip equivalent Fulcrum -> native routing must not rebuild GPU work"
        );

        let expired = 1_000 + DEFAULT_CAPABILITY_TTL_MS + 1;
        let fallback =
            select_boundary_photon_job(&cfg, &sources, Some(&native), &canonical, expired);
        assert_eq!(fallback.url, canonical.job.url);
        assert!(
            !live_job_changed(&native.job, &fallback),
            "same-tip equivalent native -> Fulcrum fallback must not rebuild GPU work"
        );
    }

    #[test]
    /// Checks that native boundary route uses redacted endpoint identity.
    fn native_boundary_route_uses_redacted_endpoint_identity() {
        let endpoint = "http://u:p@node.invalid";
        let endpoint_identity = "http://***@node.invalid";
        let mut cfg = RuntimeConfig::default();
        cfg.set_node_url(endpoint).unwrap();
        let mut sources = SourceCatalog::configured(&cfg).unwrap();
        let canonical = live_snapshot("wss://fulcrum.invalid");
        let native = live_snapshot(endpoint_identity);
        record_canonical_fulcrum_probe(&mut sources, &canonical, 1_000, 50).unwrap();

        let (accepted, error) = record_native_photon_probe(
            &mut sources,
            endpoint,
            &canonical,
            Ok(native.clone()),
            1_000,
            2,
        );
        assert!(error.is_none());
        assert!(accepted.is_some());
        assert!(sources.supports_at(
            SourceKind::NativeNode,
            endpoint_identity,
            SourceCapability::PhotonState,
            1_000
        ));

        let selected = select_boundary_photon_job(&cfg, &sources, Some(&native), &canonical, 1_000);
        assert_eq!(selected.url, endpoint_identity);
    }

    #[test]
    /// Checks that healthy node is preferred even when fulcrum is faster.
    fn healthy_node_is_preferred_even_when_fulcrum_is_faster() {
        let endpoint = "http://node.invalid";
        let mut cfg = RuntimeConfig::default();
        cfg.set_node_url(endpoint).unwrap();
        let mut sources = SourceCatalog::configured(&cfg).unwrap();
        let canonical = live_snapshot("wss://fulcrum.invalid");
        let native = live_snapshot(endpoint);
        record_canonical_fulcrum_probe(&mut sources, &canonical, 1_000, 4).unwrap();
        let (accepted, error) = record_native_photon_probe(
            &mut sources,
            endpoint,
            &canonical,
            Ok(native.clone()),
            1_000,
            80,
        );
        assert!(error.is_none());
        assert!(accepted.is_some());

        let selected = select_boundary_photon_job(&cfg, &sources, Some(&native), &canonical, 1_000);
        assert_eq!(selected.url, endpoint);

        sources
            .record_failure(SourceKind::NativeNode, endpoint, 1_000)
            .unwrap();
        let fallback = select_boundary_photon_job(&cfg, &sources, None, &canonical, 1_000);
        assert_eq!(fallback.url, canonical.job.url);
    }

    #[test]
    /// Checks that chain healthy node without photon proof stays off the photon route.
    fn chain_healthy_node_without_photon_proof_stays_off_the_photon_route() {
        let endpoint = "http://node.invalid";
        let mut cfg = RuntimeConfig::default();
        cfg.set_node_url(endpoint).unwrap();
        let mut sources = SourceCatalog::configured(&cfg).unwrap();
        let canonical = live_snapshot("wss://fulcrum.invalid");
        record_canonical_fulcrum_probe(&mut sources, &canonical, 1_000, 4).unwrap();
        sources
            .record_success(SourceKind::NativeNode, endpoint, 1_000, 5)
            .unwrap();

        let router = sources.router();
        let selected = router.select_photon_route(1_000).unwrap();
        assert_eq!(selected.kind, SourceKind::Fulcrum);
        assert_eq!(selected.endpoint, "wss://fulcrum.invalid");
    }

    #[test]
    fn node_failover_skips_a_cooling_endpoint() {
        let mut cfg = RuntimeConfig::default();
        cfg.set_node_url("http://node1.invalid, http://node2.invalid")
            .unwrap();
        let mut sources = SourceCatalog::configured(&cfg).unwrap();
        assert_eq!(eligible_native_endpoints(&cfg, &sources, 1_000).len(), 2);
        sources
            .record_failure(SourceKind::NativeNode, "http://node1.invalid", 1_000)
            .unwrap();
        assert_eq!(
            eligible_native_endpoints(&cfg, &sources, 1_000),
            ["http://node2.invalid"]
        );
    }

    #[test]
    /// Checks that stabler healthy node beats a slower node and fulcrum.
    fn stabler_healthy_node_beats_a_slower_node_and_fulcrum() {
        let slow = "http://node-slow.invalid";
        let fast = "http://node-fast.invalid";
        let mut cfg = RuntimeConfig::default();
        cfg.set_node_url(slow).unwrap();
        let mut sources = SourceCatalog::configured(&cfg).unwrap();
        sources
            .add_user(SourceKind::NativeNode, fast, "fast node")
            .unwrap();
        let canonical = live_snapshot("wss://fulcrum.invalid");
        record_canonical_fulcrum_probe(&mut sources, &canonical, 1_000, 4).unwrap();
        let slow_native = live_snapshot(slow);
        let fast_native = live_snapshot(fast);
        let (slow_accepted, slow_error) =
            record_native_photon_probe(&mut sources, slow, &canonical, Ok(slow_native), 1_000, 80);
        let (fast_accepted, fast_error) =
            record_native_photon_probe(&mut sources, fast, &canonical, Ok(fast_native), 1_000, 10);
        assert!(slow_error.is_none() && slow_accepted.is_some());
        assert!(fast_error.is_none() && fast_accepted.is_some());

        let router = sources.router();
        let selected = router.select_photon_route(1_000).unwrap();
        assert_eq!(selected.kind, SourceKind::NativeNode);
        assert_eq!(selected.endpoint, fast);
    }

    #[test]
    /// Checks that native outage continuity is bounded by equivalence proof.
    fn native_outage_continuity_is_bounded_by_equivalence_proof() {
        let endpoint = "http://node.invalid";
        let mut cfg = RuntimeConfig::default();
        cfg.set_node_url(endpoint).unwrap();
        let mut sources = SourceCatalog::configured(&cfg).unwrap();
        let canonical = live_snapshot("wss://fulcrum.invalid");
        let native = live_snapshot(endpoint);
        record_canonical_fulcrum_probe(&mut sources, &canonical, 1_000, 50).unwrap();
        let (accepted, error) = record_native_photon_probe(
            &mut sources,
            endpoint,
            &canonical,
            Ok(native.clone()),
            1_000,
            2,
        );
        assert!(error.is_none());
        assert!(accepted.is_some());

        let before_expiry = 1_000 + DEFAULT_CAPABILITY_TTL_MS - 1;
        let continued = refresh_native_with_current_proof(
            &mut sources,
            endpoint,
            Ok(native.clone()),
            before_expiry,
            3,
        )
        .unwrap();
        assert_eq!(continued.job, native.job);
        assert!(!sources.supports_at(
            SourceKind::NativeNode,
            endpoint,
            SourceCapability::PhotonState,
            1_000 + DEFAULT_CAPABILITY_TTL_MS + 1
        ));

        let expired = refresh_native_with_current_proof(
            &mut sources,
            endpoint,
            Ok(native.clone()),
            1_000 + DEFAULT_CAPABILITY_TTL_MS + 1,
            3,
        )
        .unwrap_err();
        assert!(expired.contains("current canonical equivalence proof"));

        let proof =
            NativePhotonEquivalenceProof::from_verified_snapshot(endpoint, &native).unwrap();
        sources
            .verify_native_photon_capability(&proof, 2_000, DEFAULT_CAPABILITY_TTL_MS)
            .unwrap();
        let failure = refresh_native_with_current_proof(
            &mut sources,
            endpoint,
            Err("node disconnected".into()),
            2_001,
            4,
        )
        .unwrap_err();
        assert!(failure.contains("node disconnected"));
        assert!(!sources.supports_at(
            SourceKind::NativeNode,
            endpoint,
            SourceCapability::PhotonState,
            2_001
        ));
    }

    #[test]
    /// Checks that native outage continuity rejects unproven state change inside lease.
    fn native_outage_continuity_rejects_unproven_state_change_inside_lease() {
        let endpoint = "http://node.invalid";
        let mut cfg = RuntimeConfig::default();
        cfg.set_node_url(endpoint).unwrap();
        let mut sources = SourceCatalog::configured(&cfg).unwrap();
        let canonical = live_snapshot("wss://fulcrum.invalid");
        let native = live_snapshot(endpoint);
        record_canonical_fulcrum_probe(&mut sources, &canonical, 1_000, 50).unwrap();
        let (accepted, error) = record_native_photon_probe(
            &mut sources,
            endpoint,
            &canonical,
            Ok(native.clone()),
            1_000,
            2,
        );
        assert!(error.is_none());
        assert!(accepted.is_some());

        let mut advanced_tip = native.clone();
        advanced_tip.tip_hash = "55".repeat(32);
        let error =
            refresh_native_with_current_proof(&mut sources, endpoint, Ok(advanced_tip), 1_001, 2)
                .unwrap_err();
        assert!(error.contains("tip changed outside canonical proof"));
        assert!(!sources.supports_at(
            SourceKind::NativeNode,
            endpoint,
            SourceCapability::PhotonState,
            1_001
        ));

        let (accepted, error) = record_native_photon_probe(
            &mut sources,
            endpoint,
            &canonical,
            Ok(native.clone()),
            2_000,
            2,
        );
        assert!(error.is_none());
        assert!(accepted.is_some());

        let mut advanced_baton = native;
        advanced_baton.job.baton_txid = "66".repeat(32);
        let error =
            refresh_native_with_current_proof(&mut sources, endpoint, Ok(advanced_baton), 2_001, 2)
                .unwrap_err();
        assert!(error.contains("work changed outside canonical proof"));
        assert!(!sources.supports_at(
            SourceKind::NativeNode,
            endpoint,
            SourceCapability::PhotonState,
            2_001
        ));
    }

    #[test]
    /// Checks that route only refresh skips generation transition and preflight.
    fn route_only_refresh_skips_generation_transition_and_preflight() {
        let (cfg, job, _secret, _public, _mining_payout, _journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let mut routed = job.clone();
        routed.url = "http://equivalent-node.invalid".into();
        routed.server_version = serde_json::json!(["BCHN", "28.0"]);
        let mut preflight_calls = 0;

        let staged = prepare_generation_transition(
            &cfg,
            &job,
            &settlement,
            &routed,
            |_next_cfg, _next_live| {
                preflight_calls += 1;
                Ok(())
            },
        )
        .unwrap();

        assert!(staged.is_none());
        assert_eq!(preflight_calls, 0);
        assert_eq!(cfg.generation_id, settlement.generation_id);
    }

    #[test]
    /// Checks that divergent native boundary probe revokes and falls back to canonical.
    fn divergent_native_boundary_probe_revokes_and_falls_back_to_canonical() {
        let endpoint = "http://node.invalid";
        let mut cfg = RuntimeConfig::default();
        cfg.set_node_url(endpoint).unwrap();
        let mut sources = SourceCatalog::configured(&cfg).unwrap();
        let canonical = live_snapshot("wss://fulcrum.invalid");
        let native = live_snapshot(endpoint);
        record_canonical_fulcrum_probe(&mut sources, &canonical, 1_000, 50).unwrap();

        let (accepted, error) =
            record_native_photon_probe(&mut sources, endpoint, &canonical, Ok(native), 1_000, 2);
        assert!(error.is_none());
        assert!(accepted.is_some());
        assert!(sources.supports_at(
            SourceKind::NativeNode,
            endpoint,
            SourceCapability::PhotonState,
            1_000
        ));

        let mut divergent = live_snapshot(endpoint);
        divergent.job.baton_txid = "33".repeat(32);
        let (accepted, error) =
            record_native_photon_probe(&mut sources, endpoint, &canonical, Ok(divergent), 1_001, 3);
        assert!(accepted.is_none());
        assert!(error
            .as_deref()
            .is_some_and(|message| message.contains("state mismatch for baton_txid")));
        assert!(!sources.supports_at(
            SourceKind::NativeNode,
            endpoint,
            SourceCapability::PhotonState,
            1_001
        ));
        assert_eq!(
            select_boundary_photon_job(&cfg, &sources, None, &canonical, 1_001).url,
            canonical.job.url
        );
    }

    #[test]
    /// Checks that refreshed state rejects old generation height or baton winner.
    fn refreshed_state_rejects_old_generation_height_or_baton_winner() {
        let job = live_job();
        let current = winner(4, &job);
        assert!(winner_matches_live(&current, 4, &job));

        let old_generation = winner(3, &job);
        assert!(!winner_matches_live(&old_generation, 4, &job));

        // Height alone does not change the signed claim; a work change bumps
        // the generation and is rejected above.
        let mut next_height = job.clone();
        next_height.height += 1;
        assert!(winner_matches_live(&current, 4, &next_height));

        let mut next_baton = job;
        next_baton.baton_vout = 1;
        assert!(!winner_matches_live(&current, 4, &next_baton));
    }

    #[test]
    /// Checks that stale or wrong generation winner is not prepared for broadcast.
    fn stale_or_wrong_generation_winner_is_not_prepared_for_broadcast() {
        let (cfg, job, reward_secret, reward_public, _mining_payout, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let wrong_generation = winner(cfg.generation_id.saturating_add(9), &job);
        let error = prepare_pending_submission(
            &wrong_generation,
            &cfg,
            &job,
            &reward_secret,
            &reward_public,
            &settlement,
            &journal,
        )
        .expect_err("wrong generation must not be journaled");
        assert!(error.contains("stale"), "{error}");
        assert!(!journal.exists());

        let mut drifted = job.clone();
        drifted.baton_txid = "ab".repeat(32);
        let current = winner(cfg.generation_id, &job);
        let error = prepare_pending_submission(
            &current,
            &cfg,
            &drifted,
            &reward_secret,
            &reward_public,
            &settlement,
            &journal,
        )
        .expect_err("drifted baton must not be journaled");
        assert!(error.contains("stale"), "{error}");
        assert!(!journal.exists());
        assert_eq!(
            submission_decision(false, false, false),
            SubmissionDecision::StaleUnbroadcast
        );
    }

    #[test]
    /// Checks that runtime rebuilds verified parent from exact live state before journaling.
    fn runtime_rebuilds_verified_parent_from_exact_live_state_before_journaling() {
        let job = live_job();
        let mining_secret = [1u8; 32];
        let mining_public = secp256k1::PublicKey::from_secret_key(
            &secp256k1::SecretKey::from_secret_bytes(mining_secret).unwrap(),
        )
        .serialize();
        let reward_secret = [2u8; 32];
        let reward_public = secp256k1::PublicKey::from_secret_key(
            &secp256k1::SecretKey::from_secret_bytes(reward_secret).unwrap(),
        )
        .serialize();
        let payout = reward::p2pkh_cashaddr_from_public_key(&reward_public).unwrap();
        let nonce = 7;
        let message = tx::photon_message_sha256(nonce, &job.target_le_hex).unwrap();
        let signature = crate::crypto::bch_schnorr_sign(&mining_secret, &message).unwrap();
        let context = tx::ReferenceJobContext {
            prev_txid: job.baton_txid.clone(),
            prev_vout: job.baton_vout,
            age: job.age,
            target_le_hex: job.target_le_hex.clone(),
            contract_value_sats: job.baton_value_sats,
            relay_fee_sats_per_kb: job.relay_fee_sats_per_kb,
            contract_token_amount: job.token_amount,
            reward_raw: job.reward_raw,
        };
        let transaction = tx::apply_reference_signature(
            &context,
            &payout,
            &hex::encode(mining_public),
            nonce,
            &hex::encode(signature),
        )
        .unwrap();
        let winner = VerifiedWinner {
            generation_id: 4,
            height: job.height,
            baton_txid: job.baton_txid.clone(),
            baton_vout: job.baton_vout,
            job_reward_raw: job.reward_raw,
            nonce,
            digest: crate::search::hash256(&transaction),
            public_key: mining_public,
            signature,
            transaction,
            payout: None,
        };

        validate_verified_parent(&winner, &job, &reward_public).unwrap();

        let mut varied = winner.clone();
        tx::set_payout_value_sats(&mut varied.transaction, 707).unwrap();
        varied.digest = crate::search::hash256(&varied.transaction);
        assert!(validate_verified_parent(&varied, &job, &reward_public).is_err());

        let mut wrong_parent = winner.clone();
        wrong_parent.transaction[10] ^= 1;
        assert!(validate_verified_parent(&wrong_parent, &job, &reward_public).is_err());

        let mut wrong_live = job;
        wrong_live.reward_raw += 1;
        assert!(validate_verified_parent(&winner, &wrong_live, &reward_public).is_err());
    }

    #[test]
    /// Checks that verified winner is journaled from prevalidated state before network retry.
    fn verified_winner_is_journaled_from_prevalidated_state_before_network_retry() {
        let (cfg, job, reward_secret, reward_public, reward_payout, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let mining_secret = [1u8; 32];
        let mining_public = secp256k1::PublicKey::from_secret_key(
            &secp256k1::SecretKey::from_secret_bytes(mining_secret).unwrap(),
        )
        .serialize();
        let nonce = 7;
        let message = tx::photon_message_sha256(nonce, &job.target_le_hex).unwrap();
        let signature = crate::crypto::bch_schnorr_sign(&mining_secret, &message).unwrap();
        let context = tx::ReferenceJobContext {
            prev_txid: job.baton_txid.clone(),
            prev_vout: job.baton_vout,
            age: job.age,
            target_le_hex: job.target_le_hex.clone(),
            contract_value_sats: job.baton_value_sats,
            relay_fee_sats_per_kb: job.relay_fee_sats_per_kb,
            contract_token_amount: job.token_amount,
            reward_raw: job.reward_raw,
        };
        let transaction = tx::apply_reference_signature(
            &context,
            &reward_payout,
            &hex::encode(mining_public),
            nonce,
            &hex::encode(signature),
        )
        .unwrap();
        let winner = VerifiedWinner {
            generation_id: cfg.generation_id,
            height: job.height,
            baton_txid: job.baton_txid.clone(),
            baton_vout: job.baton_vout,
            job_reward_raw: job.reward_raw,
            nonce,
            digest: crate::search::hash256(&transaction),
            public_key: mining_public,
            signature,
            transaction,
            payout: None,
        };

        let first = prepare_pending_submission(
            &winner,
            &cfg,
            &job,
            &reward_secret,
            &reward_public,
            &settlement,
            &journal,
        )
        .unwrap();
        assert!(journal.exists());
        assert_eq!(
            PendingSubmission::load(&journal).unwrap(),
            Some(first.clone())
        );
        assert_eq!(first.generation_id, cfg.generation_id);
        assert_eq!(first.resulting_baton_txid, first.settlement_txid);
        assert_eq!(first.resulting_baton_vout, 0);
        assert_eq!(
            first.miner_token_amount + first.donation_token_amount,
            job.reward_raw
        );

        let duplicate = prepare_pending_submission(
            &winner,
            &cfg,
            &job,
            &reward_secret,
            &reward_public,
            &settlement,
            &journal,
        )
        .unwrap();
        assert_eq!(duplicate, first);

        let mut wrong_split = first;
        wrong_split.donation_token_amount += 1;
        assert!(wrong_split.validate().is_err());

        PendingSubmission::remove(&journal).unwrap();
    }

    #[test]
    fn t2_parent_settlement_uses_reduced_reward_and_current_job() {
        let (mut cfg, job, reward_secret, reward_public, mining_payout, journal) =
            preflight_fixture();
        cfg.set_payout("zqqpfwsvht3uaf4y5sm53me90edmtx8cmyd0xx3fv3".into())
            .unwrap();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let search_key = [1u8; 32];
        let search_public = secp256k1::PublicKey::from_secret_key(
            &secp256k1::SecretKey::from_secret_bytes(search_key).unwrap(),
        )
        .serialize();
        let actual_reward = job.reward_raw - 31;
        let mut found = None;
        for nonce in 0..1000 {
            let message = tx::photon_message_sha256(nonce, &job.target_le_hex).unwrap();
            let signature = crate::crypto::bch_schnorr_sign(&search_key, &message).unwrap();
            let context = tx::ReferenceJobContext {
                prev_txid: job.baton_txid.clone(),
                prev_vout: job.baton_vout,
                age: job.age,
                target_le_hex: job.target_le_hex.clone(),
                contract_value_sats: job.baton_value_sats,
                relay_fee_sats_per_kb: job.relay_fee_sats_per_kb,
                contract_token_amount: job.token_amount,
                reward_raw: actual_reward,
            };
            if let Ok(transaction) = tx::apply_reference_signature(
                &context,
                &mining_payout,
                &hex::encode(search_public),
                nonce,
                &hex::encode(signature),
            ) {
                found = Some(VerifiedWinner {
                    generation_id: cfg.generation_id,
                    height: job.height,
                    baton_txid: job.baton_txid.clone(),
                    baton_vout: job.baton_vout,
                    job_reward_raw: job.reward_raw,
                    nonce,
                    digest: crate::search::hash256(&transaction),
                    public_key: search_public,
                    signature,
                    transaction,
                    payout: None,
                });
                break;
            }
        }
        let winner = found.expect("easy PHOTON target should admit a T2 transaction");
        let pending = prepare_pending_submission(
            &winner,
            &cfg,
            &job,
            &reward_secret,
            &reward_public,
            &settlement,
            &journal,
        )
        .unwrap();
        assert_eq!(
            pending.miner_token_amount + pending.donation_token_amount,
            actual_reward
        );
        let mut stale_job = job.clone();
        stale_job.reward_raw += 1;
        assert!(validate_verified_parent(&winner, &stale_job, &reward_public).is_err());
        PendingSubmission::remove(&journal).unwrap();
    }

    #[test]
    /// Checks that shutdown waits for inflight or unpersisted winner.
    fn shutdown_waits_for_inflight_or_unpersisted_winner() {
        assert!(shutdown_can_exit(false, false));
        assert!(!shutdown_can_exit(true, false));
        assert!(!shutdown_can_exit(false, true));
        assert!(!shutdown_can_exit(true, true));
    }

    #[test]
    /// Checks that shutdown signal pauses search immediately and blocks resume.
    fn shutdown_signal_pauses_search_immediately_and_blocks_resume() {
        let paused = Arc::new(AtomicBool::new(false));
        let shutdown = ShutdownSignal::new(SearchPauseHandle::from_shared(Arc::clone(&paused)));
        assert!(search_resume_allowed(&shutdown, false, 0));
        shutdown.request();
        assert!(shutdown.is_requested());
        assert!(paused.load(Ordering::SeqCst));
        assert!(!search_resume_allowed(&shutdown, false, 0));
    }

    #[test]
    /// Checks that rejected manual resume preserves user pause intent.
    fn rejected_manual_resume_preserves_user_pause_intent() {
        let paused = Arc::new(AtomicBool::new(false));
        let shutdown = ShutdownSignal::new(SearchPauseHandle::from_shared(paused));
        let mut user_paused = true;
        let mut resume_calls = 0;

        let disconnected =
            resume_search_if_safe(&shutdown, false, 0, false, &mut user_paused, || {
                resume_calls += 1;
                Ok(())
            })
            .unwrap_err();
        assert!(disconnected.contains("disconnected"));
        assert!(user_paused);
        assert_eq!(resume_calls, 0);

        let pending = resume_search_if_safe(&shutdown, true, 1, false, &mut user_paused, || {
            resume_calls += 1;
            Ok(())
        })
        .unwrap_err();
        assert!(pending.contains("winner"));
        assert!(user_paused);
        assert_eq!(resume_calls, 0);

        let queued = resume_search_if_safe(&shutdown, true, 0, true, &mut user_paused, || {
            resume_calls += 1;
            Ok(())
        })
        .unwrap_err();
        assert!(queued.contains("supervisor refresh"));
        assert!(user_paused);
        assert_eq!(resume_calls, 0);

        let worker_error =
            resume_search_if_safe(&shutdown, true, 0, false, &mut user_paused, || {
                resume_calls += 1;
                Err("resume worker failure".into())
            })
            .unwrap_err();
        assert_eq!(worker_error, "resume worker failure");
        assert!(user_paused);
        assert_eq!(resume_calls, 1);

        resume_search_if_safe(&shutdown, true, 0, false, &mut user_paused, || {
            resume_calls += 1;
            Ok(())
        })
        .unwrap();
        assert!(!user_paused);
        assert_eq!(resume_calls, 2);
    }

    #[test]
    /// Checks that the live PHOTON state is read every 2 s without notices,
    /// and only as a safety read with them.
    fn photon_state_recheck_is_two_seconds() {
        assert_eq!(PHOTON_STATE_RECHECK, Duration::from_secs(2));
        assert_eq!(ACCEPTED_BATON_RECHECK, PHOTON_STATE_RECHECK);
        assert_eq!(photon_refresh_interval(None), PHOTON_STATE_RECHECK);
        assert_eq!(PHOTON_WATCHED_RECHECK, Duration::from_secs(30));
        assert!(NOTICE_CHECK < PHOTON_STATE_RECHECK);
    }

    #[test]
    /// Checks that photon state recheck deadline does not add request latency.
    fn photon_state_recheck_deadline_does_not_add_request_latency() {
        let start = Instant::now();
        let first_deadline = start + PHOTON_STATE_RECHECK;

        let request_finished = first_deadline + Duration::from_millis(220);
        let second_deadline =
            next_periodic_deadline(first_deadline, request_finished, PHOTON_STATE_RECHECK);
        assert_eq!(second_deadline, start + PHOTON_STATE_RECHECK * 2);

        // A request slower than the period skips the missed check.
        let slow_request_finished =
            second_deadline + PHOTON_STATE_RECHECK + Duration::from_millis(120);
        let next_future_deadline =
            next_periodic_deadline(second_deadline, slow_request_finished, PHOTON_STATE_RECHECK);
        assert_eq!(next_future_deadline, start + PHOTON_STATE_RECHECK * 4);
    }

    #[test]
    /// Checks that transient refresh failures use hysteresis and recover.
    fn transient_refresh_failures_use_hysteresis_and_recover() {
        let mut failures = RefreshFailureTracker::default();
        assert_eq!(
            failures.failure(RefreshFailureKind::Transient),
            RefreshFailureAction::RetainGeneration
        );
        assert_eq!(failures.consecutive, 1);
        assert!(failures.degraded());
        assert_eq!(
            failures.failure(RefreshFailureKind::Transient),
            RefreshFailureAction::RetainGeneration
        );
        assert_eq!(failures.consecutive, 2);
        assert_eq!(
            failures.failure(RefreshFailureKind::Transient),
            RefreshFailureAction::ReconnectCurrent
        );
        assert_eq!(failures.consecutive, REFRESH_RECONNECT_THRESHOLD);
        assert_eq!(failures.transient_total, 3);
        assert!(failures.same_source_timeout_reconnect_pending);

        failures.reconnect_success(false);
        assert_eq!(failures.consecutive, 0);
        assert!(failures.same_source_timeout_reconnect_pending);
        assert_eq!(
            failures.failure(RefreshFailureKind::Transient),
            RefreshFailureAction::RetainGeneration
        );
        assert_eq!(
            failures.failure(RefreshFailureKind::Transient),
            RefreshFailureAction::RetainGeneration
        );
        assert_eq!(
            failures.failure(RefreshFailureKind::Transient),
            RefreshFailureAction::RotateSource
        );
        assert_eq!(failures.transient_total, 6);

        failures.reconnect_success(true);
        assert!(!failures.same_source_timeout_reconnect_pending);
        failures.refresh_success();
        assert_eq!(failures.consecutive, 0);
        assert_eq!(failures.transient_total, 6);
        assert!(!failures.degraded());
    }

    #[test]
    /// Checks that stable refresh after same source reconnect clears rotation escalation.
    fn stable_refresh_after_same_source_reconnect_clears_rotation_escalation() {
        let mut failures = RefreshFailureTracker::default();
        for _ in 0..REFRESH_RECONNECT_THRESHOLD - 1 {
            assert_eq!(
                failures.failure(RefreshFailureKind::Transient),
                RefreshFailureAction::RetainGeneration
            );
        }
        assert_eq!(
            failures.failure(RefreshFailureKind::Transient),
            RefreshFailureAction::ReconnectCurrent
        );
        failures.reconnect_success(false);
        assert!(failures.same_source_timeout_reconnect_pending);

        failures.refresh_success();
        assert!(!failures.same_source_timeout_reconnect_pending);
        for _ in 0..REFRESH_RECONNECT_THRESHOLD - 1 {
            assert_eq!(
                failures.failure(RefreshFailureKind::Transient),
                RefreshFailureAction::RetainGeneration
            );
        }
        assert_eq!(
            failures.failure(RefreshFailureKind::Transient),
            RefreshFailureAction::ReconnectCurrent
        );
    }

    #[test]
    /// Checks that transport failure reconnects immediately and classification is conservative.
    fn transport_failure_reconnects_immediately_and_classification_is_conservative() {
        let mut failures = RefreshFailureTracker::default();
        assert_eq!(
            classify_refresh_failure("timeout: rpc waiting for id=4"),
            RefreshFailureKind::Transient
        );
        assert_eq!(
            classify_refresh_failure(
                "canonical Fulcrum PHOTON refresh failed: read: connection reset by peer"
            ),
            RefreshFailureKind::Transport
        );
        assert_eq!(
            failures.failure(RefreshFailureKind::Transport),
            RefreshFailureAction::ReconnectCurrent
        );
        assert_eq!(failures.transport_total, 1);
        assert_eq!(failures.consecutive, 1);
        assert!(failures.same_source_timeout_reconnect_pending);
        failures.reconnect_success(false);
        assert_eq!(
            failures.failure(RefreshFailureKind::Transport),
            RefreshFailureAction::RotateSource
        );
        assert_eq!(failures.transport_total, 2);

        failures.reconnect_success(true);
        failures.refresh_success();
        assert_eq!(
            failures.failure(RefreshFailureKind::Transport),
            RefreshFailureAction::ReconnectCurrent
        );
    }

    #[test]
    /// Checks that a manual reconnect may dial only once the interval has
    /// passed: 1 ms early waits 1 ms, exactly on time and 1 ms late dial.
    fn manual_reconnect_waits_the_interval_between_presses() {
        let pressed = Instant::now();
        assert_eq!(manual_reconnect_wait(None, pressed), None);
        assert_eq!(
            manual_reconnect_wait(Some(pressed), pressed),
            Some(MANUAL_RECONNECT_INTERVAL)
        );
        let one_ms = Duration::from_millis(1);
        assert_eq!(
            manual_reconnect_wait(Some(pressed), pressed + MANUAL_RECONNECT_INTERVAL - one_ms),
            Some(one_ms)
        );
        assert_eq!(
            manual_reconnect_wait(Some(pressed), pressed + MANUAL_RECONNECT_INTERVAL),
            None
        );
        assert_eq!(
            manual_reconnect_wait(Some(pressed), pressed + MANUAL_RECONNECT_INTERVAL + one_ms),
            None
        );
        // A clock that reads earlier than the press still waits, never panics.
        let later = pressed + one_ms;
        assert_eq!(
            manual_reconnect_wait(Some(later), pressed),
            Some(MANUAL_RECONNECT_INTERVAL)
        );
    }

    #[test]
    /// Checks that a manual reconnect leaves a public server for the next
    /// one, on every rotation, and keeps it only as the last choice.
    fn manual_reconnect_dials_the_next_public_server_first() {
        let mut sources = SourceCatalog::mainnet();
        let active = crate::protocol::FULCRUM_WSS_BOOTSTRAP[0];
        sources
            .record_success(SourceKind::Fulcrum, active, 0, 30)
            .unwrap();
        let preference = manual_reconnect_preference(&sources, active);
        assert_eq!(preference, ReconnectPreference::RotateAway);
        for rotation_key in 0..crate::protocol::FULCRUM_WSS_BOOTSTRAP.len() as u64 {
            let endpoints =
                eligible_fulcrum_endpoints(&sources, 0, rotation_key, Some(active), preference);
            assert_eq!(endpoints.len(), AUTO_PROBE_LIMIT);
            assert_ne!(endpoints[0], active, "rotation {rotation_key}");
            assert_eq!(endpoints.last().map(String::as_str), Some(active));
        }
    }

    #[test]
    /// Checks that a manual reconnect keeps a server the miner added first,
    /// and treats a node or unknown endpoint like a public server.
    fn manual_reconnect_keeps_the_miners_own_server_first() {
        let mut sources = SourceCatalog::mainnet();
        let own = "wss://fulcrum.home.invalid:50004";
        sources
            .add_user(SourceKind::Fulcrum, own, "Configured Fulcrum")
            .unwrap();
        let preference = manual_reconnect_preference(&sources, own);
        assert_eq!(preference, ReconnectPreference::PreferActive);
        let endpoints = eligible_fulcrum_endpoints(&sources, 0, 0, Some(own), preference);
        assert_eq!(endpoints.first().map(String::as_str), Some(own));
        assert_eq!(
            manual_reconnect_preference(&sources, "http://127.0.0.1:8332"),
            ReconnectPreference::RotateAway
        );
    }

    #[test]
    /// Checks that prefer active keeps healthy peer outside the probe window.
    fn prefer_active_keeps_healthy_peer_outside_the_probe_window() {
        let mut sources = SourceCatalog::mainnet();
        let active = crate::protocol::FULCRUM_WSS_BOOTSTRAP
            .last()
            .copied()
            .expect("fulcrum bootstrap");
        sources
            .record_success(SourceKind::Fulcrum, active, 0, 30)
            .unwrap();
        for rotation_key in 0..crate::protocol::FULCRUM_WSS_BOOTSTRAP.len() as u64 {
            let endpoints = eligible_fulcrum_endpoints(
                &sources,
                0,
                rotation_key,
                Some(active),
                ReconnectPreference::PreferActive,
            );
            assert_eq!(endpoints.first().map(String::as_str), Some(active));
            assert!(endpoints.len() <= AUTO_PROBE_LIMIT.max(1));
        }
    }

    #[test]
    /// Checks that reconnect candidates respect retry and ban policy.
    fn reconnect_candidates_respect_retry_and_ban_policy() {
        let mut sources = SourceCatalog::default();
        sources
            .add_user(SourceKind::Fulcrum, "wss://a.invalid", "a")
            .unwrap();
        sources
            .add_user(SourceKind::Fulcrum, "wss://b.invalid", "b")
            .unwrap();
        sources
            .record_success(SourceKind::Fulcrum, "wss://a.invalid", 0, 5)
            .unwrap();
        sources
            .record_success(SourceKind::Fulcrum, "wss://b.invalid", 0, 5)
            .unwrap();

        sources
            .record_failure(SourceKind::Fulcrum, "wss://a.invalid", 0)
            .unwrap();
        assert_eq!(
            eligible_fulcrum_endpoints(
                &sources,
                0,
                0,
                Some("wss://a.invalid"),
                ReconnectPreference::RotateAway,
            ),
            vec!["wss://b.invalid".to_string()]
        );

        sources
            .set_banned(SourceKind::Fulcrum, "wss://b.invalid", true)
            .unwrap();
        assert!(
            eligible_fulcrum_endpoints(&sources, 0, 0, None, ReconnectPreference::RotateAway,)
                .is_empty()
        );
        assert!(eligible_fulcrum_endpoints(
            &sources,
            399,
            0,
            None,
            ReconnectPreference::RotateAway,
        )
        .is_empty());
        assert_eq!(
            eligible_fulcrum_endpoints(&sources, 400, 0, None, ReconnectPreference::RotateAway,),
            vec!["wss://a.invalid".to_string()]
        );
    }

    #[test]
    /// Checks that reconnect prefers an alternate eligible source.
    fn reconnect_prefers_an_alternate_eligible_source() {
        let mut sources = SourceCatalog::default();
        for endpoint in ["wss://a.invalid", "wss://b.invalid"] {
            sources
                .add_user(SourceKind::Fulcrum, endpoint, endpoint)
                .unwrap();
        }
        let endpoints = eligible_fulcrum_endpoints(
            &sources,
            0,
            0,
            Some("wss://a.invalid"),
            ReconnectPreference::RotateAway,
        );
        assert_eq!(endpoints.len(), 2);
        assert_eq!(endpoints[0], "wss://b.invalid");
        assert_eq!(endpoints[1], "wss://a.invalid");
    }

    #[test]
    /// Checks that timeout reconnect prefers current healthy source.
    fn timeout_reconnect_prefers_current_healthy_source() {
        let mut sources = SourceCatalog::default();
        for endpoint in ["wss://a.invalid", "wss://b.invalid"] {
            sources
                .add_user(SourceKind::Fulcrum, endpoint, endpoint)
                .unwrap();
        }
        let endpoints = eligible_fulcrum_endpoints(
            &sources,
            0,
            0,
            Some("wss://a.invalid"),
            ReconnectPreference::PreferActive,
        );
        assert_eq!(endpoints.len(), 2);
        assert_eq!(endpoints[0], "wss://a.invalid");
        assert_eq!(endpoints[1], "wss://b.invalid");
    }

    #[test]
    /// Checks that same peer reconnect does not offer a failover target.
    fn same_peer_reconnect_does_not_offer_a_failover_target() {
        let mut sources = SourceCatalog::default();
        for endpoint in ["wss://a.invalid", "wss://b.invalid"] {
            sources
                .add_user(SourceKind::Fulcrum, endpoint, endpoint)
                .unwrap();
            sources
                .record_success(SourceKind::Fulcrum, endpoint, 0, 5)
                .unwrap();
        }
        let endpoints = eligible_fulcrum_endpoints(
            &sources,
            0,
            99,
            Some("wss://a.invalid"),
            ReconnectPreference::SamePeer,
        );
        assert_eq!(endpoints, vec!["wss://a.invalid".to_string()]);

        sources
            .record_failure(SourceKind::Fulcrum, "wss://a.invalid", 0)
            .unwrap();
        let during_backoff = eligible_fulcrum_endpoints(
            &sources,
            0,
            99,
            Some("wss://a.invalid"),
            ReconnectPreference::SamePeer,
        );
        assert!(
            during_backoff.is_empty(),
            "a same-peer retry must not substitute the backup while the peer is in backoff"
        );
    }

    #[test]
    /// Checks that queued gpu winner requires an immediate authoritative refresh.
    fn queued_gpu_winner_requires_an_immediate_authoritative_refresh() {
        assert!(!should_begin_winner_refresh(false, false, false, 0, 0));
        assert!(should_begin_winner_refresh(false, false, false, 0, 1));
        assert!(should_begin_winner_refresh(false, false, false, 5, 6));
        assert!(!should_begin_winner_refresh(true, false, false, 0, 1));
        assert!(!should_begin_winner_refresh(false, true, false, 0, 1));
        assert!(!should_begin_winner_refresh(false, false, true, 0, 1));
        assert!(!winner_refresh_ready(false, true));
        assert!(!winner_refresh_ready(true, false));
        assert!(winner_refresh_ready(true, true));
    }

    // Test: a claim does not wait for other GPUs ####
    #[test]
    fn a_winner_another_gpu_queues_during_a_claim_gets_its_own_check() {
        // Five winners handled so far; the claim drains one, while a second
        // GPU queues another winner, so the counter reads seven.
        let observed = acknowledge_drained(5, 1);
        assert_eq!(observed, 6);
        assert!(should_begin_winner_refresh(
            false, false, false, observed, 7
        ));
        // Once that winner is drained too, nothing is left to check.
        assert!(!should_begin_winner_refresh(
            false,
            false,
            false,
            acknowledge_drained(observed, 1),
            7
        ));
        // A drain can run before the counter increments; it never re-triggers.
        assert!(!should_begin_winner_refresh(
            false,
            false,
            false,
            acknowledge_drained(0, 1),
            0
        ));
    }

    #[test]
    /// Checks that submission retry never rebroadcasts parent after it is known.
    fn submission_retry_never_rebroadcasts_parent_after_it_is_known() {
        assert_eq!(
            submission_decision(true, false, false),
            SubmissionDecision::BroadcastSettlement
        );
        assert_eq!(
            submission_decision(false, false, true),
            SubmissionDecision::BroadcastParentThenSettlement
        );
        assert_eq!(
            submission_decision(false, false, false),
            SubmissionDecision::StaleUnbroadcast
        );
        assert_eq!(
            submission_decision(false, true, false),
            SubmissionDecision::AwaitParentResolution
        );
    }

    #[test]
    /// Checks that completed submission requires exact journaled resulting baton.
    fn completed_submission_requires_exact_journaled_resulting_baton() {
        let job = live_job();
        let settlement_txid = reward::transaction_id(&[2]);
        let pending = PendingSubmission {
            version: SUBMISSION_JOURNAL_VERSION,
            network: None,
            mode: None,
            funding_outpoint: None,
            generation_id: 1,
            expected_height: job.height,
            expected_baton_txid: job.baton_txid.clone(),
            expected_baton_vout: job.baton_vout,
            parent_txid: reward::transaction_id(&[1]),
            parent_hex: "01".into(),
            settlement_txid: settlement_txid.clone(),
            settlement_hex: "02".into(),
            resulting_baton_txid: settlement_txid,
            resulting_baton_vout: 0,
            resulting_baton_value_sats: 10_000,
            miner_token_amount: 98,
            donation_token_amount: 2,
            host_token_amount: 0,
        };

        let mut exact = job.clone();
        exact.baton_txid = pending.resulting_baton_txid.to_uppercase();
        exact.baton_vout = pending.resulting_baton_vout;
        assert!(resulting_baton_is_authoritative(&pending, &exact));

        let mut unrelated_advance = exact.clone();
        unrelated_advance.baton_txid = "33".repeat(32);
        assert!(!resulting_baton_is_authoritative(
            &pending,
            &unrelated_advance
        ));

        let mut wrong_output = exact;
        wrong_output.baton_vout = 1;
        assert!(!resulting_baton_is_authoritative(&pending, &wrong_output));
    }

    #[test]
    /// Checks that restart recovery accepts only proven output zero baton descendants.
    fn restart_recovery_accepts_only_proven_output_zero_baton_descendants() {
        let settlement = "aa".repeat(32);
        let child_raw = transaction_spending(&settlement, 0);
        let child = reward::transaction_id(&hex::decode(&child_raw).unwrap());
        let live_raw = transaction_spending(&child, 0);
        let live = reward::transaction_id(&hex::decode(&live_raw).unwrap());

        let proven = prove_baton_descends_from(&live, 0, &settlement, 0, &[], |txid| {
            if txid.eq_ignore_ascii_case(&live) {
                Ok(live_raw.clone())
            } else if txid.eq_ignore_ascii_case(&child) {
                Ok(child_raw.clone())
            } else {
                Err(format!("unexpected lineage txid {txid}"))
            }
        })
        .unwrap();
        assert!(proven);

        let wrong_link = transaction_spending(&settlement, 1);
        let wrong_live = reward::transaction_id(&hex::decode(&wrong_link).unwrap());
        assert!(
            !prove_baton_descends_from(&wrong_live, 0, &settlement, 0, &[], |_| {
                Ok(wrong_link.clone())
            })
            .unwrap()
        );
        assert!(
            !prove_baton_descends_from(&live, 1, &settlement, 0, &[], |_| {
                panic!("wrong live baton output must fail before network lookup")
            })
            .unwrap()
        );

        let mismatched_claim = "dd".repeat(32);
        let mismatch = prove_baton_descends_from(&mismatched_claim, 0, &settlement, 0, &[], |_| {
            Ok(live_raw.clone())
        })
        .unwrap_err();
        assert!(mismatch.contains("do not match requested txid"));
    }

    #[test]
    /// Preserves enough public outpoint context to diagnose an exhausted lineage walk.
    fn exhausted_baton_lineage_reports_live_ancestor_and_last_cursor() {
        use std::collections::HashMap;

        let ancestor = "aa".repeat(32);
        let mut previous = ancestor.clone();
        let mut first_descendant = String::new();
        let mut transactions = HashMap::new();
        for step in 0..=BATON_LINEAGE_MAX_STEPS {
            let mut raw = hex::decode(transaction_spending(&previous, 0)).unwrap();
            let locktime_offset = raw.len() - 4;
            raw[locktime_offset..].copy_from_slice(&((step + 1) as u32).to_le_bytes());
            let txid = reward::transaction_id(&raw);
            if step == 0 {
                first_descendant = txid.clone();
            }
            transactions.insert(txid.clone(), hex::encode(raw));
            previous = txid;
        }
        let live = previous;
        let error = prove_baton_descends_from(&live, 0, &ancestor, 0, &[], |txid| {
            transactions
                .get(txid)
                .cloned()
                .ok_or_else(|| format!("missing test transaction {txid}"))
        })
        .unwrap_err();

        assert!(error.contains("256-transaction recovery window"));
        assert!(error.contains(&format!("live_baton={live}:0")));
        assert!(error.contains(&format!("expected_ancestor={ancestor}:0")));
        assert!(error.contains(&format!("last_cursor={first_descendant}:0")));
    }

    #[test]
    /// Checks that a competing lineage stops at the winner's own boundary
    /// batons instead of walking back through the whole recovery window.
    fn baton_lineage_walk_stops_at_the_winners_boundary_batons() {
        let expected = "11".repeat(32);
        let parent = "22".repeat(32);
        let settlement = "33".repeat(32);

        // A competitor spent the same pre-winner baton, then one more mint.
        let competitor_raw = transaction_spending(&expected, 0);
        let competitor = reward::transaction_id(&hex::decode(&competitor_raw).unwrap());
        let next_raw = transaction_spending(&competitor, 0);
        let next = reward::transaction_id(&hex::decode(&next_raw).unwrap());
        let mut fetches = 0;
        let proven =
            prove_baton_descends_from(&next, 0, &settlement, 0, &[&parent, &expected], |txid| {
                fetches += 1;
                if txid.eq_ignore_ascii_case(&next) {
                    Ok(next_raw.clone())
                } else if txid.eq_ignore_ascii_case(&competitor) {
                    Ok(competitor_raw.clone())
                } else {
                    Err(format!("walked past the boundary to {txid}"))
                }
            })
            .unwrap();
        assert!(!proven);
        assert_eq!(fetches, 2);

        // A conflicting spend of the winner's own parent output also stops.
        let conflict_raw = transaction_spending(&parent, 0);
        let conflict = reward::transaction_id(&hex::decode(&conflict_raw).unwrap());
        assert!(!prove_baton_descends_from(
            &conflict,
            0,
            &settlement,
            0,
            &[&parent, &expected],
            |_| Ok(conflict_raw.clone()),
        )
        .unwrap());
    }

    #[test]
    /// Checks the not-yet-caught-up states after a settlement is known.
    fn live_baton_precedes_settlement_only_before_the_settlement_output() {
        let job = live_job();
        let pending = PendingSubmission {
            version: SUBMISSION_JOURNAL_VERSION,
            network: None,
            mode: None,
            funding_outpoint: None,
            generation_id: 1,
            expected_height: job.height,
            expected_baton_txid: "11".repeat(32),
            expected_baton_vout: 0,
            parent_txid: "22".repeat(32),
            parent_hex: String::new(),
            settlement_txid: "33".repeat(32),
            settlement_hex: String::new(),
            resulting_baton_txid: "33".repeat(32),
            resulting_baton_vout: 0,
            resulting_baton_value_sats: 1,
            miner_token_amount: 98,
            donation_token_amount: 2,
            host_token_amount: 0,
        };
        let at = |txid: &str, vout: u32| {
            let mut live = job.clone();
            live.baton_txid = txid.to_uppercase();
            live.baton_vout = vout;
            live
        };
        assert!(pending.live_baton_precedes_settlement(&at(&"11".repeat(32), 0)));
        assert!(pending.live_baton_precedes_settlement(&at(&"22".repeat(32), 0)));
        assert!(!pending.live_baton_precedes_settlement(&at(&"22".repeat(32), 1)));
        assert!(!pending.live_baton_precedes_settlement(&at(&"33".repeat(32), 0)));
        assert!(!pending.live_baton_precedes_settlement(&at(&"44".repeat(32), 0)));
    }

    #[test]
    /// Checks that lineage parser reads wire endian first input outpoint.
    fn lineage_parser_reads_wire_endian_first_input_outpoint() {
        let previous_txid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let raw = transaction_spending(previous_txid, 7);
        let (parsed_txid, parsed_vout) = first_input_outpoint(&raw).unwrap();
        assert_eq!(parsed_txid, previous_txid);
        assert_eq!(parsed_vout, 7);
    }

    #[test]
    /// Checks that broadcast preference uses selected transport then safe fallback.
    fn broadcast_preference_uses_selected_transport_then_safe_fallback() {
        use std::cell::RefCell;

        let calls = RefCell::new(Vec::new());
        let returned = broadcast_with_preference(
            JobSource::Node,
            true,
            || {
                calls.borrow_mut().push("fulcrum");
                Ok("aa".repeat(32))
            },
            || {
                calls.borrow_mut().push("node");
                Err("node unavailable".into())
            },
        )
        .unwrap();
        assert_eq!(returned, "aa".repeat(32));
        assert_eq!(&*calls.borrow(), &["node", "fulcrum"]);

        calls.borrow_mut().clear();
        let returned = broadcast_with_preference(
            JobSource::Fulcrum,
            true,
            || {
                calls.borrow_mut().push("fulcrum");
                Err("fulcrum unavailable".into())
            },
            || {
                calls.borrow_mut().push("node");
                Ok("bb".repeat(32))
            },
        )
        .unwrap();
        assert_eq!(returned, "bb".repeat(32));
        assert_eq!(&*calls.borrow(), &["fulcrum", "node"]);
    }

    #[test]
    /// Checks that native node mempool preflight requires exact txid and policy acceptance.
    fn native_node_mempool_preflight_requires_exact_txid_and_policy_acceptance() {
        let expected_txid = "aa".repeat(32);
        let allowed = crate::node::MempoolAcceptance {
            txid: expected_txid.clone(),
            allowed: true,
            size: Some(615),
            vsize: Some(615),
            reject_reason: None,
            reject_details: None,
        };
        validate_node_mempool_acceptance("PHOTON parent", &expected_txid, "http://node", &allowed)
            .unwrap();

        let mut mismatch = allowed.clone();
        mismatch.txid = "bb".repeat(32);
        let error = validate_node_mempool_acceptance(
            "PHOTON parent",
            &expected_txid,
            "http://node",
            &mismatch,
        )
        .unwrap_err();
        assert!(error.contains("unexpected txid"));

        let rejected = crate::node::MempoolAcceptance {
            txid: expected_txid.clone(),
            allowed: false,
            size: None,
            vsize: None,
            reject_reason: Some("dust".into()),
            reject_details: Some("policy floor".into()),
        };
        let error = validate_node_mempool_acceptance(
            "PHOTON settlement",
            &expected_txid,
            "http://node",
            &rejected,
        )
        .unwrap_err();
        assert!(error.contains("dust"));
        assert!(error.contains("policy floor"));
    }

    #[test]
    /// Checks that native node source refuses live search without node endpoint.
    fn native_node_source_refuses_live_search_without_node_endpoint() {
        let cfg = RuntimeConfig {
            source: JobSource::Node,
            ..RuntimeConfig::default()
        };
        let error = production_relay_fee_sats_per_kb(&cfg).unwrap_err();
        assert!(error.contains("no node RPC endpoint"));
    }

    #[test]
    /// Checks that configured node binds live mempool fee floor with fulcrum preference.
    fn configured_node_binds_live_mempool_fee_floor_with_fulcrum_preference() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let read = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..read]);
            assert!(request.contains("\"method\":\"getmempoolinfo\""));
            let body = r#"{"result":{"mempoolminfee":0.00002000},"error":null,"id":"pickaxe"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        let cfg = RuntimeConfig {
            node_url: Some(format!("http://{address}")),
            source: JobSource::Fulcrum,
            ..RuntimeConfig::default()
        };
        assert_eq!(production_relay_fee_sats_per_kb(&cfg).unwrap(), 2_000);
        server.join().unwrap();
    }

    #[test]
    /// Checks that production preflight proves parent reward split and journal readiness.
    fn production_preflight_proves_parent_reward_split_and_journal_readiness() {
        let (cfg, job, _secret, _public, _mining_payout, journal) = preflight_fixture();
        production_preflight_local(&cfg, &job, &journal, reward::MIN_RELAY_FEE_SATS_PER_KB)
            .unwrap();
        assert!(!journal.exists());
    }

    #[test]
    /// Checks that production preflight refuses insufficient self funded baton value before search.
    fn production_preflight_refuses_insufficient_self_funded_baton_value_before_search() {
        let (cfg, mut job, _secret, _public, _mining_payout, journal) = preflight_fixture();
        job.baton_value_sats = 1_500;
        let error =
            production_preflight_local(&cfg, &job, &journal, reward::MIN_RELAY_FEE_SATS_PER_KB)
                .unwrap_err();
        assert!(error.contains("baton BCH value is too small"));
        assert!(!journal.exists());
    }

    #[test]
    /// Checks that production preflight refuses relay floor above covenant budget.
    fn production_preflight_refuses_relay_floor_above_covenant_budget() {
        let (cfg, job, _secret, _public, _mining_payout, journal) = preflight_fixture();
        for fee in [1_001, 10_000] {
            let error = production_preflight_local(&cfg, &job, &journal, fee).unwrap_err();
            assert!(error.contains("below required"));
        }
        assert!(!journal.exists());
    }

    #[test]
    /// Checks that parallel probes in one process each keep their own preflight file.
    fn parallel_submission_journal_preflights_keep_their_own_files() {
        let parent = std::env::temp_dir();
        let handles: Vec<_> = (0..4)
            .map(|worker| {
                let parent = parent.clone();
                std::thread::spawn(move || {
                    for n in 0..8 {
                        let journal = parent.join(format!(
                            "pickaxe-preflight-race-{}-{worker}-{n}.json",
                            std::process::id()
                        ));
                        super::probe_submission_journal(&journal).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    /// Checks that production preflight refuses unresolved submission journal.
    fn production_preflight_refuses_unresolved_submission_journal() {
        let (cfg, job, _secret, _public, _mining_payout, journal) = preflight_fixture();
        fs::write(&journal, b"occupied").unwrap();
        let error =
            production_preflight_local(&cfg, &job, &journal, reward::MIN_RELAY_FEE_SATS_PER_KB)
                .unwrap_err();
        assert!(error.contains("unresolved previous winner submission"));
        fs::remove_file(&journal).unwrap();
    }

    #[test]
    /// Checks that baton transition requires preflighted self funded settlement.
    fn baton_transition_requires_preflighted_self_funded_settlement() {
        let (cfg, job, _secret, _public, _mining_payout, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let mut next = job.clone();
        next.height += 1;
        next.baton_txid = "22".repeat(32);
        next.baton_height = next.height - 1;
        next.age = 1;

        let error = prepare_generation_transition(
            &cfg,
            &job,
            &settlement,
            &next,
            |_next_cfg, _next_live| Err("temporary settlement preflight failure".into()),
        )
        .unwrap_err();
        assert!(error.contains("temporary settlement"));
        assert_eq!(settlement.generation_id, cfg.generation_id);
        assert_eq!(settlement.baton_txid, job.baton_txid);

        let staged =
            prepare_generation_transition(&cfg, &job, &settlement, &next, |next_cfg, next_live| {
                production_preflight_local(
                    next_cfg,
                    next_live,
                    &journal,
                    reward::MIN_RELAY_FEE_SATS_PER_KB,
                )
            })
            .unwrap()
            .expect("baton transition must stage a new generation");
        assert_eq!(staged.0.generation_id, cfg.generation_id + 1);
        assert_eq!(staged.1.generation_id, staged.0.generation_id);
        assert_eq!(staged.1.baton_txid, next.baton_txid);
        assert_eq!(settlement.baton_txid, job.baton_txid);
        assert!(!journal.exists());
    }

    #[test]
    /// Checks that same baton generation revalidates self funded settlement.
    fn same_baton_generation_revalidates_self_funded_settlement() {
        let (cfg, job, _secret, _public, _mining_payout, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let mut next = job.clone();
        next.height += 1;
        next.age += 1;

        let staged =
            prepare_generation_transition(&cfg, &job, &settlement, &next, |next_cfg, next_live| {
                production_preflight_local(
                    next_cfg,
                    next_live,
                    &journal,
                    reward::MIN_RELAY_FEE_SATS_PER_KB,
                )
            })
            .unwrap()
            .expect("height change must publish a new generation");
        assert_eq!(staged.0.generation_id, cfg.generation_id + 1);
        assert_eq!(staged.1.generation_id, staged.0.generation_id);
        assert_eq!(staged.1.baton_txid, job.baton_txid);
        assert!(!journal.exists());
    }

    #[test]
    /// Checks that transitioned generation journal survives restart and duplicate retry.
    fn transitioned_generation_journal_survives_restart_and_duplicate_retry() {
        let (cfg, job, secret, public, mining_payout, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let mut next = job.clone();
        next.height += 1;
        next.baton_txid = "22".repeat(32);
        next.baton_height = next.height - 1;
        next.age = 1;
        let (next_cfg, next_settlement) =
            prepare_generation_transition(&cfg, &job, &settlement, &next, |next_cfg, next_live| {
                production_preflight_local(
                    next_cfg,
                    next_live,
                    &journal,
                    reward::MIN_RELAY_FEE_SATS_PER_KB,
                )
            })
            .unwrap()
            .unwrap();
        let winner = signed_winner(next_cfg.generation_id, &next, &mining_payout);
        let first = prepare_pending_submission(
            &winner,
            &next_cfg,
            &next,
            &secret,
            &public,
            &next_settlement,
            &journal,
        )
        .unwrap();
        let restarted = PendingSubmission::load(&journal).unwrap().unwrap();
        assert_eq!(restarted, first);
        assert_eq!(restarted.expected_baton_txid, next.baton_txid);
        assert_eq!(restarted.generation_id, next_cfg.generation_id);
        assert_eq!(restarted.resulting_baton_txid, restarted.settlement_txid);
        assert_eq!(
            restarted.miner_token_amount + restarted.donation_token_amount,
            next.reward_raw
        );

        let duplicate = prepare_pending_submission(
            &winner,
            &next_cfg,
            &next,
            &secret,
            &public,
            &next_settlement,
            &journal,
        )
        .unwrap();
        assert_eq!(duplicate, restarted);
        PendingSubmission::remove(&journal).unwrap();
    }

    #[test]
    /// Checks that live search gate opens after generation bound winner durability.
    fn live_search_gate_opens_after_generation_bound_winner_durability() {
        require_complete_live_winner_lifecycle().unwrap();
    }

    #[test]
    /// Checks that pending submission journal round trips signed bytes without secrets.
    fn pending_submission_journal_round_trips_signed_bytes_without_secrets() {
        let parent = vec![0x02, 0x00, 0x00, 0x00, 0x01];
        let settlement = vec![0x02, 0x00, 0x00, 0x00, 0x02];
        let settlement_txid = reward::transaction_id(&settlement);
        let pending = PendingSubmission {
            version: SUBMISSION_JOURNAL_VERSION,
            network: None,
            mode: None,
            funding_outpoint: None,
            generation_id: 1,
            expected_height: 1_000,
            expected_baton_txid: "11".repeat(32),
            expected_baton_vout: 0,
            parent_txid: reward::transaction_id(&parent),
            parent_hex: hex::encode(&parent),
            settlement_txid: settlement_txid.clone(),
            settlement_hex: hex::encode(&settlement),
            resulting_baton_txid: settlement_txid,
            resulting_baton_vout: 0,
            resulting_baton_value_sats: 10_000,
            miner_token_amount: 98,
            donation_token_amount: 2,
            host_token_amount: 0,
        };

        let unique = format!(
            "pickaxe-pending-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        pending.persist_new(&path).unwrap();

        let serialized = fs::read_to_string(&path).unwrap();
        assert!(!serialized.contains("secret"));
        assert!(!serialized.contains("private"));
        assert!(!serialized.contains("sponsor"));
        assert_eq!(PendingSubmission::load(&path).unwrap(), Some(pending));

        PendingSubmission::remove(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    /// Checks that parent broadcast progress survives restart and is removed with journal.
    fn parent_broadcast_progress_survives_restart_and_is_removed_with_journal() {
        let (cfg, job, secret, public, mining_payout, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let winner = signed_winner(cfg.generation_id, &job, &mining_payout);
        let pending = prepare_pending_submission(
            &winner,
            &cfg,
            &job,
            &secret,
            &public,
            &settlement,
            &journal,
        )
        .unwrap();

        assert!(!pending.parent_attempted(&journal).unwrap());
        assert!(!pending.parent_accepted(&journal).unwrap());
        pending.mark_parent_attempted(&journal).unwrap();
        assert!(pending.parent_attempted(&journal).unwrap());
        assert!(!pending.parent_accepted(&journal).unwrap());

        let restarted = PendingSubmission::load(&journal).unwrap().unwrap();
        assert!(restarted.parent_attempted(&journal).unwrap());
        restarted.mark_parent_accepted(&journal).unwrap();
        assert!(restarted.parent_accepted(&journal).unwrap());

        PendingSubmission::remove(&journal).unwrap();
        assert!(!journal.exists());
        assert!(!PendingSubmission::parent_attempted_path(&journal).exists());
        assert!(!PendingSubmission::parent_accepted_path(&journal).exists());
    }

    #[test]
    /// Checks that height only advance cannot resolve a journaled winner as stale.
    fn height_only_advance_cannot_resolve_a_journaled_winner_as_stale() {
        let (cfg, job, secret, public, mining_payout, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let winner = signed_winner(cfg.generation_id, &job, &mining_payout);
        let pending = prepare_pending_submission(
            &winner,
            &cfg,
            &job,
            &secret,
            &public,
            &settlement,
            &journal,
        )
        .unwrap();

        let mut next_height = job.clone();
        next_height.height += 1;
        let error = resolve_stale_submission(&pending, &next_height, &journal).unwrap_err();

        assert!(error.contains("expected baton is live"), "{error}");
        assert!(journal.exists());
        assert!(ResolvedSubmission::load(&journal).unwrap().is_none());

        PendingSubmission::remove(&journal).unwrap();
    }

    #[test]
    /// Checks that stale unbroadcast winner keeps durable resolution evidence.
    fn stale_unbroadcast_winner_keeps_durable_resolution_evidence() {
        let (cfg, job, secret, public, mining_payout, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let winner = signed_winner(cfg.generation_id, &job, &mining_payout);
        let pending = prepare_pending_submission(
            &winner,
            &cfg,
            &job,
            &secret,
            &public,
            &settlement,
            &journal,
        )
        .unwrap();

        let mut conflicting = job.clone();
        conflicting.height += 1;
        conflicting.baton_txid = "44".repeat(32);
        resolve_stale_submission(&pending, &conflicting, &journal).unwrap();

        assert!(!journal.exists());
        assert!(!PendingSubmission::parent_attempted_path(&journal).exists());
        assert!(!PendingSubmission::parent_accepted_path(&journal).exists());
        let resolved = ResolvedSubmission::load(&journal).unwrap().unwrap();
        assert_eq!(resolved.generation_id, cfg.generation_id);
        assert_eq!(resolved.expected_height, job.height);
        assert_eq!(resolved.expected_baton_txid, job.baton_txid);
        assert_eq!(resolved.parent_txid, pending.parent_txid);
        assert_eq!(resolved.settlement_txid, pending.settlement_txid);
        assert!(!resolved.parent_attempted);
        assert!(!resolved.parent_accepted);
        assert_eq!(resolved.observed_height, conflicting.height);
        assert_eq!(resolved.observed_baton_txid, conflicting.baton_txid);
        assert_eq!(resolved.reason, "stale-unbroadcast");

        fs::remove_file(ResolvedSubmission::path(&journal)).unwrap();
    }

    #[test]
    /// Checks that confirmed submission keeps durable resolution evidence before journal cleanup.
    fn confirmed_submission_keeps_durable_resolution_evidence_before_journal_cleanup() {
        let (cfg, job, secret, public, mining_payout, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let winner = signed_winner(cfg.generation_id, &job, &mining_payout);
        let pending = prepare_pending_submission(
            &winner,
            &cfg,
            &job,
            &secret,
            &public,
            &settlement,
            &journal,
        )
        .unwrap();
        pending.mark_parent_accepted(&journal).unwrap();

        let mut confirmed = job.clone();
        confirmed.height += 1;
        confirmed.baton_txid = pending.resulting_baton_txid.clone();
        confirmed.baton_vout = pending.resulting_baton_vout;
        resolve_confirmed_submission(&pending, &confirmed, &journal).unwrap();

        assert!(!journal.exists());
        assert!(!PendingSubmission::parent_attempted_path(&journal).exists());
        assert!(!PendingSubmission::parent_accepted_path(&journal).exists());
        let resolved = ResolvedSubmission::load(&journal).unwrap().unwrap();
        assert_eq!(resolved.generation_id, cfg.generation_id);
        assert_eq!(resolved.expected_height, job.height);
        assert_eq!(resolved.expected_baton_txid, job.baton_txid);
        assert_eq!(resolved.parent_txid, pending.parent_txid);
        assert_eq!(resolved.settlement_txid, pending.settlement_txid);
        assert!(resolved.parent_attempted);
        assert!(resolved.parent_accepted);
        assert_eq!(resolved.observed_height, confirmed.height);
        assert_eq!(resolved.observed_baton_txid, confirmed.baton_txid);
        assert_eq!(resolved.observed_baton_vout, confirmed.baton_vout);
        assert_eq!(resolved.reason, "confirmed");

        fs::remove_file(ResolvedSubmission::path(&journal)).unwrap();
    }

    #[test]
    /// Checks that attempted parent cannot be resolved as stale on ambiguous network evidence.
    fn attempted_parent_cannot_be_resolved_as_stale_on_ambiguous_network_evidence() {
        let (cfg, job, secret, public, mining_payout, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let winner = signed_winner(cfg.generation_id, &job, &mining_payout);
        let pending = prepare_pending_submission(
            &winner,
            &cfg,
            &job,
            &secret,
            &public,
            &settlement,
            &journal,
        )
        .unwrap();
        pending.mark_parent_attempted(&journal).unwrap();

        let mut conflicting = job;
        conflicting.height += 1;
        conflicting.baton_txid = "44".repeat(32);
        let error = resolve_stale_submission(&pending, &conflicting, &journal).unwrap_err();

        assert!(
            error.contains("after a parent broadcast attempt"),
            "{error}"
        );
        assert!(journal.exists());
        assert!(pending.parent_attempted(&journal).unwrap());
        assert!(!pending.parent_accepted(&journal).unwrap());
        assert!(ResolvedSubmission::load(&journal).unwrap().is_none());

        PendingSubmission::remove(&journal).unwrap();
    }

    #[test]
    /// Checks that stale resolution never discards an accepted parent.
    fn stale_resolution_never_discards_an_accepted_parent() {
        let (cfg, job, secret, public, mining_payout, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let winner = signed_winner(cfg.generation_id, &job, &mining_payout);
        let pending = prepare_pending_submission(
            &winner,
            &cfg,
            &job,
            &secret,
            &public,
            &settlement,
            &journal,
        )
        .unwrap();
        pending.mark_parent_accepted(&journal).unwrap();

        let mut conflicting = job;
        conflicting.height += 1;
        conflicting.baton_txid = "55".repeat(32);
        let error = resolve_stale_submission(&pending, &conflicting, &journal).unwrap_err();
        assert!(error.contains("after parent acceptance"));
        assert!(journal.exists());
        assert!(pending.parent_accepted(&journal).unwrap());
        assert!(ResolvedSubmission::load(&journal).unwrap().is_none());

        PendingSubmission::remove(&journal).unwrap();
    }

    #[test]
    /// Checks that production preflight refuses orphan submission progress.
    fn production_preflight_refuses_orphan_submission_progress() {
        let (cfg, job, _secret, _public, _mining_payout, journal) = preflight_fixture();
        let marker = PendingSubmission::parent_attempted_path(&journal);
        fs::write(&marker, format!("{}\n", "aa".repeat(32))).unwrap();
        let error =
            production_preflight_local(&cfg, &job, &journal, reward::MIN_RELAY_FEE_SATS_PER_KB)
                .unwrap_err();
        assert!(error.contains("orphan pending-submission progress marker"));
        fs::remove_file(marker).unwrap();
    }

    #[test]
    /// Checks that journaled unbroadcast pair survives height advance while baton is current.
    fn journaled_unbroadcast_pair_survives_height_advance_while_baton_is_current() {
        let job = live_job();
        let settlement_txid = reward::transaction_id(&[2]);
        let pending = PendingSubmission {
            version: SUBMISSION_JOURNAL_VERSION,
            network: None,
            mode: None,
            funding_outpoint: None,
            generation_id: 1,
            expected_height: job.height,
            expected_baton_txid: job.baton_txid.clone(),
            expected_baton_vout: job.baton_vout,
            parent_txid: reward::transaction_id(&[1]),
            parent_hex: "01".into(),
            settlement_txid: settlement_txid.clone(),
            settlement_hex: "02".into(),
            resulting_baton_txid: settlement_txid,
            resulting_baton_vout: 0,
            resulting_baton_value_sats: 10_000,
            miner_token_amount: 98,
            donation_token_amount: 2,
            host_token_amount: 0,
        };
        assert!(pending.expected_baton_is_current(&job));

        let mut next_height = job.clone();
        next_height.height += 1;
        assert!(pending.expected_baton_is_current(&next_height));
        assert_eq!(
            submission_decision(
                false,
                false,
                pending.expected_baton_is_current(&next_height)
            ),
            SubmissionDecision::BroadcastParentThenSettlement
        );

        let mut uppercase_baton = next_height.clone();
        uppercase_baton.baton_txid = uppercase_baton.baton_txid.to_uppercase();
        assert!(pending.expected_baton_is_current(&uppercase_baton));
        assert_eq!(
            submission_decision(
                false,
                false,
                pending.expected_baton_is_current(&uppercase_baton)
            ),
            SubmissionDecision::BroadcastParentThenSettlement
        );

        let mut next_baton = job;
        next_baton.baton_txid = "22".repeat(32);
        assert!(!pending.expected_baton_is_current(&next_baton));
        assert_eq!(
            submission_decision(false, false, pending.expected_baton_is_current(&next_baton)),
            SubmissionDecision::StaleUnbroadcast
        );
        assert_eq!(
            submission_decision(false, true, pending.expected_baton_is_current(&next_baton)),
            SubmissionDecision::AwaitParentResolution
        );
    }

    #[test]
    /// Checks that fulcrum endpoint change is atomic and invalidates generation.
    fn fulcrum_endpoint_change_is_atomic_and_invalidates_generation() {
        let cfg = RuntimeConfig::default();
        let original_generation = cfg.generation_id;

        assert!(
            prepare_fulcrum_endpoint_change(&cfg, Some("http://wrong-scheme.invalid")).is_err()
        );
        assert_eq!(cfg.generation_id, original_generation);
        assert!(cfg.fulcrum_url.is_none());

        let custom = "wss://unit-test.invalid:50004";
        let (next, endpoints) = prepare_fulcrum_endpoint_change(&cfg, Some(custom))
            .unwrap()
            .expect("new endpoint must require a transition");
        assert_eq!(cfg.generation_id, original_generation);
        assert_eq!(next.generation_id, original_generation + 1);
        assert_eq!(next.fulcrum_url.as_deref(), Some(custom));
        assert_eq!(endpoints.first().map(String::as_str), Some(custom));
        let replacement =
            live_job().to_mining_job_for_network(next.generation_id, "", next.network);
        assert_eq!(replacement.generation_id, next.generation_id);

        assert!(prepare_fulcrum_endpoint_change(&next, Some(custom))
            .unwrap()
            .is_none());

        let (cleared, cleared_endpoints) = prepare_fulcrum_endpoint_change(&next, None)
            .unwrap()
            .expect("clearing a custom endpoint must require a transition");
        assert_eq!(cleared.generation_id, next.generation_id + 1);
        assert!(cleared.fulcrum_url.is_none());
        assert!(!cleared_endpoints.iter().any(|value| value == custom));
    }

    /// A direct claim whose parent bytes stand in for a signed winner.
    fn synthetic_direct_pending() -> PendingSubmission {
        let job = live_job();
        let parent_raw = vec![2u8];
        let parent_txid = reward::transaction_id(&parent_raw);
        PendingSubmission {
            version: DIRECT_SUBMISSION_JOURNAL_VERSION,
            network: Some("chipnet".into()),
            mode: Some("direct_miner".into()),
            funding_outpoint: None,
            generation_id: 1,
            expected_height: job.height,
            expected_baton_txid: job.baton_txid,
            expected_baton_vout: 0,
            parent_txid: parent_txid.clone(),
            parent_hex: hex::encode(&parent_raw),
            settlement_txid: parent_txid.clone(),
            settlement_hex: hex::encode(&parent_raw),
            resulting_baton_txid: parent_txid,
            resulting_baton_vout: 0,
            resulting_baton_value_sats: job.baton_value_sats - 1_500,
            miner_token_amount: job.reward_raw,
            donation_token_amount: 0,
            host_token_amount: 0,
        }
    }

    #[test]
    fn post_broadcast_stale_live_baton_waits_without_lineage_lookup() {
        let pending = synthetic_direct_pending();
        let mut stale = live_job();
        stale.baton_txid = pending.expected_baton_txid.to_uppercase();
        stale.baton_vout = pending.expected_baton_vout;
        let result = resolve_post_broadcast_baton(
            &pending,
            stale,
            "waiting for authoritative baton advance",
            "unproven baton",
            |_| panic!("stale live baton must not trigger a lineage lookup"),
        )
        .unwrap();
        assert!(matches!(result, SubmissionAttempt::AwaitingBaton(_)));
    }

    #[test]
    fn post_broadcast_parent_output_completes_without_lineage_lookup() {
        let pending = synthetic_direct_pending();
        let mut live = live_job();
        live.baton_txid = pending.parent_txid.to_uppercase();
        live.baton_vout = 0;
        let result = resolve_post_broadcast_baton(
            &pending,
            live,
            "waiting for authoritative baton advance",
            "unproven baton",
            |_| panic!("authoritative baton must not trigger a lineage lookup"),
        )
        .unwrap();
        assert!(matches!(result, SubmissionAttempt::Complete(_)));
    }

    #[test]
    fn post_broadcast_proves_only_a_forward_baton_descendant() {
        let pending = synthetic_direct_pending();
        let child_raw = transaction_spending(&pending.resulting_baton_txid, 0);
        let child_txid = reward::transaction_id(&hex::decode(&child_raw).unwrap());
        let mut descendant = live_job();
        descendant.baton_txid = child_txid.clone();
        descendant.baton_vout = 0;
        let mut fetches = 0;
        let result = resolve_post_broadcast_baton(
            &pending,
            descendant,
            "waiting for authoritative baton advance",
            "unproven baton",
            |_| {
                prove_baton_descends_from(
                    &child_txid,
                    0,
                    &pending.resulting_baton_txid,
                    0,
                    &[&pending.parent_txid, &pending.expected_baton_txid],
                    |_| {
                        fetches += 1;
                        Ok(child_raw.clone())
                    },
                )
            },
        )
        .unwrap();
        assert!(matches!(result, SubmissionAttempt::Complete(_)));
        assert_eq!(fetches, 1);
    }

    #[test]
    fn mainnet_v3_journal_stays_network_bound_and_retired_chipnet_journals_explain_themselves() {
        let mut retired = synthetic_direct_pending();
        retired.version = RETIRED_CHIPNET_JOURNAL_VERSION;
        retired.mode = Some("parent_only".into());
        assert!(retired
            .validate()
            .unwrap_err()
            .contains("retired Chipnet batch-payout preview"));

        let (cfg, job, secret, public, payout, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let winner = signed_winner(cfg.generation_id, &job, &payout);
        let mainnet = prepare_pending_submission(
            &winner,
            &cfg,
            &job,
            &secret,
            &public,
            &settlement,
            &journal,
        )
        .unwrap();
        mainnet.require_network(MiningNetwork::Mainnet).unwrap();
        assert!(mainnet.require_network(MiningNetwork::Chipnet).is_err());
        let json = serde_json::to_string(&mainnet).unwrap();
        assert!(!json.contains("network"));
        assert!(!json.contains("funding_outpoint"));
        PendingSubmission::remove(&journal).unwrap();
    }

    #[test]
    fn chipnet_local_preflight_proves_parent_fee_and_journal_paths() {
        let (mut cfg, job, _secret, _public, _payout, journal) = preflight_fixture();
        cfg.set_network(MiningNetwork::Chipnet);
        cfg.set_payout(crate::config::CHIPNET_DONATION_ADDRESS.into())
            .unwrap();
        production_preflight_local(&cfg, &job, &journal, reward::MIN_RELAY_FEE_SATS_PER_KB)
            .unwrap();
        assert!(submission_journal_path(MiningNetwork::Chipnet)
            .ends_with("pending-reward-chipnet.json"));
        assert!(submission_journal_path(MiningNetwork::Mainnet).ends_with("pending-reward.json"));
    }

    // What: the node mempool gate runs the same way on Chipnet and mainnet:
    // skipped without a saved node, and a node's rejection stops the claim
    // on both.
    // Look here if: preflight_pending_transaction or node_endpoints changes.
    #[test]
    fn preflight_runs_the_same_gate_on_every_network() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let txid = "11".repeat(32);
        let server = {
            let txid = txid.clone();
            thread::spawn(move || {
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut request = [0u8; 4096];
                    let read = std::io::Read::read(&mut stream, &mut request).unwrap();
                    assert!(String::from_utf8_lossy(&request[..read]).contains("testmempoolaccept"));
                    let body = format!(
                        "{{\"result\":[{{\"txid\":\"{txid}\",\"allowed\":false,\"reject-reason\":\"dust\"}}],\"error\":null,\"id\":\"pickaxe\"}}"
                    );
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    std::io::Write::write_all(&mut stream, response.as_bytes()).unwrap();
                }
            })
        };
        for network in [MiningNetwork::Mainnet, MiningNetwork::Chipnet] {
            let mut cfg = RuntimeConfig::default();
            cfg.set_network(network);
            assert!(
                preflight_pending_transaction(&cfg, "PHOTON claim", &txid, "0200").is_ok(),
                "without a saved node there is no gate"
            );
            cfg.set_node_url(&format!("http://{address}")).unwrap();
            assert_eq!(cfg.node_endpoints(), [format!("http://{address}")]);
            let error =
                preflight_pending_transaction(&cfg, "PHOTON claim", &txid, "0200").unwrap_err();
            assert!(
                error.contains("rejected by native-node mempool preflight"),
                "{network:?}: {error}"
            );
        }
        server.join().unwrap();
    }

    #[test]
    fn live_fee_refresh_rounds_and_restamps_work_without_exceeding_the_covenant() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            for (method, result) in [
                ("server.version", serde_json::json!(["fee-test", "1.4.1"])),
                (
                    "mempool.get_info",
                    serde_json::json!({"mempoolminfee": "0.000011"}),
                ),
                (
                    "mempool.get_info",
                    serde_json::json!({"mempoolminfee": "0.000012"}),
                ),
                (
                    "mempool.get_info",
                    serde_json::json!({"mempoolminfee": "0.000013"}),
                ),
            ] {
                let request: serde_json::Value =
                    serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(request["method"], method);
                ws.send(tungstenite::Message::Text(
                    serde_json::json!({"id": request["id"], "result": result})
                        .to_string()
                        .into(),
                ))
                .unwrap();
            }
        });
        let mut session = ElectrumSession::connect_failover(&[url]).unwrap();
        let (cfg, job, _, _, _, journal) = preflight_fixture();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let mut next = job.clone();
        refresh_live_fee(&mut session, &cfg, &mut next).unwrap();
        assert_eq!(next.relay_fee_sats_per_kb, 1_100);
        refresh_live_fee(&mut session, &cfg, &mut next).unwrap(); // cached, no RPC
        assert_eq!(next.relay_fee_sats_per_kb, 1_100);
        let (changed, _) =
            prepare_generation_transition(&cfg, &job, &settlement, &next, |cfg, live| {
                preflight_live_job(cfg, live, Some(&journal), live.relay_fee_sats_per_kb)
            })
            .unwrap()
            .unwrap();
        assert!(changed.generation_id > cfg.generation_id);
        assert_eq!(job.relay_fee_sats_per_kb, 1_000);
        assert_eq!(
            reward::required_relay_fee_sats(629, next.relay_fee_sats_per_kb).unwrap(),
            692
        );
        for rate in [1_200, 1_300] {
            session.fee_policy.as_mut().unwrap().0 = Instant::now() - Duration::from_secs(31);
            refresh_live_fee(&mut session, &cfg, &mut next).unwrap();
            assert_eq!(next.relay_fee_sats_per_kb, rate);
            let result = preflight_live_job(&cfg, &next, Some(&journal), rate);
            if rate == 1_200 {
                result.unwrap();
            } else {
                assert!(result
                    .unwrap_err()
                    .contains("exceeds covenant spend budget"));
            }
        }
        server.join().unwrap();
    }

    #[test]
    fn live_fee_falls_back_only_for_an_unsupported_mempool_method() {
        for (field, value, fallback) in [
            (
                "error",
                serde_json::json!({"code": -32601, "message": "Method not found"}),
                true,
            ),
            (
                "error",
                serde_json::json!({"code": -32603, "message": "Internal error"}),
                false,
            ),
            ("result", serde_json::json!({}), false),
            (
                "result",
                serde_json::json!({"mempoolminfee": -0.000011}),
                false,
            ),
            ("result", serde_json::json!({"mempoolminfee": "NaN"}), false),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let server = thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                for (method, response_field, response) in [
                    (
                        "server.version",
                        "result",
                        serde_json::json!(["fee-test", "1.4.1"]),
                    ),
                    ("mempool.get_info", field, value),
                    ("blockchain.relayfee", "result", serde_json::json!(0.000011)),
                ]
                .into_iter()
                .take(if fallback { 3 } else { 2 })
                {
                    let request: serde_json::Value =
                        serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
                    assert_eq!(request["method"], method);
                    let mut reply = serde_json::json!({"id": request["id"]});
                    reply[response_field] = response;
                    ws.send(tungstenite::Message::Text(reply.to_string().into()))
                        .unwrap();
                }
            });
            let mut session = ElectrumSession::connect_failover(&[url]).unwrap();
            let (cfg, mut job, _, _, _, _) = preflight_fixture();
            let result = refresh_live_fee(&mut session, &cfg, &mut job);
            if fallback {
                result.unwrap();
                assert_eq!(job.relay_fee_sats_per_kb, 1_100);
            } else {
                assert!(result.is_err());
                assert!(session.fee_policy.is_none());
                assert_eq!(job.relay_fee_sats_per_kb, 1_000);
            }
            server.join().unwrap();
        }
    }

    // Tests
    // What: a claim refused as not final waits for the next block on the same
    // connection and is sent again with the same bytes; another claim taking
    // the baton resolves it as stale; a lost reply keeps the attempted and
    // unknown handling; a start with such a claim resolves it after a block,
    // ends on stop, and reads at most once a second while notices flood in.
    // Look here if: attempt_parent_only_submission, the not-final record or
    // BlockWait changes.

    /// The 80-byte header every scripted Fulcrum reply carries.
    const SCRIPTED_HEADER: &str = "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c";
    /// Fulcrum's answer to a claim whose baton is not confirmed yet.
    const FULCRUM_NOT_FINAL: &str =
        "the transaction was rejected by network rules.\n\nnon-BIP68-final (code 64)\n";
    /// A covenant commitment the indexer parser accepts for the live baton.
    const LISTED_COMMITMENT: &str =
        "000000000101010101010101010101010101010101010101010101010101010101010101";

    /// One scripted Fulcrum answer.
    enum Scripted {
        Result(serde_json::Value),
        Error(serde_json::Value),
        /// Answers, waits, then pushes a notice.
        ResultThenNotice(serde_json::Value, Duration, serde_json::Value),
        /// Drops the connection without an answer.
        Hangup,
    }

    type ScriptedLog = (Vec<(String, serde_json::Value)>, bool);

    /// Serves one WebSocket client through `script`. The handle returns each
    /// request's method and params, and whether anything connected again.
    fn scripted_fulcrum<F>(mut script: F) -> (String, thread::JoinHandle<ScriptedLog>)
    where
        F: FnMut(&str, &serde_json::Value) -> Scripted + Send + 'static,
    {
        use tungstenite::Message;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut requests = Vec::new();
            while let Ok(message) = ws.read() {
                let Message::Text(text) = message else {
                    continue;
                };
                let request: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
                let method = request["method"].as_str().unwrap().to_owned();
                requests.push((method.clone(), request["params"].clone()));
                let reply = |field: &str, value: serde_json::Value| {
                    let mut reply = serde_json::json!({"jsonrpc": "2.0", "id": request["id"]});
                    reply[field] = value;
                    Message::Text(format!("{reply}\n").into())
                };
                let sent = match script(&method, &request["params"]) {
                    Scripted::Result(result) => ws.send(reply("result", result)),
                    Scripted::Error(error) => ws.send(reply("error", error)),
                    Scripted::ResultThenNotice(result, delay, notice) => {
                        ws.send(reply("result", result)).and_then(|()| {
                            thread::sleep(delay);
                            ws.send(Message::Text(format!("{notice}\n").into()))
                        })
                    }
                    Scripted::Hangup => break,
                };
                if sent.is_err() {
                    break;
                }
            }
            drop(ws);
            listener.set_nonblocking(true).unwrap();
            (requests, listener.accept().is_ok())
        });
        (url, server)
    }

    fn scripted_header(height: u32) -> serde_json::Value {
        serde_json::json!({"height": height, "hex": SCRIPTED_HEADER})
    }

    fn block_notice(height: u32) -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "blockchain.headers.subscribe",
            "params": [scripted_header(height)],
        })
    }

    fn fulcrum_error(message: &str) -> serde_json::Value {
        serde_json::json!({"code": 1, "message": message})
    }

    fn unknown_transaction() -> serde_json::Value {
        serde_json::json!({
            "code": 2,
            "message": "No such mempool or blockchain transaction. Use gettransaction for wallet transactions.",
        })
    }

    /// The covenant's one baton as Fulcrum lists it.
    fn listed_baton(
        cfg: &RuntimeConfig,
        txid: &str,
        height: u32,
        value: u64,
        amount: u128,
        commitment: &str,
    ) -> serde_json::Value {
        serde_json::json!([{
            "tx_hash": txid,
            "tx_pos": 0,
            "height": height,
            "value": value,
            "token_data": {
                "category": cfg.token.photon_deployment(cfg.network).category_hex,
                "amount": amount.to_string(),
                "nft": {"capability": "mutable", "commitment": commitment},
            },
        }])
    }

    fn methods(requests: &[(String, serde_json::Value)]) -> Vec<&str> {
        requests.iter().map(|(method, _)| method.as_str()).collect()
    }

    fn broadcasts(requests: &[(String, serde_json::Value)]) -> Vec<serde_json::Value> {
        requests
            .iter()
            .filter(|(method, _)| method == "blockchain.transaction.broadcast")
            .map(|(_, params)| params[0].clone())
            .collect()
    }

    /// A journaled Chipnet direct claim for the miner, signed as a GPU winner
    /// is, for the job at `job.height`.
    fn direct_claim_fixture() -> (RuntimeConfig, LiveJob, PendingSubmission, PathBuf) {
        use num_bigint::BigUint;
        let network = MiningNetwork::Chipnet;
        let (mut cfg, mut job, _, _, _, journal) = preflight_fixture();
        cfg.network = network;
        cfg.payout_address = crate::config::reprefix_p2pkh_payout(TEST_PAYOUT, network).unwrap();
        job.age = 1;
        let mut target = (BigUint::from(1u32) << 253u32).to_bytes_le();
        target.resize(32, 0);
        job.target_le_hex = hex::encode(target);
        let deployment = cfg.token.photon_deployment(network);
        let payout = cfg
            .token
            .fee_policy(network)
            .payouts(network, &cfg.payout_address)
            .unwrap()[crate::donation::Recipient::Miner as usize]
            .clone();
        let secret = [1u8; 32]; // Synthetic offline signer, never a reward key.
        let public = secp256k1::PublicKey::from_secret_key(
            &secp256k1::SecretKey::from_secret_bytes(secret).unwrap(),
        )
        .serialize();
        let context = tx::ReferenceJobContext {
            prev_txid: job.baton_txid.clone(),
            prev_vout: job.baton_vout,
            age: job.age,
            target_le_hex: job.target_le_hex.clone(),
            contract_value_sats: job.baton_value_sats,
            relay_fee_sats_per_kb: job.relay_fee_sats_per_kb,
            contract_token_amount: job.token_amount,
            reward_raw: job.reward_raw,
        };
        let winner = (0..1024)
            .find_map(|nonce| {
                let message = tx::photon_message_sha256(nonce, &job.target_le_hex).unwrap();
                let signature = crate::crypto::bch_schnorr_sign(&secret, &message).unwrap();
                tx::apply_reference_signature_for_deployment(
                    &context,
                    &payout,
                    &hex::encode(public),
                    nonce,
                    &hex::encode(signature),
                    deployment,
                )
                .ok()
                .map(|transaction| VerifiedWinner {
                    generation_id: cfg.generation_id,
                    height: job.height,
                    baton_txid: job.baton_txid.clone(),
                    baton_vout: job.baton_vout,
                    job_reward_raw: job.reward_raw,
                    nonce,
                    public_key: public,
                    signature,
                    digest: crate::search::hash256(&transaction),
                    transaction,
                    payout: None,
                })
            })
            .expect("a nonce the covenant accepts");
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        production_preflight_local(&cfg, &job, &journal, 1_000).unwrap();
        let pending =
            prepare_submission_for_network(&winner, &cfg, &job, &settlement, &journal).unwrap();
        assert!(pending.is_direct());
        (cfg, job, pending, journal)
    }

    fn connect_scripted(cfg: &RuntimeConfig, url: String) -> ElectrumSession {
        ElectrumSession::connect_failover_for_deployment(
            &[url],
            cfg.token.photon_deployment(cfg.network),
        )
        .unwrap()
    }

    #[test]
    fn only_a_not_final_answer_from_every_server_is_a_refusal() {
        let fulcrum = format!("rpc error: {}", fulcrum_error(FULCRUM_NOT_FINAL));
        let node = r#"rpc error: {"code":-26,"message":"non-BIP68-final (code 64)"}"#;
        for refused in [
            fulcrum.as_str(),
            node,
            r#"rpc error: {"code":-26,"message":"bad-txns-nonfinal, non-final transaction (code 64)"}"#,
            r#"rpc error: {"code":-26,"message":"non-final"}"#,
            r#"rpc error: "non-BIP68-final""#,
            "All node sendrawtransaction failed (ban-safe):\nhttp://***@127.0.0.1:8332: rpc error: {\"code\":-26,\"message\":\"non-BIP68-final (code 64)\"}\nhttp://10.0.0.2:8332: rpc error: {\"code\":-26,\"message\":\"non-BIP68-final (code 64)\"}",
        ] {
            assert!(refused_as_not_final(refused), "{refused}");
        }
        for unknown in [
            "transport: socket closed",
            "transport: read: non-BIP68-final",
            "timeout: rpc waiting for id=7 (blockchain.transaction.broadcast)",
            "non-BIP68-final",
            r#"rpc error: {"code":1,"message":"txn-mempool-conflict (code 18)"}"#,
            r#"rpc error: {"code":1,"message":"bad-txns-inputs-missingorspent"}"#,
            r#"rpc error: {"code":1,"message":"txn-already-known"}"#,
            "rpc error: not json non-BIP68-final",
            "All node sendrawtransaction failed (ban-safe):\nhttp://127.0.0.1:8332: rpc error: {\"code\":-26,\"message\":\"non-BIP68-final (code 64)\"}\nhttp://10.0.0.2:8332: connect: connection refused",
            "All node sendrawtransaction failed (ban-safe):\n",
        ] {
            assert!(!refused_as_not_final(unknown), "{unknown}");
        }

        // With a fallback, both sources must refuse; one lost reply makes the
        // outcome unknown whichever source went first.
        let refusal = || Err::<String, String>(fulcrum.clone());
        let down = || Err::<String, String>("connect: connection refused".into());
        for source in [JobSource::Fulcrum, JobSource::Node] {
            assert!(
                broadcast_with_preference(source, true, refusal, refusal)
                    .unwrap_err()
                    .not_final
            );
            assert!(
                !broadcast_with_preference(source, true, refusal, down)
                    .unwrap_err()
                    .not_final
            );
            assert!(
                !broadcast_with_preference(source, true, down, refusal)
                    .unwrap_err()
                    .not_final
            );
        }
        let alone = broadcast_with_preference(JobSource::Fulcrum, false, refusal, || {
            panic!("no node is configured")
        })
        .unwrap_err();
        assert!(alone.not_final);
        assert_eq!(alone.message, fulcrum);
    }

    #[test]
    fn a_node_mempool_check_refusing_a_claim_as_not_final_is_told_apart() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let txid = "11".repeat(32);
        let server = {
            let txid = txid.clone();
            thread::spawn(move || {
                for reason in ["non-BIP68-final", "dust"] {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut request = [0u8; 4096];
                    let read = std::io::Read::read(&mut stream, &mut request).unwrap();
                    assert!(String::from_utf8_lossy(&request[..read]).contains("testmempoolaccept"));
                    let body = format!(
                        "{{\"result\":[{{\"txid\":\"{txid}\",\"allowed\":false,\"reject-reason\":\"{reason}\"}}],\"error\":null,\"id\":\"pickaxe\"}}"
                    );
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    std::io::Write::write_all(&mut stream, response.as_bytes()).unwrap();
                }
            })
        };
        let mut cfg = RuntimeConfig::default();
        cfg.set_network(MiningNetwork::Chipnet);
        cfg.set_node_url(&format!("http://{address}")).unwrap();
        let refusal = preflight_not_final(&cfg, "PHOTON parent", &txid, "0200")
            .unwrap()
            .expect("a not-final refusal");
        assert!(refusal.contains("non-BIP68-final"), "{refusal}");
        let error = preflight_not_final(&cfg, "PHOTON parent", &txid, "0200").unwrap_err();
        assert!(error.contains("dust"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn the_not_final_record_names_its_parent_and_goes_with_the_journal() {
        let (cfg, job, secret, public, mining_payout, journal) = preflight_fixture();
        let record = PendingSubmission::parent_not_final_path(&journal);
        // A record left by an earlier claim does not survive a new journal.
        fs::write(&record, format!("{} 7\n", "aa".repeat(32))).unwrap();
        let settlement = SettlementState::new(cfg.generation_id, &job).unwrap();
        let winner = signed_winner(cfg.generation_id, &job, &mining_payout);
        let pending = prepare_pending_submission(
            &winner,
            &cfg,
            &job,
            &secret,
            &public,
            &settlement,
            &journal,
        )
        .unwrap();
        assert!(!record.exists());
        assert_eq!(pending.parent_not_final(&journal).unwrap(), None);

        pending.mark_parent_not_final(&journal, 1_000).unwrap();
        assert_eq!(pending.parent_not_final(&journal).unwrap(), Some(1_000));
        pending.mark_parent_not_final(&journal, 1_001).unwrap();
        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            format!("{} 1001\n", pending.parent_txid)
        );
        let restarted = PendingSubmission::load(&journal).unwrap().unwrap();
        assert_eq!(restarted.parent_not_final(&journal).unwrap(), Some(1_001));
        // The attempted marker keeps its own meaning and format.
        assert!(!pending.parent_attempted(&journal).unwrap());

        // Another parent's record, or one that cannot be read, allows nothing.
        for other in [
            format!("{} 1001\n", "aa".repeat(32)),
            "unreadable".into(),
            format!("{} next\n", pending.parent_txid),
            format!("{} 1001 1002\n", pending.parent_txid),
        ] {
            fs::write(&record, other).unwrap();
            assert_eq!(pending.parent_not_final(&journal).unwrap(), None);
        }

        pending.mark_parent_not_final(&journal, 1_002).unwrap();
        PendingSubmission::clear_parent_not_final(&journal).unwrap();
        assert!(!record.exists());
        PendingSubmission::clear_parent_not_final(&journal).unwrap();
        pending.mark_parent_not_final(&journal, 1_002).unwrap();
        PendingSubmission::remove(&journal).unwrap();
        assert!(!record.exists());
        assert!(!journal.exists());
    }

    #[test]
    fn a_claim_waiting_for_a_block_reads_once_a_second_on_notices_and_once_per_recheck_without() {
        let start = Instant::now();
        let tick = Duration::from_millis(100);
        for (notices, expected) in [(false, 120), (true, 3_600)] {
            let mut wait = BlockWait::after_attempt(start, PHOTON_WATCHED_RECHECK);
            let mut tries = 0u32;
            let mut now = start;
            while now < start + Duration::from_secs(3_600) {
                now += tick;
                if notices {
                    wait.notice(now);
                }
                if wait.due(now) {
                    tries += 1;
                    wait = BlockWait::after_attempt(now, PHOTON_WATCHED_RECHECK);
                }
            }
            assert!(
                (expected - 1..=expected).contains(&tries),
                "notices={notices}: {tries} tries in an hour"
            );
        }
        let mut wait = BlockWait::after_attempt(start, PHOTON_WATCHED_RECHECK);
        assert!(!wait.due(start + Duration::from_secs(29)));
        wait.notice(start + Duration::from_millis(300));
        assert_eq!(wait.next_attempt, start + NOTICE_REFRESH_GAP);
        wait.notice(start + Duration::from_secs(5));
        assert_eq!(wait.next_attempt, start + NOTICE_REFRESH_GAP);
        let node = BlockWait::after_attempt(start, PHOTON_STATE_RECHECK);
        assert!(node.due(start + PHOTON_STATE_RECHECK));
        assert!(!sleep_unless_stopped(Duration::from_secs(60), &|| true));
    }

    #[test]
    fn a_claim_refused_as_not_final_is_sent_again_after_the_next_block_on_the_same_connection() {
        let (cfg, job, pending, journal) = direct_claim_fixture();
        let parent_hex = pending.parent_hex.clone();
        let parent_txid = pending.parent_txid.clone();
        let baton = listed_baton(
            &cfg,
            &job.baton_txid,
            0,
            job.baton_value_sats,
            job.token_amount,
            LISTED_COMMITMENT,
        );
        let mut height = job.height;
        let mut sends = 0;
        let mut headers_since_refusal = None;
        let (url, server) = scripted_fulcrum(move |method, params| match method {
            "server.version" => Scripted::Result(serde_json::json!(["Fulcrum 1.12.0", "1.5"])),
            "blockchain.transaction.broadcast" => {
                assert_eq!(params[0], parent_hex.as_str(), "only the journaled bytes");
                sends += 1;
                if sends == 1 {
                    headers_since_refusal = Some(0);
                    Scripted::Error(fulcrum_error(FULCRUM_NOT_FINAL))
                } else {
                    Scripted::Result(serde_json::json!(parent_txid))
                }
            }
            "blockchain.transaction.get" => Scripted::Error(unknown_transaction()),
            "blockchain.scripthash.subscribe" => Scripted::Result(serde_json::Value::Null),
            "blockchain.scripthash.listunspent" => Scripted::Result(baton.clone()),
            "blockchain.headers.subscribe" => {
                let header = scripted_header(height);
                match headers_since_refusal.as_mut() {
                    // The read after the refusal ends; a block follows.
                    Some(seen) if *seen == 1 => {
                        headers_since_refusal = None;
                        height += 1;
                        Scripted::ResultThenNotice(
                            header,
                            Duration::from_millis(300),
                            block_notice(height),
                        )
                    }
                    Some(seen) => {
                        *seen += 1;
                        Scripted::Result(header)
                    }
                    None => Scripted::Result(header),
                }
            }
            other => panic!("unexpected {other}"),
        });
        let mut session = connect_scripted(&cfg, url);
        let unindexed = UnindexedSpends::default();
        let context = ClaimContext {
            unindexed: &unindexed,
            live: &job,
            relay: None,
        };
        let started = Instant::now();
        let first =
            attempt_pending_submission(&mut session, &cfg, &pending, &journal, Some(context))
                .unwrap();
        assert!(
            matches!(first, SubmissionAttempt::AwaitingBlock(at) if at == job.height),
            "a refusal is an answer, not a reason to reconnect"
        );
        assert!(pending.parent_attempted(&journal).unwrap());
        assert_eq!(
            pending.parent_not_final(&journal).unwrap(),
            Some(job.height)
        );

        // The session waits for the block notice; a 60 s recheck shows the
        // notice, not the timer, brought the next try.
        let wait = BlockWait::after_attempt(Instant::now(), Duration::from_secs(60));
        assert!(wait_for_claim_retry(&mut session, wait, job.height, &|| false).unwrap());
        let second =
            attempt_pending_submission(&mut session, &cfg, &pending, &journal, Some(context))
                .unwrap();
        let SubmissionAttempt::Complete(successor) = second else {
            panic!("the claim is accepted after the block");
        };
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(successor.baton_txid, pending.parent_txid);
        assert_eq!(successor.height, job.height + 1);
        assert!(pending.parent_accepted(&journal).unwrap());
        assert_eq!(pending.parent_not_final(&journal).unwrap(), None);
        resolve_confirmed_submission(&pending, &successor, &journal).unwrap();
        assert!(!PendingSubmission::parent_not_final_path(&journal).exists());

        drop(session);
        let (requests, reconnected) = server.join().unwrap();
        assert!(!reconnected);
        assert_eq!(
            broadcasts(&requests),
            vec![serde_json::json!(pending.parent_hex); 2]
        );
        assert_eq!(
            methods(&requests),
            [
                "server.version",
                "blockchain.transaction.broadcast",
                "blockchain.transaction.get",
                "blockchain.scripthash.subscribe",
                "blockchain.headers.subscribe",
                "blockchain.scripthash.listunspent",
                "blockchain.headers.subscribe",
                // Nothing while the claim waits for the block.
                "blockchain.transaction.get",
                "blockchain.headers.subscribe",
                "blockchain.scripthash.listunspent",
                "blockchain.headers.subscribe",
                "blockchain.transaction.broadcast",
            ]
        );
        fs::remove_file(ResolvedSubmission::path(&journal)).unwrap();
    }

    #[test]
    fn a_claim_waiting_for_a_block_resolves_stale_when_another_claim_takes_the_baton() {
        let (cfg, job, pending, journal) = direct_claim_fixture();
        let deployment = cfg.token.photon_deployment(cfg.network);
        let ours = listed_baton(
            &cfg,
            &job.baton_txid,
            0,
            job.baton_value_sats,
            job.token_amount,
            LISTED_COMMITMENT,
        );
        let theirs = listed_baton(
            &cfg,
            &"44".repeat(32),
            0,
            job.baton_value_sats - 1_500,
            job.token_amount - job.reward_raw,
            LISTED_COMMITMENT,
        );
        let covenant_notice = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "blockchain.scripthash.subscribe",
            "params": [deployment.script_hash_hex, "status"],
        });
        let mut taken = false;
        let mut headers = 0;
        let (url, server) = scripted_fulcrum(move |method, _| match method {
            "server.version" => Scripted::Result(serde_json::json!(["Fulcrum 1.12.0", "1.5"])),
            "blockchain.transaction.broadcast" => Scripted::Error(fulcrum_error(FULCRUM_NOT_FINAL)),
            "blockchain.transaction.get" => Scripted::Error(unknown_transaction()),
            "blockchain.scripthash.subscribe" => Scripted::Result(serde_json::Value::Null),
            "blockchain.headers.subscribe" => {
                headers += 1;
                let header = scripted_header(if taken { job.height + 1 } else { job.height });
                if headers == 2 {
                    // The first read ends; a block follows with another
                    // miner's claim on the baton.
                    taken = true;
                    Scripted::ResultThenNotice(
                        header,
                        Duration::from_millis(300),
                        covenant_notice.clone(),
                    )
                } else {
                    Scripted::Result(header)
                }
            }
            "blockchain.scripthash.listunspent" => {
                Scripted::Result(if taken { theirs.clone() } else { ours.clone() })
            }
            other => panic!("unexpected {other}"),
        });
        let mut session = connect_scripted(&cfg, url);
        let unindexed = UnindexedSpends::default();
        let context = ClaimContext {
            unindexed: &unindexed,
            live: &job,
            relay: None,
        };
        let first =
            attempt_pending_submission(&mut session, &cfg, &pending, &journal, Some(context))
                .unwrap();
        assert!(matches!(first, SubmissionAttempt::AwaitingBlock(_)));
        let wait = BlockWait::after_attempt(Instant::now(), Duration::from_secs(60));
        assert!(wait_for_claim_retry(&mut session, wait, job.height, &|| false).unwrap());
        let second =
            attempt_pending_submission(&mut session, &cfg, &pending, &journal, Some(context))
                .unwrap();
        let SubmissionAttempt::StaleUnbroadcast(fresh) = second else {
            panic!("another claim spent the baton");
        };
        assert_eq!(fresh.baton_txid, "44".repeat(32));
        resolve_stale_submission(&pending, &fresh, &journal).unwrap();
        let resolved = ResolvedSubmission::load(&journal).unwrap().unwrap();
        assert_eq!(resolved.reason, "conflicted");
        assert!(!journal.exists());
        assert!(!PendingSubmission::parent_not_final_path(&journal).exists());

        drop(session);
        let (requests, reconnected) = server.join().unwrap();
        assert!(!reconnected);
        assert_eq!(
            broadcasts(&requests).len(),
            1,
            "never sent after the baton moved"
        );
        fs::remove_file(ResolvedSubmission::path(&journal)).unwrap();
    }

    #[test]
    fn a_lost_reply_to_a_claim_keeps_the_attempted_and_unknown_handling() {
        let (cfg, job, pending, journal) = direct_claim_fixture();
        let baton = listed_baton(
            &cfg,
            &job.baton_txid,
            0,
            job.baton_value_sats,
            job.token_amount,
            LISTED_COMMITMENT,
        );
        let unindexed = UnindexedSpends::default();
        let context = ClaimContext {
            unindexed: &unindexed,
            live: &job,
            relay: None,
        };
        let serve = |height: u32, hangup_on_send: bool| {
            let baton = baton.clone();
            scripted_fulcrum(move |method, _| match method {
                "server.version" => Scripted::Result(serde_json::json!(["Fulcrum 1.12.0", "1.5"])),
                "blockchain.transaction.broadcast" if hangup_on_send => Scripted::Hangup,
                "blockchain.transaction.get" => Scripted::Error(unknown_transaction()),
                "blockchain.scripthash.subscribe" => Scripted::Result(serde_json::Value::Null),
                "blockchain.headers.subscribe" => Scripted::Result(scripted_header(height)),
                "blockchain.scripthash.listunspent" => Scripted::Result(baton.clone()),
                other => panic!("unexpected {other}"),
            })
        };

        // The first send's reply is lost.
        let (url, server) = serve(job.height, true);
        let mut session = connect_scripted(&cfg, url);
        let error =
            attempt_pending_submission(&mut session, &cfg, &pending, &journal, Some(context))
                .err()
                .expect("a lost reply is not an answer");
        assert!(
            error.contains("transport") || error.contains("timeout"),
            "{error}"
        );
        drop(session);
        server.join().unwrap();
        assert!(pending.parent_attempted(&journal).unwrap());
        assert_eq!(pending.parent_not_final(&journal).unwrap(), None);

        // A refused claim whose resend after a block loses its reply is
        // attempted and unknown again: the record goes before the send.
        PendingSubmission::remove(&journal).unwrap();
        pending.persist_new(&journal).unwrap();
        pending.mark_parent_attempted(&journal).unwrap();
        pending.mark_parent_not_final(&journal, job.height).unwrap();
        let (url, server) = serve(job.height + 1, true);
        let mut session = connect_scripted(&cfg, url);
        assert!(
            attempt_pending_submission(&mut session, &cfg, &pending, &journal, Some(context))
                .is_err()
        );
        drop(session);
        let (requests, _) = server.join().unwrap();
        assert_eq!(broadcasts(&requests).len(), 1);
        assert!(pending.parent_attempted(&journal).unwrap());
        assert_eq!(pending.parent_not_final(&journal).unwrap(), None);

        // On a new connection the claim is never sent again, in a session or
        // at a start, and the start fails at once as before.
        let (url, server) = serve(job.height + 2, false);
        let mut session = connect_scripted(&cfg, url);
        let error =
            attempt_pending_submission(&mut session, &cfg, &pending, &journal, Some(context))
                .err()
                .unwrap();
        assert!(
            error.contains("awaiting authoritative acceptance"),
            "{error}"
        );
        let started = Instant::now();
        let error = resolve_pending_until_stopped(
            &mut session,
            &cfg,
            &journal,
            Duration::from_secs(60),
            &|| false,
        )
        .unwrap_err();
        assert!(
            error.contains("awaiting authoritative acceptance"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        drop(session);
        let (requests, reconnected) = server.join().unwrap();
        assert!(!reconnected);
        assert!(broadcasts(&requests).is_empty());
        assert!(journal.exists());
        PendingSubmission::remove(&journal).unwrap();
    }

    #[test]
    fn a_start_with_a_claim_refused_as_not_final_resolves_it_after_the_next_block() {
        let (cfg, job, pending, journal) = direct_claim_fixture();
        // A previous session sent the claim and recorded the refusal.
        pending.mark_parent_attempted(&journal).unwrap();
        pending.mark_parent_not_final(&journal, job.height).unwrap();
        let ours = listed_baton(
            &cfg,
            &job.baton_txid,
            0,
            job.baton_value_sats,
            job.token_amount,
            LISTED_COMMITMENT,
        );
        let successor = successor_live_job(&pending, &job, &cfg).unwrap();
        let accepted = listed_baton(
            &cfg,
            &successor.baton_txid,
            0,
            successor.baton_value_sats,
            successor.token_amount,
            &successor.commitment_hex,
        );
        let parent_hex = pending.parent_hex.clone();
        let parent_txid = pending.parent_txid.clone();
        let mut height = job.height;
        let mut headers = 0;
        let mut sent = false;
        let (url, server) = scripted_fulcrum(move |method, params| match method {
            "server.version" => Scripted::Result(serde_json::json!(["Fulcrum 1.12.0", "1.5"])),
            "blockchain.transaction.broadcast" => {
                assert_eq!(params[0], parent_hex.as_str());
                sent = true;
                Scripted::Result(serde_json::json!(parent_txid))
            }
            "blockchain.transaction.get" => Scripted::Error(unknown_transaction()),
            "blockchain.scripthash.subscribe" => Scripted::Result(serde_json::Value::Null),
            "blockchain.scripthash.listunspent" => {
                Scripted::Result(if sent { accepted.clone() } else { ours.clone() })
            }
            "blockchain.headers.subscribe" => {
                headers += 1;
                let header = scripted_header(height);
                if headers == 2 {
                    // The start's first read ends; a block follows.
                    height += 1;
                    Scripted::ResultThenNotice(
                        header,
                        Duration::from_millis(300),
                        block_notice(height),
                    )
                } else {
                    Scripted::Result(header)
                }
            }
            other => panic!("unexpected {other}"),
        });
        let mut session = connect_scripted(&cfg, url);
        let started = Instant::now();
        resolve_pending_until_stopped(
            &mut session,
            &cfg,
            &journal,
            Duration::from_secs(60),
            &|| false,
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(!journal.exists());
        assert!(!PendingSubmission::parent_not_final_path(&journal).exists());
        let resolved = ResolvedSubmission::load(&journal).unwrap().unwrap();
        assert_eq!(resolved.reason, "confirmed");
        assert_eq!(resolved.observed_baton_txid, pending.parent_txid);
        drop(session);
        let (requests, reconnected) = server.join().unwrap();
        assert!(!reconnected);
        assert_eq!(
            broadcasts(&requests),
            vec![serde_json::json!(pending.parent_hex)]
        );
        fs::remove_file(ResolvedSubmission::path(&journal)).unwrap();
    }

    #[test]
    fn a_start_waiting_for_a_block_ends_on_stop_and_reads_at_most_once_a_second() {
        let (cfg, job, pending, journal) = direct_claim_fixture();
        pending.mark_parent_attempted(&journal).unwrap();
        pending.mark_parent_not_final(&journal, job.height).unwrap();
        let baton = listed_baton(
            &cfg,
            &job.baton_txid,
            0,
            job.baton_value_sats,
            job.token_amount,
            LISTED_COMMITMENT,
        );
        // No block comes, but the server pushes a notice after every answer.
        let (url, server) = scripted_fulcrum(move |method, _| {
            let result = match method {
                "server.version" => serde_json::json!(["Fulcrum 1.12.0", "1.5"]),
                "blockchain.transaction.get" => return Scripted::Error(unknown_transaction()),
                "blockchain.scripthash.subscribe" => serde_json::Value::Null,
                "blockchain.headers.subscribe" => scripted_header(job.height),
                "blockchain.scripthash.listunspent" => baton.clone(),
                other => panic!("unexpected {other}"),
            };
            Scripted::ResultThenNotice(result, Duration::ZERO, block_notice(job.height))
        });
        let mut session = connect_scripted(&cfg, url);
        let started = Instant::now();
        let stop_at = started + Duration::from_millis(2_500);
        let error = resolve_pending_until_stopped(
            &mut session,
            &cfg,
            &journal,
            Duration::from_secs(60),
            &|| Instant::now() >= stop_at,
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(error.contains("stopped"), "{error}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        // The journal and both records stay for the next start.
        assert!(journal.exists());
        assert!(pending.parent_attempted(&journal).unwrap());
        assert_eq!(
            pending.parent_not_final(&journal).unwrap(),
            Some(job.height)
        );
        drop(session);
        let (requests, _) = server.join().unwrap();
        assert!(broadcasts(&requests).is_empty(), "no block, nothing sent");
        let tries = requests
            .iter()
            .filter(|(method, _)| method == "blockchain.transaction.get")
            .count();
        assert!((2..=4).contains(&tries), "{tries} tries in {elapsed:?}");
        // version, then per try one lookup and one three-call read (plus one
        // covenant subscription).
        assert_eq!(requests.len(), 2 + tries * 4);
        PendingSubmission::remove(&journal).unwrap();
    }

    #[test]
    fn a_claim_waiting_for_a_block_on_a_node_reads_only_the_tip_once_per_recheck() {
        const AT_REFUSAL: usize = 10;
        let job = live_job();
        let refused_at = job.height;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // The node answers each call on its own connection; the block comes
        // after ten reads at the refusal height.
        let node = thread::spawn(move || {
            let mut methods = Vec::new();
            for call in 0..=AT_REFUSAL {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 4096];
                let read = std::io::Read::read(&mut stream, &mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let body: serde_json::Value =
                    serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
                methods.push(body["method"].as_str().unwrap().to_owned());
                let height = refused_at + u32::from(call == AT_REFUSAL);
                let body = format!("{{\"result\":{height},\"error\":null,\"id\":\"pickaxe\"}}");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                std::io::Write::write_all(&mut stream, response.as_bytes()).unwrap();
            }
            listener.set_nonblocking(true).unwrap();
            (methods, listener.accept().is_ok())
        });
        let deployment =
            crate::config::MiningToken::Photon.photon_deployment(MiningNetwork::Chipnet);
        let mut session = ElectrumSession::node_for_test(
            crate::node::NativePhotonSession::unverified_for_test(&url, deployment, &job),
            deployment,
        );
        assert_eq!(not_final_recheck(&session), PHOTON_STATE_RECHECK);
        // The node cadence, shortened so the test runs in about two seconds.
        let recheck = Duration::from_millis(200);
        let started = Instant::now();
        let wait = BlockWait::after_attempt(started, recheck);
        assert!(wait_for_claim_retry(&mut session, wait, refused_at, &|| false).unwrap());
        let elapsed = started.elapsed();
        let (methods, more) = node.join().unwrap();
        assert!(!more, "no call after the tip passed the refusal");
        assert_eq!(methods, vec!["getblockcount"; AT_REFUSAL + 1]);
        // One tip read per recheck: eleven reads take eleven rechecks.
        assert!(elapsed >= recheck * 10, "{elapsed:?}");
        assert!(elapsed < recheck * 30, "{elapsed:?}");
    }
}
