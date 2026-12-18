//! Templates from an SV2 Template Provider (another Pickaxe's template
//! server, a node bridge, or a node with one built in), as a
//! `TemplateSource` the server fails over with, like a node over JSON-RPC.
//! The provider must grant 0x4C54 (CHIP-2026-12, "Serving Bitcoin Cash"):
//! it then sends each template's TemplateLimits and pushes its transactions
//! (see `large`), and a winning coinbase over 65,535 bytes goes back in
//! SubmitSolution.CoinbaseTx chunks.

use super::super::{
    channel::MAX_ACTIVE_JOBS,
    chunks,
    extensions::{
        negotiation_wait, ungranted, ExtensionMessage, RequestExtensions, RequestExtensionsError,
        RequestExtensionsSuccess, SubmitSolutionCoinbaseTx, TemplateLimits, LARGE_TEMPLATES,
        NEGOTIATION, REQUEST_EXTENSIONS_ERROR, REQUEST_EXTENSIONS_SUCCESS,
        REQUEST_TRANSACTION_DATA_KEPT, REQUEST_TRANSACTION_DATA_TRANSACTIONS, TEMPLATE_LIMITS,
    },
    journal::PendingBlock,
    provider::{SourceKind, SubmissionOutcome, TemplateSource},
    template::{double_sha256, fold, BchTemplate, Hash, Provided},
    transport::{Limits, Receiver, Sender, Session},
    wire::encoded,
};
use super::large::Received;
use std::{
    collections::{BTreeMap, VecDeque},
    net::{TcpStream, ToSocketAddrs},
    sync::Arc,
    time::{Duration, Instant},
};
use stratum_core::{
    binary_sv2,
    bitcoin::{consensus, Transaction},
    codec_sv2::SerializedFrame,
    common_messages_sv2::{self as common, Protocol, SetupConnection},
    template_distribution_sv2::{
        CoinbaseOutputConstraints, NewTemplate, RequestTransactionDataSuccess, SetNewPrevHash,
        SubmitSolution, MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS, MESSAGE_TYPE_NEW_TEMPLATE,
        MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_ERROR, MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS,
        MESSAGE_TYPE_SET_NEW_PREV_HASH, MESSAGE_TYPE_SUBMIT_SOLUTION,
    },
};

/// How long a refresh waits for a template's transactions.
const TX_DATA_WAIT: Duration = Duration::from_secs(2);
/// How long a new connection waits for its first template.
const FIRST_TEMPLATE_WAIT: Duration = Duration::from_secs(10);
/// Future templates a provider may announce before activating one.
const MAX_FUTURES: usize = 8;
/// Parents remembered to recognise this server's own blocks.
const CONFIRMED: usize = 64;
/// The request id of this client's
/// RequestExtensions.
const EXTENSIONS_REQUEST: u16 = 1;
/// The longest a refresh waits for a push that
/// keeps coming; each of its frames gives `TX_DATA_WAIT` more.
const PUSH_WAIT: Duration = Duration::from_secs(60);

pub const BROKE_PROTOCOL: &str = "template provider broke the protocol";
pub const CLOSED: &str = "template provider closed the connection";
/// A provider that did not grant 0x4C54 in time.
pub const NO_LARGE_TEMPLATES: &str =
    "template provider did not grant SV2 extension 0x4C54 (large templates), which a Bitcoin Cash template provider must";

/// Where a provider listens: `HOST:PORT` and its authority key, which may
/// be left out only on this computer (loopback).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TdpAddress {
    pub address: String,
    pub authority: Option<[u8; 32]>,
}

impl TdpAddress {
    /// `sv2tp://HOST:PORT/KEY`, the key as SV2 authorities are printed
    /// (Base58Check of version 1 and the 32-byte x-only key).
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let rest = text
            .strip_prefix("sv2tp://")
            .ok_or("a template provider is sv2tp://HOST:PORT/KEY")?;
        let (address, key) = match rest.split_once('/') {
            Some((address, key)) => (address, Some(key.trim_end_matches('/'))),
            None => (rest, None),
        };
        let (host, _) = address
            .rsplit_once(':')
            .filter(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok())
            .ok_or("a template provider is sv2tp://HOST:PORT/KEY")?;
        let authority = match key.filter(|key| !key.is_empty()) {
            Some(key) => {
                let invalid = "the template provider's key is not an SV2 authority key";
                let decoded =
                    stratum_core::bitcoin::base58::decode_check(key).map_err(|_| invalid)?;
                match decoded.as_slice() {
                    [1, 0, key @ ..] => Some(<[u8; 32]>::try_from(key).map_err(|_| invalid)?),
                    _ => return Err(invalid.into()),
                }
            }
            None => None,
        };
        let loopback = host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        if authority.is_none() && !loopback {
            return Err("a template provider on another computer needs its key".into());
        }
        Ok(Self {
            address: address.to_owned(),
            authority,
        })
    }
}

/// Confirms a provider's new parent is on this server's network, given its
/// hash and the template's height. Gives the parent's time on a
/// network that allows minimum-difficulty blocks (see
/// `BchTemplate::stale_bits`).
pub type Guard = Box<dyn FnMut(&Hash, u32) -> Result<Option<u32>, String> + Send>;

#[derive(Clone)]
struct Announced {
    id: u64,
    version: u32,
    prefix: Vec<u8>,
    value: u64,
    outputs_count: u32,
    outputs: Vec<u8>,
    merkle_path: Vec<Hash>,
    /// Its TemplateLimits, once the provider sent them.
    limits: Option<TemplateLimits>,
}

#[derive(Clone, Copy)]
struct Tip {
    prev: Hash,
    ntime: u32,
    bits: u32,
    target: Hash,
}

struct Ready {
    id: u64,
    template: BchTemplate,
}

struct Link {
    sender: Sender,
    receiver: Receiver,
}

pub struct TdpSource {
    address: TdpAddress,
    reserve: u32,
    guard: Guard,
    link: Option<Link>,
    futures: BTreeMap<u64, Announced>,
    last_id: Option<u64>,
    tip: Option<Tip>,
    newest: Option<Announced>,
    current: Option<Ready>,
    previous: VecDeque<Ready>,
    generation: u64,
    confirmed: VecDeque<Hash>,
    /// The parent `guard` confirmed last, and its time when given.
    guarded: Option<(Hash, Option<u32>)>,
    /// The provider's pushes (it granted 0x4C54).
    received: Received,
    /// The latest TemplateLimits on this link, for a template the provider
    /// sent none for.
    last_limits: Option<TemplateLimits>,
}

impl TdpSource {
    /// A provider at `address`, told this server may add `reserve` bytes of
    /// coinbase outputs, whose new parents `guard` confirms.
    pub fn new(address: TdpAddress, reserve: u32, guard: Guard) -> Self {
        Self {
            address,
            reserve,
            guard,
            link: None,
            futures: BTreeMap::new(),
            last_id: None,
            tip: None,
            newest: None,
            current: None,
            previous: VecDeque::new(),
            generation: 0,
            confirmed: VecDeque::new(),
            guarded: None,
            received: Received::default(),
            last_limits: None,
        }
    }

    /// Opens a link, on which the provider granted BCH large templates.
    fn connect(&mut self) -> Result<(), String> {
        let address = self
            .address
            .address
            .to_socket_addrs()
            .map_err(|_| "cannot resolve the template provider")?
            .next()
            .ok_or("cannot resolve the template provider")?;
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(10))
            .map_err(|_| "cannot reach the template provider")?;
        let session = match self.address.authority {
            Some(authority) => Session::initiate_with(stream, authority, Limits::TDP_CLIENT)?,
            None => Session::initiate_unpinned(stream, Limits::TDP_CLIENT)?,
        };
        let (mut sender, mut receiver) = session.split();
        let (host, port) = self
            .address
            .address
            .rsplit_once(':')
            .and_then(|(host, port)| Some((host, port.parse::<u16>().ok()?)))
            .ok_or("the template provider's address has no port")?;
        let firmware = format!("pickaxe {}", env!("CARGO_PKG_VERSION"));
        let asked = Instant::now();
        sender.send(encoded(
            SetupConnection {
                protocol: Protocol::TemplateDistributionProtocol,
                min_version: 2,
                max_version: 2,
                flags: 0,
                endpoint_host: host.try_into().map_err(|_| "host too long")?,
                endpoint_port: port,
                vendor: "Pickaxe".try_into().map_err(|_| "vendor too long")?,
                hardware_version: "".try_into().map_err(|_| "version too long")?,
                firmware: firmware
                    .as_str()
                    .try_into()
                    .map_err(|_| "firmware too long")?,
                device_id: "".try_into().map_err(|_| "device too long")?,
            },
            common::MESSAGE_TYPE_SETUP_CONNECTION,
            false,
        )?)?;
        let deadline = Instant::now() + FIRST_TEMPLATE_WAIT;
        let reply = loop {
            // An extension's frame is not the answer, and is discarded (see
            // `handle`); one of 0x4C54, 0x5052 or 0x4D4D, granted to no one
            // yet, closes the link (CHIP "Handshake Rules" rule 5).
            if let Some(frame) = receiver.receive(Duration::from_millis(100))? {
                let extension = frame.header().ext_type_without_channel_msg();
                if extension == 0 {
                    break frame;
                }
                if ungranted(extension, |_| false) {
                    return Err(BROKE_PROTOCOL.into());
                }
            }
            if Instant::now() >= deadline {
                return Err("template provider did not answer the setup".into());
            }
        };
        if reply.header().msg_type() != common::MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS {
            return Err("template provider refused the setup".into());
        }
        // What: right after the setup the client asks for 0x4C54 (request
        // 1) and waits for the answer (`negotiation_wait`) before it sends
        // its constraints. A provider that does not grant it in time, or
        // goes on to anything but its answer, is not used: the link closes
        // with an error naming 0x4C54 and the server moves to its next
        // source. Frames of other extensions meanwhile are discarded.
        // Why: CHIP-2026-12, "Serving Bitcoin Cash" rules 3 and 4: a client
        // of a Template Provider that serves transaction data must not go on
        // without 0x4C54, whose pushes and TemplateLimits carry templates of
        // any size; "Handshake Rules" rule 3 sets the wait.
        // Look here if: a provider's link closes right after its setup, or
        // a provider without 0x4C54 is mined on.
        sender.send(
            RequestExtensions {
                request_id: EXTENSIONS_REQUEST,
                requested: vec![LARGE_TEMPLATES],
            }
            .frame()?,
        )?;
        let deadline = Instant::now() + negotiation_wait(asked.elapsed());
        let granted = loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(NO_LARGE_TEMPLATES.into());
            }
            let idle = (deadline - now).min(Duration::from_millis(100));
            let Some(frame) = receiver.receive(idle).map_err(|_| NO_LARGE_TEMPLATES)? else {
                continue;
            };
            let header = frame.header();
            let kind = header.msg_type();
            match header.ext_type_without_channel_msg() {
                NEGOTIATION
                    if !header.channel_msg()
                        && matches!(
                            kind,
                            REQUEST_EXTENSIONS_SUCCESS | REQUEST_EXTENSIONS_ERROR
                        ) =>
                {
                    let mut frame = frame;
                    break grants_large_templates(kind, frame.payload())?;
                }
                0 => return Err(NO_LARGE_TEMPLATES.into()),
                extension if ungranted(extension, |_| false) => return Err(BROKE_PROTOCOL.into()),
                _ => (),
            }
        };
        if !granted {
            return Err(NO_LARGE_TEMPLATES.into());
        }
        // A granted link carries frames up to the full U24 payload each way
        // (CHIP "Frame Size and Merkle Path Depth" rule 1): a winning
        // coinbase's chunk may fill one.
        sender.set_limits(Limits::JD);
        sender.send(encoded(
            CoinbaseOutputConstraints {
                coinbase_output_max_additional_size: self.reserve,
                coinbase_output_max_additional_sigops: 0,
            },
            MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS,
            false,
        )?)?;
        self.forget();
        self.link = Some(Link { sender, receiver });
        Ok(())
    }

    /// Forgets the protocol state of a closed link.
    fn forget(&mut self) {
        self.futures.clear();
        self.last_id = None;
        self.tip = None;
        self.newest = None;
        self.received = Received::default();
        self.last_limits = None;
    }

    fn close(&mut self) {
        self.link = None;
        self.forget();
    }

    /// Reads every frame waiting; an error closes the link.
    fn drain(&mut self, wait: Duration) -> Result<(), String> {
        let result = (|| {
            let mut idle = wait;
            loop {
                let Some(link) = self.link.as_mut() else {
                    return Err(CLOSED.to_owned());
                };
                let Some(mut frame) = link.receiver.receive(idle).map_err(|_| CLOSED)? else {
                    return Ok(());
                };
                self.handle(&mut frame)?;
                idle = Duration::from_millis(1);
            }
        })();
        if result.is_err() {
            self.close();
        }
        result
    }

    // A provider's protocol
    // What: template ids only rise; a future template waits for the
    // SetNewPrevHash naming it (at most 8 wait); a current template needs
    // an earlier SetNewPrevHash; anything else or the channel bit closes the
    // link and the server moves to its next source.
    // Why: a provider that breaks the protocol cannot be trusted with the
    // work of every device.
    // Look here if: a provider's link keeps closing with "broke the
    // protocol".
    // What: a frame of a non-zero extension type (the channel bit aside) is
    // an extension's (see `extension`). Template Distribution has no
    // channel messages, so the channel bit on extension 0 still breaks the
    // protocol. The transaction data comes only as pushes: a
    // RequestTransactionData.Error (this client asks for nothing) breaks
    // the protocol.
    // Why: SV2 requires frames of an unknown extension meant for this end to
    // be discarded and ignored; closing the link on them left a provider
    // that sends them for the next source.
    // Look here if: a provider's extension frames reach the template
    // handling, or close its link.
    fn handle(&mut self, frame: &mut SerializedFrame) -> Result<(), String> {
        let header = frame.header();
        if header.ext_type_without_channel_msg() != 0 {
            return self.extension(frame);
        }
        if header.channel_msg() {
            return Err(BROKE_PROTOCOL.into());
        }
        match header.msg_type() {
            MESSAGE_TYPE_NEW_TEMPLATE => {
                let message: NewTemplate =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| BROKE_PROTOCOL)?;
                if self.last_id.is_some_and(|last| message.template_id <= last) {
                    return Err(BROKE_PROTOCOL.into());
                }
                self.last_id = Some(message.template_id);
                self.received.announced(message.template_id);
                let announced = Announced {
                    id: message.template_id,
                    version: message.version,
                    prefix: message.coinbase_prefix.as_ref().to_vec(),
                    value: message.coinbase_tx_value_remaining,
                    outputs_count: message.coinbase_tx_outputs_count,
                    outputs: message.coinbase_tx_outputs.as_ref().to_vec(),
                    merkle_path: message
                        .merkle_path
                        .iter()
                        .map(|hash| Hash::try_from(hash.as_ref()).map_err(|_| BROKE_PROTOCOL))
                        .collect::<Result<_, _>>()?,
                    limits: None,
                };
                if message.future_template {
                    if self.futures.len() >= MAX_FUTURES {
                        return Err(BROKE_PROTOCOL.into());
                    }
                    self.futures.insert(announced.id, announced);
                } else {
                    if self.tip.is_none() {
                        return Err(BROKE_PROTOCOL.into());
                    }
                    self.newest = Some(announced);
                }
            }
            MESSAGE_TYPE_SET_NEW_PREV_HASH => {
                let message: SetNewPrevHash =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| BROKE_PROTOCOL)?;
                let announced = self
                    .futures
                    .remove(&message.template_id)
                    .ok_or(BROKE_PROTOCOL)?;
                self.futures.clear();
                let tip = Tip {
                    prev: Hash::try_from(message.prev_hash.as_ref()).map_err(|_| BROKE_PROTOCOL)?,
                    ntime: message.ntime_start,
                    bits: message.n_bits,
                    target: Hash::try_from(message.target.as_ref()).map_err(|_| BROKE_PROTOCOL)?,
                };
                self.confirmed.push_back(tip.prev);
                while self.confirmed.len() > CONFIRMED {
                    self.confirmed.pop_front();
                }
                self.tip = Some(tip);
                self.newest = Some(announced);
            }
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS => {
                let message: RequestTransactionDataSuccess =
                    binary_sv2::from_bytes(frame.payload()).map_err(|_| BROKE_PROTOCOL)?;
                return self.finish_push(&message);
            }
            // This client asks for nothing, so no answer comes.
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_ERROR => return Err(BROKE_PROTOCOL.into()),
            _ => return Err(BROKE_PROTOCOL.into()),
        }
        Ok(())
    }

    // What: an extension's frame. 0x4C54's TemplateLimits, Kept and pages
    // describe the templates and build their pushes; any other of its
    // messages, or one with the channel bit, breaks the protocol, and so
    // does a frame of 0x5052 or 0x4D4D, which this link never negotiated.
    // Any other extension's frame is discarded.
    // Why: CHIP-2026-12 "Handshake Rules" rule 5; the provider sends only
    // TemplateLimits, Kept and pages on Template Distribution, and the
    // client checks what they rebuild before it mines on it (`Received`).
    // Look here if: a provider's pushes or TemplateLimits close the link.
    fn extension(&mut self, frame: &mut SerializedFrame) -> Result<(), String> {
        let header = frame.header();
        let kind = header.msg_type();
        let extension = header.ext_type_without_channel_msg();
        if ungranted(extension, |extension| extension == LARGE_TEMPLATES) {
            return Err(BROKE_PROTOCOL.into());
        }
        if extension != LARGE_TEMPLATES {
            return Ok(());
        }
        let read = match kind {
            _ if header.channel_msg() => Err("a large templates message on a channel"),
            TEMPLATE_LIMITS => self.template_limits(frame.payload()),
            REQUEST_TRANSACTION_DATA_TRANSACTIONS => self.received.page(frame.payload()),
            REQUEST_TRANSACTION_DATA_KEPT => self.received.kept(frame.payload()),
            _ => Err("a large templates message only a client sends"),
        };
        read.map_err(|_| BROKE_PROTOCOL.into())
    }

    // What: a TemplateLimits (0x4C54 0x09) is taken for the template it
    // names, which must be the latest announced, before any of that
    // template's Kept or pages; its bounds must be consistent
    // (`TemplateLimits::check`). Anything else breaks the protocol. The
    // template is then built and mined to those bounds; a template without
    // one takes the link's latest, or today's consensus values.
    // Why: CHIP-2026-12, "0x09 TemplateLimits" rules 3 and 4: a client
    // closes on any such fault and uses the bounds whenever it gets them.
    // Look here if: a provider's TemplateLimits closes the link, or a
    // template's bounds are not the provider's.
    /// A provider's TemplateLimits.
    fn template_limits(&mut self, payload: &[u8]) -> Result<(), &'static str> {
        let limits = TemplateLimits::decode(payload).ok_or("malformed TemplateLimits")?;
        limits.check()?;
        let id = limits.template_id;
        if self.last_id != Some(id) {
            return Err("TemplateLimits for a template that is not the latest");
        }
        if self.received.started(id) {
            return Err("TemplateLimits after its template's push started");
        }
        let announced = match self.newest.as_mut() {
            Some(newest) if newest.id == id => newest,
            _ => self
                .futures
                .get_mut(&id)
                .ok_or("TemplateLimits for a template that is not the latest")?,
        };
        announced.limits = Some(limits);
        self.last_limits = Some(limits);
        Ok(())
    }

    /// The core Success that ends a push, checked
    /// against its template's merkle path.
    fn finish_push(&mut self, message: &RequestTransactionDataSuccess<'_>) -> Result<(), String> {
        if !message.excess_data.as_ref().is_empty() {
            return Err(BROKE_PROTOCOL.into());
        }
        let id = message.template_id;
        let path = match &self.newest {
            Some(newest) if newest.id == id => newest.merkle_path.clone(),
            _ => self
                .futures
                .get(&id)
                .map(|announced| announced.merkle_path.clone())
                .ok_or(BROKE_PROTOCOL)?,
        };
        let last = message
            .transaction_list
            .iter()
            .map(|tx| Arc::from(tx.as_ref()))
            .collect();
        self.received
            .finish(id, last, &path)
            .map_err(|_| BROKE_PROTOCOL.into())
    }

    /// Waits for the newest template's push,
    /// while it keeps coming; a newer template's push replaces it.
    fn await_push(&mut self) -> Result<(), String> {
        let started = Instant::now();
        let mut deadline = started + TX_DATA_WAIT;
        loop {
            let newest = self
                .newest
                .as_ref()
                .ok_or("template provider sent no template")?
                .id;
            if self
                .current
                .as_ref()
                .is_some_and(|ready| ready.id == newest)
                || self.received.pushed(newest).is_some()
            {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline || now >= started + PUSH_WAIT {
                return Err("template provider sent no transaction data in time".into());
            }
            let progress = self.received.progress;
            self.drain(Duration::from_millis(50))?;
            if self.received.progress != progress {
                deadline = Instant::now() + TX_DATA_WAIT;
            }
        }
    }
}

impl TemplateSource for TdpSource {
    fn kind(&self) -> SourceKind {
        SourceKind::TemplateProvider
    }

    fn current(&self) -> Option<(u64, &BchTemplate)> {
        self.current
            .as_ref()
            .map(|ready| (self.generation, &ready.template))
    }

    fn tip_is_current(&mut self) -> Result<bool, String> {
        if self.link.is_none() {
            return Ok(false);
        }
        self.drain(Duration::from_millis(1))?;
        Ok(self.current.as_ref().map(|ready| ready.id) == self.newest.as_ref().map(|new| new.id))
    }

    fn refresh(&mut self) -> Result<(u64, &BchTemplate), String> {
        if self.link.is_none() {
            self.connect()?;
            let deadline = Instant::now() + FIRST_TEMPLATE_WAIT;
            while self.newest.is_none() || self.tip.is_none() {
                if Instant::now() >= deadline {
                    self.close();
                    return Err("template provider sent no template".into());
                }
                self.drain(Duration::from_millis(100))?;
            }
        }
        self.drain(Duration::from_millis(1))?;
        self.await_push()?;
        let newest = self
            .newest
            .clone()
            .ok_or("template provider sent no template")?;
        let tip = self.tip.ok_or("template provider sent no template")?;
        if self
            .current
            .as_ref()
            .is_some_and(|ready| ready.id == newest.id)
        {
            let ready = self.current.as_ref().ok_or(CLOSED)?;
            return Ok((self.generation, &ready.template));
        }
        let transactions = self
            .received
            .pushed(newest.id)
            .ok_or("template provider sent no transaction data in time")?
            .transactions
            .clone();
        // BCH: no required coinbase outputs, which would mean a Bitcoin
        // provider (a segwit commitment). A push's Success carries no
        // excess data (`finish_push`).
        if newest.outputs_count != 0 || !newest.outputs.is_empty() {
            return Err("template provider requires coinbase outputs (a Bitcoin template?)".into());
        }
        let mut template = BchTemplate::from_provided(Provided {
            previous_hash: tip.prev,
            version: newest.version,
            bits: tip.bits,
            target: tip.target,
            ntime: tip.ntime,
            prefix: &newest.prefix,
            value: newest.value,
            transactions,
            merkle_path: &newest.merkle_path,
            reserve: self.reserve,
            limits: newest.limits.or(self.last_limits),
        })
        .map_err(|_| "template provider sent an invalid template")?;
        // The network guard
        // What: a provider's new parent is confirmed on this server's
        // network (by the miner's node, or the network's Fulcrum servers)
        // before its template is mined.
        // Why: TDP carries no chain; a provider on another network would
        // waste every device's work.
        // Look here if: a provider is refused with "network is not
        // confirmed".
        let parent_time = match self.guarded {
            Some((parent, time)) if parent == tip.prev => time,
            _ => {
                let time = (self.guard)(&tip.prev, template.height)
                    .map_err(|_| "template provider's network is not confirmed")?;
                self.guarded = Some((tip.prev, time));
                time
            }
        };
        template.parent_time = parent_time;
        if let Some(old) = self.current.take() {
            if old.template.previous_hash == template.previous_hash {
                self.previous.push_back(old);
                while self.previous.len() >= MAX_ACTIVE_JOBS {
                    self.previous.pop_front();
                }
            } else {
                self.previous.clear();
            }
        }
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or("template generation exhausted")?;
        let ready = self.current.insert(Ready {
            id: newest.id,
            template,
        });
        Ok((self.generation, &ready.template))
    }

    // Solutions to a provider
    // What: a saved block goes back as SubmitSolution on the template it was
    // built from; it counts as accepted once the provider names it as a
    // later parent. Until then the journal retries it, and the server's
    // whole-block fallback sends it to a node too.
    // Why: TDP has no reply to a solution; a new parent is the provider's
    // answer.
    // Look here if: blocks on a provider's templates stay pending.
    fn submit_saved(&mut self, pending: &PendingBlock) -> SubmissionOutcome {
        if self.link.is_some() && self.drain(Duration::from_millis(1)).is_err() {
            return SubmissionOutcome::Pending("template-provider-closed");
        }
        let Some((header, coinbase)) = block_parts(&pending.block) else {
            return SubmissionOutcome::Pending("template-provider-template-gone");
        };
        let hash = double_sha256(&header);
        if self.confirmed.contains(&hash) {
            return SubmissionOutcome::Accepted;
        }
        let leaf = double_sha256(&coinbase);
        let found = self
            .current
            .iter()
            .chain(self.previous.iter())
            .find(|ready| {
                header[4..36] == ready.template.previous_hash[..]
                    && header[36..68] == fold(leaf, ready.template.merkle_path())[..]
            })
            .map(|ready| ready.id);
        let (Some(id), Some(link)) = (found, self.link.as_mut()) else {
            return SubmissionOutcome::Pending("template-provider-template-gone");
        };
        let word =
            |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap_or_default());
        // What: a winning coinbase over 65,535 bytes goes as
        // SubmitSolution.CoinbaseTx chunks (0x4C54 0x08), each but the last
        // a whole frame, then the SubmitSolution with the rest; one that
        // fits goes whole, byte for byte core Stratum V2.
        // Why: CHIP-2026-12, "0x08 SubmitSolution.CoinbaseTx" and "Chunking
        // Rules" 3 and 4: SubmitSolution.coinbase_tx is a B0_64K.
        // Look here if: a block with a large coinbase does not reach the
        // provider's node.
        let (chunks, tail) = chunks::split(&coinbase, SubmitSolutionCoinbaseTx::HEAD);
        let Ok(coinbase_tx) = tail.try_into() else {
            return SubmissionOutcome::Pending("template-provider-template-gone");
        };
        let sent = chunks
            .into_iter()
            .try_for_each(|chunk| {
                link.sender.send(
                    SubmitSolutionCoinbaseTx {
                        template_id: id,
                        chunk: chunk.to_vec(),
                    }
                    .frame()?,
                )
            })
            .and_then(|()| {
                encoded(
                    SubmitSolution {
                        template_id: id,
                        version: word(0),
                        ntime: word(68),
                        nonce: word(76),
                        coinbase_tx,
                    },
                    MESSAGE_TYPE_SUBMIT_SOLUTION,
                    false,
                )
            })
            .and_then(|frame| link.sender.send(frame));
        if sent.is_err() {
            self.close();
            return SubmissionOutcome::Pending("template-provider-closed");
        }
        SubmissionOutcome::Pending("submitted-to-template-provider")
    }

    fn reset(&mut self) {
        self.close();
        self.current = None;
        self.previous.clear();
        self.guarded = None;
    }
}

/// Whether a provider's answer to
/// RequestExtensions (`kind`, `payload`) grants 0x4C54, as the Job
/// Declaration client reads its pool's.
fn grants_large_templates(kind: u8, payload: &[u8]) -> Result<bool, String> {
    if kind == REQUEST_EXTENSIONS_SUCCESS {
        let success = RequestExtensionsSuccess::decode(payload)
            .filter(|success| success.request_id == EXTENSIONS_REQUEST)
            .ok_or(BROKE_PROTOCOL)?;
        return Ok(success.supported.contains(&LARGE_TEMPLATES));
    }
    let error = RequestExtensionsError::decode(payload)
        .filter(|error| error.request_id == EXTENSIONS_REQUEST)
        .ok_or(BROKE_PROTOCOL)?;
    match error.required.iter().find(|required| **required != LARGE_TEMPLATES) {
        Some(missing) => Err(format!(
            "the template provider requires SV2 extension 0x{missing:04x}, which this client does not implement"
        )),
        None => Ok(false),
    }
}

/// A saved block's header and coinbase.
fn block_parts(block: &str) -> Option<([u8; 80], Vec<u8>)> {
    let bytes = hex::decode(block).ok()?;
    let header: [u8; 80] = bytes.get(..80)?.try_into().ok()?;
    let at = match *bytes.get(80)? {
        0xfd => 83,
        0xfe => 85,
        0xff => 89,
        _ => 81,
    };
    let (_, length): (Transaction, usize) =
        consensus::deserialize_partial(bytes.get(at..)?).ok()?;
    Some((header, bytes.get(at..at + length)?.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::super::super::{
        extensions::{
            RequestTransactionDataTransactions, MERGE_DISCLOSURE, PAYOUT_OUTPUTS,
            SUBMIT_SOLUTION_COINBASE_TX,
        },
        template::Bounds,
        template_tests::rpc_template,
        transport::Limits,
        wire::{encoded, extension_frame},
    };
    use super::super::convert::tests::padded_coinbase;
    use super::super::large::{tests::template, Pusher};
    use super::*;
    use std::net::TcpListener;
    use stratum_core::template_distribution_sv2::{
        MESSAGE_TYPE_NEW_TEMPLATE, MESSAGE_TYPE_SET_NEW_PREV_HASH,
    };

    // What: a provider's address is sv2tp://HOST:PORT/KEY; without a key
    // only on this computer; a malformed key or address is refused.
    // Look here if: TdpAddress::parse changes.
    #[test]
    fn provider_addresses_need_a_key_unless_on_this_computer() {
        let mut encoded = vec![1, 0];
        encoded.extend([7; 32]);
        let key = stratum_core::bitcoin::base58::encode_check(&encoded);
        let pinned = TdpAddress::parse(&format!("sv2tp://tp.example:48442/{key}")).unwrap();
        assert_eq!(pinned.address, "tp.example:48442");
        assert_eq!(pinned.authority, Some([7; 32]));
        assert!(TdpAddress::parse("sv2tp://127.0.0.1:48442")
            .unwrap()
            .authority
            .is_none());
        assert!(TdpAddress::parse("sv2tp://localhost:8442/").is_ok());
        for bad in [
            "sv2tp://192.168.0.5:48442",
            "sv2tp://tp.example:48442/notakey",
            "stratum2+tcp://tp.example:48442",
            "sv2tp://tp.example/KEY",
        ] {
            assert!(TdpAddress::parse(bad).is_err(), "{bad}");
        }
    }

    /// A provider that grants 0x4C54, then sends `frames`.
    fn scripted(frames: Vec<SerializedFrame>) -> (TdpAddress, std::thread::JoinHandle<()>) {
        scripted_with(Vec::new(), frames)
    }

    /// The same, sending `early` before its setup answer.
    fn scripted_with(
        early: Vec<SerializedFrame>,
        frames: Vec<SerializedFrame>,
    ) -> (TdpAddress, std::thread::JoinHandle<()>) {
        provider(
            move |sender, receiver| {
                grant(sender, receiver);
                constraints(receiver);
                for frame in frames {
                    sender.send(frame).unwrap();
                }
                let _ = receiver.receive(Duration::from_secs(2));
            },
            early,
        )
    }

    /// A provider on loopback that answers one client's setup (after
    /// `early`), then runs `script` on the link.
    fn provider(
        script: impl FnOnce(&mut Sender, &mut Receiver) + Send + 'static,
        early: Vec<SerializedFrame>,
    ) -> (TdpAddress, std::thread::JoinHandle<()>) {
        let secret = [21; 32];
        let public = super::super::super::server::authority_public(&secret).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = TdpAddress {
            address: listener.local_addr().unwrap().to_string(),
            authority: Some(public),
        };
        let thread = std::thread::spawn(move || {
            let (mut sender, mut receiver) = set_up(&listener, &public, &secret, early);
            script(&mut sender, &mut receiver);
        });
        (address, thread)
    }

    /// Accepts the next client on `listener` and answers its setup, after
    /// `early`.
    fn set_up(
        listener: &TcpListener,
        public: &[u8; 32],
        secret: &[u8; 32],
        early: Vec<SerializedFrame>,
    ) -> (Sender, Receiver) {
        let session = Session::accept_with(
            listener.accept().unwrap().0,
            public,
            secret,
            Limits::TDP_SERVER,
        )
        .unwrap();
        let (mut sender, mut receiver) = session.split();
        receiver.receive(Duration::from_secs(5)).unwrap().unwrap();
        for frame in early {
            sender.send(frame).unwrap();
        }
        // A client that closes on an early frame may be gone before the
        // answer; the test sees that on the client's side.
        let _ = sender.send(
            encoded(
                stratum_core::common_messages_sv2::SetupConnectionSuccess {
                    used_version: 2,
                    flags: 0,
                },
                common::MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
                false,
            )
            .unwrap(),
        );
        (sender, receiver)
    }

    /// Reads the client's RequestExtensions, checked: request 1 for 0x4C54
    /// alone, sent right after the setup.
    fn asked(receiver: &mut Receiver) {
        let mut ask = receiver.receive(Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(
            (ask.header().ext_type(), ask.header().msg_type()),
            (NEGOTIATION, 0x00)
        );
        assert_eq!(
            RequestExtensions::decode(ask.payload()),
            Some(RequestExtensions {
                request_id: 1,
                requested: vec![LARGE_TEMPLATES],
            })
        );
    }

    /// Reads the client's RequestExtensions and grants it; the link then
    /// takes frames of the full U24 payload.
    fn grant(sender: &mut Sender, receiver: &mut Receiver) {
        asked(receiver);
        sender.send(granted()).unwrap();
        receiver.set_limits(Limits::JD);
    }

    /// Reads the client's frames up to its CoinbaseOutputConstraints.
    fn constraints(receiver: &mut Receiver) {
        while receiver
            .receive(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .header()
            .msg_type()
            != MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS
        {}
    }

    // What: a SetNewPrevHash naming a template never announced breaks the
    // protocol; the refresh fails with that reason and the link closes.
    // Look here if: TdpSource::handle changes.
    #[test]
    fn a_provider_breaking_the_protocol_fails_the_refresh() {
        let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        let stray = super::super::convert::set_new_prev_hash(9, &template).unwrap();
        assert_eq!(stray.header().msg_type(), MESSAGE_TYPE_SET_NEW_PREV_HASH);
        let (address, provider) = scripted(vec![stray]);
        let mut source = TdpSource::new(address, 122, Box::new(|_, _| Ok(None)));
        assert_eq!(source.refresh().err().as_deref(), Some(BROKE_PROTOCOL));
        assert!(source.link.is_none());
        provider.join().unwrap();
    }

    // What: a provider's frames of an extension this client does not know
    // (0x7777), before its setup answer and between templates, with and
    // without the channel bit, are discarded: the link stays up and the
    // next template (new bits) arrives. A NewTemplate with the channel bit
    // still breaks the protocol.
    // Look here if: TdpSource::handle or the setup's answer changes.
    #[test]
    fn a_providers_unknown_extension_frames_are_discarded() {
        let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        let mut raw = rpc_template();
        raw["bits"] = serde_json::json!("1d00ffff");
        raw["target"] = serde_json::json!(format!("00000000ffff{}", "00".repeat(26)));
        let limit = BchTemplate::from_rpc(&raw).unwrap();
        let unknown = |channel| extension_frame(0x7777, 0x00, channel, &[0; 8]).unwrap();
        let mut pusher = Pusher::default();
        let mut frames = announce(&mut pusher, 5, true, &template, &template, None);
        frames.extend([unknown(false), unknown(true)]);
        frames.extend(announce(&mut pusher, 6, true, &limit, &limit, None));
        let (address, provider) = scripted_with(vec![unknown(false)], frames);
        let mut source = TdpSource::new(address, 122, Box::new(|_, _| Ok(None)));
        let deadline = Instant::now() + Duration::from_secs(5);
        while source
            .current()
            .is_none_or(|(_, current)| current.bits != limit.bits)
        {
            assert!(Instant::now() < deadline, "the next template never arrived");
            source.refresh().unwrap();
        }
        assert!(source.link.is_some());
        provider.join().unwrap();
        let mut frame = super::super::convert::new_template(5, true, &template).unwrap();
        let payload = frame.payload().to_vec();
        let (address, provider) = scripted(vec![extension_frame(
            0,
            MESSAGE_TYPE_NEW_TEMPLATE,
            true,
            &payload,
        )
        .unwrap()]);
        let mut source = TdpSource::new(address, 122, Box::new(|_, _| Ok(None)));
        assert_eq!(source.refresh().err().as_deref(), Some(BROKE_PROTOCOL));
        provider.join().unwrap();
    }

    // What: NEG-05 on the client. A provider's 0x4C54 frame before its
    // setup answer (nothing is granted yet), and a 0x5052 or 0x4D4D frame
    // (never negotiated here, with and without the channel bit) after the
    // grant, break the protocol and close the link.
    // Why: CHIP "Handshake Rules" rule 5.
    // Look here if: TdpSource::connect or TdpSource::extension changes.
    #[test]
    fn a_providers_ungranted_bitcoin_cash_extension_frames_close_the_link() {
        let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        let early = extension_frame(LARGE_TEMPLATES, TEMPLATE_LIMITS, false, &[0; 36]).unwrap();
        let (address, handle) = provider(|_, _| (), vec![early]);
        let mut source = TdpSource::new(address, 122, Box::new(|_, _| Ok(None)));
        assert_eq!(source.refresh().err().as_deref(), Some(BROKE_PROTOCOL));
        handle.join().unwrap();
        for (extension, channel) in [
            (PAYOUT_OUTPUTS, false),
            (MERGE_DISCLOSURE, false),
            (MERGE_DISCLOSURE, true),
        ] {
            let mut frames = announce(&mut Pusher::default(), 5, true, &template, &template, None);
            frames.insert(
                0,
                extension_frame(extension, 0x00, channel, &[0; 8]).unwrap(),
            );
            // The client closes on the first frame, so the provider's later
            // sends may fail.
            let (address, handle) = provider(
                move |sender, receiver| {
                    grant(sender, receiver);
                    constraints(receiver);
                    for frame in frames {
                        if sender.send(frame).is_err() {
                            break;
                        }
                    }
                },
                Vec::new(),
            );
            let mut source = TdpSource::new(address, 122, Box::new(|_, _| Ok(None)));
            assert_eq!(
                source.refresh().err().as_deref(),
                Some(BROKE_PROTOCOL),
                "{extension:#x} {channel}"
            );
            assert!(source.link.is_none());
            handle.join().unwrap();
        }
    }

    // What: a template whose parent the guard does not confirm is refused
    // with "network is not confirmed"; the same template passes once the
    // guard confirms it. And carries the parent's time the
    // guard gave.
    // Look here if: the network guard changes.
    #[test]
    fn the_network_guard_refuses_a_provider_on_another_chain() {
        let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        let frames = || announce(&mut Pusher::default(), 5, true, &template, &template, None);
        let (address, provider) = scripted(frames());
        let mut source = TdpSource::new(
            address,
            122,
            Box::new(|_, _| Err("the parent is not on this network".into())),
        );
        assert_eq!(
            source.refresh().err().as_deref(),
            Some("template provider's network is not confirmed")
        );
        provider.join().unwrap();
        let (address, provider) = scripted(frames());
        let mut checked = Vec::new();
        let mut source = TdpSource::new(
            address,
            122,
            Box::new(move |previous, height| {
                checked.push((*previous, height));
                assert_eq!(height, 325_909);
                Ok(Some(1_699_999_990))
            }),
        );
        let (generation, refreshed) = source.refresh().unwrap();
        assert_eq!(generation, 1);
        assert_eq!(refreshed.height, 325_909);
        assert_eq!(refreshed.parent_time, Some(1_699_999_990));
        assert_eq!(refreshed.size_limit, 80 + 1 + 153 + 122);
        provider.join().unwrap();
    }

    // What: a second SetNewPrevHash on the same parent with new bits (a
    // provider at Chipnet's minimum-difficulty point) gives a new template
    // on those bits and their target, keeping the parent's time the guard
    // gave without asking it again.
    // Look here if: TdpSource::handle's SetNewPrevHash or the guard's cache
    // changes.
    #[test]
    fn new_bits_on_the_same_parent_reach_the_template() {
        let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        let mut raw = rpc_template();
        raw["bits"] = serde_json::json!("1d00ffff");
        raw["target"] = serde_json::json!(format!("00000000ffff{}", "00".repeat(26)));
        let limit = BchTemplate::from_rpc(&raw).unwrap();
        let mut pusher = Pusher::default();
        let mut frames = announce(&mut pusher, 5, true, &template, &template, None);
        frames.extend(announce(&mut pusher, 6, true, &limit, &limit, None));
        let (address, provider) = scripted(frames);
        let mut asked = 0;
        let mut source = TdpSource::new(
            address,
            122,
            Box::new(move |_, _| {
                asked += 1;
                assert_eq!(asked, 1, "the guard is asked once per parent");
                Ok(Some(1_699_999_990))
            }),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while source
            .current()
            .is_none_or(|(_, current)| current.bits != limit.bits)
        {
            assert!(Instant::now() < deadline, "the new bits never arrived");
            source.refresh().unwrap();
        }
        let (_, refreshed) = source.current().unwrap();
        assert_eq!(refreshed.previous_hash, template.previous_hash);
        assert_eq!(refreshed.target, limit.target);
        assert_eq!(refreshed.parent_time, Some(1_699_999_990));
        provider.join().unwrap();
    }

    // What: the reserve is 122 bytes for the payouts alone, and 175 with
    // the Chipnet test token (the 53-byte commitment).
    // Look here if: tdp::reserve changes.
    #[test]
    fn the_reserve_is_122_and_175_with_the_test_token() {
        assert_eq!(super::super::reserve(None), 122);
        let directory = super::super::super::journal::TestDirectory::new();
        let hub = super::super::super::merge::hub::TokenHub::test_token(
            crate::config::MiningNetwork::Chipnet,
            directory.0.join("proofs.json"),
            0x207f_ffff,
            Default::default(),
        )
        .unwrap();
        assert_eq!(super::super::reserve(hub.current().as_deref()), 175);
    }

    /// A provider that answers the client's RequestExtensions (checked:
    /// request 1 for 0x4C54 alone) with `answer`, or ignores it, reads up to
    /// the constraints, then sends each batch it is given, and stays until
    /// the batches end.
    fn paced(
        answer: Option<SerializedFrame>,
    ) -> (
        TdpAddress,
        std::thread::JoinHandle<()>,
        std::sync::mpsc::Sender<Vec<SerializedFrame>>,
    ) {
        let (batches, inbox) = std::sync::mpsc::channel::<Vec<SerializedFrame>>();
        let (address, thread) = provider(
            move |sender, receiver| {
                asked(receiver);
                if let Some(answer) = answer {
                    sender.send(answer).unwrap();
                }
                constraints(receiver);
                for batch in inbox {
                    for frame in batch {
                        sender.send(frame).unwrap();
                    }
                }
            },
            Vec::new(),
        );
        (address, thread, batches)
    }

    fn granted() -> SerializedFrame {
        RequestExtensionsSuccess {
            request_id: 1,
            supported: vec![LARGE_TEMPLATES],
        }
        .frame()
        .unwrap()
    }

    /// Template `id`'s NewTemplate (and with `future` its SetNewPrevHash),
    /// its TemplateLimits, then the push `pusher` makes of `data` for it
    /// (`frames` of it when given): the provider's bytes.
    fn announce(
        pusher: &mut Pusher,
        id: u64,
        future: bool,
        template: &BchTemplate,
        data: &BchTemplate,
        frames: Option<usize>,
    ) -> Vec<SerializedFrame> {
        announce_with(
            pusher,
            id,
            future,
            template,
            data,
            frames,
            Some(template.limits(id)),
        )
    }

    /// The same with `limits` as its TemplateLimits, or none.
    fn announce_with(
        pusher: &mut Pusher,
        id: u64,
        future: bool,
        template: &BchTemplate,
        data: &BchTemplate,
        frames: Option<usize>,
        limits: Option<TemplateLimits>,
    ) -> Vec<SerializedFrame> {
        let mut sent = vec![super::super::convert::new_template(id, future, template).unwrap()];
        if future {
            sent.push(super::super::convert::set_new_prev_hash(id, template).unwrap());
        }
        sent.extend(limits.map(|limits| limits.frame().unwrap()));
        pusher.push(id, data);
        for _ in 0..frames.unwrap_or(usize::MAX) {
            match pusher
                .next_frame(|asked| (asked == id).then_some((data, false)))
                .unwrap()
            {
                Some(frame) => sent.push(frame),
                None => break,
            }
        }
        sent
    }

    /// Refreshes `source` until its template has `template`'s transactions.
    fn refresh_to(source: &mut TdpSource, template: &BchTemplate) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while source
            .current()
            .is_none_or(|(_, current)| current.transactions() != template.transactions())
        {
            assert!(Instant::now() < deadline, "the template never arrived");
            source.refresh().unwrap();
        }
    }

    // What: a provider that grants 0x4C54 pushes each template; the client
    // rebuilds and mines it: 65,537 transactions in pages (more than the
    // core Success carries), then a refresh on the same parent as a delta,
    // then a push abandoned after its Kept and one page followed by a full
    // push on a new parent. A push whose list disagrees with its template's
    // merkle path breaks the protocol and closes the link. The client never
    // asks for transaction data.
    // Look here if: TdpSource's negotiation, push handling or refresh wait
    // changes.
    #[test]
    fn a_provider_granting_large_templates_has_its_pushes_rebuilt() {
        let (address, provider, batches) = paced(Some(granted()));
        let mut source = TdpSource::new(address, 122, Box::new(|_, _| Ok(None)));
        let mut pusher = Pusher::default();
        let big = template(1..=65_537, 0, 0xab);
        batches
            .send(announce(&mut pusher, 5, true, &big, &big, None))
            .unwrap();
        refresh_to(&mut source, &big);
        assert_eq!(source.current().unwrap().1.transactions().len(), 65_537);
        let delta = template(
            (1..=65_537).filter(|n| n % 7 != 0).chain([70_000, 70_001]),
            0,
            0xab,
        );
        let frames = announce(&mut pusher, 6, false, &delta, &delta, None);
        assert_eq!(frames[2].header().msg_type(), REQUEST_TRANSACTION_DATA_KEPT);
        batches.send(frames).unwrap();
        refresh_to(&mut source, &delta);
        let unfinished = template(1..=2500, 1024, 0xcd);
        let full = template(1..=2501, 1024, 0xcd);
        let mut frames = announce(&mut pusher, 7, true, &unfinished, &unfinished, Some(2));
        let next = announce(&mut pusher, 8, true, &full, &full, None);
        assert_ne!(
            next[3].header().msg_type(),
            REQUEST_TRANSACTION_DATA_KEPT,
            "a full push"
        );
        frames.extend(next);
        batches.send(frames).unwrap();
        refresh_to(&mut source, &full);
        let other = template(1..=2502, 1024, 0xcd);
        let wrong = template(1..=2503, 1024, 0xcd);
        batches
            .send(announce(&mut pusher, 9, false, &other, &wrong, None))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let error = loop {
            assert!(Instant::now() < deadline, "the bad push was taken");
            if let Err(error) = source.refresh() {
                break error;
            }
        };
        assert_eq!(error, BROKE_PROTOCOL);
        assert!(source.link.is_none());
        drop(batches);
        provider.join().unwrap();
    }

    /// A provider that reads the client's RequestExtensions, runs
    /// `answer`, and then checks that the client sends nothing more (no
    /// constraints) and closes the link.
    fn refusing(
        answer: impl FnOnce(&mut Sender) + Send + 'static,
    ) -> (TdpAddress, std::thread::JoinHandle<()>) {
        provider(
            move |sender, receiver| {
                asked(receiver);
                answer(sender);
                let deadline = Instant::now() + Duration::from_secs(15);
                loop {
                    assert!(Instant::now() < deadline, "the client kept the link");
                    match receiver.receive(Duration::from_millis(100)) {
                        Err(_) => break,
                        Ok(None) => (),
                        Ok(Some(frame)) => {
                            panic!("the client sent {:#x}", frame.header().msg_type())
                        }
                    }
                }
            },
            Vec::new(),
        )
    }

    // What: NEG-03 on the client. A provider that does not grant 0x4C54 is
    // not used: one answering RequestExtensions.Error, one answering
    // Success without it, one that stays silent past the wait, one that
    // goes on to a template before answering and one that closes the link
    // on the request all fail the refresh with the error naming 0x4C54;
    // the client sends no constraints and closes the link. One that
    // requires an extension this client does not implement fails naming
    // that extension.
    // Why: CHIP "Serving Bitcoin Cash" rule 4: no degraded mode.
    // Look here if: TdpSource::connect changes.
    #[test]
    fn a_provider_that_does_not_grant_0x4c54_is_not_used() {
        let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        let refused = |required: Vec<u16>| {
            RequestExtensionsError {
                request_id: 1,
                unsupported: vec![LARGE_TEMPLATES],
                required,
            }
            .frame()
            .unwrap()
        };
        let without = RequestExtensionsSuccess {
            request_id: 1,
            supported: Vec::new(),
        }
        .frame()
        .unwrap();
        let first = super::super::convert::new_template(5, true, &template).unwrap();
        type Answer = Box<dyn FnOnce(&mut Sender) + Send>;
        let answers: Vec<(Answer, &str)> = vec![
            (
                Box::new({
                    let refused = refused(Vec::new());
                    move |sender: &mut Sender| sender.send(refused).unwrap()
                }),
                NO_LARGE_TEMPLATES,
            ),
            (
                Box::new(move |sender: &mut Sender| sender.send(without).unwrap()),
                NO_LARGE_TEMPLATES,
            ),
            (Box::new(|_: &mut Sender| ()), NO_LARGE_TEMPLATES),
            (
                Box::new(move |sender: &mut Sender| sender.send(first).unwrap()),
                NO_LARGE_TEMPLATES,
            ),
            (Box::new(|sender: &mut Sender| sender.close()), NO_LARGE_TEMPLATES),
            (
                Box::new({
                    let refused = refused(vec![0x1234]);
                    move |sender: &mut Sender| sender.send(refused).unwrap()
                }),
                "the template provider requires SV2 extension 0x1234, which this client does not implement",
            ),
        ];
        for (answer, expected) in answers {
            let (address, provider) = refusing(answer);
            let mut source = TdpSource::new(address, 122, Box::new(|_, _| Ok(None)));
            assert_eq!(source.refresh().err().as_deref(), Some(expected));
            assert!(source.link.is_none());
            drop(source);
            provider.join().unwrap();
        }
        assert!(NO_LARGE_TEMPLATES.contains("0x4C54"));
    }

    // What: TD-06 on the client. A TemplateLimits after its NewTemplate and
    // SetNewPrevHash becomes the template's bounds; a later template
    // without one keeps the link's latest; a provider that never sends one
    // gives today's consensus bounds.
    // Why: CHIP "0x09 TemplateLimits" rules 3 and 4.
    // Look here if: TdpSource::template_limits or refresh changes.
    #[test]
    fn template_limits_become_the_templates_bounds() {
        let first = template(1..=3, 0, 0xab);
        let second = template(1..=4, 0, 0xab);
        let limits = TemplateLimits {
            template_id: 5,
            block_size_limit: 64_000_000,
            max_tx_size: 2_000_000,
            max_coinbase_size: 1_500_000,
            min_tx_size: 100,
        };
        let mut pusher = Pusher::default();
        let (address, provider, batches) = paced(Some(granted()));
        let mut source = TdpSource::new(address, 122, Box::new(|_, _| Ok(None)));
        batches
            .send(announce_with(
                &mut pusher,
                5,
                true,
                &first,
                &first,
                None,
                Some(limits),
            ))
            .unwrap();
        refresh_to(&mut source, &first);
        let reported = Bounds {
            max_tx_size: 2_000_000,
            max_coinbase_size: 1_500_000,
            min_tx_size: 100,
            block_size_limit: Some(64_000_000),
        };
        assert_eq!(source.current().unwrap().1.bounds, reported);
        batches
            .send(announce_with(
                &mut pusher,
                6,
                false,
                &second,
                &second,
                None,
                None,
            ))
            .unwrap();
        refresh_to(&mut source, &second);
        assert_eq!(source.current().unwrap().1.bounds, reported);
        drop(batches);
        provider.join().unwrap();
        let (address, provider) = scripted(announce_with(
            &mut Pusher::default(),
            5,
            true,
            &first,
            &first,
            None,
            None,
        ));
        let mut source = TdpSource::new(address, 122, Box::new(|_, _| Ok(None)));
        refresh_to(&mut source, &first);
        assert_eq!(source.current().unwrap().1.bounds, Bounds::CONSENSUS);
        provider.join().unwrap();
    }

    // What: TD-06 and TD-01 on the client: each of these closes the link
    // with the protocol broken: a TemplateLimits with a zero limit (each of
    // the four), max_tx_size or max_coinbase_size one over block_size_limit,
    // min_tx_size one over max_tx_size or max_coinbase_size, a template id
    // other than the latest announced (one below, one above), one byte
    // short of 36, or after its template's first page; and an empty page.
    // Why: CHIP "0x09 TemplateLimits" rule 3, "Chunking Rules" rule 1.
    // Look here if: TemplateLimits::check, TdpSource::template_limits or
    // Received::page changes.
    #[test]
    fn bad_template_limits_and_empty_pages_close_the_link() {
        let template = template(1..=3, 0, 0xab);
        let good = template.limits(5);
        let with = |change: &dyn Fn(&mut TemplateLimits)| {
            let mut limits = good;
            change(&mut limits);
            limits.frame().unwrap()
        };
        let page = |transactions: Vec<Vec<u8>>| {
            RequestTransactionDataTransactions {
                template_id: 5,
                transactions,
            }
            .frame()
            .unwrap()
        };
        let mut payload = good.encode().unwrap();
        payload.pop();
        let bad: Vec<Vec<SerializedFrame>> = vec![
            vec![with(&|limits| limits.block_size_limit = 0)],
            vec![with(&|limits| limits.max_tx_size = 0)],
            vec![with(&|limits| limits.max_coinbase_size = 0)],
            vec![with(&|limits| limits.min_tx_size = 0)],
            vec![with(&|limits| {
                limits.max_tx_size = limits.block_size_limit + 1
            })],
            vec![with(&|limits| {
                limits.max_coinbase_size = limits.block_size_limit + 1
            })],
            vec![with(&|limits| {
                limits.max_tx_size = 1_000;
                limits.min_tx_size = 1_001;
            })],
            vec![with(&|limits| {
                limits.max_coinbase_size = 1_000;
                limits.min_tx_size = 1_001;
            })],
            vec![with(&|limits| limits.template_id = 4)],
            vec![with(&|limits| limits.template_id = 6)],
            vec![extension_frame(LARGE_TEMPLATES, TEMPLATE_LIMITS, false, &payload).unwrap()],
            vec![
                page(vec![template.transactions()[0].to_vec()]),
                good.frame().unwrap(),
            ],
            vec![good.frame().unwrap(), page(Vec::new())],
        ];
        for (index, frames) in bad.into_iter().enumerate() {
            let mut sent = vec![
                super::super::convert::new_template(5, true, &template).unwrap(),
                super::super::convert::set_new_prev_hash(5, &template).unwrap(),
            ];
            sent.extend(frames);
            let (address, provider) = scripted(sent);
            let mut source = TdpSource::new(address, 122, Box::new(|_, _| Ok(None)));
            assert_eq!(
                source.refresh().err().as_deref(),
                Some(BROKE_PROTOCOL),
                "case {index}"
            );
            assert!(source.link.is_none());
            provider.join().unwrap();
        }
    }

    // What: CB-01, CB-02 and CB-03 for the sender of 0x08: a winning
    // coinbase of 65,535 bytes goes whole in SubmitSolution; one of 65,536
    // bytes, and one of 1,000,000, go as one SubmitSolution.CoinbaseTx
    // chunk of every byte (named by the template id) and a SubmitSolution
    // with an empty coinbase field. The provider rebuilds each byte for
    // byte.
    // Why: CHIP "Chunking Rules" rules 2 to 4.
    // Look here if: TdpSource::submit_saved or chunks::split changes.
    #[test]
    fn a_winning_coinbase_over_65_535_bytes_goes_in_chunks() {
        let template = BchTemplate::from_rpc(&rpc_template()).unwrap();
        let sizes = [65_535usize, 65_536, 1_000_000];
        let (rebuilt, inbox) = std::sync::mpsc::channel::<(Vec<usize>, Vec<u8>)>();
        let frames = announce(&mut Pusher::default(), 5, true, &template, &template, None);
        let (address, provider) = provider(
            move |sender, receiver| {
                grant(sender, receiver);
                constraints(receiver);
                for frame in frames {
                    sender.send(frame).unwrap();
                }
                for _ in sizes {
                    let mut chunks = Vec::new();
                    let mut coinbase = Vec::new();
                    loop {
                        let mut frame = receiver.receive(Duration::from_secs(10)).unwrap().unwrap();
                        let header = frame.header();
                        match (header.ext_type(), header.msg_type()) {
                            (LARGE_TEMPLATES, SUBMIT_SOLUTION_COINBASE_TX) => {
                                let chunk =
                                    SubmitSolutionCoinbaseTx::decode(frame.payload()).unwrap();
                                assert_eq!(chunk.template_id, 5);
                                chunks.push(chunk.chunk.len());
                                coinbase.extend(chunk.chunk);
                            }
                            (0, MESSAGE_TYPE_SUBMIT_SOLUTION) => {
                                let solution: SubmitSolution =
                                    binary_sv2::from_bytes(frame.payload()).unwrap();
                                assert_eq!(solution.template_id, 5);
                                chunks.push(solution.coinbase_tx.as_ref().len());
                                coinbase.extend_from_slice(solution.coinbase_tx.as_ref());
                                break;
                            }
                            other => panic!("unexpected frame {other:#x?}"),
                        }
                    }
                    rebuilt.send((chunks, coinbase)).unwrap();
                }
            },
            Vec::new(),
        );
        let mut source = TdpSource::new(address, 122, Box::new(|_, _| Ok(None)));
        source.refresh().unwrap();
        for (size, expected) in
            sizes
                .into_iter()
                .zip([vec![65_535], vec![65_536, 0], vec![1_000_000, 0]])
        {
            let coinbase = padded_coinbase(&[3, 0x15, 0xf9, 0x04], &[size as u8; 8], 1, size);
            let mut block = template.version.to_le_bytes().to_vec();
            block.extend(template.previous_hash);
            block.extend(fold(double_sha256(&coinbase), template.merkle_path()));
            block.extend(template.current_time.to_le_bytes());
            block.extend(template.bits.to_le_bytes());
            block.extend(0u32.to_le_bytes());
            block.push(1);
            block.extend(&coinbase);
            let pending = PendingBlock {
                hash: String::new(),
                block: hex::encode(&block),
                payout: None,
                miner: None,
                operator: None,
            };
            assert!(matches!(
                source.submit_saved(&pending),
                SubmissionOutcome::Pending("submitted-to-template-provider")
            ));
            let (chunks, rebuilt) = inbox.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(chunks, expected, "{size}");
            assert!(rebuilt == coinbase, "{size}");
        }
        provider.join().unwrap();
    }
}
