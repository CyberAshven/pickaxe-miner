//! Native BCH node JSON-RPC (bitcoind/BCHN-style).
//! Ban-safe: sequential endpoint tries + backoff; no parallel fan-out.
//! Native PHOTON reconstruction is available for equivalence checks, including
//! bounded unconfirmed-baton continuation. Runtime routing stays on Fulcrum
//! until the native capability is explicitly promoted after equivalence review.

pub(crate) use crate::fee::bch_value_to_sats;
#[cfg(test)]
use crate::fee::decimal_bch_to_sats;

use crate::electrum::{ElectrumSession, LiveJob, LiveStateSnapshot};
use crate::protocol::{derive_photon_state, PhotonDeployment};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

mod bchd;
#[cfg(feature = "node-capnp")]
mod capnp;
#[cfg(feature = "node-grpc")]
mod grpc;
pub mod interface;
#[cfg(any(feature = "node-grpc", feature = "node-capnp", test))]
mod knuth;
#[cfg(any(feature = "node-grpc", feature = "node-capnp"))]
mod session;
mod wire;

const NODE_RPC_USER_ENV: &str = "PICKAXE_NODE_RPC_USER";
const NODE_RPC_PASSWORD_ENV: &str = "PICKAXE_NODE_RPC_PASSWORD";
/// A node cookie file in a place Pickaxe does not look by itself.
const NODE_RPC_COOKIE_ENV: &str = "PICKAXE_NODE_RPC_COOKIE";
/// The node answered HTTP 401: it wants a user and password, or a cookie
/// Pickaxe could not read.
pub const NODE_RPC_LOGIN_REFUSED: &str = "the node refused the RPC login";

/// Probe node RPC with `getblockchaininfo` (or `getblockcount` fallback).
pub fn connect_failover(endpoints: &[String]) -> Result<(String, Value), String> {
    if endpoints.is_empty() {
        return Err(
            "no native node endpoints -- set `node http://127.0.0.1:8332` (Start9 etc.)".into(),
        );
    }
    let mut failures = Vec::new();
    let mut backoff_ms: u64 = 400;
    for (i, url) in endpoints.iter().enumerate() {
        if i > 0 {
            thread::sleep(Duration::from_millis(backoff_ms));
            backoff_ms = (backoff_ms.saturating_mul(2)).min(8_000);
        }
        match rpc_call(url, "getblockchaininfo", json!([])) {
            Ok(v) => return Ok((redact_url(url), v)),
            Err(e1) => match rpc_call(url, "getblockcount", json!([])) {
                Ok(v) => return Ok((redact_url(url), v)),
                Err(e2) => failures.push(format!("{}: {e1} | {e2}", redact_url(url))),
            },
        }
    }
    Err(format!(
        "All native node endpoints failed (sequential, ban-safe):\n{}",
        failures.join("\n")
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayPolicy {
    /// Effective mempool admission floor reported by BCHN, in satoshis per kB.
    pub mempool_min_fee_sats_per_kb: u64,
}

/// Read the active BCHN mempool fee floor from the configured native node.
///
/// BCHN reports `mempoolminfee` in BCH/kB and defines it as the maximum of
/// `minrelaytxfee` and the current dynamic mempool minimum. Keep the same
/// sequential/backoff behavior as the other native-node operations.
pub fn fetch_relay_policy(endpoints: &[String]) -> Result<(String, RelayPolicy), String> {
    if endpoints.is_empty() {
        return Err("no native node endpoints configured for relay-policy preflight".into());
    }

    let mut failures = Vec::new();
    let mut backoff_ms: u64 = 400;
    for (i, url) in endpoints.iter().enumerate() {
        if i > 0 {
            thread::sleep(Duration::from_millis(backoff_ms));
            backoff_ms = (backoff_ms.saturating_mul(2)).min(8_000);
        }
        match rpc_call(url, "getmempoolinfo", json!([])) {
            Ok(value) => {
                let parsed = value
                    .get("mempoolminfee")
                    .ok_or_else(|| "getmempoolinfo omitted mempoolminfee".to_string())
                    .and_then(bch_value_to_sats);
                match parsed {
                    Ok(mempool_min_fee_sats_per_kb) => {
                        return Ok((
                            redact_url(url),
                            RelayPolicy {
                                mempool_min_fee_sats_per_kb,
                            },
                        ));
                    }
                    Err(error) => failures.push(format!("{}: {error}", redact_url(url))),
                }
            }
            Err(error) => failures.push(format!("{}: {error}", redact_url(url))),
        }
    }

    Err(format!(
        "All native node relay-policy RPCs failed (sequential, ban-safe):\n{}",
        failures.join("\n")
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativePhotonBaton {
    txid: String,
    vout: u32,
    height: u32,
    value_sats: u64,
    commitment_hex: String,
    token_amount: u128,
}

const MAX_NATIVE_PHOTON_MEMPOOL_BOOTSTRAP_CANDIDATES: usize = 2_048;
const MAX_NATIVE_PHOTON_MEMPOOL_DESCENDANT_DEPTH: usize = 64;

struct NativePhotonBootstrap {
    snapshot: LiveStateSnapshot,
    baton: NativePhotonBaton,
}

pub struct NativePhotonSession {
    url: String,
    deployment: PhotonDeployment,
    baton: NativePhotonBaton,
    snapshot: LiveStateSnapshot,
}

/// Reconstruct the PHOTON live state from BCHN's native UTXO/token RPCs.
///
/// `scantxoutset` bootstraps the confirmed baton, then the mempool is used
/// only when that baton has already been spent by an unconfirmed successor.
/// With a node configured, this is the miner's job source
/// (`ElectrumSession::connect_node_failover`); the Fulcrum path is the
/// fallback, and proves a node it routes to as before.
impl NativePhotonSession {
    pub fn endpoint(&self) -> &str {
        &self.url
    }

    /// Connects to a native node using the configured failover order.
    pub fn connect_failover(
        endpoints: &[String],
        deployment: &PhotonDeployment,
    ) -> Result<Self, String> {
        if endpoints.is_empty() {
            return Err("no native node endpoints configured for PHOTON state".into());
        }

        let mut failures = Vec::new();
        let mut backoff_ms: u64 = 400;
        for (index, url) in endpoints.iter().enumerate() {
            if index > 0 {
                thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms.saturating_mul(2)).min(8_000);
            }
            match bootstrap_native_photon(url, deployment) {
                Ok(bootstrap) => {
                    return Ok(Self {
                        url: url.clone(),
                        deployment: *deployment,
                        baton: bootstrap.baton,
                        snapshot: bootstrap.snapshot,
                    });
                }
                Err(error) => failures.push(format!("{}: {error}", redact_url(url))),
            }
        }

        Err(format!(
            "All native node PHOTON-state RPCs failed (sequential, ban-safe):\n{}",
            failures.join("\n")
        ))
    }

    /// Connects from a baton already known (the job being mined, or a
    /// Fulcrum server's answer at start, which the node checks), so the UTXO
    /// set is scanned only when that baton and its successor are both lost.
    pub fn resume(
        endpoints: &[String],
        deployment: &PhotonDeployment,
        job: &LiveJob,
    ) -> Result<Self, String> {
        if endpoints.is_empty() {
            return Err("no native node endpoints configured for PHOTON state".into());
        }
        let mut failures = Vec::new();
        for url in endpoints {
            let mut session = Self {
                url: url.clone(),
                deployment: *deployment,
                baton: baton_from_live_job(job),
                snapshot: LiveStateSnapshot {
                    tip_hash: job.tip_hash.clone(),
                    job: job.clone(),
                },
            };
            match session.refresh() {
                Ok(_) => return Ok(session),
                Err(error) => failures.push(format!("{}: {error}", redact_url(url))),
            }
        }
        Err(format!(
            "All native node PHOTON-state RPCs failed:\n{}",
            failures.join("\n")
        ))
    }

    /// A session on `job`'s baton that has not asked the node anything.
    #[cfg(test)]
    pub(crate) fn unverified_for_test(
        url: &str,
        deployment: &PhotonDeployment,
        job: &LiveJob,
    ) -> Self {
        Self {
            url: url.to_owned(),
            deployment: *deployment,
            baton: baton_from_live_job(job),
            snapshot: LiveStateSnapshot {
                tip_hash: job.tip_hash.clone(),
                job: job.clone(),
            },
        }
    }

    /// Returns the most recently verified native node state.
    pub fn snapshot(&self) -> &LiveStateSnapshot {
        &self.snapshot
    }

    /// Refresh from the cached baton without rescanning the full UTXO set.
    ///
    /// A full scan is only used for recovery after the cached baton disappears
    /// and a canonical mempool successor cannot be established.
    pub fn refresh(&mut self) -> Result<LiveStateSnapshot, String> {
        let (height, bestblock) = fetch_native_chain_tip(&self.url)?;
        let txout = rpc_call(
            &self.url,
            "gettxout",
            json!([self.baton.txid.clone(), self.baton.vout, true]),
        )?;

        let observed_baton = if txout.is_null() {
            // Blocks first, the UTXO scan last
            // What: when the cached baton is gone and blocks were found since
            // the last read, the baton is followed through those blocks
            // (getblock, verbosity 2) to its newest output, which gettxout or
            // the mempool then gives. The full UTXO scan stays the last resort.
            // Why: Knuth has no scantxoutset, so on Knuth every baton spent in
            // a block sent the miner back to Fulcrum; on BCHN the scan takes
            // seconds where a few getblock calls do.
            // Look here if: a node loses the baton after a block, or a miner
            // on a node rescans the UTXO set after every claim.
            let followed = if height > self.snapshot.job.height {
                follow_native_baton_through_blocks(
                    &self.url,
                    &self.baton,
                    self.snapshot.job.height,
                    height,
                    &self.deployment,
                )
                .ok()
                .flatten()
            } else {
                None
            };
            let resolved = match followed {
                Some(moved) => {
                    native_baton_at_tip(&self.url, &moved, height, &bestblock, &self.deployment)
                }
                None => resolve_native_mempool_baton(&self.url, &self.baton, &self.deployment),
            };
            match resolved {
                Ok(successor) => successor,
                Err(refresh_error) => {
                    let bootstrap = bootstrap_native_photon(&self.url, &self.deployment).map_err(|bootstrap_error| {
                        format!(
                            "cached native PHOTON baton refresh failed: {refresh_error}; rebootstrap failed: {bootstrap_error}"
                        )
                    })?;
                    self.baton = bootstrap.baton;
                    self.snapshot = bootstrap.snapshot.clone();
                    return Ok(bootstrap.snapshot);
                }
            }
        } else {
            parse_native_gettxout_baton(
                &self.baton.txid,
                self.baton.vout,
                height,
                &bestblock,
                &txout,
                &self.deployment,
            )?
        };

        let snapshot = finalize_native_photon_snapshot(
            &self.url,
            height,
            &bestblock,
            observed_baton,
            &self.deployment,
        )?;
        self.baton = baton_from_live_job(&snapshot.job);
        self.snapshot = snapshot.clone();
        Ok(snapshot)
    }
}

/// Reconstruct the PHOTON live state from BCHN's native UTXO/token RPCs.
///
/// This compatibility wrapper performs a single bootstrap. Production callers
/// that refresh repeatedly should retain NativePhotonSession.
#[allow(dead_code)]
pub fn fetch_photon_live_job(
    endpoints: &[String],
    deployment: &PhotonDeployment,
) -> Result<LiveJob, String> {
    let session = NativePhotonSession::connect_failover(endpoints, deployment)?;
    Ok(session.snapshot().job.clone())
}

/// The most blocks a refresh follows the baton
/// through before it falls back to scanning the UTXO set (a day of blocks).
const MAX_NATIVE_PHOTON_FOLLOW_BLOCKS: u32 = 144;

/// The baton after `from` as the blocks `after + 1 ..= tip` moved it, in
/// block and transaction order; `None` when none of them spent it.
fn follow_native_baton_through_blocks(
    url: &str,
    from: &NativePhotonBaton,
    after: u32,
    tip: u32,
    deployment: &PhotonDeployment,
) -> Result<Option<NativePhotonBaton>, String> {
    if tip.saturating_sub(after) > MAX_NATIVE_PHOTON_FOLLOW_BLOCKS {
        return Err(format!(
            "{} blocks since the last read; following the baton stops at {}",
            tip.saturating_sub(after),
            MAX_NATIVE_PHOTON_FOLLOW_BLOCKS
        ));
    }
    let mut current = from.clone();
    let mut moved = false;
    for height in after.saturating_add(1)..=tip {
        let hash = rpc_call(url, "getblockhash", json!([height]))?;
        let block = rpc_call(url, "getblock", json!([hash, 2]))?;
        let transactions = block
            .get("tx")
            .and_then(Value::as_array)
            .ok_or("getblock omitted its transactions")?;
        for transaction in transactions {
            let txid = transaction
                .get("txid")
                .and_then(Value::as_str)
                .ok_or("getblock gave a transaction without a txid")?;
            if let Some(next) =
                parse_native_mempool_successor(txid, transaction, &current, deployment)?
            {
                current = next;
                moved = true;
            }
        }
    }
    Ok(moved.then_some(current))
}

/// The baton a block left (`moved`) as it stands at the tip: its unspent
/// output from gettxout, or the mempool chain that spends it.
fn native_baton_at_tip(
    url: &str,
    moved: &NativePhotonBaton,
    height: u32,
    bestblock: &str,
    deployment: &PhotonDeployment,
) -> Result<NativePhotonBaton, String> {
    let txout = rpc_call(
        url,
        "gettxout",
        json!([moved.txid.clone(), moved.vout, true]),
    )?;
    if txout.is_null() {
        resolve_native_mempool_baton(url, moved, deployment)
    } else {
        parse_native_gettxout_baton(
            &moved.txid,
            moved.vout,
            height,
            bestblock,
            &txout,
            deployment,
        )
    }
}

/// Initializes native PHOTON state from canonical source evidence.
fn bootstrap_native_photon(
    url: &str,
    deployment: &PhotonDeployment,
) -> Result<NativePhotonBootstrap, String> {
    let descriptor = format!("raw({})", deployment.covenant_lock_hex);
    let scan = rpc_call(url, "scantxoutset", json!(["start", [descriptor]]))?;
    if scan.get("success").and_then(Value::as_bool) != Some(true) {
        return Err("scantxoutset did not complete successfully".into());
    }

    let reported_height = scan
        .get("height")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok());
    let reported_bestblock = scan
        .get("bestblock")
        .and_then(Value::as_str)
        .filter(|hash| hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_owned);
    // What: when the scan does not say which tip it saw, the tip read right
    // after it stands in.
    // Why: Bitcoin Cash Node (29.1) answers scantxoutset without `height` and
    // `bestblock` (Bitcoin Core's fields), so mining from a BCHN node never
    // started. Every later read checks this tip (gettxout's `bestblock`, then
    // getbestblockhash), so a block found during the scan is caught there and
    // the start retried.
    // Look here if: a node start fails with a tip or baton mismatch.
    let (height, bestblock) = match (reported_height, reported_bestblock) {
        (Some(height), Some(bestblock)) => (height, bestblock),
        _ => fetch_native_chain_tip(url)?,
    };
    let bestblock = bestblock.as_str();
    let unspents = scan
        .get("unspents")
        .and_then(Value::as_array)
        .ok_or("scantxoutset omitted unspents")?;

    let candidates = unspents
        .iter()
        .filter(|utxo| native_scan_entry_is_photon_baton(utxo, deployment))
        .collect::<Vec<_>>();
    if candidates.len() != 1 {
        return Err(format!(
            "Expected exactly one confirmed native-node PHOTON baton; found {}",
            candidates.len()
        ));
    }

    let scan_baton = parse_native_scan_baton(candidates[0], deployment)?;
    let first = rpc_call(
        url,
        "gettxout",
        json!([scan_baton.txid.clone(), scan_baton.vout, true]),
    )?;
    let observed_baton = if first.is_null() {
        resolve_native_mempool_baton(url, &scan_baton, deployment)?
    } else {
        let baton = parse_native_gettxout_baton(
            &scan_baton.txid,
            scan_baton.vout,
            height,
            bestblock,
            &first,
            deployment,
        )?;
        if baton != scan_baton {
            return Err("native PHOTON scantxoutset/gettxout baton mismatch".into());
        }
        baton
    };

    let snapshot =
        finalize_native_photon_snapshot(url, height, bestblock, observed_baton, deployment)?;
    let baton = baton_from_live_job(&snapshot.job);
    Ok(NativePhotonBootstrap { snapshot, baton })
}

/// Fetches the native node height and current tip hash.
fn fetch_native_chain_tip(url: &str) -> Result<(u32, String), String> {
    let info = rpc_call(url, "getblockchaininfo", json!([]))?;
    let height = info
        .get("blocks")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or("getblockchaininfo omitted a valid blocks height")?;
    let bestblock = info
        .get("bestblockhash")
        .and_then(Value::as_str)
        .filter(|hash| hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or("getblockchaininfo omitted a valid bestblockhash")?
        .to_ascii_lowercase();
    Ok((height, bestblock))
}

/// The timestamps of blocks first..=last from the node: `getblockhash` for
/// the last, then verbose `getblockheader` back along `previousblockhash`,
/// which every node interface answers.
fn native_block_times(url: &str, first: u32, last: u32) -> Result<Vec<u32>, String> {
    let hash = rpc_call(url, "getblockhash", json!([last]))?;
    let mut hash = hash
        .as_str()
        .ok_or("getblockhash returned a non-string result")?
        .to_owned();
    let mut times = Vec::with_capacity((last - first + 1) as usize);
    for height in (first..=last).rev() {
        let header = rpc_call(url, "getblockheader", json!([hash, true]))?;
        times.push(
            header
                .get("time")
                .and_then(Value::as_u64)
                .and_then(|time| u32::try_from(time).ok())
                .ok_or_else(|| format!("getblockheader omitted the time of block {height}"))?,
        );
        if height > first {
            hash = header
                .get("previousblockhash")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("getblockheader omitted the parent of block {height}"))?
                .to_owned();
        }
    }
    Ok(times)
}

/// Validates and publishes the native PHOTON snapshot.
fn finalize_native_photon_snapshot(
    url: &str,
    height: u32,
    bestblock: &str,
    observed_baton: NativePhotonBaton,
    deployment: &PhotonDeployment,
) -> Result<LiveStateSnapshot, String> {
    let observed_bestblock = rpc_call(url, "getbestblockhash", json!([]))?;
    let observed_bestblock = observed_bestblock
        .as_str()
        .ok_or("getbestblockhash returned a non-string result")?;
    if !observed_bestblock.eq_ignore_ascii_case(bestblock) {
        return Err("native PHOTON snapshot became stale while reconstructing state".into());
    }

    let second = rpc_call(
        url,
        "gettxout",
        json!([observed_baton.txid.clone(), observed_baton.vout, true]),
    )?;
    if second.is_null() {
        return Err(
            "PHOTON baton changed in mempool while reconstructing native-node state".into(),
        );
    }
    let second_baton = parse_native_gettxout_baton(
        &observed_baton.txid,
        observed_baton.vout,
        height,
        bestblock,
        &second,
        deployment,
    )?;
    if observed_baton != second_baton {
        return Err("native PHOTON baton changed during consistency check".into());
    }

    let switch = crate::protocol::faster_blocks_switch(
        deployment,
        height,
        bestblock,
        crate::live_job::unix_now(),
        |first, last| native_block_times(url, first, last),
    )?;
    let derived = derive_photon_state(
        &second_baton.commitment_hex,
        second_baton.token_amount,
        height,
        second_baton.height,
        switch,
    )?;
    let job = LiveJob {
        url: redact_url(url),
        server_version: json!({"provider": "native-bchn", "snapshot": "stateful-gettxout"}),
        height,
        tip_hash: bestblock.to_ascii_lowercase(),
        baton_txid: second_baton.txid,
        baton_vout: second_baton.vout,
        baton_height: second_baton.height,
        baton_value_sats: second_baton.value_sats,
        relay_fee_sats_per_kb: 1_000,
        commitment_hex: second_baton.commitment_hex,
        token_amount: second_baton.token_amount,
        age: derived.age,
        target_le_hex: derived.target_le_hex,
        reward_raw: derived.reward_raw,
    };
    Ok(LiveStateSnapshot {
        tip_hash: bestblock.to_ascii_lowercase(),
        job,
    })
}

/// Extracts authoritative baton information from a live job.
fn baton_from_live_job(job: &LiveJob) -> NativePhotonBaton {
    NativePhotonBaton {
        txid: job.baton_txid.clone(),
        vout: job.baton_vout,
        height: job.baton_height,
        value_sats: job.baton_value_sats,
        commitment_hex: job.commitment_hex.clone(),
        token_amount: job.token_amount,
    }
}

/// Checks a native job against the canonical PHOTON live state.
pub fn verify_live_photon_equivalence(
    native: &mut NativePhotonSession,
    canonical: &mut ElectrumSession,
) -> Result<LiveStateSnapshot, String> {
    let canonical_snapshot = canonical.fetch_live_snapshot()?;
    let native_snapshot = native.refresh()?;
    verify_photon_state_equivalence(&native_snapshot, &canonical_snapshot)?;
    Ok(native_snapshot)
}

/// Rejects native state that disagrees with the canonical source.
pub(crate) fn verify_photon_state_equivalence(
    native: &LiveStateSnapshot,
    canonical: &LiveStateSnapshot,
) -> Result<(), String> {
    if !native.tip_hash.eq_ignore_ascii_case(&canonical.tip_hash) {
        return Err(format!(
            "PHOTON provider tip mismatch: native={} canonical={}",
            native.tip_hash, canonical.tip_hash
        ));
    }

    macro_rules! require_equal {
        ($field:ident) => {
            if native.job.$field != canonical.job.$field {
                return Err(format!(
                    "PHOTON provider state mismatch for {}: native={:?} canonical={:?}",
                    stringify!($field),
                    native.job.$field,
                    canonical.job.$field
                ));
            }
        };
    }

    require_equal!(height);
    require_equal!(baton_txid);
    require_equal!(baton_vout);
    require_equal!(baton_height);
    require_equal!(baton_value_sats);
    require_equal!(commitment_hex);
    require_equal!(token_amount);
    require_equal!(age);
    require_equal!(target_le_hex);
    require_equal!(reward_raw);
    Ok(())
}

fn mempool_entry<'a>(entries: &'a serde_json::Map<String, Value>, txid: &str) -> Option<&'a Value> {
    entries.get(txid).or_else(|| {
        entries
            .iter()
            .find_map(|(key, value)| key.eq_ignore_ascii_case(txid).then_some(value))
    })
}

/// Finds the current baton successor in the native mempool.
fn resolve_native_mempool_baton(
    url: &str,
    confirmed_baton: &NativePhotonBaton,
    deployment: &PhotonDeployment,
) -> Result<NativePhotonBaton, String> {
    let mempool = rpc_call(url, "getrawmempool", json!([true]))?;
    let entries = mempool
        .as_object()
        .ok_or("getrawmempool verbose result is not an object")?;

    // A cached baton that is itself still in the mempool is not found by a root
    // scan: the transaction that spends it has a non-empty `depends` list.
    let first_successor = if let Some(parent_entry) = mempool_entry(entries, &confirmed_baton.txid)
    {
        unique_spentby_successor(url, parent_entry, confirmed_baton, deployment)?
    } else {
        first_confirmed_root_successor(url, entries, confirmed_baton, deployment)?
    };

    let mut current = first_successor.ok_or(
        "confirmed PHOTON baton is spent in mempool, but no canonical successor could be proven",
    )?;

    for _ in 0..MAX_NATIVE_PHOTON_MEMPOOL_DESCENDANT_DEPTH {
        let entry = mempool_entry(entries, &current.txid)
            .ok_or("native PHOTON successor disappeared from mempool snapshot")?;
        match unique_spentby_successor(url, entry, &current, deployment)? {
            Some(successor) => current = successor,
            None => return Ok(current),
        }
    }

    Err(format!(
        "native PHOTON mempool baton chain exceeds bounded depth {}",
        MAX_NATIVE_PHOTON_MEMPOOL_DESCENDANT_DEPTH
    ))
}

fn first_confirmed_root_successor(
    url: &str,
    entries: &serde_json::Map<String, Value>,
    confirmed_baton: &NativePhotonBaton,
    deployment: &PhotonDeployment,
) -> Result<Option<NativePhotonBaton>, String> {
    let mut roots = entries
        .iter()
        .filter_map(|(txid, entry)| {
            let depends = entry.get("depends")?.as_array()?;
            if !depends.is_empty() {
                return None;
            }
            let time = entry.get("time").and_then(Value::as_u64).unwrap_or(0);
            Some((time, txid.as_str()))
        })
        .collect::<Vec<_>>();

    if roots.len() > MAX_NATIVE_PHOTON_MEMPOOL_BOOTSTRAP_CANDIDATES {
        return Err(format!(
            "native PHOTON mempool bootstrap has {} root candidates; bounded limit is {}",
            roots.len(),
            MAX_NATIVE_PHOTON_MEMPOOL_BOOTSTRAP_CANDIDATES
        ));
    }

    roots.sort_unstable_by(|left, right| right.cmp(left));
    for (_, txid) in roots {
        let transaction = rpc_call(url, "getrawtransaction", json!([txid, 1]))?;
        if let Some(successor) =
            parse_native_mempool_successor(txid, &transaction, confirmed_baton, deployment)?
        {
            return Ok(Some(successor));
        }
    }
    Ok(None)
}

fn unique_spentby_successor(
    url: &str,
    entry: &Value,
    spent_baton: &NativePhotonBaton,
    deployment: &PhotonDeployment,
) -> Result<Option<NativePhotonBaton>, String> {
    let spent_by = entry
        .get("spentby")
        .and_then(Value::as_array)
        .ok_or("native mempool entry omitted spentby")?;
    if spent_by.is_empty() {
        return Ok(None);
    }

    let mut successor = None;
    for child_txid in spent_by {
        let child_txid = child_txid
            .as_str()
            .ok_or("native mempool spentby entry is not a transaction id")?;
        let transaction = rpc_call(url, "getrawtransaction", json!([child_txid, 1]))?;
        if let Some(next) =
            parse_native_mempool_successor(child_txid, &transaction, spent_baton, deployment)?
        {
            if successor.replace(next).is_some() {
                return Err("multiple mempool transactions spend the PHOTON baton output".into());
            }
        }
    }
    Ok(successor)
}

/// Parses a baton successor from native mempool transaction data.
fn parse_native_mempool_successor(
    expected_txid: &str,
    transaction: &Value,
    spent_baton: &NativePhotonBaton,
    deployment: &PhotonDeployment,
) -> Result<Option<NativePhotonBaton>, String> {
    let transaction_txid = transaction
        .get("txid")
        .and_then(Value::as_str)
        .filter(|txid| txid.len() == 64 && txid.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or("getrawtransaction omitted a valid txid")?;
    if !transaction_txid.eq_ignore_ascii_case(expected_txid) {
        return Err("getrawtransaction returned a different transaction id".into());
    }

    let inputs = transaction
        .get("vin")
        .and_then(Value::as_array)
        .ok_or("getrawtransaction omitted vin")?;
    let spends_baton = inputs.iter().filter(|input| {
        input
            .get("txid")
            .and_then(Value::as_str)
            .is_some_and(|txid| txid.eq_ignore_ascii_case(&spent_baton.txid))
            && input.get("vout").and_then(Value::as_u64) == Some(u64::from(spent_baton.vout))
    });
    if spends_baton.count() == 0 {
        return Ok(None);
    }

    let outputs = transaction
        .get("vout")
        .and_then(Value::as_array)
        .ok_or("getrawtransaction omitted vout")?;
    let successors = outputs
        .iter()
        .filter(|output| native_transaction_output_is_photon_baton(output, deployment))
        .collect::<Vec<_>>();
    if successors.len() != 1 {
        return Err(format!(
            "PHOTON mempool spend must contain exactly one mutable baton output; found {}",
            successors.len()
        ));
    }

    parse_native_transaction_output_baton(transaction_txid, successors[0], deployment).map(Some)
}

/// Checks whether an output preserves the PHOTON baton contract.
fn native_transaction_output_is_photon_baton(
    output: &Value,
    deployment: &PhotonDeployment,
) -> bool {
    let script_matches = output
        .pointer("/scriptPubKey/hex")
        .and_then(Value::as_str)
        .is_some_and(|script| script.eq_ignore_ascii_case(deployment.covenant_lock_hex));
    let category_matches = output
        .pointer("/tokenData/category")
        .and_then(Value::as_str)
        .is_some_and(|category| category.eq_ignore_ascii_case(deployment.category_hex));
    let mutable = output
        .pointer("/tokenData/nft/capability")
        .and_then(Value::as_str)
        == Some("mutable");
    script_matches && category_matches && mutable
}

/// Parses baton details from a native transaction output.
fn parse_native_transaction_output_baton(
    txid: &str,
    output: &Value,
    deployment: &PhotonDeployment,
) -> Result<NativePhotonBaton, String> {
    if !native_transaction_output_is_photon_baton(output, deployment) {
        return Err("native transaction output is not the authoritative PHOTON baton shape".into());
    }
    let vout = output
        .get("n")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or("native PHOTON successor missing valid output index")?;
    let value = output
        .get("value")
        .ok_or_else(|| "native PHOTON successor missing BCH value".to_string())?;
    let value_sats = bch_value_to_sats(value)?;
    let commitment_hex = output
        .pointer("/tokenData/nft/commitment")
        .and_then(Value::as_str)
        .ok_or("native PHOTON successor missing NFT commitment")?
        .to_ascii_lowercase();
    let token_amount_text = output
        .pointer("/tokenData/amount")
        .and_then(Value::as_str)
        .ok_or("native PHOTON successor missing token amount")?;
    let token_amount = token_amount_text
        .parse::<u128>()
        .map_err(|_| format!("bad native PHOTON successor token amount: {token_amount_text}"))?;

    Ok(NativePhotonBaton {
        txid: txid.to_ascii_lowercase(),
        vout,
        height: 0,
        value_sats,
        commitment_hex,
        token_amount,
    })
}

/// Checks whether a scan entry represents a PHOTON baton.
fn native_scan_entry_is_photon_baton(utxo: &Value, deployment: &PhotonDeployment) -> bool {
    let script_matches = utxo
        .get("scriptPubKey")
        .and_then(Value::as_str)
        .is_some_and(|script| script.eq_ignore_ascii_case(deployment.covenant_lock_hex));
    let category_matches = utxo
        .pointer("/tokenData/category")
        .and_then(Value::as_str)
        .is_some_and(|category| category.eq_ignore_ascii_case(deployment.category_hex));
    let mutable = utxo
        .pointer("/tokenData/nft/capability")
        .and_then(Value::as_str)
        == Some("mutable");
    script_matches && category_matches && mutable
}

/// Parses a baton from an unspent-output scan entry.
fn parse_native_scan_baton(
    utxo: &Value,
    deployment: &PhotonDeployment,
) -> Result<NativePhotonBaton, String> {
    if !native_scan_entry_is_photon_baton(utxo, deployment) {
        return Err("native UTXO is not the authoritative PHOTON baton shape".into());
    }
    let txid = utxo
        .get("txid")
        .and_then(Value::as_str)
        .filter(|hash| hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or("native PHOTON baton missing valid txid")?;
    let vout = utxo
        .get("vout")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or("native PHOTON baton missing valid vout")?;
    let height = utxo
        .get("height")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or("native PHOTON baton missing valid height")?;
    let amount = utxo
        .get("amount")
        .ok_or_else(|| "native PHOTON baton missing BCH amount".to_string())?;
    let value_sats = bch_value_to_sats(amount)?;
    let commitment_hex = utxo
        .pointer("/tokenData/nft/commitment")
        .and_then(Value::as_str)
        .ok_or("native PHOTON baton missing NFT commitment")?
        .to_ascii_lowercase();
    let token_amount_text = utxo
        .pointer("/tokenData/amount")
        .and_then(Value::as_str)
        .ok_or("native PHOTON baton missing token amount")?;
    let token_amount = token_amount_text
        .parse::<u128>()
        .map_err(|_| format!("bad native PHOTON token amount: {token_amount_text}"))?;

    Ok(NativePhotonBaton {
        txid: txid.to_ascii_lowercase(),
        vout,
        height,
        value_sats,
        commitment_hex,
        token_amount,
    })
}

/// Parses baton information from a gettxout response.
fn parse_native_gettxout_baton(
    txid: &str,
    vout: u32,
    tip_height: u32,
    expected_bestblock: &str,
    txout: &Value,
    deployment: &PhotonDeployment,
) -> Result<NativePhotonBaton, String> {
    let bestblock = txout
        .get("bestblock")
        .and_then(Value::as_str)
        .ok_or("gettxout omitted bestblock")?;
    if !bestblock.eq_ignore_ascii_case(expected_bestblock) {
        return Err("gettxout PHOTON snapshot does not match scantxoutset bestblock".into());
    }
    let script = txout
        .pointer("/scriptPubKey/hex")
        .and_then(Value::as_str)
        .ok_or("gettxout omitted scriptPubKey.hex")?;
    if !script.eq_ignore_ascii_case(deployment.covenant_lock_hex) {
        return Err("native PHOTON baton locking bytecode does not match the covenant".into());
    }

    let category = txout
        .pointer("/tokenData/category")
        .and_then(Value::as_str)
        .ok_or("gettxout omitted PHOTON token category")?;
    if !category.eq_ignore_ascii_case(deployment.category_hex) {
        return Err("native PHOTON baton token category mismatch".into());
    }
    if txout
        .pointer("/tokenData/nft/capability")
        .and_then(Value::as_str)
        != Some("mutable")
    {
        return Err("native PHOTON baton NFT is not mutable".into());
    }

    let commitment_hex = txout
        .pointer("/tokenData/nft/commitment")
        .and_then(Value::as_str)
        .ok_or("gettxout omitted PHOTON NFT commitment")?
        .to_ascii_lowercase();
    let token_amount_text = txout
        .pointer("/tokenData/amount")
        .and_then(Value::as_str)
        .ok_or("gettxout omitted PHOTON token amount")?;
    let token_amount = token_amount_text
        .parse::<u128>()
        .map_err(|_| format!("bad native PHOTON token amount: {token_amount_text}"))?;
    let value = txout
        .get("value")
        .ok_or_else(|| "gettxout omitted PHOTON BCH value".to_string())?;
    let value_sats = bch_value_to_sats(value)?;
    let confirmations = txout
        .get("confirmations")
        .and_then(Value::as_u64)
        .ok_or("gettxout omitted PHOTON confirmations")?;
    let confirmations = u32::try_from(confirmations)
        .map_err(|_| "PHOTON confirmation count exceeds u32".to_string())?;
    let baton_height = if confirmations == 0 {
        0
    } else {
        tip_height
            .checked_add(1)
            .and_then(|height_plus_one| height_plus_one.checked_sub(confirmations))
            .ok_or("PHOTON confirmations are inconsistent with node tip height")?
    };

    Ok(NativePhotonBaton {
        txid: txid.to_ascii_lowercase(),
        vout,
        height: baton_height,
        value_sats,
        commitment_hex,
        token_amount,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MempoolAcceptance {
    pub txid: String,
    pub allowed: bool,
    pub size: Option<u64>,
    pub vsize: Option<u64>,
    pub reject_reason: Option<String>,
    pub reject_details: Option<String>,
}

/// Ask BCHN whether these exact signed transaction bytes satisfy the node's
/// current consensus and mempool policy. BCHN currently accepts exactly one
/// raw transaction per `testmempoolaccept` call, so parent and settlement
/// checks are deliberately sequenced by the runtime.
pub fn test_mempool_accept(
    endpoints: &[String],
    raw_tx_hex: &str,
) -> Result<(String, MempoolAcceptance), String> {
    let hex = raw_tx_hex.trim();
    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        return Err("raw tx hex empty or odd length".into());
    }
    if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("raw tx must be hex".into());
    }
    if endpoints.is_empty() {
        return Err("no node endpoints configured for mempool acceptance preflight".into());
    }

    let mut failures = Vec::new();
    let mut backoff_ms: u64 = 400;
    for (i, url) in endpoints.iter().enumerate() {
        if i > 0 {
            thread::sleep(Duration::from_millis(backoff_ms));
            backoff_ms = (backoff_ms.saturating_mul(2)).min(8_000);
        }
        match rpc_call(url, "testmempoolaccept", json!([[hex], false])) {
            Ok(Value::Array(results)) if results.len() == 1 => {
                let item = &results[0];
                let txid = item
                    .get("txid")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "testmempoolaccept omitted txid".to_string());
                let allowed = item
                    .get("allowed")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| "testmempoolaccept omitted allowed".to_string());
                match (txid, allowed) {
                    (Ok(txid), Ok(allowed)) => {
                        return Ok((
                            redact_url(url),
                            MempoolAcceptance {
                                txid: txid.to_string(),
                                allowed,
                                size: item.get("size").and_then(Value::as_u64),
                                vsize: item.get("vsize").and_then(Value::as_u64),
                                reject_reason: item
                                    .get("reject-reason")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                reject_details: item
                                    .get("reject-details")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                            },
                        ));
                    }
                    (Err(error), _) | (_, Err(error)) => {
                        failures.push(format!("{}: {error}", redact_url(url)));
                    }
                }
            }
            Ok(_) => failures.push(format!(
                "{}: testmempoolaccept returned an unexpected result shape",
                redact_url(url)
            )),
            Err(error) => failures.push(format!("{}: {error}", redact_url(url))),
        }
    }

    Err(format!(
        "All native node mempool acceptance RPCs failed (sequential, ban-safe):\n{}",
        failures.join("\n")
    ))
}

/// Broadcast raw tx via `sendrawtransaction`. Explicit only; never auto.
pub fn broadcast_raw(endpoints: &[String], raw_tx_hex: &str) -> Result<(String, String), String> {
    let hex = raw_tx_hex.trim();
    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        return Err("raw tx hex empty or odd length".into());
    }
    if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("raw tx must be hex".into());
    }
    if endpoints.is_empty() {
        return Err("no node endpoints -- set `node http://user:pass@127.0.0.1:8332`".into());
    }
    let mut failures = Vec::new();
    let mut backoff_ms: u64 = 400;
    for (i, url) in endpoints.iter().enumerate() {
        if i > 0 {
            thread::sleep(Duration::from_millis(backoff_ms));
            backoff_ms = (backoff_ms.saturating_mul(2)).min(8_000);
        }
        match rpc_call(url, "sendrawtransaction", json!([hex])) {
            Ok(Value::String(txid)) => return Ok((redact_url(url), txid)),
            Ok(other) => return Ok((redact_url(url), other.to_string())),
            Err(e) => failures.push(format!("{}: {e}", redact_url(url))),
        }
    }
    Err(format!("{SENDRAW_FAILED}\n{}", failures.join("\n")))
}

/// How a failed `broadcast_raw` begins; one `endpoint: error` line per node follows.
pub(crate) const SENDRAW_FAILED: &str = "All node sendrawtransaction failed (ban-safe):";

/// Strips credentials from a node URL before reporting errors.
pub fn redact_url(url: &str) -> String {
    // Strip userinfo before @ so credentials never land in logs.
    if let Some(scheme_end) = url.find("://") {
        let scheme = &url[..scheme_end + 3];
        let rest = &url[scheme_end + 3..];
        if let Some(at) = rest.find('@') {
            return format!("{scheme}***@{}", &rest[at + 1..]);
        }
    }
    url.to_string()
}

/// Chooses URL or environment credentials for basic authentication.
fn select_node_rpc_basic_auth(
    url_auth: Option<&str>,
    env_user: Option<&str>,
    env_password: Option<&str>,
) -> Result<Option<String>, String> {
    if let Some(auth) = url_auth {
        return Ok(Some(auth.to_string()));
    }
    match (env_user, env_password) {
        (None, None) => Ok(None),
        (Some(user), Some(password)) => Ok(Some(format!("{user}:{password}"))),
        _ => Err(format!(
            "native node RPC environment auth requires both {NODE_RPC_USER_ENV} and {NODE_RPC_PASSWORD_ENV}"
        )),
    }
}

/// A node as another program needs it (BCH P2Pool): its URL
/// without a login, and the login Pickaxe would send, from the URL, the
/// environment or a cookie file, so that program needs no cookie support.
/// Credentials loaded automatically from `bchd.conf` are withheld because the
/// external program does not enforce Pickaxe's local `rpc.cert` pin.
pub fn rpc_endpoint_and_login(url: &str) -> Result<(String, Option<(String, String)>), String> {
    let files = COOKIE_FILES
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    rpc_endpoint_and_login_from(url, &files, &bchn_data_dirs(), &bchd::home_dirs())
}

fn rpc_endpoint_and_login_from(
    url: &str,
    saved_cookies: &[(String, u16, PathBuf)],
    data_dirs: &[PathBuf],
    bchd_dirs: &[PathBuf],
) -> Result<(String, Option<(String, String)>), String> {
    let target = parse_node_rpc_target(url)?;
    if !matches!(target.scheme, NodeRpcScheme::Http | NodeRpcScheme::Https) {
        return Err("P2Pool needs the node's JSON-RPC (an http:// or https:// URL)".into());
    }
    let (auth, required_bchd_pin) = node_rpc_basic_auth_from(
        &target,
        Credentials::Configured,
        saved_cookies,
        data_dirs,
        bchd_dirs,
    )?;
    let login = if required_bchd_pin.is_some() {
        None
    } else {
        auth.and_then(|auth| {
            auth.split_once(':')
                .map(|(user, password)| (user.to_owned(), password.to_owned()))
        })
    };
    let scheme = target.scheme.name();
    let host = if target.host.contains(':') {
        format!("[{}]", target.host)
    } else {
        target.host.clone()
    };
    Ok((format!("{scheme}://{host}:{}", target.port), login))
}

/// Whether a node call may send this computer's configured logins.
/// What: `Configured` uses everything a URL, the environment and this
/// computer's node files give. `LocalOnly` keeps the environment's login and
/// token out of a call to another computer; only a loopback address, whose
/// login comes from that node's own files, gets one.
/// Why: discovery finds an address by a port that answers, not by its
/// identity. A probe must not hand a configured password or gRPC token to
/// whatever answers there before the operator has confirmed the node's
/// certificate fingerprint.
/// Look here if: discovery probes send a login, or a configured node stops
/// answering.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Credentials {
    Configured,
    LocalOnly,
}

/// Whether a call may use the environment's logins for `host`: always when
/// the operator chose the node, and for a node on this computer, whose own
/// files give its login.
pub(crate) fn uses_environment(host: &str, credentials: Credentials) -> bool {
    credentials == Credentials::Configured || bchd::loopback(host)
}

/// Builds the HTTP basic-auth header for a node request, along with any local
/// bchd certificate pin that must be enforced strictly because credentials were
/// loaded automatically from `bchd.conf`.
fn node_rpc_basic_auth_with_pin(
    target: &NodeRpcTarget,
    credentials: Credentials,
) -> Result<(Option<String>, Option<[u8; 32]>), String> {
    let files = COOKIE_FILES
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    node_rpc_basic_auth_from(
        target,
        credentials,
        &files,
        &bchn_data_dirs(),
        &bchd::home_dirs(),
    )
}

fn node_rpc_basic_auth_from(
    target: &NodeRpcTarget,
    credentials: Credentials,
    saved_cookies: &[(String, u16, PathBuf)],
    data_dirs: &[PathBuf],
    bchd_dirs: &[PathBuf],
) -> Result<(Option<String>, Option<[u8; 32]>), String> {
    let configured = uses_environment(&target.host, credentials);
    let env_user = configured
        .then(|| std::env::var(NODE_RPC_USER_ENV).ok())
        .flatten();
    let env_password = configured
        .then(|| std::env::var(NODE_RPC_PASSWORD_ENV).ok())
        .flatten();
    let env_cookie = configured
        .then(|| std::env::var_os(NODE_RPC_COOKIE_ENV).map(PathBuf::from))
        .flatten();
    // Saved cookies are also withheld during remote discovery probes until the
    // operator confirms the peer.
    let cookie = configured
        .then(|| cookie_for(saved_cookies, &target.host, target.port))
        .flatten()
        .or(env_cookie);
    node_rpc_login_with_bchd_pin(
        target,
        env_user.as_deref(),
        env_password.as_deref(),
        cookie,
        data_dirs,
        bchd_dirs,
    )
}

/// Builds the HTTP basic-auth header for a node request.
fn node_rpc_basic_auth(
    target: &NodeRpcTarget,
    credentials: Credentials,
) -> Result<Option<String>, String> {
    node_rpc_basic_auth_with_pin(target, credentials).map(|(auth, _)| auth)
}

// Saved cookie files
// What: the cookie files saved for nodes (`config::NodeCookies`), by host
// and port, set at start and whenever the setup changes them; a saved file
// that is no longer a regular file is skipped.
// Why: Knuth's cookie or one in a custom data folder was not found.
// Look here if: a node with a saved cookie file still wants its login.
static COOKIE_FILES: std::sync::RwLock<Vec<(String, u16, PathBuf)>> =
    std::sync::RwLock::new(Vec::new());

/// Uses these saved cookie files from now on.
pub fn set_cookie_files(files: Vec<(String, u16, PathBuf)>) {
    *COOKIE_FILES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = files;
}

/// `host:port`'s file among `files`, if it is still a regular file.
fn cookie_for(files: &[(String, u16, PathBuf)], host: &str, port: u16) -> Option<PathBuf> {
    files
        .iter()
        .find(|(saved, saved_port, _)| saved.eq_ignore_ascii_case(host) && *saved_port == port)
        .map(|(_, _, path)| path.clone())
        .filter(|path| crate::config::is_regular_file(path))
}

/// The host and port a node URL names, for its saved cookie file.
pub fn node_host_port(url: &str) -> Result<(String, u16), String> {
    parse_node_rpc_target(url).map(|target| (target.host, target.port))
}

/// The login for a node: URL credentials, then the environment pair, then
/// a cookie file (`cookie_file`, or BCHN's for a node on this computer), then
/// bchd's local `bchd.conf` (only over HTTPS with a matching local `rpc.cert`
/// pin so credentials never go to an unauthenticated local process).
#[cfg(test)]
fn node_rpc_login(
    target: &NodeRpcTarget,
    env_user: Option<&str>,
    env_password: Option<&str>,
    cookie_file: Option<PathBuf>,
    data_dirs: &[PathBuf],
) -> Result<Option<String>, String> {
    node_rpc_login_with_bchd_pin(
        target,
        env_user,
        env_password,
        cookie_file,
        data_dirs,
        &bchd::home_dirs(),
    )
    .map(|(auth, _)| auth)
}

fn node_rpc_login_with_bchd_pin(
    target: &NodeRpcTarget,
    env_user: Option<&str>,
    env_password: Option<&str>,
    cookie_file: Option<PathBuf>,
    data_dirs: &[PathBuf],
    bchd_dirs: &[PathBuf],
) -> Result<(Option<String>, Option<[u8; 32]>), String> {
    let auth = select_node_rpc_basic_auth(target.url_auth.as_deref(), env_user, env_password)?;
    if auth.is_some() {
        return Ok((auth, None));
    }
    let non_bchd = match cookie_file {
        Some(path) => read_cookie(&path),
        // Then BCHN's bitcoin.conf / .cookie on this computer.
        None => conf_login(&target.host, target.port, data_dirs).or_else(|| {
            bchn_cookie_paths(&target.host, target.port, data_dirs)
                .iter()
                .find_map(|path| read_cookie(path))
        }),
    };
    if non_bchd.is_some() {
        return Ok((non_bchd, None));
    }
    // bchd.conf's JSON-RPC login is sent only over HTTPS and pinned strictly
    // to bchd's own rpc.cert (plain HTTP cannot verify which local process
    // holds the port).
    if target.scheme == NodeRpcScheme::Https {
        if let Some((login, pin)) = bchd::login_in(&target.host, target.port, bchd_dirs) {
            if target.pin.is_none_or(|explicit| explicit == pin) {
                return Ok((Some(login), Some(pin)));
            }
        }
    }
    Ok((None, None))
}

// Bitcoin.conf logins on this computer
// What: for a node on this computer, BCHN's bitcoin.conf in its data folders
// gives the RPC port of each network (a `[main]` or `[chip]` section, or
// the top level for the network it selects, `chipnet=1` included) and, for
// that port, its rpcuser and rpcpassword or else the cookie BCHN writes for
// that network. Passwords are read for each call, never kept or shown;
// `rpcauth` lines (hashed) cannot be used.
// Why: a node with a custom RPC port or a password in bitcoin.conf needed
// its login typed into a URL.
// Look here if: a node on this computer wants its login although
// bitcoin.conf has it, or a login reaches another computer.
/// BCHN's bitcoin.conf, by section; never printed, as it holds passwords.
#[derive(Default)]
struct BchnConf {
    top: std::collections::HashMap<String, String>,
    main: std::collections::HashMap<String, String>,
    chip: std::collections::HashMap<String, String>,
    chipnet: bool,
}

impl BchnConf {
    fn parse(text: &str) -> Self {
        let mut conf = Self::default();
        let mut section = None;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or_default().trim();
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
            {
                section = Some(name.trim().to_ascii_lowercase());
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let (key, value) = (key.trim().to_ascii_lowercase(), value.trim().to_owned());
            let map = match section.as_deref() {
                None => &mut conf.top,
                Some("main") => &mut conf.main,
                Some("chip") => &mut conf.chip,
                Some(_) => continue,
            };
            map.insert(key, value);
        }
        conf.chipnet = conf.top.get("chipnet").is_some_and(|value| value == "1");
        conf
    }

    /// A key for `chipnet` or mainnet: its section first, then the top
    /// level; network-specific keys come from the top level only for the
    /// network the file selects.
    fn get(&self, chipnet: bool, key: &str) -> Option<&str> {
        let own = if chipnet { &self.chip } else { &self.main };
        own.get(key)
            .or_else(|| {
                let network_specific = matches!(key, "rpcport" | "rpcbind" | "port" | "bind");
                (!network_specific || chipnet == self.chipnet)
                    .then(|| self.top.get(key))
                    .flatten()
            })
            .map(String::as_str)
    }
}

/// The login bitcoin.conf gives a node at `host:port` on this computer.
fn conf_login(host: &str, port: u16, data_dirs: &[PathBuf]) -> Option<String> {
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if !loopback {
        return None;
    }
    for dir in data_dirs {
        let Ok(text) = std::fs::read_to_string(dir.join("bitcoin.conf")) else {
            continue;
        };
        let conf = BchnConf::parse(&text);
        for (chipnet, default_port, folder) in [(false, 8332, None), (true, 48332, Some("chipnet"))]
        {
            let rpcport = conf
                .get(chipnet, "rpcport")
                .and_then(|value| value.parse::<u16>().ok())
                .unwrap_or(default_port);
            if rpcport != port {
                continue;
            }
            if let (Some(user), Some(password)) = (
                conf.get(chipnet, "rpcuser"),
                conf.get(chipnet, "rpcpassword"),
            ) {
                return Some(format!("{user}:{password}"));
            }
            let cookie = match folder {
                Some(folder) => dir.join(folder).join(".cookie"),
                None => dir.join(".cookie"),
            };
            if let Some(cookie) = read_cookie(&cookie) {
                return Some(cookie);
            }
        }
    }
    None
}

/// Where a node on this computer publishes its new blocks over
/// ZMQ: bitcoin.conf's `zmqpubhashblock` for the network whose RPC port the
/// node answers on, a bind-all address taken as this computer.
pub fn zmq_block_url(node_url: &str) -> Option<String> {
    let target = parse_node_rpc_target(node_url).ok()?;
    conf_zmq(&target.host, target.port, &bchn_data_dirs())
}

fn conf_zmq(host: &str, port: u16, data_dirs: &[PathBuf]) -> Option<String> {
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if !loopback {
        return None;
    }
    for dir in data_dirs {
        let Ok(text) = std::fs::read_to_string(dir.join("bitcoin.conf")) else {
            continue;
        };
        let conf = BchnConf::parse(&text);
        for (chipnet, default_port) in [(false, 8332), (true, 48332)] {
            let rpcport = conf
                .get(chipnet, "rpcport")
                .and_then(|value| value.parse::<u16>().ok())
                .unwrap_or(default_port);
            if rpcport != port {
                continue;
            }
            if let Some(url) = conf.get(chipnet, "zmqpubhashblock") {
                return Some(url.replacen("://0.0.0.0:", "://127.0.0.1:", 1).replacen(
                    "://*:",
                    "://127.0.0.1:",
                    1,
                ));
            }
        }
    }
    None
}

// With no RPC password set, BCHN writes a fresh cookie (`__cookie__:<hex>`)
// to `.cookie` in its network's data folder at every start
// (rpc/protocol.cpp), so a node on the same computer needs no password.
// Pickaxe reads it for a loopback address on BCHN's default RPC port, from
// BCHN's default data folders; `PICKAXE_NODE_RPC_COOKIE` names any other
// cookie file. A password in the URL or the environment comes first, and
// the cookie is read again for every call, so a node restart is picked up.

/// The cookie files BCHN would write for a node at `host:port`: only a
/// loopback host on mainnet's or Chipnet's default port (chainparamsbase.cpp:
/// 8332 with no network folder, 48332 in `chipnet`).
fn bchn_cookie_paths(host: &str, port: u16, data_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    let folder = match port {
        8332 => None,
        48332 => Some("chipnet"),
        _ => return Vec::new(),
    };
    if !loopback {
        return Vec::new();
    }
    data_dirs
        .iter()
        .map(|dir| match folder {
            Some(folder) => dir.join(folder).join(".cookie"),
            None => dir.join(".cookie"),
        })
        .collect()
}

/// BCHN's default data folder (util/system.cpp `GetDefaultDataDir`), and on
/// Linux also the folder of its systemd service (contrib/init/bitcoind.service).
fn bchn_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join("Bitcoin"));
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join("Library/Application Support/Bitcoin"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(home).join(".bitcoin"));
        }
        dirs.push(PathBuf::from("/var/lib/bitcoind"));
    }
    dirs
}

/// A cookie file's `user:password` line, if the file is readable and holds one.
fn read_cookie(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let cookie = text.trim();
    (cookie.contains(':') && !cookie.contains(char::is_whitespace)).then(|| cookie.to_owned())
}

/// The headers a synced node may have past its
/// blocks.
pub const SYNCED_LAG: u64 = 1;

/// What a BCH node says about itself: shown when a node is chosen and when
/// the ASIC server starts.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeInfo {
    /// Client and version from the node's user agent, such as
    /// "Bitcoin Cash Node 29.1.0".
    pub client: String,
    /// BCHN's chain name: "main" or "chip".
    pub chain: String,
    pub blocks: u64,
    pub headers: u64,
    /// True during the node's initial block download.
    pub syncing: bool,
    /// The node's estimate of how much of the chain it has checked, 0..=1.
    pub progress: f64,
}

impl NodeInfo {
    /// The network of the node's chain, if Pickaxe mines it.
    pub fn network(&self) -> Option<crate::config::MiningNetwork> {
        match self.chain.as_str() {
            "main" => Some(crate::config::MiningNetwork::Mainnet),
            "chip" => Some(crate::config::MiningNetwork::Chipnet),
            _ => None,
        }
    }

    /// Whether the node has the chain it knows of:
    /// out of its initial block download, with at most `SYNCED_LAG` header
    /// past its blocks (a new block's header arrives a moment before it).
    pub fn synced(&self) -> bool {
        !self.syncing && self.blocks + SYNCED_LAG >= self.headers
    }

    /// How much of the chain the node has checked, in whole percent.
    pub fn sync_percent(&self) -> u8 {
        (self.progress * 100.0).clamp(0.0, 100.0).floor() as u8
    }

    /// The client without its version, such as "Bitcoin Cash Node".
    pub fn client_name(&self) -> &str {
        match self.client.rsplit_once(' ') {
            Some((name, version)) if version.starts_with(|ch: char| ch.is_ascii_digit()) => name,
            _ => &self.client,
        }
    }

    /// One line for screens, such as
    /// "Bitcoin Cash Node 29.1.0 · synced at height 326900".
    pub fn summary(&self) -> String {
        if !self.synced() {
            format!(
                "{} · syncing, height {} of {} ({}%)",
                self.client,
                self.blocks,
                self.headers,
                self.sync_percent()
            )
        } else {
            format!("{} · synced at height {}", self.client, self.blocks)
        }
    }
}

/// "Bitcoin Cash Node 29.1.0" from a user agent such as
/// "/Bitcoin Cash Node:29.1.0(EB32.0)/". Text from the node is shown on
/// screen, so control characters are dropped and the length is capped.
fn client_from_subversion(subversion: &str) -> Option<String> {
    let first = subversion.trim_matches('/').split('/').next()?;
    let (name, version) = first.split_once(':')?;
    let version = version.split('(').next().unwrap_or(version);
    let client: String = format!("{} {}", name.trim(), version.trim())
        .chars()
        .filter(|ch| !ch.is_control())
        .take(64)
        .collect();
    (!name.trim().is_empty() && !version.trim().is_empty()).then_some(client)
}

/// Whether the node at `url` is on `network`'s chain, by its
/// fork block (see `MiningNetwork::fork_block`): proven once per node and
/// network; a node below the fork height is not proven yet and says so.
pub fn verify_chain(url: &str, network: crate::config::MiningNetwork) -> Result<(), String> {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static PROVEN: OnceLock<Mutex<HashSet<(String, &'static str)>>> = OnceLock::new();
    let proven = PROVEN.get_or_init(|| Mutex::new(HashSet::new()));
    let key = (redact_url(url), network.as_str());
    if proven
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&key)
    {
        return Ok(());
    }
    let (fork, expected) = network.fork_block();
    let blocks = rpc_call(url, "getblockcount", json!([]))?
        .as_u64()
        .ok_or("the node gave no block count")?;
    if blocks < u64::from(fork) {
        return Err(format!(
            "the node is syncing: height {blocks}, below the fork block at {fork}"
        ));
    }
    let block = rpc_call(url, "getblockhash", json!([fork]))?;
    if !block
        .as_str()
        .is_some_and(|block| block.eq_ignore_ascii_case(expected))
    {
        return Err(format!("the node is on {}", network.foreign_chain()));
    }
    proven
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key);
    Ok(())
}

// Saved nodes are checked
// What: a check of a node asks its chain and sync state, proves its chain by
// the fork block (BCH, not BTC; Chipnet, not testnet4), and tries gettxout,
// which following PHOTON needs; it says what it found in one line, never
// with a login.
// Why: a saved node that was down, on another chain, wanting its login or
// unable to follow PHOTON looked the same as a working one in the setup.
// Look here if: the setup shows a wrong status for a saved node.
/// What a check of a node found.
#[derive(Debug, Clone, PartialEq)]
pub enum NodeCheck {
    /// It answers on the network, and whether it can follow PHOTON.
    Ready {
        info: NodeInfo,
        follows_photon: bool,
    },
    NeedsLogin,
    /// It is on another chain, as "on Chipnet, not Mainnet" or "Bitcoin
    /// (BTC), not Bitcoin Cash".
    WrongChain(String),
    NoAnswer(String),
}

impl NodeCheck {
    /// One line for screens.
    pub fn summary(&self) -> String {
        match self {
            Self::Ready {
                info,
                follows_photon: true,
            } => format!("{} · follows PHOTON", info.summary()),
            Self::Ready { info, .. } => format!(
                "{} · cannot follow PHOTON (no gettxout): PHOTON jobs come from Fulcrum; BCH \
                 ASIC templates still work",
                info.summary()
            ),
            Self::NeedsLogin => {
                "wants its RPC login: add it as http://USER:PASSWORD@HOST:PORT".into()
            }
            Self::WrongChain(chain) => format!("{chain}: Pickaxe cannot use it"),
            Self::NoAnswer(reason) => format!("no answer ({reason})"),
        }
    }
}

/// Checks the node at `url` for `network` (see `NodeCheck`), with the
/// logins a URL, the environment and this computer's node files give.
pub fn check_node(url: &str, network: crate::config::MiningNetwork) -> NodeCheck {
    check_node_with(url, network, Credentials::Configured)
}

/// Checks a node the setup found for `network`, without sending the
/// environment's login or gRPC token to another computer: a probe proves
/// only that something answers on a port, not that it is the node the
/// operator meant (see `Credentials`).
pub(crate) fn check_node_for_discovery(
    url: &str,
    network: crate::config::MiningNetwork,
) -> NodeCheck {
    check_node_with(url, network, Credentials::LocalOnly)
}

fn check_node_with(
    url: &str,
    network: crate::config::MiningNetwork,
    credentials: Credentials,
) -> NodeCheck {
    let (connect, read) = (Duration::from_secs(3), Duration::from_secs(5));
    let label = |network: crate::config::MiningNetwork| match network {
        crate::config::MiningNetwork::Mainnet => "Mainnet",
        crate::config::MiningNetwork::Chipnet => "Chipnet",
    };
    let first_line = |error: String| error.lines().next().unwrap_or_default().to_owned();
    let info = match node_info_timed(url, connect, read, credentials) {
        Ok(info) => info,
        Err(error) if error == NODE_RPC_LOGIN_REFUSED => return NodeCheck::NeedsLogin,
        Err(error) => return NodeCheck::NoAnswer(first_line(error)),
    };
    match info.network() {
        Some(found) if found == network => {}
        Some(found) => {
            return NodeCheck::WrongChain(format!("on {}, not {}", label(found), label(network)))
        }
        None => {
            return NodeCheck::WrongChain(format!(
                "on the {} chain, not {}",
                if info.chain.is_empty() {
                    "unnamed"
                } else {
                    info.chain.as_str()
                },
                label(network)
            ))
        }
    }
    let (fork, expected) = network.fork_block();
    if info.blocks >= u64::from(fork) {
        match rpc_call_timed(
            url,
            "getblockhash",
            json!([fork]),
            connect,
            read,
            credentials,
        ) {
            Ok(block)
                if block
                    .as_str()
                    .is_some_and(|block| block.eq_ignore_ascii_case(expected)) => {}
            Ok(_) => return NodeCheck::WrongChain(network.foreign_chain().into()),
            Err(error) => return NodeCheck::NoAnswer(first_line(error)),
        }
    }
    let follows_photon = rpc_call_timed(
        url,
        "gettxout",
        json!(["00".repeat(32), 0]),
        connect,
        read,
        credentials,
    )
    .is_ok();
    NodeCheck::Ready {
        info,
        follows_photon,
    }
}

/// Asks a node for its client, chain and sync state.
pub fn node_info(url: &str) -> Result<NodeInfo, String> {
    node_info_timed(
        url,
        RPC_CONNECT_TIMEOUT,
        RPC_READ_TIMEOUT,
        Credentials::Configured,
    )
}

fn node_info_timed(
    url: &str,
    connect: Duration,
    read: Duration,
    credentials: Credentials,
) -> Result<NodeInfo, String> {
    // The chain first (a dead node fails once), then the client
    // name, which a node without getnetworkinfo leaves as the name its
    // gRPC or Cap'n Proto answer gives ("bchd", "Knuth"), or "BCH node".
    let chain = rpc_call_timed(
        url,
        "getblockchaininfo",
        json!([]),
        connect,
        read,
        credentials,
    )?;
    let network = rpc_call_timed(url, "getnetworkinfo", json!([]), connect, read, credentials).ok();
    let client = network
        .as_ref()
        .and_then(|network| network.get("subversion"))
        .and_then(Value::as_str)
        .and_then(client_from_subversion)
        .or_else(|| {
            chain
                .get("client")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "BCH node".into());
    Ok(NodeInfo {
        client,
        chain: chain
            .get("chain")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(16)
            .collect(),
        blocks: chain.get("blocks").and_then(Value::as_u64).unwrap_or(0),
        headers: chain.get("headers").and_then(Value::as_u64).unwrap_or(0),
        syncing: chain
            .get("initialblockdownload")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        progress: chain
            .get("verificationprogress")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    })
}

/// What answers at BCHN's default RPC address on this computer.
#[derive(Debug, Clone, PartialEq)]
pub enum LocalNode {
    /// Nothing answers there.
    Missing,
    /// A node answers but refuses the login: it has an RPC password set, or
    /// a cookie Pickaxe cannot read.
    NeedsLogin,
    /// A node answered with its report.
    Found(NodeInfo),
}

/// BCHN's RPC address on this computer for a network.
pub fn local_node_url(network: crate::config::MiningNetwork) -> &'static str {
    match network {
        crate::config::MiningNetwork::Mainnet => "http://127.0.0.1:8332",
        crate::config::MiningNetwork::Chipnet => "http://127.0.0.1:48332",
    }
}

/// Whether a saved node URL is the node `local_node_url` names: a loopback
/// host on the network's default port, over JSON-RPC, with or without a
/// login. (Knuth's gRPC or Cap'n Proto on the same port is another node.)
pub fn is_local_node_url(url: &str, network: crate::config::MiningNetwork) -> bool {
    let Ok(local) = parse_node_rpc_target(local_node_url(network)) else {
        return false;
    };
    parse_node_rpc_target(url).is_ok_and(|target| {
        target.scheme == local.scheme
            && target.port == local.port
            && target.path == local.path
            && (target.host.eq_ignore_ascii_case("localhost")
                || target
                    .host
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback()))
    })
}

/// Looks for a BCH node on this computer, briefly: refused connections take
/// about two seconds on Windows, so screens run this in the background.
pub fn probe_local_node(network: crate::config::MiningNetwork) -> LocalNode {
    match node_info_timed(
        local_node_url(network),
        Duration::from_secs(3),
        Duration::from_secs(5),
        Credentials::Configured,
    ) {
        Ok(info) => LocalNode::Found(info),
        Err(error) if error == NODE_RPC_LOGIN_REFUSED => LocalNode::NeedsLogin,
        Err(_) => LocalNode::Missing,
    }
}

/// Light block template from BCHN. Prefers `getblocktemplatelight`, falls back to `getblocktemplate`.
#[derive(Debug, Clone)]
pub struct BlockTemplate {
    pub endpoint: String,
    pub light: bool,
    pub job_id: Option<String>,
    pub previousblockhash: Option<String>,
    pub version: Option<u64>,
    pub raw: Value,
}

impl BlockTemplate {
    /// Prints a redacted summary of the connected native node.
    pub fn print_summary(&self) {
        println!(
            "node template via {} ({})",
            self.endpoint,
            if self.light {
                "getblocktemplatelight"
            } else {
                "getblocktemplate"
            }
        );
        if let Some(j) = &self.job_id {
            println!("  job_id: {j}");
        }
        if let Some(p) = &self.previousblockhash {
            println!("  prev:   {p}");
        }
        if let Some(h) = self.raw.get("height").and_then(|v| v.as_u64()) {
            println!("  height: {h}");
        }
    }
}

#[cfg(test)]
/// Converts compact target bits to a little-endian target hex string.
fn bits_to_target_le_hex(bits: u32) -> String {
    let exp = (bits >> 24) as i32;
    let mant = bits & 0x00ff_ffff;
    let mut target = [0u8; 32];
    if exp <= 3 {
        let m = mant >> (8 * (3 - exp) as u32);
        target[29] = ((m >> 16) & 0xff) as u8;
        target[30] = ((m >> 8) & 0xff) as u8;
        target[31] = (m & 0xff) as u8;
    } else {
        let idx = (32 - exp) as usize;
        if idx < 30 {
            target[idx] = ((mant >> 16) & 0xff) as u8;
            target[idx + 1] = ((mant >> 8) & 0xff) as u8;
            target[idx + 2] = (mant & 0xff) as u8;
        }
    }
    hex::encode(target.iter().rev().copied().collect::<Vec<_>>())
}

/// Fetches the native node’s current block template.
pub fn fetch_block_template(endpoints: &[String]) -> Result<BlockTemplate, String> {
    if endpoints.is_empty() {
        return Err("no node endpoints -- set `node http://user:pass@127.0.0.1:8332`".into());
    }
    let mut failures = Vec::new();
    let mut backoff_ms: u64 = 400;
    let light_params = json!([{"mode": "template", "capabilities": ["coinbasetxn", "workid"]}]);
    let gbt_params = json!([{"capabilities": ["coinbasetxn", "workid"]}]);
    for (i, url) in endpoints.iter().enumerate() {
        if i > 0 {
            thread::sleep(Duration::from_millis(backoff_ms));
            backoff_ms = (backoff_ms.saturating_mul(2)).min(8_000);
        }
        match rpc_call(url, "getblocktemplatelight", light_params.clone()) {
            Ok(v) => {
                let job_id = v
                    .get("job_id")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string());
                let prev = v
                    .get("previousblockhash")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string());
                let version = v.get("version").and_then(|x| x.as_u64());
                return Ok(BlockTemplate {
                    endpoint: redact_url(url),
                    light: true,
                    job_id,
                    previousblockhash: prev,
                    version,
                    raw: v,
                });
            }
            Err(e_light) => match rpc_call(url, "getblocktemplate", gbt_params.clone()) {
                Ok(v) => {
                    let prev = v
                        .get("previousblockhash")
                        .and_then(|x| x.as_str())
                        .map(|s| s.to_string());
                    let version = v.get("version").and_then(|x| x.as_u64());
                    return Ok(BlockTemplate {
                        endpoint: redact_url(url),
                        light: false,
                        job_id: None,
                        previousblockhash: prev,
                        version,
                        raw: v,
                    });
                }
                Err(e_gbt) => failures.push(format!(
                    "{}: light={e_light} | gbt={e_gbt}",
                    redact_url(url)
                )),
            },
        }
    }
    Err(format!(
        "All node template RPCs failed (ban-safe):\n{}",
        failures.join("\n")
    ))
}

/// Submit solved work. Prefers `submitblocklight` when `job_id` is set; else `submitblock`.
pub fn submit_block(
    endpoints: &[String],
    hexdata: &str,
    job_id: Option<&str>,
) -> Result<(String, Value), String> {
    let hex = hexdata.trim();
    if hex.is_empty() || !hex.len().is_multiple_of(2) || !hex.chars().all(|c| c.is_ascii_hexdigit())
    {
        return Err("block hex invalid".into());
    }
    if endpoints.is_empty() {
        return Err("no node endpoints".into());
    }
    let mut failures = Vec::new();
    let mut backoff_ms: u64 = 400;
    for (i, url) in endpoints.iter().enumerate() {
        if i > 0 {
            thread::sleep(Duration::from_millis(backoff_ms));
            backoff_ms = (backoff_ms.saturating_mul(2)).min(8_000);
        }
        if let Some(jid) = job_id {
            match rpc_call(url, "submitblocklight", json!([hex, jid])) {
                Ok(v) => return Ok((redact_url(url), v)),
                Err(e) => failures.push(format!("{}: submitblocklight: {e}", redact_url(url))),
            }
        }
        match rpc_call(url, "submitblock", json!([hex])) {
            Ok(v) => return Ok((redact_url(url), v)),
            Err(e) => failures.push(format!("{}: submitblock: {e}", redact_url(url))),
        }
    }
    Err(format!(
        "All node submit RPCs failed (ban-safe):\n{}",
        failures.join("\n")
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum NodeRpcScheme {
    Http,
    Https,
    /// gRPC without TLS: Knuth's, on this computer.
    Grpc,
    /// gRPC with TLS: bchd's.
    Grpcs,
    /// Knuth's Cap'n Proto.
    Capnp,
}

impl NodeRpcScheme {
    fn name(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Grpc => "grpc",
            Self::Grpcs => "grpcs",
            Self::Capnp => "capnp",
        }
    }

    /// The port a URL without one means: BCHN's and Knuth's RPC port,
    /// HTTPS's, and bchd's gRPC port.
    fn default_port(self) -> u16 {
        match self {
            Self::Http | Self::Grpc | Self::Capnp => 8332,
            Self::Https => 443,
            Self::Grpcs => 8335,
        }
    }

    fn tls(self) -> bool {
        matches!(self, Self::Https | Self::Grpcs)
    }
}

struct NodeRpcTarget {
    scheme: NodeRpcScheme,
    url_auth: Option<String>,
    host: String,
    port: u16,
    path: String,
    /// The SHA-256 of the one certificate this node may show (`#cert-sha256=`).
    pin: Option<[u8; 32]>,
    /// The node's own JSON-RPC port, for what its gRPC does not answer
    /// (`#rpc=`).
    rpc_port: Option<u16>,
}

// A node URL's fragment
// What: `#cert-sha256=<hex>` pins the node's TLS certificate (bchd's
// self-signed rpc.cert), and `&rpc=<port>` on a gRPC URL names the same
// node's JSON-RPC port for the calls gRPC does not answer (mining). The
// fragment is never sent to the node.
// Why: bchd's certificate is its own, not a CA's, so the system's check
// refuses it; and bchd's gRPC has no block templates while its JSON-RPC
// does, so one URL names the whole node.
// Look here if: a bchd node fails its TLS handshake, or mining on a gRPC
// URL says the node has no templates.
fn parse_fragment(fragment: &str) -> Result<(Option<[u8; 32]>, Option<u16>), String> {
    let (mut pin, mut rpc_port) = (None, None);
    for part in fragment.split('&').filter(|part| !part.is_empty()) {
        match part.split_once('=') {
            Some(("cert-sha256", value)) => {
                let bytes = hex::decode(value.replace(':', ""))
                    .ok()
                    .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
                    .ok_or("cert-sha256 must be a certificate's SHA-256 in hex")?;
                pin = Some(bytes);
            }
            Some(("rpc", value)) => {
                rpc_port = Some(
                    value
                        .parse::<u16>()
                        .ok()
                        .filter(|port| *port != 0)
                        .ok_or("rpc must be a port")?,
                );
            }
            _ => return Err(format!("unknown node URL setting: {part}")),
        }
    }
    Ok((pin, rpc_port))
}

/// Whether the node at `url` gives block templates: over JSON-RPC, or a
/// gRPC URL that names its JSON-RPC port (`#rpc=`). bchd's gRPC and Knuth's
/// gRPC and Cap'n Proto have no templates (`interface::METHODS`).
pub fn takes_templates(url: &str) -> bool {
    parse_node_rpc_target(url).is_ok_and(|target| {
        matches!(target.scheme, NodeRpcScheme::Http | NodeRpcScheme::Https)
            || target.rpc_port.is_some()
    })
}

/// Whether `host` is this computer (a loopback address or "localhost").
pub fn is_loopback_host(host: &str) -> bool {
    bchd::loopback(host)
}

// bchd found by the setup
// What: bchd's gRPC URL at `host:port`, with its JSON-RPC port (`#rpc=`)
// when bchd.conf on this computer names it. A bchd on this computer is
// checked against its own rpc.cert, read for each connection. Another one's
// certificate is read now and pinned in the URL (`#cert-sha256=`), which the
// setup shows: the miner can compare it with
// `openssl x509 -in rpc.cert -noout -fingerprint -sha256` on the node. A
// certificate that changes later is refused.
// Why: bchd's certificate is self-signed, so no system check accepts it,
// and a bchd needed its certificate copied over by hand. The JSON-RPC port
// is not guessed one below the gRPC port: bchd configures the two listeners
// independently, and a guessed port that another program holds would
// receive the mining calls. A remote bchd gets `#rpc=<port>` from the
// operator, who knows it.
// Look here if: a bchd found by the setup refuses its certificate, or has no
// templates.
pub fn bchd_url(host: &str, port: u16, timeout: Duration) -> Result<String, String> {
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let rpc = bchd::rpc_port(host, port);
    let with_rpc = |fragment: &str| match rpc {
        Some(rpc) if fragment.is_empty() => format!("grpcs://{authority}#rpc={rpc}"),
        Some(rpc) => format!("grpcs://{authority}#{fragment}&rpc={rpc}"),
        None if fragment.is_empty() => format!("grpcs://{authority}"),
        None => format!("grpcs://{authority}#{fragment}"),
    };
    if bchd::grpc_certificate_pin(host, port).is_some() {
        return Ok(with_rpc(""));
    }
    let certificate = crate::tls::peek_certificate(host, port, timeout)?;
    Ok(with_rpc(&format!(
        "cert-sha256={}",
        hex::encode(crate::tls::certificate_sha256(&certificate))
    )))
}

/// Extracts a valid mining target from a node RPC response.
fn parse_node_rpc_target(url: &str) -> Result<NodeRpcTarget, String> {
    let (url, fragment) = url.split_once('#').unwrap_or((url, ""));
    let (pin, rpc_port) = parse_fragment(fragment)?;
    let Some((scheme_text, rest)) = url.split_once("://") else {
        return Err("node URL must be http(s), grpc(s) or capnp".into());
    };
    let scheme = match scheme_text.to_ascii_lowercase().as_str() {
        "http" => NodeRpcScheme::Http,
        "https" => NodeRpcScheme::Https,
        "grpc" => NodeRpcScheme::Grpc,
        "grpcs" => NodeRpcScheme::Grpcs,
        "capnp" => NodeRpcScheme::Capnp,
        _ => return Err("node URL must be http(s), grpc(s) or capnp".into()),
    };
    if pin.is_some() && !scheme.tls() {
        return Err("cert-sha256 needs https:// or grpcs://".into());
    }
    if rpc_port.is_some() && !matches!(scheme, NodeRpcScheme::Grpc | NodeRpcScheme::Grpcs) {
        return Err("rpc= is for a gRPC URL".into());
    }
    let default_port = scheme.default_port();

    let path_start = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..path_start];
    let path = match rest.get(path_start..) {
        Some("") | None => "/".to_string(),
        Some(suffix) if suffix.starts_with('?') => format!("/{suffix}"),
        Some(suffix) => suffix.to_string(),
    };
    let (url_auth, hostport) = if let Some((auth, hostport)) = authority.rsplit_once('@') {
        if auth.is_empty() {
            return Err("node URL has empty userinfo".into());
        }
        (Some(auth.to_string()), hostport)
    } else {
        (None, authority)
    };
    if hostport.is_empty() {
        return Err("node URL is missing host".into());
    }

    let (host, port) = if let Some(bracketed) = hostport.strip_prefix('[') {
        let Some(close) = bracketed.find(']') else {
            return Err("node URL has malformed IPv6 host".into());
        };
        let host = &bracketed[..close];
        if host.is_empty() {
            return Err("node URL is missing host".into());
        }
        let suffix = &bracketed[close + 1..];
        let port = if suffix.is_empty() {
            default_port
        } else if let Some(port) = suffix.strip_prefix(':') {
            port.parse::<u16>().map_err(|_| "bad node port")?
        } else {
            return Err("node URL has malformed host/port".into());
        };
        (host.to_string(), port)
    } else {
        if hostport.matches(':').count() > 1 {
            return Err("IPv6 node hosts must use brackets".into());
        }
        match hostport.rsplit_once(':') {
            Some((host, port)) => {
                if host.is_empty() {
                    return Err("node URL is missing host".into());
                }
                (
                    host.to_string(),
                    port.parse::<u16>().map_err(|_| "bad node port")?,
                )
            }
            None => (hostport.to_string(), default_port),
        }
    };

    Ok(NodeRpcTarget {
        scheme,
        url_auth,
        host,
        port,
        path,
        pin,
        rpc_port,
    })
}

trait NodeRpcStream: Read + Write {}

/// Bind durable ASIC work to its RPC source without persisting credentials.
/// Credential rotation may resume pending blocks; another endpoint may not.
#[cfg(feature = "stratum-v2")]
pub(crate) fn rpc_source_identity(url: &str) -> Result<[u8; 32], String> {
    use sha2::{Digest, Sha256};
    let target = parse_node_rpc_target(url)?;
    let scheme = target.scheme.name();
    let bytes = serde_json::to_vec(&(
        "pickaxe-bch-full-template-v1",
        scheme,
        target.host.to_ascii_lowercase(),
        target.port,
        target.path,
    ))
    .map_err(|_| "cannot identify block submission source")?;
    Ok(Sha256::digest(bytes).into())
}
impl<T: Read + Write> NodeRpcStream for T {}

const RPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
// Per-attempt TCP connect cap inside `RPC_CONNECT_TIMEOUT`.
// What: each TCP dial attempt waits at most 2 seconds; a timeout retries once
// within the caller's remaining connect budget.
// Why: transient hangs on a single new SYN to the node stalled requests for 5
// to 12 seconds on chipnet while a second dial succeeded immediately.
// Look here if: slow remote links fail to connect in 2 seconds before retry.
const RPC_CONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);
const RPC_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
const RPC_POOL_MAX_IDLE_PER_TARGET: usize = 4;
const RPC_POOL_MAX_TARGETS: usize = 16;
const RPC_READ_TIMEOUT: Duration = Duration::from_secs(12);
const RPC_WRITE_TIMEOUT: Duration = Duration::from_secs(8);
const SCAN_TXOUTSET_READ_TIMEOUT: Duration = Duration::from_secs(180);

/// A pool's node checks a miner's whole declared block
/// (Job Declaration), which takes longer than a usual call on a large one.
const VALIDATE_BLOCK_READ_TIMEOUT: Duration = Duration::from_secs(30);

fn rpc_read_timeout(method: &str) -> Duration {
    match method {
        "scantxoutset" => SCAN_TXOUTSET_READ_TIMEOUT,
        "validateblocktemplate" => VALIDATE_BLOCK_READ_TIMEOUT,
        _ => RPC_READ_TIMEOUT,
    }
}

/// The largest reply read from a node, over any interface
/// What: 4 GiB, the most one P2P message (so one block) can carry. The
/// libraries' own defaults (gRPC 4 MiB, Cap'n Proto 64 MiB) do not apply.
/// Why: a block or a template is as large as the block size limit, which
/// follows ABLA (CHIP-2023-04) and has no fixed top; at 4 MiB a mainnet
/// template or block over 4 MiB already failed.
/// Look here if: a large block or template fails as "too large".
const MAX_REPLY_BYTES: usize = u32::MAX as usize;

/// The largest JSON-RPC reply that holds no block, mempool or UTXO scan: far
/// above one transaction of the 1 MB consensus maximum, decoded.
const MAX_SMALL_REPLY_BYTES: usize = 64 * 1024 * 1024;

// The largest JSON-RPC reply to each method
// What: `MAX_REPLY_BYTES` for a block, a full template, the mempool and a
// UTXO scan, `MAX_SMALL_REPLY_BYTES` for every other method.
// Why: a faulty node could send without end and fill the memory. A scan
// counts as large because anyone can send outputs to the PHOTON covenant; a
// small limit there would let them stop a node's miners.
// Look here if: a call fails with "the node's reply is over".
fn rpc_reply_limit(method: &str) -> usize {
    match method {
        "getblock" | "getblocktemplate" | "getrawmempool" | "scantxoutset" => MAX_REPLY_BYTES,
        _ => MAX_SMALL_REPLY_BYTES,
    }
}

/// Sends a JSON-RPC request and validates its response.
pub(crate) fn rpc_call(url: &str, method: &str, params: Value) -> Result<Value, String> {
    rpc_call_timed(
        url,
        method,
        params,
        RPC_CONNECT_TIMEOUT,
        rpc_read_timeout(method),
        Credentials::Configured,
    )
}

fn rpc_call_timed(
    url: &str,
    method: &str,
    params: Value,
    connect: Duration,
    read: Duration,
    credentials: Credentials,
) -> Result<Value, String> {
    let target = parse_node_rpc_target(url)?;
    match target.scheme {
        NodeRpcScheme::Http | NodeRpcScheme::Https => {
            json_rpc_call(&target, method, params, connect, read, credentials)
        }
        NodeRpcScheme::Grpc | NodeRpcScheme::Grpcs => {
            grpc_call(&target, method, params, connect, read, credentials)
        }
        NodeRpcScheme::Capnp => capnp_call(&target, method, params, connect, read, credentials),
    }
}

impl NodeRpcTarget {
    /// The same node's JSON-RPC at `port`, with this URL's login and pin.
    fn json_rpc_at(&self, port: u16) -> Self {
        Self {
            scheme: if self.scheme.tls() {
                NodeRpcScheme::Https
            } else {
                NodeRpcScheme::Http
            },
            url_auth: self.url_auth.clone(),
            host: self.host.clone(),
            port,
            path: "/".into(),
            pin: self.pin,
            rpc_port: None,
        }
    }

    /// The certificates this node may show: the URL's pin alone, a required
    /// local bchd pin alone (when credentials came from `bchd.conf`, forbidding
    /// system-CA fallback), or a local bchd's rpc.cert besides the system's
    /// check (see `tls::NodeCertificates`).
    fn tls_pins_with_required(&self, required_pin: Option<[u8; 32]>) -> (Vec<[u8; 32]>, bool) {
        if let Some(pin) = self.pin {
            return (vec![pin], true);
        }
        if let Some(pin) = required_pin {
            return (vec![pin], true);
        }
        let local_pin = match self.scheme {
            NodeRpcScheme::Grpcs => bchd::grpc_certificate_pin(&self.host, self.port),
            NodeRpcScheme::Https => bchd::rpc_certificate_pin(&self.host, self.port),
            _ => None,
        };
        (local_pin.into_iter().collect(), false)
    }
}

/// A call over gRPC; what gRPC does not answer goes to the node's own
/// JSON-RPC when the URL names its port (`#rpc=`).
fn grpc_call(
    target: &NodeRpcTarget,
    method: &str,
    params: Value,
    connect: Duration,
    read: Duration,
    credentials: Credentials,
) -> Result<Value, String> {
    if !target.scheme.tls() {
        plain_only_here(target, "Knuth gRPC")?;
    }
    #[cfg(feature = "node-grpc")]
    let result = grpc::call(target, method, params.clone(), connect, read, credentials);
    #[cfg(not(feature = "node-grpc"))]
    let result: Result<Value, String> =
        Err("this Pickaxe build has no gRPC: use the node's JSON-RPC".into());
    match (result, target.rpc_port) {
        (Err(error), Some(port)) if interface::is_not_offered(&error) => json_rpc_call(
            &target.json_rpc_at(port),
            method,
            params,
            connect,
            read,
            credentials,
        ),
        (result, _) => result,
    }
}

/// Knuth's gRPC and Cap'n Proto are plain text and listen only on its own
/// computer; Pickaxe sends a login over them to this computer only.
fn plain_only_here(target: &NodeRpcTarget, interface: &str) -> Result<(), String> {
    if bchd::loopback(&target.host) {
        return Ok(());
    }
    Err(format!(
        "{}: {interface} is plain text, for a node on this computer only; \
         reach it through an SSH tunnel, or use its JSON-RPC",
        target.host
    ))
}

/// A call over Knuth's Cap'n Proto.
fn capnp_call(
    target: &NodeRpcTarget,
    method: &str,
    params: Value,
    connect: Duration,
    read: Duration,
    credentials: Credentials,
) -> Result<Value, String> {
    #[cfg(feature = "node-capnp")]
    return capnp::call(target, method, params, connect, read, credentials);
    #[cfg(not(feature = "node-capnp"))]
    {
        let _ = (target, method, params, connect, read, credentials);
        Err("this Pickaxe build has no Cap'n Proto: use the node's JSON-RPC".into())
    }
}

fn json_rpc_http_request(
    target: &NodeRpcTarget,
    method: &str,
    params: &Value,
    auth: Option<&str>,
) -> String {
    let host = &target.host;
    let port = target.port;
    let path = &target.path;
    let body = json!({"jsonrpc":"1.0","id":"pickaxe","method":method,"params":params}).to_string();
    let host_header = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_header}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n",
        body.len()
    );
    if let Some(a) = auth {
        let b64 = simple_b64(a.as_bytes());
        req.push_str(&format!("Authorization: Basic {b64}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(&body);
    req
}

enum ExchangeError {
    /// Writing failed or the socket closed before any response byte arrived
    /// (typical of a pooled keep-alive connection closed by the node).
    BeforeResponse(String),
    /// The node answered or timed out after the request went out.
    AfterRequest(String),
}

struct ExchangeReply {
    result: Result<Value, String>,
    reusable: bool,
}

impl ExchangeError {
    fn into_message(self) -> String {
        match self {
            Self::BeforeResponse(message) | Self::AfterRequest(message) => message,
        }
    }
}

fn is_stale_socket_error(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionAborted
    )
}

struct ParsedHttpHeaders {
    status: Option<String>,
    connection_close: bool,
    chunked: bool,
    content_length: Option<usize>,
}

fn parse_http_headers(raw_headers: &[u8]) -> ParsedHttpHeaders {
    let text = String::from_utf8_lossy(raw_headers);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut status_parts = status_line.split_whitespace();
    let is_http_1_0 = status_parts.next() == Some("HTTP/1.0");
    let status = status_parts.next().map(str::to_owned);
    let mut saw_close = false;
    let mut saw_keep_alive = false;
    let mut chunked = false;
    let mut content_length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("connection") {
            for token in value.split(',').map(str::trim) {
                if token.eq_ignore_ascii_case("close") {
                    saw_close = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    saw_keep_alive = true;
                }
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if value.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse::<usize>().ok();
        }
    }
    let connection_close = saw_close || (is_http_1_0 && !saw_keep_alive);
    ParsedHttpHeaders {
        status,
        connection_close,
        chunked,
        content_length,
    }
}

fn read_more_for_chunked(
    stream: &mut dyn NodeRpcStream,
    buf: &mut Vec<u8>,
    wire_bytes: &mut usize,
    limit: usize,
) -> Result<usize, ExchangeError> {
    if *wire_bytes > limit {
        return Err(ExchangeError::AfterRequest(format!(
            "the node's reply is over {limit} bytes"
        )));
    }
    let max_add = limit.saturating_sub(*wire_bytes).saturating_add(1);
    let mut temp = [0u8; 8192];
    let want = temp.len().min(max_add);
    loop {
        match stream.read(&mut temp[..want]) {
            Ok(read) => {
                *wire_bytes = wire_bytes.saturating_add(read);
                if *wire_bytes > limit {
                    return Err(ExchangeError::AfterRequest(format!(
                        "the node's reply is over {limit} bytes"
                    )));
                }
                buf.extend_from_slice(&temp[..read]);
                return Ok(read);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(ExchangeError::AfterRequest(format!("read: {error}"))),
        }
    }
}

fn read_crlf_line(
    stream: &mut dyn NodeRpcStream,
    buf: &mut Vec<u8>,
    wire_bytes: &mut usize,
    limit: usize,
) -> Result<Vec<u8>, ExchangeError> {
    loop {
        if let Some(pos) = buf.windows(2).position(|window| window == b"\r\n") {
            let line = buf[..pos].to_vec();
            buf.drain(..pos + 2);
            return Ok(line);
        }
        if read_more_for_chunked(stream, buf, wire_bytes, limit)? == 0 {
            return Err(ExchangeError::AfterRequest(
                "read: unexpected end of chunked HTTP body".into(),
            ));
        }
    }
}

fn read_chunked_body(
    stream: &mut dyn NodeRpcStream,
    initial: &[u8],
    header_bytes: usize,
    limit: usize,
) -> Result<(Vec<u8>, bool), ExchangeError> {
    let mut buf = initial.to_vec();
    let mut wire_bytes = header_bytes.saturating_add(initial.len());
    if wire_bytes > limit {
        return Err(ExchangeError::AfterRequest(format!(
            "the node's reply is over {limit} bytes"
        )));
    }
    let mut body = Vec::new();
    loop {
        let size_line = read_crlf_line(stream, &mut buf, &mut wire_bytes, limit)?;
        let size_text = String::from_utf8_lossy(&size_line);
        let hex_size = size_text.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(hex_size, 16)
            .map_err(|_| ExchangeError::AfterRequest("malformed HTTP chunk size".into()))?;
        if chunk_size == 0 {
            // Drain any optional trailer headers until the terminating empty line.
            loop {
                let trailer = read_crlf_line(stream, &mut buf, &mut wire_bytes, limit)?;
                if trailer.is_empty() {
                    return Ok((body, buf.is_empty()));
                }
            }
        }
        let needed = chunk_size.checked_add(2).ok_or_else(|| {
            ExchangeError::AfterRequest(format!("the node's reply is over {limit} bytes"))
        })?;
        while buf.len() < needed {
            if read_more_for_chunked(stream, &mut buf, &mut wire_bytes, limit)? == 0 {
                return Err(ExchangeError::AfterRequest(
                    "read: unexpected end of chunked HTTP body".into(),
                ));
            }
        }
        if &buf[chunk_size..needed] != b"\r\n" {
            return Err(ExchangeError::AfterRequest(
                "malformed HTTP chunk terminator".into(),
            ));
        }
        body.extend_from_slice(&buf[..chunk_size]);
        buf.drain(..needed);
    }
}

/// Sends `req` and reads its framed HTTP/1.x reply, headers included, up to
/// `limit` bytes, reporting whether the socket can be reused for keep-alive.
fn json_rpc_exchange_framed(
    stream: &mut dyn NodeRpcStream,
    req: &str,
    limit: usize,
) -> Result<ExchangeReply, ExchangeError> {
    stream
        .write_all(req.as_bytes())
        .map_err(|e| ExchangeError::BeforeResponse(format!("write: {e}")))?;
    stream
        .flush()
        .map_err(|e| ExchangeError::BeforeResponse(format!("write: {e}")))?;

    let mut resp = Vec::new();
    let mut temp = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = resp.windows(4).position(|window| window == b"\r\n\r\n") {
            break Some(pos);
        }
        let max_add = limit.saturating_sub(resp.len()).saturating_add(1);
        let want = temp.len().min(max_add);
        match stream.read(&mut temp[..want]) {
            Ok(0) => {
                if resp.is_empty() {
                    return Err(ExchangeError::BeforeResponse(
                        "read: connection closed before response".into(),
                    ));
                }
                break None;
            }
            Ok(read) => {
                resp.extend_from_slice(&temp[..read]);
                if resp.len() > limit {
                    return Err(ExchangeError::AfterRequest(format!(
                        "the node's reply is over {limit} bytes"
                    )));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if resp.is_empty() && is_stale_socket_error(error.kind()) => {
                return Err(ExchangeError::BeforeResponse(format!("read: {error}")));
            }
            Err(error) => return Err(ExchangeError::AfterRequest(format!("read: {error}"))),
        }
    };
    let Some(header_end) = header_end else {
        return Err(ExchangeError::AfterRequest(
            "malformed HTTP response".into(),
        ));
    };
    let body_start = header_end + 4;
    let headers = parse_http_headers(&resp[..header_end]);
    // BCHN answers a wrong or missing login with HTTP 401 and no body.
    if headers.status.as_deref() == Some("401") {
        return Ok(ExchangeReply {
            result: Err(NODE_RPC_LOGIN_REFUSED.into()),
            reusable: false,
        });
    }

    let (body_bytes, reusable) = if headers.chunked {
        let (body, clean_end) = read_chunked_body(stream, &resp[body_start..], body_start, limit)?;
        (body, !headers.connection_close && clean_end)
    } else if let Some(content_length) = headers.content_length {
        let total_expected = body_start.checked_add(content_length).ok_or_else(|| {
            ExchangeError::AfterRequest(format!("the node's reply is over {limit} bytes"))
        })?;
        if total_expected > limit {
            return Err(ExchangeError::AfterRequest(format!(
                "the node's reply is over {limit} bytes"
            )));
        }
        while resp.len() < total_expected {
            let want = temp.len().min(total_expected - resp.len());
            match stream.read(&mut temp[..want]) {
                Ok(0) => {
                    return Err(ExchangeError::AfterRequest(
                        "read: unexpected end of HTTP body".into(),
                    ));
                }
                Ok(read) => resp.extend_from_slice(&temp[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(ExchangeError::AfterRequest(format!("read: {error}"))),
            }
        }
        let clean_end = resp.len() == total_expected;
        (
            resp[body_start..total_expected].to_vec(),
            !headers.connection_close && clean_end,
        )
    } else {
        let remaining_cap = limit.saturating_sub(resp.len()).saturating_add(1) as u64;
        stream
            .take(remaining_cap)
            .read_to_end(&mut resp)
            .map_err(|e| ExchangeError::AfterRequest(format!("read: {e}")))?;
        if resp.len() > limit {
            return Err(ExchangeError::AfterRequest(format!(
                "the node's reply is over {limit} bytes"
            )));
        }
        (resp[body_start..].to_vec(), false)
    };

    let body = String::from_utf8_lossy(&body_bytes);
    let v: Value = serde_json::from_str(body.trim())
        .map_err(|e| ExchangeError::AfterRequest(format!("json: {e}")))?;
    if let Some(err) = v.get("error") {
        if !err.is_null() {
            return Ok(ExchangeReply {
                result: Err(format!("rpc error: {err}")),
                reusable,
            });
        }
    }
    Ok(ExchangeReply {
        result: Ok(v.get("result").cloned().unwrap_or(Value::Null)),
        reusable,
    })
}

/// Sends `req` and reads its reply, headers included, up to `limit` bytes.
fn json_rpc_exchange(
    stream: &mut dyn NodeRpcStream,
    req: &str,
    limit: usize,
) -> Result<Value, String> {
    match json_rpc_exchange_framed(stream, req, limit) {
        Ok(reply) => reply.result,
        Err(error) => Err(error.into_message()),
    }
}

enum PooledStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl PooledStream {
    fn set_timeouts(&mut self, read: Duration, write: Duration) -> io::Result<()> {
        let socket = match self {
            Self::Plain(stream) => stream,
            Self::Tls(tls) => &mut tls.sock,
        };
        socket.set_read_timeout(Some(read))?;
        socket.set_write_timeout(Some(write))
    }
}

impl Read for PooledStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for PooledStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            Self::Tls(tls) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(tls) => tls.flush(),
        }
    }
}

// Keep-alive pool key for node JSON-RPC connections.
// What: includes scheme, host, port, path, Basic auth credentials, and TLS
// pin policy so distinct callers never share an authenticated socket or a
// differently pinned TLS session.
// Why: reusing connections avoids repeated TCP handshakes (which stalled for
// 5 to 12 seconds on chipnet) while keeping credentials and TLS policy
// strictly isolated.
// Look here if: pooled calls reuse a socket across targets or logins.
#[derive(Clone, PartialEq, Eq, Hash)]
struct RpcPoolKey {
    scheme: NodeRpcScheme,
    host: String,
    port: u16,
    path: String,
    auth: Option<String>,
    pins: Vec<[u8; 32]>,
    only_pins: bool,
}

struct PooledConnection {
    stream: PooledStream,
    last_used: Instant,
}

type RpcPoolMap = HashMap<RpcPoolKey, Vec<PooledConnection>>;

fn rpc_pool() -> &'static Mutex<RpcPoolMap> {
    static RPC_POOL: OnceLock<Mutex<RpcPoolMap>> = OnceLock::new();
    RPC_POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn prune_idle_entries(map: &mut RpcPoolMap, now: Instant) {
    map.retain(|_, entries| {
        entries
            .retain(|entry| now.saturating_duration_since(entry.last_used) < RPC_POOL_IDLE_TIMEOUT);
        !entries.is_empty()
    });
}

fn take_pooled(key: &RpcPoolKey) -> Option<PooledStream> {
    let mut map = rpc_pool().lock().ok()?;
    let now = Instant::now();
    let stream = map.get_mut(key).and_then(|entries| {
        entries
            .retain(|entry| now.saturating_duration_since(entry.last_used) < RPC_POOL_IDLE_TIMEOUT);
        entries.pop().map(|entry| entry.stream)
    });
    if map.get(key).is_some_and(Vec::is_empty) {
        map.remove(key);
    }
    stream
}

fn return_pooled(key: RpcPoolKey, stream: PooledStream) {
    let Ok(mut map) = rpc_pool().lock() else {
        return;
    };
    let now = Instant::now();
    prune_idle_entries(&mut map, now);
    if !map.contains_key(&key) && map.len() >= RPC_POOL_MAX_TARGETS {
        if let Some(oldest_key) = map
            .iter()
            .filter_map(|(candidate, entries)| {
                entries
                    .iter()
                    .map(|entry| entry.last_used)
                    .min()
                    .map(|used| (used, candidate.clone()))
            })
            .min_by_key(|(used, _)| *used)
            .map(|(_, candidate)| candidate)
        {
            map.remove(&oldest_key);
        }
    }
    let entries = map.entry(key).or_default();
    if entries.len() < RPC_POOL_MAX_IDLE_PER_TARGET {
        entries.push(PooledConnection {
            stream,
            last_used: now,
        });
    }
}

fn connect_with_retry<F, S>(budget: Duration, attempt_limit: Duration, mut dial: F) -> io::Result<S>
where
    F: FnMut(Duration) -> io::Result<S>,
{
    let started = Instant::now();
    let first_timeout = budget.min(attempt_limit);
    match dial(first_timeout) {
        Ok(stream) => Ok(stream),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(error);
            }
            dial(remaining.min(attempt_limit))
        }
        Err(error) => Err(error),
    }
}

fn connect_tcp(addr: SocketAddr, budget: Duration) -> Result<TcpStream, String> {
    connect_with_retry(budget, RPC_CONNECT_ATTEMPT_TIMEOUT, |timeout| {
        TcpStream::connect_timeout(&addr, timeout)
    })
    .map_err(|e| format!("connect: {e}"))
}

fn dial_rpc_stream(
    target: &NodeRpcTarget,
    addr: SocketAddr,
    connect: Duration,
    read: Duration,
    pins: &[[u8; 32]],
    only_pins: bool,
) -> Result<PooledStream, String> {
    let tcp_stream = connect_tcp(addr, connect)?;
    let _ = tcp_stream.set_read_timeout(Some(read));
    let _ = tcp_stream.set_write_timeout(Some(RPC_WRITE_TIMEOUT));
    if target.scheme.tls() {
        // Through rustls (see `tls`): the system's check, or the node's
        // own certificate when the URL pins it or it is a local bchd's.
        // Credentials loaded automatically from bchd.conf strictly require
        // the local rpc.cert pin without system-CA fallback.
        let tls = if pins.is_empty() {
            crate::tls::connect(target.host.as_str(), tcp_stream)?
        } else {
            let config = crate::tls::node_client_config(pins.to_vec(), only_pins, false)?;
            crate::tls::connect_node(target.host.as_str(), tcp_stream, config)?
        };
        Ok(PooledStream::Tls(Box::new(tls)))
    } else {
        Ok(PooledStream::Plain(tcp_stream))
    }
}

fn json_rpc_call(
    target: &NodeRpcTarget,
    method: &str,
    params: Value,
    connect: Duration,
    read: Duration,
    credentials: Credentials,
) -> Result<Value, String> {
    let (auth, required_bchd_pin) = node_rpc_basic_auth_with_pin(target, credentials)?;
    let req = json_rpc_http_request(target, method, &params, auth.as_deref());
    let (pins, only_pins) = if target.scheme.tls() {
        target.tls_pins_with_required(required_bchd_pin)
    } else {
        (Vec::new(), false)
    };
    let pool_key = RpcPoolKey {
        scheme: target.scheme,
        host: target.host.clone(),
        port: target.port,
        path: target.path.clone(),
        auth,
        pins: pins.clone(),
        only_pins,
    };
    let limit = rpc_reply_limit(method);

    if let Some(mut pooled) = take_pooled(&pool_key) {
        if pooled.set_timeouts(read, RPC_WRITE_TIMEOUT).is_ok() {
            match json_rpc_exchange_framed(&mut pooled, &req, limit) {
                Ok(reply) => {
                    if reply.reusable {
                        return_pooled(pool_key, pooled);
                    }
                    return reply.result;
                }
                Err(ExchangeError::BeforeResponse(_)) => {
                    // Socket went stale while idle; drop it and dial fresh once.
                }
                Err(ExchangeError::AfterRequest(message)) => {
                    return Err(message);
                }
            }
        }
    }

    let addr = (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve: {e}"))?
        .next()
        .ok_or_else(|| "resolve: no addrs".to_string())?;
    let mut fresh = dial_rpc_stream(target, addr, connect, read, &pins, only_pins)?;
    match json_rpc_exchange_framed(&mut fresh, &req, limit) {
        Ok(reply) => {
            if reply.reusable {
                return_pooled(pool_key, fresh);
            }
            reply.result
        }
        Err(error) => Err(error.into_message()),
    }
}

/// Base64-encodes credentials for the RPC authorization header.
fn simple_b64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i] as u32;
        let b1 = if i + 1 < data.len() {
            data[i + 1] as u32
        } else {
            0
        };
        let b2 = if i + 2 < data.len() {
            data[i + 2] as u32
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if i + 1 < data.len() {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if i + 2 < data.len() {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
        i += 3;
    }
    out
}

#[cfg(test)]
mod gbt_tests {
    use super::*;
    use crate::electrum::live_job_from_fulcrum_values;
    use crate::protocol::{COVENANT_LOCKING_BYTECODE_HEX, MAINNET_CATEGORY_HEX, MAINNET_PHOTON};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    const FIXTURE_HEADER_HEX: &str = "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c";

    fn serve_json_rpc_sequence(
        responses: Vec<(&'static str, Value)>,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for (expected_method, response_value) in responses {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                let (mut stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "timed out waiting for JSON-RPC method {expected_method}"
                            );
                            thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(error) => panic!("test JSON-RPC accept failed: {error}"),
                    }
                };
                stream
                    .set_nonblocking(false)
                    .expect("accepted JSON-RPC test socket must block until the request arrives");
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let read = stream.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(headers_end) =
                        request.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let headers_end = headers_end + 4;
                        let headers = String::from_utf8_lossy(&request[..headers_end]);
                        let content_length = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if request.len() >= headers_end + content_length {
                            break;
                        }
                    }
                }
                let body_start = request
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|index| index + 4)
                    .unwrap();
                let request_json: Value = serde_json::from_slice(&request[body_start..]).unwrap();
                assert_eq!(
                    request_json.get("method").and_then(Value::as_str),
                    Some(expected_method)
                );
                // `{"__rpc_error": ...}` answers as an RPC error.
                let body = match response_value.get("__rpc_error") {
                    Some(error) => json!({"result": null, "error": error, "id": "pickaxe"}),
                    None => json!({"result": response_value, "error": null, "id": "pickaxe"}),
                }
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (format!("http://{address}"), server)
    }

    fn assert_same_photon_state(left: &LiveJob, right: &LiveJob) {
        assert_eq!(left.height, right.height);
        assert_eq!(left.baton_txid, right.baton_txid);
        assert_eq!(left.baton_vout, right.baton_vout);
        assert_eq!(left.baton_height, right.baton_height);
        assert_eq!(left.baton_value_sats, right.baton_value_sats);
        assert_eq!(left.commitment_hex, right.commitment_hex);
        assert_eq!(left.token_amount, right.token_amount);
        assert_eq!(left.age, right.age);
        assert_eq!(left.target_le_hex, right.target_le_hex);
        assert_eq!(left.reward_raw, right.reward_raw);
    }

    #[test]
    fn bits_genesis_style_nonzero() {
        let h = bits_to_target_le_hex(0x1d00ffff);
        assert_eq!(h.len(), 64);
        assert_ne!(h, "00".repeat(32));
    }

    #[test]
    fn relay_fee_decimal_conversion_is_exact() {
        assert_eq!(decimal_bch_to_sats("0.00001000").unwrap(), 1_000);
        assert_eq!(decimal_bch_to_sats("0.00001234").unwrap(), 1_234);
        assert_eq!(decimal_bch_to_sats("1e-5").unwrap(), 1_000);
        assert!(decimal_bch_to_sats("0.000000001").is_err());
        assert!(decimal_bch_to_sats("-0.00001").is_err());
    }

    #[test]
    fn node_rpc_auth_uses_complete_env_pair_and_url_auth_takes_precedence() {
        assert_eq!(
            select_node_rpc_basic_auth(None, Some("rpc-user"), Some("rpc-password"))
                .unwrap()
                .as_deref(),
            Some("rpc-user:rpc-password")
        );
        assert_eq!(
            select_node_rpc_basic_auth(
                Some("url-user:url-password"),
                Some("rpc-user"),
                Some("rpc-password")
            )
            .unwrap()
            .as_deref(),
            Some("url-user:url-password")
        );
        assert!(select_node_rpc_basic_auth(None, Some("rpc-user"), None).is_err());
        assert!(select_node_rpc_basic_auth(None, None, Some("rpc-password")).is_err());
        assert_eq!(select_node_rpc_basic_auth(None, None, None).unwrap(), None);
    }

    // What: a discovery probe keeps the environment's login and gRPC token
    // at home, while a node the operator chose still gets them, and a node
    // on this computer keeps the login from its own files.
    // Why: discovery knows only that something answers on a port; the
    // operator's password or token must not reach that address before its
    // fingerprint is confirmed.
    // Look here if: discovery sends a login, or a chosen node stops
    // answering.
    #[test]
    fn a_discovery_probe_never_uses_the_environment_login() {
        for local in ["127.0.0.1", "localhost", "::1", "[::1]"] {
            assert!(
                uses_environment(local, Credentials::LocalOnly),
                "{local} is this computer"
            );
        }
        assert!(!uses_environment("192.168.1.20", Credentials::LocalOnly));
        assert_eq!(
            parse_node_rpc_target("grpc://192.168.1.20:8335#rpc=8334")
                .unwrap()
                .url_auth,
            None,
            "a discovered URL carries no login"
        );
        assert!(uses_environment("192.168.1.20", Credentials::Configured));
    }

    #[test]
    fn node_rpc_url_parsing_supports_https_defaults_auth_paths_and_ipv6() {
        let https =
            parse_node_rpc_target("https://rpc-user:rpc-password@node.example/rpc?mode=wallet")
                .unwrap();
        assert_eq!(https.scheme, NodeRpcScheme::Https);
        assert_eq!(https.url_auth.as_deref(), Some("rpc-user:rpc-password"));
        assert_eq!(https.host, "node.example");
        assert_eq!(https.port, 443);
        assert_eq!(https.path, "/rpc?mode=wallet");

        let http = parse_node_rpc_target("http://127.0.0.1").unwrap();
        assert_eq!(http.scheme, NodeRpcScheme::Http);
        assert_eq!(http.port, 8332);
        assert_eq!(http.path, "/");

        let explicit = parse_node_rpc_target("https://[::1]:18443/wallet/main").unwrap();
        assert_eq!(explicit.scheme, NodeRpcScheme::Https);
        assert_eq!(explicit.host, "::1");
        assert_eq!(explicit.port, 18443);
        assert_eq!(explicit.path, "/wallet/main");
    }

    // What: gRPC and Cap'n Proto URLs, their default ports, and the
    // fragment's settings at each edge: a pin of exactly 32 bytes, an `rpc=`
    // port from 1 to 65535, each only where it means something.
    // Why: a URL that half-parses would reach the node without its pin, or
    // send JSON-RPC calls to the wrong port.
    // Look here if: parse_fragment or parse_node_rpc_target changes.
    #[test]
    fn grpc_and_capnp_urls_and_their_settings_parse_exactly() {
        let pin = "ab".repeat(32);
        let bchd =
            parse_node_rpc_target(&format!("grpcs://192.168.1.20#cert-sha256={pin}&rpc=8334"))
                .unwrap();
        assert_eq!(bchd.scheme, NodeRpcScheme::Grpcs);
        assert_eq!(bchd.port, 8335);
        assert_eq!(bchd.pin, Some([0xab; 32]));
        assert_eq!(bchd.rpc_port, Some(8334));
        let json = bchd.json_rpc_at(8334);
        assert_eq!(
            (json.scheme, json.port, json.pin, json.rpc_port),
            (NodeRpcScheme::Https, 8334, Some([0xab; 32]), None)
        );
        // Colons between bytes, as openssl prints a fingerprint.
        let colons = vec!["ab"; 32].join(":");
        assert_eq!(
            parse_node_rpc_target(&format!("grpcs://h#cert-sha256={colons}"))
                .unwrap()
                .pin,
            Some([0xab; 32])
        );
        assert_eq!(
            parse_node_rpc_target("grpc://127.0.0.1").unwrap().port,
            8332
        );
        assert_eq!(parse_node_rpc_target("capnp://[::1]").unwrap().port, 8332);
        assert_eq!(
            parse_node_rpc_target("capnp://localhost:8332")
                .unwrap()
                .scheme,
            NodeRpcScheme::Capnp
        );

        // 31 and 33 bytes are not a SHA-256.
        assert!(
            parse_node_rpc_target(&format!("grpcs://h#cert-sha256={}", "ab".repeat(31))).is_err()
        );
        assert!(
            parse_node_rpc_target(&format!("grpcs://h#cert-sha256={}", "ab".repeat(33))).is_err()
        );
        // Ports 1 and 65535 are ports; 0 and 65536 are not.
        assert_eq!(
            parse_node_rpc_target("grpcs://h#rpc=1").unwrap().rpc_port,
            Some(1)
        );
        assert_eq!(
            parse_node_rpc_target("grpcs://h#rpc=65535")
                .unwrap()
                .rpc_port,
            Some(65535)
        );
        assert!(parse_node_rpc_target("grpcs://h#rpc=0").is_err());
        assert!(parse_node_rpc_target("grpcs://h#rpc=65536").is_err());
        // A pin needs TLS; `rpc=` needs gRPC; nothing else is a setting.
        assert!(parse_node_rpc_target(&format!("http://h#cert-sha256={pin}")).is_err());
        assert!(parse_node_rpc_target(&format!("grpc://h#cert-sha256={pin}")).is_err());
        assert!(parse_node_rpc_target(&format!("https://h#cert-sha256={pin}")).is_ok());
        assert!(parse_node_rpc_target("https://h#rpc=8334").is_err());
        assert!(parse_node_rpc_target("capnp://h#rpc=8334").is_err());
        assert!(parse_node_rpc_target("grpc://h#rpc=8334").is_ok());
        assert!(parse_node_rpc_target("grpcs://h#tls=off").is_err());
        assert!(parse_node_rpc_target("ftp://h").is_err());
        // An empty fragment is no setting.
        assert_eq!(parse_node_rpc_target("grpcs://h#").unwrap().pin, None);
    }

    #[test]
    fn node_rpc_request_preserves_http_path_host_and_basic_auth() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0, "client closed before completing request headers");
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request);
            assert!(request.starts_with("POST /wallet/main HTTP/1.1\r\n"));
            assert!(request.contains(&format!("\r\nHost: {address}\r\n")));
            assert!(request.contains("\r\nAuthorization: Basic dTpw\r\n"));
            assert!(request.contains("\"method\":\"getblockchaininfo\""));

            let body = r#"{"result":{"chain":"main"},"error":null,"id":"pickaxe"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        let endpoint = format!("http://u:p@{address}/wallet/main");
        let result = rpc_call(&endpoint, "getblockchaininfo", json!([])).unwrap();
        server.join().unwrap();
        assert_eq!(result.get("chain").and_then(Value::as_str), Some("main"));
    }

    // What: bitcoin.conf on this computer gives each network's RPC port and
    // its rpcuser/rpcpassword (or else that network's cookie), for loopback
    // targets only; a selected network's top-level rpcport applies to it.
    // Look here if: conf_login or BchnConf changes.
    #[test]
    fn bitcoin_conf_gives_the_port_and_login_for_loopback_only() {
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-conf-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(dir.join("chipnet")).unwrap();
        std::fs::write(
            dir.join("bitcoin.conf"),
            "server=1\nrpcuser=alice # the owner\nrpcpassword=secret\n[chip]\nrpcport=48555\n",
        )
        .unwrap();
        let dirs = [dir.clone()];
        let login = |url: &str| {
            node_rpc_login(
                &parse_node_rpc_target(url).unwrap(),
                None,
                None,
                None,
                &dirs,
            )
            .unwrap()
        };
        assert_eq!(
            login("http://127.0.0.1:48555").as_deref(),
            Some("alice:secret")
        );
        assert_eq!(
            login("http://127.0.0.1:8332").as_deref(),
            Some("alice:secret")
        );
        assert_eq!(login("http://192.168.0.5:48555"), None);
        assert_eq!(login("http://127.0.0.1:48332"), None);
        // chipnet=1 at the top level: its rpcport is Chipnet's, and without
        // a password the Chipnet cookie answers.
        std::fs::write(dir.join("bitcoin.conf"), "chipnet=1\nrpcport=48600\n").unwrap();
        std::fs::write(dir.join("chipnet").join(".cookie"), "__cookie__:22cc").unwrap();
        assert_eq!(
            login("http://localhost:48600").as_deref(),
            Some("__cookie__:22cc")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    // What: bitcoin.conf's zmqpubhashblock is found for the network whose
    // RPC port a node on this computer answers on, a bind-all address taken
    // as this computer; never for another computer or another port.
    // Look here if: conf_zmq changes.
    #[test]
    fn bitcoin_conf_names_the_zmq_block_notices() {
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-conf-zmq-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("bitcoin.conf"),
            "server=1\nzmqpubhashblock=tcp://0.0.0.0:28332\n[chip]\nrpcport=48555\nzmqpubhashblock=tcp://127.0.0.1:28555\n",
        )
        .unwrap();
        let dirs = [dir.clone()];
        assert_eq!(
            conf_zmq("127.0.0.1", 8332, &dirs).as_deref(),
            Some("tcp://127.0.0.1:28332")
        );
        assert_eq!(
            conf_zmq("localhost", 48555, &dirs).as_deref(),
            Some("tcp://127.0.0.1:28555")
        );
        assert_eq!(conf_zmq("192.168.0.5", 8332, &dirs), None);
        assert_eq!(conf_zmq("127.0.0.1", 9999, &dirs), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    // What: a saved cookie file logs in only at its own host and port (the
    // host in any case), after a login in the URL, and not once it is a
    // folder.
    // Look here if: cookie_for or node_host_port changes.
    #[test]
    fn a_saved_cookie_file_logs_in_only_at_its_host_and_port() {
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-saved-cookie-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cookie = dir.join(".cookie");
        std::fs::write(&cookie, "__cookie__:5a5a").unwrap();
        let (host, port) = node_host_port("http://Knuth-Box.local:8332").unwrap();
        let files = vec![(host, port, cookie.clone())];
        assert_eq!(
            cookie_for(&files, "knuth-box.local", 8332),
            Some(cookie.clone())
        );
        assert_eq!(cookie_for(&files, "knuth-box.local", 8333), None);
        assert_eq!(cookie_for(&files, "192.168.0.55", 8332), None);
        let login = |url: &str| {
            let target = parse_node_rpc_target(url).unwrap();
            let cookie = cookie_for(&files, &target.host, target.port);
            node_rpc_login(&target, None, None, cookie, &[]).unwrap()
        };
        assert_eq!(
            login("http://knuth-box.local:8332").as_deref(),
            Some("__cookie__:5a5a")
        );
        assert_eq!(
            login("http://u:p@knuth-box.local:8332").as_deref(),
            Some("u:p")
        );
        assert_eq!(login("http://knuth-box.local:8333"), None);
        let folder = vec![("knuth-box.local".to_owned(), 8332, dir.clone())];
        assert_eq!(cookie_for(&folder, "knuth-box.local", 8332), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_node_on_this_computer_logs_in_with_its_cookie() {
        let dir = std::env::temp_dir().join(format!("pickaxe-cookie-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("chipnet")).unwrap();
        std::fs::write(dir.join(".cookie"), "__cookie__:00aa\n").unwrap();
        std::fs::write(dir.join("chipnet").join(".cookie"), "__cookie__:11bb").unwrap();
        let dirs = [PathBuf::from("missing"), dir.clone()];
        let login = |url: &str, env: Option<(&str, &str)>, file: Option<PathBuf>| {
            node_rpc_login(
                &parse_node_rpc_target(url).unwrap(),
                env.map(|(user, _)| user),
                env.map(|(_, password)| password),
                file,
                &dirs,
            )
            .unwrap()
        };

        // BCHN's folder for the network on the default port, first readable
        // data folder wins.
        assert_eq!(
            login("http://127.0.0.1:8332", None, None).as_deref(),
            Some("__cookie__:00aa")
        );
        assert_eq!(
            login("http://localhost:48332", None, None).as_deref(),
            Some("__cookie__:11bb")
        );
        assert_eq!(
            login("http://[::1]:48332", None, None).as_deref(),
            Some("__cookie__:11bb")
        );
        // A password comes first; another computer or port gets no cookie.
        assert_eq!(
            login("http://u:p@127.0.0.1:48332", None, None).as_deref(),
            Some("u:p")
        );
        assert_eq!(
            login("http://127.0.0.1:48332", Some(("user", "pass")), None).as_deref(),
            Some("user:pass")
        );
        assert_eq!(login("http://192.168.0.55:48332", None, None), None);
        assert_eq!(login("http://127.0.0.1:18332", None, None), None);
        // A cookie file named by the environment applies to any node.
        assert_eq!(
            login(
                "http://192.168.0.55:48332",
                None,
                Some(dir.join("chipnet").join(".cookie"))
            )
            .as_deref(),
            Some("__cookie__:11bb")
        );

        std::fs::write(dir.join("chipnet").join(".cookie"), "no login here").unwrap();
        assert_eq!(login("http://127.0.0.1:48332", None, None), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_refused_login_is_named_and_a_node_reports_itself() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer).unwrap();
            stream
                .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        let refused = rpc_call(&format!("http://{address}"), "getnetworkinfo", json!([]));
        server.join().unwrap();
        assert_eq!(refused, Err(NODE_RPC_LOGIN_REFUSED.to_string()));

        // The chain first, then the client.
        let (url, server) = serve_json_rpc_sequence(vec![
            (
                "getblockchaininfo",
                json!({"chain": "chip", "blocks": 326900, "headers": 326900,
                    "initialblockdownload": false, "verificationprogress": 0.99999}),
            ),
            (
                "getnetworkinfo",
                json!({"subversion": "/Bitcoin Cash Node:29.1.0(EB32.0)/"}),
            ),
        ]);
        let info = node_info(&url).unwrap();
        server.join().unwrap();
        assert_eq!(info.client, "Bitcoin Cash Node 29.1.0");
        assert_eq!(info.network(), Some(crate::config::MiningNetwork::Chipnet));
        assert_eq!(
            info.summary(),
            "Bitcoin Cash Node 29.1.0 · synced at height 326900"
        );
        let syncing = NodeInfo {
            blocks: 120000,
            syncing: true,
            progress: 0.374,
            ..info.clone()
        };
        assert_eq!(
            syncing.summary(),
            "Bitcoin Cash Node 29.1.0 · syncing, height 120000 of 326900 (37%)"
        );
        // The setup's node row names the client
        // without its version and a syncing node's progress; a header that
        // arrived before its block is still synced, two are not.
        assert!(info.synced() && !syncing.synced());
        assert_eq!(syncing.sync_percent(), 37);
        assert_eq!(syncing.client_name(), "Bitcoin Cash Node");
        let behind = |headers| NodeInfo {
            headers,
            ..info.clone()
        };
        assert!(behind(info.blocks + SYNCED_LAG).synced());
        assert!(!behind(info.blocks + SYNCED_LAG + 1).synced());
        let knuth = NodeInfo {
            client: "BCH node".into(),
            ..info
        };
        assert_eq!(knuth.client_name(), "BCH node");
        assert_eq!(
            client_from_subversion("/Satoshi:27.0.0/").as_deref(),
            Some("Satoshi 27.0.0")
        );
        assert_eq!(client_from_subversion("garbage"), None);
        assert_eq!(
            client_from_subversion("/Evil\u{1b}[2J:1.0/").as_deref(),
            Some("Evil[2J 1.0")
        );
    }

    #[test]
    fn the_local_node_address_matches_saved_forms_of_it() {
        use crate::config::MiningNetwork::{Chipnet, Mainnet};
        assert_eq!(local_node_url(Chipnet), "http://127.0.0.1:48332");
        assert!(is_local_node_url("http://127.0.0.1:48332", Chipnet));
        assert!(is_local_node_url("http://u:p@localhost:48332", Chipnet));
        assert!(is_local_node_url("http://[::1]:48332/", Chipnet));
        assert!(!is_local_node_url("http://127.0.0.1:48332", Mainnet));
        assert!(!is_local_node_url("http://192.168.0.55:48332", Chipnet));
        assert!(!is_local_node_url(
            "http://127.0.0.1:48332/wallet/x",
            Chipnet
        ));
        assert!(is_local_node_url("http://127.0.0.1", Mainnet));
        assert!(!is_local_node_url("grpc://127.0.0.1:8332", Mainnet));
        assert!(!is_local_node_url("capnp://127.0.0.1:8332", Mainnet));
    }

    /// Opt-in: a real BCH node on this computer, found and reported as the
    /// setup screen shows it. `PICKAXE_TEST_LOCAL_NODE` is `chipnet` or
    /// `mainnet`; `PICKAXE_NODE_RPC_COOKIE` may name its cookie file.
    #[test]
    #[ignore = "needs a BCH node on this computer"]
    fn real_local_node_is_found_and_reported() {
        let network = match std::env::var("PICKAXE_TEST_LOCAL_NODE").as_deref() {
            Ok("mainnet") => crate::config::MiningNetwork::Mainnet,
            _ => crate::config::MiningNetwork::Chipnet,
        };
        match probe_local_node(network) {
            LocalNode::Found(info) => {
                println!("{}", info.summary());
                assert_eq!(info.network(), Some(network));
            }
            other => panic!("no usable node on this computer: {other:?}"),
        }
    }

    #[test]
    fn https_rpc_enters_verified_tls_path_without_leaking_credentials() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            drop(stream);
        });

        let endpoint = format!("https://rpc-user:rpc-password@{address}/rpc");
        let error = rpc_call(&endpoint, "getblockchaininfo", json!([])).unwrap_err();
        server.join().unwrap();
        assert!(
            error.starts_with("tls handshake:"),
            "unexpected error: {error}"
        );
        assert!(!error.contains("rpc-user"));
        assert!(!error.contains("rpc-password"));
        assert_eq!(redact_url(&endpoint), format!("https://***@{address}/rpc"));
    }

    #[test]
    fn node_connection_failure_redacts_embedded_credentials() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let endpoint = format!("http://rpc-user:rpc-password@{address}");

        let error = connect_failover(&[endpoint]).unwrap_err();

        assert!(!error.contains("rpc-user"));
        assert!(!error.contains("rpc-password"));
        assert!(error.contains(&format!("http://***@{address}")));
    }

    #[test]
    fn relay_policy_uses_live_mempool_minimum() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let read = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..read]);
            assert!(request.contains("\"method\":\"getmempoolinfo\""));
            let body = r#"{"result":{"mempoolminfee":0.00001234,"minrelaytxfee":0.00001000},"error":null,"id":"pickaxe"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        let endpoint = format!("http://{address}");
        let (reported_endpoint, policy) =
            fetch_relay_policy(std::slice::from_ref(&endpoint)).unwrap();
        server.join().unwrap();
        assert_eq!(reported_endpoint, endpoint);
        assert_eq!(policy.mempool_min_fee_sats_per_kb, 1_234);
    }

    /// A synced node's chain report.
    fn chain(name: &str, blocks: u64) -> Value {
        json!({"chain": name, "blocks": blocks, "headers": blocks,
            "initialblockdownload": false, "verificationprogress": 1.0})
    }

    // What: a check tells a BCH node that can follow PHOTON, a BTC node (its
    // fork block), a node on the other network, and a Chipnet-named node
    // with testnet4's fork block, each in one line.
    // Look here if: check_node changes.
    #[test]
    fn check_node_tells_bch_from_btc_and_chipnet_from_testnet4() {
        use crate::config::MiningNetwork;
        let agent = json!({"subversion": "/Bitcoin Cash Node:29.1.0(EB32.0)/"});
        let (_, bch) = MiningNetwork::Mainnet.fork_block();
        let (node, server) = serve_json_rpc_sequence(vec![
            ("getblockchaininfo", chain("main", 900_000)),
            ("getnetworkinfo", agent.clone()),
            ("getblockhash", json!(bch)),
            ("gettxout", Value::Null),
        ]);
        let check = check_node(&node, MiningNetwork::Mainnet);
        server.join().unwrap();
        assert!(matches!(
            check,
            NodeCheck::Ready {
                follows_photon: true,
                ..
            }
        ));
        assert_eq!(
            check.summary(),
            "Bitcoin Cash Node 29.1.0 · synced at height 900000 · follows PHOTON"
        );
        let (btc, server) = serve_json_rpc_sequence(vec![
            ("getblockchaininfo", chain("main", 900_000)),
            ("getnetworkinfo", agent.clone()),
            ("getblockhash", json!("00".repeat(32))),
        ]);
        assert_eq!(
            check_node(&btc, MiningNetwork::Mainnet).summary(),
            "Bitcoin (BTC), not Bitcoin Cash: Pickaxe cannot use it"
        );
        server.join().unwrap();
        let (chipnet, server) = serve_json_rpc_sequence(vec![
            ("getblockchaininfo", chain("chip", 300_000)),
            ("getnetworkinfo", agent.clone()),
        ]);
        assert_eq!(
            check_node(&chipnet, MiningNetwork::Mainnet),
            NodeCheck::WrongChain("on Chipnet, not Mainnet".into())
        );
        server.join().unwrap();
        let (testnet4, server) = serve_json_rpc_sequence(vec![
            ("getblockchaininfo", chain("chip", 300_000)),
            ("getnetworkinfo", agent),
            ("getblockhash", json!("ae".repeat(32))),
        ]);
        assert_eq!(
            check_node(&testnet4, MiningNetwork::Chipnet),
            NodeCheck::WrongChain("testnet4, not Chipnet".into())
        );
        server.join().unwrap();
    }

    // What: a node without gettxout (a Knuth node, -32601) answers but
    // cannot follow PHOTON, and one without getnetworkinfo is "BCH node".
    // Look here if: check_node or node_info_timed changes.
    #[test]
    fn a_node_without_gettxout_does_not_follow_photon() {
        use crate::config::MiningNetwork;
        let (_, chipnet) = MiningNetwork::Chipnet.fork_block();
        let missing = json!({"__rpc_error": {"code": -32601, "message": "Method not found"}});
        let (node, server) = serve_json_rpc_sequence(vec![
            ("getblockchaininfo", chain("chip", 300_000)),
            ("getnetworkinfo", missing.clone()),
            ("getblockhash", json!(chipnet)),
            ("gettxout", missing),
        ]);
        let check = check_node(&node, MiningNetwork::Chipnet);
        server.join().unwrap();
        let NodeCheck::Ready {
            info,
            follows_photon,
        } = &check
        else {
            panic!("{check:?}")
        };
        assert_eq!(info.client, "BCH node");
        assert!(!follows_photon);
        assert!(check
            .summary()
            .contains("cannot follow PHOTON (no gettxout)"));
    }

    // What: a node is refused its login or not reached at all, each said in
    // one line with no login in it.
    #[test]
    fn a_node_check_names_a_refused_login_or_no_answer() {
        use crate::config::MiningNetwork;
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://user:secret@{}", closed.local_addr().unwrap());
        drop(closed);
        let check = check_node(&url, MiningNetwork::Chipnet);
        assert!(matches!(check, NodeCheck::NoAnswer(_)), "{check:?}");
        assert!(!check.summary().contains("secret"));
        assert!(NodeCheck::NeedsLogin
            .summary()
            .contains("wants its RPC login"));
    }

    // What: a node's fork block proves its chain: the right block passes and
    // is not asked again; another block is Bitcoin (BTC) on mainnet; a node
    // below the fork height is still syncing.
    // Look here if: verify_chain changes.
    #[test]
    fn verify_chain_tells_bch_from_btc() {
        use crate::config::MiningNetwork;
        let (_, bch) = MiningNetwork::Mainnet.fork_block();
        let (endpoint, server) = serve_json_rpc_sequence(vec![
            ("getblockcount", json!(900_000)),
            ("getblockhash", json!(bch)),
        ]);
        verify_chain(&endpoint, MiningNetwork::Mainnet).unwrap();
        verify_chain(&endpoint, MiningNetwork::Mainnet).unwrap();
        server.join().unwrap();
        let (btc, server) = serve_json_rpc_sequence(vec![
            ("getblockcount", json!(900_000)),
            (
                "getblockhash",
                json!("00000000000000000019f112ec0a9982926f1258cdcc558dd7c3b7e5dc7fa148"),
            ),
        ]);
        let error = verify_chain(&btc, MiningNetwork::Mainnet).unwrap_err();
        assert!(error.contains("Bitcoin (BTC), not Bitcoin Cash"), "{error}");
        server.join().unwrap();
        let (young, server) = serve_json_rpc_sequence(vec![("getblockcount", json!(100))]);
        let error = verify_chain(&young, MiningNetwork::Chipnet).unwrap_err();
        assert!(error.contains("syncing"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn mempool_acceptance_preserves_policy_rejection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let txid = "11".repeat(32);
        let expected_txid = txid.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let read = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..read]);
            assert!(request.contains("\"method\":\"testmempoolaccept\""));
            assert!(request.contains("[[\"0200\"],false]"));
            let body = format!(
                "{{\"result\":[{{\"txid\":\"{txid}\",\"allowed\":false,\"reject-reason\":\"dust\",\"reject-details\":\"policy floor\"}}],\"error\":null,\"id\":\"pickaxe\"}}"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        let endpoint = format!("http://{address}");
        let (reported_endpoint, acceptance) =
            test_mempool_accept(std::slice::from_ref(&endpoint), "0200").unwrap();
        server.join().unwrap();
        assert_eq!(reported_endpoint, endpoint);
        assert_eq!(acceptance.txid, expected_txid);
        assert!(!acceptance.allowed);
        assert_eq!(acceptance.reject_reason.as_deref(), Some("dust"));
        assert_eq!(acceptance.reject_details.as_deref(), Some("policy floor"));
    }

    #[test]
    fn native_photon_state_matches_canonical_fulcrum_state() {
        let txid = "11".repeat(32);
        let bestblock = "22".repeat(32);
        let target = "ae9b80bd66e57a8a081b68832ee48cf7f1be0d06ab3e33a34c1e61f014000000";
        let commitment = format!("01000000{target}");
        let token_amount = "2100000000000000";
        let token_data = json!({
            "category": MAINNET_CATEGORY_HEX,
            "amount": token_amount,
            "nft": {
                "capability": "mutable",
                "commitment": commitment,
            }
        });
        let txout = json!({
            "bestblock": bestblock,
            "confirmations": 11,
            "value": 0.15971500,
            "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
            "tokenData": token_data,
        });
        let scan = json!({
            "success": true,
            "height": 1000,
            "bestblock": bestblock,
            "unspents": [{
                "txid": txid,
                "vout": 0,
                "scriptPubKey": COVENANT_LOCKING_BYTECODE_HEX,
                "amount": 0.15971500,
                "height": 990,
                "tokenData": token_data,
            }]
        });
        let (endpoint, server) = serve_json_rpc_sequence(vec![
            ("scantxoutset", scan),
            ("gettxout", txout.clone()),
            ("getbestblockhash", json!(bestblock.clone())),
            ("gettxout", txout.clone()),
            (
                "getblockchaininfo",
                json!({"blocks": 1000, "bestblockhash": bestblock.clone()}),
            ),
            ("gettxout", txout.clone()),
            ("getbestblockhash", json!(bestblock.clone())),
            ("gettxout", txout),
        ]);
        let mut native_session =
            NativePhotonSession::connect_failover(std::slice::from_ref(&endpoint), &MAINNET_PHOTON)
                .unwrap();
        let native = native_session.snapshot().job.clone();
        let refreshed = native_session.refresh().unwrap();
        server.join().unwrap();

        let fulcrum = live_job_from_fulcrum_values(
            "wss://fixture.invalid",
            json!(["Fulcrum", "1.5"]),
            &json!({"height": 1000, "hex": FIXTURE_HEADER_HEX}),
            &json!([{
                "tx_hash": txid,
                "tx_pos": 0,
                "height": 990,
                "value": 15_971_500,
                "token_data": {
                    "category": MAINNET_CATEGORY_HEX,
                    "amount": token_amount,
                    "nft": {
                        "capability": "mutable",
                        "commitment": commitment,
                    }
                }
            }]),
        )
        .unwrap();

        assert_same_photon_state(&native, &fulcrum);
        assert_same_photon_state(&refreshed.job, &fulcrum);
        assert_eq!(refreshed.tip_hash, bestblock);

        let native_snapshot = LiveStateSnapshot {
            tip_hash: bestblock.clone(),
            job: native.clone(),
        };
        let mut canonical_snapshot = LiveStateSnapshot {
            tip_hash: bestblock,
            job: fulcrum.clone(),
        };
        verify_photon_state_equivalence(&native_snapshot, &canonical_snapshot).unwrap();

        canonical_snapshot.tip_hash = "23".repeat(32);
        let tip_error =
            verify_photon_state_equivalence(&native_snapshot, &canonical_snapshot).unwrap_err();
        assert!(tip_error.contains("tip mismatch"), "{tip_error}");

        canonical_snapshot = native_snapshot.clone();
        canonical_snapshot.job.baton_value_sats += 1;
        let field_error =
            verify_photon_state_equivalence(&native_snapshot, &canonical_snapshot).unwrap_err();
        assert!(field_error.contains("baton_value_sats"), "{field_error}");
        assert_eq!(native.age, 10);
    }

    #[test]
    fn a_baton_spent_in_a_new_block_is_followed_without_a_utxo_scan() {
        // What: the cached baton (33…:0, read at height 1000) was spent in
        // block 1001; refresh finds the spend in that block with getblock and
        // reads the new baton with gettxout. The scripted node has no
        // scantxoutset, as Knuth has none: calling it would break the script.
        // Look here if: a node without scantxoutset loses the baton after a
        // block.
        let txid = "33".repeat(32);
        let successor_txid = "55".repeat(32);
        let bestblock = "44".repeat(32);
        let block_hash = "66".repeat(32);
        let confirmed_commitment = format!(
            "01000000{}",
            "ae9b80bd66e57a8a081b68832ee48cf7f1be0d06ab3e33a34c1e61f014000000"
        );
        let successor_commitment = format!(
            "02000000{}",
            "ab9b80bd66e57a8a081b68832ee48cf7f1be0d06ab3e33a34c1e61f014000000"
        );
        let cached = live_job_from_fulcrum_values(
            "wss://fixture.invalid",
            json!(["Fulcrum", "1.5"]),
            &json!({"height": 1000, "hex": FIXTURE_HEADER_HEX}),
            &json!([{
                "tx_hash": txid,
                "tx_pos": 0,
                "height": 990,
                "value": 15_971_500,
                "token_data": {
                    "category": MAINNET_CATEGORY_HEX,
                    "amount": "2100000000000000",
                    "nft": {"capability": "mutable", "commitment": confirmed_commitment}
                }
            }]),
        )
        .unwrap();
        assert_eq!(cached.height, 1000);
        let successor_token_data = json!({
            "category": MAINNET_CATEGORY_HEX,
            "amount": "2099995000000001",
            "nft": {"capability": "mutable", "commitment": successor_commitment}
        });
        let block = json!({
            "hash": block_hash,
            "height": 1001,
            "tx": [{
                "txid": "77".repeat(32),
                "vin": [{"coinbase": "03e90300"}],
                "vout": [{"n": 0, "value": 3.125, "scriptPubKey": {"hex": "6a"}}]
            }, {
                "txid": successor_txid,
                "vin": [{"txid": txid, "vout": 0}],
                "vout": [{
                    "n": 0,
                    "value": 0.15970885,
                    "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
                    "tokenData": successor_token_data
                }]
            }]
        });
        let successor_txout = json!({
            "bestblock": bestblock,
            "confirmations": 1,
            "value": 0.15970885,
            "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
            "tokenData": successor_token_data,
        });
        let (endpoint, server) = serve_json_rpc_sequence(vec![
            (
                "getblockchaininfo",
                json!({"blocks": 1001, "bestblockhash": bestblock.clone()}),
            ),
            ("gettxout", Value::Null),
            ("getblockhash", json!(block_hash)),
            ("getblock", block),
            ("gettxout", successor_txout.clone()),
            ("getbestblockhash", json!(bestblock.clone())),
            ("gettxout", successor_txout),
        ]);
        let mut session =
            NativePhotonSession::unverified_for_test(&endpoint, &MAINNET_PHOTON, &cached);
        let refreshed = session.refresh().unwrap();
        server.join().unwrap();
        assert_eq!(refreshed.job.baton_txid, successor_txid);
        assert_eq!(refreshed.job.baton_vout, 0);
        assert_eq!(refreshed.job.baton_height, 1001);
        assert_eq!(refreshed.job.height, 1001);
        assert_eq!(refreshed.tip_hash, bestblock);
    }

    #[test]
    fn native_photon_state_matches_fulcrum_unconfirmed_successor() {
        let txid = "33".repeat(32);
        let successor_txid = "55".repeat(32);
        let bestblock = "44".repeat(32);
        let confirmed_commitment = format!(
            "01000000{}",
            "ae9b80bd66e57a8a081b68832ee48cf7f1be0d06ab3e33a34c1e61f014000000"
        );
        let successor_commitment = format!(
            "02000000{}",
            "ab9b80bd66e57a8a081b68832ee48cf7f1be0d06ab3e33a34c1e61f014000000"
        );
        let successor_token_amount = "2099995000000001";
        let scan = json!({
            "success": true,
            "height": 1000,
            "bestblock": bestblock,
            "unspents": [{
                "txid": txid,
                "vout": 0,
                "scriptPubKey": COVENANT_LOCKING_BYTECODE_HEX,
                "amount": 0.15971500,
                "height": 990,
                "tokenData": {
                    "category": MAINNET_CATEGORY_HEX,
                    "amount": "2100000000000000",
                    "nft": {"capability": "mutable", "commitment": confirmed_commitment}
                }
            }]
        });
        let successor_token_data = json!({
            "category": MAINNET_CATEGORY_HEX,
            "amount": successor_token_amount,
            "nft": {"capability": "mutable", "commitment": successor_commitment}
        });
        let mempool = json!({
            successor_txid.clone(): {
                "size": 615,
                "time": 1234,
                "depends": [],
                "spentby": []
            }
        });
        let successor_transaction = json!({
            "txid": successor_txid,
            "vin": [{"txid": txid, "vout": 0}],
            "vout": [{
                "n": 0,
                "value": 0.15970885,
                "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
                "tokenData": successor_token_data
            }, {
                "n": 1,
                "value": 0.00000546,
                "scriptPubKey": {"hex": "76a914000000000000000000000000000000000000000088ac"}
            }]
        });
        let successor_txout = json!({
            "bestblock": bestblock,
            "confirmations": 0,
            "value": 0.15970885,
            "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
            "tokenData": successor_token_data,
        });
        let (endpoint, server) = serve_json_rpc_sequence(vec![
            ("scantxoutset", scan),
            ("gettxout", Value::Null),
            ("getrawmempool", mempool),
            ("getrawtransaction", successor_transaction),
            ("getbestblockhash", json!(bestblock.clone())),
            ("gettxout", successor_txout),
        ]);
        let native =
            fetch_photon_live_job(std::slice::from_ref(&endpoint), &MAINNET_PHOTON).unwrap();
        server.join().unwrap();

        let fulcrum = live_job_from_fulcrum_values(
            "wss://fixture.invalid",
            json!(["Fulcrum", "1.5"]),
            &json!({"height": 1000, "hex": FIXTURE_HEADER_HEX}),
            &json!([{
                "tx_hash": successor_txid,
                "tx_pos": 0,
                "height": 0,
                "value": 15_970_885,
                "token_data": {
                    "category": MAINNET_CATEGORY_HEX,
                    "amount": successor_token_amount,
                    "nft": {
                        "capability": "mutable",
                        "commitment": successor_commitment,
                    }
                }
            }]),
        )
        .unwrap();

        assert_same_photon_state(&native, &fulcrum);
        assert_eq!(native.baton_height, 0);
        assert_eq!(native.age, 0);
    }

    #[test]
    fn native_photon_state_follows_baton_descendant_past_reward_child() {
        let confirmed_txid = "81".repeat(32);
        let first_txid = "82".repeat(32);
        let reward_child_txid = "83".repeat(32);
        let final_txid = "84".repeat(32);
        let bestblock = "85".repeat(32);
        let target = "ae9b80bd66e57a8a081b68832ee48cf7f1be0d06ab3e33a34c1e61f014000000";
        let confirmed_commitment = format!("01000000{target}");
        let first_commitment = format!("02000000{target}");
        let final_commitment = format!("03000000{target}");
        let first_token_amount = "2099995000000001";
        let final_token_amount = "2099990000011906";

        let scan = json!({
            "success": true,
            "height": 1000,
            "bestblock": bestblock,
            "unspents": [{
                "txid": confirmed_txid,
                "vout": 0,
                "scriptPubKey": COVENANT_LOCKING_BYTECODE_HEX,
                "amount": 0.15971500,
                "height": 990,
                "tokenData": {
                    "category": MAINNET_CATEGORY_HEX,
                    "amount": "2100000000000000",
                    "nft": {"capability": "mutable", "commitment": confirmed_commitment}
                }
            }]
        });
        let first_token_data = json!({
            "category": MAINNET_CATEGORY_HEX,
            "amount": first_token_amount,
            "nft": {"capability": "mutable", "commitment": first_commitment}
        });
        let final_token_data = json!({
            "category": MAINNET_CATEGORY_HEX,
            "amount": final_token_amount,
            "nft": {"capability": "mutable", "commitment": final_commitment}
        });
        let mempool = json!({
            first_txid.clone(): {
                "time": 100,
                "depends": [],
                "spentby": [reward_child_txid.clone(), final_txid.clone()]
            },
            reward_child_txid.clone(): {
                "time": 101,
                "depends": [first_txid.clone()],
                "spentby": []
            },
            final_txid.clone(): {
                "time": 102,
                "depends": [first_txid.clone()],
                "spentby": []
            }
        });
        let first_transaction = json!({
            "txid": first_txid,
            "vin": [{"txid": confirmed_txid, "vout": 0}],
            "vout": [{
                "n": 0,
                "value": 0.15970885,
                "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
                "tokenData": first_token_data
            }, {
                "n": 1,
                "value": 0.00000546,
                "scriptPubKey": {"hex": "76a914000000000000000000000000000000000000000088ac"}
            }]
        });
        let reward_child = json!({
            "txid": reward_child_txid,
            "vin": [{"txid": first_txid, "vout": 1}],
            "vout": [{
                "n": 0,
                "value": 0.00000300,
                "scriptPubKey": {"hex": "76a914111111111111111111111111111111111111111188ac"}
            }]
        });
        let final_transaction = json!({
            "txid": final_txid,
            "vin": [{"txid": first_txid, "vout": 0}],
            "vout": [{
                "n": 0,
                "value": 0.15970270,
                "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
                "tokenData": final_token_data
            }, {
                "n": 1,
                "value": 0.00000546,
                "scriptPubKey": {"hex": "76a914222222222222222222222222222222222222222288ac"}
            }]
        });
        let final_txout = json!({
            "bestblock": bestblock,
            "confirmations": 0,
            "value": 0.15970270,
            "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
            "tokenData": final_token_data,
        });

        let (endpoint, server) = serve_json_rpc_sequence(vec![
            ("scantxoutset", scan),
            ("gettxout", Value::Null),
            ("getrawmempool", mempool),
            ("getrawtransaction", first_transaction),
            ("getrawtransaction", reward_child),
            ("getrawtransaction", final_transaction),
            ("getbestblockhash", json!(bestblock.clone())),
            ("gettxout", final_txout),
        ]);
        let native =
            fetch_photon_live_job(std::slice::from_ref(&endpoint), &MAINNET_PHOTON).unwrap();
        server.join().unwrap();

        let fulcrum = live_job_from_fulcrum_values(
            "wss://fixture.invalid",
            json!(["Fulcrum", "1.5"]),
            &json!({"height": 1000, "hex": FIXTURE_HEADER_HEX}),
            &json!([{
                "tx_hash": final_txid,
                "tx_pos": 0,
                "height": 0,
                "value": 15_970_270,
                "token_data": {
                    "category": MAINNET_CATEGORY_HEX,
                    "amount": final_token_amount,
                    "nft": {
                        "capability": "mutable",
                        "commitment": final_commitment,
                    }
                }
            }]),
        )
        .unwrap();

        assert_same_photon_state(&native, &fulcrum);
        assert_eq!(native.baton_txid, final_txid);
    }

    #[test]
    fn native_photon_state_fails_closed_when_mempool_successor_cannot_be_proven() {
        let txid = "66".repeat(32);
        let bestblock = "77".repeat(32);
        let commitment = format!(
            "01000000{}",
            "ae9b80bd66e57a8a081b68832ee48cf7f1be0d06ab3e33a34c1e61f014000000"
        );
        let scan = json!({
            "success": true,
            "height": 1000,
            "bestblock": bestblock,
            "unspents": [{
                "txid": txid,
                "vout": 0,
                "scriptPubKey": COVENANT_LOCKING_BYTECODE_HEX,
                "amount": 0.15971500,
                "height": 990,
                "tokenData": {
                    "category": MAINNET_CATEGORY_HEX,
                    "amount": "2100000000000000",
                    "nft": {"capability": "mutable", "commitment": commitment}
                }
            }]
        });
        let (endpoint, server) = serve_json_rpc_sequence(vec![
            ("scantxoutset", scan),
            ("gettxout", Value::Null),
            ("getrawmempool", json!({})),
        ]);
        let error =
            fetch_photon_live_job(std::slice::from_ref(&endpoint), &MAINNET_PHOTON).unwrap_err();
        server.join().unwrap();

        assert!(
            error.contains("no canonical successor could be proven"),
            "{error}"
        );
    }

    #[test]
    fn native_photon_state_accepts_two_input_settlement_successor() {
        let confirmed_txid = "a1".repeat(32);
        let settlement_txid = "a2".repeat(32);
        let funding_txid = "a3".repeat(32);
        let bestblock = "a4".repeat(32);
        let target = "ae9b80bd66e57a8a081b68832ee48cf7f1be0d06ab3e33a34c1e61f014000000";
        let confirmed_commitment = format!("01000000{target}");
        let settlement_commitment = format!("02000000{target}");
        let settlement_token_amount = "2099990000011906";
        let scan = json!({
            "success": true,
            "height": 1000,
            "bestblock": bestblock,
            "unspents": [{
                "txid": confirmed_txid,
                "vout": 0,
                "scriptPubKey": COVENANT_LOCKING_BYTECODE_HEX,
                "amount": 0.15971500,
                "height": 990,
                "tokenData": {
                    "category": MAINNET_CATEGORY_HEX,
                    "amount": "2100000000000000",
                    "nft": {"capability": "mutable", "commitment": confirmed_commitment}
                }
            }]
        });
        let settlement_token_data = json!({
            "category": MAINNET_CATEGORY_HEX,
            "amount": settlement_token_amount,
            "nft": {"capability": "mutable", "commitment": settlement_commitment}
        });
        let mempool = json!({
            settlement_txid.clone(): {
                "time": 200,
                "depends": [],
                "spentby": []
            }
        });
        let settlement = json!({
            "txid": settlement_txid,
            "vin": [
                {"txid": confirmed_txid, "vout": 0},
                {"txid": funding_txid, "vout": 1}
            ],
            "vout": [{
                "n": 0,
                "value": 0.15970270,
                "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
                "tokenData": settlement_token_data
            }, {
                "n": 1,
                "value": 0.00000546,
                "scriptPubKey": {"hex": "76a914000000000000000000000000000000000000000088ac"}
            }]
        });
        let settlement_txout = json!({
            "bestblock": bestblock,
            "confirmations": 0,
            "value": 0.15970270,
            "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
            "tokenData": settlement_token_data,
        });
        let (endpoint, server) = serve_json_rpc_sequence(vec![
            ("scantxoutset", scan),
            ("gettxout", Value::Null),
            ("getrawmempool", mempool),
            ("getrawtransaction", settlement),
            ("getbestblockhash", json!(bestblock.clone())),
            ("gettxout", settlement_txout),
        ]);
        let native = fetch_photon_live_job(std::slice::from_ref(&endpoint), &MAINNET_PHOTON);
        server.join().expect("json-rpc fixture server");
        let native = native.expect("two-input settlement must be a canonical baton successor");
        assert_eq!(native.baton_txid, settlement_txid);
        assert_eq!(native.baton_height, 0);
    }

    #[test]
    fn native_photon_refresh_follows_spender_of_unconfirmed_baton() {
        let confirmed_txid = "b1".repeat(32);
        let unconfirmed_txid = "b2".repeat(32);
        let child_txid = "b3".repeat(32);
        let bestblock = "b4".repeat(32);
        let target = "ae9b80bd66e57a8a081b68832ee48cf7f1be0d06ab3e33a34c1e61f014000000";
        let confirmed_commitment = format!("01000000{target}");
        let unconfirmed_commitment = format!("02000000{target}");
        let child_commitment = format!("03000000{target}");
        let unconfirmed_token_amount = "2099995000000001";
        let child_token_amount = "2099990000011906";
        let scan = json!({
            "success": true,
            "height": 1000,
            "bestblock": bestblock,
            "unspents": [{
                "txid": confirmed_txid,
                "vout": 0,
                "scriptPubKey": COVENANT_LOCKING_BYTECODE_HEX,
                "amount": 0.15971500,
                "height": 990,
                "tokenData": {
                    "category": MAINNET_CATEGORY_HEX,
                    "amount": "2100000000000000",
                    "nft": {"capability": "mutable", "commitment": confirmed_commitment}
                }
            }]
        });
        let unconfirmed_token_data = json!({
            "category": MAINNET_CATEGORY_HEX,
            "amount": unconfirmed_token_amount,
            "nft": {"capability": "mutable", "commitment": unconfirmed_commitment}
        });
        let child_token_data = json!({
            "category": MAINNET_CATEGORY_HEX,
            "amount": child_token_amount,
            "nft": {"capability": "mutable", "commitment": child_commitment}
        });
        let connect_mempool = json!({
            unconfirmed_txid.clone(): {
                "time": 100,
                "depends": [],
                "spentby": []
            }
        });
        let unconfirmed_transaction = json!({
            "txid": unconfirmed_txid,
            "vin": [{"txid": confirmed_txid, "vout": 0}],
            "vout": [{
                "n": 0,
                "value": 0.15970885,
                "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
                "tokenData": unconfirmed_token_data
            }]
        });
        let unconfirmed_txout = json!({
            "bestblock": bestblock,
            "confirmations": 0,
            "value": 0.15970885,
            "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
            "tokenData": unconfirmed_token_data,
        });
        let refresh_mempool = json!({
            unconfirmed_txid.clone(): {
                "time": 100,
                "depends": [],
                "spentby": [child_txid.clone()]
            },
            child_txid.clone(): {
                "time": 101,
                "depends": [unconfirmed_txid.clone()],
                "spentby": []
            }
        });
        let child_transaction = json!({
            "txid": child_txid,
            "vin": [{"txid": unconfirmed_txid, "vout": 0}],
            "vout": [{
                "n": 0,
                "value": 0.15970270,
                "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
                "tokenData": child_token_data
            }]
        });
        let child_txout = json!({
            "bestblock": bestblock,
            "confirmations": 0,
            "value": 0.15970270,
            "scriptPubKey": {"hex": COVENANT_LOCKING_BYTECODE_HEX},
            "tokenData": child_token_data,
        });
        let (endpoint, server) = serve_json_rpc_sequence(vec![
            ("scantxoutset", scan),
            ("gettxout", Value::Null),
            ("getrawmempool", connect_mempool),
            ("getrawtransaction", unconfirmed_transaction),
            ("getbestblockhash", json!(bestblock.clone())),
            ("gettxout", unconfirmed_txout),
            (
                "getblockchaininfo",
                json!({"blocks": 1000, "bestblockhash": bestblock.clone()}),
            ),
            ("gettxout", Value::Null),
            ("getrawmempool", refresh_mempool),
            ("getrawtransaction", child_transaction),
            ("getbestblockhash", json!(bestblock.clone())),
            ("gettxout", child_txout),
        ]);
        let mut session =
            NativePhotonSession::connect_failover(std::slice::from_ref(&endpoint), &MAINNET_PHOTON)
                .unwrap();
        assert_eq!(session.snapshot().job.baton_txid, unconfirmed_txid);
        let refreshed = session.refresh();
        server.join().expect("json-rpc fixture server");
        let refreshed = refreshed.expect("refresh must follow the spender of an unconfirmed baton");
        assert_eq!(refreshed.job.baton_txid, child_txid);
        assert_eq!(refreshed.job.baton_height, 0);
    }

    #[test]
    fn json_rpc_sequence_reads_a_request_that_arrives_after_accept() {
        let bestblock = "c1".repeat(32);
        let (endpoint, server) = serve_json_rpc_sequence(vec![(
            "getblockchaininfo",
            json!({"blocks": 1, "bestblockhash": bestblock}),
        )]);
        let address = endpoint.trim_start_matches("http://");
        let mut stream = std::net::TcpStream::connect(address).unwrap();
        thread::sleep(Duration::from_millis(200));
        let body = "{\"jsonrpc\":\"1.0\",\"id\":\"pickaxe\",\"method\":\"getblockchaininfo\",\"params\":[]}";
        let request = format!(
            "POST / HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        std::io::Write::write_all(&mut stream, request.as_bytes()).unwrap();
        let mut response = Vec::new();
        std::io::Read::read_to_end(&mut stream, &mut response).unwrap();
        server.join().expect("json-rpc fixture server");
        let text = String::from_utf8_lossy(&response);
        assert!(text.contains("\"blocks\":1"), "{text}");
    }

    #[test]
    fn scantxoutset_read_waits_past_the_default_rpc_timeout() {
        assert_eq!(rpc_read_timeout("gettxout"), Duration::from_secs(12));
        assert!(rpc_read_timeout("scantxoutset") >= Duration::from_secs(180));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let _ = std::io::Read::read(&mut stream, &mut request);
            thread::sleep(Duration::from_secs(13));
            let body = r#"{"result":{"success":false},"error":null,"id":"pickaxe"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            std::io::Write::write_all(&mut stream, response.as_bytes()).unwrap();
        });
        let started = std::time::Instant::now();
        let result = rpc_call(
            &format!("http://{address}"),
            "scantxoutset",
            json!(["start", ["raw(51)"]]),
        );
        let elapsed = started.elapsed();
        server.join().expect("slow scantxoutset fixture");
        assert!(
            elapsed >= Duration::from_secs(12),
            "scantxoutset returned before the default RPC read timeout: {elapsed:?}"
        );
        assert!(
            result.is_ok(),
            "scantxoutset read timed out after {elapsed:?}: {result:?}"
        );
    }

    // A live check against a real Knuth node
    // What: everything Pickaxe asks of a node, run read-only against the Knuth
    // node in PICKAXE_KNUTH_RPC (http://USER:PASSWORD@HOST:PORT, Chipnet):
    // the setup's node check, ASIC templates, the PHOTON baton read through
    // the node and compared with a Chipnet Fulcrum server, a confirmed
    // transaction found without a transaction index, the baton followed
    // through recent blocks from a past claim, and block submission and
    // broadcast wired to their answers (invalid data only, so nothing is
    // published).
    // Why: the operator wants Pickaxe proven compatible with Knuth.
    // Look here if: a Knuth release changes what it answers.
    #[test]
    fn native_block_times_walk_back_from_the_last_block() {
        let (url, server) = serve_json_rpc_sequence(vec![
            ("getblockhash", json!("cc".repeat(32))),
            (
                "getblockheader",
                json!({"time": 1_300, "previousblockhash": "bb".repeat(32)}),
            ),
            (
                "getblockheader",
                json!({"time": 1_200, "previousblockhash": "aa".repeat(32)}),
            ),
            ("getblockheader", json!({"time": 1_100})),
        ]);
        assert_eq!(
            native_block_times(&url, 10, 12),
            Ok(vec![1_300, 1_200, 1_100])
        );
        server.join().unwrap();

        // A header without its parent ends the walk with an error.
        let (url, server) = serve_json_rpc_sequence(vec![
            ("getblockhash", json!("cc".repeat(32))),
            ("getblockheader", json!({"time": 1_300})),
        ]);
        assert!(native_block_times(&url, 11, 12).is_err());
        server.join().unwrap();
    }

    // What: the reads every interface offers, checked live against one
    // node URL (`grpcs://` bchd, `grpc://` or `capnp://` Knuth, or
    // JSON-RPC): the node's report, its tip by height and hash, the tip's
    // header and block at each verbosity, its coinbase by txid in that
    // block, a call the interface does not answer, and a wrong login.
    // Nothing is sent that changes the node.
    // Why: the typed interfaces are decoded by Pickaxe, so only a real node
    // shows that the bytes and the JSON agree.
    // Look here if: a gRPC or Cap'n Proto node reads wrong.
    #[test]
    #[ignore = "requires PICKAXE_LIVE_NODE_URL (and its login, such as PICKAXE_NODE_RPC_COOKIE)"]
    fn live_node_reads_over_any_interface() {
        let url = std::env::var("PICKAXE_LIVE_NODE_URL").expect("PICKAXE_LIVE_NODE_URL required");
        let report = |step: &str, outcome: &str| println!("{step:<28} {outcome}");
        let info = node_info(&url).unwrap();
        report(
            "node",
            &format!("{} (chain {:?})", info.summary(), info.chain),
        );

        let tip = rpc_call(&url, "getblockcount", json!([])).unwrap();
        let best = rpc_call(&url, "getbestblockhash", json!([])).unwrap();
        let by_height = rpc_call(&url, "getblockhash", json!([tip])).unwrap();
        assert_eq!(by_height, best);
        report("tip", &format!("{tip} {best}"));

        let header = rpc_call(&url, "getblockheader", json!([best, true])).unwrap();
        assert_eq!(header["hash"], best);
        assert_eq!(header["height"], tip);
        let raw_header = rpc_call(&url, "getblockheader", json!([best, false])).unwrap();
        let raw_header = hex::decode(raw_header.as_str().unwrap()).unwrap();
        assert_eq!(raw_header.len(), 80);
        assert_eq!(
            wire::display_hex(&crate::proof::hash256(&raw_header)),
            best.as_str().unwrap()
        );
        report("header", "verbose and raw agree");

        let block = rpc_call(&url, "getblock", json!([best, 2])).unwrap();
        assert_eq!(block["hash"], best);
        let coinbase = block["tx"][0]["txid"].as_str().unwrap().to_owned();
        let ids = rpc_call(&url, "getblock", json!([best, 1])).unwrap();
        assert_eq!(ids["tx"][0], coinbase);
        let raw_block = rpc_call(&url, "getblock", json!([best, 0])).unwrap();
        let raw_block = hex::decode(raw_block.as_str().unwrap()).unwrap();
        assert_eq!(raw_block.len() as u64, block["size"].as_u64().unwrap());
        report(
            "block",
            &format!("{} transactions, {} bytes", block["nTx"], raw_block.len()),
        );

        let transaction =
            rpc_call(&url, "getrawtransaction", json!([coinbase, true, best])).unwrap();
        assert_eq!(transaction["txid"], coinbase);
        let raw = rpc_call(&url, "getrawtransaction", json!([coinbase, false, best])).unwrap();
        assert_eq!(transaction["hex"], raw);
        report("coinbase", &coinbase);

        let refused = rpc_call(&url, "getblocktemplate", json!([{"rules": []}])).unwrap_err();
        report("getblocktemplate", &refused);
        if interface::Interface::of_url(&url) != Some(interface::Interface::JsonRpc)
            && !url.contains("rpc=")
        {
            assert!(interface::is_not_offered(&refused), "{refused}");
        }

        let target = parse_node_rpc_target(&url).unwrap();
        let wrong = format!(
            "{}://__cookie__:wrong@{}:{}",
            target.scheme.name(),
            if target.host.contains(':') {
                format!("[{}]", target.host)
            } else {
                target.host.clone()
            },
            target.port
        );
        let wrong = match url.split_once('#') {
            Some((_, fragment)) => format!("{wrong}#{fragment}"),
            None => wrong,
        };
        let refused = rpc_call(&wrong, "getblockcount", json!([])).unwrap_err();
        report("wrong login", &refused);
    }

    #[test]
    // Compares what a bchd with `--scantxoutset` finds over its two interfaces.
    // Look here if: bchd changes the messages of `ScanTxOutSet`.
    #[ignore = "needs PICKAXE_LIVE_NODE_URL (bchd gRPC), PICKAXE_LIVE_JSON_RPC_URL and PICKAXE_LIVE_SCAN"]
    fn live_bchd_scan_is_the_same_over_grpc_and_json_rpc() {
        let env = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} required"));
        let (grpc, json_rpc) = (
            env("PICKAXE_LIVE_NODE_URL"),
            env("PICKAXE_LIVE_JSON_RPC_URL"),
        );
        let start = json!(["start", [env("PICKAXE_LIVE_SCAN")]]);
        let over_grpc = rpc_call(&grpc, "scantxoutset", start.clone()).unwrap();
        println!("{over_grpc:#}");
        assert_eq!(over_grpc["success"], true);
        assert_ne!(over_grpc["unspents"], json!([]), "nothing to compare");
        assert_eq!(
            over_grpc,
            rpc_call(&json_rpc, "scantxoutset", start).unwrap()
        );
        for (action, answer) in [("status", Value::Null), ("abort", json!(false))] {
            for url in [&grpc, &json_rpc] {
                assert_eq!(
                    rpc_call(url, "scantxoutset", json!([action])).unwrap(),
                    answer
                );
            }
        }
        let refused = rpc_call(&grpc, "scantxoutset", json!(["start", ["raw(zz)"]])).unwrap_err();
        assert!(refused.contains("scan object 0"), "{refused}");
    }

    #[test]
    // Builds only with the ASIC server (`stratum-v2`), whose template code
    // it checks.
    #[cfg(feature = "stratum-v2")]
    #[ignore = "requires PICKAXE_KNUTH_RPC pointing to a Chipnet Knuth node"]
    fn live_knuth_answers_everything_pickaxe_asks_of_a_node() {
        use crate::config::MiningNetwork;
        use crate::protocol::{CHIPNET_FULCRUM_WSS_BOOTSTRAP, CHIPNET_PHOTON};
        let url = std::env::var("PICKAXE_KNUTH_RPC").expect("PICKAXE_KNUTH_RPC required");
        let shown = redact_url(&url);
        let report = |step: &str, outcome: &str| println!("{step:<44} {outcome}");

        // 1. The setup's node check.
        let check = check_node(&url, MiningNetwork::Chipnet);
        report("setup node check", &check.summary());
        let NodeCheck::Ready {
            info,
            follows_photon,
        } = check
        else {
            panic!("{shown}: not ready")
        };
        assert!(
            info.client.to_ascii_lowercase().contains("knuth"),
            "{}",
            info.client
        );
        assert!(follows_photon, "the check must find gettxout");

        // 2. ASIC templates.
        let mut provider = crate::stratum_v2::provider::TemplateProvider::new(
            crate::stratum_v2::provider::NativeNodeRpc::new(url.clone()),
            MiningNetwork::Chipnet,
        );
        let tip = rpc_call(&url, "getblockcount", json!([]))
            .unwrap()
            .as_u64()
            .unwrap();
        let (_, template) = provider.refresh().expect("template");
        report(
            "ASIC template",
            &format!(
                "height {} ({} transactions), size limit {}",
                template.height,
                template.transactions().len(),
                template.size_limit
            ),
        );
        assert!(u64::from(template.height) > tip);

        // 3. The PHOTON baton through the node, against Fulcrum's.
        let fulcrum = crate::electrum::ElectrumSession::connect_failover_for_deployment(
            &CHIPNET_FULCRUM_WSS_BOOTSTRAP
                .iter()
                .map(|url| url.to_string())
                .collect::<Vec<_>>(),
            &CHIPNET_PHOTON,
        )
        .expect("a Chipnet Fulcrum server")
        .fetch_live_job()
        .expect("Fulcrum's PHOTON job");
        let mut session =
            NativePhotonSession::resume(std::slice::from_ref(&url), &CHIPNET_PHOTON, &fulcrum)
                .expect("the node confirms Fulcrum's baton");
        let native = session.refresh().expect("refresh through the node").job;
        report(
            "PHOTON baton via Knuth vs Fulcrum",
            &format!(
                "{}:{} at {} (Fulcrum {}:{})",
                &native.baton_txid[..12],
                native.baton_vout,
                native.baton_height,
                &fulcrum.baton_txid[..12],
                fulcrum.baton_vout
            ),
        );
        if native.height == fulcrum.height {
            assert_eq!(native.baton_txid, fulcrum.baton_txid);
            assert_eq!(native.baton_vout, fulcrum.baton_vout);
            assert_eq!(native.commitment_hex, fulcrum.commitment_hex);
            assert_eq!(native.token_amount, fulcrum.token_amount);
        }

        // 4. A confirmed transaction without a transaction index.
        if native.baton_height > 0 {
            let raw = crate::electrum::node_raw_transaction(&url, &native.baton_txid)
                .expect("lookup")
                .expect("the baton's transaction");
            let bytes = hex::decode(&raw).unwrap();
            let mut id = crate::stratum_v2::template::double_sha256(&bytes);
            id.reverse();
            assert_eq!(hex::encode(id), native.baton_txid);
            report(
                "confirmed transaction lookup",
                "found by its block, id matches",
            );
        }

        // 5. The baton followed through blocks from a past claim.
        let deployment = &CHIPNET_PHOTON;
        let mut followed = None;
        for height in (tip.saturating_sub(MAX_NATIVE_PHOTON_FOLLOW_BLOCKS as u64)..=tip).rev() {
            let hash = rpc_call(&url, "getblockhash", json!([height])).unwrap();
            let block = rpc_call(&url, "getblock", json!([hash, 2])).unwrap();
            for transaction in block["tx"].as_array().unwrap() {
                let spends_a_baton = transaction["vout"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|output| native_transaction_output_is_photon_baton(output, deployment));
                if !spends_a_baton {
                    continue;
                }
                // The claim's spent baton, rebuilt from the input it names.
                let input = &transaction["vin"].as_array().unwrap()[0];
                let previous = NativePhotonBaton {
                    txid: input["txid"].as_str().unwrap().to_owned(),
                    vout: input["vout"].as_u64().unwrap() as u32,
                    height: 0,
                    value_sats: 0,
                    commitment_hex: String::new(),
                    token_amount: 0,
                };
                followed = Some((height, previous));
                break;
            }
            if followed.is_some() {
                break;
            }
        }
        // Without a claim in the last 144 blocks, the block that made the
        // current baton is followed from the one before it.
        let mut stop_at = u32::try_from(tip).unwrap();
        if followed.is_none() && native.baton_height > 0 {
            let hash = rpc_call(&url, "getblockhash", json!([native.baton_height])).unwrap();
            let block = rpc_call(&url, "getblock", json!([hash, 2])).unwrap();
            let claim = block["tx"]
                .as_array()
                .unwrap()
                .iter()
                .find(|transaction| transaction["txid"] == native.baton_txid.as_str())
                .expect("the baton's block holds its transaction");
            let input = &claim["vin"].as_array().unwrap()[0];
            followed = Some((
                u64::from(native.baton_height),
                NativePhotonBaton {
                    txid: input["txid"].as_str().unwrap().to_owned(),
                    vout: input["vout"].as_u64().unwrap() as u32,
                    height: 0,
                    value_sats: 0,
                    commitment_hex: String::new(),
                    token_amount: 0,
                },
            ));
            stop_at = native.baton_height;
        }
        match followed {
            Some((claim_height, previous)) => {
                let tip_now = stop_at;
                let last = follow_native_baton_through_blocks(
                    &url,
                    &previous,
                    u32::try_from(claim_height).unwrap() - 1,
                    tip_now,
                    deployment,
                )
                .expect("follow")
                .expect("the claim moved the baton");
                report(
                    "baton followed through blocks",
                    &format!(
                        "from the claim at {claim_height} to {}:{} (node now {}:{})",
                        &last.txid[..12],
                        last.vout,
                        &native.baton_txid[..12],
                        native.baton_vout
                    ),
                );
                if native.baton_height > 0 && native.baton_height <= tip_now {
                    assert_eq!(last.txid, native.baton_txid);
                    assert_eq!(last.vout, native.baton_vout);
                }
            }
            None => report(
                "baton followed through blocks",
                "no PHOTON claim in the last 144 blocks to follow from",
            ),
        }

        // 6. The claim-fee floor the miner reads (mempool.get_info on a node
        // session), which needs a minimum even when Knuth reports none.
        let fees = crate::electrum::node_rpc(&url, "mempool.get_info", &json!([]))
            .expect("mempool.get_info");
        let floor = crate::fee::bch_value_to_sats(&fees["mempoolminfee"]).expect("a fee floor");
        report(
            "claim-fee floor (mempool.get_info)",
            &format!("{floor} sats/kB"),
        );
        assert!(floor > 0);

        // 7. Submission and broadcast reach the node (invalid data only).
        for (method, params) in [
            ("submitblock", json!(["00"])),
            ("sendrawtransaction", json!(["00"])),
        ] {
            let error = rpc_call(&url, method, params).expect_err("invalid data must be refused");
            assert!(
                !error.to_ascii_lowercase().contains("method not found"),
                "{method}: {error}"
            );
            report(method, &format!("answers, refusing invalid data ({error})"));
        }
    }

    /// A node that answers one call with a JSON-RPC result of 1 in a reply of
    /// `size` bytes, headers included, padded with spaces.
    fn node_answering(size: usize) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0u8; 2048]).unwrap();
            let mut reply = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
            let body = br#"{"result":1,"error":null}"#;
            reply.resize(size - body.len(), b' ');
            reply.extend(body);
            // Pickaxe hangs up on a reply past its limit.
            let _ = stream.write_all(&reply);
        });
        (url, server)
    }

    // What: a reply of exactly the limit is read and one byte more is
    // refused; a method whose reply can hold a block reads past the small
    // limit.
    // Why: without a limit a faulty node fills the memory; with a wrong one
    // a large block or template would stop the miners.
    // Look here if: `rpc_reply_limit` or `json_rpc_exchange` changes.
    #[test]
    fn a_node_reply_is_read_up_to_its_methods_limit() {
        let ask = |method: &str, size: usize| {
            let (url, server) = node_answering(size);
            let result = rpc_call(&url, method, json!([]));
            server.join().unwrap();
            result
        };
        assert_eq!(
            ask("getblockcount", MAX_SMALL_REPLY_BYTES).unwrap(),
            json!(1)
        );
        let refused = ask("getblockcount", MAX_SMALL_REPLY_BYTES + 1).unwrap_err();
        assert_eq!(refused, "the node's reply is over 67108864 bytes");
        assert_eq!(
            ask("getblock", MAX_SMALL_REPLY_BYTES + 1).unwrap(),
            json!(1)
        );
        let large: Vec<_> = interface::METHODS
            .iter()
            .map(|method| method.name)
            .filter(|method| rpc_reply_limit(method) == MAX_REPLY_BYTES)
            .collect();
        assert_eq!(
            large,
            [
                "getblock",
                "getrawmempool",
                "scantxoutset",
                "getblocktemplate"
            ]
        );
    }

    #[test]
    fn remote_plaintext_grpc_rejects_unmapped_methods_before_rpc_fallback() {
        let error = rpc_call(
            "grpc://user:pass@192.168.1.20:8335#rpc=8334",
            "getblocktemplate",
            json!([]),
        )
        .unwrap_err();
        assert!(error.contains("plain text"), "{error}");
    }

    #[test]
    fn remote_discovery_withholds_saved_cookies_and_bchd_login_requires_strict_tls_pin() {
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-discovery-auth-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cookie = dir.join(".cookie");
        std::fs::write(&cookie, "__cookie__:deadbeef").unwrap();
        let cookies = vec![("192.168.1.20".to_owned(), 8332, cookie)];

        let remote_http = parse_node_rpc_target("http://192.168.1.20:8332").unwrap();
        let (local_only_auth, _) =
            node_rpc_basic_auth_from(&remote_http, Credentials::LocalOnly, &cookies, &[], &[])
                .unwrap();
        assert_eq!(local_only_auth, None);
        let (configured_auth, _) =
            node_rpc_basic_auth_from(&remote_http, Credentials::Configured, &cookies, &[], &[])
                .unwrap();
        assert_eq!(configured_auth.as_deref(), Some("__cookie__:deadbeef"));

        // Exercise the HTTP wire path for both modes and inspect the actual
        // Authorization header received by the peer.
        let send_wire = |auth: Option<&str>| -> String {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap();
                let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
                let body = r#"{"result":1,"error":null,"id":"pickaxe"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                raw
            });
            let req = json_rpc_http_request(&remote_http, "getblockcount", &json!([]), auth);
            let mut client = TcpStream::connect(addr).unwrap();
            assert_eq!(
                json_rpc_exchange(&mut client, &req, 1024).unwrap(),
                json!(1)
            );
            server.join().unwrap()
        };
        let probe_wire = send_wire(local_only_auth.as_deref());
        assert!(
            !probe_wire.to_ascii_lowercase().contains("authorization:"),
            "{probe_wire}"
        );
        let configured_wire = send_wire(configured_auth.as_deref());
        let expected_auth = format!(
            "Authorization: Basic {}\r\n",
            simple_b64(b"__cookie__:deadbeef")
        );
        assert!(
            configured_wire.contains(&expected_auth),
            "{configured_wire}"
        );
        // Same for a remote grpcs:// discovery probe (e.g. if Knuth fallback runs).
        let remote_grpcs = parse_node_rpc_target("grpcs://192.168.1.20:8332").unwrap();
        assert_eq!(
            node_rpc_basic_auth_from(&remote_grpcs, Credentials::LocalOnly, &cookies, &[], &[])
                .unwrap(),
            (None, None)
        );

        // Local bchd.conf credentials load only over HTTPS and enforce a strict
        // local certificate pin (only_pins == true, no system-CA fallback).
        let bchd_dir = dir.join("bchd");
        std::fs::create_dir_all(&bchd_dir).unwrap();
        std::fs::write(
            bchd_dir.join("bchd.conf"),
            "rpcuser=alice\nrpcpass=secret\nrpclisten=127.0.0.1:48334\ngrpclisten=127.0.0.1:48335\n",
        )
        .unwrap();
        std::fs::write(
            bchd_dir.join("rpc.cert"),
            "-----BEGIN CERTIFICATE-----\nAAECAwQF\nBgc=\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let expected_pin = crate::tls::certificate_sha256(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let bchd_dirs = [bchd_dir];

        // Plain HTTP never loads bchd.conf credentials.
        let local_http = parse_node_rpc_target("http://127.0.0.1:48334").unwrap();
        assert_eq!(
            node_rpc_basic_auth_from(&local_http, Credentials::Configured, &[], &[], &bchd_dirs)
                .unwrap(),
            (None, None)
        );
        // HTTPS on the gRPC port never loads JSON-RPC credentials.
        let local_grpc_port = parse_node_rpc_target("https://127.0.0.1:48335").unwrap();
        assert_eq!(
            node_rpc_basic_auth_from(
                &local_grpc_port,
                Credentials::Configured,
                &[],
                &[],
                &bchd_dirs
            )
            .unwrap(),
            (None, None)
        );
        // HTTPS on the JSON-RPC port loads credentials with strict pin required.
        let local_https = parse_node_rpc_target("https://127.0.0.1:48334").unwrap();
        let (auth, required_pin) =
            node_rpc_basic_auth_from(&local_https, Credentials::Configured, &[], &[], &bchd_dirs)
                .unwrap();
        assert_eq!(auth.as_deref(), Some("alice:secret"));
        assert_eq!(required_pin, Some(expected_pin));
        assert_eq!(
            local_https.tls_pins_with_required(required_pin),
            (vec![expected_pin], true)
        );
        // An explicit URL pin to a different certificate refuses bchd.conf login.
        let other_pin = "11".repeat(32);
        let mismatched =
            parse_node_rpc_target(&format!("https://127.0.0.1:48334#cert-sha256={other_pin}"))
                .unwrap();
        assert_eq!(
            node_rpc_basic_auth_from(&mismatched, Credentials::Configured, &[], &[], &bchd_dirs)
                .unwrap(),
            (None, None)
        );
        // P2Pool handoff never forwards auto-loaded bchd.conf credentials
        // (P2Pool does not enforce Pickaxe's local rpc.cert pin), while an
        // explicit URL login still passes through.
        assert_eq!(
            rpc_endpoint_and_login_from("https://127.0.0.1:48334", &[], &[], &bchd_dirs).unwrap(),
            ("https://127.0.0.1:48334".to_owned(), None)
        );
        assert_eq!(
            rpc_endpoint_and_login_from("https://bob:pw@127.0.0.1:48334", &[], &[], &bchd_dirs)
                .unwrap(),
            (
                "https://127.0.0.1:48334".to_owned(),
                Some(("bob".to_owned(), "pw".to_owned()))
            )
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn read_http_request(stream: &mut TcpStream) -> Option<(String, Value)> {
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => return None,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    return None;
                }
                Err(_) => return None,
            }
            if let Some(headers_end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                let body_start = headers_end + 4;
                let headers = String::from_utf8_lossy(&request[..headers_end]).into_owned();
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if request.len() >= body_start + content_length {
                    let body: Value =
                        serde_json::from_slice(&request[body_start..body_start + content_length])
                            .unwrap();
                    return Some((headers, body));
                }
            }
        }
    }

    #[test]
    fn json_rpc_reuses_a_keep_alive_connection_across_calls() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_server = accepted.clone();
        let server = thread::spawn(move || {
            let mut served = 0usize;
            while served < 2 {
                let (mut stream, _) = listener.accept().unwrap();
                accepted_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                while served < 2 {
                    let Some((_headers, _req)) = read_http_request(&mut stream) else {
                        break;
                    };
                    served += 1;
                    let body =
                        json!({"result": served, "error": null, "id": "pickaxe"}).to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    if stream.write_all(response.as_bytes()).is_err() {
                        break;
                    }
                }
            }
        });

        let first = rpc_call(&url, "getblockcount", json!([])).unwrap();
        let second = rpc_call(&url, "getblockcount", json!([])).unwrap();
        server.join().unwrap();

        assert_eq!(first, json!(1));
        assert_eq!(second, json!(2));
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "two calls to the same node must reuse one keep-alive connection"
        );
    }

    #[test]
    fn json_rpc_retries_once_when_a_pooled_connection_was_closed_by_the_node() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_server = accepted.clone();
        let server = thread::spawn(move || {
            // Connection 1 replies with keep-alive framing and closes right after.
            let (mut first_stream, _) = listener.accept().unwrap();
            accepted_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = first_stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = read_http_request(&mut first_stream).unwrap();
            let body = json!({"result": 10, "error": null, "id": "pickaxe"}).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            first_stream.write_all(response.as_bytes()).unwrap();
            drop(first_stream);

            // Connection 2 answers the second call after the stale pooled socket fails.
            let (mut second_stream, _) = listener.accept().unwrap();
            accepted_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = second_stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = read_http_request(&mut second_stream).unwrap();
            let body = json!({"result": 11, "error": null, "id": "pickaxe"}).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            second_stream.write_all(response.as_bytes()).unwrap();
        });

        let first = rpc_call(&url, "getblockcount", json!([])).unwrap();
        let second = rpc_call(&url, "getblockcount", json!([])).unwrap();
        server.join().unwrap();

        assert_eq!(first, json!(10));
        assert_eq!(second, json!(11));
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn json_rpc_keeps_pool_isolated_by_credentials() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_server = accepted.clone();
        let server = thread::spawn(move || {
            let mut served = 0usize;
            while served < 2 {
                let (mut stream, _) = listener.accept().unwrap();
                accepted_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                while served < 2 {
                    let Some((headers, _req)) = read_http_request(&mut stream) else {
                        break;
                    };
                    served += 1;
                    let auth = headers
                        .lines()
                        .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                        .unwrap_or("")
                        .to_owned();
                    let body = json!({"result": auth, "error": null, "id": "pickaxe"}).to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    if stream.write_all(response.as_bytes()).is_err() {
                        break;
                    }
                }
            }
        });

        let first_url = format!("http://alice:one@{addr}");
        let second_url = format!("http://bob:two@{addr}");
        let first = rpc_call(&first_url, "getblockcount", json!([])).unwrap();
        let second = rpc_call(&second_url, "getblockcount", json!([])).unwrap();
        server.join().unwrap();

        assert_ne!(first, second);
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "distinct credentials must not share a pooled connection"
        );
    }

    #[test]
    fn json_rpc_handles_chunked_keep_alive_responses() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_server = accepted.clone();
        let server = thread::spawn(move || {
            let mut served = 0usize;
            while served < 2 {
                let (mut stream, _) = listener.accept().unwrap();
                accepted_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                while served < 2 {
                    let Some((_headers, _req)) = read_http_request(&mut stream) else {
                        break;
                    };
                    served += 1;
                    let part1 = format!("{{\"result\":{served},");
                    let part2 = "\"error\":null,\"id\":\"pickaxe\"}";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{part1}\r\n{:x}\r\n{part2}\r\n0\r\n\r\n",
                        part1.len(),
                        part2.len()
                    );
                    if stream.write_all(response.as_bytes()).is_err() {
                        break;
                    }
                }
            }
        });

        let first = rpc_call(&url, "getblockcount", json!([])).unwrap();
        let second = rpc_call(&url, "getblockcount", json!([])).unwrap();
        server.join().unwrap();

        assert_eq!(first, json!(1));
        assert_eq!(second, json!(2));
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "chunked keep-alive responses must reuse one connection"
        );
    }

    #[test]
    fn json_rpc_retries_connect_once_within_budget_on_timeout() {
        let mut timeout_attempts = Vec::new();
        let connected = connect_with_retry(
            Duration::from_secs(8),
            RPC_CONNECT_ATTEMPT_TIMEOUT,
            |timeout| {
                timeout_attempts.push(timeout);
                if timeout_attempts.len() == 1 {
                    Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"))
                } else {
                    Ok("connected")
                }
            },
        )
        .unwrap();
        assert_eq!(connected, "connected");
        assert_eq!(timeout_attempts.len(), 2);
        assert_eq!(timeout_attempts[0], RPC_CONNECT_ATTEMPT_TIMEOUT);
        assert!(timeout_attempts[1] <= RPC_CONNECT_ATTEMPT_TIMEOUT);

        let mut refused_attempts = 0usize;
        let refused = connect_with_retry::<_, ()>(
            Duration::from_secs(8),
            RPC_CONNECT_ATTEMPT_TIMEOUT,
            |_| {
                refused_attempts += 1;
                Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused"))
            },
        )
        .unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::ConnectionRefused);
        assert_eq!(refused_attempts, 1, "connection refused must not retry");

        let mut short_attempts = Vec::new();
        let short_budget = Duration::from_millis(100);
        let short_err =
            connect_with_retry::<_, ()>(short_budget, RPC_CONNECT_ATTEMPT_TIMEOUT, |timeout| {
                short_attempts.push(timeout);
                thread::sleep(short_budget + Duration::from_millis(10));
                Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"))
            })
            .unwrap_err();
        assert_eq!(short_err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(short_attempts, vec![short_budget]);
    }
}
