//! SV1 firmware adapter over the same authenticated SV2 server. It translates
//! jobs and shares using SRI; it never constructs payouts or accepts a share
//! without the upstream validator. Plain SV1 belongs on a trusted mining LAN.
//!
//! The upstream can also be a remote SV2 pool (`Upstream::remote`): another
//! Pickaxe server, or a BCH SV2 pool such as SoloFury or LoneStrike's stack,
//! so SV1 firmware mines there over an encrypted, pinned link with no local
//! node. A pool may acknowledge shares in batches, so in that mode firmware
//! gets its reply once the adapter has checked and forwarded a share, and the
//! adapter counts the pool's verdicts on the workers page itself.

use super::{
    channel::MAX_ACTIVE_JOBS,
    chunks::Sequences,
    coinbase_limit::{self, Device, Devices},
    extensions::{
        negotiation_wait, ungranted, ExtensionMessage, NewExtendedMiningJobCoinbaseSuffix,
        RequestExtensions, RequestExtensionsError, RequestExtensionsSuccess, LARGE_TEMPLATES,
        MERGE_DISCLOSURE, NEGOTIATION, NEW_EXTENDED_MINING_JOB_COINBASE_SUFFIX,
        REQUEST_EXTENSIONS_ERROR, REQUEST_EXTENSIONS_SUCCESS,
    },
    server::{ServerStats, WorkSplit},
    telemetry::ShareEvent,
    template::MAX_TX_SIZE,
    transport::{Limits, Receiver, Sender, Session},
    wire::encoded,
    work_allocation::WorkAllocation,
};
use crate::donation::bch::BchDonation;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, RwLock,
    },
    thread,
    time::{Duration, Instant},
};
use stratum_core::{
    binary_sv2,
    bitcoin::Target,
    codec_sv2::SerializedFrame,
    common_messages_sv2::{
        Protocol, SetupConnection, SetupConnectionSuccess, MESSAGE_TYPE_RECONNECT,
    },
    mining_sv2::*,
    stratum_translation::{sv1_to_sv2, sv2_to_sv1},
    sv1_api::{self as v1, json_rpc::Message, utils::HexU32Be},
};

const VERSION_MASK: u32 = 0x1fffe000;
/// The longest line taken from firmware.
const MAX_LINE: usize = 64 * 1024;
/// The longest line sent to firmware.
// What: a mining.notify of the largest coinbase (two hex digits a byte), 255
// merkle branches of 67 bytes, and its other fields.
// Why: CHIP-2026-12, "Stratum V1 Translator Proxies" rules 1 and 3: such a
// line passes 2,000,000 bytes and must not be cut or refused here.
// Look here if: a device's session ends with "SV1 reply too large".
pub(super) const MAX_NOTIFY_LINE: usize = 2 * MAX_TX_SIZE as usize + 255 * 67 + 4096;
/// Why a session with an upstream that breaks the negotiation ends.
const UNGRANTED: &str = "the server sent a frame of an extension it did not grant";
const MAX_PENDING: usize = 64;
const DEADLINE: Duration = Duration::from_secs(10);
/// A remote pool's verdict on a share is counted if it arrives within this
/// time; later or missing verdicts are dropped without closing the device.
const REMOTE_VERDICT: Duration = Duration::from_secs(120);
/// Donation shares in a row the pool refuses, or never answers
/// within `REMOTE_VERDICT`, before the adapter stops donating at that pool.
pub(super) const DONATION_REFUSALS: u32 = 8;
/// The rate a device declares when its channel opens at a remote pool, which
/// sets the pool's first difficulty: 1 TH/s, about one Bitaxe. Pools then
/// adjust it from the shares.
const REMOTE_NOMINAL_HASHRATE: f32 = 1e12;

/// The nominal hashrate a channel declares at a remote pool: the start
/// difficulty, in hashes a second, or 1 TH/s without one configured.
// What: a pool turns a declared rate into its first difficulty with
// `rate / (2^32 * TARGET_DRR)` (0.3) rounded to an integer, so the rate
// meaning `difficulty` is `difficulty * 2^32 * 0.3`. It is built here
// exactly, in integers (`* 12_884_901_888 / 10`, rounded up), and cast to
// the f32 the wire carries with one upward step when the cast landed below
// it: a rate under the exact one makes the pool's own rounding land under
// the start difficulty.
// Why: the 1 TH/s every channel used would start a device needing a far
// harder share than the configured difficulty asks for.
// Look here if: translated devices start at a difficulty other than the
// configured one; the pool's own minimum and maximum still apply, and the
// channel's open clamps the granted target as well.
fn nominal_hashrate(start_difficulty: Option<u64>) -> f32 {
    let Some(difficulty) = start_difficulty else {
        return REMOTE_NOMINAL_HASHRATE;
    };
    let hashes = (u128::from(difficulty) * 12_884_901_888u128).div_ceil(10);
    let rate = hashes as f32;
    // The cast rounds to nearest: one step up when it landed below the
    // exact rate (a step is then at least the half ULP it fell short by).
    if (rate as u128) < hashes {
        rate.next_up()
    } else {
        rate
    }
}
/// At a remote pool the adapter owns the device's extranonce: extranonce1 is
/// four bytes it picks and extranonce2 the next four the device rolls,
/// together the channel's eight miner bytes, while the pool's channel prefix
/// (and zero padding, should a pool grant more) goes into the coinbase part
/// the device receives. One device session can then mine on its own channel
/// or the donation's channel at the same pool by job alone.
const POOL_EXTRANONCE1: usize = 4;
const POOL_EXTRANONCE2: usize = 4;
/// SV1 job numbers of the donation channel's jobs: the pool's number with the
/// top bit set, so the two channels' numbers never meet.
const DONATION_JOBS: u32 = 0x8000_0000;
/// The request ID that opens the donation channel.
const DONATION_REQUEST: u32 = 2;
/// The request ID that opens the device's channel once more, naming how long
/// a coinbase the device reads.
const LIMIT_REQUEST: u32 = 3;
/// What the workers page says once the device was given one of this server's
/// own jobs that is longer than it is known to read.
const LONG_JOBS: &str = "the P2Pool node sent a job longer than the device may read";
/// What the workers page says when the pool refuses that channel, or opens
/// one that cannot carry a device.
const LIMIT_UNUSABLE: &str = "the pool did not take the device's coinbase length";
/// How long the device waits for the answer to it before it mines on its
/// first channel meanwhile. A P2Pool node answers at once.
const LIMIT_WAIT: Duration = Duration::from_secs(3);

/// Where the BCH donation's work goes at a remote pool: a second channel at
/// the same pool under the donation address, for the donation's share of
/// mining work (accepted shares weighted by difficulty). The
/// rate is the Advanced setting, read live.
#[derive(Clone, Debug)]
pub struct DonationRoute {
    pub identity: String,
    pub rate: Arc<RwLock<BchDonation>>,
    /// The identity asked for once if the pool refuses
    /// `identity`: BCH P2Pool nodes differ in whether each miner names a
    /// share address (`,p2p=`).
    pub fallback: Option<String>,
}

impl DonationRoute {
    /// The route at a P2Pool node that needs each miner's share
    /// address, once the device's own channel needed one: the donation names
    /// its share address too, with the bare address as its fallback.
    fn naming_share(&self) -> Self {
        match crate::tx::p2pool_share_address(&self.identity) {
            Ok(share) if !self.identity.contains(",p2p=") => Self {
                identity: format!("{},p2p={share}", self.identity),
                rate: self.rate.clone(),
                fallback: Some(self.identity.clone()),
            },
            _ => self.clone(),
        }
    }

    pub(super) fn rate(&self) -> BchDonation {
        *self
            .rate
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// How long the preferred source must serve devices before
/// sessions on a fallback pool end, so devices come back to it.
pub const RETURN_AFTER: Duration = Duration::from_secs(30);

/// The source devices should mine on whenever it can serve them: this
/// server's own listener, on the miner's node or under its Job Declaration
/// plan. The server marks it; sessions at a fallback pool watch it.
#[derive(Debug)]
pub struct Preferred {
    healthy_since: Mutex<Option<Instant>>,
    /// Since when it has served no work, if it is down.
    down_since: Mutex<Option<Instant>>,
    return_after: Duration,
    /// Sessions at a fallback pool now (`Preferred::away`).
    away: AtomicUsize,
}

/// One session at a fallback pool, counted while it lives.
pub struct Away<'a>(&'a Preferred);

impl Drop for Away<'_> {
    fn drop(&mut self) {
        self.0.away.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Default for Preferred {
    fn default() -> Self {
        Self::with_return_after(RETURN_AFTER)
    }
}

impl Preferred {
    /// A preferred source that devices return to once it has served for
    /// `return_after` (shorter in tests).
    pub fn with_return_after(return_after: Duration) -> Self {
        Self {
            healthy_since: Mutex::new(None),
            down_since: Mutex::new(None),
            return_after,
            away: AtomicUsize::new(0),
        }
    }

    /// Counts a session at a fallback pool until the guard is dropped.
    pub fn away(&self) -> Away<'_> {
        self.away.fetch_add(1, Ordering::Relaxed);
        Away(self)
    }

    /// Whether some session is at a fallback pool now.
    fn anyone_away(&self) -> bool {
        self.away.load(Ordering::Relaxed) > 0
    }

    /// Marks whether the source can serve devices now.
    pub fn set(&self, healthy: bool, now: Instant) {
        if let Ok(mut since) = self.healthy_since.lock() {
            match (healthy, *since) {
                (true, None) => *since = Some(now),
                (false, Some(_)) => *since = None,
                _ => (),
            }
        }
        if let Ok(mut down) = self.down_since.lock() {
            match (healthy, *down) {
                (false, None) => *down = Some(now),
                (true, Some(_)) => *down = None,
                _ => (),
            }
        }
    }

    /// Whether the source has served no work for the
    /// solo fallback's grace (`server::TEMPLATE_RECOVERY_GRACE`): devices
    /// then leave it and skip it for the fallback pools. Never before it
    /// was first marked.
    pub fn down(&self, now: Instant) -> bool {
        self.down_since
            .lock()
            .ok()
            .and_then(|since| *since)
            .is_some_and(|since| {
                now.saturating_duration_since(since) >= super::server::TEMPLATE_RECOVERY_GRACE
            })
    }

    /// Whether devices on a fallback pool should come back: the source has
    /// served without a break for `return_after`.
    pub fn should_return(&self, now: Instant) -> bool {
        self.healthy_since
            .lock()
            .ok()
            .and_then(|since| *since)
            .is_some_and(|since| now.saturating_duration_since(since) >= self.return_after)
    }
}

/// Where the adapter takes its work from.
#[derive(Clone, Debug)]
pub struct Upstream {
    /// `host:port`, resolved at each connection.
    pub address: String,
    /// The upstream's authority public key; the Noise handshake pins it.
    pub authority: [u8; 32],
    /// The identity each channel opens with: the pool account or payout
    /// address at a remote pool. Never printed.
    pub identity: String,
    /// A remote pool rather than this server's own SV2 listener.
    pub remote: bool,
    /// Where the donation's work goes at this pool.
    pub donation: Option<DonationRoute>,
    /// This server's own listener running a public pool, where
    /// a device's channel opens at authorize under the device's username.
    pub public: bool,
    /// A fallback pool's preferred source: sessions here end
    /// once it can serve devices again (`Preferred::should_return`).
    pub prefer: Option<Arc<Preferred>>,
    /// This server mines a token that fixes the version slot.
    pub fixed_version: bool,
    /// Each device's channel opens at authorize under its
    /// miner's own login (`miner_login`), never under `identity`, which
    /// then only names the donation's form.
    pub miners: Option<MinerLogins>,
    /// This upstream is the preferred source itself (your
    /// own P2Pool node): devices leave it, and skip it, once it has served
    /// no work for the grace (`Preferred::down`).
    pub serving: Option<Arc<Preferred>>,
    /// This upstream is the first --upstream and the later ones are its
    /// fallbacks: a failed open here marks it down, and `watch_primary`
    /// marks whether it answers while a device is at a fallback.
    pub primary: Option<Arc<Preferred>>,
    /// The difficulty translated devices start at, when one is
    /// configured (`--start-difficulty`): the rate each channel declares
    /// derives from it, and the granted target is clamped to it once, at
    /// the channel's open. `None` keeps the pool's own first difficulty.
    pub start_difficulty: Option<u64>,
    /// This server's own listener while its jobs are declared at P2Pool:
    /// where each device says how long a coinbase it reads (`Reads`).
    pub devices: Option<Devices>,
}

// One upstream channel per miner identity
// What: at a Non-custodial Pool (your own P2Pool with --public) each
// device's channel at P2Pool opens at authorize under its miner's own
// payout, `<payout>[.worker],p2p=<share address>` (the share address of
// that payout's key, as the server's own identity is built), never the
// owner's. A payout P2Pool cannot pay (a p address, or none) is refused at
// authorize with the reason. The login's `,donation=` is the miner's
// Pickaxe donation (the pool's setting otherwise) and never reaches
// P2Pool, whose own donation is the operator's setting. At a fallback pool
// the identity is `<payout>[.worker]`.
// Why: P2Pool pays each share's owner; under the owner's identity every
// miner's work would pay the owner.
// Look here if: a Pool-mode device mines for the wrong address, or a q
// address is refused.
/// How devices' logins become identities upstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MinerLogins {
    pub network: crate::config::MiningNetwork,
    /// The upstream is BCH P2Pool: the identity names the share address.
    pub p2pool: bool,
}

/// A miner's identity upstream and the Pickaxe donation
/// their login chose, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MinerLogin {
    pub identity: String,
    /// The payout, with its network prefix.
    pub payout: String,
    pub donation: Option<BchDonation>,
}

/// The reason a payout P2Pool cannot pay is refused.
pub const P2PKH_ONLY: &str =
    "P2Pool pays shares to a key: the username must be a P2PKH (q) address on this network";

/// The upstream identity of a device's `username`
/// (`<payout>[.worker][,options]`): the payout read as a public pool reads
/// it (`payout::identity_login`, which also reads its donation choice).
pub fn miner_login(logins: MinerLogins, username: &str) -> Result<MinerLogin, String> {
    let login = super::payout::identity_login(logins.network, username)?;
    let (user, options) = username
        .trim()
        .split_once(',')
        .unwrap_or((username.trim(), ""));
    let identity = match user.trim().split_once('.') {
        Some((_, worker)) if !worker.is_empty() => format!("{}.{worker}", login.payout),
        _ => login.payout.clone(),
    };
    if !logins.p2pool {
        return Ok(MinerLogin {
            identity,
            payout: login.payout,
            donation: login.donation,
        });
    }
    let share = crate::tx::p2pool_share_address(&login.payout).map_err(|_| P2PKH_ONLY)?;
    if options
        .split(',')
        .filter_map(|option| option.trim().strip_prefix("p2p="))
        .any(|given| given.trim() != share)
    {
        return Err(
            "p2p= must be your payout's own share address; leave it out and the pool adds it"
                .into(),
        );
    }
    // A length the miner names is theirs; the adapter adds one for a Stratum
    // V1 device that names none.
    let identity = format!("{identity},p2p={share}");
    let identity = match coinbase_limit::named(username)? {
        Some(bytes) => {
            coinbase_limit::naming(&identity, bytes).ok_or("the login is too long for P2Pool")?
        }
        None => identity,
    };
    Ok(MinerLogin {
        identity,
        payout: login.payout,
        donation: login.donation,
    })
}

/// Why a session at your own P2Pool node ends, or skips
/// it: the solo server's own reason, so the workers page reads the same.
const NOT_SERVING: &str = "template source unavailable; reconnect when healthy";
/// A login refused at authorize, on the workers page.
const REFUSED_LOGIN: &str = "login refused";

/// The identity the adapter's channels open with at this
/// server's own listener; not a worker name.
pub(crate) const LOCAL_IDENTITY: &str = "sv1-device";

impl Upstream {
    /// This server's own SV2 listener.
    pub fn local(address: SocketAddr, authority: [u8; 32]) -> Self {
        Self {
            address: address.to_string(),
            authority,
            identity: LOCAL_IDENTITY.into(),
            remote: false,
            donation: None,
            public: false,
            prefer: None,
            fixed_version: false,
            miners: None,
            serving: None,
            primary: None,
            start_difficulty: None,
            devices: None,
        }
    }

    /// See `devices`.
    pub fn with_devices(self, devices: Option<Devices>) -> Self {
        Self { devices, ..self }
    }

    /// Whether devices leave this upstream now, or skip
    /// it: it is the preferred source and has served no work for the grace.
    pub fn down(&self, now: Instant) -> bool {
        self.serving
            .as_ref()
            .is_some_and(|serving| serving.down(now))
    }

    /// A failed open at the first --upstream: it is down until
    /// `watch_primary` has reached it for the return time again.
    pub fn mark_failed(&self) {
        if let Some(primary) = &self.primary {
            primary.set(false, Instant::now());
        }
    }

    /// This server's own listener running a public pool.
    pub fn local_public(address: SocketAddr, authority: [u8; 32]) -> Self {
        Self {
            public: true,
            ..Self::local(address, authority)
        }
    }

    /// The same upstream, mining a token that fixes the
    /// version slot when `fixed`.
    pub fn with_fixed_version(self, fixed: bool) -> Self {
        Self {
            fixed_version: fixed,
            ..self
        }
    }

    /// The host part of `address`, for the SV2 setup message.
    fn host(&self) -> &str {
        self.address
            .rsplit_once(':')
            .map_or(self.address.as_str(), |(host, _)| host)
            .trim_start_matches('[')
            .trim_end_matches(']')
    }
}

/// All validation and block submission still pass through the pinned SV2
/// connection, including connections from older SV1-only ASIC firmware.
/// Each device takes the first of `upstreams` that opens a channel for it:
/// this server's own listener, or remote pools in failover order.
pub fn run(
    listener: TcpListener,
    upstreams: Vec<Upstream>,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<ServerStats>>,
) -> Result<(), String> {
    let upstreams: Arc<[Upstream]> = upstreams.into();
    listener
        .set_nonblocking(true)
        .map_err(|_| "cannot configure SV1 listener")?;
    let mut devices: Vec<thread::JoinHandle<()>> = Vec::new();
    let result = (|| {
        while !stop.load(Ordering::Relaxed) {
            let mut active = Vec::new();
            for worker in devices.drain(..) {
                if worker.is_finished() {
                    let _ = worker.join();
                } else {
                    active.push(worker);
                }
            }
            devices = active;
            match listener.accept() {
                Ok((stream, _)) if devices.len() < 64 => {
                    // On Windows an accepted socket inherits the listener's
                    // non-blocking mode, so reads and writes would fail at
                    // once instead of waiting out their timeouts; Linux does
                    // not inherit it. Blocking again here makes both alike.
                    if stream.set_nonblocking(false).is_err() {
                        continue;
                    }
                    let stop = stop.clone();
                    let stats = stats.clone();
                    let upstreams = upstreams.clone();
                    devices.push(thread::spawn(move || {
                        let _ = serve(stream, &upstreams, &stop, &stats);
                    }));
                }
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20))
                }
                Err(_) => return Err("SV1 listener failed".into()),
            }
        }
        Ok(())
    })();
    // A listener failure stops the entire service rather than leaving the UI
    // claiming an unavailable firmware endpoint is healthy.
    stop.store(true, Ordering::Relaxed);
    for worker in devices {
        let _ = worker.join();
    }
    result
}

// Back to the first --upstream
// What: with two or more --upstream pools, the first is the one devices
// prefer. A device that took a later pool (the first failed to open, which
// marks it down) has its session there end once the first has answered a
// Noise handshake, pinned to its key, for 30 s without a break; the
// firmware reconnects and takes the first pool again. The first pool is
// only tried while some device is at a later one, every third of the
// return time (10 s in use).
// Why: --upstream was failover order at connect time only, so a device
// stayed at the backup pool after a restart of the first one until it
// reconnected by itself, which could be days.
// Look here if: devices stay at a backup --upstream while the first
// answers, bounce between them every 30 s (the first answers the
// handshake but refuses the setup or the channel), or the first pool logs
// a handshake every 10 s while no device is at a backup.
/// Marks whether the first of `upstreams` answers while a device is at a
/// later one; `None` when it is no `primary` (`Upstream::primary`).
pub fn watch_primary(
    upstreams: &[Upstream],
    stop: Arc<AtomicBool>,
) -> Option<thread::JoinHandle<()>> {
    let first = upstreams.first()?;
    let primary = first.primary.clone()?;
    let (address, authority) = (first.address.clone(), first.authority);
    Some(thread::spawn(move || {
        let every = primary.return_after / 3;
        let step = every.min(Duration::from_millis(100));
        while !stop.load(Ordering::Relaxed) {
            if primary.anyone_away() {
                let answered = connect(&address)
                    .and_then(|socket| Session::initiate(socket, authority))
                    .is_ok();
                primary.set(answered, Instant::now());
            }
            let slept = Instant::now();
            while slept.elapsed() < every && !stop.load(Ordering::Relaxed) {
                thread::sleep(step);
            }
        }
    }))
}

/// Connects to the first reachable address `address` resolves to.
fn connect(address: &str) -> Result<TcpStream, String> {
    let addresses = address
        .to_socket_addrs()
        .map_err(|_| "SV2 server unavailable")?;
    addresses
        .into_iter()
        .find_map(|address| TcpStream::connect_timeout(&address, DEADLINE).ok())
        .ok_or_else(|| "SV2 server unavailable".into())
}

/// A channel opened for one device at one upstream.
struct Opened {
    send: Sender,
    receive: Receiver,
    bridge: Bridge,
    /// The adapter's end of the link; this server's own view of the device
    /// uses the same address, which joins the two into one row.
    local: SocketAddr,
}

fn serve(
    stream: TcpStream,
    upstreams: &[Upstream],
    stop: &AtomicBool,
    stats: &Arc<Mutex<ServerStats>>,
) -> Result<(), String> {
    // Pools in failover order: the first that completes the handshake, the
    // setup and the channel serves this device.
    let mut failure = String::from("SV2 server unavailable");
    let mut chosen = None;
    for upstream in upstreams {
        // Your own P2Pool node while it serves no work.
        if upstream.down(Instant::now()) {
            failure = NOT_SERVING.into();
            continue;
        }
        match open(upstream) {
            Ok(opened) => {
                chosen = Some((upstream, opened));
                break;
            }
            Err(error) => {
                upstream.mark_failed();
                failure = error;
            }
        }
    }
    let Some((upstream, opened)) = chosen else {
        // The device still gets a row, with the last pool's reason.
        if let Ok(mut stats) = stats.lock() {
            if let Ok(device) = stream.peer_addr() {
                let now = Instant::now();
                let id = stats.device_stats.connect(device, true, now);
                stats.device_stats.set_address(id, device.ip());
                stats.sv1_connection_errors = stats.sv1_connection_errors.saturating_add(1);
                stats.device_stats.close(id, true, Some(&failure), now);
            }
        }
        return Err(failure);
    };
    let id = {
        let mut stats = stats.lock().map_err(|_| "mining statistics unavailable")?;
        let id = stats
            .device_stats
            .connect(opened.local, true, Instant::now());
        // The firmware's own address, for read-only device reports.
        if let Ok(device) = stream.peer_addr() {
            stats.device_stats.set_address(id, device.ip());
        }
        // With a remote pool no local server counts the session.
        if upstream.remote {
            stats.connections = stats.connections.saturating_add(1);
            stats.sessions_started = stats.sessions_started.saturating_add(1);
            stats.upstream_sessions = stats.upstream_sessions.saturating_add(1);
        }
        id
    };
    let _away = upstream.prefer.as_ref().map(|prefer| prefer.away());
    let result = serve_session(stream, opened, upstream, stop, stats, id);
    if let Ok(mut stats) = stats.lock() {
        if upstream.remote {
            stats.connections = stats.connections.saturating_sub(1);
            stats.upstream_sessions = stats.upstream_sessions.saturating_sub(1);
        }
        let error = result
            .as_ref()
            .err()
            .map(String::as_str)
            .filter(|_| !stop.load(Ordering::Relaxed));
        if error.is_some() {
            stats.sv1_connection_errors = stats.sv1_connection_errors.saturating_add(1);
        }
        stats.device_stats.close(id, true, error, Instant::now());
    }
    result
}

/// A pinned link to an upstream whose setup it accepted.
struct Link {
    send: Sender,
    receive: Receiver,
    /// The adapter's end of the link.
    local: SocketAddr,
    /// How long the upstream took to answer the setup.
    setup_time: Duration,
}

/// Connects to `upstream`: TCP, the pinned Noise handshake and the setup.
fn link(upstream: &Upstream) -> Result<Link, String> {
    let socket = connect(&upstream.address)?;
    let local = socket
        .local_addr()
        .map_err(|_| "cannot identify adapter socket")?;
    let peer = socket
        .peer_addr()
        .map_err(|_| "cannot identify adapter upstream")?;
    let (mut send, mut receive) = Session::initiate(socket, upstream.authority)?.split();
    let host = if upstream.remote {
        upstream.host()
    } else {
        "localhost"
    };
    send.send(encoded(
        SetupConnection {
            protocol: Protocol::MiningProtocol,
            min_version: 2,
            max_version: 2,
            // The adapter's fixed version
            // What: for a token that fixes the version slot, the adapter
            // does not require version rolling, accepts the server's fixed
            // version, answers mining.configure without version rolling,
            // and takes jobs that do not allow it.
            // Why: SV1 firmware that cannot roll would otherwise get no
            // job; firmware that rolls anyway makes invalid shares, which
            // only hardware can show.
            // Look here if: SV1 devices get no job in token mode.
            flags: if upstream.fixed_version { 0 } else { 4 },
            endpoint_host: host.try_into().map_err(|_| "invalid host")?,
            endpoint_port: peer.port(),
            vendor: "Pickaxe SV1 adapter"
                .try_into()
                .map_err(|_| "invalid vendor")?,
            hardware_version: "".try_into().map_err(|_| "invalid version")?,
            // Names this adapter's version, so a Pickaxe pool
            // can tell adapters that follow group channels.
            firmware: concat!("pickaxe ", env!("CARGO_PKG_VERSION"))
                .try_into()
                .map_err(|_| "invalid firmware")?,
            device_id: "".try_into().map_err(|_| "invalid device")?,
        },
        0,
        false,
    )?)?;
    let sent = Instant::now();
    let reply = receive.receive(DEADLINE)?.ok_or("SV2 setup timed out")?;
    validate_setup_reply(reply, upstream.fixed_version)?;
    Ok(Link {
        send,
        receive,
        local,
        setup_time: sent.elapsed(),
    })
}

/// Opens an extended channel for one device at `upstream`: the link, the
/// extensions and the channel.
fn open(upstream: &Upstream) -> Result<Opened, String> {
    let mut linked = link(upstream)?;
    let mut extensions = match negotiate(&mut linked, upstream.remote) {
        Ok(extensions) => extensions,
        // What: a pool that closes on the request, or answers it with
        // something else, is connected to once more without it.
        // Why: SV2 says to ignore an unknown extension, but a pool that
        // reads only the message type takes RequestExtensions (0x00) for a
        // second SetupConnection; its devices mined before the adapter
        // asked, and still can while its coinbase fits 65,535 bytes.
        // Look here if: a pool sees two connections for each SV1 device.
        Err(_) if upstream.remote => {
            linked = link(upstream)?;
            Extensions::default()
        }
        Err(error) => return Err(error),
    };
    let Link {
        mut send,
        mut receive,
        local,
        ..
    } = linked;
    // A public pool opens the device's channel at authorize.
    // So does a pool where each miner mines under their own
    // login, with the donation's route.
    if upstream.public || upstream.miners.is_some() {
        let bridge = match upstream.miners {
            Some(logins) => Bridge::miners(logins, upstream.remote, upstream.donation.clone()),
            None => Bridge::public(),
        };
        return Ok(Opened {
            bridge: bridge
                .with_start_difficulty(upstream.start_difficulty)
                .with_fixed_version(upstream.fixed_version)
                .with_extensions(extensions),
            send,
            receive,
            local,
        });
    }
    // One donation at a pool
    // What: where the adapter donates by itself at a remote pool (its
    // donation channel, at the miner's setting), the device's own channel
    // asks a Pickaxe pool for none: `,pickaxe-donation=0` after the
    // identity, unless the identity already names a donation. A pool that
    // refuses the option is asked once more without it.
    // Why: a Pickaxe public pool takes the Pickaxe donation from each miner
    // unless their login chooses otherwise, so the device donated twice:
    // through the adapter's donation channel and through the pool's own
    // rule. The key is Pickaxe's own: BCH P2Pool reads `donation=` for its
    // own, independent donation, which the adapter must never zero.
    // The 0 now only says "I donate
    // myself", for pools from before this rule. A Pickaxe pool of this rule
    // lowers nothing for it: it credits the donation channel's accepted
    // work, which it sees on this connection, and takes only the rest of
    // its rate (`own_donation`).
    // Look here if: a device donates twice at a Pickaxe pool, a P2Pool
    // node's donation drops to 0 for Pickaxe miners, or a pool refuses every
    // login with an option.
    let mut base = upstream.identity.clone();
    let mut zero =
        upstream.remote && upstream.donation.is_some() && !names_donation(&upstream.identity);
    let identity_of = |base: &str, zero: bool| {
        if zero {
            format!("{base},pickaxe-donation=0")
        } else {
            base.to_owned()
        }
    };
    let mut identity = identity_of(&base, zero);
    let mut retried = false;
    let mut reply = loop {
        // The refused request was answered, so the retry reuses its id;
        // `Bridge::new` expects the channel of request 1.
        let open = sv1_to_sv2::build_sv2_open_extended_mining_channel(
            1,
            identity.clone(),
            if upstream.remote {
                nominal_hashrate(upstream.start_difficulty)
            } else {
                1.0
            },
            Target::from_le_bytes([255; 32]),
            // The local server grants 8, or 4 on a compact Job
            // Declaration lane; a remote pool must grant the adapter's 8.
            if upstream.remote {
                8
            } else {
                super::jd::COMPACT_DEVICE_EXTRANONCE as u16
            },
        )
        .map_err(|_| "cannot open firmware channel")?;
        send.send(encoded(
            open,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            false,
        )?)?;
        let mut reply = channel_reply(&mut receive, &mut extensions)?;
        if reply.header().msg_type() == MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS {
            break reply;
        }
        let (code, refusal) = channel_refusal(&mut reply);
        // A BCH P2Pool node refused the identity's share
        // address (or its lack of one): asked once more the other way.
        match (upstream.remote && !retried)
            .then(|| p2pool_retry_identity(&base, code.as_deref()))
            .flatten()
        {
            Some(next) => {
                base = next;
                retried = true;
            }
            // Then without the donation option.
            None if zero => zero = false,
            None => return Err(refusal),
        }
        identity = identity_of(&base, zero);
    };
    let opened: OpenExtendedMiningChannelSuccess =
        binary_sv2::from_bytes(reply.payload()).map_err(|_| "invalid channel reply")?;
    let donation = upstream
        .donation
        .as_ref()
        .map(|route| donation_route(route, upstream, &identity, zero));
    let mut bridge = Bridge::new(opened, upstream.remote, donation, upstream.start_difficulty)?
        .with_fixed_version(upstream.fixed_version)
        .with_devices(upstream.devices.clone())
        .with_extensions(extensions);
    if upstream.remote {
        bridge = bridge.opened_under(identity)?;
    }
    Ok(Opened {
        bridge,
        send,
        receive,
        local,
    })
}

// The donation channel at an older pool
// What: where the device's channel opened naming `,pickaxe-donation=0`,
// the donation channel, refused under its own identity, asks once more
// naming the same option, unless it already has a fallback (P2Pool's share
// address). A Pickaxe pool of this rule never refuses it (a channel paying
// the donation's address needs no option there, and its work is credited
// to the device); one from before refused it with donation-mismatch, since
// its device channel named a donation and the donation channel none.
// Why: at such a pool the device's typed 0 took nothing and the refused
// donation channel left the adapter's own donation at nothing too; asked
// again, it mines to the donation's address there (less that pool's fee).
// Look here if: an adapter's donation stops at a Pickaxe pool, or a pool
// gets two requests for the donation channel.
/// The adapter's donation route at `upstream` once the device's channel
/// opened as `identity`, `zero` when that named `,pickaxe-donation=0`.
fn donation_route(
    route: &DonationRoute,
    upstream: &Upstream,
    identity: &str,
    zero: bool,
) -> DonationRoute {
    let route = if identity.contains(",p2p=") && !upstream.identity.contains(",p2p=") {
        route.naming_share()
    } else {
        route.clone()
    };
    if zero && route.fallback.is_none() {
        DonationRoute {
            fallback: Some(format!("{},pickaxe-donation=0", route.identity)),
            ..route
        }
    } else {
        route
    }
}

/// Whether a login already names a donation option
/// (`donation=` or Pickaxe's own `pickaxe-donation=`).
pub(super) fn names_donation(identity: &str) -> bool {
    identity.split_once(',').is_some_and(|(_, options)| {
        options.split(',').any(|option| {
            let option = option.trim_start();
            option.starts_with("donation=") || option.starts_with("pickaxe-donation=")
        })
    })
}

/// The SV2 extensions the upstream granted this adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Extensions {
    /// 0x4C54: a job's coinbase suffix over 65,535 bytes comes in chunks.
    large: bool,
    /// 0x4D4D, this server's disclosure, asked for only here.
    merge: bool,
    merge_asked: bool,
}

impl Extensions {
    fn granted(&self, extension: u16) -> bool {
        extension == LARGE_TEMPLATES && self.large || extension == MERGE_DISCLOSURE && self.merge
    }

    /// Takes the upstream's answer to the adapter's RequestExtensions
    /// (request 1); whether `frame` was one. Success grants what it lists of
    /// what was asked; Error grants nothing, and ends the session when it
    /// requires an extension the adapter does not have.
    fn answer(&mut self, frame: &mut SerializedFrame) -> Result<bool, String> {
        let header = frame.header();
        if header.ext_type_without_channel_msg() != NEGOTIATION || header.channel_msg() {
            return Ok(false);
        }
        match header.msg_type() {
            REQUEST_EXTENSIONS_SUCCESS => {
                let success = RequestExtensionsSuccess::decode(frame.payload())
                    .ok_or("malformed RequestExtensions.Success")?;
                if success.request_id == 1 {
                    self.large |= success.supported.contains(&LARGE_TEMPLATES);
                    self.merge |= self.merge_asked && success.supported.contains(&MERGE_DISCLOSURE);
                }
                Ok(true)
            }
            REQUEST_EXTENSIONS_ERROR => {
                let error = RequestExtensionsError::decode(frame.payload())
                    .ok_or("malformed RequestExtensions.Error")?;
                match error.required.iter().find(|id| **id != LARGE_TEMPLATES) {
                    Some(id) => Err(format!(
                        "the pool requires SV2 extension 0x{id:04x}, which this adapter does not have"
                    )),
                    None => Ok(true),
                }
            }
            _ => Ok(false),
        }
    }
}

// The adapter asks for large coinbases
// What: right after the setup the adapter asks its upstream for 0x4C54, and
// this server for the disclosure (0x4D4D) too. This server always answers;
// a pool is waited for clamp(2 * setup time, 250 ms, 10 s), and its later
// answer still counts (`channel_reply`, `Bridge::upstream`).
// Why: CHIP-2026-12, "Stratum V1 Translator Proxies" rule 2 and "Handshake
// Rules" rule 3: a pool that pays its miners in the coinbase (P2Pool) can
// pass 65,535 bytes, and sends such a job only to a connection with 0x4C54.
// Look here if: SV1 devices drop once P2Pool pays many miners, or a pool's
// first job comes a moment later than its handshake.
/// Asks the upstream at `link` for the extensions the adapter uses.
fn negotiate(link: &mut Link, remote: bool) -> Result<Extensions, String> {
    let mut extensions = Extensions {
        merge_asked: !remote,
        ..Extensions::default()
    };
    let mut requested = vec![LARGE_TEMPLATES];
    if extensions.merge_asked {
        requested.push(MERGE_DISCLOSURE);
    }
    link.send.send(
        RequestExtensions {
            request_id: 1,
            requested,
        }
        .frame()?,
    )?;
    let wait = if remote {
        negotiation_wait(link.setup_time)
    } else {
        DEADLINE
    };
    match link.receive.receive(wait)? {
        Some(mut frame) => {
            if !extensions.answer(&mut frame)? {
                return Err("the server answered RequestExtensions with another message".into());
            }
        }
        None if remote => (),
        None => return Err("SV2 extensions negotiation timed out".into()),
    }
    Ok(extensions)
}

/// The upstream's next core message, its answer to a channel request; a late
/// answer to `negotiate` before it still counts.
fn channel_reply(
    receive: &mut Receiver,
    extensions: &mut Extensions,
) -> Result<SerializedFrame, String> {
    let started = Instant::now();
    loop {
        let left = DEADLINE.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err("SV2 channel timed out".into());
        }
        let mut frame = receive.receive(left)?.ok_or("SV2 channel timed out")?;
        let extension = frame.header().ext_type_without_channel_msg();
        if extension == 0 {
            return Ok(frame);
        }
        if ungranted(extension, |extension| extensions.granted(extension)) {
            return Err(UNGRANTED.into());
        }
        extensions.answer(&mut frame)?;
    }
}

/// What: the identity asked for once more after a BCH P2Pool node refused a
/// bare payout login because it has no share address of its own: the same
/// login with the payout's share address (`,p2p=`). `None` for any other
/// refusal, or an identity whose payout is not a P2PKH CashAddr.
/// Why: a pool login without `,p2p=` dropped every device at a P2Pool node
/// that pays shares to each miner's share address; the setup adds it, the
/// command line did not. A node that refuses a `,p2p=` (it has a share
/// address of its own) is never asked again without it: there its
/// operator's address would own the device's shares.
/// Look here if: devices are refused at a P2Pool node, or loop on refusals.
pub(super) fn p2pool_retry_identity(identity: &str, code: Option<&str>) -> Option<String> {
    match code? {
        "share-address-required" if !identity.contains(',') => {
            // `<payout>[.<worker>]`: CashAddrs have no dot.
            let payout = identity.split('.').next()?;
            let share = crate::tx::p2pool_share_address(payout).ok()?;
            Some(format!("{identity},p2p={share}"))
        }
        _ => None,
    }
}

/// Why a pool refused the device's channel, from its error
/// code, and the code. A BCH P2Pool node with no share address of its own
/// needs one from each miner, and one that has its own refuses a different
/// one.
fn channel_refusal(reply: &mut SerializedFrame) -> (Option<String>, String) {
    let code = (reply.header().msg_type() == MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR)
        .then(|| binary_sv2::from_bytes::<OpenMiningChannelError>(reply.payload()).ok())
        .flatten()
        .map(|error| {
            String::from_utf8_lossy(error.error_code.as_ref())
                .chars()
                .filter(|character| !character.is_control())
                .collect::<String>()
        });
    let refusal = match code.as_deref() {
        Some("share-address-required") => "the pool needs a share address: add \
            ,p2p=<share address> to --upstream-user (`pickaxe stratum-v2 share-address` \
            prints one)"
            .into(),
        Some("invalid-share-address") => "the pool refused the share address in \
            --upstream-user: it is invalid, or the node gives every share to its \
            operator's own share address (remove ,p2p= only to mine for the operator)"
            .into(),
        Some(code) if !code.is_empty() => format!("SV2 channel rejected: {code}"),
        _ => "SV2 channel rejected".into(),
    };
    (code, refusal)
}

fn serve_session(
    stream: TcpStream,
    opened: Opened,
    upstream: &Upstream,
    stop: &AtomicBool,
    stats: &Arc<Mutex<ServerStats>>,
    device: u64,
) -> Result<(), String> {
    let mut named = false;
    let Opened {
        mut send,
        mut receive,
        mut bridge,
        ..
    } = opened;
    // The peer, captured while the socket is still a TcpStream: a failed
    // request below names who it came from.
    let peer = stream
        .peer_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| format!("device {device}"));
    let mut downstream = Lines::new(stream)?;
    let started = Instant::now();
    let mut large = false;
    while !stop.load(Ordering::Relaxed) {
        // From the grant of 0x4C54 on, frames up to the full U24 payload
        // are taken (CHIP-2026-12, "Frame Size and Merkle Path Depth").
        if bridge.extensions.large && !large {
            large = true;
            send.set_limits(Limits::JD);
            receive.set_limits(Limits::JD);
        }
        for message in bridge.limit_overdue(Instant::now())? {
            downstream.write(&message)?;
        }
        if bridge.setup_overdue(started.elapsed()) {
            return Err("SV1 setup timed out".into());
        }
        // Back to the preferred source
        // What: a session on a fallback pool ends once the preferred source
        // (this server's own node, or its Job Declaration plan) has served
        // devices for 30 seconds without a break; the firmware reconnects,
        // and the adapter tries the preferred source first again.
        // Why: a pool is the fallback while the miner's node or Job
        // Declaration is down; devices must not stay there once it is back.
        // The 30 seconds keep a flapping source from bouncing devices.
        // Look here if: devices bounce between the node and a pool, or stay
        // at the pool after the node answers again.
        if upstream
            .prefer
            .as_ref()
            .is_some_and(|prefer| prefer.should_return(Instant::now()))
        {
            send.close();
            return Ok(());
        }
        // And sessions at your own P2Pool node end once it
        // has served no work for the grace, as the solo server's do; the
        // device reconnects to the first fallback pool that takes it.
        if upstream.down(Instant::now()) {
            send.close();
            return Err(NOT_SERVING.into());
        }
        if upstream.remote {
            // Firmware already has its reply; a verdict that never comes is
            // simply not counted (see `expire_verdicts`).
            for message in bridge.expire_verdicts()? {
                downstream.write(&message)?;
            }
        } else if bridge
            .user
            .pending
            .values()
            .any(|pending| pending.sent.elapsed() >= DEADLINE)
        {
            return Err("SV2 share response timed out".into());
        }
        if let Some(request) = downstream.read()? {
            // The reason a device's own request kills its session is
            // otherwise lost to `?` - log it with the peer before the
            // session dies.
            let (responses, shares) = bridge.request(request).map_err(|error| {
                eprintln!("SV1 request from {peer} failed: {error}");
                error
            })?;
            // The workers page names the device by the name its
            // owner gave it, never by a payout address.
            if !named {
                if let Some(worker) = bridge.worker.as_deref() {
                    if let Ok(mut stats) = stats.lock() {
                        stats.device_stats.set_worker(device, worker);
                    }
                    named = true;
                }
            }
            if let Some(reason) = bridge.local_rejection.take() {
                let mut stats = stats.lock().map_err(|_| "mining statistics unavailable")?;
                stats.shares_rejected = stats.shares_rejected.saturating_add(1);
                stats.sv1_local_rejected = stats.sv1_local_rejected.saturating_add(1);
                stats.device_stats.share(
                    device,
                    ShareEvent::Rejected(reason),
                    true,
                    Instant::now(),
                );
            }
            for response in responses {
                downstream.write(&response)?;
            }
            for share in shares {
                send.send(encoded(share, MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, true)?)?;
            }
        }
        if let Some(frame) = receive.receive(Duration::from_millis(1))? {
            let (messages, verdicts) = bridge.upstream(frame)?;
            if !verdicts.is_empty() {
                let mut stats = stats.lock().map_err(|_| "mining statistics unavailable")?;
                stats.pool_work.merge(std::mem::take(&mut bridge.work));
                for verdict in verdicts {
                    match verdict {
                        ShareEvent::Accepted(_) => {
                            stats.shares_accepted = stats.shares_accepted.saturating_add(1)
                        }
                        ShareEvent::Rejected(_) => {
                            stats.shares_rejected = stats.shares_rejected.saturating_add(1)
                        }
                    }
                    stats
                        .device_stats
                        .share(device, verdict, true, Instant::now());
                }
            }
            for message in messages {
                downstream.write(&message)?;
            }
        }
        // A public pool's channel under the device's username;
        // at a remote pool, the donation channel and the device's switches
        // between it and its own channel.
        if let Some(open) = bridge.channel_request()? {
            send.send(encoded(
                open,
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                false,
            )?)?;
        }
        if let Some(open) = bridge.limit_request()? {
            send.send(encoded(
                open,
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                false,
            )?)?;
        }
        if let Some(channel_id) = bridge.unused.take() {
            send.send(encoded(
                CloseChannel {
                    channel_id,
                    reason_code: "".try_into().map_err(|_| "invalid close reason")?,
                },
                MESSAGE_TYPE_CLOSE_CHANNEL,
                true,
            )?)?;
        }
        if let Some(open) = bridge.donation_request()? {
            send.send(encoded(
                open,
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                false,
            )?)?;
        }
        for message in bridge.tick(Instant::now())? {
            downstream.write(&message)?;
        }
        if let Some(issue) = bridge.adapter_issue.take() {
            if let Ok(mut stats) = stats.lock() {
                stats.device_stats.note_adapter(device, issue);
            }
        }
    }
    send.close();
    Ok(())
}

/// A job from the upstream and the start of its coinbase suffix, when that
/// came ahead of it in chunks (0x4C54 0x07); the job has the rest.
#[derive(Clone)]
struct Work {
    job: NewExtendedMiningJobOwned,
    ahead: Arc<[u8]>,
}

/// One SV2 extended channel a device's work comes from: its own, or at a
/// remote pool the donation's.
struct Lane {
    channel: u32,
    /// The group channel the pool put this channel in (0 for
    /// none); messages addressed to it reach this lane too.
    group: u32,
    prefix: Vec<u8>,
    /// The channel's miner extranonce size.
    extra_size: usize,
    target: [u8; 32],
    future: BTreeMap<u32, Work>,
    active: BTreeMap<u32, (u32, [u8; 32])>,
    previous_hash: Option<SetNewPrevHashOwned>,
    notify: Option<(Value, [u8; 32])>,
    /// The length of that job's whole coinbase.
    coinbase: usize,
    sequence: u32,
    pending: BTreeMap<u32, Pending>,
}

impl Lane {
    /// Return accepted work in submission order, including across U32 wrap.
    fn acknowledge(&mut self, last: u32) -> Vec<Pending> {
        // A replay, expired verdict, or unsent sequence proves no new work.
        if !self.pending.contains_key(&last) {
            return Vec::new();
        }
        // Pending work is bounded and expires; distance from the next sequence
        // orders it without treating wrapped sequence zero as the oldest share.
        let boundary = self.sequence.wrapping_sub(last);
        let mut sequences: Vec<_> = self
            .pending
            .keys()
            .copied()
            .filter(|sequence| self.sequence.wrapping_sub(*sequence) >= boundary)
            .collect();
        sequences.sort_unstable_by_key(|sequence| {
            std::cmp::Reverse(self.sequence.wrapping_sub(*sequence))
        });
        sequences
            .into_iter()
            .filter_map(|sequence| self.pending.remove(&sequence))
            .collect()
    }

    // The pool's granted target, clamped to the start difficulty once, at
    // the channel's open: the harder (smaller) of the two wins, so a pool
    // that ignores the declared rate, floors its rounding or applies a
    // minimum never starts a device below the configured difficulty.
    // Look here if: a translated device starts easier than asked; a pool
    // granting a harder target is kept as it is, and `SetTarget` later
    // passes the pool's own adjustments through untouched.
    fn new(
        open: &OpenExtendedMiningChannelSuccess<'_>,
        start_difficulty: Option<u64>,
    ) -> Result<Self, String> {
        let granted: [u8; 32] = open
            .target
            .as_ref()
            .try_into()
            .map_err(|_| "invalid target")?;
        let target = match start_difficulty
            .map(super::command::difficulty_target)
            .transpose()?
        {
            None => granted,
            Some(wanted) if wanted.iter().rev().cmp(granted.iter().rev()).is_lt() => wanted,
            Some(_) => granted,
        };
        Ok(Self {
            channel: open.channel_id,
            group: open.group_channel_id,
            prefix: open.extranonce_prefix.as_ref().to_vec(),
            extra_size: open.extranonce_size as usize,
            target,
            future: BTreeMap::new(),
            active: BTreeMap::new(),
            previous_hash: None,
            notify: None,
            coinbase: 0,
            sequence: 0,
            pending: BTreeMap::new(),
        })
    }

    /// A job for this channel: kept for its parent, or with the same parent
    /// returned for activation.
    /// `fixed`: the server mines a token that fixes the version slot, so
    /// its jobs do not allow rolling.
    fn job(
        &mut self,
        job: NewExtendedMiningJob<'_>,
        ahead: Arc<[u8]>,
        fixed: bool,
    ) -> Result<Option<(SetNewPrevHashOwned, Work)>, String> {
        if !job.version_rolling_allowed && !fixed {
            return Err("unexpected firmware job".into());
        }
        if self.future.contains_key(&job.job_id) || self.active.contains_key(&job.job_id) {
            return Err("job identifier already in use".into());
        }
        let coinbase = self.coinbase_size(
            job.coinbase_tx_prefix.as_ref(),
            &ahead,
            job.coinbase_tx_suffix.as_ref(),
        );
        if coinbase as u64 > MAX_TX_SIZE {
            return Err("the server sent a coinbase over the size limit".into());
        }
        if job.is_future() {
            if self.future.len() >= MAX_ACTIVE_JOBS {
                return Err("too many future jobs".into());
            }
            let job = job.as_owned();
            self.future.insert(job.job_id, Work { job, ahead });
            return Ok(None);
        }
        let prev = self
            .previous_hash
            .clone()
            .ok_or("job before initial parent")?;
        if job
            .ntime_start
            .clone()
            .into_inner()
            .is_none_or(|time| time < prev.ntime_start)
        {
            return Err("job time precedes active parent".into());
        }
        let job = job.as_owned();
        Ok(Some((prev, Work { job, ahead })))
    }

    /// The length of a job's whole coinbase, the chunks and the extranonce
    /// included.
    fn coinbase_size(&self, prefix: &[u8], ahead: &[u8], suffix: &[u8]) -> usize {
        prefix.len() + self.prefix.len() + self.extra_size + ahead.len() + suffix.len()
    }

    /// A new parent: its future job becomes the only active one.
    fn parent(&mut self, prev: SetNewPrevHash<'_>) -> Result<(SetNewPrevHashOwned, Work), String> {
        let job = self
            .future
            .remove(&prev.job_id)
            .ok_or("unknown job activation")?;
        self.future.clear();
        self.active.clear();
        self.previous_hash = Some(prev.as_owned());
        Ok((prev.as_owned(), job))
    }
}

/// The donation's channel at a remote pool.
enum Donation {
    /// None: this server's own listener, a 0% donation, or not asked yet.
    Off,
    Requested,
    Open(Box<Lane>),
    /// The pool refused or broke the donation channel; the device keeps
    /// mining on its own channel and its row shows why.
    Unavailable,
}

// How long a coinbase the device reads
// What: at a BCH P2Pool node the device's channel names the longest coinbase
// the device can read (`,max-coinbase=`, `coinbase_limit`). Where the channel
// opens at authorize it names it at once. Where it opened as the device
// connected, under one identity for every device, it opens once more after
// the device has given its name and login, and the first channel closes. The
// device gets its first job after that. A node that refuses the option keeps
// the device on its first channel, and the workers page says so; a node from
// before the option ignores it. While a node does not answer, the device
// mines on its first channel from the fourth second on; the donation's
// channel waits, as its jobs would not be held to the length either. When the
// answer then comes, a share or two of the old channel can be refused: each
// channel counts its jobs from 1.
// Why: P2Pool pays its miners in the coinbase, and a device that cannot read
// a long one mines on for nothing without an error. The first channel still
// opens at once, because its refusal is what sends a device to the next pool.
// Look here if: a device at P2Pool opens two channels, gets its first job
// late, or shows a hashrate and finds no shares.
// A device behind Job Declaration at P2Pool
// What: once the device has given its name and login, its length is counted
// among the connected devices' (`coinbase_limit::Devices`), to which the
// server keeps its declared jobs. A job longer than that, which was on its
// way or already there, is not given to the device for `LIMIT_WAIT`; the one
// that fits comes in a fraction of it. Until then every job tells the device
// to drop its old work, because the one held back may have been on a new
// block. After that it gets every job, and the workers page says so.
// Why: the same job goes to every device, so the channel cannot name a length
// as at a pool. A node from before the option sends long jobs as before, and
// most devices read more than the table says.
// Look here if: a device behind Job Declaration gets its first job late.
/// How long a coinbase the device reads of this server's own jobs.
struct Reads {
    /// Counted until the session ends.
    device: Device,
    since: Instant,
    /// Whether jobs that are too long are still held back.
    waiting: bool,
    /// Whether the workers page has been told of one.
    told: bool,
}

/// Whether the device's channel still has to name a length.
enum Limit {
    /// Named, refused, or not at a P2Pool node.
    Settled,
    /// Until the device has given its name and login: the identity its
    /// channel opened under.
    Waiting(String),
    /// The identity to open the channel under now, and the length it names.
    Asking(String, u32),
    /// Sent at this time; the length.
    Asked(Instant, u32),
    /// Not answered within `LIMIT_WAIT`: the device mines on its first
    /// channel until the answer comes; the length.
    Late(u32),
}

struct Bridge {
    /// The device's own channel.
    user: Lane,
    /// The name the device gave in mining.subscribe.
    name: String,
    limit: Limit,
    /// See `Upstream::devices`.
    devices: Option<Devices>,
    reads: Option<Reads>,
    /// The length the device's open channel names; the donation's names it
    /// too.
    coinbase: Option<u32>,
    /// A channel to close at the pool: nothing mines on it any more.
    unused: Option<u32>,
    subscribed: bool,
    worker: Option<String>,
    configured: bool,
    mask: Option<HexU32Be>,
    local_rejection: Option<&'static str>,
    /// A remote pool: see `Upstream::remote`.
    remote: bool,
    /// The device's extranonce1: this server's channel prefix, or at a
    /// remote pool the adapter's own four bytes.
    extranonce1: Vec<u8>,
    /// The extranonce2 size the device rolls.
    extranonce2_size: usize,
    /// The donation at a remote pool.
    route: Option<DonationRoute>,
    donation: Donation,
    allocation: WorkAllocation,
    /// Work a remote pool acknowledged since the session last
    /// added it to the server's statistics.
    work: WorkSplit,
    /// The device mines the donation channel's jobs now.
    on_donation: bool,
    /// A problem at the pool not yet shown on the device's row.
    adapter_issue: Option<&'static str>,
    /// Donation shares refused or unanswered since the last
    /// accepted one (see `donation_refused`).
    donation_refusals: u32,
    /// The channels the adapter gave up on, each with its group: the
    /// donation's, which stays open at the pool, and one closed for another
    /// (`Limit`). Jobs, targets and verdicts for them are ignored (a group
    /// the device's own channel is not in included).
    dropped: Vec<(u32, u32)>,
    /// The adapter owns the device's extranonce, at a remote
    /// pool or in a public pool, and puts the channel's prefix into the
    /// coinbase part the device receives.
    owned: bool,
    /// A public pool's channel, opened under the device's username.
    public: Public,
    /// See `Upstream::fixed_version`.
    fixed: bool,
    /// What the upstream granted.
    extensions: Extensions,
    /// Coinbase suffix chunks (0x4C54 0x07) whose job has not come yet, by
    /// channel (or group) and job id: no cap on open sequences, stale ones
    /// are dropped (CHIP "Chunking Rules" rule 9).
    suffixes: Sequences<(u32, u32)>,
    /// The firmware asked for the disclosure (`Extensions::merge`) in
    /// mining.configure (the `pickaxe-merge` extension).
    merge_wanted: bool,
    /// Devices open their channel under their miner's own
    /// login (`miner_login`).
    miners: Option<MinerLogins>,
    /// The Pickaxe donation the miner's login names, which
    /// can raise the route's rate, never lower it (`donation_rate`).
    chosen: Option<BchDonation>,
    /// The identity asked for once more if the pool
    /// refuses the one with `,pickaxe-donation=0`.
    retry_identity: Option<String>,
    /// The start difficulty the device's channel is
    /// clamped to at its open (`Upstream::start_difficulty`), or `None`.
    start_difficulty: Option<u64>,
}

/// A public pool's channel for a device: opened at authorize, under the
/// username, which the server accepts only if it is a payout address.
enum Public {
    /// Not a public pool: the channel opened when the device connected.
    Off,
    /// Waiting for the device's username.
    Waiting,
    /// The channel request to send, and the authorize to answer.
    /// `identity` is what the channel opens under: the
    /// username, or the miner's identity upstream.
    Asking {
        name: String,
        identity: String,
        authorize: u64,
    },
    /// Sent; the authorize is answered when the server replies.
    Opening {
        name: String,
        authorize: u64,
    },
    Open,
}

/// A share forwarded upstream and waiting for its verdict.
struct Pending {
    /// The firmware's request ID.
    id: u64,
    sent: Instant,
    /// The share target the firmware was mining to, for the rate estimate.
    target: [u8; 32],
    donation_rate: BchDonation,
}

impl Bridge {
    fn new(
        open: OpenExtendedMiningChannelSuccess<'_>,
        remote: bool,
        route: Option<DonationRoute>,
        start_difficulty: Option<u64>,
    ) -> Result<Self, String> {
        let size = open.extranonce_size as usize;
        let compact = !remote && size == super::jd::COMPACT_DEVICE_EXTRANONCE;
        if open.request_id != 1 || size != 8 && !(remote && size > 8) && !compact {
            return Err("unexpected SV2 extranonce allocation".into());
        }
        let user = Lane::new(&open, start_difficulty)?;
        let (extranonce1, extranonce2_size) = if remote {
            (
                rand::random::<[u8; POOL_EXTRANONCE1]>().to_vec(),
                POOL_EXTRANONCE2,
            )
        } else {
            (user.prefix.clone(), user.extra_size)
        };
        Ok(Self {
            user,
            name: String::new(),
            limit: Limit::Settled,
            devices: None,
            reads: None,
            coinbase: None,
            unused: None,
            subscribed: false,
            worker: None,
            configured: false,
            mask: None,
            local_rejection: None,
            remote,
            extranonce1,
            extranonce2_size,
            route: route.filter(|_| remote),
            donation: Donation::Off,
            allocation: WorkAllocation::new(rand::random()),
            work: WorkSplit::default(),
            on_donation: false,
            adapter_issue: None,
            donation_refusals: 0,
            dropped: Vec::new(),
            owned: remote,
            public: Public::Off,
            fixed: false,
            extensions: Extensions::default(),
            suffixes: Sequences::new(None),
            merge_wanted: false,
            miners: None,
            chosen: None,
            retry_identity: None,
            start_difficulty,
        })
    }

    /// See `Upstream::devices`.
    fn with_devices(mut self, devices: Option<Devices>) -> Self {
        self.devices = devices;
        self
    }

    /// See `Upstream::fixed_version`.
    fn with_fixed_version(mut self, fixed: bool) -> Self {
        self.fixed = fixed;
        self
    }

    /// The device's channel opened at a remote pool under `identity`, before
    /// the device said what it is. A length the identity names holds for the
    /// donation's channel too; at a P2Pool node the device gets one of its
    /// own (`Limit`).
    fn opened_under(mut self, identity: String) -> Result<Self, String> {
        self.coinbase = coinbase_limit::named(&identity)?;
        if coinbase_limit::names_share(&identity) {
            self.limit = Limit::Waiting(identity);
        }
        Ok(self)
    }

    /// The length the device's channel names: the one its login names, else
    /// the one `identity` does, else what the device is known to read, which
    /// before it names itself is the shortest.
    fn length_for(&self, login: &str, identity: &str) -> Result<u32, String> {
        let typed = match coinbase_limit::named(login)? {
            Some(bytes) => Some(bytes),
            None => coinbase_limit::named(identity)?,
        };
        Ok(match typed {
            Some(bytes) => bytes,
            None if self.subscribed => coinbase_limit::of_device(&self.name),
            None => coinbase_limit::SHORTEST,
        })
    }

    /// Whether the device took too long to name itself and log in, `since`
    /// it connected. The pool's answer for its length has a limit of its own
    /// (`limit_overdue`).
    fn setup_overdue(&self, since: Duration) -> bool {
        !self.ready() && !self.asks_limit() && since >= DEADLINE
    }

    /// Once the device has given its name and login: the identity its channel
    /// opens under once more, unless the open one names that length already.
    fn choose_limit(&mut self) -> Result<(), String> {
        let (Limit::Waiting(identity), Some(login), true) =
            (&self.limit, self.worker.as_deref(), self.subscribed)
        else {
            return Ok(());
        };
        let bytes = self.length_for(login, identity)?;
        self.limit = if self.coinbase == Some(bytes) {
            Limit::Settled
        } else if let Some(next) = coinbase_limit::naming(identity, bytes) {
            Limit::Asking(next, bytes)
        } else {
            self.adapter_issue = Some("the login is too long to name the device's coinbase length");
            Limit::Settled
        };
        Ok(())
    }

    /// Once the device has given its name and login, its length counts for the
    /// server's own jobs (`Reads`).
    fn count_length(&mut self) -> Result<(), String> {
        let (Some(devices), None, Some(login), true) = (
            &self.devices,
            &self.reads,
            self.worker.as_deref(),
            self.subscribed,
        ) else {
            return Ok(());
        };
        self.reads = Some(Reads {
            device: devices.connect(self.length_for(login, "")?),
            since: Instant::now(),
            waiting: true,
            told: false,
        });
        Ok(())
    }

    /// Whether the current job is longer than the device reads.
    fn too_long(&self, reads: &Reads) -> bool {
        self.lane(self.on_donation)
            .is_some_and(|lane| lane.coinbase > reads.device.bytes as usize)
    }

    /// Whether the device waits for the channel that names its length.
    fn asks_limit(&self) -> bool {
        matches!(self.limit, Limit::Asking(..) | Limit::Asked(..))
    }

    /// A pool that does not answer for the second channel in time: the device
    /// gets the work of its first one. So does one whose own server has had no
    /// shorter job for it in time.
    fn limit_overdue(&mut self, now: Instant) -> Result<Vec<Value>, String> {
        let long = self
            .reads
            .as_ref()
            .is_some_and(|reads| self.too_long(reads));
        if let Some(reads) = &mut self.reads {
            let held = reads.waiting && long;
            if now.saturating_duration_since(reads.since) >= LIMIT_WAIT {
                reads.waiting = false;
            }
            if long && !reads.waiting && !reads.told {
                reads.told = true;
                self.adapter_issue = Some(LONG_JOBS);
                return if held {
                    self.notifications()
                } else {
                    Ok(Vec::new())
                };
            }
        }
        match self.limit {
            Limit::Asked(at, bytes) if now.saturating_duration_since(at) >= LIMIT_WAIT => {
                self.limit = Limit::Late(bytes);
                self.adapter_issue =
                    Some("the pool did not answer for the device's coinbase length");
                self.notifications()
            }
            _ => Ok(Vec::new()),
        }
    }

    /// The device's channel, asked for once more, sent once.
    fn limit_request(&mut self) -> Result<Option<OpenExtendedMiningChannelOwned>, String> {
        let Limit::Asking(identity, bytes) = &self.limit else {
            return Ok(None);
        };
        let (identity, bytes) = (identity.clone(), *bytes);
        self.limit = Limit::Asked(Instant::now(), bytes);
        sv1_to_sv2::build_sv2_open_extended_mining_channel(
            LIMIT_REQUEST,
            identity,
            nominal_hashrate(self.start_difficulty),
            Target::from_le_bytes([255; 32]),
            (POOL_EXTRANONCE1 + POOL_EXTRANONCE2) as u16,
        )
        .map(Some)
        .map_err(|_| "cannot open firmware channel".into())
    }

    /// Nothing mines on `lane` any more: the pool is told, and what it still
    /// sends for it is ignored.
    fn leave(&mut self, lane: &Lane) {
        let channel = lane.channel;
        self.suffixes.forget(|(keyed, _)| *keyed == channel);
        self.dropped.push((channel, lane.group));
        self.unused = Some(channel);
    }

    /// The start difficulty the device's channel is clamped to when it
    /// opens (`Upstream::start_difficulty`); `None` keeps the pool's grant.
    fn with_start_difficulty(mut self, start: Option<u64>) -> Self {
        self.start_difficulty = start;
        self
    }

    /// What the upstream granted.
    fn with_extensions(mut self, extensions: Extensions) -> Self {
        self.extensions = extensions;
        self
    }

    // The disclosure relayed to SV1 firmware
    // What: firmware that asked for `pickaxe-merge` in mining.configure gets
    // its jobs' leaves (`pickaxe.merge_leaves`: job id, output 0, the
    // CTMD disclosure and each leaf's aux branch, all hex) and its wins'
    // proofs (`pickaxe.merge_proof`: job id, token category, AuxProof v2 and
    // the split preimage or ""). Other firmware never sees them.
    // Why: SV1 miners on someone else's pool can check their leaves and
    // claim their wins.
    // Look here if: firmware that asked gets no leaves, or other firmware
    // gets unknown notifications.
    /// The SV1 notification for one disclosure frame, for firmware that
    /// asked; nothing for anything else.
    fn merge_message(&self, kind: u8, payload: &[u8]) -> Result<Option<Value>, String> {
        use super::merge::disclosure::{JobLeaves, WinProof, JOB_LEAVES, WIN_PROOF};
        if !self.merge_wanted {
            return Ok(None);
        }
        let ours = |channel: u32| addressed_to(channel, self.user.channel, self.user.group);
        Ok(match kind {
            JOB_LEAVES => {
                let leaves = JobLeaves::decode(payload)?;
                ours(leaves.channel).then(|| {
                    json!({"id":null,"method":"pickaxe.merge_leaves","params":[
                        leaves.job.to_string(),
                        hex::encode(leaves.output),
                        hex::encode(leaves.disclosure.encode()),
                        leaves
                            .branches
                            .iter()
                            .map(|branch| hex::encode(branch.concat()))
                            .collect::<Vec<_>>(),
                    ]})
                })
            }
            WIN_PROOF => {
                let proof = WinProof::decode(payload)?;
                ours(proof.channel).then(|| {
                    json!({"id":null,"method":"pickaxe.merge_proof","params":[
                        proof.job.to_string(),
                        hex::encode(proof.category),
                        hex::encode(&proof.proof),
                        if proof.split.is_none() {
                            String::new()
                        } else {
                            hex::encode(proof.split.preimage())
                        },
                    ]})
                })
            }
            _ => None,
        })
    }

    /// A device at a public pool: no channel until it gives its username.
    fn public() -> Self {
        Self {
            user: Lane {
                channel: 0,
                group: 0,
                prefix: Vec::new(),
                extra_size: POOL_EXTRANONCE1 + POOL_EXTRANONCE2,
                target: [255; 32],
                future: BTreeMap::new(),
                active: BTreeMap::new(),
                previous_hash: None,
                notify: None,
                coinbase: 0,
                sequence: 0,
                pending: BTreeMap::new(),
            },
            name: String::new(),
            limit: Limit::Settled,
            devices: None,
            reads: None,
            coinbase: None,
            unused: None,
            subscribed: false,
            worker: None,
            configured: false,
            mask: None,
            local_rejection: None,
            remote: false,
            extranonce1: rand::random::<[u8; POOL_EXTRANONCE1]>().to_vec(),
            extranonce2_size: POOL_EXTRANONCE2,
            route: None,
            donation: Donation::Off,
            allocation: WorkAllocation::new(rand::random()),
            work: WorkSplit::default(),
            on_donation: false,
            adapter_issue: None,
            donation_refusals: 0,
            dropped: Vec::new(),
            owned: true,
            public: Public::Waiting,
            fixed: false,
            extensions: Extensions::default(),
            suffixes: Sequences::new(None),
            merge_wanted: false,
            miners: None,
            chosen: None,
            retry_identity: None,
            // A public pool's channel clamps only when the setup
            // configured one (set by `Bridge::miners` below when joining).
            start_difficulty: None,
        }
    }

    /// A device whose channel opens at authorize under its
    /// miner's own login, at a remote pool with the donation's `route`.
    fn miners(logins: MinerLogins, remote: bool, route: Option<DonationRoute>) -> Self {
        Self {
            remote,
            route: route.filter(|_| remote),
            miners: Some(logins),
            ..Self::public()
        }
    }

    /// A public pool's channel request, sent once.
    fn channel_request(&mut self) -> Result<Option<OpenExtendedMiningChannelOwned>, String> {
        let Public::Asking {
            name,
            identity,
            authorize,
        } = &self.public
        else {
            return Ok(None);
        };
        let (name, identity, authorize) = (name.clone(), identity.clone(), *authorize);
        self.public = Public::Opening { name, authorize };
        sv1_to_sv2::build_sv2_open_extended_mining_channel(
            1,
            identity,
            if self.remote {
                nominal_hashrate(self.start_difficulty)
            } else {
                1.0
            },
            Target::from_le_bytes([255; 32]),
            (POOL_EXTRANONCE1 + POOL_EXTRANONCE2) as u16,
        )
        .map(Some)
        .map_err(|_| "cannot open firmware channel".into())
    }

    /// A miner's `identity` at P2Pool, naming the length their login names
    /// or the one their device reads; refused, the channel asks once more
    /// without one that is only the adapter's.
    fn named_login(&mut self, identity: String) -> Result<String, String> {
        let typed = coinbase_limit::named(&identity)?;
        let bytes = self.length_for("", &identity)?;
        let Some(named) = coinbase_limit::naming(&identity, bytes) else {
            return Ok(identity);
        };
        self.coinbase = Some(bytes);
        if typed.is_none() {
            self.retry_identity = Some(identity);
        }
        Ok(named)
    }

    fn ready(&self) -> bool {
        self.subscribed
            && self.worker.is_some()
            && matches!(self.public, Public::Off | Public::Open)
            && matches!(self.limit, Limit::Settled | Limit::Late(_))
    }

    fn lane(&self, donation: bool) -> Option<&Lane> {
        match (donation, &self.donation) {
            (false, _) => Some(&self.user),
            (true, Donation::Open(lane)) => Some(lane.as_ref()),
            (true, _) => None,
        }
    }

    fn lane_mut(&mut self, donation: bool) -> Option<&mut Lane> {
        match (donation, &mut self.donation) {
            (false, _) => Some(&mut self.user),
            (true, Donation::Open(lane)) => Some(lane.as_mut()),
            (true, _) => None,
        }
    }

    /// Expires verdicts no longer awaited on both channels. A remote pool's
    /// missing verdict is simply not counted; on the donation channel it
    /// counts as refused (see `donation_refused`).
    fn expire_verdicts(&mut self) -> Result<Vec<Value>, String> {
        let expire = |lane: &mut Lane| {
            let before = lane.pending.len();
            lane.pending
                .retain(|_, pending| pending.sent.elapsed() < REMOTE_VERDICT);
            before - lane.pending.len()
        };
        expire(&mut self.user);
        let unanswered = self.lane_mut(true).map_or(0, expire);
        self.donation_refused(unanswered)
    }

    // What: donation shares the pool refused or never answered are counted
    // until one is accepted; at `DONATION_REFUSALS` in a row the adapter
    // stops donating at this pool, as when the pool refuses the channel.
    // Why: only accepted donation shares repay the donation's work quota, so
    // a pool that opens the donation channel but never accepts its shares
    // would otherwise keep the device on that channel for good.
    // Look here if: a device stays on the donation channel, or leaves it
    // after a few stale shares.
    fn donation_refused(&mut self, count: usize) -> Result<Vec<Value>, String> {
        if count == 0 || !matches!(self.donation, Donation::Open(_)) {
            return Ok(Vec::new());
        }
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        self.donation_refusals = self.donation_refusals.saturating_add(count);
        if self.donation_refusals < DONATION_REFUSALS {
            return Ok(Vec::new());
        }
        self.drop_donation("the pool refuses the donation's shares")
    }

    // The SV1 adapter follows the pool's group channel
    // What: jobs, parents, targets and closes addressed to a lane's group
    // channel reach every lane in that group (the device's own and the
    // donation's); `SetGroupChannel` moves lanes between groups. Share
    // verdicts stay per channel.
    // Why: SRI-based pools put every extended channel in its connection's
    // group and send every refresh to the group once standard jobs are not
    // required. The adapter took only its own channel ids, so a device at
    // such a pool got one job and then dropped with "unexpected firmware
    // job".
    // Look here if: a device at a pool gets one job, then drops with
    // "unexpected firmware job" or "wrong mining channel".
    /// The lanes a message for `channel` reaches: false is the device's own,
    /// true the donation's; none is an error.
    fn lanes_for(&self, channel: u32, error: &'static str) -> Result<Vec<bool>, String> {
        let lanes: Vec<bool> = [false, true]
            .into_iter()
            .filter(|donation| {
                self.lane(*donation)
                    .is_some_and(|lane| addressed_to(channel, lane.channel, lane.group))
            })
            .collect();
        if lanes.is_empty() {
            return Err(error.into());
        }
        Ok(lanes)
    }

    /// Whether a channel-specific message is the donation channel's; an
    /// unknown channel is an error.
    fn on_lane(&self, channel: u32, error: &'static str) -> Result<bool, String> {
        if self.lane(true).is_some_and(|lane| lane.channel == channel) {
            Ok(true)
        } else if channel == self.user.channel {
            Ok(false)
        } else {
            Err(error.into())
        }
    }

    fn notifications(&self) -> Result<Vec<Value>, String> {
        let held = |reads: &Reads| reads.waiting && self.too_long(reads);
        if !self.ready() || self.reads.as_ref().is_some_and(held) {
            return Ok(Vec::new());
        }
        let Some(lane) = self.lane(self.on_donation) else {
            return Ok(Vec::new());
        };
        let Some((notify, target)) = &lane.notify else {
            return Ok(Vec::new());
        };
        let difficulty =
            sv2_to_sv1::build_sv1_set_difficulty_from_sv2_target(Target::from_le_bytes(*target))
                .map_err(|_| "invalid share target")?;
        Ok(vec![to_json(difficulty)?, notify.clone()])
    }

    /// The current channel's difficulty and job, with the other channel's
    /// work abandoned: sent when the device switches channels.
    fn switched(&self) -> Result<Vec<Value>, String> {
        let mut out = self.notifications()?;
        if let Some(notify) = out.last_mut() {
            notify["params"][8] = json!(true);
        }
        Ok(out)
    }

    /// What: at a remote pool, accepted shares weighted by their targets
    /// repay the donation work quota; time only seeds the first share.
    /// A switch sends the
    /// channel's difficulty and a clean job; the device never reconnects.
    /// Why: Pickaxe cannot add a coinbase output to a pool's blocks, so the
    /// whole donation is work, in the BCH setting's own 0%..100% range.
    /// Check: at 1.5%, a device's shares at the pool's donation identity are
    /// about 1.5% of its difficulty-weighted accepted work there.
    fn tick(&mut self, now: Instant) -> Result<Vec<Value>, String> {
        let Some(rate) = self.donation_rate() else {
            return Ok(Vec::new());
        };
        self.allocation
            .update(now, self.ready() && self.user.notify.is_some());
        let usable = self.lane(true).is_some_and(|lane| lane.notify.is_some());
        let donate = usable && self.allocation.pool_donation_work(rate);
        if donate == self.on_donation {
            return Ok(Vec::new());
        }
        self.on_donation = donate;
        self.switched()
    }

    // One donation, the higher rate
    // What: the rate a device donates at as work: the higher of the
    // route's (the server's setting, read live) and the rate the miner's
    // login names in Pool modes (`payout::effective_donation`), once. A
    // typed `,pickaxe-donation=0` never lowers it. Without a login's rate
    // it is the route's, as before.
    // Why: the host runs Pickaxe, so every miner it serves pays at least
    // its rate; a miner may pay more.
    // Look here if: a Pool-mode miner's donation is below the server's, or
    // two rates are added.
    /// The rate this device's donation work follows; `None` without a
    /// donation route.
    fn donation_rate(&self) -> Option<BchDonation> {
        self.route
            .as_ref()
            .map(|route| super::payout::effective_donation(route.rate(), self.chosen))
    }

    /// The donation channel to open: at a remote pool, with a donation above
    /// 0%, once the device is ready.
    fn donation_request(&mut self) -> Result<Option<OpenExtendedMiningChannelOwned>, String> {
        let (Some(route), Some(rate)) = (&self.route, self.donation_rate()) else {
            return Ok(None);
        };
        if !matches!(self.donation, Donation::Off)
            || !self.ready()
            || matches!(self.limit, Limit::Late(_))
            || u16::from(rate) == 0
        {
            return Ok(None);
        }
        // The donation's jobs go to the same device.
        let identity = self
            .coinbase
            .and_then(|bytes| coinbase_limit::naming(&route.identity, bytes))
            .unwrap_or_else(|| route.identity.clone());
        self.donation = Donation::Requested;
        sv1_to_sv2::build_sv2_open_extended_mining_channel(
            DONATION_REQUEST,
            identity,
            REMOTE_NOMINAL_HASHRATE,
            Target::from_le_bytes([255; 32]),
            (POOL_EXTRANONCE1 + POOL_EXTRANONCE2) as u16,
        )
        .map(Some)
        .map_err(|_| "cannot open the donation channel".into())
    }

    /// Stops donating at this pool: the device goes back to its own channel.
    fn drop_donation(&mut self, reason: &'static str) -> Result<Vec<Value>, String> {
        if let Donation::Open(lane) = &self.donation {
            let channel = lane.channel;
            self.dropped.push((channel, lane.group));
            self.suffixes.forget(|(keyed, _)| *keyed == channel);
        }
        self.donation = Donation::Unavailable;
        self.adapter_issue = Some(reason);
        if self.on_donation {
            self.on_donation = false;
            return self.switched();
        }
        Ok(Vec::new())
    }

    fn request(
        &mut self,
        value: Value,
    ) -> Result<(Vec<Value>, Vec<SubmitSharesExtendedOwned>), String> {
        self.local_rejection = None;
        let id = value["id"]
            .as_u64()
            .ok_or("SV1 request requires a numeric ID")?;
        let method = value["method"]
            .as_str()
            .ok_or("SV1 method missing")?
            .to_owned();
        let mut request = value.clone();
        // Some firmware omits the unused password. It never controls payout.
        if method == "mining.authorize"
            && request["params"].as_array().is_some_and(|p| p.len() == 1)
        {
            request["params"].as_array_mut().unwrap().push(json!(""));
        }
        // Some firmware sends a non-hex session id ("p2p1") as the second
        // subscribe parameter; sv1_api parses it as an extranonce and
        // would fail the parse. The device's extranonce1 is never used
        // here - the reply carries this server's prefix - so drop any
        // string the way the authorize password is dropped above.
        if method == "mining.subscribe"
            && request["params"]
                .as_array()
                .is_some_and(|p| p.len() >= 2 && p[1].is_string())
        {
            request["params"].as_array_mut().unwrap()[1] = Value::Null;
        }
        let request: Message =
            serde_json::from_value(request).map_err(|_| "invalid SV1 request")?;
        let mut out = Vec::new();
        let mut shares = Vec::new();
        let was_ready = self.ready();
        match method.as_str() {
            "mining.configure" => {
                if self.configured || self.ready() {
                    return Ok((vec![reject(id, 20, "already configured")], shares));
                }
                let names = value
                    .pointer("/params/0")
                    .and_then(Value::as_array)
                    .ok_or("invalid configure extensions")?;
                let mut result = serde_json::Map::new();
                for name in names {
                    result.insert(
                        name.as_str().ok_or("invalid extension name")?.to_owned(),
                        json!(false),
                    );
                }
                // The disclosure, when this server
                // sends it.
                if names.iter().any(|name| name == "pickaxe-merge") {
                    result.insert("pickaxe-merge".into(), json!(self.extensions.merge));
                    self.merge_wanted = self.extensions.merge;
                }
                if names.iter().any(|name| name == "version-rolling") && !self.fixed {
                    let mask = match value.pointer("/params/1/version-rolling.mask") {
                        Some(Value::String(s)) => {
                            u32::from_str_radix(s, 16).map_err(|_| "invalid version mask")?
                        }
                        None => VERSION_MASK,
                        _ => return Err("invalid version mask".into()),
                    } & VERSION_MASK;
                    let minimum = match value.pointer("/params/1/version-rolling.min-bit-count") {
                        None => 0,
                        Some(Value::Number(n)) => n
                            .as_u64()
                            .filter(|n| *n <= 32)
                            .ok_or("invalid version bit count")?
                            as u32,
                        Some(Value::String(s)) => {
                            u32::from_str_radix(s, 16).map_err(|_| "invalid version bit count")?
                        }
                        _ => return Err("invalid version bit count".into()),
                    };
                    let enabled = mask != 0 && mask.count_ones() >= minimum;
                    result.insert("version-rolling".into(), json!(enabled));
                    if enabled {
                        result.insert("version-rolling.mask".into(), json!(format!("{mask:08x}")));
                        self.mask = Some(HexU32Be(mask));
                    }
                }
                self.configured = true;
                out.push(json!({"id":id,"result":result,"error":null}));
            }
            "mining.subscribe" => {
                if self.subscribed {
                    out.push(reject(id, 20, "already subscribed"));
                } else {
                    let v1::methods::Client2Server::Subscribe(subscribe) =
                        v1::methods::Client2Server::try_from(request)
                            .map_err(|_| "invalid subscribe")?
                    else {
                        return Err("invalid subscribe".into());
                    };
                    let prefix = self
                        .extranonce1
                        .clone()
                        .try_into()
                        .map_err(|_| "invalid extranonce prefix")?;
                    out.push(
                        serde_json::to_value(subscribe.respond(
                            vec![("mining.notify".into(), format!("{:08x}", self.user.channel))],
                            prefix,
                            self.extranonce2_size,
                        ))
                        .map_err(|_| "cannot encode subscription")?,
                    );
                    self.subscribed = true;
                    self.name = value
                        .pointer("/params/0")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                }
            }
            "mining.authorize" => {
                let v1::methods::Client2Server::Authorize(auth) =
                    v1::methods::Client2Server::try_from(request)
                        .map_err(|_| "invalid authorize")?
                else {
                    return Err("invalid authorize".into());
                };
                let accepted = self.worker.is_none()
                    && !auth.name.is_empty()
                    && auth.name.len() <= 128
                    && !auth.name.chars().any(char::is_control);
                // In a public pool the username is the payout,
                // so the server decides; the answer waits for its reply.
                // A login the pool cannot pay is refused
                // here, with the reason; at a fallback pool that is not
                // P2Pool the channel asks for no second donation, as `open`
                // does, and once more without that if refused.
                let login = self
                    .miners
                    .filter(|_| accepted)
                    .map(|logins| (logins, miner_login(logins, &auth.name)));
                if let Some((_, Err(reason))) = &login {
                    self.local_rejection = Some(REFUSED_LOGIN);
                    out.push(reject(id, 24, reason));
                } else if accepted && matches!(self.public, Public::Waiting) {
                    let identity = match login {
                        Some((logins, Ok(login))) => {
                            self.chosen = login.donation;
                            let zero = self.remote && !logins.p2pool && self.route.is_some();
                            self.retry_identity = zero.then(|| login.identity.clone());
                            if zero {
                                format!("{},pickaxe-donation=0", login.identity)
                            } else if logins.p2pool {
                                self.named_login(login.identity)?
                            } else {
                                login.identity
                            }
                        }
                        _ => auth.name.clone(),
                    };
                    self.public = Public::Asking {
                        name: auth.name.clone(),
                        identity,
                        authorize: id,
                    };
                } else if let (true, true, Err(reason)) = (
                    accepted,
                    matches!(self.limit, Limit::Waiting(_)) || self.devices.is_some(),
                    coinbase_limit::named(&auth.name),
                ) {
                    self.local_rejection = Some(REFUSED_LOGIN);
                    out.push(reject(id, 24, &reason));
                } else {
                    let accepted = accepted && matches!(self.public, Public::Off);
                    if accepted {
                        self.worker = Some(auth.name.clone());
                    }
                    out.push(
                        serde_json::to_value(auth.respond(accepted))
                            .map_err(|_| "cannot encode authorization")?,
                    );
                }
            }
            "mining.extranonce.subscribe" => out.push(json!({"id":id,"result":true,"error":null})),
            "mining.suggest_difficulty" => out.push(json!({"id":id,"result":false,"error":null})),
            "mining.submit" => {
                // Reject numbers before the reference parser can truncate an oversized u64.
                let params = value["params"].as_array().ok_or("invalid submission")?;
                if params.len() < 5 || !params[3].is_string() || !params[4].is_string() {
                    return Err("share time and nonce must be hex strings".into());
                }
                let v1::methods::Client2Server::Submit(submit) =
                    v1::methods::Client2Server::try_from(request)
                        .map_err(|_| "invalid submission")?
                else {
                    return Err("invalid submission".into());
                };
                // The donation channel's jobs carry the top bit.
                let number = submit.job_id.parse::<u32>().ok();
                let donation = number.is_some_and(|number| number & DONATION_JOBS != 0);
                let job = number.and_then(|number| {
                    self.lane(donation)?
                        .active
                        .get(&(number & !DONATION_JOBS))
                        .copied()
                });
                let pending_full = self
                    .lane(donation)
                    .is_some_and(|lane| lane.pending.len() >= MAX_PENDING);
                let duplicate = self
                    .lane(false)
                    .into_iter()
                    .chain(self.lane(true))
                    .any(|lane| lane.pending.values().any(|pending| pending.id == id));
                let error =
                    if !self.subscribed {
                        Some((25, "not subscribed"))
                    } else if self.worker.as_deref() != Some(submit.user_name.as_str()) {
                        Some((24, "unauthorized worker"))
                    } else if job.is_none() {
                        Some((21, "stale job"))
                    } else if submit.extra_nonce2.len() != self.extranonce2_size {
                        Some((20, "invalid extranonce size"))
                    } else if (pending_full && !self.remote) || duplicate {
                        Some((20, "too many pending submissions or duplicate request ID"))
                    } else if submit.version_bits.as_ref().is_some_and(|bits| {
                        self.mask.as_ref().is_none_or(|mask| bits.0 & !mask.0 != 0)
                    }) {
                        Some((20, "version bits outside negotiated mask"))
                    } else {
                        None
                    };
                if let Some((code, text)) = error {
                    self.local_rejection = Some(text);
                    out.push(reject(id, code, text));
                } else {
                    let (version, target) = job.ok_or("stale job")?;
                    // A worker may omit version_bits and use the original version.
                    let mask = submit.version_bits.as_ref().and(self.mask.clone());
                    let donation_rate = self.donation_rate().unwrap_or_default();
                    let remote = self.remote;
                    let owned = self.owned;
                    let extranonce1 = self.extranonce1.clone();
                    let lane = self.lane_mut(donation).ok_or("stale job")?;
                    let mut share = sv1_to_sv2::build_sv2_submit_shares_extended_from_sv1_submit(
                        &submit,
                        lane.channel,
                        lane.sequence,
                        version,
                        mask,
                    )
                    .map_err(|_| "share translation failed")?;
                    share.job_id &= !DONATION_JOBS;
                    if owned {
                        // The channel's miner bytes: any padding, the
                        // adapter's four, then the device's four.
                        let mut extranonce =
                            vec![0; lane.extra_size - POOL_EXTRANONCE1 - POOL_EXTRANONCE2];
                        extranonce.extend(extranonce1);
                        extranonce.extend(Vec::<u8>::from(submit.extra_nonce2.clone()));
                        share.extranonce = extranonce
                            .try_into()
                            .map_err(|_| "share translation failed")?;
                    }
                    if lane.pending.len() >= MAX_PENDING {
                        // Remote only: the oldest verdict is no longer awaited.
                        if let Some(oldest) = lane
                            .pending
                            .keys()
                            .copied()
                            .max_by_key(|sequence| lane.sequence.wrapping_sub(*sequence))
                        {
                            lane.pending.remove(&oldest);
                        }
                    }
                    lane.pending.insert(
                        lane.sequence,
                        Pending {
                            id,
                            sent: Instant::now(),
                            target,
                            donation_rate,
                        },
                    );
                    lane.sequence = lane.sequence.wrapping_add(1);
                    shares.push(share);
                    if remote {
                        out.push(json!({"id":id,"result":true,"error":null}));
                    }
                }
            }
            _ => out.push(reject(id, 20, "unsupported method")),
        }
        self.choose_limit()?;
        self.count_length()?;
        if !was_ready && self.ready() {
            out.extend(self.notifications()?);
        }
        Ok((out, shares))
    }

    /// Handles one upstream message: the SV1 messages it produces, and with
    /// a remote pool the pool's verdicts on shares, for the workers page.
    fn upstream(
        &mut self,
        mut frame: SerializedFrame,
    ) -> Result<(Vec<Value>, Vec<ShareEvent>), String> {
        let kind = frame.header().msg_type();
        let channel_message = frame.header().channel_msg();
        let mut out = Vec::new();
        let mut verdicts = Vec::new();
        // A channel message starts with its channel id; one for
        // a dropped donation channel, or a group only it was in, is no longer
        // anyone's (see `dropped`).
        if channel_message && !self.dropped.is_empty() {
            let id = frame
                .payload()
                .first_chunk::<4>()
                .map(|id| u32::from_le_bytes(*id));
            // A number the pool gave again is its new channel's.
            let ours = |id: u32| {
                [Some(&self.user), self.lane(true)]
                    .into_iter()
                    .flatten()
                    .any(|lane| lane.channel == id || (lane.group != 0 && lane.group == id))
            };
            let given_up = |id: u32| {
                self.dropped
                    .iter()
                    .any(|(channel, group)| *channel == id || (*group != 0 && *group == id))
            };
            if id.is_some_and(|id| given_up(id) && !ours(id)) {
                return Ok((out, verdicts));
            }
        }
        // An extension's frames: the disclosure, a job's suffix chunks and
        // a late answer to the negotiation. One the upstream did not grant
        // ends the session (CHIP-2026-12, "Handshake Rules" rule 5); any
        // other extension's is discarded.
        let extension = frame.header().ext_type_without_channel_msg();
        if extension != 0 {
            if ungranted(extension, |extension| self.extensions.granted(extension)) {
                return Err(UNGRANTED.into());
            }
            match extension {
                MERGE_DISCLOSURE => out.extend(self.merge_message(kind, frame.payload())?),
                LARGE_TEMPLATES => self.suffix_chunk(kind, channel_message, frame.payload())?,
                _ => {
                    self.extensions.answer(&mut frame)?;
                }
            }
            return Ok((out, verdicts));
        }
        // The request that an answer to a channel request names.
        let answers = frame
            .payload()
            .first_chunk::<4>()
            .map(|id| u32::from_le_bytes(*id));
        match kind {
            // A common-protocol Reconnect: the device reconnects, and the
            // adapter with it.
            MESSAGE_TYPE_RECONNECT if !channel_message => {
                return Err("SV2 upstream asked to reconnect".into())
            }
            // A public pool's answer to the device's channel.
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
                if matches!(self.public, Public::Opening { .. }) =>
            {
                let opened: OpenExtendedMiningChannelSuccess =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| "invalid channel reply")?;
                let Public::Opening { name, authorize } =
                    std::mem::replace(&mut self.public, Public::Open)
                else {
                    return Err("unexpected SV2 channel".into());
                };
                if opened.request_id != 1
                    || (opened.extranonce_size as usize) < POOL_EXTRANONCE1 + POOL_EXTRANONCE2
                {
                    return Err("unexpected SV2 extranonce allocation".into());
                }
                self.user = Lane::new(&opened, self.start_difficulty)?;
                self.worker = Some(name);
                self.retry_identity = None;
                out.push(json!({"id":authorize,"result":true,"error":null}));
            }
            MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR
                if matches!(self.public, Public::Opening { .. }) =>
            {
                let error: OpenMiningChannelError =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| "invalid channel error")?;
                let Public::Opening { name, authorize } =
                    std::mem::replace(&mut self.public, Public::Waiting)
                else {
                    return Err("unexpected SV2 channel error".into());
                };
                if error.request_id != 1 {
                    return Err("unexpected SV2 channel error".into());
                }
                // Once more without `,pickaxe-donation=0`, or at P2Pool
                // without the length the adapter added.
                if let Some(identity) = self.retry_identity.take() {
                    self.coinbase = None;
                    self.public = Public::Asking {
                        name,
                        identity,
                        authorize,
                    };
                    return Ok((out, verdicts));
                }
                // A malformed `,donation=` says so.
                if error.error_code.as_ref() == b"invalid-donation" {
                    self.local_rejection = Some("invalid donation option");
                    out.push(reject(authorize, 24, super::payout::DONATION_OPTION_ERROR));
                } else if self.remote {
                    // The pool's own reason.
                    self.local_rejection = Some(REFUSED_LOGIN);
                    let code: String = String::from_utf8_lossy(error.error_code.as_ref())
                        .chars()
                        .filter(|character| !character.is_control())
                        .collect();
                    out.push(reject(
                        authorize,
                        24,
                        &format!("the pool refused this login ({code})"),
                    ));
                } else {
                    self.local_rejection = Some("username is not a payout address");
                    out.push(reject(
                        authorize,
                        24,
                        "the username must be your payout address on this network",
                    ));
                }
            }
            // P2Pool's answer to the device's channel, asked for once more
            // (`Limit`). Whichever channel is not used closes.
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
                if answers == Some(LIMIT_REQUEST)
                    && matches!(self.limit, Limit::Asked(..) | Limit::Late(_)) =>
            {
                let opened: OpenExtendedMiningChannelSuccess =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| "invalid channel reply")?;
                if opened.channel_id == self.user.channel {
                    return Err("unexpected SV2 channel".into());
                }
                let lane = Lane::new(&opened, self.start_difficulty)?;
                let asked = std::mem::replace(&mut self.limit, Limit::Settled);
                if lane.extra_size < POOL_EXTRANONCE1 + POOL_EXTRANONCE2 {
                    self.leave(&lane);
                    self.adapter_issue = Some(LIMIT_UNUSABLE);
                } else {
                    let first = std::mem::replace(&mut self.user, lane);
                    self.leave(&first);
                    if let Limit::Late(_) = asked {
                        self.adapter_issue =
                            Some("the pool answered late for the device's coinbase length");
                    }
                    if let Limit::Asked(_, bytes) | Limit::Late(bytes) = asked {
                        self.coinbase = Some(bytes);
                    }
                }
                // Late, the device has its job, or gets the new channel's.
                if let Limit::Asked(..) = asked {
                    out.extend(self.notifications()?);
                }
            }
            MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR
                if answers == Some(LIMIT_REQUEST)
                    && matches!(self.limit, Limit::Asked(..) | Limit::Late(_)) =>
            {
                binary_sv2::from_bytes::<OpenMiningChannelError>(frame.payload())
                    .map_err(|_| "invalid channel error")?;
                let asked = std::mem::replace(&mut self.limit, Limit::Settled);
                self.adapter_issue = Some(LIMIT_UNUSABLE);
                if matches!(asked, Limit::Asked(..)) {
                    out.extend(self.notifications()?);
                }
            }
            // The pool's answer to the donation channel.
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS if self.remote => {
                let opened: OpenExtendedMiningChannelSuccess =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| "invalid channel reply")?;
                if opened.request_id != DONATION_REQUEST
                    || !matches!(self.donation, Donation::Requested)
                {
                    return Err("unexpected SV2 channel".into());
                }
                if (opened.extranonce_size as usize) < POOL_EXTRANONCE1 + POOL_EXTRANONCE2
                    || opened.channel_id == self.user.channel
                {
                    out.extend(self.drop_donation("the pool's donation channel cannot be used")?);
                } else {
                    // The donation channel keeps the pool's own grant: its
                    // rate is its own (1 TH/s), never the start difficulty.
                    self.donation = Donation::Open(Box::new(Lane::new(&opened, None)?));
                }
            }
            MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR if self.remote => {
                let error: OpenMiningChannelError =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| "invalid channel error")?;
                if error.request_id != DONATION_REQUEST
                    || !matches!(self.donation, Donation::Requested)
                {
                    return Err("unexpected SV2 channel error".into());
                }
                // Asked once more under the fallback identity.
                match self.route.as_mut().and_then(|route| {
                    let fallback = route.fallback.take()?;
                    route.identity = fallback;
                    Some(())
                }) {
                    Some(()) => self.donation = Donation::Off,
                    None => {
                        out.extend(self.drop_donation("the pool refused the donation channel")?)
                    }
                }
            }
            // A job, parent or target may be addressed to the
            // lanes' group channel, and then reaches each lane in it.
            MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB => {
                let job: NewExtendedMiningJob =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| "invalid mining job")?;
                // The job ends its own chunks and drops those of the
                // channel's other jobs.
                let (channel, number) = (job.channel_id, job.job_id);
                self.suffixes
                    .drop_where(|(keyed, other)| *keyed == channel && *other != number);
                let ahead: Arc<[u8]> = self
                    .suffixes
                    .end((channel, number), &[], MAX_TX_SIZE)
                    .map_err(|error| format!("the server sent {error}"))?
                    .into();
                for donation in self.lanes_for(job.channel_id, "unexpected firmware job")? {
                    if donation && job.job_id & DONATION_JOBS != 0 {
                        out.extend(self.drop_donation(
                            "the pool's job numbers do not fit the donation channel",
                        )?);
                        continue;
                    }
                    let fixed = self.fixed;
                    let Some(lane) = self.lane_mut(donation) else {
                        continue;
                    };
                    if let Some((prev, job)) = lane.job(job.clone(), ahead.clone(), fixed)? {
                        out.extend(self.activate(donation, prev, job, false)?);
                    }
                }
            }
            MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH => {
                let prev: SetNewPrevHash = binary_sv2::from_bytes(frame.payload())
                    .map_err(|_| "invalid job activation")?;
                let channel = prev.channel_id;
                self.suffixes.drop_where(|(keyed, _)| *keyed == channel);
                for donation in self.lanes_for(prev.channel_id, "wrong mining channel")? {
                    let Some(lane) = self.lane_mut(donation) else {
                        continue;
                    };
                    let (prev, job) = lane.parent(prev.clone())?;
                    out.extend(self.activate(donation, prev, job, true)?);
                }
            }
            MESSAGE_TYPE_SET_TARGET => {
                let target: SetTarget =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| "invalid target")?;
                let maximum: [u8; 32] = target
                    .target
                    .as_ref()
                    .try_into()
                    .map_err(|_| "invalid target")?;
                for donation in self.lanes_for(target.channel_id, "wrong mining channel")? {
                    if let Some(lane) = self.lane_mut(donation) {
                        lane.target = maximum;
                    }
                }
            }
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS => {
                let ack: SubmitSharesSuccess = binary_sv2::from_bytes(frame.payload())
                    .map_err(|_| "invalid share response")?;
                if self.remote {
                    let donation =
                        self.on_lane(ack.channel_id, "unexpected share acknowledgement")?;
                    let lane = self
                        .lane_mut(donation)
                        .ok_or("unexpected share acknowledgement")?;
                    // Pools may acknowledge a batch: every share up to the
                    // last sequence number that has no error is accepted.
                    let accepted = if ack.new_submits_accepted_count == 0 {
                        Vec::new()
                    } else {
                        lane.acknowledge(ack.last_sequence_number)
                    };
                    if donation && !accepted.is_empty() {
                        self.donation_refusals = 0;
                    }
                    for share in accepted {
                        self.allocation
                            .pool_accepted(&share.target, share.donation_rate, donation);
                        self.work.add(&share.target, donation, false);
                        verdicts.push(ShareEvent::Accepted(share.target));
                    }
                } else {
                    // This server acknowledges each share on its own.
                    if ack.channel_id != self.user.channel || ack.new_submits_accepted_count != 1 {
                        return Err("unexpected share acknowledgement".into());
                    }
                    let pending = self
                        .user
                        .pending
                        .remove(&ack.last_sequence_number)
                        .ok_or("unknown share acknowledgement")?;
                    out.push(json!({"id":pending.id,"result":true,"error":null}));
                }
            }
            MESSAGE_TYPE_SUBMIT_SHARES_ERROR => {
                let error: SubmitSharesError =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| "invalid share error")?;
                let donation = self.on_lane(error.channel_id, "wrong mining channel")?;
                let pending = self
                    .lane_mut(donation)
                    .and_then(|lane| lane.pending.remove(&error.sequence_number));
                let (code, reason) = match error.error_code.as_ref() {
                    b"duplicate-share" => (22, "duplicate-share"),
                    b"difficulty-too-low" => (23, "difficulty-too-low"),
                    b"stale-share" => (21, "stale-share"),
                    b"invalid-job-id" => (21, "invalid-job-id"),
                    _ => (20, "rejected-by-pool"),
                };
                match (pending, self.remote) {
                    (Some(_), true) => {
                        verdicts.push(ShareEvent::Rejected(reason));
                        if donation {
                            out.extend(self.donation_refused(1)?);
                        }
                    }
                    // A verdict no longer awaited.
                    (None, true) => (),
                    (Some(pending), false) => {
                        out.push(reject(pending.id, code, "share rejected by validator"))
                    }
                    (None, false) => return Err("unknown share error".into()),
                }
            }
            // The device's extranonce cannot change under SV1 firmware, and
            // a closed channel has no work: the device reconnects for a new
            // channel. The donation channel just stops.
            MESSAGE_TYPE_SET_EXTRANONCE_PREFIX => {
                let changed: SetExtranoncePrefix = binary_sv2::from_bytes(frame.payload())
                    .map_err(|_| "SV2 upstream changed the extranonce")?;
                if self
                    .lane(true)
                    .is_none_or(|lane| lane.channel != changed.channel_id)
                {
                    return Err("SV2 upstream changed the extranonce".into());
                }
                out.extend(self.drop_donation("the pool changed the donation channel")?);
            }
            // Closing the lanes' group closes each lane in it:
            // the device's own lane reconnects, the donation's stops.
            MESSAGE_TYPE_CLOSE_CHANNEL => {
                let closed: CloseChannel = binary_sv2::from_bytes(frame.payload())
                    .map_err(|_| "SV2 upstream closed the channel")?;
                let lanes = self.lanes_for(closed.channel_id, "SV2 upstream closed the channel")?;
                if lanes.contains(&false) {
                    return Err("SV2 upstream closed the channel".into());
                }
                out.extend(self.drop_donation("the pool closed the donation channel")?);
            }
            // The pool moves channels between group channels.
            MESSAGE_TYPE_SET_GROUP_CHANNEL if self.remote => {
                let moved: SetGroupChannel =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| "invalid group channel")?;
                let channels = moved.channel_ids.into_inner();
                for donation in [false, true] {
                    if let Some(lane) = self.lane_mut(donation) {
                        if channels.contains(&lane.channel) {
                            lane.group = moved.group_channel_id;
                        }
                    }
                }
            }
            _ => return Err("unexpected upstream firmware message".into()),
        }
        Ok((out, verdicts))
    }

    // A large coinbase reaches SV1 firmware whole
    // What: a job's coinbase suffix chunks (0x4C54 0x07) are kept until the
    // job comes, and coinb2 is the chunks and then the job's own suffix. A
    // chunk drops the unfinished chunks of its channel's other jobs, as a
    // new parent does; another 0x4C54 message, one without the channel bit,
    // and a chunk that breaks the chunking rules end the session.
    // Why: CHIP-2026-12, "Stratum V1 Translator Proxies" rule 2 and
    // "Chunking Rules" rules 1, 5, 6 and 9 (conformance TR-02).
    // Look here if: SV1 devices' shares are refused once the pool pays many
    // miners in one coinbase.
    /// Keeps one chunk of a job's coinbase suffix.
    fn suffix_chunk(
        &mut self,
        kind: u8,
        channel_message: bool,
        payload: &[u8],
    ) -> Result<(), String> {
        if kind != NEW_EXTENDED_MINING_JOB_COINBASE_SUFFIX || !channel_message {
            return Err("the server sent an unexpected large template message".into());
        }
        let chunk = NewExtendedMiningJobCoinbaseSuffix::decode(payload)
            .ok_or("malformed NewExtendedMiningJob.CoinbaseSuffix")?;
        let (channel, job) = (chunk.channel_id, chunk.job_id);
        self.lanes_for(channel, "unexpected firmware job")?;
        self.suffixes
            .drop_where(|(keyed, other)| *keyed == channel && *other != job);
        self.suffixes
            .chunk((channel, job), &chunk.chunk, MAX_TX_SIZE, 0)
            .map_err(|error| format!("the server sent {error}"))
    }

    // Immediate same-parent jobs preserve in-flight shares and use clean=false
    // on SV1, except while `Reads` holds long jobs back. Only SetNewPrevHash
    // flushes old jobs; each share keeps its version.
    fn activate(
        &mut self,
        donation: bool,
        prev: SetNewPrevHashOwned,
        work: Work,
        clean: bool,
    ) -> Result<Vec<Value>, String> {
        let Work { job, ahead } = work;
        let clean = clean || self.reads.as_ref().is_some_and(|reads| reads.waiting);
        let owned = self.owned;
        let lane = self.lane_mut(donation).ok_or("unknown mining channel")?;
        // Keep active targets for delayed shares and lane switches.
        // Snapshot the target at activation. Later SetTarget messages do not
        // retarget active jobs (Mining Protocol 5.3.21).
        lane.active.insert(job.job_id, (job.version, lane.target));
        while lane.active.len() > MAX_ACTIVE_JOBS {
            lane.active.pop_first();
        }
        lane.coinbase = lane.coinbase_size(
            job.coinbase_tx_prefix.as_ref(),
            &ahead,
            job.coinbase_tx_suffix.as_ref(),
        );
        let number = job.job_id;
        let mut notify = sv2_to_sv1::build_sv1_notify_from_sv2(prev, job, clean)
            .map_err(|_| "job translation failed")?;
        // When the adapter owns the extranonce, the channel's
        // prefix (and any padding) is part of the coinbase the device gets.
        if owned {
            let mut coinbase: Vec<u8> = notify.coin_base1.clone().into();
            coinbase.extend(&lane.prefix);
            coinbase.resize(
                coinbase.len() + lane.extra_size - POOL_EXTRANONCE1 - POOL_EXTRANONCE2,
                0,
            );
            notify.coin_base1 = coinbase.into();
        }
        if !ahead.is_empty() {
            let mut suffix = ahead.to_vec();
            suffix.extend(Vec::<u8>::from(notify.coin_base2.clone()));
            notify.coin_base2 = suffix.into();
        }
        if donation {
            notify.job_id = (number | DONATION_JOBS).to_string();
        }
        lane.notify = Some((to_json(notify.into())?, lane.target));
        if donation == self.on_donation {
            self.notifications()
        } else {
            Ok(Vec::new())
        }
    }
}

// SetupConnection.Success uses bit 0 for fixed version and bit 1 for requiring
// extended channels. The adapter requires version rolling and opens an extended
// channel, so only the latter requirement is compatible. Fail closed on unknown
// requirements; see Mining Protocol section 5.3.1.
/// `fixed`: the adapter mines a token that fixes the version,
/// so the server's fixed-version bit is expected.
fn validate_setup_reply(mut reply: SerializedFrame, fixed: bool) -> Result<(), String> {
    let header = reply.header();
    if header.msg_type() != 1 || header.channel_msg() || header.ext_type_without_channel_msg() != 0
    {
        return Err("SV2 setup rejected".into());
    }
    let setup: SetupConnectionSuccess =
        binary_sv2::from_bytes(reply.payload()).map_err(|_| "invalid setup reply")?;
    let allowed = if fixed { 0b11 } else { 0b10 };
    if setup.used_version != 2 || setup.flags & !allowed != 0 {
        return Err("SV2 setup incompatible".into());
    }
    Ok(())
}

fn to_json(message: Message) -> Result<Value, String> {
    serde_json::to_value(message).map_err(|_| "SV1 encoding failed".into())
}
fn reject(id: u64, code: i32, text: &str) -> Value {
    json!({"id":id,"result":null,"error":[code,text,null]})
}

struct Lines {
    stream: TcpStream,
    bytes: Vec<u8>,
    started: Option<Instant>,
}
impl Lines {
    fn new(stream: TcpStream) -> Result<Self, String> {
        stream
            .set_nodelay(true)
            .map_err(|_| "cannot configure SV1 socket")?;
        stream
            .set_read_timeout(Some(Duration::from_millis(1)))
            .map_err(|_| "cannot configure SV1 read")?;
        stream
            .set_write_timeout(Some(DEADLINE))
            .map_err(|_| "cannot configure SV1 write")?;
        Ok(Self {
            stream,
            bytes: Vec::new(),
            started: None,
        })
    }
    fn read(&mut self) -> Result<Option<Value>, String> {
        if self.started.is_some_and(|at| at.elapsed() >= DEADLINE) {
            return Err("SV1 line timed out".into());
        }
        if !self.bytes.contains(&b'\n') {
            let mut incoming = [0; 4096];
            match self.stream.read(&mut incoming) {
                Ok(0) => return Err("SV1 disconnected".into()),
                Ok(n) => {
                    self.started.get_or_insert_with(Instant::now);
                    self.bytes.extend(&incoming[..n]);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    return Ok(None)
                }
                Err(_) => return Err("SV1 read failed".into()),
            }
        }
        if let Some(end) = self.bytes.iter().position(|b| *b == b'\n') {
            if end > MAX_LINE {
                return Err("SV1 line too large".into());
            }
            let result =
                serde_json::from_slice(&self.bytes[..end]).map_err(|_| "invalid SV1 JSON")?;
            self.bytes.drain(..=end);
            self.started = if self.bytes.is_empty() {
                None
            } else {
                Some(Instant::now())
            };
            return Ok(Some(result));
        }
        if self.bytes.len() > MAX_LINE {
            return Err("SV1 line too large".into());
        }
        Ok(None)
    }
    fn write(&mut self, value: &Value) -> Result<(), String> {
        let mut bytes = serde_json::to_vec(value).map_err(|_| "SV1 encoding failed")?;
        if bytes.len() > MAX_NOTIFY_LINE {
            return Err("SV1 reply too large".into());
        }
        bytes.push(b'\n');
        self.stream
            .write_all(&bytes)
            .map_err(|_| "SV1 write failed".into())
    }
}

/// Whether a message for `id` reaches the channel `channel`
/// in group `group` (0 is no group).
pub(super) fn addressed_to(id: u32, channel: u32, group: u32) -> bool {
    id == channel || (group != 0 && id == group)
}

#[cfg(test)]
mod tests {
    use super::*;

    // What: a preferred source brings devices back only after serving for
    // 30 seconds without a break; a break starts the count again, and being
    // marked healthy again while healthy does not.
    // Look here if: Preferred changes.
    #[test]
    fn preferred_sources_bring_devices_back_after_30_seconds_of_service() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let preferred = Preferred::default();
        assert!(!preferred.should_return(start));
        preferred.set(true, start);
        preferred.set(true, at(10));
        assert!(!preferred.should_return(at(29)));
        assert!(preferred.should_return(at(30)));
        preferred.set(false, at(31));
        assert!(!preferred.should_return(at(40)));
        preferred.set(true, at(41));
        assert!(!preferred.should_return(at(70)));
        assert!(preferred.should_return(at(71)));
    }

    #[test]
    fn setup_reply_accepts_extended_channels_but_rejects_fixed_version() {
        for (version, flags, message_type, channel, extension, expected) in [
            (2, 0, 1, false, 0, true),
            (2, 2, 1, false, 0, true),
            (2, 1, 1, false, 0, false),
            (2, 3, 1, false, 0, false),
            (2, 1 << 31, 1, false, 0, false),
            (3, 0, 1, false, 0, false),
            (2, 0, 2, false, 0, false),
            (2, 0, 1, true, 0, false),
            (2, 0, 1, false, 42, false),
        ] {
            use stratum_core::codec_sv2::{EncodableFrame, MessageFrame};
            let frame = MessageFrame::from_message(
                SetupConnectionSuccess {
                    used_version: version,
                    flags,
                },
                message_type,
                extension,
                channel,
            )
            .unwrap();
            let mut bytes = vec![0; frame.encoded_length()];
            frame.encode_into(&mut bytes).unwrap();
            let frame = SerializedFrame::from_bytes(bytes).unwrap();
            assert_eq!(validate_setup_reply(frame, false).is_ok(), expected, "version={version}, flags={flags}, type={message_type}, channel={channel}, extension={extension}");
        }
    }

    fn bridge_for(remote: bool) -> Bridge {
        let target = [255; 32];
        let prefix = [7; 16];
        Bridge::new(
            OpenExtendedMiningChannelSuccess {
                request_id: 1,
                channel_id: 3,
                group_channel_id: 0,
                target: (&target).into(),
                extranonce_size: 8,
                extranonce_prefix: prefix.as_slice().try_into().unwrap(),
            },
            remote,
            None,
            None,
        )
        .unwrap()
    }
    fn bridge() -> Bridge {
        bridge_for(false)
    }
    fn ready_for(remote: bool) -> Bridge {
        let mut bridge = bridge_for(remote);
        bridge
            .request(json!({"id":1,"method":"mining.subscribe","params":[]}))
            .unwrap();
        bridge
            .request(json!({"id":2,"method":"mining.authorize","params":["worker", "unused"]}))
            .unwrap();
        bridge
            .user
            .active
            .insert(4, (0x20000000, bridge.user.target));
        bridge
    }
    fn ready() -> Bridge {
        ready_for(false)
    }
    fn submit(id: u64) -> Value {
        json!({"id":id,"method":"mining.submit","params":["worker","4","0000000000000000","00000001","00000002"]})
    }
    /// At a remote pool the device rolls four extranonce2 bytes.
    fn remote_submit(id: u64) -> Value {
        json!({"id":id,"method":"mining.submit","params":["worker","4","00000000","00000001","00000002"]})
    }

    /// An extended job and its parent, for a channel or group.
    fn group_job(channel_id: u32, job_id: u32) -> SerializedFrame {
        encoded(
            NewExtendedMiningJob {
                channel_id,
                job_id,
                ntime_start: binary_sv2::Sv2Option::new(None),
                version: 0x20000000,
                version_rolling_allowed: true,
                merkle_path: Vec::<binary_sv2::U256>::new().try_into().unwrap(),
                coinbase_tx_prefix: [1u8; 32].as_slice().try_into().unwrap(),
                coinbase_tx_suffix: [2u8; 32].as_slice().try_into().unwrap(),
            },
            MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
            true,
        )
        .unwrap()
    }

    fn group_parent(channel_id: u32, job_id: u32) -> SerializedFrame {
        encoded(
            SetNewPrevHash {
                channel_id,
                job_id,
                prev_hash: (&[0u8; 32]).into(),
                ntime_start: 1700000000,
                nbits: 0x1d00ffff,
            },
            MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
            true,
        )
        .unwrap()
    }

    /// A pool bridge whose device channel 3 sits in group 9, as SRI pools
    /// put every extended channel in its connection's group.
    fn grouped_bridge(donation: Option<DonationRoute>) -> Bridge {
        let mut bridge = Bridge::new(
            OpenExtendedMiningChannelSuccess {
                request_id: 1,
                channel_id: 3,
                group_channel_id: 9,
                target: (&[255u8; 32]).into(),
                extranonce_size: 8,
                extranonce_prefix: [7u8; 4].as_slice().try_into().unwrap(),
            },
            true,
            donation,
            None,
        )
        .unwrap();
        bridge
            .request(json!({"id":1,"method":"mining.subscribe","params":[]}))
            .unwrap();
        bridge
            .request(json!({"id":2,"method":"mining.authorize","params":["worker", ""]}))
            .unwrap();
        bridge
    }

    // What: jobs and parents addressed to the group reach the device as
    // clean notifies, and a same-parent group refresh follows without
    // reconnecting; an unknown id is still refused.
    // Look here if: lanes_for or the job and parent arms change.
    #[test]
    fn a_group_job_and_activation_reach_firmware() {
        let mut bridge = grouped_bridge(None);
        bridge.upstream(group_job(9, 5)).unwrap();
        let notified = bridge.upstream(group_parent(9, 5)).unwrap().0;
        let notify = notified
            .iter()
            .find(|message| message["method"] == "mining.notify")
            .expect("a notify");
        assert_eq!(notify["params"][0], "5");
        assert_eq!(notify["params"][8], true);
        // A same-parent refresh to the group (a job with a time is
        // immediate): kept work, clean false.
        let immediate = encoded(
            NewExtendedMiningJob {
                channel_id: 9,
                job_id: 6,
                ntime_start: binary_sv2::Sv2Option::new(Some(1700000000)),
                version: 0x20000000,
                version_rolling_allowed: true,
                merkle_path: Vec::<binary_sv2::U256>::new().try_into().unwrap(),
                coinbase_tx_prefix: [1u8; 32].as_slice().try_into().unwrap(),
                coinbase_tx_suffix: [2u8; 32].as_slice().try_into().unwrap(),
            },
            MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
            true,
        )
        .unwrap();
        let refreshed = bridge.upstream(immediate).unwrap().0;
        let notify = refreshed
            .iter()
            .find(|message| message["method"] == "mining.notify")
            .expect("a refresh");
        assert_eq!(notify["params"][0], "6");
        assert_eq!(notify["params"][8], false);
        assert_eq!(
            bridge.upstream(group_job(99, 7)).err().as_deref(),
            Some("unexpected firmware job")
        );
    }

    // What: a group job feeds the device's lane and the donation's when both
    // are in the group, so the work clock can switch the device by job alone.
    #[test]
    fn a_group_job_feeds_both_lanes_and_the_device_switches_by_job_alone() {
        let rate = Arc::new(RwLock::new("100".parse::<BchDonation>().unwrap()));
        let mut bridge = grouped_bridge(Some(DonationRoute {
            identity: "donation".into(),
            rate: rate.clone(),
            fallback: None,
        }));
        bridge.upstream(group_job(9, 5)).unwrap();
        bridge.upstream(group_parent(9, 5)).unwrap();
        bridge
            .donation_request()
            .unwrap()
            .expect("donation channel");
        let opened = encoded(
            OpenExtendedMiningChannelSuccess {
                request_id: DONATION_REQUEST,
                channel_id: 11,
                group_channel_id: 9,
                target: (&[255u8; 32]).into(),
                extranonce_size: 10,
                extranonce_prefix: [9u8; 2].as_slice().try_into().unwrap(),
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
            false,
        )
        .unwrap();
        bridge.upstream(opened).unwrap();
        // One group job and parent: both lanes get them.
        bridge.upstream(group_job(9, 6)).unwrap();
        bridge.upstream(group_parent(9, 6)).unwrap();
        assert!(bridge.lane(true).unwrap().active.contains_key(&6));
        assert!(bridge.user.active.contains_key(&6));
        let switched = bridge.tick(Instant::now()).unwrap();
        assert_eq!(switched[1]["params"][0], (6 | DONATION_JOBS).to_string());
    }

    // What: SetGroupChannel moves the device's lane to another group, whose
    // jobs it then takes; ids of neither its channel nor its group are still
    // refused.
    #[test]
    fn set_group_channel_moves_a_lane_and_other_ids_are_still_refused() {
        let mut bridge = grouped_bridge(None);
        let moved = encoded(
            SetGroupChannel {
                group_channel_id: 12,
                channel_ids: vec![3u32].try_into().unwrap(),
            },
            MESSAGE_TYPE_SET_GROUP_CHANNEL,
            false,
        )
        .unwrap();
        assert!(bridge.upstream(moved).unwrap().0.is_empty());
        assert_eq!(bridge.user.group, 12);
        bridge.upstream(group_job(12, 5)).unwrap();
        assert!(bridge.upstream(group_parent(12, 5)).is_ok());
        assert!(bridge.upstream(group_job(9, 6)).is_err(), "the old group");
        assert!(bridge.upstream(group_job(3, 6)).is_ok(), "its own channel");
    }

    // What: closing the group closes the device's lane: the adapter ends the
    // connection so the device reconnects for a new channel.
    #[test]
    fn closing_the_group_closes_its_lanes() {
        let mut bridge = grouped_bridge(None);
        let close = encoded(
            CloseChannel {
                channel_id: 9,
                reason_code: "bye".try_into().unwrap(),
            },
            MESSAGE_TYPE_CLOSE_CHANNEL,
            true,
        )
        .unwrap();
        assert_eq!(
            bridge.upstream(close).err().as_deref(),
            Some("SV2 upstream closed the channel")
        );
        assert!(addressed_to(9, 3, 9) && addressed_to(3, 3, 9));
        assert!(!addressed_to(0, 3, 0) && !addressed_to(9, 3, 0));
    }

    // What: a remote pool that opens the donation channel but refuses its
    // shares, or never answers them, ends the donation at that pool after
    // DONATION_REFUSALS in a row and the device mines its own channel again;
    // an accepted donation share starts the count over.
    // Look here if: `donation_refused` or `expire_verdicts` changes.
    #[test]
    fn a_pool_that_refuses_donation_shares_sends_the_device_back_to_its_channel() {
        let donating = || {
            let rate: BchDonation = "1.5".parse().unwrap();
            let mut bridge = Bridge::new(
                OpenExtendedMiningChannelSuccess {
                    request_id: 1,
                    channel_id: 3,
                    group_channel_id: 0,
                    target: (&[255u8; 32]).into(),
                    extranonce_size: 8,
                    extranonce_prefix: [7u8; 4].as_slice().try_into().unwrap(),
                },
                true,
                Some(DonationRoute {
                    identity: "donation".into(),
                    rate: Arc::new(RwLock::new(rate)),
                    fallback: None,
                }),
                None,
            )
            .unwrap();
            bridge
                .request(json!({"id":1,"method":"mining.subscribe","params":[]}))
                .unwrap();
            bridge
                .request(json!({"id":2,"method":"mining.authorize","params":["worker", ""]}))
                .unwrap();
            bridge.upstream(group_job(3, 5)).unwrap();
            bridge.upstream(group_parent(3, 5)).unwrap();
            bridge
                .donation_request()
                .unwrap()
                .expect("donation channel");
            let opened = encoded(
                OpenExtendedMiningChannelSuccess {
                    request_id: DONATION_REQUEST,
                    channel_id: 9,
                    // Pickaxe's own server groups channels by payout, so the
                    // donation's is in a group of its own.
                    group_channel_id: 12,
                    target: (&[255u8; 32]).into(),
                    extranonce_size: 8,
                    extranonce_prefix: [9u8; 4].as_slice().try_into().unwrap(),
                },
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
                false,
            )
            .unwrap();
            bridge.upstream(opened).unwrap();
            bridge.upstream(group_job(9, 5)).unwrap();
            bridge.upstream(group_parent(9, 5)).unwrap();
            // One accepted personal share makes the donation due at once.
            bridge.allocation = WorkAllocation::new(0);
            bridge.allocation.pool_accepted(&[255; 32], rate, false);
            assert!(!bridge.tick(Instant::now()).unwrap().is_empty());
            assert!(bridge.on_donation);
            bridge
        };
        let share = |bridge: &mut Bridge, nonce: u32| {
            let (_, shares) = bridge
                .request(json!({"id":100 + nonce,"method":"mining.submit","params":["worker",(5 | DONATION_JOBS).to_string(),"0a0b0c0d","00000001",format!("{nonce:08x}")]}))
                .unwrap();
            assert_eq!(shares[0].channel_id, 9);
            shares[0].sequence_number
        };
        let refuse = |bridge: &mut Bridge, sequence_number: u32| {
            let error = encoded(
                SubmitSharesError {
                    channel_id: 9,
                    sequence_number,
                    error_code: "invalid-identity".try_into().unwrap(),
                },
                MESSAGE_TYPE_SUBMIT_SHARES_ERROR,
                true,
            )
            .unwrap();
            bridge.upstream(error).unwrap().0
        };
        let mut bridge = donating();
        let mut nonce = 0;
        for _ in 1..DONATION_REFUSALS {
            nonce += 1;
            let sequence = share(&mut bridge, nonce);
            assert!(refuse(&mut bridge, sequence).is_empty());
        }
        // An accepted donation share starts the count over.
        nonce += 1;
        let sequence = share(&mut bridge, nonce);
        let accepted = encoded(
            SubmitSharesSuccess {
                channel_id: 9,
                last_sequence_number: sequence,
                new_submits_accepted_count: 1,
                new_shares_sum: 0,
            },
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
            true,
        )
        .unwrap();
        bridge.upstream(accepted).unwrap();
        for _ in 1..DONATION_REFUSALS {
            nonce += 1;
            let sequence = share(&mut bridge, nonce);
            assert!(refuse(&mut bridge, sequence).is_empty());
        }
        assert!(bridge.on_donation);
        nonce += 1;
        let sequence = share(&mut bridge, nonce);
        // The next refusal ends the donation: a clean job on its own channel.
        let back = refuse(&mut bridge, sequence);
        assert_eq!(back.last().unwrap()["params"][0], "5");
        assert_eq!(back.last().unwrap()["params"][8], true);
        assert!(!bridge.on_donation);
        assert!(matches!(bridge.donation, Donation::Unavailable));
        assert_eq!(
            bridge.adapter_issue,
            Some("the pool refuses the donation's shares")
        );
        assert!(bridge.tick(Instant::now()).unwrap().is_empty());
        // The channel stays open at the pool: its late verdicts and new jobs
        // are ignored, and the session goes on; other unknown ids still end it.
        nonce += 1;
        assert!(refuse(&mut bridge, nonce).is_empty());
        for frame in [
            group_job(9, 6),
            group_parent(9, 6),
            group_job(12, 7),
            group_parent(12, 7),
        ] {
            let (messages, verdicts) = bridge.upstream(frame).unwrap();
            assert!(messages.is_empty() && verdicts.is_empty());
        }
        assert!(bridge.upstream(group_job(77, 6)).is_err());

        // Verdicts the pool never sends count the same way.
        let mut bridge = donating();
        for nonce in 1..=DONATION_REFUSALS {
            share(&mut bridge, nonce);
        }
        assert!(bridge.expire_verdicts().unwrap().is_empty());
        let long_ago = Instant::now()
            .checked_sub(REMOTE_VERDICT + Duration::from_secs(1))
            .unwrap();
        for pending in bridge.lane_mut(true).unwrap().pending.values_mut() {
            pending.sent = long_ago;
        }
        let back = bridge.expire_verdicts().unwrap();
        assert_eq!(back.last().unwrap()["params"][0], "5");
        assert!(!bridge.on_donation);
    }

    #[test]
    fn at_a_pool_the_device_switches_to_the_donation_channel_by_job_alone() {
        let timed = |channel_id: u32, job_id: u32, start: Option<u32>| {
            encoded(
                NewExtendedMiningJob {
                    channel_id,
                    job_id,
                    ntime_start: binary_sv2::Sv2Option::new(start),
                    version: 0x20000000,
                    version_rolling_allowed: true,
                    merkle_path: Vec::<binary_sv2::U256>::new().try_into().unwrap(),
                    coinbase_tx_prefix: [1u8; 32].as_slice().try_into().unwrap(),
                    coinbase_tx_suffix: [2u8; 32].as_slice().try_into().unwrap(),
                },
                MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
                true,
            )
            .unwrap()
        };
        let job = |channel_id: u32, job_id: u32| timed(channel_id, job_id, None);
        let parent = |channel_id: u32, job_id: u32| {
            encoded(
                SetNewPrevHash {
                    channel_id,
                    job_id,
                    prev_hash: (&[0u8; 32]).into(),
                    ntime_start: 1700000000,
                    nbits: 0x1d00ffff,
                },
                MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
                true,
            )
            .unwrap()
        };
        let rate = Arc::new(RwLock::new("100".parse::<BchDonation>().unwrap()));
        let mut bridge = Bridge::new(
            OpenExtendedMiningChannelSuccess {
                request_id: 1,
                channel_id: 3,
                group_channel_id: 0,
                target: (&[255u8; 32]).into(),
                extranonce_size: 8,
                extranonce_prefix: [7u8; 4].as_slice().try_into().unwrap(),
            },
            true,
            Some(DonationRoute {
                identity: "donation".into(),
                rate: rate.clone(),
                fallback: None,
            }),
            None,
        )
        .unwrap();
        // The device's extranonce is the adapter's: four bytes, four to roll.
        let (subscribed, _) = bridge
            .request(json!({"id":1,"method":"mining.subscribe","params":[]}))
            .unwrap();
        let extranonce1 = hex::decode(subscribed[0]["result"][1].as_str().unwrap()).unwrap();
        assert_eq!(extranonce1.len(), 4);
        assert_eq!(subscribed[0]["result"][2], 4);
        assert!(
            bridge.donation_request().unwrap().is_none(),
            "not before authorize"
        );
        bridge
            .request(json!({"id":2,"method":"mining.authorize","params":["worker", ""]}))
            .unwrap();
        // Its own channel's prefix is in the coinbase part the device gets.
        bridge.upstream(job(3, 5)).unwrap();
        let own = bridge.upstream(parent(3, 5)).unwrap().0;
        assert_eq!(
            own[1]["params"][2],
            format!("{}{}", "01".repeat(32), "07".repeat(4))
        );
        // The donation channel opens once the device is ready.
        let open = bridge
            .donation_request()
            .unwrap()
            .expect("donation channel");
        assert_eq!(open.request_id, DONATION_REQUEST);
        assert!(bridge.donation_request().unwrap().is_none());
        let opened = encoded(
            OpenExtendedMiningChannelSuccess {
                request_id: DONATION_REQUEST,
                channel_id: 9,
                group_channel_id: 0,
                target: (&[255u8; 32]).into(),
                extranonce_size: 10,
                extranonce_prefix: [9u8; 2].as_slice().try_into().unwrap(),
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
            false,
        )
        .unwrap();
        assert!(bridge.upstream(opened).unwrap().0.is_empty());
        bridge.upstream(job(9, 5)).unwrap();
        // Its jobs are kept while the device mines its own channel.
        assert!(bridge.upstream(parent(9, 5)).unwrap().0.is_empty());
        // At 100% the work clock switches the device at once, with a clean
        // job of its own number; the pool granted ten bytes, so two pad.
        let switched = bridge.tick(Instant::now()).unwrap();
        assert_eq!(switched[0]["method"], "mining.set_difficulty");
        assert_eq!(switched[1]["params"][0], (5 | DONATION_JOBS).to_string());
        assert_eq!(switched[1]["params"][8], true);
        assert_eq!(
            switched[1]["params"][2],
            format!("{}{}{}", "01".repeat(32), "09".repeat(2), "00".repeat(2))
        );
        // A share for that job goes to the donation channel.
        let (replies, shares) = bridge
            .request(json!({"id":3,"method":"mining.submit","params":["worker",(5 | DONATION_JOBS).to_string(),"0a0b0c0d","00000001","00000002"]}))
            .unwrap();
        assert_eq!(replies, vec![json!({"id":3,"result":true,"error":null})]);
        assert_eq!((shares[0].channel_id, shares[0].job_id), (9, 5));
        let mut expected = vec![0, 0];
        expected.extend(&extranonce1);
        expected.extend([0x0a, 0x0b, 0x0c, 0x0d]);
        assert_eq!(shares[0].extranonce.as_ref(), expected.as_slice());
        // At 0% it goes back to its own channel, whose newest job names a
        // start time after its parent's: the device starts at the job's.
        let newer = timed(3, 6, Some(1_700_000_010));
        assert!(bridge.upstream(newer).unwrap().0.is_empty());
        *rate.write().unwrap() = "0".parse().unwrap();
        let back = bridge.tick(Instant::now()).unwrap();
        assert_eq!(back[1]["params"][0], "6");
        assert_eq!(back[1]["params"][7], format!("{:08x}", 1_700_000_010));
        assert_eq!(back[1]["params"][8], true);
        // A closed donation channel stops the donation and tells the row.
        *rate.write().unwrap() = "100".parse().unwrap();
        assert!(!bridge.tick(Instant::now()).unwrap().is_empty());
        let close = encoded(
            CloseChannel {
                channel_id: 9,
                reason_code: "bye".try_into().unwrap(),
            },
            MESSAGE_TYPE_CLOSE_CHANNEL,
            true,
        )
        .unwrap();
        let after = bridge.upstream(close).unwrap().0;
        assert_eq!(after[1]["params"][0], "6");
        assert_eq!(
            bridge.adapter_issue,
            Some("the pool closed the donation channel")
        );
        assert!(bridge.tick(Instant::now()).unwrap().is_empty());
        assert!(bridge.donation_request().unwrap().is_none());
    }

    /// A bridge the pool granted 0x4C54, channel 3 in group 9.
    fn large_bridge() -> Bridge {
        grouped_bridge(None).with_extensions(Extensions {
            large: true,
            ..Extensions::default()
        })
    }

    fn chunk(channel_id: u32, job_id: u32, bytes: &[u8]) -> SerializedFrame {
        NewExtendedMiningJobCoinbaseSuffix {
            channel_id,
            job_id,
            chunk: bytes.to_vec(),
        }
        .frame()
        .unwrap()
    }

    /// A future job on `channel_id` as a pool sends it, chunks first, with
    /// `depth` merkle branches.
    fn large_job(channel_id: u32, job_id: u32, suffix: &[u8], depth: u8) -> Vec<SerializedFrame> {
        let (chunks, tail) =
            super::super::chunks::split(suffix, NewExtendedMiningJobCoinbaseSuffix::HEAD);
        let mut frames: Vec<_> = chunks
            .into_iter()
            .map(|bytes| chunk(channel_id, job_id, bytes))
            .collect();
        let path: Vec<[u8; 32]> = (0..depth).map(|level| [level; 32]).collect();
        let mut core = group_job(channel_id, job_id);
        let mut core: NewExtendedMiningJob = binary_sv2::from_bytes(core.payload()).unwrap();
        core.merkle_path = path
            .iter()
            .map(|hash| hash.into())
            .collect::<Vec<binary_sv2::U256>>()
            .try_into()
            .unwrap();
        core.coinbase_tx_suffix = tail.try_into().unwrap();
        frames.push(encoded(core, MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB, true).unwrap());
        frames
    }

    /// The mining.notify `frames` end in.
    fn notify(bridge: &mut Bridge, frames: Vec<SerializedFrame>) -> Value {
        let mut last = Value::Null;
        for frame in frames {
            if let Some(message) = bridge.upstream(frame).unwrap().0.pop() {
                last = message;
            }
        }
        assert_eq!(last["method"], "mining.notify");
        last
    }

    // A large coinbase for SV1 firmware
    // What: coinb2 is the whole suffix, byte for byte, at 65,535 bytes (no
    // chunk), 65,536 (one) and the coinbase size limit, whether the job came
    // to the channel or its group; all 32 merkle branches reach the
    // firmware; one byte over the limit ends the session. The largest line
    // is taken by `Lines::write` (CHIP conformance TR-01, TR-02, TR-03).
    // Look here if: `activate`, `suffix_chunk` or MAX_NOTIFY_LINE change.
    #[test]
    fn a_large_coinbase_reaches_sv1_firmware_whole() {
        // The job's 32-byte prefix, the pool's 4 and the 8 miner bytes.
        let most = MAX_TX_SIZE as usize - 32 - 4 - 8;
        for (channel, size) in [(3, 65_535), (3, 65_536), (9, 65_536), (3, most)] {
            let suffix: Vec<u8> = (0..size).map(|at| (at % 251) as u8).collect();
            let mut frames = large_job(channel, 1, &suffix, 32);
            assert_eq!(frames.len(), 1 + usize::from(size > 65_535));
            frames.push(group_parent(channel, 1));
            let message = notify(&mut large_bridge(), frames);
            assert!(message["params"][3] == hex::encode(&suffix), "{size}");
            let branches = message["params"][4].as_array().unwrap();
            assert_eq!(branches.len(), 32);
            assert_eq!(branches[31], hex::encode([31u8; 32]));
            if size == most {
                let length = serde_json::to_vec(&message).unwrap().len();
                assert!((2_000_000..MAX_NOTIFY_LINE).contains(&length), "{length}");
            }
        }
        let mut over = large_job(3, 1, &vec![1; most + 1], 0);
        let last = over.pop().unwrap();
        let mut bridge = large_bridge();
        for frame in over {
            bridge.upstream(frame).unwrap();
        }
        assert!(bridge.upstream(last).is_err());
    }

    // What: another job of the channel or a new parent drops the chunks of
    // a job that never came; an empty chunk, one without the channel bit,
    // another 0x4C54 message, one for a channel that is not the adapter's
    // and an ungranted one end the session; an unknown extension's frame is
    // discarded, whatever its message type (CHIP "Handshake Rules" rule 5,
    // "Chunking Rules" rules 1 and 9).
    #[test]
    fn stale_chunks_are_dropped_and_broken_ones_end_the_session() {
        let own = |bridge: &mut Bridge, job| {
            let mut frames = large_job(3, job, &[4; 10], 0);
            frames.push(group_parent(3, job));
            notify(bridge, frames)["params"][3] == hex::encode([4; 10])
        };
        let mut bridge = large_bridge();
        bridge.upstream(chunk(3, 1, &[9; 100])).unwrap();
        assert!(own(&mut bridge, 2), "another job");
        bridge.upstream(chunk(3, 3, &[9; 100])).unwrap();
        for frame in large_job(3, 4, &[4; 10], 0) {
            bridge.upstream(frame).unwrap();
        }
        bridge.upstream(chunk(3, 5, &[9; 100])).unwrap();
        bridge.upstream(group_parent(3, 4)).unwrap();
        assert!(own(&mut bridge, 5), "a new parent");
        let raw = |kind, channel, payload: &[u8]| {
            super::super::wire::extension_frame(LARGE_TEMPLATES, kind, channel, payload).unwrap()
        };
        let mut good = chunk(3, 1, &[1]);
        let good = good.payload().to_vec();
        let kind = NEW_EXTENDED_MINING_JOB_COINBASE_SUFFIX;
        assert!(large_bridge().upstream(raw(kind, true, &good)).is_ok());
        for bad in [
            raw(kind, true, &[3, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]),
            raw(kind, false, &good),
            raw(0x06, true, &good),
            chunk(4, 1, &[1]),
        ] {
            assert!(large_bridge().upstream(bad).is_err());
        }
        assert!(grouped_bridge(None).upstream(chunk(3, 1, &[1])).is_err());
        let unknown = super::super::wire::extension_frame(
            0x0777,
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
            true,
            &[3, 0, 0, 0],
        );
        let (out, verdicts) = large_bridge().upstream(unknown.unwrap()).unwrap();
        assert!(out.is_empty() && verdicts.is_empty());
    }

    // What: the answer to the adapter's request: Success grants what it
    // lists of what was asked (the disclosure only from this server); an
    // answer to another request grants nothing; Error grants nothing, and
    // ends the session when it requires an extension the adapter does not
    // have. A pool's answer that comes after the channel still counts.
    #[test]
    fn the_adapter_reads_its_upstreams_grant() {
        let success = |request_id, supported: &[u16]| {
            RequestExtensionsSuccess {
                request_id,
                supported: supported.to_vec(),
            }
            .frame()
            .unwrap()
        };
        let both = [LARGE_TEMPLATES, MERGE_DISCLOSURE];
        for (merge_asked, request, supported, large, merge) in [
            (true, 1, &both[..], true, true),
            (false, 1, &both[..], true, false),
            (true, 1, &both[1..], false, true),
            (true, 2, &both[..], false, false),
        ] {
            let mut extensions = Extensions {
                merge_asked,
                ..Extensions::default()
            };
            assert_eq!(
                extensions.answer(&mut success(request, supported)),
                Ok(true)
            );
            assert_eq!((extensions.large, extensions.merge), (large, merge));
        }
        for (required, refused) in [(vec![], false), (vec![0x5052], true)] {
            let mut error = RequestExtensionsError {
                request_id: 1,
                unsupported: vec![LARGE_TEMPLATES],
                required,
            }
            .frame()
            .unwrap();
            let mut extensions = Extensions::default();
            assert_eq!(extensions.answer(&mut error).is_err(), refused);
            assert_eq!(extensions, Extensions::default());
        }
        let mut late = grouped_bridge(None);
        late.upstream(success(1, &[LARGE_TEMPLATES])).unwrap();
        assert!(late.extensions.large);
        late.upstream(chunk(3, 1, &[1])).unwrap();
    }

    // The disclosure relayed to SV1 firmware
    // What: firmware that asks for pickaxe-merge (and a server that sends
    // it) gets its channel's leaves and proofs as notifications; another
    // channel's are not its own; firmware that did not ask gets nothing, and
    // a server without the extension answers the request with false.
    // Look here if: `merge_message` or the configure answer changes.
    #[test]
    fn firmware_that_asks_gets_its_leaves_and_proofs() {
        use super::super::merge::{
            disclosure::{JobLeaves, WinProof, EXTENSION, JOB_LEAVES, WIN_PROOF},
            set::{tests::test_set, AuxJob, LeafTerms},
        };
        let open = || OpenExtendedMiningChannelSuccess {
            request_id: 1,
            channel_id: 3,
            group_channel_id: 0,
            target: (&[255u8; 32]).into(),
            extranonce_size: 8,
            extranonce_prefix: [7u8; 16].as_slice().try_into().unwrap(),
        };
        let job = AuxJob::build(&test_set(), &LeafTerms::plain(&[0x51]));
        let leaves = |channel| {
            super::super::wire::extension_frame(
                EXTENSION,
                JOB_LEAVES,
                true,
                &JobLeaves::from_job(channel, 7, &job).encode(),
            )
            .unwrap()
        };
        let configure = |bridge: &mut Bridge| {
            bridge
                .request(
                    json!({"id":1,"method":"mining.configure","params":[["pickaxe-merge"],{}]}),
                )
                .unwrap()
                .0
        };
        let merge = Extensions {
            merge: true,
            ..Extensions::default()
        };
        let mut bridge = Bridge::new(open(), false, None, None)
            .unwrap()
            .with_extensions(merge);
        let answer = configure(&mut bridge);
        assert_eq!(answer[0]["result"]["pickaxe-merge"], true);
        let out = bridge.upstream(leaves(3)).unwrap().0;
        assert_eq!(out[0]["method"], "pickaxe.merge_leaves");
        assert_eq!(out[0]["params"][0], "7");
        assert_eq!(out[0]["params"][1], hex::encode(job.output));
        assert!(bridge.upstream(leaves(4)).unwrap().0.is_empty());
        let proof = WinProof {
            channel: 3,
            job: 7,
            category: [1; 32],
            proof: vec![2; 10],
            split: Default::default(),
        };
        let frame =
            super::super::wire::extension_frame(EXTENSION, WIN_PROOF, true, &proof.encode())
                .unwrap();
        let out = bridge.upstream(frame).unwrap().0;
        assert_eq!(out[0]["method"], "pickaxe.merge_proof");
        assert_eq!(out[0]["params"][2], hex::encode([2; 10]));
        assert_eq!(out[0]["params"][3], "");
        // Firmware that did not ask, and a server without the extension.
        let mut quiet = Bridge::new(open(), false, None, None)
            .unwrap()
            .with_extensions(merge);
        assert!(quiet.upstream(leaves(3)).unwrap().0.is_empty());
        let mut without = Bridge::new(open(), false, None, None).unwrap();
        assert_eq!(configure(&mut without)[0]["result"]["pickaxe-merge"], false);
        assert!(
            without.upstream(leaves(3)).is_err(),
            "leaves the server never granted"
        );
    }

    // One donation at a pool
    #[test]
    fn a_login_names_a_donation_only_after_its_options_comma() {
        assert!(!names_donation("bchtest:qq.rig"));
        assert!(!names_donation("bchtest:qq.donation=1"));
        assert!(names_donation("bchtest:qq.rig,donation=0"));
        assert!(names_donation("bchtest:qq.rig,pickaxe-donation=0"));
        assert!(names_donation("bchtest:qq,p2p=bchtest:qz, donation=2"));
        assert!(!names_donation("bchtest:qq,p2p=bchtest:qz"));
    }

    // The donation channel at an older
    // pool
    // What: once the device's channel opened naming `,pickaxe-donation=0`,
    // a refused donation channel is asked again naming it too; without the
    // 0, or with P2Pool's share-address fallback, the route is unchanged.
    #[test]
    fn the_donation_channel_names_the_devices_zero_once_refused() {
        let donation = crate::donation::bch::address(crate::config::MiningNetwork::Chipnet);
        let route = DonationRoute {
            identity: donation.to_owned(),
            rate: Arc::new(RwLock::new(BchDonation::default())),
            fallback: None,
        };
        let upstream = Upstream {
            identity: "bchtest:qq.rig".into(),
            remote: true,
            donation: Some(route.clone()),
            ..Upstream::local("127.0.0.1:3336".parse().unwrap(), [1; 32])
        };
        let zeroed = donation_route(&route, &upstream, "bchtest:qq.rig,pickaxe-donation=0", true);
        assert_eq!(zeroed.identity, donation);
        assert_eq!(
            zeroed.fallback,
            Some(format!("{donation},pickaxe-donation=0"))
        );
        // Never P2Pool's own `donation=` key.
        assert!(!zeroed.fallback.as_deref().unwrap().contains(",donation="));
        let plain = donation_route(&route, &upstream, "bchtest:qq.rig", false);
        assert_eq!(plain.fallback, None);
        let shared = DonationRoute {
            fallback: Some("bare".into()),
            ..route.clone()
        };
        let kept = donation_route(
            &shared,
            &upstream,
            "bchtest:qq.rig,pickaxe-donation=0",
            true,
        );
        assert_eq!(kept.fallback, Some("bare".into()));
        // The retry itself follows the fallback (see
        // `a_refused_donation_identity_retries_once_under_the_fallback`).
    }

    #[test]
    fn a_public_pool_opens_the_device_channel_under_its_username() {
        let mut bridge = Bridge::public();
        let (subscribed, _) = bridge
            .request(json!({"id":1,"method":"mining.subscribe","params":[]}))
            .unwrap();
        assert_eq!(subscribed[0]["result"][2], 4);
        // The answer waits for the server, which checks the payout.
        let (replies, _) = bridge
            .request(json!({"id":2,"method":"mining.authorize","params":["bchtest:qq.rig"]}))
            .unwrap();
        assert!(replies.is_empty());
        assert!(!bridge.ready());
        let open = bridge.channel_request().unwrap().expect("channel request");
        assert_eq!(open.request_id, 1);
        assert_eq!(open.user_identity.as_utf8_or_hex(), "bchtest:qq.rig");
        assert!(bridge.channel_request().unwrap().is_none());
        // Refused: the device hears why and may try again.
        let refused = encoded(
            OpenMiningChannelError {
                request_id: 1,
                error_code: "unknown-user".try_into().unwrap(),
            },
            MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR,
            false,
        )
        .unwrap();
        let replies = bridge.upstream(refused).unwrap().0;
        assert_eq!(replies[0]["id"], 2);
        assert_eq!(replies[0]["error"][0], 24);
        bridge
            .request(json!({"id":3,"method":"mining.authorize","params":["bchtest:qq"]}))
            .unwrap();
        assert!(bridge.channel_request().unwrap().is_some());
        let opened = encoded(
            OpenExtendedMiningChannelSuccess {
                request_id: 1,
                channel_id: 4,
                group_channel_id: 0,
                target: (&[255u8; 32]).into(),
                extranonce_size: 8,
                extranonce_prefix: [5u8; 16].as_slice().try_into().unwrap(),
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
            false,
        )
        .unwrap();
        let replies = bridge.upstream(opened).unwrap().0;
        assert_eq!(replies, vec![json!({"id":3,"result":true,"error":null})]);
        assert!(bridge.ready());
        assert_eq!(bridge.user.channel, 4);
    }

    #[test]
    fn a_pool_that_refuses_the_donation_channel_keeps_the_device_mining() {
        let rate = Arc::new(RwLock::new(BchDonation::default()));
        let mut bridge = Bridge::new(
            OpenExtendedMiningChannelSuccess {
                request_id: 1,
                channel_id: 3,
                group_channel_id: 0,
                target: (&[255u8; 32]).into(),
                extranonce_size: 8,
                extranonce_prefix: [7u8; 4].as_slice().try_into().unwrap(),
            },
            true,
            Some(DonationRoute {
                identity: "donation".into(),
                rate,
                fallback: None,
            }),
            None,
        )
        .unwrap();
        bridge
            .request(json!({"id":1,"method":"mining.subscribe","params":[]}))
            .unwrap();
        bridge
            .request(json!({"id":2,"method":"mining.authorize","params":["worker", ""]}))
            .unwrap();
        assert!(bridge.donation_request().unwrap().is_some());
        let refused = encoded(
            OpenMiningChannelError {
                request_id: DONATION_REQUEST,
                error_code: "unknown-user".try_into().unwrap(),
            },
            MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR,
            false,
        )
        .unwrap();
        assert!(bridge.upstream(refused).unwrap().0.is_empty());
        assert_eq!(
            bridge.adapter_issue,
            Some("the pool refused the donation channel")
        );
        assert!(bridge.tick(Instant::now()).unwrap().is_empty());
        // This server's own listener never gets a donation channel.
        let mut local = ready();
        assert!(local.donation_request().unwrap().is_none());
        assert!(local.tick(Instant::now()).unwrap().is_empty());
    }

    // A refused donation identity is followed once by the
    // fallback; a second refusal drops the donation.
    // A P2Pool node that needs a share address is asked once
    // more with it, and the donation names its share address too; a refused
    // share address is never dropped.
    #[test]
    fn a_p2pool_login_is_asked_again_with_its_share_address_only() {
        let payout = crate::donation::bch::address(crate::config::MiningNetwork::Chipnet);
        let share = crate::tx::p2pool_share_address(payout).unwrap();
        let needs = Some("share-address-required");
        assert_eq!(
            p2pool_retry_identity(payout, needs),
            Some(format!("{payout},p2p={share}"))
        );
        assert_eq!(
            p2pool_retry_identity(&format!("{payout}.rig"), needs),
            Some(format!("{payout}.rig,p2p={share}"))
        );
        assert_eq!(p2pool_retry_identity(&format!("{payout},d=8"), needs), None);
        assert_eq!(p2pool_retry_identity("account.worker", needs), None);
        // Never without the share address: the node's operator would own
        // the shares.
        let refused = Some("invalid-share-address");
        assert_eq!(
            p2pool_retry_identity(&format!("{payout},p2p={share}"), refused),
            None
        );
        assert_eq!(p2pool_retry_identity(payout, refused), None);
        assert_eq!(p2pool_retry_identity(payout, Some("unknown-user")), None);
        assert_eq!(p2pool_retry_identity(payout, None), None);

        let route = DonationRoute {
            identity: payout.into(),
            rate: Arc::new(RwLock::new(BchDonation::default())),
            fallback: None,
        };
        let named = route.naming_share();
        assert_eq!(named.identity, format!("{payout},p2p={share}"));
        assert_eq!(named.fallback.as_deref(), Some(payout));
        assert_eq!(named.naming_share().identity, named.identity);
    }

    #[test]
    fn a_refused_donation_identity_retries_once_under_the_fallback() {
        let mut bridge = Bridge::new(
            OpenExtendedMiningChannelSuccess {
                request_id: 1,
                channel_id: 3,
                group_channel_id: 0,
                target: (&[255u8; 32]).into(),
                extranonce_size: 8,
                extranonce_prefix: [7u8; 4].as_slice().try_into().unwrap(),
            },
            true,
            Some(DonationRoute {
                identity: "donation,p2p=share".into(),
                rate: Arc::new(RwLock::new(BchDonation::default())),
                fallback: Some("donation".into()),
            }),
            None,
        )
        .unwrap();
        bridge
            .request(json!({"id":1,"method":"mining.subscribe","params":[]}))
            .unwrap();
        bridge
            .request(json!({"id":2,"method":"mining.authorize","params":["worker", ""]}))
            .unwrap();
        let refused = || {
            encoded(
                OpenMiningChannelError {
                    request_id: DONATION_REQUEST,
                    error_code: "invalid-share-address".try_into().unwrap(),
                },
                MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR,
                false,
            )
            .unwrap()
        };
        assert!(bridge.donation_request().unwrap().is_some());
        assert!(bridge.upstream(refused()).unwrap().0.is_empty());
        assert_eq!(bridge.adapter_issue, None);
        assert_eq!(bridge.route.as_ref().unwrap().identity, "donation");
        assert!(bridge.donation_request().unwrap().is_some());
        assert!(bridge.upstream(refused()).unwrap().0.is_empty());
        assert_eq!(
            bridge.adapter_issue,
            Some("the pool refused the donation channel")
        );
    }

    #[test]
    fn a_new_target_reaches_firmware_with_the_next_job_without_flushing_work() {
        let job = |job_id: u32, ntime_start: Option<u32>| {
            encoded(
                NewExtendedMiningJob {
                    channel_id: 3,
                    job_id,
                    ntime_start: binary_sv2::Sv2Option::new(ntime_start),
                    version: 0x20000000,
                    version_rolling_allowed: true,
                    merkle_path: Vec::<binary_sv2::U256>::new().try_into().unwrap(),
                    coinbase_tx_prefix: [1u8; 32].as_slice().try_into().unwrap(),
                    coinbase_tx_suffix: [2u8; 32].as_slice().try_into().unwrap(),
                },
                MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
                true,
            )
            .unwrap()
        };
        let mut bridge = ready();
        assert!(bridge.upstream(job(5, None)).unwrap().0.is_empty());
        let parent = encoded(
            SetNewPrevHash {
                channel_id: 3,
                job_id: 5,
                prev_hash: (&[0u8; 32]).into(),
                ntime_start: 1700000000,
                nbits: 0x1d00ffff,
            },
            MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
            true,
        )
        .unwrap();
        let first = bridge.upstream(parent).unwrap().0;
        assert_eq!(first[0]["method"], "mining.set_difficulty");
        assert_eq!(first[1]["params"][8], true);
        // Vardiff: a new target, then an immediate job on the same block.
        let target = super::super::template::compact_target(0x1b0ffff0).unwrap();
        let set = encoded(
            SetTarget {
                channel_id: 3,
                target: (&target).into(),
            },
            MESSAGE_TYPE_SET_TARGET,
            true,
        )
        .unwrap();
        assert!(bridge.upstream(set).unwrap().0.is_empty());
        // Switching back before the next job must retain the old difficulty.
        assert_eq!(bridge.switched().unwrap(), first);
        let next = bridge.upstream(job(6, Some(1700000000))).unwrap().0;
        assert_eq!(next[0]["method"], "mining.set_difficulty");
        assert!((next[0]["params"][0].as_f64().unwrap() - 4096.0).abs() < 0.01);
        assert_eq!(next[1]["method"], "mining.notify");
        // Work in flight is kept: no clean_jobs, and the older job still counts.
        assert_eq!(next[1]["params"][8], false);
        assert!(bridge.user.active.contains_key(&5) && bridge.user.active.contains_key(&6));
        // A delayed old-job share and a new-job share carry different weights.
        for (id, number, expected) in [(70, "5", [255; 32]), (71, "6", target)] {
            let mut share = submit(id);
            share["params"][1] = json!(number);
            bridge.request(share).unwrap();
            assert_eq!(bridge.user.pending[&((id - 70) as u32)].target, expected);
        }
    }

    // What: the rate a translated channel declares must land the pool's own
    // first difficulty on the configured start difficulty: p2poolv2 settles
    // on `round(rate / (2^32 * TARGET_DRR))` from the declared f32, so the
    // rate meaning `difficulty` is `difficulty * 2^32 * 0.3`, rounded up
    // here and never down, or the pool starts the device easier than asked.
    // Why: the declaration is the pool's only input for its first difficulty.
    // Look here if: translated devices start at a difficulty other than the
    // configured one at a pool that sets it from the declared rate.
    #[test]
    fn the_declared_hashrate_lands_the_pools_first_difficulty_on_the_start() {
        /// p2poolv2's `initial_difficulty` up to its minimum and maximum.
        fn pool_first_difficulty(rate: f32) -> u64 {
            let shares_per_second = f64::from(rate) / 4_294_967_296.0;
            (shares_per_second / 0.3).round() as u64
        }
        assert_eq!(nominal_hashrate(None), REMOTE_NOMINAL_HASHRATE);
        for start in [
            1u64,
            4096,
            65_536,
            200_000,
            1_000_003,
            4_000_000_000,
            1 << 32,
            1 << 40,
            (1 << 48) - 1,
        ] {
            let rate = nominal_hashrate(Some(start));
            assert!(
                pool_first_difficulty(rate) >= start,
                "start {start}, declared {rate} hashes a second, the pool gives {}",
                pool_first_difficulty(rate)
            );
        }
    }

    /// A ready bridge at a remote pool whose channel granted `target`,
    /// clamped to `start` at its open.
    fn started_bridge(target: [u8; 32], start: Option<u64>) -> Bridge {
        let mut bridge = Bridge::new(
            OpenExtendedMiningChannelSuccess {
                request_id: 1,
                channel_id: 3,
                group_channel_id: 0,
                target: (&target).into(),
                extranonce_size: 8,
                extranonce_prefix: [7u8; 4].as_slice().try_into().unwrap(),
            },
            true,
            None,
            start,
        )
        .unwrap();
        bridge
            .request(json!({"id":1,"method":"mining.subscribe","params":[]}))
            .unwrap();
        bridge
            .request(json!({"id":2,"method":"mining.authorize","params":["worker", "unused"]}))
            .unwrap();
        bridge
            .user
            .active
            .insert(4, (0x20000000, bridge.user.target));
        bridge
    }

    // What: a start difficulty is where a translated device starts, not a
    // floor: the pool's first target is clamped to it once, at the channel's
    // open (a harder grant is kept), and the pool's later SetTarget, which
    // moves difficulty in either direction, passes through untouched.
    // Why: pools adjust difficulty from the shares, including lowering it;
    // only the first set is this configuration's.
    // Look here if: a translated device starts easier than --start-difficulty,
    // or a pool cannot move its difficulty after the start.
    #[test]
    fn a_start_difficulty_clamps_the_open_target_and_later_adjustments_pass() {
        let start = 200_000;
        let wanted = super::super::command::difficulty_target(start).unwrap();
        // A pool whose first target is far easier than the start difficulty:
        // clamped to it, so the device never starts easier than asked.
        let clamped = started_bridge([255; 32], Some(start));
        assert_eq!(clamped.user.target, wanted, "the granted target is clamped");
        // A pool granting a harder target than the start difficulty keeps it.
        let harder = super::super::command::difficulty_target(400_000).unwrap();
        let kept = started_bridge(harder, Some(start));
        assert_eq!(kept.user.target, harder, "a harder grant passes");
        // Without one configured the pool's grant is untouched.
        let free = started_bridge([255; 32], None);
        assert_eq!(free.user.target, [255; 32]);
        // The pool lowers the difficulty later: it passes through, so the
        // device is not held at its start difficulty.
        let mut bridge = started_bridge([255; 32], Some(start));
        let easier = super::super::command::difficulty_target(100).unwrap();
        let set = encoded(
            SetTarget {
                channel_id: 3,
                target: (&easier).into(),
            },
            MESSAGE_TYPE_SET_TARGET,
            true,
        )
        .unwrap();
        assert!(bridge.upstream(set).unwrap().0.is_empty());
        assert_eq!(
            bridge.user.target, easier,
            "a later SetTarget passes through"
        );
    }

    #[test]
    fn acknowledgement_requires_upstream_validation_and_maps_exact_request() {
        let mut bridge = ready();
        let (replies, shares) = bridge.request(submit(9)).unwrap();
        assert!(replies.is_empty());
        assert_eq!(shares.len(), 1);
        let ack = encoded(
            SubmitSharesSuccess {
                channel_id: 3,
                last_sequence_number: 0,
                new_submits_accepted_count: 1,
                new_shares_sum: 0,
            },
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
            true,
        )
        .unwrap();
        let (replies, verdicts) = bridge.upstream(ack.clone()).unwrap();
        assert_eq!(replies, vec![json!({"id":9,"result":true,"error":null})]);
        // This server counts its own verdicts.
        assert!(verdicts.is_empty());
        assert!(bridge.upstream(ack).is_err());
        bridge.request(submit(10)).unwrap();
        let reject = encoded(
            SubmitSharesError {
                channel_id: 3,
                sequence_number: 1,
                error_code: "duplicate-share".try_into().unwrap(),
            },
            MESSAGE_TYPE_SUBMIT_SHARES_ERROR,
            true,
        )
        .unwrap();
        let replies = bridge.upstream(reject).unwrap().0;
        assert_eq!(replies[0]["id"], 10);
        assert_eq!(replies[0]["error"][0], 22);
        assert!(bridge.user.pending.is_empty());
    }

    #[test]
    fn remote_work_uses_pending_target_and_rate_only_after_acceptance() {
        let mut bridge = ready_for(true);
        let rate: BchDonation = "50".parse().unwrap();
        bridge.route = Some(DonationRoute {
            identity: "unused-in-fixture".into(),
            rate: Arc::new(std::sync::RwLock::new(rate)),
            fallback: None,
        });
        bridge.allocation = WorkAllocation::new(300_000_000_000);
        bridge.request(remote_submit(20)).unwrap();
        bridge.user.target[31] = 31; // Eight expected hashes, not one share.
        bridge.user.active.get_mut(&4).unwrap().1 = bridge.user.target;
        bridge.request(remote_submit(21)).unwrap();
        *bridge.route.as_ref().unwrap().rate.write().unwrap() = "0".parse().unwrap();
        assert!(!bridge.allocation.pool_donation_work(rate));
        let ack = |sequence| {
            encoded(
                SubmitSharesSuccess {
                    channel_id: 3,
                    last_sequence_number: sequence,
                    new_submits_accepted_count: 1,
                    new_shares_sum: 0,
                },
                MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
                true,
            )
            .unwrap()
        };
        bridge.upstream(ack(0)).unwrap();
        assert!(!bridge.allocation.pool_donation_work(rate));
        bridge.upstream(ack(1)).unwrap();
        assert!(bridge.allocation.pool_donation_work(rate));
        assert!(bridge.upstream(ack(1)).unwrap().1.is_empty());
    }

    #[test]
    fn remote_acknowledgements_preserve_work_order_across_sequence_wrap() {
        for split_batch in [false, true] {
            let mut bridge = ready_for(true);
            bridge.user.sequence = u32::MAX - 1;
            let mut targets = Vec::new();
            for id in 0..4 {
                let mut target = [255; 32];
                target[31] >>= id;
                bridge.user.active.get_mut(&4).unwrap().1 = target;
                targets.push(target);
                bridge.request(remote_submit(100 + id)).unwrap();
            }
            let ack = |last_sequence_number, new_submits_accepted_count| {
                encoded(
                    SubmitSharesSuccess {
                        channel_id: 3,
                        last_sequence_number,
                        new_submits_accepted_count,
                        new_shares_sum: 0,
                    },
                    MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
                    true,
                )
                .unwrap()
            };
            let mut credited = Vec::new();
            if split_batch {
                let verdicts = bridge.upstream(ack(u32::MAX, 2)).unwrap().1;
                assert_eq!(verdicts.len(), 2);
                credited.extend(verdicts);
                assert_eq!(
                    bridge.user.pending.keys().copied().collect::<Vec<_>>(),
                    vec![0, 1]
                );
                assert!(bridge.upstream(ack(u32::MAX, 2)).unwrap().1.is_empty());
            }
            credited.extend(
                bridge
                    .upstream(ack(1, if split_batch { 2 } else { 4 }))
                    .unwrap()
                    .1,
            );
            assert_eq!(credited.len(), targets.len());
            for (verdict, expected) in credited.iter().zip(targets) {
                assert!(matches!(verdict, ShareEvent::Accepted(target) if *target == expected));
            }
            assert!(bridge.user.pending.is_empty());
            assert!(bridge.upstream(ack(1, 4)).unwrap().1.is_empty());
        }
    }

    #[test]
    fn remote_pending_limit_discards_oldest_work_across_sequence_wrap() {
        let mut bridge = ready_for(true);
        bridge.user.sequence = u32::MAX - 2;
        for id in 0..MAX_PENDING as u64 + 3 {
            bridge.request(remote_submit(100 + id)).unwrap();
        }
        assert_eq!(bridge.user.pending.len(), MAX_PENDING);
        assert_eq!(
            bridge.user.pending.keys().copied().collect::<Vec<_>>(),
            (0..MAX_PENDING as u32).collect::<Vec<_>>()
        );
    }

    #[test]
    fn remote_unknown_or_empty_acknowledgements_do_not_credit_pending_shares() {
        let mut bridge = ready_for(true);
        bridge.request(remote_submit(100)).unwrap();
        for (last_sequence_number, new_submits_accepted_count) in [(5, 1), (0, 0)] {
            let ack = encoded(
                SubmitSharesSuccess {
                    channel_id: 3,
                    last_sequence_number,
                    new_submits_accepted_count,
                    new_shares_sum: 0,
                },
                MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
                true,
            )
            .unwrap();
            assert!(bridge.upstream(ack).unwrap().1.is_empty());
            assert_eq!(bridge.user.pending.len(), 1);
        }
    }

    #[test]
    fn a_remote_pool_gets_replies_at_once_and_its_batched_verdicts_are_counted() {
        let mut bridge = ready_for(true);
        // Firmware gets its reply as soon as the share is forwarded.
        for id in 20..23 {
            let (replies, shares) = bridge.request(remote_submit(id)).unwrap();
            assert_eq!(replies, vec![json!({"id":id,"result":true,"error":null})]);
            assert_eq!(shares.len(), 1);
        }
        // The pool rejects the second and acknowledges the batch.
        let error = encoded(
            SubmitSharesError {
                channel_id: 3,
                sequence_number: 1,
                error_code: "stale-share".try_into().unwrap(),
            },
            MESSAGE_TYPE_SUBMIT_SHARES_ERROR,
            true,
        )
        .unwrap();
        let (replies, verdicts) = bridge.upstream(error).unwrap();
        assert!(replies.is_empty());
        assert!(matches!(
            verdicts[..],
            [ShareEvent::Rejected("stale-share")]
        ));
        let batch = encoded(
            SubmitSharesSuccess {
                channel_id: 3,
                last_sequence_number: 2,
                new_submits_accepted_count: 2,
                new_shares_sum: 0,
            },
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
            true,
        )
        .unwrap();
        let (replies, verdicts) = bridge.upstream(batch.clone()).unwrap();
        assert!(replies.is_empty());
        assert_eq!(verdicts.len(), 2);
        assert!(verdicts.iter().all(
            |verdict| matches!(verdict, ShareEvent::Accepted(target) if *target == [255; 32])
        ));
        assert!(bridge.user.pending.is_empty());
        // A repeated or late verdict is not an error.
        assert!(bridge.upstream(batch).unwrap().1.is_empty());
        // Pending verdicts stay bounded: the oldest is dropped, never the share.
        for id in 0..(MAX_PENDING as u64 + 5) {
            assert_eq!(bridge.request(remote_submit(100 + id)).unwrap().1.len(), 1);
        }
        assert_eq!(bridge.user.pending.len(), MAX_PENDING);
        // The firmware cannot follow a new extranonce, so it reconnects.
        let prefix = encoded(
            SetExtranoncePrefix {
                channel_id: 3,
                extranonce_prefix: [1u8; 16].as_slice().try_into().unwrap(),
            },
            MESSAGE_TYPE_SET_EXTRANONCE_PREFIX,
            true,
        )
        .unwrap();
        assert!(bridge.upstream(prefix).is_err());
    }

    #[test]
    fn firmware_cannot_change_worker_extranonce_mask_or_submit_before_setup() {
        let mut bridge = bridge();
        assert_eq!(bridge.request(submit(1)).unwrap().0[0]["error"][0], 25);
        bridge.subscribed = true;
        assert_eq!(bridge.request(submit(1)).unwrap().0[0]["error"][0], 24);
        let mut bridge = ready();
        let mut request = submit(5);
        request["params"][0] = json!("other-worker");
        assert_eq!(bridge.request(request).unwrap().0[0]["error"][0], 24);
        let mut request = submit(5);
        request["params"][1] = json!("3");
        assert_eq!(bridge.request(request).unwrap().0[0]["error"][0], 21);
        let mut request = submit(5);
        request["params"][2] = json!("00");
        assert_eq!(bridge.request(request).unwrap().0[0]["error"][0], 20);
        let mut request = submit(5);
        request["params"]
            .as_array_mut()
            .unwrap()
            .push(json!("00002000"));
        assert_eq!(
            bridge.request(request.clone()).unwrap().0[0]["error"][0],
            20
        );
        bridge.mask = Some(HexU32Be(0x2000));
        let (response, shares) = bridge.request(request.clone()).unwrap();
        assert!(response.is_empty());
        assert_eq!(shares[0].version, 0x20002000);
        request["params"][5] = json!("20000000");
        request["id"] = json!(6);
        assert_eq!(bridge.request(request).unwrap().0[0]["error"][0], 20);
        let mut request = submit(7);
        request["params"][4] = json!(u64::MAX);
        assert!(bridge.request(request).is_err());
        assert_eq!(bridge.user.pending.len(), 1);
    }

    #[test]
    fn configure_intersects_mask_and_rejects_unavailable_bit_count() {
        for (requested, minimum, expected) in [
            ("ffffffff", 2, true),
            ("00002000", 2, false),
            ("e0000000", 0, false),
        ] {
            let mut bridge = bridge();
            let request = json!({"id":1,"method":"mining.configure","params":[["version-rolling","unknown"],{"version-rolling.mask":requested,"version-rolling.min-bit-count":minimum}]});
            let replies = bridge.request(request).unwrap().0;
            assert_eq!(replies[0]["result"]["version-rolling"], expected);
            assert_eq!(replies[0]["result"]["unknown"], false);
            if expected {
                assert_eq!(replies[0]["result"]["version-rolling.mask"], "1fffe000");
            }
        }
    }

    #[test]
    fn pending_work_and_request_ids_are_bounded() {
        let mut bridge = ready();
        for id in 0..MAX_PENDING as u64 {
            assert_eq!(bridge.request(submit(id)).unwrap().1.len(), 1);
        }
        let (replies, shares) = bridge.request(submit(100)).unwrap();
        assert!(shares.is_empty());
        assert_eq!(replies[0]["error"][0], 20);
        assert_eq!(bridge.user.pending.len(), MAX_PENDING);
    }

    #[test]
    fn json_lines_handle_fragmentation_and_reject_oversized_or_slow_input() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut lines = Lines::new(listener.accept().unwrap().0).unwrap();
        peer.write_all(b"{\"id\":").unwrap();
        assert!(lines.read().unwrap().is_none());
        peer.write_all(b"1}\n{\"id\":2}\n").unwrap();
        assert_eq!(lines.read().unwrap().unwrap()["id"], 1);
        assert_eq!(lines.read().unwrap().unwrap()["id"], 2);
        lines.bytes = vec![b' '; MAX_LINE + 1];
        lines.bytes.push(b'\n');
        assert!(lines.read().is_err());
        lines.bytes.clear();
        lines.started = Some(Instant::now() - DEADLINE);
        assert!(lines.read().is_err());
    }

    // What: an adapter for a token that fixes the version answers
    // mining.configure without version rolling, accepts the server's
    // fixed-version setup (which another adapter refuses), and takes jobs
    // that disallow rolling.
    // Look here if: the adapter's fixed version changes.
    #[test]
    fn fixed_version_adapter_answers_configure_without_rolling_and_accepts_fixed_jobs() {
        let mut bridge = bridge_for(false).with_fixed_version(true);
        let request = json!({"id":1,"method":"mining.configure","params":[["version-rolling"],{"version-rolling.mask":"1fffe000","version-rolling.min-bit-count":2}]});
        let replies = bridge.request(request).unwrap().0;
        assert_eq!(replies[0]["result"]["version-rolling"], false);
        assert!(replies[0]["result"].get("version-rolling.mask").is_none());
        let job = NewExtendedMiningJob {
            channel_id: 3,
            job_id: 1,
            ntime_start: binary_sv2::Sv2Option::new(None),
            version: 0x2000_0000,
            version_rolling_allowed: false,
            merkle_path: Vec::<binary_sv2::U256>::new().try_into().unwrap(),
            coinbase_tx_prefix: [0x20u8, b'P', b'X', b'H', b'1', 1, 0, 0, 0]
                .as_slice()
                .try_into()
                .unwrap(),
            coinbase_tx_suffix: [0x75u8].as_slice().try_into().unwrap(),
        };
        assert!(bridge.user.job(job.clone(), Arc::default(), true).is_ok());
        assert_eq!(
            bridge_for(false)
                .user
                .job(job, Arc::default(), false)
                .err()
                .as_deref(),
            Some("unexpected firmware job")
        );
        let success = |flags| {
            encoded(
                SetupConnectionSuccess {
                    used_version: 2,
                    flags,
                },
                1,
                false,
            )
            .unwrap()
        };
        assert!(validate_setup_reply(success(1), true).is_ok());
        assert!(validate_setup_reply(success(1), false).is_err());
    }

    // Whatsminer compatibility (2026-11-27)
    // What: a device that sends a non-hex session id ("p2p1") as the
    // second subscribe parameter still gets a normal subscription;
    // sv1_api would parse that string as an extranonce and fail the
    // handshake, killing the connection before any reply is written.
    // Look here if: a device dies right after mining.subscribe with no
    // reply (packet capture shows FIN within a millisecond of subscribe).
    #[test]
    fn a_subscribe_with_a_non_hex_session_id_still_subscribes() {
        let mut device = bridge();
        let (subscribed, _) = device
            .request(
                json!({"id":1,"method":"mining.subscribe","params":["whatsminer/v1.1","p2p1"]}),
            )
            .unwrap();
        // The handshake survived: a subscription, not an error.
        assert!(subscribed[0]["error"].is_null());
        assert!(subscribed[0]["result"][0]
            .as_array()
            .is_some_and(|subs| !subs.is_empty()));
        // A hex session id takes the same path; the extranonce1 the
        // device hears is the server's either way.
        let mut hex_device = bridge();
        let (expected, _) = hex_device
            .request(json!({"id":1,"method":"mining.subscribe","params":["agent","deadbeef"]}))
            .unwrap();
        assert_eq!(expected[0]["result"][1], subscribed[0]["result"][1]);
    }

    // One donation, the higher rate
    // What: a Pool-mode device donates at the higher of the server's rate
    // (read live) and the rate its login names: a typed
    // `,pickaxe-donation=0` leaves the server's, `,donation=3` raises it.
    // Look here if: `Bridge::donation_rate` changes.
    #[test]
    fn a_pool_mode_login_raises_the_donation_but_a_typed_zero_lowers_nothing() {
        let network = crate::config::MiningNetwork::Chipnet;
        let payout = crate::tx::cashaddr_with_version(0, &[2; 20], network);
        let logins = MinerLogins {
            network,
            p2pool: true,
        };
        let server = Arc::new(RwLock::new("1.5".parse::<BchDonation>().unwrap()));
        let route = DonationRoute {
            identity: "donation".into(),
            rate: server.clone(),
            fallback: None,
        };
        for (login, expected) in [
            (",pickaxe-donation=0", "1.5"),
            (",donation=3", "3"),
            ("", "1.5"),
        ] {
            let mut bridge = Bridge::miners(logins, true, Some(route.clone()));
            bridge
                .request(json!({"id":1,"method":"mining.subscribe","params":[]}))
                .unwrap();
            bridge
                .request(json!({"id":2,"method":"mining.authorize","params":[format!("{payout}{login}")]}))
                .unwrap();
            assert_eq!(
                bridge.donation_rate(),
                Some(expected.parse().unwrap()),
                "{login}"
            );
        }
        // The server's rate is read live.
        let mut bridge = Bridge::miners(logins, true, Some(route));
        bridge
            .request(json!({"id":1,"method":"mining.subscribe","params":[]}))
            .unwrap();
        bridge
            .request(json!({"id":2,"method":"mining.authorize","params":[format!("{payout},pickaxe-donation=0")]}))
            .unwrap();
        *server.write().unwrap() = "2".parse().unwrap();
        assert_eq!(bridge.donation_rate(), Some("2".parse().unwrap()));
    }

    /// A device's bridge at a P2Pool node, its channel 3 in group 9 opened
    /// under `identity` as the device connected.
    fn p2pool_bridge(identity: &str, donation: Option<DonationRoute>) -> Bridge {
        Bridge::new(
            OpenExtendedMiningChannelSuccess {
                request_id: 1,
                channel_id: 3,
                group_channel_id: 9,
                target: (&[255u8; 32]).into(),
                extranonce_size: 8,
                extranonce_prefix: [7u8; 4].as_slice().try_into().unwrap(),
            },
            true,
            donation,
            None,
        )
        .unwrap()
        .opened_under(identity.to_owned())
        .unwrap()
    }

    /// A donation of `rate` percent under `identity`.
    fn donation_at(identity: &str, rate: &str) -> DonationRoute {
        DonationRoute {
            identity: identity.into(),
            rate: Arc::new(RwLock::new(rate.parse().unwrap())),
            fallback: None,
        }
    }

    /// The device names itself, then logs in; the answer to its login.
    fn log_in(bridge: &mut Bridge, name: &str, login: &str) -> Vec<Value> {
        bridge
            .request(json!({"id":1,"method":"mining.subscribe","params":[name]}))
            .unwrap();
        bridge
            .request(json!({"id":2,"method":"mining.authorize","params":[login, "x"]}))
            .unwrap()
            .0
    }

    fn opened(request_id: u32, channel_id: u32, extranonce_size: u16) -> SerializedFrame {
        encoded(
            OpenExtendedMiningChannelSuccess {
                request_id,
                channel_id,
                group_channel_id: 9,
                target: (&[255u8; 32]).into(),
                extranonce_size,
                extranonce_prefix: [8u8; 4].as_slice().try_into().unwrap(),
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
            false,
        )
        .unwrap()
    }

    fn refused(request_id: u32, code: &str) -> SerializedFrame {
        encoded(
            OpenMiningChannelError {
                request_id,
                error_code: code.try_into().unwrap(),
            },
            MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR,
            false,
        )
        .unwrap()
    }

    // The device's channel opens once more with what it reads
    // What: at P2Pool, under one identity for every device, the device gets
    // no job until the channel that names its length is open; then its jobs
    // are that channel's, the first one closes, and what the pool still
    // sends for the first is ignored.
    // Look here if: `Limit` changes.
    #[test]
    fn at_p2pool_the_device_mines_on_a_channel_that_names_what_it_reads() {
        let mut bridge = p2pool_bridge("bchtest:qq,p2p=bchtest:qs", None);
        assert!(bridge.limit_request().unwrap().is_none(), "no name yet");
        assert!(bridge.upstream(group_job(3, 1)).unwrap().0.is_empty());
        assert!(bridge.upstream(group_parent(3, 1)).unwrap().0.is_empty());
        let replies = log_in(&mut bridge, "whatsminer/v1.1", "rig1");
        assert_eq!(replies.len(), 1, "the login's answer, no job: {replies:?}");
        assert_eq!(replies[0]["result"], true);
        let open = bridge.limit_request().unwrap().expect("a second channel");
        assert_eq!(open.request_id, LIMIT_REQUEST);
        assert_eq!(
            open.user_identity.as_utf8_or_hex(),
            "bchtest:qq,p2p=bchtest:qs,max-coinbase=6500"
        );
        assert!(bridge.limit_request().unwrap().is_none(), "asked once");
        assert!(!bridge.ready());
        assert!(bridge
            .upstream(opened(LIMIT_REQUEST, 4, 8))
            .unwrap()
            .0
            .is_empty());
        assert!(bridge.ready());
        assert_eq!(bridge.user.channel, 4);
        assert_eq!(bridge.unused.take(), Some(3));
        // Sent before the pool read the close.
        assert!(bridge.upstream(group_job(3, 2)).unwrap().0.is_empty());
        bridge.upstream(group_job(4, 5)).unwrap();
        let sent = bridge.upstream(group_parent(4, 5)).unwrap().0;
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1]["params"][0], "5");
        // The pool's group is still the device's.
        bridge.upstream(group_job(9, 6)).unwrap();
        assert_eq!(
            bridge.upstream(group_parent(9, 6)).unwrap().0[1]["params"][0],
            "6"
        );
    }

    #[test]
    fn a_node_that_refuses_the_length_keeps_the_device_on_its_first_channel() {
        let mut bridge = p2pool_bridge("bchtest:qq,p2p=bchtest:qs", None);
        bridge.upstream(group_job(3, 1)).unwrap();
        bridge.upstream(group_parent(3, 1)).unwrap();
        log_in(&mut bridge, "cgminer/4.11.1", "rig1");
        assert!(bridge.limit_request().unwrap().is_some());
        let sent = bridge
            .upstream(refused(LIMIT_REQUEST, "invalid-max-coinbase"))
            .unwrap()
            .0;
        assert!(bridge.ready());
        assert_eq!(sent.len(), 2, "the job that waited: {sent:?}");
        assert_eq!(sent[1]["params"][0], "1");
        assert_eq!(bridge.user.channel, 3);
        assert_eq!(bridge.unused, None);
        assert_eq!(bridge.coinbase, None);
        assert_eq!(bridge.adapter_issue, Some(LIMIT_UNUSABLE));
        assert!(bridge.limit_request().unwrap().is_none());
    }

    // A pool that does not answer for the length
    // What: the device gets its first channel's job once `LIMIT_WAIT` is
    // over and mines there until the answer comes: then on the channel that
    // names the length, or on the first one for good. The donation's channel
    // opens after that.
    // Look here if: devices connect and get no job, or show a hashrate at a
    // slow P2Pool node and find no shares.
    #[test]
    fn a_pool_that_does_not_answer_for_the_length_keeps_the_device_mining() {
        let waited = || {
            let mut bridge = p2pool_bridge(
                "bchtest:qq,p2p=bchtest:qs",
                Some(donation_at("bchtest:qd", "2")),
            );
            bridge.upstream(group_job(3, 1)).unwrap();
            bridge.upstream(group_parent(3, 1)).unwrap();
            log_in(&mut bridge, "cgminer/4.11.1", "rig1");
            assert!(bridge.asks_limit(), "to be sent");
            bridge.limit_request().unwrap();
            let Limit::Asked(at, _) = bridge.limit else {
                panic!("not asked");
            };
            let just_before = at + LIMIT_WAIT - Duration::from_nanos(1);
            assert!(bridge.limit_overdue(just_before).unwrap().is_empty());
            assert!(bridge.asks_limit() && !bridge.ready());
            let sent = bridge.limit_overdue(at + LIMIT_WAIT).unwrap();
            assert_eq!(sent.len(), 2, "the job that waited: {sent:?}");
            assert_eq!(sent[1]["params"][0], "1");
            assert!(bridge.ready() && !bridge.asks_limit());
            assert!(bridge.adapter_issue.take().is_some());
            assert!(bridge
                .limit_overdue(at + 2 * LIMIT_WAIT)
                .unwrap()
                .is_empty());
            assert!(bridge.donation_request().unwrap().is_none());
            // The job is still its own.
            bridge.upstream(group_job(3, 2)).unwrap();
            let sent = bridge.upstream(group_parent(3, 2)).unwrap().0;
            assert_eq!(sent[1]["params"][0], "2");
            bridge
        };
        let donation = |bridge: &mut Bridge| {
            let open = bridge.donation_request().unwrap().expect("the donation's");
            open.user_identity.as_utf8_or_hex()
        };
        let mut late = waited();
        let (sent, _) = late.upstream(opened(LIMIT_REQUEST, 4, 8)).unwrap();
        assert!(sent.is_empty(), "no job on it yet: {sent:?}");
        assert_eq!((late.user.channel, late.unused.take()), (4, Some(3)));
        assert_eq!(late.coinbase, Some(750));
        assert!(late.adapter_issue.is_some());
        late.upstream(group_job(4, 3)).unwrap();
        let sent = late.upstream(group_parent(4, 3)).unwrap().0;
        assert_eq!(sent[1]["params"][0], "3");
        assert_eq!(sent[1]["params"][8], true, "the old job is over");
        assert_eq!(donation(&mut late), "bchtest:qd,max-coinbase=750");

        let mut refusing = waited();
        let refusal = refused(LIMIT_REQUEST, "invalid-max-coinbase");
        assert!(refusing.upstream(refusal).unwrap().0.is_empty());
        assert_eq!((refusing.user.channel, refusing.unused), (3, None));
        assert_eq!(refusing.adapter_issue, Some(LIMIT_UNUSABLE));
        assert_eq!(donation(&mut refusing), "bchtest:qd");
    }

    // A channel with fewer than the adapter's eight extranonce bytes cannot
    // carry a device.
    #[test]
    fn a_second_channel_too_small_for_a_device_is_the_one_that_closes() {
        let mut bridge = p2pool_bridge("bchtest:qq,p2p=bchtest:qs", None);
        bridge.upstream(group_job(3, 1)).unwrap();
        bridge.upstream(group_parent(3, 1)).unwrap();
        log_in(&mut bridge, "cgminer/4.11.1", "rig1");
        bridge.limit_request().unwrap();
        let sent = bridge.upstream(opened(LIMIT_REQUEST, 4, 7)).unwrap().0;
        assert!(bridge.ready());
        assert_eq!(sent.len(), 2, "the job that waited: {sent:?}");
        assert_eq!(sent[1]["params"][0], "1");
        assert_eq!(bridge.user.channel, 3);
        assert_eq!(bridge.unused, Some(4));
        assert_eq!(bridge.coinbase, None);
        assert_eq!(bridge.adapter_issue, Some(LIMIT_UNUSABLE));
    }

    // Both channels ask for the start difficulty and are held to it.
    #[test]
    fn the_second_channel_starts_at_the_configured_difficulty() {
        let mut bridge = p2pool_bridge("bchtest:qq,p2p=bchtest:qs", None);
        bridge.start_difficulty = Some(1_000_000);
        log_in(&mut bridge, "cgminer/4.11.1", "rig1");
        let open = bridge.limit_request().unwrap().unwrap();
        assert_eq!(open.nominal_hash_rate, nominal_hashrate(Some(1_000_000)));
        bridge.upstream(opened(LIMIT_REQUEST, 4, 8)).unwrap();
        let mut grant = opened(LIMIT_REQUEST, 4, 8);
        let grant = binary_sv2::from_bytes(grant.payload()).unwrap();
        let clamped = Lane::new(&grant, Some(1_000_000)).unwrap().target;
        assert_ne!(clamped, [255; 32], "the pool's own grant");
        assert_eq!(bridge.user.target, clamped);
    }

    // The start of a job's coinbase, whose rest never comes to a closed
    // channel; a number the pool gives again starts without it.
    #[test]
    fn the_closed_channels_coinbase_chunks_are_forgotten() {
        let mut bridge =
            p2pool_bridge("bchtest:qq,p2p=bchtest:qs", None).with_extensions(Extensions {
                large: true,
                ..Extensions::default()
            });
        bridge.upstream(chunk(3, 1, &[9; 100])).unwrap();
        assert_eq!(bridge.suffixes.open(), 1);
        log_in(&mut bridge, "cgminer/4.11.1", "rig1");
        bridge.limit_request().unwrap();
        bridge.upstream(opened(LIMIT_REQUEST, 4, 8)).unwrap();
        assert_eq!(bridge.suffixes.open(), 0);
        bridge.upstream(chunk(3, 2, &[9; 100])).unwrap();
        assert_eq!(bridge.suffixes.open(), 0, "sent before the close");
    }

    // A closed channel's number and group
    // What: a number the pool gives again is its new channel's, and a group
    // still reaches the donation's channel when only that one is left in it.
    // Look here if: the donation's channel gets no jobs at P2Pool.
    #[test]
    fn a_closed_channels_number_and_group_can_be_the_donations() {
        for (group, donation, addressed) in [(9, 3, 3), (10, 5, 9)] {
            let mut bridge = p2pool_bridge(
                "bchtest:qq,p2p=bchtest:qs",
                Some(donation_at("bchtest:qd", "2")),
            );
            log_in(&mut bridge, "cgminer/4.11.1", "rig1");
            bridge.limit_request().unwrap();
            bridge.upstream(opened(LIMIT_REQUEST, 4, 8)).unwrap();
            assert_eq!(bridge.unused.take(), Some(3));
            bridge.user.group = group;
            bridge.donation_request().unwrap().unwrap();
            bridge
                .upstream(opened(DONATION_REQUEST, donation, 8))
                .unwrap();
            bridge.upstream(group_job(addressed, 7)).unwrap();
            bridge.upstream(group_parent(addressed, 7)).unwrap();
            assert!(bridge.lane(true).unwrap().notify.is_some(), "{addressed}");
        }
    }

    // What: a device has `DEADLINE` to name itself and log in. Once it did,
    // the wait for the pool's answer does not count.
    // Look here if: devices that log in late lose their connection.
    #[test]
    fn a_late_login_still_waits_for_the_channel_that_names_the_length() {
        let mut bridge = p2pool_bridge("bchtest:qq,p2p=bchtest:qs", None);
        assert!(!bridge.setup_overdue(DEADLINE - Duration::from_nanos(1)));
        assert!(bridge.setup_overdue(DEADLINE));
        log_in(&mut bridge, "cgminer/4.11.1", "rig1");
        assert!(!bridge.setup_overdue(DEADLINE), "to be asked");
        bridge.limit_request().unwrap();
        assert!(!bridge.setup_overdue(DEADLINE), "asked");
        bridge.upstream(opened(LIMIT_REQUEST, 4, 8)).unwrap();
        assert!(!bridge.setup_overdue(DEADLINE), "ready");
    }

    #[test]
    fn a_login_too_long_for_the_length_keeps_its_first_channel() {
        let room = 255 - ",max-coinbase=750".len();
        let bare = "bchtest:qq,p2p=bchtest:qs,donation=";
        let fits = format!("{bare}{}", "1".repeat(room - bare.len()));
        for (identity, asked) in [(fits.clone(), true), (format!("{fits}1"), false)] {
            let mut bridge = p2pool_bridge(&identity, None);
            log_in(&mut bridge, "cgminer/4.11.1", "rig1");
            assert_eq!(bridge.limit_request().unwrap().is_some(), asked);
            assert_eq!(bridge.ready(), !asked);
            assert_eq!(bridge.adapter_issue.is_some(), !asked);
        }
    }

    #[test]
    fn an_answer_to_another_request_ends_the_session() {
        let mut bridge = p2pool_bridge("bchtest:qq,p2p=bchtest:qs", None);
        log_in(&mut bridge, "cgminer/4.11.1", "rig1");
        bridge.limit_request().unwrap();
        assert!(bridge.upstream(opened(DONATION_REQUEST, 4, 8)).is_err());
        assert!(bridge.upstream(opened(LIMIT_REQUEST, 3, 8)).is_err());
        assert!(bridge
            .upstream(refused(DONATION_REQUEST, "invalid-max-coinbase"))
            .is_err());
    }

    #[test]
    fn the_length_a_login_names_comes_before_the_identitys_and_the_devices() {
        let asked = |identity: &str, login: &str| {
            let mut bridge = p2pool_bridge(identity, None);
            log_in(&mut bridge, "whatsminer/v1.1", login);
            let open = bridge.limit_request().unwrap();
            assert_eq!(bridge.ready(), open.is_none());
            if open.is_some() {
                bridge.upstream(opened(LIMIT_REQUEST, 4, 8)).unwrap();
            }
            (
                open.map(|open| open.user_identity.as_utf8_or_hex()),
                bridge.coinbase,
            )
        };
        let bare = "bchtest:qq,p2p=bchtest:qs";
        let named = "bchtest:qq,p2p=bchtest:qs,max-coinbase=2250";
        assert_eq!(
            asked(bare, "rig1,max-coinbase=900"),
            (Some(format!("{bare},max-coinbase=900")), Some(900))
        );
        assert_eq!(
            asked(named, "rig1,max-coinbase=900"),
            (Some(format!("{bare},max-coinbase=900")), Some(900))
        );
        // P2Pool's other separators.
        assert_eq!(
            asked(
                "bchtest:qq P2P=bchtest:qs;max-coinbase=2250",
                "rig1 max-coinbase=900"
            ),
            (
                Some("bchtest:qq P2P=bchtest:qs,max-coinbase=900".into()),
                Some(900)
            )
        );
        // The open channel names the identity's own already.
        assert_eq!(asked(named, "rig1"), (None, Some(2_250)));
    }

    #[test]
    fn a_login_with_an_unusable_length_is_refused_and_may_try_again() {
        let mut bridge = p2pool_bridge("bchtest:qq,p2p=bchtest:qs", None);
        let replies = log_in(&mut bridge, "cgminer/4.11.1", "rig1,max-coinbase=499");
        assert_eq!(replies[0]["error"][1], coinbase_limit::OPTION_ERROR);
        assert!(bridge.limit_request().unwrap().is_none());
        let (replies, _) = bridge
            .request(
                json!({"id":3,"method":"mining.authorize","params":["rig1,max-coinbase=500", "x"]}),
            )
            .unwrap();
        assert_eq!(replies[0]["result"], true);
        assert!(bridge.limit_request().unwrap().is_some());
    }

    /// A device's channel at this server's own listener under Job Declaration
    /// at P2Pool.
    fn declared_bridge(devices: &Devices) -> Bridge {
        bridge().with_devices(Some(devices.clone()))
    }

    /// The SV1 messages of a new job whose whole coinbase has `size` bytes.
    fn declared_job(bridge: &mut Bridge, job_id: u32, size: usize) -> Vec<Value> {
        // The job's 32-byte prefix, the channel's 16 and the 8 miner bytes.
        for frame in large_job(3, job_id, &vec![2; size - 56], 0) {
            bridge.upstream(frame).unwrap();
        }
        bridge.upstream(group_parent(3, job_id)).unwrap().0
    }

    // What: a device counts with the length of its name once it has given its
    // name and login, and until it is gone. It gets no job that is a byte
    // longer, but the next one that fits.
    // Look here if: `Reads` changes, or an older ASIC behind Job Declaration
    // finds no shares.
    #[test]
    fn a_device_behind_job_declaration_gets_only_jobs_it_reads() {
        let devices = Devices::default();
        let mut bridge = declared_bridge(&devices);
        assert!(declared_job(&mut bridge, 1, 751).is_empty());
        assert_eq!(devices.shortest(), None);
        let sent = log_in(&mut bridge, "cgminer/4.11.1", "rig1");
        assert_eq!(sent.len(), 1, "the login's answer alone: {sent:?}");
        assert_eq!(devices.shortest(), Some(750));
        assert!(declared_job(&mut bridge, 2, 751).is_empty());
        let sent = declared_job(&mut bridge, 3, 750);
        assert_eq!(sent[1]["params"][0], "3");
        assert_eq!(bridge.adapter_issue, None);
        drop(bridge);
        assert_eq!(devices.shortest(), None);
        // One that fits is there already.
        let mut bridge = declared_bridge(&devices);
        declared_job(&mut bridge, 1, 750);
        let sent = log_in(&mut bridge, "cgminer/4.11.1", "rig1");
        assert_eq!(sent[2]["params"][0], "1");
    }

    /// A new job of `size` bytes on the parent that is there already.
    fn next_job(bridge: &mut Bridge, job_id: u32, size: usize) -> Vec<Value> {
        let mut sent = Vec::new();
        for mut frame in large_job(3, job_id, &vec![2; size - 56], 0) {
            if frame.header().msg_type() == MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB {
                let mut job: NewExtendedMiningJob =
                    binary_sv2::from_bytes(frame.payload()).unwrap();
                job.ntime_start = binary_sv2::Sv2Option::new(Some(1_700_000_001));
                frame = encoded(job, MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB, true).unwrap();
            }
            sent.extend(bridge.upstream(frame).unwrap().0);
        }
        sent
    }

    // What: a job on a new block is held back; the next job the device gets,
    // on the same block, tells it to drop the old work, also when that one
    // comes only because the time is up. Later ones on that block do not.
    // Why: the held job was the one that said so, and the device would mine
    // on for the old block.
    // Look here if: a device hands in stale shares right after it connected.
    #[test]
    fn a_job_after_one_held_back_on_a_new_block_ends_the_old_work() {
        for fits in [true, false] {
            let mut bridge = declared_bridge(&Devices::default());
            declared_job(&mut bridge, 1, 750);
            log_in(&mut bridge, "cgminer/4.11.1", "rig1");
            assert!(declared_job(&mut bridge, 2, 751).is_empty());
            let over = bridge.reads.as_ref().unwrap().since + LIMIT_WAIT;
            let sent = if fits {
                next_job(&mut bridge, 3, 750)
            } else {
                assert!(next_job(&mut bridge, 3, 751).is_empty());
                bridge.limit_overdue(over).unwrap()
            };
            assert_eq!(sent[1]["params"][0], "3");
            assert_eq!(sent[1]["params"][8], true);
            bridge.limit_overdue(over).unwrap();
            let sent = next_job(&mut bridge, 4, 750);
            assert_eq!(sent[1]["params"][0], "4");
            assert_eq!(sent[1]["params"][8], false);
        }
    }

    // What: at a node that ignores the length the device gets the long job
    // once `LIMIT_WAIT` is over, every later one at once, and the workers page
    // is told once.
    // Why: many devices read more than the table says.
    // Look here if: devices behind Job Declaration at an older P2Pool node
    // stay without work.
    #[test]
    fn a_node_that_ignores_the_length_keeps_a_declared_device_mining() {
        let mut bridge = declared_bridge(&Devices::default());
        declared_job(&mut bridge, 1, 751);
        log_in(&mut bridge, "cgminer/4.11.1", "rig1");
        let since = bridge.reads.as_ref().unwrap().since;
        let just_before = since + LIMIT_WAIT - Duration::from_nanos(1);
        assert!(bridge.limit_overdue(just_before).unwrap().is_empty());
        assert_eq!(bridge.adapter_issue, None);
        let sent = bridge.limit_overdue(since + LIMIT_WAIT).unwrap();
        assert_eq!(sent[1]["params"][0], "1");
        assert_eq!(bridge.adapter_issue.take(), Some(LONG_JOBS));
        let sent = declared_job(&mut bridge, 2, 751);
        assert_eq!(sent[1]["params"][0], "2");
        let later = since + 2 * LIMIT_WAIT;
        assert!(bridge.limit_overdue(later).unwrap().is_empty());
        assert_eq!(bridge.adapter_issue, None);
    }

    // What: a job that fits when the device comes is not sent twice, and one
    // that is too long only later is given at once and noted.
    #[test]
    fn a_declared_job_that_grows_past_the_length_later_is_noted() {
        let mut bridge = declared_bridge(&Devices::default());
        declared_job(&mut bridge, 1, 750);
        log_in(&mut bridge, "cgminer/4.11.1", "rig1");
        let over = bridge.reads.as_ref().unwrap().since + LIMIT_WAIT;
        assert!(bridge.limit_overdue(over).unwrap().is_empty());
        assert_eq!(bridge.adapter_issue, None);
        let sent = declared_job(&mut bridge, 2, 751);
        assert_eq!(sent[1]["params"][0], "2");
        assert!(bridge.limit_overdue(over).unwrap().is_empty());
        assert_eq!(bridge.adapter_issue, Some(LONG_JOBS));
    }

    #[test]
    fn a_device_that_logs_in_before_it_names_itself_counts_once_it_has() {
        let devices = Devices::default();
        let mut bridge = declared_bridge(&devices);
        let login = json!({"id":1,"method":"mining.authorize","params":["rig1", "x"]});
        bridge.request(login).unwrap();
        assert_eq!(devices.shortest(), None);
        let name = json!({"id":2,"method":"mining.subscribe","params":["cgminer/4.11.1"]});
        bridge.request(name).unwrap();
        assert_eq!(devices.shortest(), Some(750));
        // Another name or login on the same connection changes nothing.
        for login in ["rig2,max-coinbase=900", "rig1", "rig1,max-coinbase=1"] {
            log_in(&mut bridge, "NiceHash/1.0.0", login);
            assert_eq!(devices.shortest(), Some(750), "{login}");
        }
        drop(bridge);
        assert_eq!(devices.shortest(), None);
    }

    #[test]
    fn a_length_in_the_login_counts_for_declared_jobs() {
        let devices = Devices::default();
        let mut bridge = declared_bridge(&devices);
        declared_job(&mut bridge, 1, 900);
        let replies = log_in(&mut bridge, "cgminer/4.11.1", "rig1,max-coinbase=499");
        assert_eq!(replies[0]["error"][1], coinbase_limit::OPTION_ERROR);
        assert_eq!(devices.shortest(), None);
        let login =
            json!({"id":3,"method":"mining.authorize","params":["rig1,max-coinbase=900", "x"]});
        let sent = bridge.request(login).unwrap().0;
        assert_eq!(sent[2]["params"][0], "1");
        assert_eq!(devices.shortest(), Some(900));
    }

    #[test]
    fn a_device_that_logs_in_before_it_names_itself_is_asked_for_once_it_has() {
        let mut bridge = p2pool_bridge("bchtest:qq,p2p=bchtest:qs", None);
        bridge
            .request(json!({"id":1,"method":"mining.authorize","params":["rig1", "x"]}))
            .unwrap();
        assert!(bridge.limit_request().unwrap().is_none());
        bridge
            .request(json!({"id":2,"method":"mining.subscribe","params":["bitaxe/BM1370"]}))
            .unwrap();
        let open = bridge.limit_request().unwrap().unwrap();
        assert_eq!(
            open.user_identity.as_utf8_or_hex(),
            "bchtest:qq,p2p=bchtest:qs,max-coinbase=6500"
        );
    }

    #[test]
    fn the_donation_channel_names_the_devices_length_under_both_identities() {
        let mut bridge = p2pool_bridge(
            "bchtest:qq,p2p=bchtest:qs",
            Some(DonationRoute {
                identity: "bchtest:qd,p2p=bchtest:qe".into(),
                rate: Arc::new(RwLock::new(BchDonation::default())),
                fallback: Some("bchtest:qd".into()),
            }),
        );
        log_in(&mut bridge, "NiceHash/1.0.0", "rig1");
        bridge.limit_request().unwrap();
        assert!(
            bridge.donation_request().unwrap().is_none(),
            "after the device's own"
        );
        bridge.upstream(opened(LIMIT_REQUEST, 4, 8)).unwrap();
        let donation = bridge.donation_request().unwrap().unwrap();
        assert_eq!(
            donation.user_identity.as_utf8_or_hex(),
            "bchtest:qd,p2p=bchtest:qe,max-coinbase=500"
        );
        bridge
            .upstream(refused(DONATION_REQUEST, "invalid-share-address"))
            .unwrap();
        let donation = bridge.donation_request().unwrap().unwrap();
        assert_eq!(
            donation.user_identity.as_utf8_or_hex(),
            "bchtest:qd,max-coinbase=500"
        );
    }

    // Where each miner mines under their own login
    // What: the channel names the length as it opens, and once more without
    // it when the node refuses; a length the miner typed is never left out.
    // Look here if: `named_login` or `miner_login` changes.
    #[test]
    fn a_miners_own_channel_names_the_length_and_asks_once_more_without_it() {
        let network = crate::config::MiningNetwork::Chipnet;
        let payout = crate::tx::cashaddr_with_version(0, &[2; 20], network);
        let share = crate::tx::p2pool_share_address(&payout).unwrap();
        let logins = MinerLogins {
            network,
            p2pool: true,
        };
        let identity = |bridge: &mut Bridge| {
            let open = bridge.channel_request().unwrap().expect("channel request");
            open.user_identity.as_utf8_or_hex()
        };
        let mut bridge = Bridge::miners(logins, true, None);
        log_in(&mut bridge, "bitaxe/BM1370", &format!("{payout}.rig1"));
        assert_eq!(
            identity(&mut bridge),
            format!("{payout}.rig1,p2p={share},max-coinbase=6500")
        );
        assert_eq!(bridge.coinbase, Some(6_500));
        assert!(bridge
            .upstream(refused(1, "invalid-max-coinbase"))
            .unwrap()
            .0
            .is_empty());
        assert_eq!(identity(&mut bridge), format!("{payout}.rig1,p2p={share}"));
        assert_eq!(bridge.coinbase, None);

        // Its channel opens before it has said what it is.
        let mut early = Bridge::miners(logins, true, None);
        early
            .request(json!({"id":1,"method":"mining.authorize","params":[payout, "x"]}))
            .unwrap();
        assert_eq!(
            identity(&mut early),
            format!("{payout},p2p={share},max-coinbase=500")
        );

        let mut typed = Bridge::miners(logins, true, None);
        log_in(
            &mut typed,
            "bitaxe/BM1370",
            &format!("{payout}.rig1,max-coinbase=900"),
        );
        assert_eq!(
            identity(&mut typed),
            format!("{payout}.rig1,p2p={share},max-coinbase=900")
        );
        let replies = typed
            .upstream(refused(1, "invalid-max-coinbase"))
            .unwrap()
            .0;
        assert_eq!(
            replies[0]["error"][1],
            "the pool refused this login (invalid-max-coinbase)"
        );
        assert!(typed.channel_request().unwrap().is_none());
    }

    #[test]
    fn a_miners_login_passes_only_a_usable_length_on() {
        let network = crate::config::MiningNetwork::Chipnet;
        let payout = crate::tx::cashaddr_with_version(0, &[2; 20], network);
        let share = crate::tx::p2pool_share_address(&payout).unwrap();
        let p2pool = MinerLogins {
            network,
            p2pool: true,
        };
        assert_eq!(
            miner_login(p2pool, &format!("{payout},max-coinbase=500"))
                .unwrap()
                .identity,
            format!("{payout},p2p={share},max-coinbase=500")
        );
        assert_eq!(
            miner_login(p2pool, &format!("{payout},max-coinbase=499")),
            Err(coinbase_limit::OPTION_ERROR.into())
        );
        let elsewhere = MinerLogins {
            network,
            p2pool: false,
        };
        assert_eq!(
            miner_login(elsewhere, &format!("{payout},max-coinbase=500"))
                .unwrap()
                .identity,
            payout
        );
    }
}
