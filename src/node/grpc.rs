//! A node's gRPC, as JSON-RPC
//! What: `grpc://` (plain, Knuth on this computer) and `grpcs://` (TLS,
//! bchd) node URLs. The connection finds which service answers: bchd's
//! `pb.bchrpc` or Knuth's `kth.rpc.v1.NodeService` (TLS tries bchd first,
//! plain tries Knuth first). Each JSON-RPC method Pickaxe uses is answered
//! as `interface::METHODS` says, in BCHN's JSON; a method gRPC does not
//! answer fails with the "not offered" error, which `node::grpc_call` hands
//! to the node's JSON-RPC when the URL names it (`#rpc=`).
//! The messages are written by hand with prost's derive, with only the
//! fields Pickaxe reads (protobuf skips the others), so no protoc is needed.
//! Why: bchd serves gRPC by default; Knuth builds one interface per binary.
//! Look here if: a gRPC node shows the wrong network or height, refuses the
//! login, or a bchd TLS certificate is refused.

use super::interface::{self, not_offered};
use super::knuth::{self, ChainInfo, Reads};
use super::session::{self, Session, Spec, Threads};
use super::wire::{self, bch_json, display_hex, hash_from_display, Header};
use super::{NodeRpcTarget, NODE_RPC_LOGIN_REFUSED};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;
use std::time::Duration;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Status};

/// bchd's gRPC token for any bchd (`grpcauthtoken`), when its bchd.conf is
/// not on this computer.
const GRPC_TOKEN_ENV: &str = "PICKAXE_NODE_GRPC_TOKEN";

/// What a gRPC node is logged in with: Knuth takes the JSON-RPC login
/// (user:password, as HTTP Basic), bchd its own token.
#[derive(Clone, PartialEq)]
pub(super) struct Login {
    basic: Option<String>,
    token: Option<String>,
}

static THREADS: OnceLock<Threads<Login>> = OnceLock::new();

/// Answers `method` over the node's gRPC.
pub(super) fn call(
    target: &NodeRpcTarget,
    method: &str,
    params: Value,
    connect: Duration,
    read: Duration,
    credentials: super::Credentials,
) -> Result<Value, String> {
    let tls = target.scheme.tls();
    if !tls {
        super::plain_only_here(target, "Knuth gRPC")?;
    }
    // Neither service answers it: no connection is needed to say so.
    let offered = interface::METHODS
        .iter()
        .find(|known| known.name == method)
        .is_some_and(|known| known.bchd_grpc.is_some() || known.knuth_grpc.is_some());
    if !offered {
        return Err(not_offered(method, "gRPC"));
    }
    let env_token = std::env::var(GRPC_TOKEN_ENV)
        .ok()
        .filter(|_| super::uses_environment(&target.host, credentials));
    // bchd.conf's gRPC token is loaded only over TLS and strictly pinned to
    // that local bchd's rpc.cert (no system-CA fallback).
    let bchd_token = if env_token.is_none() && tls {
        super::bchd::grpc_token(&target.host, target.port)
            .filter(|(_, pin)| target.pin.is_none_or(|explicit| explicit == *pin))
    } else {
        None
    };
    let required_bchd_pin = bchd_token.as_ref().map(|(_, pin)| *pin);
    let login = Login {
        basic: super::node_rpc_basic_auth(target, credentials)?,
        // The environment's token is for the operator's own node; a
        // discovery probe does not send it to an address it has not
        // authenticated (a local bchd's token still comes from its own
        // bchd.conf, which is loopback only and pinned to rpc.cert).
        token: env_token.or_else(|| bchd_token.map(|(token, _)| token)),
    };
    let spec = Spec {
        host: target.host.clone(),
        port: target.port,
        tls: tls.then(|| target.tls_pins_with_required(required_bchd_pin)),
        connect,
    };
    let key = session_key(target, method, &params);
    session::call::<Grpc>(&THREADS, key, spec, login, method, params, connect + read)
}

/// The connection a call goes over
/// What: one per node, and a second one for starting a scan of the UTXO set.
/// Why: a connection answers one call at a time and a scan takes minutes, so
/// the tip checks of the ASIC server would wait for it and time out.
/// Look here if: calls to a bchd time out while it scans.
fn session_key(target: &NodeRpcTarget, method: &str, params: &Value) -> String {
    let scan = method == "scantxoutset" && param(params, 0) == Some(&json!("start"));
    format!(
        "{}://{}#{}{}",
        target.scheme.name(),
        authority(&target.host, target.port),
        target.pin.map(hex::encode).unwrap_or_default(),
        if scan { " scan" } else { "" }
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Service {
    Bchd,
    Knuth,
}

struct Grpc<T = Channel> {
    client: tonic::client::Grpc<T>,
    service: Service,
    login: Login,
    network_seen: Option<&'static str>,
}

impl Session for Grpc<Channel> {
    type Login = Login;

    async fn open(spec: &Spec, login: &Login) -> Result<Self, String> {
        let channel = channel(spec).await?;
        let mut grpc = Self {
            client: client(channel),
            service: if spec.tls.is_some() {
                Service::Bchd
            } else {
                Service::Knuth
            },
            login: login.clone(),
            network_seen: None,
        };
        // A service the node does not have answers "unimplemented".
        match grpc.probe().await {
            Err(status) if status.code() == Code::Unimplemented => {
                grpc.service = match grpc.service {
                    Service::Bchd => Service::Knuth,
                    Service::Knuth => Service::Bchd,
                };
                grpc.probe().await.map_err(|status| grpc.error(&status))?;
            }
            result => result.map_err(|status| grpc.error(&status))?,
        }
        Ok(grpc)
    }

    async fn call(&mut self, method: &str, params: &Value) -> Result<Value, String> {
        let result = match self.service {
            Service::Knuth => knuth::call(self, method, params).await,
            Service::Bchd => self.bchd(method, params).await,
        };
        let label = self.label();
        result.map_err(|error| interface::unimplemented_is_not_offered(error, method, label))
    }
}

/// A gRPC client that reads replies up to `session::MAX_REPLY_BYTES`.
fn client<T>(service: T) -> tonic::client::Grpc<T> {
    tonic::client::Grpc::new(service).max_decoding_message_size(session::MAX_REPLY_BYTES)
}

/// `host:port` as a URI authority: an IPv6 host gets the brackets the URI
/// parser needs (`http://[::1]:8332`); the connector and TLS keep the bare
/// address.
fn authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// A TCP connection to the node, in TLS when the spec has its pins; one
/// connector for both, so plain and TLS connect the same way.
async fn channel(spec: &Spec) -> Result<Channel, String> {
    use hyper_util::rt::TokioIo;
    use tokio::io::{AsyncRead, AsyncWrite};
    trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
    impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

    let config = match &spec.tls {
        Some((pins, only_pins)) => Some(crate::tls::node_client_config(
            pins.clone(),
            *only_pins,
            true,
        )?),
        None => None,
    };
    let host = spec.host.clone();
    let port = spec.port;
    let connector = tower::service_fn(move |_: http::Uri| {
        let host = host.clone();
        let config = config.clone();
        async move {
            let address = host.trim_start_matches('[').trim_end_matches(']');
            let tcp = tokio::net::TcpStream::connect((address, port)).await?;
            tcp.set_nodelay(true)?;
            let stream: Box<dyn Stream> = match config {
                None => Box::new(tcp),
                Some(config) => {
                    let name = rustls::pki_types::ServerName::try_from(address.to_owned())
                        .map_err(|_| {
                            std::io::Error::other(format!("{host} is not a server name"))
                        })?;
                    Box::new(
                        tokio_rustls::TlsConnector::from(config)
                            .connect(name, tcp)
                            .await?,
                    )
                }
            };
            Ok::<_, std::io::Error>(TokioIo::new(stream))
        }
    });
    let endpoint = Endpoint::from_shared(format!("http://{}", authority(&spec.host, spec.port)))
        .map_err(|error| format!("{}: {}", spec.host, sources(&error)))?
        .connect_timeout(spec.connect);
    tokio::time::timeout(spec.connect, endpoint.connect_with_connector(connector))
        .await
        .map_err(|_| format!("{}:{}: no connection in time", spec.host, spec.port))?
        .map_err(|error| format!("{}:{}: {}", spec.host, spec.port, sources(&error)))
}

/// An error and its causes, as one line (tonic's own text is only
/// "transport error").
fn sources(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        // Some errors already show their cause.
        let next_text = next.to_string();
        if !text.contains(&next_text) {
            text.push_str(": ");
            text.push_str(&next_text);
        }
        cause = next.source();
    }
    text
}

/// Whether bchd rejected `GetBlockchainInfo` because its network switch lacks
/// Chipnet (bchd v0.22.2 `bchrpc/server.go:388-405`).
fn is_bchd_unknown_network(status: &Status) -> bool {
    status.code() == Code::Internal
        && status
            .message()
            .to_ascii_lowercase()
            .contains("unknown network parameters")
}

/// Whether bchd rejected `GetRawTransaction` specifically because `--txindex`
/// is disabled (`bchrpc/server.go:793-794`), as opposed to a transport failure.
fn is_bchd_txindex_required(status: &Status) -> bool {
    status.code() == Code::Unavailable
        && status
            .message()
            .to_ascii_lowercase()
            .contains("txindex required")
}

impl<T> Grpc<T>
where
    T: tonic::client::GrpcService<tonic::body::Body, ResponseBody = tonic::body::Body>,
    T::Error: std::error::Error + Send + Sync + 'static,
{
    fn label(&self) -> &'static str {
        match self.service {
            Service::Bchd => "bchd gRPC",
            Service::Knuth => "Knuth gRPC",
        }
    }

    /// One call; `path` is the method's full gRPC path.
    async fn unary<Q, A>(&mut self, path: &'static str, message: Q) -> Result<A, Status>
    where
        Q: prost::Message + Send + Sync + 'static,
        A: prost::Message + Default + Send + Sync + 'static,
    {
        self.client
            .ready()
            .await
            .map_err(|error| Status::unavailable(sources(&error)))?;
        let mut request = tonic::Request::new(message);
        let header = match self.service {
            // Knuth checks the JSON-RPC login, as HTTP Basic.
            Service::Knuth => self.login.basic.as_ref().map(|basic| {
                (
                    "authorization",
                    format!("Basic {}", super::simple_b64(basic.as_bytes())),
                )
            }),
            // bchd's `grpcauthtoken`, when it has one.
            Service::Bchd => self
                .login
                .token
                .as_ref()
                .map(|token| ("authenticationtoken", token.clone())),
        };
        if let Some((name, value)) = header {
            let value = value.parse().map_err(|_| {
                Status::invalid_argument("the login has characters gRPC cannot send")
            })?;
            request.metadata_mut().insert(name, value);
        }
        let codec = tonic_prost::ProstCodec::<Q, A>::default();
        let path = http::uri::PathAndQuery::from_static(path);
        Ok(self.client.unary(request, path, codec).await?.into_inner())
    }

    /// The service's own chain call, to learn which service this is.
    async fn probe(&mut self) -> Result<(), Status> {
        match self.service {
            Service::Bchd => self.bchd_info().await.map(drop),
            Service::Knuth => self
                .unary::<Empty, KnuthChain>("/kth.rpc.v1.NodeService/GetChainInfo", Empty {})
                .await
                .map(drop),
        }
    }

    fn error(&self, status: &Status) -> String {
        status_text(self.label(), status)
    }

    async fn bchd_info(&mut self) -> Result<BchdChain, Status> {
        match self.unary("/pb.bchrpc/GetBlockchainInfo", Empty {}).await {
            Ok(info) => Ok(info),
            // bchd v0.22.2 omits ChipNetParams from GetBlockchainInfo's switch
            // and returns Internal "unknown network parameters". Derive the
            // tip and verify the Chipnet fork block via GetBlockInfo instead.
            Err(status) if is_bchd_unknown_network(&status) => self.bchd_info_from_blocks().await,
            Err(status) => Err(status),
        }
    }

    async fn bchd_info_from_blocks(&mut self) -> Result<BchdChain, Status> {
        let genesis = self
            .unary::<_, BlockInfoReply>(
                "/pb.bchrpc/GetBlockInfo",
                BlockQuery {
                    which: Some(HashOrHeight::Height(0)),
                },
            )
            .await?
            .info
            .ok_or_else(|| Status::internal("bchd sent no genesis block"))?;
        if genesis.confirmations < 1 {
            return Err(Status::internal("bchd sent bad genesis confirmations"));
        }
        let best_height = genesis.confirmations - 1;
        let mut tip = if best_height == 0 {
            genesis.clone()
        } else {
            self.unary::<_, BlockInfoReply>(
                "/pb.bchrpc/GetBlockInfo",
                BlockQuery {
                    which: Some(HashOrHeight::Height(best_height)),
                },
            )
            .await?
            .info
            .ok_or_else(|| Status::internal("bchd sent no tip block"))?
        };
        // If a new block arrived between the genesis and tip reads, follow
        // confirmations once so we report the current tip.
        if tip.confirmations > 1 {
            let next_height = tip.height.saturating_add(tip.confirmations - 1);
            if let Ok(reply) = self
                .unary::<_, BlockInfoReply>(
                    "/pb.bchrpc/GetBlockInfo",
                    BlockQuery {
                        which: Some(HashOrHeight::Height(next_height)),
                    },
                )
                .await
            {
                if let Some(newer) = reply.info {
                    tip = newer;
                }
            }
        }
        let (fork_height, fork_hash_hex) = crate::config::MiningNetwork::Chipnet.fork_block();
        let fork_height = i32::try_from(fork_height).unwrap_or(i32::MAX);
        let bitcoin_net = if self.network_seen == Some("chip") {
            5
        } else if tip.height >= fork_height {
            let fork_hash = hash_from_display(fork_hash_hex).map_err(Status::internal)?;
            match self
                .unary::<_, BlockInfoReply>(
                    "/pb.bchrpc/GetBlockInfo",
                    BlockQuery {
                        which: Some(HashOrHeight::Hash(fork_hash.to_vec())),
                    },
                )
                .await
            {
                Ok(reply)
                    if reply
                        .info
                        .as_ref()
                        .is_some_and(|info| info.height == fork_height) =>
                {
                    self.network_seen = Some("chip");
                    5
                }
                Ok(_) => -1,
                Err(status) if status.code() == Code::NotFound => -1,
                Err(status) => return Err(status),
            }
        } else {
            let chipnet_genesis =
                hash_from_display(crate::config::MiningNetwork::Chipnet.genesis_block())
                    .map_err(Status::internal)?;
            if genesis.hash.as_slice() == chipnet_genesis.as_slice() {
                5
            } else {
                -1
            }
        };
        Ok(BchdChain {
            best_height: tip.height,
            best_block_hash: tip.hash,
            bitcoin_net,
            difficulty: tip.difficulty,
            median_time: tip.median_time,
        })
    }

    /// bchd's BlockInfo by hash or height; `None` when bchd has no such
    /// block.
    async fn bchd_block_info(&mut self, query: HashOrHeight) -> Result<Option<BlockInfo>, String> {
        let query = BlockQuery { which: Some(query) };
        match self
            .unary::<_, BlockInfoReply>("/pb.bchrpc/GetBlockInfo", query)
            .await
        {
            Ok(reply) => reply
                .info
                .map(Some)
                .ok_or_else(|| "bchd sent no block".into()),
            Err(status) if status.code() == Code::NotFound => Ok(None),
            Err(status) => Err(self.error(&status)),
        }
    }

    async fn bchd_raw_block(&mut self, hash: [u8; 32]) -> Result<Option<Vec<u8>>, String> {
        let query = BlockQuery {
            which: Some(HashOrHeight::Hash(hash.to_vec())),
        };
        match self
            .unary::<_, RawBlock>("/pb.bchrpc/GetRawBlock", query)
            .await
        {
            Ok(reply) => Ok(Some(reply.block)),
            Err(status) if status.code() == Code::NotFound => Ok(None),
            Err(status) => Err(self.error(&status)),
        }
    }

    async fn bchd(&mut self, method: &str, params: &Value) -> Result<Value, String> {
        match method {
            "getblockchaininfo" => {
                let info = self
                    .bchd_info()
                    .await
                    .map_err(|status| self.error(&status))?;
                Ok(bchd_chain_json(&info, unix_now()))
            }
            "getblockcount" => {
                let info = self
                    .bchd_info()
                    .await
                    .map_err(|status| self.error(&status))?;
                Ok(json!(info.best_height.max(0)))
            }
            "getbestblockhash" => {
                let info = self
                    .bchd_info()
                    .await
                    .map_err(|status| self.error(&status))?;
                Ok(json!(display_hex(&hash32(&info.best_block_hash)?)))
            }
            "getblockhash" => {
                let height = param(params, 0)
                    .and_then(Value::as_u64)
                    .and_then(|height| i32::try_from(height).ok())
                    .ok_or("getblockhash needs a height")?;
                let info = self
                    .bchd_block_info(HashOrHeight::Height(height))
                    .await?
                    .ok_or("Block height out of range")?;
                Ok(json!(display_hex(&hash32(&info.hash)?)))
            }
            "getblockheader" => {
                let hash = hash_param(params, 0)?;
                let info = self
                    .bchd_block_info(HashOrHeight::Hash(hash.to_vec()))
                    .await?
                    .ok_or("Block not found")?;
                let header = info.header()?;
                if header.hash() != hash {
                    return Err("bchd sent another block's header".into());
                }
                if !verbose(params, 1, true) {
                    return Ok(json!(hex::encode(header.0)));
                }
                let mut shown = header.json(
                    u64::try_from(info.height).unwrap_or(0),
                    Some(i64::from(info.confirmations)),
                );
                shown["mediantime"] = json!(info.median_time);
                shown["difficulty"] = json!(info.difficulty);
                if let Ok(next) = hash32(&info.next_block_hash) {
                    shown["nextblockhash"] = json!(display_hex(&next));
                }
                Ok(shown)
            }
            "getblock" => {
                let hash = hash_param(params, 0)?;
                let raw = self.bchd_raw_block(hash).await?.ok_or("Block not found")?;
                let level = match param(params, 1) {
                    Some(Value::Bool(verbose)) => u64::from(*verbose),
                    Some(value) => value.as_u64().unwrap_or(1),
                    None => 1,
                };
                if level == 0 {
                    return wire::block_json(&raw, 0, 0, None);
                }
                let info = self
                    .bchd_block_info(HashOrHeight::Hash(hash.to_vec()))
                    .await?
                    .ok_or("Block not found")?;
                wire::block_json(
                    &raw,
                    level,
                    u64::try_from(info.height).unwrap_or(0),
                    Some(i64::from(info.confirmations)),
                )
            }
            "getrawtransaction" => {
                let txid = hash_param(params, 0)?;
                let mut unindexed = false;
                let found = match self
                    .unary::<_, RawTransaction>(
                        "/pb.bchrpc/GetRawTransaction",
                        HashOnly {
                            hash: txid.to_vec(),
                        },
                    )
                    .await
                {
                    Ok(reply) => Some(reply.transaction),
                    Err(status) if status.code() == Code::NotFound => None,
                    // bchd without a txindex says so instead of searching its
                    // mempool (bchrpc `GetRawTransaction`, bchd v0.22.2), so
                    // this is a call the node cannot answer here, not a miss:
                    // a block the caller names is searched below, and the rest
                    // goes to the node's JSON-RPC when the URL names its port
                    // (that one checks its mempool first).
                    Err(status) if is_bchd_txindex_required(&status) => {
                        unindexed = true;
                        None
                    }
                    Err(status) => return Err(self.error(&status)),
                };
                // Without bchd's txindex only the mempool is searched: a
                // block the caller names is searched too.
                let raw = match (found, param(params, 2).and_then(Value::as_str)) {
                    (Some(raw), _) => raw,
                    (None, Some(block)) => {
                        let raw = self
                            .bchd_raw_block(hash_from_display(block)?)
                            .await?
                            .ok_or("Block not found")?;
                        wire::transaction_in_block(&raw, &txid)?
                            .ok_or("No such transaction found in the provided block")?
                    }
                    // Not a miss: the transaction may be in the mempool or
                    // the chain, which only the node's JSON-RPC can find
                    // without an index.
                    (None, None) if unindexed => {
                        return Err(interface::not_offered(
                            "getrawtransaction",
                            "bchd gRPC without txindex",
                        ));
                    }
                    (None, None) => return Err("No such mempool or blockchain transaction".into()),
                };
                if !verbose(params, 1, false) {
                    return Ok(json!(hex::encode(&raw)));
                }
                Ok(wire::decode_transaction(&raw)?.json(Some(&raw)))
            }
            "gettxout" => {
                let txid = hash_param(params, 0)?;
                let index = param(params, 1)
                    .and_then(Value::as_u64)
                    .and_then(|index| u32::try_from(index).ok())
                    .ok_or("gettxout needs an output number")?;
                let include_mempool = verbose(params, 2, true);
                // Bracket the UTXO lookup with tip reads so `bestblock` and
                // the output belong to the same chain snapshot; retry if a new
                // block lands mid-read.
                for _ in 0..3 {
                    let before = self
                        .bchd_info()
                        .await
                        .map_err(|status| self.error(&status))?;
                    let request = OutputQuery {
                        hash: txid.to_vec(),
                        index,
                        include_mempool,
                    };
                    let output = match self
                        .unary::<_, UnspentOutput>("/pb.bchrpc/GetUnspentOutput", request)
                        .await
                    {
                        Ok(output) => Some(output),
                        // Spent or never there: BCHN's null.
                        Err(status) if status.code() == Code::NotFound => None,
                        Err(status) => return Err(self.error(&status)),
                    };
                    let after = self
                        .bchd_info()
                        .await
                        .map_err(|status| self.error(&status))?;
                    if before.best_height == after.best_height
                        && before.best_block_hash == after.best_block_hash
                    {
                        return match output {
                            Some(output) => bchd_output_json(&output, &after),
                            None => Ok(Value::Null),
                        };
                    }
                }
                Err("bchd chain tip changed during gettxout".into())
            }
            "getrawmempool" => {
                let verbose = verbose(params, 0, false);
                let mempool = self
                    .unary::<_, Mempool>(
                        "/pb.bchrpc/GetMempool",
                        MempoolQuery {
                            full_transactions: verbose,
                        },
                    )
                    .await
                    .map_err(|status| self.error(&status))?;
                bchd_mempool_json(&mempool, verbose)
            }
            "sendrawtransaction" => {
                let raw = param(params, 0)
                    .and_then(Value::as_str)
                    .ok_or("sendrawtransaction needs the transaction's hex")?;
                let raw = hex::decode(raw).map_err(|_| "TX decode failed")?;
                let reply = self
                    .unary::<_, HashOnly>(
                        "/pb.bchrpc/SubmitTransaction",
                        Submit {
                            transaction: raw,
                            // SLP is not a BCH rule: bchd checks it only
                            // when asked to.
                            skip_slp_validity_check: true,
                        },
                    )
                    .await
                    .map_err(|status| self.error(&status))?;
                Ok(json!(display_hex(&hash32(&reply.hash)?)))
            }
            "scantxoutset" => {
                let action = param(params, 0)
                    .and_then(Value::as_str)
                    .ok_or("scantxoutset needs an action")?;
                let query = bchd_scan_query(action, params)?;
                let reply = self
                    .unary::<_, ScanTxOutSetReply>("/pb.bchrpc/ScanTxOutSet", query)
                    .await
                    .map_err(|status| self.error(&status))?;
                if let Some(result) = &reply.start {
                    return bchd_scan_result_json(result);
                }
                if let Some(status) = &reply.status {
                    return Ok(if status.running {
                        json!({"progress": status.progress})
                    } else {
                        Value::Null
                    });
                }
                if let Some(aborted) = &reply.aborted {
                    return Ok(json!(aborted.was_running));
                }
                Err("bchd sent no scantxoutset result".into())
            }
            _ => Err(not_offered(method, self.label())),
        }
    }
}

impl<T> Reads for Grpc<T>
where
    T: tonic::client::GrpcService<tonic::body::Body, ResponseBody = tonic::body::Body>,
    T::Error: std::error::Error + Send + Sync + 'static,
{
    fn label(&self) -> &'static str {
        "Knuth gRPC"
    }

    fn network_seen(&mut self) -> &mut Option<&'static str> {
        &mut self.network_seen
    }

    async fn chain_info(&mut self) -> Result<ChainInfo, String> {
        let chain = self
            .unary::<Empty, KnuthChain>("/kth.rpc.v1.NodeService/GetChainInfo", Empty {})
            .await
            .map_err(|status| self.error(&status))?;
        Ok(ChainInfo {
            chain: match chain.network {
                1 => Some("main"),
                2 => Some("test"),
                3 => Some("test4"),
                4 => Some("regtest"),
                5 => Some("scale"),
                6 => Some("chip"),
                _ => None,
            },
            blocks: chain.block_height,
            best: hash32(&chain.best_block_hash)?,
            headers: chain.header_height,
        })
    }

    async fn block(&mut self, hash: [u8; 32]) -> Result<Option<(Vec<u8>, u64)>, String> {
        match self
            .unary::<_, KnuthBlock>(
                "/kth.rpc.v1.NodeService/GetBlock",
                HashOnly {
                    hash: hash.to_vec(),
                },
            )
            .await
        {
            Ok(block) => Ok(Some((block.raw_block, block.height))),
            Err(status) if status.code() == Code::NotFound => Ok(None),
            Err(status) => Err(self.error(&status)),
        }
    }

    async fn transaction(&mut self, hash: [u8; 32]) -> Result<Option<Vec<u8>>, String> {
        match self
            .unary::<_, KnuthTransaction>(
                "/kth.rpc.v1.NodeService/GetTransaction",
                HashOnly {
                    hash: hash.to_vec(),
                },
            )
            .await
        {
            Ok(transaction) => Ok(Some(transaction.raw_transaction)),
            Err(status) if status.code() == Code::NotFound => Ok(None),
            Err(status) => Err(self.error(&status)),
        }
    }
}

/// A gRPC status as Pickaxe's error text.
fn status_text(label: &str, status: &Status) -> String {
    match status.code() {
        // The exact text, which the setup and the ASIC server look for
        // (bchd's token: its bchd.conf here, or GRPC_TOKEN_ENV).
        Code::Unauthenticated | Code::PermissionDenied => NODE_RPC_LOGIN_REFUSED.into(),
        // A node older than this Pickaxe (`interface::UNIMPLEMENTED`).
        Code::Unimplemented => format!("{label}: {}", interface::UNIMPLEMENTED),
        _ => format!("{label}: {}", status.message()),
    }
}

fn param(params: &Value, at: usize) -> Option<&Value> {
    params.as_array().and_then(|params| params.get(at))
}

fn hash_param(params: &Value, at: usize) -> Result<[u8; 32], String> {
    param(params, at)
        .and_then(Value::as_str)
        .ok_or_else(|| "a hash is missing".to_string())
        .and_then(hash_from_display)
}

/// A yes-or-no given as a boolean or a number.
fn verbose(params: &Value, at: usize, default: bool) -> bool {
    match param(params, at) {
        Some(Value::Bool(verbose)) => *verbose,
        Some(value) => value.as_u64().map_or(default, |level| level != 0),
        None => default,
    }
}

fn hash32(bytes: &[u8]) -> Result<[u8; 32], String> {
    bytes
        .try_into()
        .map_err(|_| "the node sent a hash that is not 32 bytes".to_string())
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// A tip older than this is still syncing: bchd's gRPC has no header count.
const BCHD_STALE_TIP_SECONDS: i64 = 24 * 60 * 60;

/// bchd's chain as BCHN's getblockchaininfo. bchd's gRPC has no header
/// count: headers are the blocks, and the node is syncing while its tip's
/// median time is over a day old.
fn bchd_chain_json(info: &BchdChain, now: i64) -> Value {
    let chain = match info.bitcoin_net {
        0 => "main",
        1 => "regtest",
        2 => "test",
        3 => "simnet",
        4 => "test4",
        5 => "chip",
        _ => "",
    };
    let blocks = info.best_height.max(0);
    let syncing = info.median_time + BCHD_STALE_TIP_SECONDS < now;
    json!({
        "chain": chain,
        "blocks": blocks,
        "headers": blocks,
        "bestblockhash": hash32(&info.best_block_hash).map(|hash| display_hex(&hash)).unwrap_or_default(),
        "difficulty": info.difficulty,
        "mediantime": info.median_time,
        "initialblockdownload": syncing,
        "verificationprogress": if syncing { 0.0 } else { 1.0 },
        "client": "bchd",
    })
}

/// The scantxoutset request of bchd: the action and, for start, the scan objects.
fn bchd_scan_query(action: &str, params: &Value) -> Result<ScanTxOutSetQuery, String> {
    let mut scan_objects = Vec::new();
    if action == "start" {
        let objects = param(params, 1)
            .and_then(Value::as_array)
            .ok_or("scantxoutset needs scan objects")?;
        for object in objects {
            match object {
                Value::String(desc) => scan_objects.push(ScanTxOutSetScanObject {
                    desc: desc.clone(),
                    range: None,
                }),
                Value::Object(map) => {
                    let desc = map
                        .get("desc")
                        .and_then(Value::as_str)
                        .ok_or("scantxoutset scan object needs a descriptor")?
                        .to_owned();
                    let range = match map.get("range") {
                        None | Some(Value::Null) => None,
                        Some(value) => Some(
                            value
                                .as_i64()
                                .and_then(|range| i32::try_from(range).ok())
                                .ok_or("scantxoutset scan object has a bad range")?,
                        ),
                    };
                    scan_objects.push(ScanTxOutSetScanObject { desc, range });
                }
                _ => {
                    return Err("scantxoutset scan object must be a descriptor or an object".into())
                }
            }
        }
    }
    Ok(ScanTxOutSetQuery {
        action: action.to_owned(),
        scan_objects,
    })
}

/// The scantxoutset start result of bchd as the JSON of BCHN.
fn bchd_scan_result_json(result: &ScanTxOutSetResult) -> Result<Value, String> {
    let mut unspents = Vec::with_capacity(result.unspents.len());
    for unspent in &result.unspents {
        let value =
            u64::try_from(unspent.value).map_err(|_| "bchd sent a negative scan output value")?;
        let mut shown = json!({
            "txid": display_hex(&hash32(&unspent.txid)?),
            "vout": unspent.vout,
            "scriptPubKey": hex::encode(&unspent.pubkey_script),
            "amount": bch_json(value),
            "height": unspent.block_height,
        });
        if let Some(token) = &unspent.cash_token {
            if !token.category_id.is_empty() {
                let bitfield = *token
                    .bitfield
                    .first()
                    .ok_or("bchd sent a token without its bitfield")?;
                let token = wire::Token::from_parts(
                    &token.category_id,
                    bitfield,
                    &token.commitment,
                    token.amount,
                )?;
                shown["tokenData"] = token.json();
            }
        }
        unspents.push(shown);
    }
    let total =
        u64::try_from(result.total_amount).map_err(|_| "bchd sent a negative scan total amount")?;
    let mut shown = json!({
        "success": result.success,
        "searched_items": result.searched_items,
        "unspents": unspents,
        "total_amount": bch_json(total),
    });
    if !result.token_total_amounts.is_empty() {
        let mut totals = Map::new();
        for total in &result.token_total_amounts {
            totals.insert(
                display_hex(&hash32(&total.category_id)?),
                json!(total.amount.to_string()),
            );
        }
        shown["token_total_amounts"] = Value::Object(totals);
    }
    Ok(shown)
}

/// bchd's unspent output as BCHN's gettxout.
fn bchd_output_json(output: &UnspentOutput, info: &BchdChain) -> Result<Value, String> {
    // bchd's height for an output still in the mempool.
    const UNMINED_HEIGHT: i32 = 0x7fff_ffff;
    let best = info.best_height.max(0);
    let confirmations = if output.block_height == UNMINED_HEIGHT || output.block_height < 0 {
        0
    } else {
        (best - output.block_height + 1).max(0)
    };
    let value = u64::try_from(output.value).map_err(|_| "bchd sent a negative value")?;
    let mut shown = json!({
        "bestblock": hash32(&info.best_block_hash).map(|hash| display_hex(&hash)).unwrap_or_default(),
        "confirmations": confirmations,
        "value": bch_json(value),
        "scriptPubKey": {"hex": hex::encode(&output.pubkey_script)},
        "coinbase": output.is_coinbase,
    });
    if let Some(token) = &output.cash_token {
        if !token.category_id.is_empty() {
            let bitfield = *token
                .bitfield
                .first()
                .ok_or("bchd sent a token without its bitfield")?;
            let token = wire::Token::from_parts(
                &token.category_id,
                bitfield,
                &token.commitment,
                token.amount,
            )?;
            shown["tokenData"] = token.json();
        }
    }
    Ok(shown)
}

/// bchd's mempool as BCHN's getrawmempool: txids, or (verbose) each
/// transaction's size, links to the others, and arrival time when bchd
/// supplies one (bchd v0.22.2 leaves `timestamp` unset at 0 for mempool
/// entries, so `"time"` is omitted rather than presenting epoch 0 as an
/// arrival time).
fn bchd_mempool_json(mempool: &Mempool, verbose: bool) -> Result<Value, String> {
    if !verbose {
        return mempool
            .transaction_data
            .iter()
            .map(|entry| match &entry.which {
                Some(MempoolEntry::Hash(hash)) => Ok(json!(display_hex(&hash32(hash)?))),
                _ => Err("bchd sent a mempool entry without its txid".to_string()),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array);
    }
    let transactions = mempool
        .transaction_data
        .iter()
        .map(|entry| match &entry.which {
            Some(MempoolEntry::Transaction(transaction)) => Ok(transaction),
            _ => Err("bchd sent a mempool entry without its transaction".to_string()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut entries = Map::new();
    for transaction in &transactions {
        let txid = display_hex(&hash32(&transaction.hash)?);
        let mut entry = json!({
            "size": transaction.size,
            "depends": [],
            "spentby": [],
        });
        if transaction.timestamp > 0 {
            entry["time"] = json!(transaction.timestamp);
        }
        entries.insert(txid, entry);
    }
    for transaction in &transactions {
        let txid = display_hex(&hash32(&transaction.hash)?);
        for input in &transaction.inputs {
            let Some(outpoint) = &input.outpoint else {
                continue;
            };
            let parent = display_hex(&hash32(&outpoint.hash)?);
            if parent == txid || !entries.contains_key(&parent) {
                continue;
            }
            push_unique(&mut entries[&txid]["depends"], &parent);
            push_unique(&mut entries[&parent]["spentby"], &txid);
        }
    }
    Ok(Value::Object(entries))
}

fn push_unique(list: &mut Value, txid: &str) {
    if let Some(list) = list.as_array_mut() {
        if !list.iter().any(|known| known == txid) {
            list.push(json!(txid));
        }
    }
}

impl BlockInfo {
    /// The 80-byte header bchd's fields make.
    fn header(&self) -> Result<Header, String> {
        let mut bytes = Vec::with_capacity(80);
        bytes.extend_from_slice(&self.version.to_le_bytes());
        bytes.extend_from_slice(&hash32(&self.previous_block)?);
        bytes.extend_from_slice(&hash32(&self.merkle_root)?);
        let time = u32::try_from(self.timestamp).map_err(|_| "bchd sent a bad block time")?;
        bytes.extend_from_slice(&time.to_le_bytes());
        bytes.extend_from_slice(&self.bits.to_le_bytes());
        bytes.extend_from_slice(&self.nonce.to_le_bytes());
        Header::from_bytes(&bytes)
    }
}

// The messages, with only the fields Pickaxe reads (bchd: bchrpc.proto;
// Knuth: kth/rpc/v1/node.proto). Hashes are in wire order in both.

#[derive(Clone, PartialEq, prost::Message)]
struct Empty {}

#[derive(Clone, PartialEq, prost::Message)]
struct HashOnly {
    #[prost(bytes = "vec", tag = "1")]
    hash: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct KnuthChain {
    #[prost(int32, tag = "1")]
    network: i32,
    #[prost(uint64, tag = "2")]
    block_height: u64,
    #[prost(bytes = "vec", tag = "3")]
    best_block_hash: Vec<u8>,
    #[prost(uint64, tag = "4")]
    header_height: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct KnuthBlock {
    #[prost(bytes = "vec", tag = "1")]
    raw_block: Vec<u8>,
    #[prost(uint64, tag = "2")]
    height: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct KnuthTransaction {
    #[prost(bytes = "vec", tag = "1")]
    raw_transaction: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct BchdChain {
    #[prost(int32, tag = "1")]
    bitcoin_net: i32,
    #[prost(int32, tag = "2")]
    best_height: i32,
    #[prost(bytes = "vec", tag = "3")]
    best_block_hash: Vec<u8>,
    #[prost(double, tag = "4")]
    difficulty: f64,
    #[prost(int64, tag = "5")]
    median_time: i64,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum HashOrHeight {
    #[prost(bytes = "vec", tag = "1")]
    Hash(Vec<u8>),
    #[prost(int32, tag = "2")]
    Height(i32),
}

/// GetBlockInfoRequest and GetRawBlockRequest.
#[derive(Clone, PartialEq, prost::Message)]
struct BlockQuery {
    #[prost(oneof = "HashOrHeight", tags = "1, 2")]
    which: Option<HashOrHeight>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct BlockInfoReply {
    #[prost(message, optional, tag = "1")]
    info: Option<BlockInfo>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct BlockInfo {
    #[prost(bytes = "vec", tag = "1")]
    hash: Vec<u8>,
    #[prost(int32, tag = "2")]
    height: i32,
    #[prost(int32, tag = "3")]
    version: i32,
    #[prost(bytes = "vec", tag = "4")]
    previous_block: Vec<u8>,
    #[prost(bytes = "vec", tag = "5")]
    merkle_root: Vec<u8>,
    #[prost(int64, tag = "6")]
    timestamp: i64,
    #[prost(uint32, tag = "7")]
    bits: u32,
    #[prost(uint32, tag = "8")]
    nonce: u32,
    #[prost(int32, tag = "9")]
    confirmations: i32,
    #[prost(double, tag = "10")]
    difficulty: f64,
    #[prost(bytes = "vec", tag = "11")]
    next_block_hash: Vec<u8>,
    #[prost(int64, tag = "13")]
    median_time: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct RawBlock {
    #[prost(bytes = "vec", tag = "1")]
    block: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct RawTransaction {
    #[prost(bytes = "vec", tag = "1")]
    transaction: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct OutputQuery {
    #[prost(bytes = "vec", tag = "1")]
    hash: Vec<u8>,
    #[prost(uint32, tag = "2")]
    index: u32,
    #[prost(bool, tag = "3")]
    include_mempool: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
struct UnspentOutput {
    #[prost(bytes = "vec", tag = "2")]
    pubkey_script: Vec<u8>,
    #[prost(int64, tag = "3")]
    value: i64,
    #[prost(bool, tag = "4")]
    is_coinbase: bool,
    #[prost(int32, tag = "5")]
    block_height: i32,
    #[prost(message, optional, tag = "8")]
    cash_token: Option<CashToken>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct CashToken {
    #[prost(bytes = "vec", tag = "1")]
    category_id: Vec<u8>,
    #[prost(uint64, tag = "2")]
    amount: u64,
    #[prost(bytes = "vec", tag = "3")]
    commitment: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    bitfield: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct MempoolQuery {
    #[prost(bool, tag = "1")]
    full_transactions: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Mempool {
    #[prost(message, repeated, tag = "1")]
    transaction_data: Vec<MempoolData>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct MempoolData {
    #[prost(oneof = "MempoolEntry", tags = "1, 2")]
    which: Option<MempoolEntry>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum MempoolEntry {
    #[prost(bytes = "vec", tag = "1")]
    Hash(Vec<u8>),
    #[prost(message, tag = "2")]
    Transaction(MempoolTransaction),
}

#[derive(Clone, PartialEq, prost::Message)]
struct MempoolTransaction {
    #[prost(bytes = "vec", tag = "1")]
    hash: Vec<u8>,
    #[prost(message, repeated, tag = "3")]
    inputs: Vec<MempoolInput>,
    #[prost(int32, tag = "8")]
    size: i32,
    #[prost(int64, tag = "9")]
    timestamp: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct MempoolInput {
    #[prost(message, optional, tag = "2")]
    outpoint: Option<HashIndex>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct HashIndex {
    #[prost(bytes = "vec", tag = "1")]
    hash: Vec<u8>,
    #[prost(uint32, tag = "2")]
    index: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Submit {
    #[prost(bytes = "vec", tag = "1")]
    transaction: Vec<u8>,
    #[prost(bool, tag = "2")]
    skip_slp_validity_check: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ScanTxOutSetQuery {
    #[prost(string, tag = "1")]
    action: String,
    #[prost(message, repeated, tag = "2")]
    scan_objects: Vec<ScanTxOutSetScanObject>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ScanTxOutSetScanObject {
    #[prost(string, tag = "1")]
    desc: String,
    #[prost(int32, optional, tag = "2")]
    range: Option<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ScanTxOutSetReply {
    #[prost(message, optional, tag = "1")]
    start: Option<ScanTxOutSetResult>,
    #[prost(message, optional, tag = "2")]
    status: Option<ScanTxOutSetStatus>,
    #[prost(message, optional, tag = "3")]
    aborted: Option<ScanTxOutSetAbort>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ScanTxOutSetResult {
    #[prost(bool, tag = "1")]
    success: bool,
    #[prost(int64, tag = "2")]
    searched_items: i64,
    #[prost(message, repeated, tag = "3")]
    unspents: Vec<ScanTxOutSetUnspent>,
    #[prost(int64, tag = "4")]
    total_amount: i64,
    #[prost(message, repeated, tag = "5")]
    token_total_amounts: Vec<ScanTxOutSetTokenTotal>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ScanTxOutSetUnspent {
    #[prost(bytes = "vec", tag = "1")]
    txid: Vec<u8>,
    #[prost(uint32, tag = "2")]
    vout: u32,
    #[prost(bytes = "vec", tag = "3")]
    pubkey_script: Vec<u8>,
    #[prost(int64, tag = "4")]
    value: i64,
    #[prost(int32, tag = "5")]
    block_height: i32,
    #[prost(message, optional, tag = "6")]
    cash_token: Option<CashToken>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ScanTxOutSetTokenTotal {
    #[prost(bytes = "vec", tag = "1")]
    category_id: Vec<u8>,
    #[prost(uint64, tag = "2")]
    amount: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ScanTxOutSetStatus {
    #[prost(bool, tag = "1")]
    running: bool,
    #[prost(int32, tag = "2")]
    progress: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ScanTxOutSetAbort {
    #[prost(bool, tag = "1")]
    was_running: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    /// A reply of many short byte strings, so every length is one byte.
    #[derive(Clone, PartialEq, prost::Message)]
    struct Big {
        #[prost(bytes = "vec", repeated, tag = "1")]
        items: Vec<Vec<u8>>,
    }

    /// A gRPC service that answers every call with `Big` of `items` items,
    /// then `grpc-status` 0 in the trailers, as a server sends a reply.
    #[derive(Clone)]
    struct Answers {
        items: usize,
    }

    /// A reply body: one data frame, then the trailers.
    struct Reply {
        frames: std::collections::VecDeque<http_body::Frame<std::collections::VecDeque<u8>>>,
    }

    impl http_body::Body for Reply {
        type Data = std::collections::VecDeque<u8>;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            std::task::Poll::Ready(self.frames.pop_front().map(Ok))
        }
    }

    impl tower::Service<http::Request<tonic::body::Body>> for Answers {
        type Response = http::Response<Reply>;
        type Error = std::convert::Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: http::Request<tonic::body::Body>) -> Self::Future {
            let message = Big {
                items: vec![vec![b'a'; 100]; self.items],
            }
            .encode_to_vec();
            let mut framed = vec![0u8];
            framed.extend((message.len() as u32).to_be_bytes());
            framed.extend(message);
            let mut trailers = http::HeaderMap::new();
            trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
            let reply = Reply {
                frames: [
                    http_body::Frame::data(framed.into()),
                    http_body::Frame::trailers(trailers),
                ]
                .into(),
            };
            std::future::ready(Ok(http::Response::builder()
                .header("content-type", "application/grpc")
                .body(reply)
                .expect("a response")))
        }
    }

    async fn ask(mut client: tonic::client::Grpc<Answers>) -> Result<Big, Status> {
        // `Answers` cannot fail, so neither can waiting for it.
        let Ok(()) = client.ready().await;
        let path = http::uri::PathAndQuery::from_static("/test.Test/Big");
        let codec = tonic_prost::ProstCodec::<(), Big>::default();
        client
            .unary(tonic::Request::new(()), path, codec)
            .await
            .map(tonic::Response::into_inner)
    }

    // What: a reply past gRPC's default 4 MiB is read, as a mainnet block or
    // template over 4 MiB is; the library default refuses it.
    // Why: tonic refuses replies over 4 MiB unless told otherwise.
    // Look here if: `client` or `session::MAX_REPLY_BYTES` changes.
    #[test]
    fn a_reply_past_4_mib_is_read() {
        // 45,001 items of 102 bytes: 4,590,102 bytes.
        let answers = Answers { items: 45_001 };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let read = runtime.block_on(ask(client(answers.clone()))).unwrap();
        assert_eq!(read.items.len(), 45_001);
        let refused = runtime
            .block_on(ask(tonic::client::Grpc::new(answers)))
            .unwrap_err();
        assert_eq!(refused.code(), Code::OutOfRange, "{refused}");
    }

    // What: bchd's answers turned into BCHN's JSON: the chain, an output
    // with a token, and the mempool's links.
    // Why: callers read BCHN's fields; a wrong name or byte order would
    // pass every gRPC call and still lose the PHOTON baton.
    // Look here if: a bchd gRPC node's chain, outputs or mempool look wrong.
    fn chain(median_time: i64) -> BchdChain {
        BchdChain {
            bitcoin_net: 5,
            best_height: 300_000,
            best_block_hash: (0..32).collect(),
            difficulty: 1.5,
            median_time,
        }
    }

    #[test]
    fn bchd_chain_is_shown_as_bchn_shows_it() {
        let now = 2_000_000_000;
        let shown = bchd_chain_json(&chain(now - 600), now);
        assert_eq!(shown["chain"], "chip");
        assert_eq!(shown["blocks"], 300_000);
        assert_eq!(shown["headers"], 300_000);
        assert_eq!(shown["initialblockdownload"], false);
        let mut wire: Vec<u8> = (0..32).collect();
        wire.reverse();
        assert_eq!(shown["bestblockhash"], hex::encode(wire));
        // A tip one second past a day old is syncing; a day old is not.
        assert_eq!(
            bchd_chain_json(&chain(now - BCHD_STALE_TIP_SECONDS - 1), now)["initialblockdownload"],
            true
        );
        assert_eq!(
            bchd_chain_json(&chain(now - BCHD_STALE_TIP_SECONDS), now)["initialblockdownload"],
            false
        );
    }

    #[test]
    fn bchd_outputs_show_confirmations_and_tokens() {
        let mut output = UnspentOutput {
            pubkey_script: vec![0x51],
            value: 1_000,
            is_coinbase: false,
            block_height: 300_000,
            cash_token: Some(CashToken {
                category_id: vec![7; 32],
                amount: 5,
                commitment: vec![0xaa],
                bitfield: vec![0x70 | 0x01],
            }),
        };
        let shown = bchd_output_json(&output, &chain(0)).unwrap();
        assert_eq!(shown["confirmations"], 1);
        assert_eq!(shown["value"], json!(0.00001));
        assert_eq!(shown["scriptPubKey"]["hex"], "51");
        assert_eq!(shown["tokenData"]["amount"], "5");
        assert_eq!(shown["tokenData"]["nft"]["capability"], "mutable");
        assert_eq!(shown["tokenData"]["nft"]["commitment"], "aa");
        // In the mempool: no confirmations; one block below the tip: two.
        output.block_height = 0x7fff_ffff;
        assert_eq!(
            bchd_output_json(&output, &chain(0)).unwrap()["confirmations"],
            0
        );
        output.block_height = 299_999;
        assert_eq!(
            bchd_output_json(&output, &chain(0)).unwrap()["confirmations"],
            2
        );
        // A bitfield naming a commitment the token does not have is refused.
        output.cash_token.as_mut().unwrap().commitment.clear();
        assert!(bchd_output_json(&output, &chain(0)).is_err());
    }

    #[test]
    fn bchd_mempool_links_parents_and_children() {
        let parent = MempoolTransaction {
            hash: vec![1; 32],
            inputs: vec![MempoolInput {
                outpoint: Some(HashIndex {
                    hash: vec![9; 32],
                    index: 0,
                }),
            }],
            size: 200,
            // bchd v0.22.2 leaves mempool timestamps unset (0).
            timestamp: 0,
        };
        let child = MempoolTransaction {
            hash: vec![2; 32],
            inputs: vec![
                MempoolInput {
                    outpoint: Some(HashIndex {
                        hash: vec![1; 32],
                        index: 0,
                    }),
                },
                MempoolInput {
                    outpoint: Some(HashIndex {
                        hash: vec![1; 32],
                        index: 1,
                    }),
                },
            ],
            size: 300,
            timestamp: 11,
        };
        let mempool = Mempool {
            transaction_data: [parent, child]
                .into_iter()
                .map(|transaction| MempoolData {
                    which: Some(MempoolEntry::Transaction(transaction)),
                })
                .collect(),
        };
        // Through the wire, as bchd sends it.
        let mempool = Mempool::decode(mempool.encode_to_vec().as_slice()).unwrap();
        let shown = bchd_mempool_json(&mempool, true).unwrap();
        let parent = hex::encode([1; 32]);
        let child = hex::encode([2; 32]);
        assert_eq!(shown[&parent]["depends"], json!([]));
        assert_eq!(shown[&parent]["spentby"], json!([child]));
        assert!(shown[&parent].get("time").is_none());
        assert_eq!(shown[&child]["depends"], json!([parent]));
        assert_eq!(shown[&child]["time"], 11);
    }

    #[test]
    fn a_scan_does_not_hold_up_other_calls() {
        let target = crate::node::parse_node_rpc_target("grpcs://127.0.0.1:8335#rpc=8334").unwrap();
        let key = |method: &str, params: Value| session_key(&target, method, &params);
        let tip = key("getblockcount", json!([]));
        assert_ne!(key("scantxoutset", json!(["start", ["raw(51)"]])), tip);
        // These two are for while a scan runs.
        assert_eq!(key("scantxoutset", json!(["status"])), tip);
        assert_eq!(key("scantxoutset", json!(["abort"])), tip);
    }

    #[test]
    fn bchd_scantxoutset_shows_bch_outputs_and_tokens() {
        let txid: Vec<u8> = (0..32).collect();
        let category: Vec<u8> = (0..32).map(|byte| byte + 1).collect();
        let token = CashToken {
            category_id: category.clone(),
            amount: 5,
            commitment: vec![0xaa],
            bitfield: vec![0x71], // has amount, NFT and commitment, mutable
        };
        let reply = ScanTxOutSetReply {
            start: Some(ScanTxOutSetResult {
                success: true,
                searched_items: 42,
                unspents: vec![ScanTxOutSetUnspent {
                    txid: txid.clone(),
                    vout: 1,
                    pubkey_script: vec![0x51],
                    value: 1_000,
                    block_height: 300_000,
                    cash_token: Some(token),
                }],
                total_amount: 1_000,
                token_total_amounts: vec![ScanTxOutSetTokenTotal {
                    category_id: category.clone(),
                    amount: 5,
                }],
            }),
            status: None,
            aborted: None,
        };
        // Through the wire, as bchd sends it.
        let reply = ScanTxOutSetReply::decode(reply.encode_to_vec().as_slice()).unwrap();
        let shown = bchd_scan_result_json(reply.start.as_ref().unwrap()).unwrap();
        assert_eq!(shown["success"], true);
        assert_eq!(shown["searched_items"], 42);
        assert_eq!(shown["total_amount"], json!(0.00001));
        let unspent = &shown["unspents"][0];
        assert_eq!(unspent["txid"], display_hex(&hash32(&txid).unwrap()));
        assert_eq!(unspent["vout"], 1);
        assert_eq!(unspent["scriptPubKey"], "51");
        assert_eq!(unspent["amount"], json!(0.00001));
        assert_eq!(unspent["height"], 300_000);
        assert_eq!(
            unspent["tokenData"]["category"],
            display_hex(&hash32(&category).unwrap())
        );
        assert_eq!(unspent["tokenData"]["amount"], "5");
        assert_eq!(unspent["tokenData"]["nft"]["capability"], "mutable");
        assert_eq!(unspent["tokenData"]["nft"]["commitment"], "aa");
        assert_eq!(
            shown["token_total_amounts"][display_hex(&hash32(&category).unwrap())],
            "5"
        );

        // Range presence is kept: absent, zero and five are distinct.
        let query = bchd_scan_query(
            "start",
            &json!(["start", ["raw(51)", {"desc": "pkh(x)", "range": 0}, {"desc": "pkh(y)", "range": 5}]]),
        )
        .unwrap();
        assert_eq!(query.scan_objects.len(), 3);
        assert_eq!(query.scan_objects[0].desc, "raw(51)");
        assert_eq!(query.scan_objects[0].range, None);
        assert_eq!(query.scan_objects[1].range, Some(0));
        assert_eq!(query.scan_objects[2].range, Some(5));
        let decoded = ScanTxOutSetQuery::decode(query.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded.scan_objects[1].range, Some(0));
        assert_eq!(decoded.scan_objects[2].range, Some(5));
        assert!(bchd_scan_query("start", &json!(["start", [1]])).is_err());
        assert!(bchd_scan_query("start", &json!(["start", ["raw(51)"],])).is_ok());
    }

    #[test]
    fn statuses_become_pickaxes_errors() {
        assert_eq!(
            status_text("Knuth gRPC", &Status::unauthenticated("no")),
            NODE_RPC_LOGIN_REFUSED
        );
        let older = status_text("Knuth gRPC", &Status::unimplemented("unknown method"));
        assert!(interface::is_not_offered(
            &interface::unimplemented_is_not_offered(older, "sendrawtransaction", "Knuth gRPC")
        ));
        assert_eq!(
            status_text("bchd gRPC", &Status::internal("txn-mempool-conflict")),
            "bchd gRPC: txn-mempool-conflict"
        );
    }

    #[test]
    fn bchd_block_info_makes_its_header() {
        // Bitcoin's genesis block header, field by field.
        let mut merkle =
            hex::decode("4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b")
                .unwrap();
        merkle.reverse();
        let info = BlockInfo {
            hash: Vec::new(),
            height: 0,
            version: 1,
            previous_block: vec![0; 32],
            merkle_root: merkle,
            timestamp: 1_231_006_505,
            bits: 0x1d00_ffff,
            nonce: 2_083_236_893,
            confirmations: 1,
            difficulty: 1.0,
            next_block_hash: Vec::new(),
            median_time: 0,
        };
        assert_eq!(
            display_hex(&info.header().unwrap().hash()),
            "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f"
        );
    }

    // What: an IPv6 node URL's host reaches the HTTP/2 endpoint in brackets,
    // while the connector and TLS keep the bare address.
    // Why: `http://::1:8332` has no valid authority, so the locked `http`
    // parser refuses it before any connection is made.
    // Look here if: a gRPC node at an IPv6 address fails as a bad URI.
    #[test]
    fn an_ipv6_host_keeps_the_brackets_in_the_endpoint() {
        assert_eq!(authority("::1", 8332), "[::1]:8332");
        assert_eq!(authority("2001:db8::5", 8332), "[2001:db8::5]:8332");
        assert_eq!(authority("127.0.0.1", 8332), "127.0.0.1:8332");
        assert_eq!(authority("node.local", 8332), "node.local:8332");
        // Node URLs are parsed with the brackets kept off the host; one that
        // carries them already is not bracketed twice.
        assert_eq!(authority("[::1]", 8332), "[::1]:8332");
        for host in ["::1", "2001:db8::5"] {
            let uri = format!("http://{}", authority(host, 8332));
            let parsed: http::Uri = uri.parse().expect("an IPv6 endpoint URI");
            // `http`'s parser reports an IPv6 host with its brackets.
            assert_eq!(parsed.host(), Some(format!("[{host}]").as_str()), "{uri}");
            assert_eq!(parsed.port_u16(), Some(8332), "{uri}");
            assert_eq!(parsed.authority().unwrap().as_str(), authority(host, 8332));
        }
        assert!("http://::1:8332".parse::<http::Uri>().is_err());
    }

    type ScriptedStep = Result<Vec<u8>, (i32, &'static str)>;
    type AuthHeaderPair = (Option<String>, Option<String>);

    /// A scripted gRPC service returning queued `(grpc_status, message_or_bytes)`
    /// responses in order and recording each request's auth headers.
    #[derive(Clone)]
    struct Scripted {
        steps: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<ScriptedStep>>>,
        auth_headers: std::sync::Arc<std::sync::Mutex<Vec<AuthHeaderPair>>>,
    }

    impl Scripted {
        fn new(steps: Vec<ScriptedStep>) -> Self {
            Self {
                steps: std::sync::Arc::new(std::sync::Mutex::new(steps.into())),
                auth_headers: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
    }

    /// A reply body carrying `prost::bytes::Bytes`, wrapped in `tonic::body::Body`.
    struct ScriptedReply {
        frames: std::collections::VecDeque<http_body::Frame<prost::bytes::Bytes>>,
    }

    impl http_body::Body for ScriptedReply {
        type Data = prost::bytes::Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            std::task::Poll::Ready(self.frames.pop_front().map(Ok))
        }
    }

    impl tower::Service<http::Request<tonic::body::Body>> for Scripted {
        type Response = http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
            let authorization = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let token = request
                .headers()
                .get("authenticationtoken")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            self.auth_headers
                .lock()
                .unwrap()
                .push((authorization, token));
            let next = self
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected gRPC call");
            let reply = match next {
                Ok(message) => {
                    let mut framed = vec![0u8];
                    framed.extend((message.len() as u32).to_be_bytes());
                    framed.extend(message);
                    let mut trailers = http::HeaderMap::new();
                    trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
                    ScriptedReply {
                        frames: [
                            http_body::Frame::data(prost::bytes::Bytes::from(framed)),
                            http_body::Frame::trailers(trailers),
                        ]
                        .into(),
                    }
                }
                Err((code, message)) => {
                    let mut trailers = http::HeaderMap::new();
                    trailers.insert(
                        "grpc-status",
                        http::HeaderValue::from_str(&code.to_string()).unwrap(),
                    );
                    trailers.insert(
                        "grpc-message",
                        http::HeaderValue::from_str(message).unwrap(),
                    );
                    ScriptedReply {
                        frames: [http_body::Frame::trailers(trailers)].into(),
                    }
                }
            };
            std::future::ready(Ok(http::Response::builder()
                .header("content-type", "application/grpc")
                .body(tonic::body::Body::new(reply))
                .expect("a response")))
        }
    }

    fn scripted_bchd(steps: Vec<Result<Vec<u8>, (i32, &'static str)>>) -> Grpc<Scripted> {
        Grpc {
            client: client(Scripted::new(steps)),
            service: Service::Bchd,
            login: Login {
                basic: None,
                token: None,
            },
            network_seen: None,
        }
    }

    #[test]
    fn bchd_v0222_chipnet_falls_back_to_block_info() {
        let (fork_height, _) = crate::config::MiningNetwork::Chipnet.fork_block();
        let fork_height = i32::try_from(fork_height).unwrap();
        let genesis = BlockInfoReply {
            info: Some(BlockInfo {
                hash: hash_from_display(crate::config::MiningNetwork::Chipnet.genesis_block())
                    .unwrap()
                    .to_vec(),
                height: 0,
                confirmations: 300_001,
                ..Default::default()
            }),
        };
        let tip = BlockInfoReply {
            info: Some(BlockInfo {
                hash: vec![0x22; 32],
                height: 300_000,
                confirmations: 1,
                difficulty: 2.5,
                median_time: unix_now(),
                ..Default::default()
            }),
        };
        let fork = BlockInfoReply {
            info: Some(BlockInfo {
                hash: vec![0x33; 32],
                height: fork_height,
                confirmations: 300_001 - fork_height,
                ..Default::default()
            }),
        };
        let mut grpc = scripted_bchd(vec![
            // probe(): GetBlockchainInfo -> Internal unknown network parameters,
            // then genesis, tip, and fork block.
            Err((Code::Internal as i32, "unknown network parameters")),
            Ok(genesis.encode_to_vec()),
            Ok(tip.encode_to_vec()),
            Ok(fork.encode_to_vec()),
            // getblockchaininfo: network_seen is now cached, so only genesis + tip.
            Err((Code::Internal as i32, "unknown network parameters")),
            Ok(genesis.encode_to_vec()),
            Ok(tip.encode_to_vec()),
        ]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(grpc.probe()).unwrap();
        let info = runtime
            .block_on(grpc.bchd("getblockchaininfo", &json!([])))
            .unwrap();
        assert_eq!(info["chain"], "chip");
        assert_eq!(info["blocks"], 300_000);
        assert_eq!(info["bestblockhash"], hex::encode([0x22; 32]));

        // A non-Chipnet fork past Chipnet's fork height must not be mislabeled as chip.
        let mut wrong_chain = scripted_bchd(vec![
            Err((Code::Internal as i32, "unknown network parameters")),
            Ok(genesis.encode_to_vec()),
            Ok(tip.encode_to_vec()),
            Err((Code::NotFound as i32, "block not found")),
        ]);
        let info = runtime
            .block_on(wrong_chain.bchd("getblockchaininfo", &json!([])))
            .unwrap();
        assert_eq!(info["chain"], "");
    }

    #[test]
    fn bchd_getrawtransaction_distinguishes_txindex_required_from_transport_unavailable() {
        let txid = "aa".repeat(32);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut no_index = scripted_bchd(vec![Err((Code::Unavailable as i32, "txindex required"))]);
        let err = runtime
            .block_on(no_index.bchd("getrawtransaction", &json!([txid, false])))
            .unwrap_err();
        assert!(interface::is_not_offered(&err), "{err}");

        let mut transport = scripted_bchd(vec![Err((Code::Unavailable as i32, "transport error"))]);
        let err = runtime
            .block_on(transport.bchd("getrawtransaction", &json!([txid, false])))
            .unwrap_err();
        assert!(!interface::is_not_offered(&err), "{err}");
        assert!(err.contains("transport error"), "{err}");
    }

    #[test]
    fn bchd_gettxout_retries_on_tip_change_and_rejects_persistent_drift() {
        let txid = "bb".repeat(32);
        let tip_a = BchdChain {
            bitcoin_net: 0,
            best_height: 100,
            best_block_hash: vec![0x11; 32],
            difficulty: 1.0,
            median_time: 1000,
        };
        let tip_b = BchdChain {
            bitcoin_net: 0,
            best_height: 101,
            best_block_hash: vec![0x22; 32],
            difficulty: 1.0,
            median_time: 1001,
        };
        let utxo_a = UnspentOutput {
            pubkey_script: vec![0x51],
            value: 5_000,
            is_coinbase: false,
            block_height: 99,
            cash_token: None,
        };
        let utxo_b = UnspentOutput {
            pubkey_script: vec![0x52],
            value: 6_000,
            is_coinbase: false,
            block_height: 0x7fff_ffff,
            cash_token: None,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        // Attempt 1 sees tip A -> utxo_a -> tip B (mismatch, retries).
        // Attempt 2 sees tip B -> utxo_b -> tip B (consistent, returns utxo_b at tip B).
        let mut grpc = scripted_bchd(vec![
            Ok(tip_a.encode_to_vec()),
            Ok(utxo_a.encode_to_vec()),
            Ok(tip_b.encode_to_vec()),
            Ok(tip_b.encode_to_vec()),
            Ok(utxo_b.encode_to_vec()),
            Ok(tip_b.encode_to_vec()),
        ]);
        let shown = runtime
            .block_on(grpc.bchd("gettxout", &json!([txid, 0, true])))
            .unwrap();
        assert_eq!(shown["bestblock"], hex::encode([0x22; 32]));
        assert_eq!(shown["scriptPubKey"]["hex"], "52");
        assert_eq!(shown["confirmations"], 0);

        // Persistent tip drift across all 3 attempts returns an error.
        let mut unstable = scripted_bchd(vec![
            Ok(tip_a.encode_to_vec()),
            Ok(utxo_a.encode_to_vec()),
            Ok(tip_b.encode_to_vec()),
            Ok(tip_a.encode_to_vec()),
            Ok(utxo_a.encode_to_vec()),
            Ok(tip_b.encode_to_vec()),
            Ok(tip_a.encode_to_vec()),
            Ok(utxo_a.encode_to_vec()),
            Ok(tip_b.encode_to_vec()),
        ]);
        let err = runtime
            .block_on(unstable.bchd("gettxout", &json!([txid, 0, true])))
            .unwrap_err();
        assert!(err.contains("tip changed"), "{err}");
    }

    #[test]
    fn remote_grpc_probe_sends_no_auth_headers_even_on_knuth_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-grpc-probe-auth-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cookie = dir.join(".cookie");
        std::fs::write(&cookie, "__cookie__:cafe").unwrap();
        let cookies = vec![("192.168.1.20".to_owned(), 8335, cookie)];
        let target = super::super::parse_node_rpc_target("grpcs://192.168.1.20:8335").unwrap();
        let (basic, _) = super::super::node_rpc_basic_auth_from(
            &target,
            super::super::Credentials::LocalOnly,
            &cookies,
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(basic, None);

        let knuth_chain = KnuthChain {
            network: 1,
            block_height: 10,
            best_block_hash: vec![0x33; 32],
            header_height: 10,
        };
        let service = Scripted::new(vec![
            Err((Code::Unimplemented as i32, "unknown service pb.bchrpc")),
            Ok(knuth_chain.encode_to_vec()),
        ]);
        let headers = service.auth_headers.clone();
        let mut grpc = Grpc {
            client: client(service),
            service: Service::Bchd,
            login: Login { basic, token: None },
            network_seen: None,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        // Mimic open()'s bchd -> Knuth Unimplemented fallback.
        match runtime.block_on(grpc.probe()) {
            Err(status) if status.code() == Code::Unimplemented => {
                grpc.service = Service::Knuth;
                runtime.block_on(grpc.probe()).unwrap();
            }
            other => panic!("expected Unimplemented fallback, got {other:?}"),
        }
        let seen = headers.lock().unwrap();
        assert_eq!(seen.as_slice(), &[(None, None), (None, None)]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
