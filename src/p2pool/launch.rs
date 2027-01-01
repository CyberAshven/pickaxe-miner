//! P2Pool's configuration from Pickaxe's node and payout, and
//! the supervisor that runs the node binary as a child process, restarts it
//! when it exits and tells whether it is running.
use super::{release::Installed, Settings};
use crate::config::{MiningNetwork, NodeZmq, RuntimeConfig};
use std::collections::VecDeque;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Ports of the P2Pool node Pickaxe runs, apart from P2Pool's defaults
/// (3336, 6884, 46884) so it can sit beside a node run by hand and beside
/// Pickaxe's own ASIC server. Stratum V2 and the API listen on this
/// computer only; Pickaxe's ASIC server is what devices connect to.
/// P2Pool has no Stratum V1 port: its config refuses `port`.
pub const SV2_PORT: u16 = 3361;
pub const P2P_PORT: u16 = 6860;
pub const API_PORT: u16 = 46860;

/// Pauses before starting P2Pool again after it exits.
const RESTART_DELAYS: [u64; 4] = [5, 10, 30, 60];
/// Running this long resets the pause.
const STABLE: Duration = Duration::from_secs(60);
/// How long P2Pool gets to stop after SIGTERM before it is killed.
pub const STOP_GRACE: Duration = Duration::from_secs(10);
/// Log lines kept for the screen.
const LOG_LINES: usize = 200;

/// Everything one start of P2Pool needs.
#[derive(Debug, Clone)]
pub struct Plan {
    pub binary: PathBuf,
    pub tag: String,
    pub home: PathBuf,
    pub network: MiningNetwork,
    pub settings: Settings,
    /// The BCH node's RPC URL without a login.
    pub node_url: String,
    pub login: Option<(String, String)>,
    pub zmq: String,
    /// The payout P2Pool's first jobs pay before any share exists.
    pub bootstrap_address: String,
    pub authority_secret: [u8; 32],
    /// The node's P2P port (`HOST:PORT`), where P2Pool hears of new blocks
    /// from a node without ZMQ notices (Knuth, BCHD). Set by `plan()` when
    /// the node gives no ZMQ notices; `--node-p2p` sets it after.
    pub node_p2p: Option<String>,
    /// What the operator writes into P2Pool's configuration, set after
    /// `plan()` returns; `None` leaves P2Pool's own defaults.
    pub operator: Option<Operator>,
    /// Alone on its own share chain (the Non-custodial Pool): no peers
    /// dialed and the P2P port on this computer only, so no other server
    /// links in. False (linked, P2Pool v2) from `plan()`; set it after.
    pub standalone: bool,
    /// Set when the node is Tor-only: P2Pool then reaches peers only over
    /// Tor. `None` from `plan()`; `OwnNode::start` sets it.
    pub tor: Option<TorOnly>,
    /// The peers this start dials, checked once (`dial_peers`).
    pub(super) dial: OnceLock<Vec<String>>,
}

/// P2Pool's fee, as its configuration caps it: at most 10% (1,000 basis
/// points), and so is its donation.
pub const MAX_CUT_BPS: u16 = 1_000;
/// P2Pool's own donation when the operator sets none: 1% (P2Pool's
/// default). It is not the Pickaxe donation.
pub const DEFAULT_DONATION_BPS: u16 = 100;
/// P2Pool's donation address on a network, written to its configuration
/// at every start.
///
/// What: the project address, the same one the Pickaxe donation pays.
/// Why: P2Pool has no built-in donation address any more: without
/// `donation_address` it donates nothing and refuses a miner's
/// `donation=` above 0, so its 1% default needs this line.
/// Look here if: P2Pool's donation or a miner's `donation=` goes nowhere,
/// or P2Pool refuses `donation_address` (a P2Pool from before it became a
/// node setting accepts only its old built-in address).
fn donation_address(network: MiningNetwork) -> &'static str {
    crate::donation::bch::address(network)
}

/// The ZMQ address P2Pool's configuration needs even when it hears of
/// blocks from the node's P2P port: nothing publishes there, so it never
/// fires (P2Pool's sample says to leave it as it is then).
const UNUSED_ZMQ: &str = "tcp://127.0.0.1:28332";

// The operator's settings in P2Pool's configuration
// What: the fee (P2Pool's `fee` in basis points and `fee_address`), the
// pool's signature in its blocks (`pool_signature`) and P2Pool's own
// donation (`donation`, basis points). The fee and the donation are checked
// against the limits of P2Pool before P2Pool starts; the signature goes as
// given, as P2Pool fits it to its operator line: spaces and slashes at its
// ends dropped, cut to what the node line leaves (at least 24 characters),
// and "Unknown" for a name its rules leave out.
// Why: P2Pool refuses to start on a cut above 10%, and pays the fee in the
// coinbase only; a name never stops it. The Pickaxe donation is separate
// and never written here.
// Look here if: P2Pool's TOML lacks a setting, or P2Pool refuses one.
/// What the operator of a server running its own P2Pool sets in P2Pool's
/// configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operator {
    /// The fee in basis points of what P2Pool's donation leaves, and the
    /// address it pays; `None` takes none.
    pub fee: Option<(u16, String)>,
    /// The pool name in the coinbase of the blocks P2Pool builds, as
    /// given: P2Pool fits it to its operator line.
    pub signature: Option<String>,
    /// P2Pool's own donation, in basis points (0 to 1,000 in steps of 50).
    pub donation: u16,
}

impl Default for Operator {
    fn default() -> Self {
        Self {
            fee: None,
            signature: None,
            donation: DEFAULT_DONATION_BPS,
        }
    }
}

impl Operator {
    /// Checks the fee and the donation against the limits of P2Pool: each
    /// at most 10%, the donation in 0.5% steps. P2Pool fits the signature;
    /// it is never refused here.
    pub fn validate(&self) -> Result<(), String> {
        if let Some((bps, address)) = &self.fee {
            if *bps > MAX_CUT_BPS {
                return Err("P2Pool takes a fee of at most 10%: lower --pool-fee".into());
            }
            if address.trim().is_empty() || address.chars().any(|c| c.is_whitespace()) {
                return Err("P2Pool's fee needs an address".into());
            }
        }
        if self.donation > MAX_CUT_BPS || !self.donation.is_multiple_of(50) {
            return Err("--p2pool-donation is P2Pool's own donation: 0 to 10 in 0.5 steps".into());
        }
        Ok(())
    }
}

/// The node's usual P2P address: its RPC host with the network's P2P port
/// (8333 on mainnet, 48333 on Chipnet). `node_url` is `plan()`'s, with no
/// login and an IPv6 host in brackets.
pub fn default_node_p2p(node_url: &str, network: MiningNetwork) -> Option<String> {
    let authority = node_url.split_once("://")?.1.split(['/', '?']).next()?;
    let (host, _) = authority.rsplit_once(':')?;
    if host.is_empty() {
        return None;
    }
    let port = match network {
        MiningNetwork::Mainnet => 8333,
        MiningNetwork::Chipnet => 48333,
    };
    Some(format!("{host}:{port}"))
}

/// Checks a `--node-p2p` address: `HOST:PORT`, an IPv6 host in brackets.
pub use crate::config::validate_node_p2p;

/// The plan for `cfg`'s network, node and payout with the installed binary.
pub fn plan(
    cfg: &RuntimeConfig,
    home: &Path,
    installed: &Installed,
    settings: &Settings,
) -> Result<Plan, String> {
    // The first of the configured nodes.
    let node = cfg
        .custom_node_endpoints()
        .first()
        .copied()
        .ok_or("P2Pool needs your BCH node: give --node-rpc http://HOST:PORT")?;
    let (node_url, login) = crate::node::rpc_endpoint_and_login(node)?;
    // A node without ZMQ notices (Knuth, BCHD, or ZMQ
    // off) tells P2Pool of new blocks on its P2P port instead.
    let zmq = match &cfg.node_zmq {
        NodeZmq::At(url) => Some(url.clone()),
        NodeZmq::Auto => crate::node::zmq_block_url(node),
        NodeZmq::Off => None,
    };
    let node_p2p = match &zmq {
        Some(_) => None,
        None => Some(default_node_p2p(&node_url, cfg.network).ok_or(
            "P2Pool needs the node's ZMQ block notices or its P2P port: give --node-zmq \
             tcp://HOST:PORT or --node-p2p HOST:PORT",
        )?),
    };
    crate::config::validate_payout_address(cfg.network, &cfg.payout_address)
        .map_err(|_| "P2Pool needs a payout address for the selected network: give --address")?;
    std::fs::create_dir_all(home).map_err(|error| format!("{}: {error}", home.display()))?;
    let authority_secret =
        crate::stratum_v2::command::load_authority(&home.join("sv2-authority.key"))?;
    Ok(Plan {
        binary: installed.binary.clone(),
        tag: installed.tag.clone(),
        home: home.to_owned(),
        network: cfg.network,
        settings: settings.clone(),
        node_url,
        login,
        zmq: zmq.unwrap_or_else(|| UNUSED_ZMQ.to_owned()),
        bootstrap_address: cfg.payout_address.clone(),
        authority_secret,
        node_p2p,
        operator: None,
        standalone: false,
        tor: None,
        dial: OnceLock::new(),
    })
}

/// P2Pool reaching its peers only over Tor, for a node that runs
/// `-onlynet=onion`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorOnly {
    /// Tor's control port, `HOST:PORT`, where P2Pool makes its onion service.
    pub control: String,
    /// The control port's password, passed in the environment only.
    pub password: Option<String>,
    /// Tor's SOCKS5 address, `HOST:PORT`; without it P2Pool dials through its
    /// own onion service once the control port answers.
    pub proxy: Option<String>,
}

/// The Tor-only setting from the environment (`get` reads one variable):
/// `PICKAXE_P2POOL_ONLYNET=onion` turns it on, `PICKAXE_TOR_CONTROL`
/// (default `127.0.0.1:9051`), `PICKAXE_TOR_PASSWORD` and `PICKAXE_PROXY`
/// complete it. Unset or empty `PICKAXE_P2POOL_ONLYNET` gives `None`.
pub fn tor_only_from_env(get: impl Fn(&str) -> Option<String>) -> Result<Option<TorOnly>, String> {
    let value = |key: &str| {
        get(key)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let Some(onlynet) = value("PICKAXE_P2POOL_ONLYNET") else {
        return Ok(None);
    };
    if !onlynet.eq_ignore_ascii_case("onion") {
        return Err(format!(
            "PICKAXE_P2POOL_ONLYNET={onlynet}: P2Pool supports only onion here"
        ));
    }
    let proxy = crate::http::proxy_from(get(crate::http::PROXY_ENV).as_deref())?
        .map(|proxy| proxy.address());
    Ok(Some(TorOnly {
        control: value("PICKAXE_TOR_CONTROL").unwrap_or_else(|| "127.0.0.1:9051".to_owned()),
        password: value("PICKAXE_TOR_PASSWORD"),
        proxy,
    }))
}

/// The SV2 authority key pair in the reference implementation's text form,
/// as P2Pool reads them: the public key is Base58Check of version 1 and the
/// 32-byte x-only key; the secret is Base58Check of its 32 bytes.
pub fn authority_texts(secret: &[u8; 32]) -> Result<(String, String), String> {
    let public = crate::stratum_v2::server::authority_public(secret)?;
    let mut versioned = vec![1, 0];
    versioned.extend(public);
    Ok((
        stratum_core::bitcoin::base58::encode_check(&versioned),
        stratum_core::bitcoin::base58::encode_check(secret),
    ))
}

impl Plan {
    fn files(&self) -> (PathBuf, PathBuf, PathBuf) {
        (
            self.home.join(format!("{}.toml", self.network.as_str())),
            self.store_path(),
            self.home.join("logs"),
        )
    }

    /// P2Pool's share-chain store for this network and share chain.
    pub fn store_path(&self) -> PathBuf {
        let name = format!(
            "{}-{}",
            self.network.as_str(),
            self.settings.share_chain.as_str()
        );
        self.home.join(format!("store-{name}.db"))
    }

    /// Where devices of this computer's ASIC server reach P2Pool: SV2 with
    /// the authority key pinned.
    pub fn device_url(&self) -> Result<String, String> {
        let (public, _) = authority_texts(&self.authority_secret)?;
        Ok(format!("stratum2+tcp://127.0.0.1:{SV2_PORT}/{public}"))
    }

    /// The peers P2Pool dials at this start: none when standalone, else
    /// `peers::dial_list`, whose check runs at the first call of each plan.
    pub fn dial_peers(&self) -> &[String] {
        if self.standalone {
            return &[];
        }
        self.dial.get_or_init(|| {
            // Tor-only, Pickaxe connects to no peer: nothing is checked.
            if self.tor.is_some() {
                super::peers::dial_list_unchecked(
                    self.network,
                    &self.settings.peers,
                    false,
                    &self.home,
                )
            } else {
                super::peers::dial_list(self.network, &self.settings.peers, false, &self.home)
            }
        })
    }

    /// Sets `tor` from the environment (`tor_only_from_env`). Every entry
    /// that starts P2Pool calls it right after `plan()`, before anything
    /// reads `dial_peers`, `config_toml` or `command`.
    pub fn with_tor_from_env(&mut self) -> Result<(), String> {
        self.tor = tor_only_from_env(|key| std::env::var(key).ok())?;
        Ok(())
    }

    /// P2Pool's config.toml. Secrets stay out of it: the SV2 secret key and
    /// the node's login go in the environment (`environment`). Linked, its
    /// peers are `dial_peers`, checked at the first call.
    pub fn config_toml(&self) -> Result<String, String> {
        let (public, _) = authority_texts(&self.authority_secret)?;
        let (_, store, logs) = self.files();
        let path = |path: &Path| toml_string(&path.display().to_string().replace('\\', "/"));
        let dial = self.dial_peers();
        let peers = dial
            .iter()
            .map(|peer| toml_string(peer))
            .collect::<Vec<_>>()
            .join(", ");
        // Standalone, the P2P port takes no other server: discovery could
        // otherwise link one in.
        // Tor-only, Tor forwards the onion service's streams here.
        let listen = if self.standalone || self.tor.is_some() {
            "127.0.0.1"
        } else {
            "0.0.0.0"
        };
        Ok(format!(
            "# Written by Pickaxe for P2Pool {tag} at each start; changes here are replaced.
# Pickaxe passes the node's login and the SV2 secret key in the environment.

[network]
listen_address = \"/ip4/{listen}/tcp/{P2P_PORT}\"
dial_peers = [{peers}]
{tor}max_pending_incoming = 10
max_pending_outgoing = 10
max_established_incoming = 50
max_established_outgoing = 50
max_established_per_peer = 2
max_workbase_per_second = 10
max_userworkbase_per_second = 10
max_miningshare_per_second = 100
max_inventory_per_second = 100
max_transaction_per_second = 100
max_requests_per_second = 100
dial_timeout_secs = 30

[store]
path = {store}
background_task_frequency_hours = 24
pplns_ttl_days = 7

[stratum]
hostname = \"127.0.0.1\"
start_difficulty = 10000
minimum_difficulty = 100
bootstrap_address = {bootstrap}
# P2Pool's donation goes here: optional, donation = 0 opts out.
donation_address = {donation_address}
zmqpubhashblock = {zmq}
{stratum_extra}network = \"signet\"
version_mask = \"1fffffe0\"
chain = \"bitcoin-cash\"
bitcoin_cash_network = \"{network}\"
wait_for_chain_sync = {wait}
sv2_port = {SV2_PORT}
sv2_authority_public_key = {public}

[bitcoinrpc]
url = {node}

[logging]
file = {log}
console = true
level = \"info\"
stats_dir = {stats}

[api]
hostname = \"127.0.0.1\"
port = {API_PORT}
",
            tag = self.tag,
            tor = self.tor_lines(),
            store = path(&store),
            bootstrap = toml_string(&self.bootstrap_address),
            donation_address = toml_string(donation_address(self.network)),
            zmq = toml_string(&self.zmq),
            stratum_extra = self.stratum_extra(),
            network = self.network.as_str(),
            // With no peers this node is the share chain; waiting for a
            // current chain would keep its ports closed for good.
            wait = !dial.is_empty(),
            public = toml_string(&public),
            node = toml_string(&self.node_url),
            log = path(&logs.join(format!("{}.log", self.network.as_str()))),
            stats = path(&logs.join(format!("stats-{}", self.network.as_str()))),
        ))
    }

    /// The `[network]` lines of a Tor-only plan, each ending in a newline;
    /// empty otherwise. The control password is not here (`environment`).
    fn tor_lines(&self) -> String {
        let Some(tor) = &self.tor else {
            return String::new();
        };
        let mut lines = format!(
            "onlynet = [\"onion\"]\ntor_control = {}\n",
            toml_string(&tor.control)
        );
        if let Some(proxy) = &tor.proxy {
            lines.push_str(&format!("tor_proxy = {}\n", toml_string(proxy)));
        }
        lines
    }

    /// The `[stratum]` lines after the ZMQ address: the
    /// node's P2P port for a node without ZMQ, and the operator's fee,
    /// signature and P2Pool donation. Each line ends with a newline.
    fn stratum_extra(&self) -> String {
        let mut lines = String::new();
        if let Some(address) = &self.node_p2p {
            lines.push_str(&format!(
                "# New blocks come from the node's P2P port (a node without ZMQ notices).\n\
                 node_p2p_address = {}\n",
                toml_string(address)
            ));
        }
        if let Some(operator) = &self.operator {
            lines.push_str(&format!(
                "# P2Pool's own donation, apart from the Pickaxe donation.\ndonation = {}\n",
                operator.donation
            ));
            if let Some((bps, address)) = &operator.fee {
                lines.push_str(&format!(
                    "fee_address = {}\nfee = {bps}\n",
                    toml_string(address)
                ));
            }
            if let Some(signature) = &operator.signature {
                lines.push_str(&format!("pool_signature = {}\n", toml_string(signature)));
            }
        }
        lines
    }

    /// The secrets P2Pool reads from its environment: `P2POOL_` and the
    /// key path with `__` between levels, as P2Pool's config loader and its
    /// tests read them (its sample config's `P2POOL__STRATUM__...` is
    /// ignored, which the live check on 2026-10-19 found).
    pub fn environment(&self) -> Result<Vec<(String, String)>, String> {
        let (_, secret) = authority_texts(&self.authority_secret)?;
        let mut env = vec![(
            "P2POOL_STRATUM__SV2_AUTHORITY_SECRET_KEY".to_owned(),
            secret,
        )];
        let (user, password) = self.login.clone().unwrap_or_default();
        env.push(("P2POOL_BITCOINRPC__USERNAME".into(), user));
        env.push(("P2POOL_BITCOINRPC__PASSWORD".into(), password));
        if let Some(password) = self.tor.as_ref().and_then(|tor| tor.password.clone()) {
            env.push(("P2POOL_NETWORK__TOR_PASSWORD".into(), password));
        }
        Ok(env)
    }

    /// Writes the configuration and returns how to start P2Pool with it.
    pub fn command(&self) -> Result<Command, String> {
        let (config, _, logs) = self.files();
        std::fs::create_dir_all(&logs).map_err(|error| format!("{}: {error}", logs.display()))?;
        super::write_atomically(&config, self.config_toml()?.as_bytes())?;
        Ok(Command {
            program: self.binary.clone(),
            args: vec!["--config".into(), config.display().to_string()],
            env: self.environment()?,
            dir: self.home.clone(),
            learner: (!self.standalone).then(|| {
                super::peers::Learner::new(self.network, &self.settings.peers, &self.home)
            }),
        })
    }
}

/// A TOML basic string.
fn toml_string(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(ch))),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// How to start a child process.
#[derive(Debug, Clone)]
pub struct Command {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub dir: PathBuf,
    /// Keeps the peers P2Pool dials out to for the next start (none when
    /// standalone).
    pub learner: Option<super::peers::Learner>,
}

/// What P2Pool is doing, as its light shows it.
#[derive(Debug, Clone, PartialEq)]
pub enum State {
    Stopped,
    Starting,
    /// Its BCH node is not ready: still syncing, or no block template.
    WaitingForNode(String),
    /// The share chain is behind its peers; miners wait until it is current.
    SyncingShareChain,
    /// The API answers and the SV2 port accepts miners: green.
    Running {
        tip: Option<u64>,
        peers: Option<usize>,
    },
    /// It exited; Pickaxe starts it again after a pause.
    Restarting {
        reason: String,
        in_secs: u64,
    },
}

/// The light colours of Gupaxx's process tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Light {
    Green,
    Yellow,
    Red,
    Grey,
}

impl State {
    pub fn light(&self) -> Light {
        match self {
            Self::Running { .. } => Light::Green,
            Self::Starting | Self::WaitingForNode(_) | Self::SyncingShareChain => Light::Yellow,
            Self::Restarting { .. } => Light::Red,
            Self::Stopped => Light::Grey,
        }
    }

    /// The summary without a countdown, so a line per change, not per second.
    pub fn headline(&self) -> String {
        match self {
            Self::Restarting { reason, .. } => format!("stopped ({reason}); starting again"),
            other => other.summary(),
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    /// One line for screens.
    pub fn summary(&self) -> String {
        match self {
            Self::Stopped => "stopped".into(),
            Self::Starting => "starting".into(),
            Self::WaitingForNode(reason) => format!("waiting for the BCH node: {reason}"),
            Self::SyncingShareChain => "syncing the share chain from its peers".into(),
            Self::Running { tip, peers } => {
                let mut line = "running".to_owned();
                if let Some(tip) = tip {
                    line.push_str(&format!(" · share chain tip {tip}"));
                }
                if let Some(peers) = peers {
                    line.push_str(&format!(
                        " · {peers} peer{}",
                        if *peers == 1 { "" } else { "s" }
                    ));
                }
                line
            }
            Self::Restarting { reason, in_secs } => {
                format!("stopped ({reason}); starting again in {in_secs}s")
            }
        }
    }
}

/// What P2Pool's log said in this run.
#[derive(Debug, Clone, Default)]
pub(crate) struct Seen {
    node_syncing: bool,
    node_failed: Option<String>,
    share_chain_behind: bool,
    sv2_listening: bool,
    template_error: Option<(Instant, String)>,
}

impl Seen {
    /// Notes what one log line says.
    pub(crate) fn line(&mut self, line: &str) {
        if line.contains("Bitcoin node still syncing") {
            self.node_syncing = true;
        } else if let Some((_, error)) = line.split_once("Failed to verify Bitcoin node is ready:")
        {
            self.node_failed = Some(error.trim().to_owned());
        } else if line.contains("Share chain is not current") {
            self.share_chain_behind = true;
            // P2Pool logs this only after its node synced, so the old syncing
            // reason must not stay on the screen while the share chain catches up.
            self.node_syncing = false;
        } else if line.contains("Share chain is current") {
            self.share_chain_behind = false;
        } else if line.contains("Stratum V2 listening on") {
            self.sv2_listening = true;
            self.node_syncing = false;
        } else if let Some((_, error)) = line.split_once("Error polling block template:") {
            self.template_error = Some((Instant::now(), error.trim().to_owned()));
        }
    }
}

/// The largest `/node_status` answer taken.
const NODE_STATUS_LIMIT: usize = 64 << 10;
/// The longest piece of P2Pool's text shown on the screen.
const NODE_TEXT_MAX: usize = 160;

/// The fields of P2Pool's `/node_status` check `bitcoin_node` that the
/// screen needs, with foreign text cleaned and cut to length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NodeCheck {
    pub level: String,
    pub value: String,
    pub detail: String,
    pub message: Option<String>,
}

#[derive(serde::Deserialize)]
struct NodeStatusAnswer {
    #[serde(default)]
    stage: String,
    #[serde(default)]
    checks: Vec<NodeStatusCheck>,
}

#[derive(serde::Deserialize)]
struct NodeStatusCheck {
    name: String,
    #[serde(default)]
    level: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    message: Option<String>,
}

/// P2Pool's text for a line on the screen: colour codes and control
/// characters dropped, trimmed, and cut to [`NODE_TEXT_MAX`] characters.
fn screen_text(text: &str) -> String {
    plain(text)
        .chars()
        .filter(|ch| !ch.is_control())
        .take(NODE_TEXT_MAX)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// The `bitcoin_node` check of a `/node_status` answer; only the fields
/// above are read. The check says why P2Pool waits only while its stage is
/// `waiting_for_bitcoin_node`; in all other stages, and without a stage, it
/// does not name a wait.
fn node_check(body: &[u8]) -> Option<NodeCheck> {
    let answer: NodeStatusAnswer = serde_json::from_slice(body).ok()?;
    if answer.stage != "waiting_for_bitcoin_node" {
        return None;
    }
    let check = answer
        .checks
        .into_iter()
        .find(|check| check.name == "bitcoin_node")?;
    Some(NodeCheck {
        level: screen_text(&check.level),
        value: screen_text(&check.value),
        detail: screen_text(&check.detail),
        message: check.message.as_deref().map(screen_text),
    })
}

/// What P2Pool's API answered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Probe {
    pub api: bool,
    pub tip: Option<u64>,
    pub peers: Option<usize>,
    /// The `bitcoin_node` check from `/node_status`, when `/health` did not
    /// answer 200.
    pub node_check: Option<NodeCheck>,
}

/// Asks P2Pool's API whether it is up, its share-chain tip and its peers,
/// with the addresses of those it dialed out to. When `/health` does not
/// answer 200, asks `/node_status` why.
fn probe(api_port: u16) -> (Probe, Vec<String>) {
    let get = |path: &str, limit: usize| {
        super::http::get(
            &format!("http://127.0.0.1:{api_port}{path}"),
            "application/json",
            limit,
            Duration::from_secs(2),
        )
        .ok()
        .filter(|response| response.status == 200)
    };
    let Some(_) = get("/health", 1 << 20) else {
        let node_check =
            get("/node_status", NODE_STATUS_LIMIT).and_then(|response| node_check(&response.body));
        return (
            Probe {
                node_check,
                ..Probe::default()
            },
            Vec::new(),
        );
    };
    let json = |path: &str| {
        get(path, 1 << 20)
            .and_then(|response| serde_json::from_slice::<serde_json::Value>(&response.body).ok())
    };
    let tip = json("/chain_info").and_then(|info| info["chain_tip_height"].as_u64());
    let peers = json("/peers");
    (
        Probe {
            api: true,
            tip,
            peers: peers
                .as_ref()
                .and_then(|peers| peers.as_array().map(Vec::len)),
            node_check: None,
        },
        peers
            .as_ref()
            .map(super::peers::outbound)
            .unwrap_or_default(),
    )
}

/// The first sentence of `text`, up to and including its full stop, question
/// mark or exclamation mark; all of it when it has none.
fn first_sentence(text: &str) -> &str {
    let end = text
        .char_indices()
        .find(|(_, ch)| matches!(ch, '.' | '?' | '!'))
        .map(|(at, ch)| at + ch.len_utf8());
    match end {
        Some(end) => text[..end].trim(),
        None => text.trim(),
    }
}

/// Why the `bitcoin_node` check keeps P2Pool from working, in one line:
/// its value and the first sentence of its message, or the heights in its
/// detail while it is syncing. `None` when the check is good.
fn waiting_reason(check: &NodeCheck) -> Option<String> {
    if check.level == "good" {
        return None;
    }
    let detail = (!check.detail.is_empty()).then_some(check.detail.as_str());
    let message = check
        .message
        .as_deref()
        .map(first_sentence)
        .filter(|sentence| !sentence.is_empty());
    let reason = match (message, detail) {
        (Some(sentence), _) if !check.value.is_empty() => {
            format!("{}: {sentence}", check.value)
        }
        (Some(sentence), _) => sentence.to_owned(),
        (None, Some(detail)) if check.value.starts_with("Syncing") => {
            format!("{} ({detail})", check.value)
        }
        (None, _) if !check.value.is_empty() => check.value.clone(),
        (None, Some(detail)) => detail.to_owned(),
        (None, None) => "not ready".to_owned(),
    };
    Some(screen_text(&reason))
}

/// The state from what the log said and the API answered.
pub(crate) fn assess(seen: &Seen, probe: &Probe, now: Instant) -> State {
    if let Some((at, error)) = &seen.template_error {
        if now.duration_since(*at) < Duration::from_secs(60) {
            return State::WaitingForNode(format!("no block template ({error})"));
        }
    }
    if seen.sv2_listening && probe.api {
        return State::Running {
            tip: probe.tip,
            peers: probe.peers,
        };
    }
    if let Some(reason) = probe.node_check.as_ref().and_then(waiting_reason) {
        return State::WaitingForNode(reason);
    }
    if seen.node_syncing {
        return State::WaitingForNode("it is still syncing".into());
    }
    if seen.share_chain_behind {
        return State::SyncingShareChain;
    }
    State::Starting
}

/// Removes terminal colour codes from a log line.
fn plain(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else if !ch.is_control() || ch == '\t' {
            out.push(ch);
        }
    }
    out
}

struct Shared {
    state: State,
    log: VecDeque<String>,
    seen: Seen,
    running_since: Option<Instant>,
    restarts: u32,
    /// `/health` answered since the last spawn.
    api_answered: bool,
}

/// Runs P2Pool, starts it again when it exits, and keeps its state.
pub struct Supervisor {
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    restart: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Supervisor {
    /// Starts `command`, reading its state from its output and from its API
    /// on `api_port` (`None`: from its output and process alone).
    pub fn start(command: Command, api_port: Option<u16>) -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            state: State::Starting,
            log: VecDeque::new(),
            seen: Seen::default(),
            running_since: None,
            restarts: 0,
            api_answered: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let restart = Arc::new(AtomicBool::new(false));
        let worker = {
            let (shared, stop, restart) = (shared.clone(), stop.clone(), restart.clone());
            std::thread::Builder::new()
                .name("pickaxe-p2pool".into())
                .spawn(move || supervise(&command, api_port, &shared, &stop, &restart))
                .ok()
        };
        Self {
            shared,
            stop,
            restart,
            worker,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn state(&self) -> State {
        self.lock().state.clone()
    }

    /// How long it has been running (green), if it is.
    pub fn running_for(&self) -> Option<Duration> {
        self.lock().running_since.map(|since| since.elapsed())
    }

    pub fn restarts(&self) -> u32 {
        self.lock().restarts
    }

    /// True once P2Pool's `/health` answered since the last spawn.
    pub fn api_answered(&self) -> bool {
        self.lock().api_answered
    }

    /// The newest `count` lines P2Pool printed, oldest first.
    pub fn log(&self, count: usize) -> Vec<String> {
        let shared = self.lock();
        let skip = shared.log.len().saturating_sub(count);
        shared.log.iter().skip(skip).cloned().collect()
    }

    /// Stops P2Pool and starts it again now.
    pub fn restart(&self) {
        self.restart.store(true, Ordering::SeqCst);
    }

    /// Stops P2Pool and waits for it.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

fn set(shared: &Mutex<Shared>, state: State) {
    let mut shared = lock(shared);
    if state.is_running() {
        shared.running_since.get_or_insert_with(Instant::now);
    } else {
        shared.running_since = None;
    }
    shared.state = state;
}

/// Keeps each line `stream` prints: in the screen's log and in what the
/// log said (`Seen`).
fn read_lines(stream: Box<dyn std::io::Read + Send>, shared: &Mutex<Shared>) {
    let mut reader = std::io::BufReader::new(stream);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let line = plain(String::from_utf8_lossy(&bytes).trim_end());
                if line.is_empty() {
                    continue;
                }
                let mut shared = lock(shared);
                shared.seen.line(&line);
                shared.log.push_back(line);
                while shared.log.len() > LOG_LINES {
                    shared.log.pop_front();
                }
            }
        }
    }
}

/// On Windows, puts `child` in a job object that ends its processes when
/// Pickaxe's last handle to it closes, so P2Pool stops with Pickaxe even
/// when Pickaxe crashes or is closed by force, and frees its ports. (On
/// other systems a forced stop of Pickaxe leaves P2Pool running.)
#[cfg(windows)]
fn tie_to_pickaxe(child: &std::process::Child) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    let job = pickaxe_job(|| {
        // SAFETY: plain Win32 calls with null optional arguments and a
        // zeroed, correctly sized limit structure; the handle is checked.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return 0;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if set == 0 {
                return 0;
            }
            job as usize
        }
    });
    // SAFETY: the job handle lives for the whole process; the child's
    // handle is valid while `child` is.
    job != 0 && unsafe { AssignProcessToJobObject(job as _, child.as_raw_handle() as _) } != 0
}

#[cfg(not(windows))]
fn tie_to_pickaxe(_: &std::process::Child) -> bool {
    false
}

/// The job object every P2Pool joins, made once and never closed: its
/// handle closes only when Pickaxe's process ends.
#[cfg(windows)]
fn pickaxe_job(make: impl FnOnce() -> usize) -> usize {
    static JOB: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *JOB.get_or_init(make)
}

/// Stops `child`: SIGTERM, then a kill when it is still running after
/// `grace`. A child that has already exited returns at once. On Windows it
/// is killed (the job object ends it with Pickaxe anyway).
pub fn terminate(child: &mut std::process::Child, grace: Duration) {
    #[cfg(unix)]
    {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        // SAFETY: `kill` takes a pid and a signal number and touches no
        // memory; the pid is our own live child (not yet waited for).
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
        }
        let until = Instant::now() + grace;
        while Instant::now() < until {
            match child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                _ => return,
            }
        }
    }
    #[cfg(not(unix))]
    let _ = grace;
    let _ = child.kill();
    let _ = child.wait();
}

/// On Linux, asks the kernel to send the child SIGTERM when the thread
/// that forked it ends. That thread is the supervise thread, which lives as
/// long as the child, so the signal arrives when Pickaxe's process ends
/// (also when it is killed by force). Other systems do nothing here.
#[cfg(target_os = "linux")]
fn die_with_pickaxe(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the closure runs between fork and exec and only calls
    // `prctl`, an async-signal-safe syscall; it allocates nothing and takes
    // no lock.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn die_with_pickaxe(_: &mut std::process::Command) {}

fn supervise(
    command: &Command,
    api_port: Option<u16>,
    shared: &Arc<Mutex<Shared>>,
    stop: &AtomicBool,
    restart: &AtomicBool,
) {
    let mut failures = 0usize;
    let mut learned = super::peers::Learned::default();
    while !stop.load(Ordering::SeqCst) {
        restart.store(false, Ordering::SeqCst);
        {
            let mut shared = lock(shared);
            shared.seen = Seen::default();
            shared.api_answered = false;
        }
        set(shared, State::Starting);
        let mut spawn = crate::child_process::command(&command.program);
        spawn
            .args(&command.args)
            .envs(command.env.iter().map(|(key, value)| (key, value)))
            .current_dir(&command.dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        die_with_pickaxe(&mut spawn);
        let spawned = spawn.spawn();
        let mut child = match spawned {
            Ok(child) => {
                tie_to_pickaxe(&child);
                child
            }
            Err(error) => {
                let reason = format!("cannot start {}: {error}", command.program.display());
                if !pause(&reason, &mut failures, shared, stop) {
                    break;
                }
                continue;
            }
        };
        let streams: [Option<Box<dyn std::io::Read + Send>>; 2] = [
            child.stdout.take().map(|out| Box::new(out) as _),
            child.stderr.take().map(|err| Box::new(err) as _),
        ];
        let readers: Vec<_> = streams
            .into_iter()
            .flatten()
            .map(|stream| {
                let shared = Arc::clone(shared);
                std::thread::spawn(move || read_lines(stream, &shared))
            })
            .collect();
        let mut probed: Option<Instant> = None;
        let exit = loop {
            if stop.load(Ordering::SeqCst) {
                terminate(&mut child, STOP_GRACE);
                break None;
            }
            if restart.load(Ordering::SeqCst) {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status.to_string()),
                Ok(None) => {}
                Err(error) => break Some(error.to_string()),
            }
            if probed.is_none_or(|at| at.elapsed() >= Duration::from_secs(2)) {
                probed = Some(Instant::now());
                let (answer, outbound) = api_port.map(probe).unwrap_or_default();
                if answer.api {
                    lock(shared).api_answered = true;
                }
                if let Some(learner) = &command.learner {
                    learner.learn(&outbound, &mut learned);
                }
                let state = assess(&lock(shared).seen, &answer, Instant::now());
                set(shared, state);
                if lock(shared)
                    .running_since
                    .is_some_and(|since| since.elapsed() >= STABLE)
                {
                    failures = 0;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        // Stopped by Pickaxe: the readers end when the pipes close; an
        // exit of its own: wait for its last lines, which say why.
        let Some(exit) = exit else {
            continue;
        };
        for reader in readers {
            let _ = reader.join();
        }
        let reason = {
            let shared = lock(shared);
            match (&shared.seen.node_failed, shared.log.back()) {
                (Some(error), _) => format!("the BCH node is not ready: {error}"),
                (None, Some(line)) => {
                    format!("{exit}: {}", line.chars().take(160).collect::<String>())
                }
                (None, None) => exit,
            }
        };
        if !pause(&reason, &mut failures, shared, stop) {
            break;
        }
    }
    set(shared, State::Stopped);
}

/// Waits before the next start, showing why and for how long; false when
/// stopped meanwhile.
fn pause(reason: &str, failures: &mut usize, shared: &Mutex<Shared>, stop: &AtomicBool) -> bool {
    let delay = RESTART_DELAYS[(*failures).min(RESTART_DELAYS.len() - 1)];
    *failures += 1;
    lock(shared).restarts += 1;
    let until = Instant::now() + Duration::from_secs(delay);
    loop {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        // Whole seconds left, rounded up: exactly 5 s left reads 5, not 6.
        set(
            shared,
            State::Restarting {
                reason: reason.to_owned(),
                in_secs: left.as_secs() + u64::from(left.subsec_nanos() > 0),
            },
        );
        std::thread::sleep(left.min(Duration::from_millis(200)));
    }
}

#[cfg(test)]
mod tests {
    use super::super::ShareChain;
    use super::*;

    fn plan_for(home: &Path, peers: Vec<String>, login: Option<(String, String)>) -> Plan {
        Plan {
            binary: home.join(super::super::release::BINARY),
            tag: "v0.0.1-alpha".into(),
            home: home.to_owned(),
            network: MiningNetwork::Chipnet,
            settings: Settings {
                auto_update: true,
                share_chain: ShareChain::Mini,
                peers,
            },
            node_url: "https://node.example:48332".into(),
            login,
            zmq: "tcp://node.example:28332".into(),
            bootstrap_address: "bchtest:qrzq5f9ltv70u4su7d40agd4nlnp8qlgqcma6x2tvp".into(),
            authority_secret: [7; 32],
            node_p2p: None,
            operator: None,
            standalone: false,
            tor: None,
            dial: OnceLock::new(),
        }
    }

    // What: the operator's fee (basis points and address), P2Pool's own
    // donation and the pool signature reach P2Pool's [stratum] table as
    // set; without them the TOML has none of those lines (P2Pool's
    // defaults). A fee or a donation over the limits of P2Pool is refused
    // before it starts; the signature goes as given, for P2Pool to fit.
    // Look here if: Operator or `stratum_extra` change.
    #[test]
    fn the_operator_sets_the_fee_donation_and_signature_in_p2pools_config() {
        let home = PathBuf::from("/tmp/p2pool");
        let mut plan = dialing(plan_for(&home, vec![], None), &[]);
        let plain = plan.config_toml().unwrap();
        for absent in ["\ndonation =", "fee", "pool_signature", "node_p2p_address"] {
            assert!(!plain.contains(absent), "{absent}:\n{plain}");
        }
        // The donation address is written with or without an operator, so
        // P2Pool's own default donation has somewhere to go.
        assert!(plain.contains(&format!(
            "\ndonation_address = \"{}\"\n",
            crate::donation::bch::CHIPNET_ADDRESS
        )));
        plan.operator = Some(Operator {
            fee: Some((250, "bchtest:pqfeeaddress".into())),
            signature: Some("/MyPool/".into()),
            donation: 50,
        });
        plan.operator.as_ref().unwrap().validate().unwrap();
        let toml = plan.config_toml().unwrap();
        let stratum = toml.split("[stratum]").nth(1).unwrap();
        let stratum = stratum.split("\n[").next().unwrap();
        for expected in [
            "\ndonation = 50\n",
            "\nfee_address = \"bchtest:pqfeeaddress\"\n",
            "\nfee = 250\n",
            "\npool_signature = \"/MyPool/\"\n",
        ] {
            assert!(stratum.contains(expected), "{expected}:\n{toml}");
        }
        // P2Pool's own donation is written even at its default; no fee
        // writes no fee lines.
        plan.operator = Some(Operator::default());
        let toml = plan.config_toml().unwrap();
        assert!(toml.contains("\ndonation = 100\n"));
        assert!(!toml.contains("fee") && !toml.contains("pool_signature"));
        // P2Pool's limits.
        let refused = |operator: Operator| operator.validate().unwrap_err();
        assert!(refused(Operator {
            fee: Some((1001, "bchtest:q".into())),
            ..Operator::default()
        })
        .contains("at most 10%"));
        // P2Pool fits the signature itself, so none is refused here.
        for signature in ["seventeen-bytes!!", "/A Pool Name Longer Than 24/"] {
            Operator {
                signature: Some(signature.into()),
                ..Operator::default()
            }
            .validate()
            .unwrap();
        }
        for donation in [1050, 125] {
            assert!(refused(Operator {
                donation,
                ..Operator::default()
            })
            .contains("0.5 steps"));
        }
    }

    // Knuth and other nodes without ZMQ
    // What: with ZMQ notices off (or none found in bitcoin.conf), the plan
    // no longer refuses: P2Pool hears of blocks on the node's P2P port, by
    // default the node's host with the network's P2P port, and its ZMQ
    // address is one nothing publishes on. With ZMQ there is no P2P line
    // unless --node-p2p sets one.
    // Look here if: `plan()`'s notices or `default_node_p2p` change.
    #[test]
    fn a_node_without_zmq_notices_gives_p2pool_its_p2p_port() {
        let home = super::super::test_dir("no-zmq");
        let installed = super::super::release::Installed {
            tag: "v0.0.1-alpha".into(),
            binary: home.join("p2poolv2"),
            sha256: String::new(),
            installed_at: 0,
            signed: false,
            store_format: None,
            previous: None,
        };
        let mut cfg = RuntimeConfig {
            network: MiningNetwork::Chipnet,
            payout_address: "bchtest:qrzq5f9ltv70u4su7d40agd4nlnp8qlgqcma6x2tvp".into(),
            node_url: Some("http://192.168.1.20:48332".into()),
            node_zmq: NodeZmq::Off,
            ..RuntimeConfig::default()
        };
        let settings = Settings::default();
        let without = dialing(plan(&cfg, &home, &installed, &settings).unwrap(), &[]);
        assert_eq!(without.node_p2p.as_deref(), Some("192.168.1.20:48333"));
        let toml = without.config_toml().unwrap();
        assert!(toml.contains("\nnode_p2p_address = \"192.168.1.20:48333\"\n"));
        assert!(toml.contains(&format!("zmqpubhashblock = \"{UNUSED_ZMQ}\"")));
        cfg.node_zmq = NodeZmq::At("tcp://192.168.1.20:28332".into());
        let with = dialing(plan(&cfg, &home, &installed, &settings).unwrap(), &[]);
        assert_eq!(with.node_p2p, None);
        assert!(!with.config_toml().unwrap().contains("node_p2p_address"));
        // The network's usual P2P port, and IPv6 hosts kept in brackets.
        assert_eq!(
            default_node_p2p("https://[fd7a::5]:8332", MiningNetwork::Mainnet).as_deref(),
            Some("[fd7a::5]:8333")
        );
        assert_eq!(
            validate_node_p2p(" node.lan:8333 ").unwrap(),
            "node.lan:8333"
        );
        validate_node_p2p("[fd7a::5]:48333").unwrap();
        for bad in ["node.lan", "node.lan:0", ":8333", "a b:8333", "[x]:8333"] {
            assert!(validate_node_p2p(bad).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    /// `plan` with its peer check already made: these are what it dials.
    fn dialing(plan: Plan, dial: &[&str]) -> Plan {
        plan.dial
            .set(dial.iter().map(|peer| (*peer).to_owned()).collect())
            .unwrap();
        plan
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |key| {
            pairs
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        }
    }

    // What: PICKAXE_P2POOL_ONLYNET=onion makes a Tor-only plan from the
    // control address, password and proxy; unset it gives none, and any
    // other network is refused.
    // Look here if: tor_only_from_env changes.
    #[test]
    fn tor_only_from_env_reads_onion_control_password_and_proxy() {
        let all = env_of(&[
            ("PICKAXE_P2POOL_ONLYNET", "onion"),
            ("PICKAXE_TOR_CONTROL", "127.0.0.1:9151"),
            ("PICKAXE_TOR_PASSWORD", "secret"),
            ("PICKAXE_PROXY", "socks5h://127.0.0.1:9050"),
        ]);
        assert_eq!(
            tor_only_from_env(all).unwrap(),
            Some(TorOnly {
                control: "127.0.0.1:9151".into(),
                password: Some("secret".into()),
                proxy: Some("127.0.0.1:9050".into()),
            })
        );
        let bare = tor_only_from_env(env_of(&[("PICKAXE_P2POOL_ONLYNET", " Onion ")])).unwrap();
        assert_eq!(
            bare,
            Some(TorOnly {
                control: "127.0.0.1:9051".into(),
                password: None,
                proxy: None,
            })
        );
        assert_eq!(tor_only_from_env(env_of(&[])).unwrap(), None);
        assert_eq!(
            tor_only_from_env(env_of(&[("PICKAXE_P2POOL_ONLYNET", "")])).unwrap(),
            None
        );
        let error = tor_only_from_env(env_of(&[("PICKAXE_P2POOL_ONLYNET", "i2p")])).unwrap_err();
        assert!(error.contains("only onion"), "{error}");
        let error = tor_only_from_env(env_of(&[
            ("PICKAXE_P2POOL_ONLYNET", "onion"),
            ("PICKAXE_PROXY", "http://x:1"),
        ]))
        .unwrap_err();
        assert!(error.contains("PICKAXE_PROXY"), "{error}");
    }

    // What: a Tor-only plan listens on this computer only, writes onlynet
    // and the Tor control and proxy addresses, and passes the control
    // password in the environment, never in the file.
    // Look here if: the [network] table or environment() changes.
    #[test]
    fn a_tor_only_plan_writes_onlynet_and_tor_control_and_keeps_the_password_out_of_the_file() {
        let home = PathBuf::from("/tmp/p2pool");
        let mut plan = dialing(plan_for(&home, vec![], None), &[]);
        plan.tor = Some(TorOnly {
            control: "127.0.0.1:9151".into(),
            password: Some("tor-control-pw".into()),
            proxy: Some("127.0.0.1:9050".into()),
        });
        let toml = plan.config_toml().unwrap();
        for line in [
            "listen_address = \"/ip4/127.0.0.1/tcp/6860\"",
            "onlynet = [\"onion\"]",
            "tor_control = \"127.0.0.1:9151\"",
            "tor_proxy = \"127.0.0.1:9050\"",
        ] {
            assert!(toml.contains(line), "{line}:\n{toml}");
        }
        assert!(!toml.contains("tor-control-pw"), "{toml}");
        assert!(plan.environment().unwrap().contains(&(
            "P2POOL_NETWORK__TOR_PASSWORD".to_owned(),
            "tor-control-pw".to_owned()
        )));
        plan.tor.as_mut().unwrap().proxy = None;
        assert!(!plan.config_toml().unwrap().contains("tor_proxy"));
    }

    // What: a Tor-only plan makes no connection to any peer: the user's
    // peer is listed in dial_peers but its port gets no connection, and the
    // known-peers file is not written.
    // Look here if: Plan::dial_peers or peers::dial_list_unchecked change.
    #[test]
    fn a_tor_only_plan_lists_its_peers_without_connecting_to_them() {
        let home = super::super::test_dir("tor-no-check");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let peer = format!(
            "/ip4/127.0.0.1/tcp/{}",
            listener.local_addr().unwrap().port()
        );
        let mut plan = plan_for(&home, vec![peer.clone()], None);
        plan.tor = Some(TorOnly {
            control: "127.0.0.1:9051".into(),
            password: None,
            proxy: None,
        });
        let toml = plan.config_toml().unwrap();
        assert!(
            toml.contains(&format!("dial_peers = [\"{peer}\"")),
            "{toml}"
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(!super::super::peers::file(plan.network, &home).exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_plan_without_tor_writes_no_onlynet() {
        let home = PathBuf::from("/tmp/p2pool");
        let plan = dialing(plan_for(&home, vec![], None), &[]);
        let toml = plan.config_toml().unwrap();
        for absent in ["onlynet", "tor_control", "tor_proxy"] {
            assert!(!toml.contains(absent), "{absent}:\n{toml}");
        }
        assert!(toml.contains("/ip4/0.0.0.0/tcp/6860"), "{toml}");
        assert!(plan
            .environment()
            .unwrap()
            .iter()
            .all(|(key, _)| key != "P2POOL_NETWORK__TOR_PASSWORD"));
    }

    #[test]
    fn the_config_names_the_node_ports_and_chain_and_keeps_secrets_out() {
        let home = PathBuf::from("C:\\Users\\miner\\Pickaxe\\p2pool");
        let plan = dialing(
            plan_for(&home, vec![], Some(("p2pool".into(), "s3cret".into()))),
            &[],
        );
        let toml = plan.config_toml().unwrap();
        let (public, secret) = authority_texts(&plan.authority_secret).unwrap();
        for expected in [
            "listen_address = \"/ip4/0.0.0.0/tcp/6860\"",
            "dial_peers = []",
            "path = \"C:/Users/miner/Pickaxe/p2pool/store-chipnet-mini.db\"",
            "hostname = \"127.0.0.1\"\nstart_difficulty = 10000",
            "bootstrap_address = \"bchtest:qrzq5f9ltv70u4su7d40agd4nlnp8qlgqcma6x2tvp\"",
            "zmqpubhashblock = \"tcp://node.example:28332\"",
            "chain = \"bitcoin-cash\"",
            "bitcoin_cash_network = \"chipnet\"",
            "wait_for_chain_sync = false",
            "sv2_port = 3361",
            &format!("sv2_authority_public_key = \"{public}\""),
            "url = \"https://node.example:48332\"",
            "file = \"C:/Users/miner/Pickaxe/p2pool/logs/chipnet.log\"",
            "port = 46860",
        ] {
            assert!(toml.contains(expected), "{expected}:\n{toml}");
        }
        assert!(!toml.contains("bch_share_chain"));
        // P2Pool refuses a Stratum V1 `port` in [stratum] and will not start.
        let stratum = toml.split("[stratum]").nth(1).unwrap();
        let stratum = stratum.split("\n[").next().unwrap();
        assert!(
            !stratum.lines().any(|line| line.starts_with("port")),
            "{stratum}"
        );
        assert!(!toml.contains(&secret) && !toml.contains("s3cret") && !toml.contains("p2pool\""));
        let env = plan.environment().unwrap();
        assert!(env.contains(&("P2POOL_STRATUM__SV2_AUTHORITY_SECRET_KEY".into(), secret)));
        assert!(env.contains(&("P2POOL_BITCOINRPC__USERNAME".into(), "p2pool".into())));
        assert!(env.contains(&("P2POOL_BITCOINRPC__PASSWORD".into(), "s3cret".into())));
        // Joining peers waits for their share chain.
        let joined = dialing(
            plan_for(&home, vec!["/ip4/203.0.113.7/tcp/6884".into()], None),
            &["/ip4/203.0.113.7/tcp/6884"],
        )
        .config_toml()
        .unwrap();
        assert!(joined.contains("dial_peers = [\"/ip4/203.0.113.7/tcp/6884\"]"));
        assert!(joined.contains("wait_for_chain_sync = true"));
        assert_eq!(toml_string("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
    }

    #[test]
    fn standalone_listens_on_this_computer_alone_and_linked_dials_its_peers() {
        let home = super::super::test_dir("launch-standalone");
        let yours = "/ip4/203.0.113.7/tcp/6884".to_owned();
        // Standalone: your peers are not dialed, the P2P port is local and
        // nothing waits for peers; P2Pool's peers are not learned either.
        let mut alone = plan_for(&home, vec![yours.clone()], None);
        alone.standalone = true;
        let toml = alone.config_toml().unwrap();
        for expected in [
            "listen_address = \"/ip4/127.0.0.1/tcp/6860\"",
            "dial_peers = []",
            "wait_for_chain_sync = false",
        ] {
            assert!(toml.contains(expected), "{expected}:\n{toml}");
        }
        assert!(alone.dial.get().is_none());
        assert!(alone.command().unwrap().learner.is_none());
        assert!(!super::super::peers::file(MiningNetwork::Chipnet, &home).exists());
        // Linked: the checked list, DNS names as written, on every
        // interface, waiting for the share chain.
        let linked = dialing(
            plan_for(&home, vec![yours.clone()], None),
            &[&yours, "/dns4/pool.example.com/tcp/6884"],
        );
        let toml = linked.config_toml().unwrap();
        for expected in [
            "listen_address = \"/ip4/0.0.0.0/tcp/6860\"",
            "dial_peers = [\"/ip4/203.0.113.7/tcp/6884\", \"/dns4/pool.example.com/tcp/6884\"]",
            "wait_for_chain_sync = true",
        ] {
            assert!(toml.contains(expected), "{expected}:\n{toml}");
        }
        assert!(linked.command().unwrap().learner.is_some());
        // Linked with nothing to dial: its own chain, without waiting.
        let toml = dialing(plan_for(&home, vec![], None), &[])
            .config_toml()
            .unwrap();
        assert!(toml.contains("listen_address = \"/ip4/0.0.0.0/tcp/6860\""));
        assert!(toml.contains("dial_peers = []") && toml.contains("wait_for_chain_sync = false"));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_linked_start_checks_its_peers_once() {
        let home = super::super::test_dir("launch-check");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let yours = format!(
            "/dns4/localhost/tcp/{}",
            listener.local_addr().unwrap().port()
        );
        let mut plan = plan_for(&home, vec![yours.clone()], None);
        // Use Mainnet here so the test only dials the loopback listener without
        // touching live Chipnet seed servers.
        plan.network = MiningNetwork::Mainnet;
        let toml = plan.config_toml().unwrap();
        assert!(toml.contains(&format!("dial_peers = [{}]", toml_string(&yours))));
        assert_eq!(plan.dial.get(), Some(&vec![yours.clone()]));
        // The check was kept for `pickaxe p2pool peers`.
        let kept =
            super::super::peers::load(&super::super::peers::file(MiningNetwork::Mainnet, &home));
        assert_eq!(kept.len(), 1);
        assert!(kept[0].address == yours && kept[0].millis.is_some());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_authority_keys_are_in_the_form_p2pool_reads() {
        let secret = [7u8; 32];
        let (public, secret_text) = authority_texts(&secret).unwrap();
        let public_bytes = stratum_core::bitcoin::base58::decode_check(&public).unwrap();
        assert_eq!(public_bytes.len(), 34);
        assert_eq!(public_bytes[..2], [1, 0]);
        assert_eq!(
            public_bytes[2..],
            crate::stratum_v2::server::authority_public(&secret).unwrap()
        );
        assert_eq!(
            stratum_core::bitcoin::base58::decode_check(&secret_text).unwrap(),
            secret
        );
        let plan = plan_for(Path::new("/tmp/p"), vec![], None);
        assert_eq!(
            plan.device_url().unwrap(),
            format!("stratum2+tcp://127.0.0.1:3361/{public}")
        );
        // No login: empty, so P2Pool's config needs none either.
        assert!(plan
            .environment()
            .unwrap()
            .contains(&("P2POOL_BITCOINRPC__USERNAME".into(), String::new())));
    }

    #[test]
    fn the_light_follows_the_log_and_the_api() {
        let now = Instant::now();
        let up = Probe {
            api: true,
            tip: Some(42),
            peers: Some(1),
            node_check: None,
        };
        let mut seen = Seen::default();
        assert_eq!(assess(&seen, &Probe::default(), now), State::Starting);
        seen.line("2026-10-19 INFO Bitcoin node still syncing, checking again in 30s...");
        assert!(matches!(assess(&seen, &up, now), State::WaitingForNode(_)));
        seen.line(
            "INFO Share chain is not current, waiting before accepting stratum connections...",
        );
        seen.line("INFO Stratum V2 listening on 127.0.0.1:3361");
        assert_eq!(
            assess(&seen, &up, now),
            State::Running {
                tip: Some(42),
                peers: Some(1)
            }
        );
        assert_eq!(assess(&seen, &up, now).light(), Light::Green);
        assert_eq!(
            assess(&seen, &up, now).summary(),
            "running · share chain tip 42 · 1 peer"
        );
        // The API down is not running, whatever the log said.
        assert_eq!(assess(&seen, &Probe::default(), now).light(), Light::Yellow);
        seen.line("ERROR Error polling block template: connection refused");
        let waiting = assess(&seen, &up, now);
        assert!(waiting
            .summary()
            .contains("no block template (connection refused)"));
        assert_eq!(waiting.light(), Light::Yellow);
        assert_eq!(
            assess(&seen, &up, now + Duration::from_secs(61)).light(),
            Light::Green
        );
        seen.line("ERROR Failed to verify Bitcoin node is ready: 401 Unauthorized");
        assert_eq!(seen.node_failed.as_deref(), Some("401 Unauthorized"));
        assert_eq!(
            plain("\u{1b}[32mINFO\u{1b}[0m Share chain is current"),
            "INFO Share chain is current"
        );
        assert_eq!(
            State::Restarting {
                reason: "x".into(),
                in_secs: 5
            }
            .light(),
            Light::Red
        );
    }

    fn http_answer(status: u16, body: &[u8]) -> Vec<u8> {
        let mut answer = format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        answer.extend_from_slice(body);
        answer
    }

    fn node_status_answer(
        level: &str,
        value: &str,
        detail: &str,
        message: Option<&str>,
    ) -> Vec<u8> {
        serde_json::json!({
            "level": level,
            "version": "0.0.1-alpha",
            "as_of": 1_798_500_000u64,
            "uptime_secs": 12,
            "stage": "waiting_for_bitcoin_node",
            "stage_since": 1_798_500_000u64,
            "checks": [{
                "name": "bitcoin_node",
                "label": "BCH node",
                "level": level,
                "value": value,
                "detail": detail,
                "message": message,
                "progress": null
            }],
            "bitcoin_node": {
                "software": "BCHN 29.2.1",
                "blocks": 465000,
                "headers": 930000,
                "initial_block_download": true,
                "verification_progress": 0.299,
                "connections": 8,
                "clock_ahead_secs": 0,
                "unanswered_since": null
            }
        })
        .to_string()
        .into_bytes()
    }

    fn node_status_answer_in_stage(
        stage: Option<&str>,
        level: &str,
        value: &str,
        detail: &str,
        message: Option<&str>,
    ) -> Vec<u8> {
        let mut answer: serde_json::Value =
            serde_json::from_slice(&node_status_answer(level, value, detail, message)).unwrap();
        match stage {
            Some(stage) => answer["stage"] = serde_json::json!(stage),
            None => {
                answer.as_object_mut().unwrap().remove("stage");
            }
        }
        serde_json::to_vec(&answer).unwrap()
    }

    /// A node whose `/health` answers 503 and whose `/node_status` answers
    /// `body` (or a 404 when `body` is `None`).
    fn status_probe(body: Option<&[u8]>) -> (Probe, Vec<String>) {
        let port = super::super::http::tests::serve(vec![
            http_answer(503, b""),
            match body {
                Some(body) => http_answer(200, body),
                None => http_answer(404, b"not found"),
            },
        ]);
        probe(port)
    }

    // What: the five answers of P2Pool's `/node_status` `bitcoin_node` check
    // make P2Pool wait for the BCH node with the value and the first sentence
    // of its message, or the sync heights from its detail.
    // Look here if: the wording of the waiting reason changes.
    #[test]
    fn the_five_node_status_answers_say_why_p2pool_waits() {
        let now = Instant::now();
        let cases: [(&str, &str, &str, Option<&str>, &str); 5] = [
            (
                "notice",
                "No answer",
                "for 2 s",
                Some(
                    "It gives P2Pool no answer. Check that it runs, and that url under \
                     [bitcoinrpc] is right.",
                ),
                "No answer: It gives P2Pool no answer.",
            ),
            (
                "urgent",
                "Login refused",
                "for 5 s",
                Some(
                    "It refuses P2Pool's login. Check username and password under [bitcoinrpc], \
                     and restart P2Pool after changing them.",
                ),
                "Login refused: It refuses P2Pool's login.",
            ),
            (
                "urgent",
                "Out of date",
                "for 2 s",
                Some(
                    "It has switched its RPC off, because its release is too old for the rules of \
                     its network. Update it.",
                ),
                "Out of date: It has switched its RPC off, because its release is too old for the \
                 rules of its network.",
            ),
            (
                "urgent",
                "Wrong chain",
                "BCHN 29.2.1, block 930000, 8 peers",
                Some(
                    "The node in [bitcoinrpc] is on chain \"chip\", but bitcoin_cash_network = \
                     \"regtest\" needs a node on chain \"regtest\". Point [bitcoinrpc] at a node \
                     on Bitcoin Cash regtest, or set bitcoin_cash_network to the node's network.",
                ),
                "Wrong chain: The node in [bitcoinrpc] is on chain \"chip\", but \
                 bitcoin_cash_network = \"regtest\" needs a node on chain \"regtest\".",
            ),
            (
                "notice",
                "Syncing, 29.9%",
                "block 465000 of 930000",
                None,
                "Syncing, 29.9% (block 465000 of 930000)",
            ),
        ];
        for (level, value, detail, message, expected) in cases {
            let body = node_status_answer(level, value, detail, message);
            let (answer, _) = status_probe(Some(&body));
            let state = assess(&Seen::default(), &answer, now);
            assert_eq!(state, State::WaitingForNode(expected.to_owned()));
            assert_eq!(
                state.summary(),
                format!("waiting for the BCH node: {expected}")
            );
        }
    }

    // What: the `bitcoin_node` check only explains a wait in the stage that
    // waits for the node; in every other stage, or without a stage, the log
    // lines decide.
    // Look here if: P2Pool's start stages or `/node_status` change.
    #[test]
    fn only_the_waiting_for_bitcoin_node_stage_uses_the_bitcoin_node_check() {
        let now = Instant::now();
        let message = "It gives P2Pool no answer. Check that it runs, and that url under [bitcoinrpc] is right.";
        for stage in [
            Some("opening_store"),
            Some("starting_services"),
            Some("running"),
            None,
        ] {
            let body =
                node_status_answer_in_stage(stage, "notice", "No answer", "for 2 s", Some(message));
            let (answer, _) = status_probe(Some(&body));
            assert!(answer.node_check.is_none(), "{stage:?}");
            assert_eq!(
                assess(&Seen::default(), &answer, now),
                State::Starting,
                "{stage:?}"
            );
        }
        let body = node_status_answer_in_stage(
            Some("waiting_for_bitcoin_node"),
            "notice",
            "No answer",
            "for 2 s",
            Some(message),
        );
        let (answer, _) = status_probe(Some(&body));
        assert_eq!(
            assess(&Seen::default(), &answer, now),
            State::WaitingForNode("No answer: It gives P2Pool no answer.".into())
        );
    }

    // What: P2Pool logs the share chain line only once its node has synced,
    // so it ends the old syncing wait and lets the share chain state show.
    // Look here if: the order of P2Pool's syncing and share chain lines changes.
    #[test]
    fn the_share_chain_line_ends_the_syncing_wait() {
        let now = Instant::now();
        let api = Probe {
            api: true,
            ..Probe::default()
        };
        let mut seen = Seen::default();
        seen.line("2026-10-19 INFO Bitcoin node still syncing, checking again in 30s...");
        assert_eq!(
            assess(&seen, &api, now),
            State::WaitingForNode("it is still syncing".into())
        );
        seen.line(
            "INFO Share chain is not current, waiting before accepting stratum connections...",
        );
        assert_eq!(assess(&seen, &api, now), State::SyncingShareChain);
    }

    #[test]
    fn a_good_bitcoin_node_check_is_not_waiting() {
        let body = node_status_answer("good", "Synced", "BCHN 29.2.1, block 930000, 8 peers", None);
        let (answer, _) = status_probe(Some(&body));
        assert_eq!(
            answer.node_check.as_ref().map(|check| check.level.as_str()),
            Some("good")
        );
        assert_eq!(
            assess(&Seen::default(), &answer, Instant::now()),
            State::Starting
        );
    }

    #[test]
    fn an_answer_without_the_bitcoin_node_check_does_not_wait() {
        let body = serde_json::json!({
            "level": "notice",
            "checks": [{
                "name": "share_chain",
                "label": "Share chain",
                "level": "notice",
                "value": "No shares yet",
                "detail": "",
                "message": null,
                "progress": null
            }]
        })
        .to_string();
        let (answer, _) = status_probe(Some(body.as_bytes()));
        assert!(answer.node_check.is_none());
        assert_eq!(
            assess(&Seen::default(), &answer, Instant::now()),
            State::Starting
        );
    }

    #[test]
    fn an_answer_that_is_no_json_does_not_wait() {
        let (answer, _) = status_probe(Some(b"not json"));
        assert!(answer.node_check.is_none());
        assert_eq!(
            assess(&Seen::default(), &answer, Instant::now()),
            State::Starting
        );
    }

    #[test]
    fn an_answer_that_is_too_long_is_not_read() {
        let body = serde_json::json!({
            "checks": [{
                "name": "bitcoin_node",
                "label": "BCH node",
                "level": "urgent",
                "value": "No answer",
                "detail": "",
                "message": null,
                "progress": null
            }],
            "padding": "x".repeat(NODE_STATUS_LIMIT)
        })
        .to_string();
        assert!(body.len() > NODE_STATUS_LIMIT);
        let (answer, _) = status_probe(Some(body.as_bytes()));
        assert!(answer.node_check.is_none());
        assert_eq!(
            assess(&Seen::default(), &answer, Instant::now()),
            State::Starting
        );
    }

    #[test]
    fn node_status_text_is_cleaned_and_cut_for_the_screen() {
        let long = format!("It {}. Check later.", "x".repeat(300));
        let body = node_status_answer(
            "notice",
            "Bad\u{1b}[31m\u{7} \tvalue",
            "block 1 of 2",
            Some(&long),
        );
        let (answer, _) = status_probe(Some(&body));
        let check = answer.node_check.unwrap();
        assert_eq!(check.value, "Bad value");
        let reason = waiting_reason(&check).unwrap();
        assert!(reason.chars().count() <= NODE_TEXT_MAX);
        assert!(!reason.chars().any(char::is_control));
        assert!(reason.starts_with("Bad value: It "));
    }

    // What: a P2Pool that does not know `/node_status` (404) keeps the two
    // old log lines as the reason on the screen.
    // Look here if: the old log lines or the 404 fallback change.
    #[test]
    fn a_404_keeps_the_two_old_log_lines_working() {
        let now = Instant::now();
        let (answer, _) = status_probe(None);
        assert!(answer.node_check.is_none());
        let mut seen = Seen::default();
        seen.line("2026-10-19 INFO Bitcoin node still syncing, checking again in 30s...");
        assert_eq!(
            assess(&seen, &answer, now),
            State::WaitingForNode("it is still syncing".into())
        );
        let (answer, _) = status_probe(None);
        assert!(answer.node_check.is_none());
        let mut seen = Seen::default();
        seen.line("ERROR Failed to verify Bitcoin node is ready: 401 Unauthorized");
        assert_eq!(seen.node_failed.as_deref(), Some("401 Unauthorized"));
        assert_eq!(assess(&seen, &answer, now), State::Starting);
    }

    const FAKE: &str = "PICKAXE_TEST_FAKE_P2POOL";

    /// Not a test of its own: the stand-in P2Pool of the supervisor tests,
    /// this test binary run again with `FAKE` set. It prints its lines,
    /// then exits with 3 or keeps running, and starts fast on every system
    /// (PowerShell took over 20 s to start on CI's Windows runners).
    #[test]
    fn fake_p2pool() {
        let Ok(spec) = std::env::var(FAKE) else {
            return;
        };
        let (mode, lines) = spec.split_once('\n').unwrap_or((spec.as_str(), ""));
        // The runner's "test ... " has no line end yet.
        println!();
        for line in lines.lines() {
            println!("{line}");
        }
        use std::io::Write;
        let _ = std::io::stdout().flush();
        if mode == "exit" {
            std::process::exit(3);
        }
        std::thread::sleep(Duration::from_secs(30));
    }

    /// One process (as P2Pool is) that prints `lines` and then exits, or
    /// keeps running.
    fn script(lines: &[&str], keep_running: bool) -> Command {
        let mut spec = if keep_running { "run" } else { "exit" }.to_owned();
        for line in lines {
            spec.push('\n');
            spec.push_str(line);
        }
        Command {
            program: std::env::current_exe().unwrap(),
            args: vec![
                "--exact".into(),
                "p2pool::launch::tests::fake_p2pool".into(),
                "--nocapture".into(),
                "--test-threads=1".into(),
            ],
            env: vec![(FAKE.into(), spec)],
            dir: std::env::temp_dir(),
            learner: None,
        }
    }

    fn wait_for(supervisor: &Supervisor, what: &str, test: impl Fn(&State) -> bool) -> State {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let state = supervisor.state();
            if test(&state) {
                return state;
            }
            assert!(Instant::now() < deadline, "{what}: still {state:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_p2pool_joins_the_job_that_ends_with_pickaxe() {
        use std::os::windows::io::AsRawHandle;
        let command = script(&[], true);
        let mut child = crate::child_process::command(&command.program)
            .args(&command.args)
            .envs(command.env.iter().map(|(key, value)| (key, value)))
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        assert!(tie_to_pickaxe(&child));
        let job = pickaxe_job(|| 0);
        assert_ne!(job, 0);
        let mut inside = 0;
        // SAFETY: valid process and job handles and an out-parameter.
        let asked = unsafe {
            windows_sys::Win32::System::JobObjects::IsProcessInJob(
                child.as_raw_handle() as _,
                job as _,
                &mut inside,
            )
        };
        let _ = child.kill();
        let _ = child.wait();
        assert!(asked != 0 && inside != 0);
    }

    #[test]
    fn an_exiting_node_is_started_again_after_a_pause_and_says_why() {
        let supervisor = Supervisor::start(
            script(
                &["Failed to verify Bitcoin node is ready: no answer"],
                false,
            ),
            None,
        );
        let state = wait_for(&supervisor, "a restart", |state| {
            matches!(state, State::Restarting { .. })
        });
        let State::Restarting { reason, in_secs } = state else {
            unreachable!()
        };
        assert_eq!(reason, "the BCH node is not ready: no answer");
        assert!((1..=5).contains(&in_secs), "{in_secs}");
        assert_eq!(supervisor.restarts(), 1);
        // The test runner's own "running 1 test" line comes first.
        assert_eq!(
            supervisor.log(5).last().map(String::as_str),
            Some("Failed to verify Bitcoin node is ready: no answer")
        );
        supervisor.stop();
    }

    #[test]
    fn a_node_whose_api_answers_after_sv2_opens_is_green_and_stops_on_request() {
        let peers = r#"[{"peer_id": "12D3KooWX", "address": "/ip4/203.0.113.9/tcp/6884/p2p/12D3KooWX", "direction": "Outbound", "connected_secs": 3}]"#;
        let port = super::super::http::tests::serve(
            (0..30)
                .flat_map(|_| {
                    [
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK".to_vec(),
                        b"HTTP/1.1 200 OK\r\nContent-Length: 26\r\n\r\n{\"chain_tip_height\": 1234}"
                            .to_vec(),
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{peers}",
                            peers.len()
                        )
                        .into_bytes(),
                    ]
                })
                .collect(),
        );
        let home = super::super::test_dir("launch-learn");
        let mut command = script(&["Stratum V2 listening on 127.0.0.1:3361"], true);
        command.learner = Some(super::super::peers::Learner::new(
            MiningNetwork::Chipnet,
            &[],
            &home,
        ));
        let supervisor = Supervisor::start(command, Some(port));
        let state = wait_for(&supervisor, "green", State::is_running);
        assert_eq!(
            state,
            State::Running {
                tip: Some(1234),
                peers: Some(1)
            }
        );
        assert!(supervisor.running_for().is_some());
        // The peer it dialed out to is kept for the next start.
        let kept =
            super::super::peers::load(&super::super::peers::file(MiningNetwork::Chipnet, &home));
        assert_eq!(kept.len(), 1);
        assert!(kept[0].learned && kept[0].address == "/ip4/203.0.113.9/tcp/6884");
        let started = Instant::now();
        supervisor.stop();
        assert!(started.elapsed() < Duration::from_secs(5));
        std::fs::remove_dir_all(home).unwrap();
    }
}
