//! Knuth's Cap'n Proto, as JSON-RPC
//! What: `capnp://` node URLs, for a Knuth built with `rpc=capnproto`. The
//! connection logs in through Knuth's `Gateway` with the same login as its
//! JSON-RPC (its cookie, or user and password) and keeps the `Chain` it
//! gets; `knuth::call` answers Pickaxe's JSON-RPC methods from its three
//! reads. Knuth's errors come back as data (`ErrorCode`), never as
//! exceptions, and are mapped here: `notFound` is "no such", and
//! `unauthenticated` is the refused login.
//! The schema is Knuth's `kth/rpc/v1/chain.capnp` (kept beside this file as
//! `capnp/chain.capnp`), compiled once into `capnp/chain_capnp.rs` with
//! capnp 1.1.0 and the capnpc crate 0.28.3, parent module `node::capnp`, so
//! no build needs the capnp tool. The schema only grows within v1.
//! Why: one Knuth binary has one interface; a Cap'n Proto Knuth still serves
//! the chain, the fork-block check and blocks to Pickaxe.
//! Look here if: a Cap'n Proto Knuth refuses the login or shows no network.

#[allow(clippy::all, clippy::pedantic, unused_qualifications, dead_code)]
#[rustfmt::skip]
pub mod chain_capnp;

use super::knuth::{self, ChainInfo, Reads};
use super::session::{self, Session, Spec, Threads};
use super::{NodeRpcTarget, NODE_RPC_LOGIN_REFUSED};
use chain_capnp::{
    block_result, chain, chain_info_result, gateway, login_result, transaction_result,
};
use serde_json::Value;
use std::sync::OnceLock;
use std::time::Duration;

const LABEL: &str = "Knuth Cap'n Proto";

/// Reads messages up to `session::MAX_REPLY_BYTES`.
fn reader_options() -> capnp::message::ReaderOptions {
    let mut options = capnp::message::ReaderOptions::new();
    options.traversal_limit_in_words(Some(session::MAX_REPLY_BYTES / 8));
    options
}

static THREADS: OnceLock<Threads<Option<String>>> = OnceLock::new();

/// Answers `method` over Knuth's Cap'n Proto.
pub(super) fn call(
    target: &NodeRpcTarget,
    method: &str,
    params: Value,
    connect: Duration,
    read: Duration,
    credentials: super::Credentials,
) -> Result<Value, String> {
    // Knuth's Cap'n Proto does not answer it: no connection is needed to
    // say so.
    let offered = super::interface::METHODS
        .iter()
        .find(|known| known.name == method)
        .is_some_and(|known| known.knuth_capnp.is_some());
    if !offered {
        return Err(super::interface::not_offered(method, LABEL));
    }
    super::plain_only_here(target, LABEL)?;
    let login = super::node_rpc_basic_auth(target, credentials)?;
    let spec = Spec {
        host: target.host.clone(),
        port: target.port,
        tls: None,
        connect,
    };
    let key = format!("capnp://{}:{}", target.host, target.port);
    session::call::<Capnp>(&THREADS, key, spec, login, method, params, connect + read)
}

struct Capnp {
    chain: chain::Client,
    network_seen: Option<&'static str>,
    /// The connection's message loop.
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Capnp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The connection's task, aborted when this guard is dropped.
/// What: `open` spawns the RPC system's message loop before the login, and
/// only a built `Capnp` owns it. A caller that times out drops the `open`
/// future, which would detach that handle and leave the loop driving the
/// connection; the guard aborts it instead, and `into_task` hands it to the
/// session once the login succeeds.
/// Why: an abandoned login could otherwise keep a connection open while the
/// next call opens another.
/// Look here if: a failed Cap'n Proto login leaves a connection open.
struct GuardedTask(Option<tokio::task::JoinHandle<()>>);

impl GuardedTask {
    fn new(task: tokio::task::JoinHandle<()>) -> Self {
        Self(Some(task))
    }

    /// The task, no longer aborted by this guard when dropped.
    fn into_task(mut self) -> tokio::task::JoinHandle<()> {
        self.0.take().expect("the guard's task")
    }
}

impl Drop for GuardedTask {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

impl Session for Capnp {
    type Login = Option<String>;

    async fn open(spec: &Spec, login: &Option<String>) -> Result<Self, String> {
        use capnp_rpc::rpc_twoparty_capnp::Side;
        use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

        let (user, password) = login
            .as_deref()
            .and_then(|login| login.split_once(':'))
            // Knuth's Cap'n Proto has nothing before its login.
            .ok_or(NODE_RPC_LOGIN_REFUSED)?;
        let address = spec.host.trim_start_matches('[').trim_end_matches(']');
        let tcp = tokio::time::timeout(
            spec.connect,
            tokio::net::TcpStream::connect((address, spec.port)),
        )
        .await
        .map_err(|_| format!("{}:{}: no connection in time", spec.host, spec.port))?
        .map_err(|error| format!("{}:{}: {error}", spec.host, spec.port))?;
        tcp.set_nodelay(true)
            .map_err(|error| format!("{}:{}: {error}", spec.host, spec.port))?;
        let (reader, writer) = tcp.into_split();
        let network = capnp_rpc::twoparty::VatNetwork::new(
            reader.compat(),
            writer.compat_write(),
            Side::Client,
            reader_options(),
        );
        let mut rpc = capnp_rpc::RpcSystem::new(Box::new(network), None);
        // Its errors reach the calls; the default prints them, over the
        // terminal UI.
        rpc.set_background_error_handler(|_| {});
        let gateway: gateway::Client = rpc.bootstrap(Side::Server);
        let task = GuardedTask::new(tokio::task::spawn_local(async move {
            let _ = rpc.await;
        }));

        let mut request = gateway.login_request();
        request.get().set_user(user);
        request.get().set_password(password);
        let reply = request.send().promise.await.map_err(transport)?;
        let chain = match reply
            .get()
            .and_then(|reply| reply.get_result())
            .map_err(transport)?
            .which()
            .map_err(|_| format!("{LABEL}: an answer this Pickaxe does not know"))?
        {
            login_result::Chain(chain) => chain.map_err(transport)?,
            login_result::Error(error) => return Err(knuth_error(error.map_err(transport)?).1),
        };
        Ok(Self {
            chain,
            network_seen: None,
            task: task.into_task(),
        })
    }

    async fn call(&mut self, method: &str, params: &Value) -> Result<Value, String> {
        knuth::call(self, method, params)
            .await
            .map_err(|error| super::interface::unimplemented_is_not_offered(error, method, LABEL))
    }
}

fn transport(error: capnp::Error) -> String {
    match error.kind {
        // A node older than this Pickaxe (`interface::UNIMPLEMENTED`).
        capnp::ErrorKind::Unimplemented => {
            format!("{LABEL}: {}", super::interface::UNIMPLEMENTED)
        }
        _ => format!("{LABEL}: {error}"),
    }
}

/// Knuth's error, and whether it is "not found".
fn knuth_error(error: chain_capnp::error::Reader<'_>) -> (bool, String) {
    use chain_capnp::ErrorCode;
    let message = error
        .get_message()
        .ok()
        .and_then(|message| message.to_str().ok())
        .unwrap_or_default()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(200)
        .collect::<String>();
    match error.get_code() {
        Ok(ErrorCode::NotFound) => (true, format!("{LABEL}: not found")),
        Ok(ErrorCode::Unauthenticated) => (false, NODE_RPC_LOGIN_REFUSED.into()),
        _ => (false, format!("{LABEL}: {message}")),
    }
}

fn hash32(bytes: &[u8]) -> Result<[u8; 32], String> {
    bytes
        .try_into()
        .map_err(|_| format!("{LABEL}: a hash that is not 32 bytes"))
}

const UNKNOWN: &str = "an answer this Pickaxe does not know";

impl Reads for Capnp {
    fn label(&self) -> &'static str {
        LABEL
    }

    fn network_seen(&mut self) -> &mut Option<&'static str> {
        &mut self.network_seen
    }

    async fn chain_info(&mut self) -> Result<ChainInfo, String> {
        let reply = self
            .chain
            .get_chain_info_request()
            .send()
            .promise
            .await
            .map_err(transport)?;
        let result = reply
            .get()
            .and_then(|reply| reply.get_result())
            .map_err(transport)?;
        match result.which().map_err(|_| format!("{LABEL}: {UNKNOWN}"))? {
            chain_info_result::Ok(info) => {
                let info = info.map_err(transport)?;
                Ok(ChainInfo {
                    // Cap'n Proto does not name the network: `knuth::call`
                    // finds it by its fork block.
                    chain: None,
                    blocks: info.get_block_height(),
                    best: hash32(info.get_best_block_hash().map_err(transport)?)?,
                    headers: info.get_header_height(),
                })
            }
            chain_info_result::Error(error) => Err(knuth_error(error.map_err(transport)?).1),
        }
    }

    async fn block(&mut self, hash: [u8; 32]) -> Result<Option<(Vec<u8>, u64)>, String> {
        let mut request = self.chain.get_block_request();
        request.get().set_hash(&hash);
        let reply = request.send().promise.await.map_err(transport)?;
        let result = reply
            .get()
            .and_then(|reply| reply.get_result())
            .map_err(transport)?;
        match result.which().map_err(|_| format!("{LABEL}: {UNKNOWN}"))? {
            block_result::Ok(block) => {
                let block = block.map_err(transport)?;
                Ok(Some((
                    block.get_wire().map_err(transport)?.to_vec(),
                    block.get_height(),
                )))
            }
            block_result::Error(error) => match knuth_error(error.map_err(transport)?) {
                (true, _) => Ok(None),
                (false, error) => Err(error),
            },
        }
    }

    async fn transaction(&mut self, hash: [u8; 32]) -> Result<Option<Vec<u8>>, String> {
        let mut request = self.chain.get_transaction_request();
        request.get().set_hash(&hash);
        let reply = request.send().promise.await.map_err(transport)?;
        let result = reply
            .get()
            .and_then(|reply| reply.get_result())
            .map_err(transport)?;
        match result.which().map_err(|_| format!("{LABEL}: {UNKNOWN}"))? {
            transaction_result::Ok(transaction) => Ok(Some(
                transaction
                    .map_err(transport)?
                    .get_wire()
                    .map_err(transport)?
                    .to_vec(),
            )),
            transaction_result::Error(error) => match knuth_error(error.map_err(transport)?) {
                (true, _) => Ok(None),
                (false, error) => Err(error),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // What: a method a Knuth does not have yet is "not offered", like any
    // call Cap'n Proto does not answer; other transport errors stay as they
    // are.
    // Look here if: a newer call fails against an older Knuth instead of
    // falling back.
    // What: a reply past Cap'n Proto's default 64 MiB is read, as a block
    // or template above 64 MiB will be under ABLA; the default refuses it.
    // Look here if: `reader_options` or `session::MAX_REPLY_BYTES` changes.
    #[test]
    fn a_reply_past_64_mib_is_read() {
        let big = vec![7u8; 64 * 1024 * 1024 + 8];
        let mut message = capnp::message::Builder::new_default();
        message.set_root::<capnp::data::Owned>(&big[..]).unwrap();
        let mut bytes = Vec::new();
        capnp::serialize::write_message(&mut bytes, &message).unwrap();
        let read = capnp::serialize::read_message(&mut &bytes[..], reader_options()).unwrap();
        assert_eq!(
            read.get_root::<capnp::data::Reader>().unwrap().len(),
            big.len()
        );
        let refused =
            capnp::serialize::read_message(&mut &bytes[..], capnp::message::ReaderOptions::new());
        assert!(refused.is_err());
    }

    #[test]
    fn a_method_knuth_does_not_have_yet_is_not_offered() {
        let older = transport(capnp::Error::unimplemented("method not implemented".into()));
        let error =
            super::super::interface::unimplemented_is_not_offered(older, "submitblock", LABEL);
        assert!(super::super::interface::is_not_offered(&error), "{error}");
        let gone = transport(capnp::Error::disconnected("closed".into()));
        assert!(!super::super::interface::is_not_offered(&gone), "{gone}");
    }
}
