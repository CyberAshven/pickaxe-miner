//! Electrum WSS client: live PHOTON baton / MiningJob fetch.
//! Owned by Dev Assist. Search consumes MiningJob; no keys.
//! Runtime winner settlement uses this session for ordered parent/settlement broadcast.

use crate::protocol::PhotonDeployment;
#[cfg(test)]
use crate::protocol::MAINNET_PHOTON;
use serde_json::{json, Value};
use std::net::TcpStream;
use std::thread;
use std::time::Duration;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error as WebSocketError, Message, WebSocket};

type Ws = WebSocket<MaybeTlsStream<TcpStream>>;

/// Converts a WebSocket read failure into a connection error.
fn websocket_read_error(error: WebSocketError) -> String {
    match &error {
        WebSocketError::Io(io_error)
            if matches!(
                io_error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            format!("timeout: read: {error}")
        }
        WebSocketError::ConnectionClosed
        | WebSocketError::AlreadyClosed
        | WebSocketError::Io(_)
        | WebSocketError::Tls(_)
        | WebSocketError::Protocol(_) => format!("transport: read: {error}"),
        _ => format!("read: {error}"),
    }
}

pub(crate) use crate::live_job::*;
pub use crate::live_job::{LiveJob, LiveStateSnapshot};

impl LiveJob {
    /// Prints the connected Fulcrum source without exposing secrets.
    pub fn print_summary(&self) {
        println!("electrum:      {}", self.url);
        println!("server.version: {}", self.server_version);
        println!("height:        {}", self.height);
        println!("baton:         {}:{}", self.baton_txid, self.baton_vout);
        println!("baton_height:  {}", self.baton_height);
        println!("age:           {}", self.age);
        let t = &self.target_le_hex;
        let head = &t[..t.len().min(8)];
        let tail = &t[t.len().saturating_sub(8)..];
        println!("target_le:     {head}â€¦{tail}");
        println!("token_amount:  {}", self.token_amount);
        println!("reward_raw:    {}", self.reward_raw);
        println!("commitment:    {} bytes", self.commitment_hex.len() / 2);
    }
}

pub struct ElectrumSession {
    pub url: String,
    pub server_version: Value,
    link: Link,
    deployment: &'static PhotonDeployment,
    pub(crate) fee_policy: Option<(std::time::Instant, u64)>,
    /// Script hashes this session is subscribed to.
    watched: Vec<String>,
    /// A change notice arrived since `take_change` last reported.
    notice: bool,
}

/// Where a session's answers come from: a Fulcrum server over its WebSocket,
/// or the miner's own BCH node over JSON-RPC ("mining is for nodes").
enum Link {
    Fulcrum {
        ws: Box<Ws>,
        next_id: u64,
        buf: String,
    },
    Node {
        endpoint: String,
        photon: Box<crate::node::NativePhotonSession>,
    },
    /// A home Fulcrum server over plain TCP, one JSON-RPC
    /// request per line (only to private addresses; see the configuration).
    /// `buf` keeps bytes received after the last complete line.
    Tcp {
        stream: Box<TcpStream>,
        next_id: u64,
        buf: Vec<u8>,
    },
}

/// How many recent blocks a node without a transaction index searches for a
/// transaction by id; claims looked up this way are recent.
const NODE_RECENT_BLOCKS: u64 = 24;

/// The Fulcrum methods the miner uses, answered by a BCH node with standard
/// RPCs (no transaction index needed).
pub(crate) fn node_rpc(endpoint: &str, method: &str, params: &Value) -> Result<Value, String> {
    use crate::node::rpc_call;
    match method {
        "server.ping" => rpc_call(endpoint, "getblockcount", json!([])).map(|_| Value::Null),
        "server.version" => rpc_call(endpoint, "getnetworkinfo", json!([])).map(|info| {
            json!([
                info.get("subversion").cloned().unwrap_or(Value::Null),
                "node"
            ])
        }),
        // What: a node whose getmempoolinfo has no mempoolminfee is answered
        // with its getnetworkinfo relayfee in that field.
        // Why: a node that reports no dynamic minimum enforces its static
        // relay fee; Knuth 1.7.0 leaves the field out (k-nuth/kth#1085), and
        // the claim-fee check then failed every refresh. A field that is
        // there but malformed is still an error downstream.
        // Look here if: mining through a node stops at the fee check.
        "mempool.get_info" => {
            let mut info = rpc_call(endpoint, "getmempoolinfo", json!([]))?;
            if info.get("mempoolminfee").is_none() {
                let relay = rpc_call(endpoint, "getnetworkinfo", json!([]))?
                    .get("relayfee")
                    .cloned()
                    .ok_or("the node's getnetworkinfo omitted relayfee")?;
                info.as_object_mut()
                    .ok_or("the node's getmempoolinfo is not an object")?
                    .insert("mempoolminfee".into(), relay);
            }
            Ok(info)
        }
        "blockchain.relayfee" => rpc_call(endpoint, "getnetworkinfo", json!([]))?
            .get("relayfee")
            .cloned()
            .ok_or_else(|| "the node's getnetworkinfo omitted relayfee".into()),
        "blockchain.transaction.broadcast" => {
            rpc_call(endpoint, "sendrawtransaction", json!([params[0].clone()]))
        }
        "blockchain.transaction.get" => {
            let txid = params[0]
                .as_str()
                .ok_or("transaction id must be a string")?;
            node_raw_transaction(endpoint, txid)?
                .map(Value::String)
                .ok_or_else(|| "no such transaction at the node".into())
        }
        _ => Err(format!("{method} is not answered by a node")),
    }
}

/// Whether a `getrawtransaction` error without a block hash means the node
/// lacks a transaction index or does not hold the transaction in its mempool,
/// rather than a real transport/auth/RPC failure.
fn is_unindexed_or_missing_tx(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("no such")
        || lower.contains("no information available about transaction")
        || lower.contains("transaction index must be enabled")
        || lower.contains("bchd grpc without txindex")
}

/// Maximum number of recent blocks `node_raw_transaction` searches on
/// `endpoint`. Typed Knuth (`capnp://`, or a gRPC endpoint whose `gettxout` is
/// not offered) walks back at most `KNUTH_MAX_WALK` blocks from the tip
/// (`KNUTH_MAX_WALK + 1` blocks total); local `grpc://` bchd keeps the full
/// `NODE_RECENT_BLOCKS` range.
fn recent_block_limit(endpoint: &str, gettxout_not_offered: bool) -> u64 {
    let scheme = endpoint
        .split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase());
    if gettxout_not_offered || scheme.as_deref() == Some("capnp") {
        (crate::node::interface::KNUTH_MAX_WALK + 1).min(NODE_RECENT_BLOCKS)
    } else {
        NODE_RECENT_BLOCKS
    }
}

/// A transaction's bytes from a node without a transaction index: from its
/// mempool; else from the block holding one of its unspent outputs; else from
/// one of the last blocks. `None` when none of them has it.
pub(crate) fn node_raw_transaction(endpoint: &str, txid: &str) -> Result<Option<String>, String> {
    use crate::node::rpc_call;
    match rpc_call(endpoint, "getrawtransaction", json!([txid, false])) {
        Ok(Value::String(raw)) => return Ok(Some(raw)),
        Ok(_) => return Err("the node returned non-hex transaction data".into()),
        // Without a transaction index a confirmed transaction is "no such"
        // (BCHN/Knuth) or "transaction index must be enabled" (bchd);
        // anything else is the node failing.
        Err(error) if is_unindexed_or_missing_tx(&error) => {}
        Err(error) => return Err(error),
    }
    // A pruned node no longer has old blocks' data: not found there either.
    let in_block = |hash: &Value| -> Result<Option<String>, String> {
        match rpc_call(endpoint, "getrawtransaction", json!([txid, false, hash])) {
            Ok(Value::String(raw)) => Ok(Some(raw)),
            Ok(_) => Err("the node returned non-hex transaction data".into()),
            Err(error)
                if ["no such", "pruned", "not available"]
                    .iter()
                    .any(|gone| error.to_ascii_lowercase().contains(gone)) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    };
    let tip = rpc_call(endpoint, "getblockcount", json!([]))?
        .as_u64()
        .ok_or("getblockcount returned a non-number")?;
    let mut gettxout_not_offered = false;
    for vout in 0..4u32 {
        let output = match rpc_call(endpoint, "gettxout", json!([txid, vout, false])) {
            Ok(output) => output,
            // Typed Knuth (gRPC / Cap'n Proto) does not offer gettxout yet:
            // skip the output probe and search recent blocks instead.
            Err(error) if crate::node::interface::is_not_offered(&error) => {
                gettxout_not_offered = true;
                break;
            }
            Err(error) => return Err(error),
        };
        let Some(confirmations) = output.get("confirmations").and_then(Value::as_u64) else {
            continue;
        };
        if confirmations == 0 || confirmations > tip + 1 {
            break;
        }
        let hash = rpc_call(endpoint, "getblockhash", json!([tip + 1 - confirmations]))?;
        if let Some(raw) = in_block(&hash)? {
            return Ok(Some(raw));
        }
    }
    let recent_blocks = recent_block_limit(endpoint, gettxout_not_offered);
    for depth in 0..recent_blocks.min(tip + 1) {
        let hash = match rpc_call(endpoint, "getblockhash", json!([tip - depth])) {
            Ok(hash) => hash,
            // A transport whose walk stops earlier than `recent_blocks` (for
            // instance Knuth reached over `grpcs://`) has no deeper blocks to
            // check here.
            Err(error) if error.contains("needs a query by height") => break,
            Err(error) => return Err(error),
        };
        if let Some(raw) = in_block(&hash)? {
            return Ok(Some(raw));
        }
    }
    Ok(None)
}

impl ElectrumSession {
    /// Ban-safe connect: **one endpoint at a time**, exponential backoff between
    /// tries, never parallel fan-out. Custom URL should already be first in `endpoints`.
    #[cfg(test)]
    pub fn connect_failover(endpoints: &[String]) -> Result<Self, String> {
        Self::connect_failover_for_deployment(endpoints, &MAINNET_PHOTON)
    }

    /// Connects using the selected PHOTON contract deployment.
    pub fn connect_failover_for_deployment(
        endpoints: &[String],
        deployment: &'static PhotonDeployment,
    ) -> Result<Self, String> {
        deployment.verify()?;
        if endpoints.is_empty() {
            return Err("no Electrum/Fulcrum endpoints configured".into());
        }
        let mut failures = Vec::new();
        let mut backoff_ms: u64 = 400;
        for (i, url) in endpoints.iter().enumerate() {
            if i > 0 {
                thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms.saturating_mul(2)).min(8_000);
            }
            match Self::connect_one(url, deployment) {
                Ok(s) => return Ok(s),
                Err(e) => failures.push(format!("{url}: {e}")),
            }
        }
        Err(format!(
            "All Electrum/Fulcrum endpoints failed (sequential, ban-safe):\n{}",
            failures.join("\n")
        ))
    }

    /// Connects to the miner's own BCH node(s), in order. The PHOTON baton is
    /// taken from `known` (the job being mined, or a Fulcrum server's answer)
    /// once the node confirms it, and otherwise found in the node's UTXO set
    /// (a scan of a minute or two on mainnet); it is then followed through
    /// the node's mempool and blocks, and claims go out through the node.
    pub fn connect_node_failover(
        endpoints: &[String],
        deployment: &'static PhotonDeployment,
        known: Option<&LiveJob>,
    ) -> Result<Self, String> {
        deployment.verify()?;
        let photon = match known {
            Some(job) => crate::node::NativePhotonSession::resume(endpoints, deployment, job)?,
            None => crate::node::NativePhotonSession::connect_failover(endpoints, deployment)?,
        };
        let endpoint = photon.endpoint().to_owned();
        let server_version =
            node_rpc(&endpoint, "server.version", &json!([])).unwrap_or(Value::Null);
        Ok(Self {
            url: crate::node::redact_url(&endpoint),
            server_version,
            link: Link::Node {
                endpoint,
                photon: Box::new(photon),
            },
            deployment,
            fee_policy: None,
            watched: Vec::new(),
            notice: false,
        })
    }

    /// Whether this session is the miner's own node.
    pub fn is_node(&self) -> bool {
        matches!(self.link, Link::Node { .. })
    }

    /// The node's tip height from one `getblockcount`; `None` on a Fulcrum
    /// session, whose pushed block notices tell instead.
    pub fn node_tip_height(&mut self) -> Result<Option<u32>, String> {
        let Link::Node { endpoint, .. } = &self.link else {
            return Ok(None);
        };
        crate::node::rpc_call(endpoint, "getblockcount", json!([]))?
            .as_u64()
            .and_then(|height| u32::try_from(height).ok())
            .map(Some)
            .ok_or_else(|| "getblockcount returned a non-number".into())
    }

    /// A node session on `photon` without contacting the node.
    #[cfg(test)]
    pub(crate) fn node_for_test(
        photon: crate::node::NativePhotonSession,
        deployment: &'static PhotonDeployment,
    ) -> Self {
        Self {
            url: crate::node::redact_url(photon.endpoint()),
            server_version: Value::Null,
            link: Link::Node {
                endpoint: photon.endpoint().to_owned(),
                photon: Box::new(photon),
            },
            deployment,
            fee_policy: None,
            watched: Vec::new(),
            notice: false,
        }
    }

    /// Connects to a Fulcrum server over plain TCP
    /// (`tcp://HOST:PORT`), with the same 15 s timeouts as WebSocket.
    fn connect_tcp(url_str: &str, deployment: &'static PhotonDeployment) -> Result<Self, String> {
        use std::net::ToSocketAddrs;
        let address = url_str
            .get(6..)
            .ok_or("malformed tcp:// endpoint")?
            .split('/')
            .next()
            .unwrap_or_default();
        let target = address
            .to_socket_addrs()
            .map_err(|e| format!("connect: {e}"))?
            .next()
            .ok_or("connect: the address does not resolve")?;
        let stream = std::net::TcpStream::connect_timeout(&target, Duration::from_secs(10))
            .map_err(|e| format!("connect: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
        let mut session = Self {
            url: url_str.to_string(),
            server_version: Value::Null,
            link: Link::Tcp {
                stream: Box::new(stream),
                next_id: 1,
                buf: Vec::new(),
            },
            deployment,
            fee_policy: None,
            watched: Vec::new(),
            notice: false,
        };
        let ver = session.rpc("server.version", json!(["pickaxe-miner", "1.4.1"]))?;
        session.server_version = ver;
        Ok(session)
    }

    /// Connects to one Fulcrum endpoint and verifies its response.
    fn connect_one(url_str: &str, deployment: &'static PhotonDeployment) -> Result<Self, String> {
        if url_str.len() > 6 && url_str[..6].eq_ignore_ascii_case("tcp://") {
            return Self::connect_tcp(url_str, deployment);
        }
        // Through rustls (see `tls`).
        let (ws, _resp) = crate::tls::websocket(url_str)?;

        match ws.get_ref() {
            MaybeTlsStream::Rustls(t) => {
                let _ = t.get_ref().set_read_timeout(Some(Duration::from_secs(15)));
                let _ = t.get_ref().set_write_timeout(Some(Duration::from_secs(15)));
            }
            MaybeTlsStream::Plain(t) => {
                let _ = t.set_read_timeout(Some(Duration::from_secs(15)));
                let _ = t.set_write_timeout(Some(Duration::from_secs(15)));
            }
            _ => {}
        }

        let mut session = Self {
            url: url_str.to_string(),
            server_version: Value::Null,
            link: Link::Fulcrum {
                ws: Box::new(ws),
                next_id: 1,
                buf: String::new(),
            },
            deployment,
            fee_policy: None,
            watched: Vec::new(),
            notice: false,
        };

        let ver = session.rpc("server.version", json!(["pickaxe-miner", "1.4.1"]))?;
        session.server_version = ver;
        Ok(session)
    }

    /// Sends an Electrum JSON-RPC request over the WebSocket, or asks the
    /// node the same question in its own RPCs.
    pub fn rpc(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let notice = &mut self.notice;
        let (ws, next_id, buf) = match &mut self.link {
            Link::Fulcrum { ws, next_id, buf } => (ws, next_id, buf),
            Link::Node { endpoint, .. } => return node_rpc(endpoint, method, &params),
            Link::Tcp {
                stream,
                next_id,
                buf,
            } => return tcp_rpc(stream, next_id, buf, notice, method, params),
        };
        let id = *next_id;
        *next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let line = format!("{req}\n");
        ws.send(Message::Text(line.into()))
            .map_err(|e| format!("transport: send: {e}"))?;

        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            if std::time::Instant::now() > deadline {
                return Err(format!("timeout: rpc waiting for id={id} ({method})"));
            }
            let msg = ws.read().map_err(websocket_read_error)?;
            match msg {
                Message::Text(t) => {
                    if let Some(result) = consume_rpc_text(buf, &t, id, notice)? {
                        return Ok(result);
                    }
                }
                Message::Ping(p) => {
                    ws.send(Message::Pong(p))
                        .map_err(|e| format!("transport: pong send: {e}"))?;
                }
                Message::Close(_) => return Err("transport: socket closed".into()),
                _ => {}
            }
        }
    }

    /// Submit a raw tx hex via lockchain.transaction.broadcast. Explicit only.
    pub fn broadcast_raw(&mut self, raw_tx_hex: &str) -> Result<String, String> {
        let hex = raw_tx_hex.trim();
        if hex.is_empty() || !hex.len().is_multiple_of(2) {
            return Err("raw tx hex empty or odd length".into());
        }
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("raw tx must be hex".into());
        }
        let v = self.rpc("blockchain.transaction.broadcast", json!([hex]))?;
        match v {
            Value::String(txid) => Ok(txid),
            other => Ok(other.to_string()),
        }
    }

    /// Return true when this server can retrieve the transaction by txid.
    /// Used only to make retrying a previously journaled submission idempotent.
    pub fn transaction_known(&mut self, txid: &str) -> Result<bool, String> {
        if txid.len() != 64 || !txid.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("transaction id must be exactly 64 hexadecimal characters".into());
        }
        match self.rpc("blockchain.transaction.get", json!([txid, false])) {
            Ok(Value::String(_)) => Ok(true),
            Ok(Value::Null) => Ok(false),
            Ok(_) => Ok(true),
            Err(error) => {
                let lower = error.to_ascii_lowercase();
                if lower.contains("no such") || lower.contains("not found") {
                    Ok(false)
                } else {
                    Err(error)
                }
            }
        }
    }

    /// What: subscribes this Fulcrum session to a script hash, once. The
    /// server then pushes a notice whenever the script's outputs change, and
    /// each `blockchain.headers.subscribe` call already brings notices of new
    /// blocks; `take_change` reports both. `false` for a node, or a server
    /// that refuses the subscription, which are read on the short timer.
    /// Why: a miner rereads state when it changed, not on every tick.
    /// Look here if: a claim or a block is noticed only at the safety read.
    pub fn watch_script_hash(&mut self, script_hash: &str) -> Result<bool, String> {
        if self.is_node() {
            return Ok(false);
        }
        if self
            .watched
            .iter()
            .any(|known| known.eq_ignore_ascii_case(script_hash))
        {
            return Ok(true);
        }
        match self.rpc("blockchain.scripthash.subscribe", json!([script_hash])) {
            Ok(_) => {
                self.watched.push(script_hash.to_ascii_lowercase());
                Ok(true)
            }
            Err(error) if error.starts_with("rpc error") => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Whether this session receives change notices.
    pub fn watching(&self) -> bool {
        !self.watched.is_empty()
    }

    /// Reads what the server already pushed, without waiting, and reports
    /// whether a change notice arrived since the last call.
    pub fn take_change(&mut self) -> Result<bool, String> {
        let notice = &mut self.notice;
        match &mut self.link {
            Link::Node { .. } => {}
            Link::Fulcrum { ws, buf, .. } => drain_websocket(ws, buf, notice)?,
            Link::Tcp { stream, buf, .. } => drain_tcp(stream, buf, notice)?,
        }
        Ok(std::mem::take(&mut self.notice))
    }

    /// Fetches a PHOTON mining job from the active Fulcrum source.
    pub fn fetch_live_job(&mut self) -> Result<LiveJob, String> {
        self.fetch_live_snapshot().map(|snapshot| snapshot.job)
    }

    /// Fetches the authoritative live PHOTON baton snapshot.
    pub fn fetch_live_snapshot(&mut self) -> Result<LiveStateSnapshot, String> {
        // The node follows its baton from its own state.
        if let Link::Node { photon, .. } = &mut self.link {
            return photon.refresh();
        }
        let mut last_error = String::new();
        for _ in 0..4 {
            match self.read_live_snapshot() {
                Ok(snapshot) => return Ok(snapshot),
                Err(error) if snapshot_reread(&error) => last_error = error,
                Err(error) => return Err(error),
            }
        }
        Err(last_error)
    }

    /// Reads a consistent snapshot from the active Fulcrum session.
    fn read_live_snapshot(&mut self) -> Result<LiveStateSnapshot, String> {
        self.watch_script_hash(self.deployment.script_hash_hex)?;
        let header_before = self.rpc("blockchain.headers.subscribe", json!([]))?;
        let unspent = self.rpc(
            "blockchain.scripthash.listunspent",
            json!([self.deployment.script_hash_hex, "include_tokens"]),
        )?;
        let header_after = self.rpc("blockchain.headers.subscribe", json!([]))?;

        let tip_hash = stable_fulcrum_tip_hash(&header_before, &header_after)?;

        let mut job = live_job_from_fulcrum_values_for_deployment(
            &self.url,
            self.server_version.clone(),
            &header_after,
            &unspent,
            self.deployment,
        )?;
        if !job.tip_hash.eq_ignore_ascii_case(&tip_hash) {
            return Err("Fulcrum PHOTON snapshot tip identity is inconsistent".into());
        }
        let switch = crate::protocol::faster_blocks_switch(
            self.deployment,
            job.height,
            &tip_hash,
            crate::live_job::unix_now(),
            |first, last| {
                let reply =
                    self.rpc("blockchain.block.headers", json!([first, last - first + 1]))?;
                // Protocol 1.4 joins the headers in "hex"; 1.6 lists them.
                let joined = match (reply.get("hex"), reply.get("headers")) {
                    (Some(Value::String(hex)), _) => hex.clone(),
                    (_, Some(Value::Array(list))) => list
                        .iter()
                        .map(|header| {
                            header
                                .as_str()
                                .ok_or("blockchain.block.headers listed a non-string header")
                        })
                        .collect::<Result<String, _>>()?,
                    _ => return Err("blockchain.block.headers returned no headers".into()),
                };
                crate::live_job::raw_header_times(&joined)
            },
        )?;
        if switch != self.deployment.faster_blocks_height {
            crate::live_job::apply_faster_blocks(&mut job, switch)?;
        }
        job.relay_fee_sats_per_kb = self.fee_policy.map_or(1_000, |(_, fee)| fee);
        Ok(LiveStateSnapshot { tip_hash, job })
    }
}

/// One request over a plain-TCP Electrum link: a line out,
/// then lines in until the answer with its id. Notices on the way set
/// `notice`; a partial line stays in `buf` for the next read.
fn tcp_rpc(
    stream: &mut TcpStream,
    next_id: &mut u64,
    buf: &mut Vec<u8>,
    notice: &mut bool,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    use std::io::{Read, Write};
    let id = *next_id;
    *next_id += 1;
    let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    stream
        .write_all(format!("{req}\n").as_bytes())
        .map_err(|e| format!("transport: send: {e}"))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        while let Some(line) = take_line(buf) {
            let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if let Some(result) = rpc_value_for_id(&value, id) {
                return result;
            }
            *notice |= is_change_notice(&value);
        }
        if std::time::Instant::now() > deadline {
            return Err(format!("timeout: rpc waiting for id={id} ({method})"));
        }
        let mut chunk = [0u8; 4096];
        let read = stream
            .read(&mut chunk)
            .map_err(|e| format!("transport: read: {e}"))?;
        if read == 0 {
            return Err("transport: socket closed".into());
        }
        buf.extend_from_slice(&chunk[..read]);
    }
}

/// Removes the first complete line from `buf`.
fn take_line(buf: &mut Vec<u8>) -> Option<String> {
    let end = buf.iter().position(|byte| *byte == b'\n')?;
    let line: Vec<u8> = buf.drain(..=end).collect();
    Some(String::from_utf8_lossy(&line).into_owned())
}

/// Whether an Electrum message is a pushed notice of a new block or of a
/// change to a subscribed script.
fn is_change_notice(value: &Value) -> bool {
    value.get("id").is_none_or(Value::is_null)
        && matches!(
            value.get("method").and_then(Value::as_str),
            Some("blockchain.headers.subscribe" | "blockchain.scripthash.subscribe")
        )
}

/// Switches a WebSocket's socket between blocking and non-blocking reads;
/// `false` when its stream type has no socket to switch.
fn set_nonblocking(ws: &Ws, nonblocking: bool) -> Result<bool, String> {
    let stream = match ws.get_ref() {
        MaybeTlsStream::Rustls(tls) => tls.get_ref(),
        MaybeTlsStream::Plain(tcp) => tcp,
        _ => return Ok(false),
    };
    stream
        .set_nonblocking(nonblocking)
        .map(|()| true)
        .map_err(|e| format!("transport: {e}"))
}

/// Reads every frame a WebSocket already received, without waiting.
fn drain_websocket(ws: &mut Ws, buf: &mut String, notice: &mut bool) -> Result<(), String> {
    if !set_nonblocking(ws, true)? {
        return Ok(());
    }
    let drained = (|| loop {
        match ws.read() {
            Ok(Message::Text(text)) => {
                consume_rpc_text(buf, &text, 0, notice)?;
            }
            Ok(Message::Close(_)) => return Err("transport: socket closed".to_string()),
            Ok(_) => {}
            Err(WebSocketError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {
                return Ok(())
            }
            Err(error) => return Err(websocket_read_error(error)),
        }
    })();
    set_nonblocking(ws, false)?;
    drained
}

/// Reads every line a plain-TCP link already received, without waiting.
fn drain_tcp(stream: &mut TcpStream, buf: &mut Vec<u8>, notice: &mut bool) -> Result<(), String> {
    use std::io::Read;
    stream
        .set_nonblocking(true)
        .map_err(|e| format!("transport: {e}"))?;
    let drained = (|| {
        let mut chunk = [0u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => return Err("transport: socket closed".to_string()),
                Ok(read) => buf.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(format!("transport: read: {error}")),
            }
        }
    })();
    stream
        .set_nonblocking(false)
        .map_err(|e| format!("transport: {e}"))?;
    drained?;
    while let Some(line) = take_line(buf) {
        if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
            *notice |= is_change_notice(&value);
        }
    }
    Ok(())
}

/// Matches an RPC response to its request identifier.
fn rpc_value_for_id(value: &Value, id: u64) -> Option<Result<Value, String>> {
    if !id_matches(value, id) {
        return None;
    }
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Some(Err(format!("rpc error: {error}")));
    }
    Some(Ok(value.get("result").cloned().unwrap_or(Value::Null)))
}

/// Decodes a text frame into an Electrum RPC result; change notices in it
/// set `notice`.
fn consume_rpc_text(
    buf: &mut String,
    text: &str,
    id: u64,
    notice: &mut bool,
) -> Result<Option<Value>, String> {
    buf.push_str(text);
    while let Some(pos) = buf.find('\n') {
        let line = buf[..pos].trim().to_string();
        buf.drain(..=pos);
        if line.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(&line).map_err(|error| {
            format!("transport: json: {error}: {}", &line[..line.len().min(160)])
        })?;
        if let Some(result) = rpc_value_for_id(&value, id) {
            return result.map(Some);
        }
        *notice |= is_change_notice(&value);
    }

    let trimmed = buf.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        // A WebSocket message may contain a complete Electrum notification
        // without a trailing newline. Consume it so the next RPC response is
        // never concatenated onto stale notification bytes.
        let matched = rpc_value_for_id(&value, id);
        buf.clear();
        if let Some(result) = matched {
            return result.map(Some);
        }
        *notice |= is_change_notice(&value);
    }
    Ok(None)
}

/// Checks whether an Electrum response ID matches the request.
fn id_matches(v: &Value, id: u64) -> bool {
    v.get("id").and_then(|x| x.as_u64()) == Some(id)
        || v.get("id").and_then(|x| x.as_i64()).map(|x| x as u64) == Some(id)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chipnet_job_accepts_only_chipnet_baton_category() {
        let header = json!({
            "height": 10,
            "hex": "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c"
        });
        let baton = |category: &str, txid: &str| {
            json!({
                "tx_hash": txid,
                "tx_pos": 0,
                "height": 9,
                "value": 1000,
                "token_data": {
                    "category": category,
                    "amount": "840001",
                    "nft": {"capability": "mutable", "commitment": format!("00000000{}", "01".repeat(32))}
                }
            })
        };
        let mainnet_txid = "11".repeat(32);
        let chipnet_txid = "22".repeat(32);
        let unspent = json!([
            baton(crate::protocol::MAINNET_CATEGORY_HEX, &mainnet_txid),
            baton(crate::protocol::CHIPNET_CATEGORY_HEX, &chipnet_txid)
        ]);
        let chipnet_job = live_job_from_fulcrum_values_for_deployment(
            "wss://fixture.invalid",
            json!(["Fulcrum", "1.5"]),
            &header,
            &unspent,
            &crate::protocol::CHIPNET_PHOTON,
        )
        .unwrap();
        assert_eq!(chipnet_job.baton_txid, chipnet_txid);
        let mainnet_job = live_job_from_fulcrum_values(
            "wss://fixture.invalid",
            json!(["Fulcrum", "1.5"]),
            &header,
            &unspent,
        )
        .unwrap();
        assert_eq!(mainnet_job.baton_txid, mainnet_txid);

        let mut invalid_target =
            json!([baton(crate::protocol::CHIPNET_CATEGORY_HEX, &chipnet_txid)]);
        invalid_target[0]["token_data"]["nft"]["commitment"] =
            json!(format!("00000000{}80", "00".repeat(31)));
        let error = live_job_from_fulcrum_values_for_deployment(
            "wss://fixture.invalid",
            Value::Null,
            &header,
            &invalid_target,
            &crate::protocol::CHIPNET_PHOTON,
        )
        .unwrap_err();
        assert!(error.contains("positive ScriptNum"), "{error}");
        invalid_target[0]["token_data"]["nft"]["commitment"] =
            json!(format!("00000000{}", "00".repeat(32)));
        let error = live_job_from_fulcrum_values_for_deployment(
            "wss://fixture.invalid",
            Value::Null,
            &header,
            &invalid_target,
            &crate::protocol::CHIPNET_PHOTON,
        )
        .unwrap_err();
        assert!(error.contains("positive ScriptNum"), "{error}");
    }

    #[test]
    fn block_template_payload_cannot_become_a_photon_job() {
        let header = json!({
            "height": 0,
            "hex": "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c"
        });
        let gbt = json!({
            "previousblockhash": "00".repeat(32),
            "bits": "1d00ffff",
            "target": "00000000ffff0000000000000000000000000000000000000000000000000000",
            "height": 1,
            "coinbasevalue": 312500000
        });
        let error = live_job_from_fulcrum_values(
            "http://node.invalid",
            json!(["BCHN", "28.0"]),
            &header,
            &gbt,
        )
        .expect_err("getblocktemplate object is not a PHOTON baton");
        assert!(
            error.contains("UTXO") || error.contains("PHOTON baton"),
            "{error}"
        );

        let gbt_shaped_utxo = json!([{
            "tx_hash": "11".repeat(32),
            "tx_pos": 0,
            "height": 0,
            "value": 312500000,
            "bits": "1d00ffff",
            "target": "ff".repeat(32)
        }]);
        let error = live_job_from_fulcrum_values(
            "http://node.invalid",
            json!(["BCHN", "28.0"]),
            &header,
            &gbt_shaped_utxo,
        )
        .expect_err("compact bits must not become a PHOTON target");
        assert!(error.contains("exactly one live PHOTON baton"), "{error}");
    }

    #[test]
    fn fulcrum_header_hash_matches_genesis_header() {
        let header = json!({
            "height": 0,
            "hex": "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c"
        });
        assert_eq!(
            fulcrum_header_hash(&header).unwrap(),
            "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f"
        );
    }

    #[test]
    fn fulcrum_snapshot_requires_stable_height_and_tip_hash() {
        let before = json!({
            "height": 0,
            "hex": "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c"
        });
        assert!(stable_fulcrum_tip_hash(&before, &before).is_ok());

        let mut changed_height = before.clone();
        changed_height["height"] = json!(1);
        assert!(stable_fulcrum_tip_hash(&before, &changed_height).is_err());

        let mut changed_header = before.clone();
        let mut header_hex = before["hex"].as_str().unwrap().to_string();
        header_hex.replace_range(0..2, "02");
        changed_header["hex"] = json!(header_hex);
        let moved = stable_fulcrum_tip_hash(&before, &changed_header).unwrap_err();
        assert!(snapshot_reread(&moved));
    }

    #[test]
    fn fulcrum_header_hash_rejects_non_header_payloads() {
        assert!(fulcrum_header_hash(&json!({"height": 1, "hex": "00"})).is_err());
        assert!(fulcrum_header_hash(&json!({"height": 1})).is_err());
    }

    #[test]
    fn live_job_requires_a_concrete_bch_tip_identity() {
        let error = live_job_from_fulcrum_values(
            "wss://fixture.invalid",
            json!(["Fulcrum", "1.5"]),
            &json!({"height": 1}),
            &json!([]),
        )
        .unwrap_err();
        assert!(error.contains("omitted hex"), "{error}");
    }

    #[test]
    fn websocket_read_timeout_is_distinct_from_transport_loss() {
        let timeout = websocket_read_error(WebSocketError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "slow server",
        )));
        assert!(timeout.starts_with("timeout:"), "{timeout}");

        let reset = websocket_read_error(WebSocketError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "peer reset",
        )));
        assert!(reset.starts_with("transport:"), "{reset}");
    }

    #[test]
    fn rpc_consumes_notification_without_newline_before_response() {
        let mut buf = String::new();
        let mut notice = false;
        let notification =
            r#"{"jsonrpc":"2.0","method":"blockchain.headers.subscribe","params":[{"height":1}]}"#;
        assert_eq!(
            consume_rpc_text(&mut buf, notification, 7, &mut notice).unwrap(),
            None
        );
        assert!(buf.is_empty());
        assert!(notice);

        let mut notice = false;
        let response = r#"{"jsonrpc":"2.0","id":7,"result":{"height":1}}"#;
        assert_eq!(
            consume_rpc_text(&mut buf, response, 7, &mut notice).unwrap(),
            Some(json!({"height": 1}))
        );
        assert!(buf.is_empty());
        assert!(!notice);
    }

    #[test]
    fn rpc_ignores_interleaved_notification_and_returns_matching_response() {
        let mut buf = String::new();
        let mut notice = false;
        let payload = concat!(
            "{\"jsonrpc\":\"2.0\",\"method\":\"blockchain.scripthash.subscribe\",\"params\":[\"ab\",\"cd\"]}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":9,\"result\":[\"ok\"]}\n"
        );
        assert_eq!(
            consume_rpc_text(&mut buf, payload, 9, &mut notice).unwrap(),
            Some(json!(["ok"]))
        );
        assert!(notice);
    }

    #[test]
    /// Only pushed block and script notices count as changes.
    fn change_notices_are_pushed_block_and_script_notices() {
        assert!(is_change_notice(&json!({
            "jsonrpc": "2.0", "method": "blockchain.scripthash.subscribe", "params": ["ab", "cd"]
        })));
        assert!(is_change_notice(&json!({
            "jsonrpc": "2.0", "method": "blockchain.headers.subscribe", "params": [{"height": 3}]
        })));
        assert!(!is_change_notice(&json!({
            "jsonrpc": "2.0", "id": 4, "method": "blockchain.headers.subscribe", "result": {}
        })));
        assert!(!is_change_notice(&json!({
            "jsonrpc": "2.0", "method": "server.peers.subscribe", "params": []
        })));
    }

    /// A scripted BCH node: answers each JSON-RPC call in order, checking its
    /// method, with a result or an RPC error.
    fn scripted_node(
        calls: Vec<(&'static str, Result<Value, &'static str>)>,
    ) -> (String, thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for (method, answer) in calls {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                let start = loop {
                    let read = stream.read(&mut buffer).unwrap();
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                        let length = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break end + 4;
                        }
                    }
                    assert!(read > 0, "connection closed before the request");
                };
                let body: Value = serde_json::from_slice(&request[start..]).unwrap();
                assert_eq!(body["method"], method);
                let reply = match answer {
                    Ok(result) => json!({"result": result, "error": null, "id": body["id"]}),
                    Err(message) => json!({"result": null,
                        "error": {"code": -5, "message": message}, "id": body["id"]}),
                }
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.len(),
                    reply
                )
                .unwrap();
            }
        });
        (format!("http://{address}"), server)
    }

    // What: a Fulcrum server over plain TCP (one JSON-RPC line each way, a
    // notification skipped) gives the PHOTON job as a WebSocket one does.
    // Look here if: connect_tcp or tcp_rpc changes.
    #[test]
    fn a_tcp_fulcrum_gives_the_photon_job() {
        use std::io::{BufRead, BufReader, Write};
        let header = "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c";
        let txid = "11".repeat(32);
        let baton = json!({
            "tx_hash": txid,
            "tx_pos": 0,
            "height": 9,
            "value": 1000,
            "token_data": {
                "category": crate::protocol::MAINNET_CATEGORY_HEX,
                "amount": "840001",
                "nft": {"capability": "mutable", "commitment": format!("00000000{}", "01".repeat(32))}
            }
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("tcp://{}", listener.local_addr().unwrap());
        let (done, finished) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            for _ in 0..5 {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(line.trim()).unwrap();
                let result = match request["method"].as_str().unwrap() {
                    "server.version" => json!(["Fulcrum 1.12.0", "1.5"]),
                    "blockchain.scripthash.subscribe" => json!("aa"),
                    "blockchain.headers.subscribe" => json!({"height": 10, "hex": header}),
                    "blockchain.scripthash.listunspent" => json!([baton]),
                    other => panic!("unexpected {other}"),
                };
                // A notification first, which the client skips.
                writeln!(
                    writer,
                    "{}",
                    json!({"jsonrpc": "2.0", "method": "blockchain.headers.subscribe", "params": []})
                )
                .unwrap();
                writeln!(
                    writer,
                    "{}",
                    json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                )
                .unwrap();
            }
            // Keep the connection open until the client has checked.
            let _ = finished.recv();
        });
        let mut session =
            ElectrumSession::connect_failover_for_deployment(&[url], &MAINNET_PHOTON).unwrap();
        assert!(!session.is_node());
        let job = session.fetch_live_job().unwrap();
        // The block notices that came with the answers count as a change.
        assert!(session.take_change().unwrap());
        assert!(!session.take_change().unwrap());
        drop(done);
        server.join().unwrap();
        assert_eq!((job.height, job.baton_txid.as_str()), (10, txid.as_str()));
        assert!(session.watching());
        // The server has gone: a check reports the closed link once the close
        // arrives.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut closed = false;
        while !closed && std::time::Instant::now() < deadline {
            closed = session.take_change().is_err();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(closed, "the closed link was not reported");
    }

    // What: a subscribed session reports a change the server pushes later,
    // once, even when the notice arrives in two pieces.
    // Look here if: take_change or drain_tcp changes.
    #[test]
    fn a_watched_tcp_fulcrum_reports_a_pushed_change_once() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("tcp://{}", listener.local_addr().unwrap());
        let (push, pushed) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            for _ in 0..2 {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(line.trim()).unwrap();
                let result = match request["method"].as_str().unwrap() {
                    "server.version" => json!(["Fulcrum 1.12.0", "1.5"]),
                    "blockchain.scripthash.subscribe" => json!("aa"),
                    other => panic!("unexpected {other}"),
                };
                writeln!(
                    writer,
                    "{}",
                    json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                )
                .unwrap();
            }
            pushed.recv().unwrap();
            let notice = json!({
                "jsonrpc": "2.0",
                "method": "blockchain.scripthash.subscribe",
                "params": [MAINNET_PHOTON.script_hash_hex, "bb"]
            })
            .to_string();
            let (head, tail) = notice.split_at(notice.len() / 2);
            writer.write_all(head.as_bytes()).unwrap();
            writer.flush().unwrap();
            thread::sleep(Duration::from_millis(80));
            writer.write_all(format!("{tail}\n").as_bytes()).unwrap();
            // Keep the connection open until the client is done.
            let _ = pushed.recv();
        });
        let mut session =
            ElectrumSession::connect_failover_for_deployment(&[url], &MAINNET_PHOTON).unwrap();
        assert!(session
            .watch_script_hash(MAINNET_PHOTON.script_hash_hex)
            .unwrap());
        // Already watched: no second request.
        assert!(session
            .watch_script_hash(MAINNET_PHOTON.script_hash_hex)
            .unwrap());
        assert!(session.watching());
        assert!(!session.take_change().unwrap());

        push.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut changed = false;
        while !changed && std::time::Instant::now() < deadline {
            changed = session.take_change().unwrap();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(changed, "the pushed notice was not reported");
        assert!(!session.take_change().unwrap());
        drop(push);
        server.join().unwrap();
    }

    // What: a node's getmempoolinfo without mempoolminfee (Knuth 1.7.0) gives
    // the node's relayfee as the minimum; one that has the field keeps it.
    // Look here if: mining through a node stops at the fee check.
    #[test]
    fn a_node_without_a_mempool_minimum_gives_its_relay_fee() {
        let (node, server) = scripted_node(vec![
            (
                "getmempoolinfo",
                Ok(json!({"size": 0, "bytes": 0, "total_fee": 0})),
            ),
            ("getnetworkinfo", Ok(json!({"relayfee": 0.00001}))),
        ]);
        let info = node_rpc(&node, "mempool.get_info", &json!([])).unwrap();
        assert_eq!(info["mempoolminfee"], json!(0.00001));
        assert_eq!(info["size"], json!(0));
        server.join().unwrap();
    }

    #[test]
    fn a_node_answers_the_miners_fulcrum_calls() {
        let (node, server) = scripted_node(vec![
            ("getmempoolinfo", Ok(json!({"mempoolminfee": 0.00001}))),
            ("getnetworkinfo", Ok(json!({"relayfee": 0.00001}))),
            ("sendrawtransaction", Ok(json!("ab".repeat(32)))),
            (
                "getnetworkinfo",
                Ok(json!({"subversion": "/Bitcoin Cash Node:29.1.0(EB32.0)/"})),
            ),
            ("getblockcount", Ok(json!(100))),
        ]);
        assert_eq!(
            node_rpc(&node, "mempool.get_info", &json!([])).unwrap()["mempoolminfee"],
            json!(0.00001)
        );
        assert_eq!(
            node_rpc(&node, "blockchain.relayfee", &json!([])).unwrap(),
            json!(0.00001)
        );
        assert_eq!(
            node_rpc(&node, "blockchain.transaction.broadcast", &json!(["00"])).unwrap(),
            json!("ab".repeat(32))
        );
        assert_eq!(
            node_rpc(&node, "server.version", &json!([])).unwrap()[1],
            json!("node")
        );
        assert_eq!(
            node_rpc(&node, "server.ping", &json!([])).unwrap(),
            Value::Null
        );
        assert!(node_rpc(&node, "blockchain.scripthash.listunspent", &json!([])).is_err());
        server.join().unwrap();
    }

    #[test]
    fn a_node_without_a_transaction_index_finds_recent_and_unspent_transactions() {
        let txid = "cd".repeat(32);
        let missing = "No such mempool or blockchain transaction. Use gettransaction for wallet transactions.";
        let not_in_block = "No such transaction found in the provided block.";
        // In the mempool.
        let (node, server) = scripted_node(vec![("getrawtransaction", Ok(json!("aa")))]);
        assert_eq!(
            node_raw_transaction(&node, &txid).unwrap().as_deref(),
            Some("aa")
        );
        server.join().unwrap();
        // Confirmed, with an unspent output that tells its block.
        let (node, server) = scripted_node(vec![
            ("getrawtransaction", Err(missing)),
            ("getblockcount", Ok(json!(100))),
            ("gettxout", Ok(json!({"confirmations": 3}))),
            ("getblockhash", Ok(json!("98"))),
            ("getrawtransaction", Ok(json!("bb"))),
        ]);
        assert_eq!(
            node_raw_transaction(&node, &txid).unwrap().as_deref(),
            Some("bb")
        );
        server.join().unwrap();
        // Its outputs spent, but in one of the last blocks.
        let mut calls = vec![
            ("getrawtransaction", Err(missing)),
            ("getblockcount", Ok(json!(100))),
        ];
        calls.extend(std::iter::repeat_n(("gettxout", Ok(Value::Null)), 4));
        calls.extend([
            ("getblockhash", Ok(json!("100"))),
            ("getrawtransaction", Err(not_in_block)),
            ("getblockhash", Ok(json!("99"))),
            ("getrawtransaction", Ok(json!("cc"))),
        ]);
        let (node, server) = scripted_node(calls);
        assert_eq!(
            node_raw_transaction(&node, &txid).unwrap().as_deref(),
            Some("cc")
        );
        server.join().unwrap();
        // A node that fails is an error, not "unknown".
        let (node, server) = scripted_node(vec![(
            "getrawtransaction",
            Err("Work queue depth exceeded"),
        )]);
        assert!(node_raw_transaction(&node, &txid).is_err());
        server.join().unwrap();
        // bchd JSON-RPC without txindex after a mempool miss continues to
        // confirmed lookup instead of aborting.
        let bchd_no_txindex =
            "The transaction index must be enabled to query the blockchain (specify --txindex)";
        let (node, server) = scripted_node(vec![
            ("getrawtransaction", Err(bchd_no_txindex)),
            ("getblockcount", Ok(json!(100))),
            ("gettxout", Ok(json!({"confirmations": 2}))),
            ("getblockhash", Ok(json!("99"))),
            ("getrawtransaction", Ok(json!("dd"))),
        ]);
        assert_eq!(
            node_raw_transaction(&node, &txid).unwrap().as_deref(),
            Some("dd")
        );
        server.join().unwrap();
        // Typed Knuth does not offer gettxout: skip the output probe and
        // recover from recent blocks, while still propagating real probe errors.
        let not_offered = "gettxout is not offered over Knuth gRPC: it needs the node's JSON-RPC";
        assert_eq!(
            not_offered,
            crate::node::interface::not_offered("gettxout", "Knuth gRPC")
        );
        let (node, server) = scripted_node(vec![
            ("getrawtransaction", Err(missing)),
            ("getblockcount", Ok(json!(100))),
            ("gettxout", Err(not_offered)),
            ("getblockhash", Ok(json!("100"))),
            ("getrawtransaction", Ok(json!("ee"))),
        ]);
        assert_eq!(
            node_raw_transaction(&node, &txid).unwrap().as_deref(),
            Some("ee")
        );
        server.join().unwrap();
        let (node, server) = scripted_node(vec![
            ("getrawtransaction", Err(missing)),
            ("getblockcount", Ok(json!(100))),
            ("gettxout", Err("connect: connection refused")),
        ]);
        assert!(node_raw_transaction(&node, &txid).is_err());
        server.join().unwrap();
        // Recent-block search depth matches each transport's walk limit,
        // preserving 24 blocks for local `grpc://` bchd while capping typed
        // Knuth at 17 blocks, and a height-walk error stops cleanly with None.
        assert_eq!(
            recent_block_limit("http://127.0.0.1:8332", false),
            NODE_RECENT_BLOCKS
        );
        assert_eq!(
            recent_block_limit("https://127.0.0.1:8334", false),
            NODE_RECENT_BLOCKS
        );
        assert_eq!(
            recent_block_limit("grpcs://127.0.0.1:8335", false),
            NODE_RECENT_BLOCKS
        );
        assert_eq!(
            recent_block_limit("grpc://127.0.0.1:8335", false),
            NODE_RECENT_BLOCKS
        );
        assert_eq!(
            recent_block_limit("grpc://127.0.0.1:8332", true),
            crate::node::interface::KNUTH_MAX_WALK + 1
        );
        assert_eq!(
            recent_block_limit("capnp://127.0.0.1:8332", false),
            crate::node::interface::KNUTH_MAX_WALK + 1
        );
        let (node, server) = scripted_node(vec![
            ("getrawtransaction", Err(missing)),
            ("getblockcount", Ok(json!(100))),
            ("gettxout", Err(not_offered)),
            (
                "getblockhash",
                Err("getblockhash at height 83 needs a query by height, which Knuth gRPC lacks"),
            ),
        ]);
        assert_eq!(node_raw_transaction(&node, &txid).unwrap(), None);
        server.join().unwrap();
    }

    /// Opt-in, with a synced node: `PICKAXE_TEST_NODE_URL=http://USER:PASS@HOST:PORT`
    /// (Chipnet) starts PHOTON from the node alone, by its UTXO-set scan, reads
    /// the job and the baton's transaction back through the miner's session,
    /// and resumes from that baton without a scan.
    #[test]
    #[ignore = "needs a synced Chipnet BCHN in PICKAXE_TEST_NODE_URL"]
    fn real_node_gives_the_photon_job_alone() {
        let Ok(url) = std::env::var("PICKAXE_TEST_NODE_URL") else {
            return;
        };
        let deployment = crate::config::MiningToken::Photon
            .photon_deployment(crate::config::MiningNetwork::Chipnet);
        let started = std::time::Instant::now();
        let mut session =
            ElectrumSession::connect_node_failover(std::slice::from_ref(&url), deployment, None)
                .unwrap();
        let scan = started.elapsed();
        assert!(session.is_node());
        if let Some((login, _)) = url
            .split_once("://")
            .and_then(|(_, rest)| rest.split_once('@'))
        {
            assert!(!session.url.contains(login), "the login is never shown");
        }
        let job = session.fetch_live_job().unwrap();
        assert_eq!(job.baton_txid.len(), 64);
        assert!(session.transaction_known(&job.baton_txid).unwrap());
        let fee = session.rpc("mempool.get_info", json!([])).unwrap();
        assert!(fee.get("mempoolminfee").is_some());
        let started = std::time::Instant::now();
        let mut resumed =
            ElectrumSession::connect_node_failover(&[url], deployment, Some(&job)).unwrap();
        let resume = started.elapsed();
        let again = resumed.fetch_live_job().unwrap();
        assert_eq!(
            (again.baton_txid.as_str(), again.baton_vout),
            (job.baton_txid.as_str(), job.baton_vout)
        );
        println!(
            "node job: height {}, baton {}:{}, reward {}, scan {:?}, resume {:?}",
            job.height, job.baton_txid, job.baton_vout, job.reward_raw, scan, resume
        );
        // The same state as a public Chipnet Fulcrum's, when one answers at
        // the same tip.
        let fulcrum: Vec<String> = crate::protocol::CHIPNET_FULCRUM_WSS_BOOTSTRAP
            .iter()
            .map(|url| url.to_string())
            .collect();
        if let Ok(mut public) =
            ElectrumSession::connect_failover_for_deployment(&fulcrum, deployment)
        {
            let theirs = public.fetch_live_job().unwrap();
            if theirs.tip_hash == job.tip_hash {
                assert_eq!(
                    (
                        theirs.baton_txid.as_str(),
                        theirs.baton_vout,
                        theirs.reward_raw,
                        theirs.target_le_hex.as_str()
                    ),
                    (
                        job.baton_txid.as_str(),
                        job.baton_vout,
                        job.reward_raw,
                        job.target_le_hex.as_str()
                    )
                );
                println!("matches {} at the same tip", public.url);
            } else {
                println!("{} is at another tip; not compared", public.url);
            }
        }
    }
}
