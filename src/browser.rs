//! Browser miner: the WebAssembly bindings behind the page in `web/`.
//!
//! It runs the same portable engine as native builds (`wgpu_photon`, on the wgpu
//! library), here on the browser WebGPU API. The TypeScript page handles only
//! display and network I/O; protocol, payouts, fees and winner verification stay
//! in the shared Rust library. `tools/build-browser.py` builds it;
//! docs/portable.md explains running it and docs/gpu-sources.md the names.
use crate::config::{MiningNetwork, MiningToken};
use crate::donation::{Recipient, Schedule};
use crate::live_job::{
    live_job_from_fulcrum_values_for_deployment, stable_fulcrum_tip_hash, LiveJob,
};
use crate::mining_job::{prepare_job, verify_gpu_winner, PreparedJob};
use crate::{crypto, fee, m29_table, reward, wgpu_photon::WgpuPhotonEngine};
use rand::RngExt;
use secp256k1::PublicKey;
use serde_json::{json, Value};
use wasm_bindgen::prelude::*;

fn error(message: impl ToString) -> JsValue {
    JsValue::from_str(&message.to_string())
}

/// Use the native address checks before downloading GPU data or opening connections.
#[wasm_bindgen]
pub fn validate_payout_address(network: &str, address: &str) -> Result<String, JsValue> {
    let network = MiningNetwork::parse(network).map_err(error)?;
    crate::config::validate_payout_address(network, address).map_err(error)
}

#[wasm_bindgen]
pub fn browser_config(network: &str) -> Result<String, JsValue> {
    let network = MiningNetwork::parse(network).map_err(error)?;
    let deployment = MiningToken::Photon.photon_deployment(network);
    deployment.verify().map_err(error)?;
    let endpoints = match network {
        MiningNetwork::Mainnet => crate::protocol::FULCRUM_WSS_BOOTSTRAP,
        MiningNetwork::Chipnet => crate::protocol::CHIPNET_FULCRUM_WSS_BOOTSTRAP,
    };
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"), "tokens": [MiningToken::Photon.as_str()],
        "scriptHash": deployment.script_hash_hex, "endpoints": endpoints,
        "tableSha256": m29_table::M29_G16_SHA256,
    })
    .to_string())
}

/// Development check of the portable engine in this browser.
/// Signs and searches T2 windows with the chosen stages ("rust" or "wgsl")
/// and reconstructs every candidate on the CPU. Mines and sends nothing.
#[cfg(feature = "browser-check")]
#[wasm_bindgen]
pub async fn verify_portable_engine(table: Vec<u8>, stages: &str) -> Result<String, JsValue> {
    let stages = crate::wgpu_photon::PortableStages::parse(Some(stages)).map_err(error)?;
    let mut engine = WgpuPhotonEngine::new_async(
        0,
        4096,
        4096,
        (table, m29_table::M29TableSource::Cache),
        stages,
    )
    .await
    .map_err(error)?;
    let checked = crate::wgpu_photon::verify_t2_against_cpu(&mut engine)
        .await
        .map_err(error)?;
    Ok(format!(
        "{checked} candidates match the CPU ({stages:?} stages)"
    ))
}

/// What: the 64 MiB PHOTON generator table, computed here instead of downloaded.
/// Why: a site that cannot host the file (a static host with file size
/// limits) builds it in the visitor's browser. The result is checked against
/// the same SHA-256 as the shipped file before it is returned.
/// Look here if: a site without `photon-generator-table.bin` cannot start.
#[wasm_bindgen]
pub fn generate_photon_table() -> Result<Vec<u8>, JsValue> {
    m29_table::generate_m29_g16().map_err(error)
}

#[wasm_bindgen]
pub fn require_browser_token(token: &str) -> Result<(), JsValue> {
    MiningToken::browser_choice(token)
        .map(|_| ())
        .map_err(error)
}

#[wasm_bindgen]
pub fn describe_browser_work(
    network: &str,
    donation_percent: f64,
    host_percent: f64,
) -> Result<String, JsValue> {
    let network = MiningNetwork::parse(network).map_err(error)?;
    let token = MiningToken::Photon;
    let (scheme, host_bps) = crate::donation::host_work(
        token.fee_policy(network).scheme,
        token.donation_default(),
        donation_percent,
        host_percent,
    )
    .map_err(error)?;
    Ok(crate::donation::describe_host_work(scheme, host_bps))
}

#[wasm_bindgen]
pub struct BrowserMiner {
    engine: WgpuPhotonEngine,
    network: MiningNetwork,
    payouts: [String; 4],
    host_address: String,
    schedule: Schedule,
    recipient: Recipient,
    live: Option<LiveJob>,
    prepared: Option<PreparedJob>,
    key: [u8; 32],
    public_key: [u8; 33],
    nonce: u64,
    generation: u64,
}

#[wasm_bindgen]
impl BrowserMiner {
    /// `host_address` and `host_percent` are optional. An empty address and
    /// percent 0 mean no host fee. `donation_percent` 0 means the token
    /// default. A host cannot set the donation lower.
    pub async fn create(
        network: &str,
        address: &str,
        table: Vec<u8>,
        host_address: &str,
        host_percent: f64,
        donation_percent: f64,
    ) -> Result<Self, JsValue> {
        let network = MiningNetwork::parse(network).map_err(error)?;
        let address = crate::config::validate_payout_address(network, address).map_err(error)?;
        let token = MiningToken::Photon;
        let (scheme, host_bps) = crate::donation::host_work(
            token.fee_policy(network).scheme,
            token.donation_default(),
            donation_percent,
            host_percent,
        )
        .map_err(error)?;
        let host_address = if host_bps == 0 {
            if !host_address.is_empty() {
                return Err(error("a host fee needs a percentage"));
            }
            address.clone()
        } else if host_address.is_empty() {
            return Err(error("a host fee needs an address"));
        } else {
            crate::config::validate_payout_address(network, host_address).map_err(error)?
        };
        let mut policy = token.fee_policy(network);
        policy.scheme = scheme;
        let payouts = policy.payouts(network, &address).map_err(error)?;
        let engine = WgpuPhotonEngine::new_async(
            0,
            crate::wgpu_photon::WGPU_T2_MAX_BATCH,
            8,
            (table, m29_table::M29TableSource::Cache),
            crate::wgpu_photon::PortableStages::default(),
        )
        .await
        .map_err(error)?;
        // An allocation unit must accommodate the largest adaptive dispatch.
        // Using the startup size here capped every batch at 65,536 candidates,
        // so T2 spent most of its time submitting short signature/hash jobs.
        let quantum = crate::mining_control::work_allocation_quantum(
            crate::backend_kind::BackendKind::Wgpu,
            engine.recommended_batch_candidates(),
        );
        let schedule = Schedule::with_host(policy.scheme, quantum, rand::rng().random(), host_bps)
            .map_err(error)?;
        let recipient = schedule.recipient();
        Ok(Self {
            engine,
            network,
            payouts,
            host_address,
            schedule,
            recipient,
            live: None,
            prepared: None,
            key: [0; 32],
            public_key: [0; 33],
            nonce: 0,
            generation: 0,
        })
    }

    /// Parse complete RPC responses in Rust so JavaScript never rounds token amounts.
    pub fn set_snapshot(
        &mut self,
        before: &str,
        unspent: &str,
        after: &str,
        relay_fee: &str,
    ) -> Result<String, JsValue> {
        let parse = |s| -> Result<Value, JsValue> {
            serde_json::from_str::<Value>(s)
                .map_err(error)?
                .get("result")
                .cloned()
                .ok_or_else(|| error("RPC response omitted its result"))
        };
        let before = parse(before)?;
        let after = parse(after)?;
        stable_fulcrum_tip_hash(&before, &after).map_err(error)?;
        let mut live = live_job_from_fulcrum_values_for_deployment(
            "browser",
            Value::Null,
            &after,
            &parse(unspent)?,
            MiningToken::Photon.photon_deployment(self.network),
        )
        .map_err(error)?;
        let fees = parse(relay_fee)?;
        let fee = if fees.is_object() {
            fees.get("mempoolminfee")
                .ok_or_else(|| error("Server omitted dynamic fee"))?
        } else {
            &fees
        };
        live.relay_fee_sats_per_kb = fee::bch_value_to_sats(fee)
            .map_err(error)?
            .max(reward::MIN_RELAY_FEE_SATS_PER_KB);
        if self.live.as_ref() != Some(&live) || self.prepared.is_none() {
            self.prepared = None;
            self.live = Some(live);
            self.rotate()?;
        }
        self.context()
    }

    pub fn baton(&self) -> Result<String, JsValue> {
        let live = self
            .live
            .as_ref()
            .ok_or_else(|| error("waiting for network state"))?;
        Ok(format!("{}:{}", live.baton_txid, live.baton_vout))
    }

    pub fn context(&self) -> Result<String, JsValue> {
        let live = self
            .live
            .as_ref()
            .ok_or_else(|| error("waiting for network state"))?;
        Ok(json!([
            live.tip_hash,
            live.height,
            live.baton_txid,
            live.baton_vout,
            live.target_le_hex,
            live.relay_fee_sats_per_kb,
            live.token_amount.to_string(),
            live.reward_raw.to_string(),
        ])
        .to_string())
    }

    /// Every returned transaction passes the same independent host check as CUDA.
    pub async fn search(&mut self) -> Result<String, JsValue> {
        if self.prepared.is_none() {
            return Err(error("job not prepared"));
        }
        if self.nonce == 1u64 << 32 || self.recipient != self.schedule.recipient() {
            self.rotate()?;
        }
        let requested = self
            .schedule
            .limit_batch(self.engine.recommended_batch_candidates());
        let count = u64::from(requested).min((1u64 << 32) - self.nonce) as u32;
        let result = self
            .engine
            .search_batch_async(self.nonce as u32, count)
            .await
            .map_err(error)?;
        self.nonce += u64::from(result.candidates);
        self.schedule.record(result.candidates).map_err(error)?;
        let mut response = json!({
            "candidates": result.candidates, "context": self.context()?, "baton": self.baton()?,
        });
        if let Some(winner) = result.winners.first() {
            let verified = verify_gpu_winner(
                self.prepared
                    .as_ref()
                    .ok_or_else(|| error("job not prepared"))?,
                &self.key,
                &self.public_key,
                winner,
            )
            .map_err(error)?;
            response["transaction"] = json!(hex::encode(&verified.transaction));
            response["txid"] = json!(reward::transaction_id(&verified.transaction));
            response["tail_j"] = json!(winner.tail_j);
        }
        Ok(response.to_string())
    }
}

impl BrowserMiner {
    fn rotate(&mut self) -> Result<(), JsValue> {
        self.prepared = None;
        self.recipient = self.schedule.recipient();
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| error("generation overflow"))?;
        let live = self
            .live
            .as_ref()
            .ok_or_else(|| error("waiting for network state"))?;
        let payout = match self.recipient {
            crate::donation::Recipient::Miner => &self.payouts[0],
            crate::donation::Recipient::Project => &self.payouts[1],
            crate::donation::Recipient::Collaborator => &self.payouts[2],
            crate::donation::Recipient::Host => &self.host_address,
        };
        let job = live.to_mining_job_for_network(self.generation, payout, self.network);
        let key = crypto::random_secret_key();
        self.key = key.to_secret_bytes();
        self.public_key = PublicKey::from_secret_key(&key).serialize();
        let prepared = prepare_job(job, &self.key, &self.public_key).map_err(error)?;
        self.engine.set_proof_rule(
            MiningToken::Photon
                .photon_deployment(self.network)
                .proof_rule,
        );
        self.engine
            .set_job(&prepared.template, &prepared.target, &self.key)
            .map_err(error)?;
        self.prepared = Some(prepared);
        self.nonce = 0;
        Ok(())
    }
}

/// Browser clock adapter for the same pacing and rate measurement used by the TUI.
#[wasm_bindgen]
pub struct BrowserControls {
    pacer: crate::mining_control::DutyPacer,
    rate: crate::mining_control::ActiveRate,
    wall_rate: crate::mining_control::WallRate,
}

fn milliseconds(value: f64) -> std::time::Duration {
    if value.is_finite() && (0.0..=1e15).contains(&value) {
        std::time::Duration::from_secs_f64(value / 1000.0)
    } else {
        std::time::Duration::ZERO
    }
}

#[wasm_bindgen]
impl BrowserControls {
    #[wasm_bindgen(constructor)]
    pub fn new(now_ms: f64) -> Self {
        Self {
            pacer: crate::mining_control::DutyPacer::new(milliseconds(now_ms)),
            wall_rate: crate::mining_control::WallRate::new(milliseconds(now_ms)),
            rate: crate::mining_control::ActiveRate::with_bucket_duration(
                std::time::Duration::from_secs(1),
            ),
        }
    }
    pub fn reset(&mut self, now_ms: f64) {
        self.pacer.reset(milliseconds(now_ms));
        self.wall_rate = crate::mining_control::WallRate::new(milliseconds(now_ms));
    }
    pub fn record(&mut self, candidates: u32, elapsed_ms: f64, now_ms: f64, intensity: u8) -> f64 {
        let elapsed = milliseconds(elapsed_ms);
        self.rate.record(candidates, elapsed);
        self.wall_rate.record(candidates, milliseconds(now_ms));
        self.pacer
            .record_batch(intensity, elapsed, milliseconds(now_ms))
            .as_secs_f64()
            * 1000.0
    }
    pub fn active_rate(&self) -> f64 {
        self.rate.rate()
    }
    pub fn current_rate(&mut self, now_ms: f64) -> f64 {
        self.wall_rate.rate(milliseconds(now_ms))
    }
}
