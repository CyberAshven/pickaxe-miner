//! Knuth's typed interfaces, as JSON-RPC
//! What: Knuth's gRPC and Cap'n Proto builds answer three reads: the chain
//! (tip, headers and, over gRPC, the network), a block by hash and a
//! transaction by hash, each as raw bytes. `call` answers Pickaxe's JSON-RPC
//! methods from those reads, as `interface::METHODS` lists: heights become
//! hashes through the network's fork block or a short walk back from the
//! tip, and blocks and transactions are decoded (`wire`). Anything else is
//! not offered, and says so.
//! Why: one Knuth binary has one interface; a gRPC or Cap'n Proto Knuth
//! still serves the chain, the fork-block check and blocks to Pickaxe.
//! Look here if: a Knuth over gRPC or Cap'n Proto shows the wrong network or
//! height, or loses the PHOTON baton.

use super::interface::{not_offered, KNUTH_MAX_WALK};
use super::wire::{self, display_hex, hash_from_display, Header};
use crate::config::MiningNetwork;
use serde_json::{json, Value};

/// What Knuth says about its chain.
pub(super) struct ChainInfo {
    /// BCHN's chain name, when the interface names the network.
    pub chain: Option<&'static str>,
    /// The connected tip's height.
    pub blocks: u64,
    /// The tip in wire order.
    pub best: [u8; 32],
    pub headers: u64,
}

/// The reads both of Knuth's typed interfaces offer.
pub(super) trait Reads {
    /// "Knuth gRPC" or "Knuth Cap'n Proto", for errors.
    fn label(&self) -> &'static str;
    /// The network found by its fork block, kept for this connection.
    fn network_seen(&mut self) -> &mut Option<&'static str>;
    async fn chain_info(&mut self) -> Result<ChainInfo, String>;
    /// A block of the active chain and its height; `None` when Knuth does
    /// not have it there.
    async fn block(&mut self, hash: [u8; 32]) -> Result<Option<(Vec<u8>, u64)>, String>;
    /// A transaction; `None` when Knuth does not have it (only the mempool,
    /// until Knuth keeps a transaction index).
    async fn transaction(&mut self, hash: [u8; 32]) -> Result<Option<Vec<u8>>, String>;
}

/// Heights a walk back from the tip may cover, each one a block read.
const MAX_WALK: u64 = KNUTH_MAX_WALK;

fn param(params: &Value, at: usize) -> Option<&Value> {
    params.as_array().and_then(|params| params.get(at))
}

fn hash_param(params: &Value, at: usize) -> Result<[u8; 32], String> {
    param(params, at)
        .and_then(Value::as_str)
        .ok_or_else(|| "a hash is missing".to_string())
        .and_then(hash_from_display)
}

/// A verbosity given as a number or a boolean.
fn verbosity(params: &Value, at: usize, default: u64) -> u64 {
    match param(params, at) {
        Some(Value::Bool(verbose)) => u64::from(*verbose),
        Some(value) => value.as_u64().unwrap_or(default),
        None => default,
    }
}

const NETWORKS: [(MiningNetwork, &str); 2] = [
    (MiningNetwork::Mainnet, "main"),
    (MiningNetwork::Chipnet, "chip"),
];

/// Which network the node is on, when its interface does not say: past a
/// network's fork height, by its fork block (kept for the connection);
/// below it, by its genesis block, as a JSON-RPC node names its own network
/// before the fork (Chipnet shares testnet4's history there).
async fn network_by_fork<R: Reads>(
    reads: &mut R,
    blocks: u64,
) -> Result<Option<&'static str>, String> {
    if let Some(seen) = *reads.network_seen() {
        return Ok(Some(seen));
    }
    for (network, chain) in NETWORKS {
        let (height, hash) = network.fork_block();
        if blocks < u64::from(height) {
            continue;
        }
        if let Some((_, found)) = reads.block(hash_from_display(hash)?).await? {
            if found == u64::from(height) {
                *reads.network_seen() = Some(chain);
                return Ok(Some(chain));
            }
        }
    }
    for (network, chain) in NETWORKS {
        if blocks >= u64::from(network.fork_block().0) {
            continue;
        }
        let genesis = hash_from_display(network.genesis_block())?;
        if let Some((_, 0)) = reads.block(genesis).await? {
            return Ok(Some(chain));
        }
    }
    Ok(None)
}

/// The hash at `height` on the active chain.
async fn hash_at<R: Reads>(reads: &mut R, height: u64) -> Result<[u8; 32], String> {
    let info = reads.chain_info().await?;
    if height > info.blocks {
        return Err("Block height out of range".into());
    }
    for network in [MiningNetwork::Mainnet, MiningNetwork::Chipnet] {
        let (fork, hash) = network.fork_block();
        if u64::from(fork) == height {
            let hash = hash_from_display(hash)?;
            if let Some((_, found)) = reads.block(hash).await? {
                if found == height {
                    return Ok(hash);
                }
            }
        }
    }
    let back = info.blocks - height;
    if back > MAX_WALK {
        return Err(format!(
            "getblockhash at height {height} needs a query by height, which {} lacks",
            reads.label()
        ));
    }
    let mut hash = info.best;
    for _ in 0..back {
        let (raw, _) = reads
            .block(hash)
            .await?
            .ok_or("a block of the active chain went missing (a reorganization?)")?;
        hash = Header::from_bytes(&raw)?.previous();
    }
    Ok(hash)
}

/// Answers the JSON-RPC `method` from Knuth's reads (see the module).
pub(super) async fn call<R: Reads>(
    reads: &mut R,
    method: &str,
    params: &Value,
) -> Result<Value, String> {
    match method {
        "getblockchaininfo" => {
            let info = reads.chain_info().await?;
            let chain = match info.chain {
                Some(chain) => Some(chain),
                None => network_by_fork(reads, info.blocks).await?,
            };
            let progress = if info.headers == 0 {
                0.0
            } else {
                (info.blocks as f64 / info.headers as f64).min(1.0)
            };
            Ok(json!({
                "chain": chain.unwrap_or_default(),
                "blocks": info.blocks,
                "headers": info.headers,
                "bestblockhash": display_hex(&info.best),
                "initialblockdownload": info.blocks + super::SYNCED_LAG < info.headers,
                "verificationprogress": progress,
                "client": "Knuth",
            }))
        }
        "getblockcount" => Ok(json!(reads.chain_info().await?.blocks)),
        "getbestblockhash" => Ok(json!(display_hex(&reads.chain_info().await?.best))),
        "getblockhash" => {
            let height = param(params, 0)
                .and_then(Value::as_u64)
                .ok_or("getblockhash needs a height")?;
            Ok(json!(display_hex(&hash_at(reads, height).await?)))
        }
        "getblockheader" => {
            let hash = hash_param(params, 0)?;
            let (raw, height) = reads.block(hash).await?.ok_or("Block not found")?;
            let header = Header::from_bytes(&raw)?;
            if verbosity(params, 1, 1) == 0 {
                return Ok(json!(hex::encode(header.0)));
            }
            let tip = reads.chain_info().await?.blocks;
            let confirmations = tip.saturating_add(1).saturating_sub(height) as i64;
            Ok(header.json(height, Some(confirmations)))
        }
        "getblock" => {
            let hash = hash_param(params, 0)?;
            let (raw, height) = reads.block(hash).await?.ok_or("Block not found")?;
            let tip = reads.chain_info().await?.blocks;
            let confirmations = tip.saturating_add(1).saturating_sub(height) as i64;
            wire::block_json(&raw, verbosity(params, 1, 1), height, Some(confirmations))
        }
        "getrawtransaction" => {
            let txid = hash_param(params, 0)?;
            let raw = match param(params, 2).and_then(Value::as_str) {
                // In a block the caller names: Knuth keeps no transaction
                // index, so Pickaxe finds the block first.
                Some(block) => {
                    let (raw, _) = reads
                        .block(hash_from_display(block)?)
                        .await?
                        .ok_or("Block not found")?;
                    wire::transaction_in_block(&raw, &txid)?
                        .ok_or("No such transaction found in the provided block")?
                }
                None => reads
                    .transaction(txid)
                    .await?
                    .ok_or("No such mempool or blockchain transaction")?,
            };
            if verbosity(params, 1, 0) == 0 {
                return Ok(json!(hex::encode(&raw)));
            }
            Ok(wire::decode_transaction(&raw)?.json(Some(&raw)))
        }
        _ => Err(not_offered(method, reads.label())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // What: Knuth's reads answer Pickaxe's calls as BCHN would, from a fake
    // chain whose only block is the genesis block.
    // Look here if: a gRPC or Cap'n Proto Knuth answers differently from
    // its JSON-RPC.
    struct Fake {
        blocks: Vec<Vec<u8>>,
        mempool: Vec<Vec<u8>>,
        chain: Option<&'static str>,
        seen: Option<&'static str>,
        reads: usize,
        /// A taller chain: its tip height, and blocks known only by hash.
        tip: Option<u64>,
        known: Vec<([u8; 32], u64)>,
    }

    impl Reads for Fake {
        fn label(&self) -> &'static str {
            "Knuth test"
        }
        fn network_seen(&mut self) -> &mut Option<&'static str> {
            &mut self.seen
        }
        async fn chain_info(&mut self) -> Result<ChainInfo, String> {
            let tip = self.blocks.last().unwrap();
            let height = self.tip.unwrap_or(self.blocks.len() as u64 - 1);
            Ok(ChainInfo {
                chain: self.chain,
                blocks: height,
                best: Header::from_bytes(tip)?.hash(),
                headers: height,
            })
        }
        async fn block(&mut self, hash: [u8; 32]) -> Result<Option<(Vec<u8>, u64)>, String> {
            self.reads += 1;
            // A taller chain has only the blocks it knows by hash.
            if self.tip.is_some() {
                return Ok(self
                    .known
                    .iter()
                    .find(|(known, _)| *known == hash)
                    .map(|(_, height)| (self.blocks[0].clone(), *height)));
            }
            Ok(self.blocks.iter().enumerate().find_map(|(height, raw)| {
                (Header::from_bytes(raw).unwrap().hash() == hash)
                    .then(|| (raw.clone(), height as u64))
            }))
        }
        async fn transaction(&mut self, hash: [u8; 32]) -> Result<Option<Vec<u8>>, String> {
            Ok(self
                .mempool
                .iter()
                .find(|raw| crate::proof::hash256(raw) == hash)
                .cloned())
        }
    }

    const GENESIS: &str = "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c0101000000010000000000000000000000000000000000000000000000000000000000000000ffffffff4d04ffff001d0104455468652054696d65732030332f4a616e2f32303039204368616e63656c6c6f72206f6e206272696e6b206f66207365636f6e64206261696c6f757420666f722062616e6b73ffffffff0100f2052a01000000434104678afdb0fe5548271967f1a67130b7105cd6a828e03909a67962e0ea1f61deb649f6bc3f4cef38c4f35504e51ec112de5c384df7ba0b8d578a4c702b6bf11d5fac00000000";
    const GENESIS_HASH: &str = "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f";
    const COINBASE: &str = "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b";

    fn fake() -> Fake {
        Fake {
            blocks: vec![hex::decode(GENESIS).unwrap()],
            mempool: Vec::new(),
            chain: Some("main"),
            seen: None,
            reads: 0,
            tip: None,
            known: Vec::new(),
        }
    }

    fn run<T>(future: impl std::future::Future<Output = T>) -> T {
        pollster_block_on(future)
    }

    /// A minimal executor: the fake never waits.
    fn pollster_block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        use std::task::{Context, Poll, Waker};
        let mut future = std::pin::pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
                return value;
            }
        }
    }

    #[test]
    fn the_chain_and_its_blocks_read_as_bchn_shows_them() {
        let mut node = fake();
        let info = run(call(&mut node, "getblockchaininfo", &json!([]))).unwrap();
        assert_eq!(info["chain"], "main");
        assert_eq!(info["blocks"], 0);
        assert_eq!(info["bestblockhash"], GENESIS_HASH);
        assert_eq!(info["initialblockdownload"], false);
        assert_eq!(
            run(call(&mut node, "getblockcount", &json!([]))).unwrap(),
            0
        );
        assert_eq!(
            run(call(&mut node, "getblockhash", &json!([0]))).unwrap(),
            GENESIS_HASH
        );
        assert!(run(call(&mut node, "getblockhash", &json!([1]))).is_err());
        let header = run(call(
            &mut node,
            "getblockheader",
            &json!([GENESIS_HASH, true]),
        ))
        .unwrap();
        assert_eq!(header["confirmations"], 1);
        assert_eq!(header["time"], 1231006505);
        let block = run(call(&mut node, "getblock", &json!([GENESIS_HASH, 2]))).unwrap();
        assert_eq!(block["tx"][0]["txid"], COINBASE);
        let ids = run(call(&mut node, "getblock", &json!([GENESIS_HASH]))).unwrap();
        assert_eq!(ids["tx"][0], COINBASE);
        assert_eq!(
            run(call(&mut node, "getblock", &json!([GENESIS_HASH, 0]))).unwrap(),
            GENESIS
        );
    }

    #[test]
    fn a_transaction_is_found_in_the_block_the_caller_names() {
        let mut node = fake();
        let raw = run(call(
            &mut node,
            "getrawtransaction",
            &json!([COINBASE, false, GENESIS_HASH]),
        ))
        .unwrap();
        assert!(GENESIS.ends_with(raw.as_str().unwrap()));
        let verbose = run(call(
            &mut node,
            "getrawtransaction",
            &json!([COINBASE, 1, GENESIS_HASH]),
        ))
        .unwrap();
        assert_eq!(verbose["txid"], COINBASE);
        assert_eq!(verbose["hex"], raw);
        // Not in the mempool, and no block named: not found.
        assert!(run(call(&mut node, "getrawtransaction", &json!([COINBASE]))).is_err());
    }

    #[test]
    fn what_knuth_does_not_offer_says_so() {
        let mut node = fake();
        for method in [
            "gettxout",
            "getblocktemplate",
            "submitblock",
            "sendrawtransaction",
        ] {
            let error = run(call(&mut node, method, &json!([]))).unwrap_err();
            assert!(super::super::interface::is_not_offered(&error), "{error}");
        }
    }

    #[test]
    fn a_network_without_a_name_is_found_by_its_fork_block_once() {
        let chain = |node: &mut Fake| {
            run(call(node, "getblockchaininfo", &json!([]))).unwrap()["chain"].clone()
        };
        let (fork, fork_hash) = MiningNetwork::Chipnet.fork_block();
        let fork_hash = hash_from_display(fork_hash).unwrap();
        let chipnet_genesis = hash_from_display(MiningNetwork::Chipnet.genesis_block()).unwrap();

        // Below both fork heights the genesis block names the chain, and is
        // read again each time (nothing is proven yet).
        let mut node = fake();
        node.chain = None;
        assert_eq!(chain(&mut node), "main");
        assert_eq!(chain(&mut node), "main");
        assert_eq!(node.seen, None);

        // One block below Chipnet's fork: its genesis (shared with
        // testnet4) names it.
        let mut node = fake();
        node.chain = None;
        node.known = vec![(chipnet_genesis, 0)];
        node.tip = Some(u64::from(fork) - 1);
        assert_eq!(chain(&mut node), "chip");

        // At the fork height the fork block decides, once for the
        // connection.
        node.tip = Some(u64::from(fork));
        node.known = vec![(chipnet_genesis, 0), (fork_hash, u64::from(fork))];
        assert_eq!(chain(&mut node), "chip");
        assert_eq!(node.seen, Some("chip"));
        let reads = node.reads;
        assert_eq!(chain(&mut node), "chip");
        assert_eq!(node.reads, reads);

        // At the fork height without Chipnet's fork block (testnet4): no
        // network, although the genesis block is Chipnet's.
        let mut node = fake();
        node.chain = None;
        node.known = vec![(chipnet_genesis, 0)];
        node.tip = Some(u64::from(fork));
        assert_eq!(chain(&mut node), "");
    }
}
