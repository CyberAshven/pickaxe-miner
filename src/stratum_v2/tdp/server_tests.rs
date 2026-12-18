//! A Template Distribution client on the reference crates against the real
//! server, over Noise, with CPU-solved headers. The node fixture decodes the
//! blocks it is sent with `bitcoin::Block`; this is not live chain proof.

use super::super::{
    chunks,
    extensions::{
        ExtensionMessage, RequestExtensions, RequestTransactionDataKept,
        RequestTransactionDataTransactions, SubmitSolutionCoinbaseTx, TemplateLimits,
        LARGE_TEMPLATES, MERGE_DISCLOSURE, PAYOUT_OUTPUTS, REQUEST_TRANSACTION_DATA_KEPT,
        REQUEST_TRANSACTION_DATA_TRANSACTIONS, SUBMIT_SOLUTION_COINBASE_TX, TEMPLATE_LIMITS,
    },
    journal::TestDirectory,
    server::{ServerStats, TemplateServerStats},
    server_tests::{pool_node, Running},
    template::{compact_target, double_sha256, fold, Bounds, Hash},
    template_tests::transaction,
    transport::{Limits, Receiver, Sender, Session},
    wire::{encoded, extension_frame},
};
use super::convert::tests::{padded_coinbase, sri_coinbase};
use super::large::Received;
use serde_json::{json, Value};
use std::{
    net::TcpStream,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use stratum_core::{
    binary_sv2::{self, GetSize, Serialize},
    bitcoin::{block::Header, consensus, Block},
    codec_sv2::SerializedFrame,
    common_messages_sv2::{self as common, Protocol, SetupConnection, SetupConnectionError},
    extensions_sv2::{
        EXTENSION_TYPE_EXTENSIONS_NEGOTIATION, MESSAGE_TYPE_REQUEST_EXTENSIONS,
        MESSAGE_TYPE_REQUEST_EXTENSIONS_ERROR, MESSAGE_TYPE_REQUEST_EXTENSIONS_SUCCESS,
    },
    template_distribution_sv2::{
        CoinbaseOutputConstraints, NewTemplate, RequestTransactionData,
        RequestTransactionDataError, RequestTransactionDataSuccess, SetNewPrevHash, SubmitSolution,
        MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS, MESSAGE_TYPE_NEW_TEMPLATE,
        MESSAGE_TYPE_REQUEST_TRANSACTION_DATA, MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_ERROR,
        MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS, MESSAGE_TYPE_SET_NEW_PREV_HASH,
        MESSAGE_TYPE_SUBMIT_SOLUTION,
    },
};

/// What a client keeps of a NewTemplate, its TemplateLimits and its push.
#[derive(Clone)]
struct Template {
    id: u64,
    future: bool,
    version: u32,
    prefix: Vec<u8>,
    value: u64,
    path: Vec<Hash>,
    /// Its TemplateLimits, which comes after the NewTemplate (and its
    /// SetNewPrevHash) and before any of its transaction data.
    limits: TemplateLimits,
    /// The frames of its push, up to and with the core Success: each
    /// frame's extension type, message type and payload.
    frames: Vec<(u16, u8, Vec<u8>)>,
    /// The transactions the push rebuilt, checked against `path`.
    transactions: Vec<Vec<u8>>,
}

/// What a client keeps of a SetNewPrevHash.
#[derive(Clone, Copy)]
struct Parent {
    previous: Hash,
    time: u32,
    bits: u32,
}

struct Solved {
    id: u64,
    /// The coinbase as sent, with BIP141 bytes when asked for.
    sent: Vec<u8>,
    /// The same coinbase without them, as the block must carry it.
    plain: Vec<u8>,
    version: u32,
    time: u32,
    nonce: u32,
}

struct Client {
    sender: Sender,
    receiver: Receiver,
    /// The pushes read so far, the base of the next delta.
    received: Received,
}

impl Client {
    fn connect(server: &Running, limits: Limits) -> Self {
        let (sender, receiver) = Session::initiate_with(
            TcpStream::connect(server.templates.unwrap()).unwrap(),
            server.authority,
            limits,
        )
        .unwrap()
        .split();
        Self {
            sender,
            receiver,
            received: Received::default(),
        }
    }

    /// A client whose setup the server accepted, with no extension asked
    /// for yet.
    fn setup_only(server: &Running) -> Self {
        let mut client = Self::connect(server, Limits::TDP_CLIENT);
        client.send_setup(Protocol::TemplateDistributionProtocol, 2, 2, 0);
        let frame = client.receive();
        assert_eq!(
            frame.header().msg_type(),
            common::MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS
        );
        client
    }

    /// A client whose setup the server accepted and which was granted
    /// 0x4C54 right after it (CHIP "Serving Bitcoin Cash" rule 3); it then
    /// sends frames up to the full U24 payload.
    fn setup(server: &Running) -> Self {
        let mut client = Self::setup_only(server);
        let mut reply = client.negotiate(1, &[LARGE_TEMPLATES]);
        assert_eq!(
            (reply.header().ext_type(), reply.header().msg_type()),
            (
                EXTENSION_TYPE_EXTENSIONS_NEGOTIATION,
                MESSAGE_TYPE_REQUEST_EXTENSIONS_SUCCESS
            )
        );
        assert_eq!(reply.payload().to_vec(), [1, 0, 1, 0, 0x54, 0x4c]);
        client.sender.set_limits(Limits::JD);
        client
    }

    fn send<T: Serialize + GetSize>(&mut self, message: T, kind: u8) {
        self.sender
            .send(encoded(message, kind, false).unwrap())
            .unwrap();
    }

    fn send_setup(&mut self, protocol: Protocol, min: u16, max: u16, flags: u32) {
        self.send(
            SetupConnection {
                protocol,
                min_version: min,
                max_version: max,
                flags,
                endpoint_host: "localhost".try_into().unwrap(),
                endpoint_port: 48442,
                vendor: "SRI-shaped test client".try_into().unwrap(),
                hardware_version: "".try_into().unwrap(),
                firmware: "".try_into().unwrap(),
                device_id: "".try_into().unwrap(),
            },
            common::MESSAGE_TYPE_SETUP_CONNECTION,
        );
    }

    fn constraints(&mut self, size: u32) {
        self.send(
            CoinbaseOutputConstraints {
                coinbase_output_max_additional_size: size,
                coinbase_output_max_additional_sigops: 0,
            },
            MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS,
        );
    }

    /// The same with the channel bit, which no Template Distribution
    /// message has.
    fn channel_constraints(&mut self, size: u32) {
        let message = CoinbaseOutputConstraints {
            coinbase_output_max_additional_size: size,
            coinbase_output_max_additional_sigops: 0,
        };
        let frame = encoded(message, MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS, true).unwrap();
        self.sender.send(frame).unwrap();
    }

    /// `payload` as message `kind` of `extension`.
    fn send_extension(&mut self, extension: u16, kind: u8, channel: bool, payload: &[u8]) {
        self.sender
            .send(extension_frame(extension, kind, channel, payload).unwrap())
            .unwrap();
    }

    /// A SubmitSolution.CoinbaseTx chunk (0x4C54 0x08) for `template_id`,
    /// written by hand so an empty chunk, which the encoder refuses, can be
    /// sent too.
    fn send_chunk(&mut self, template_id: u64, chunk: &[u8]) {
        let mut payload = template_id.to_le_bytes().to_vec();
        payload.extend_from_slice(&(chunk.len() as u32).to_le_bytes()[..3]);
        payload.extend_from_slice(chunk);
        self.send_extension(
            LARGE_TEMPLATES,
            SUBMIT_SOLUTION_COINBASE_TX,
            false,
            &payload,
        );
    }

    fn receive(&mut self) -> SerializedFrame {
        self.receive_within(Duration::from_secs(5))
    }

    fn receive_within(&mut self, wait: Duration) -> SerializedFrame {
        self.receiver
            .receive(wait)
            .unwrap()
            .unwrap_or_else(|| panic!("a frame within {wait:?}"))
    }

    /// True when nothing arrives for `wait`.
    fn quiet(&mut self, wait: Duration) -> bool {
        self.receiver.receive(wait).unwrap().is_none()
    }

    /// True once the server has closed the session, within `wait`.
    fn closed_within(&mut self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            match self.receiver.receive(Duration::from_millis(100)) {
                Err(_) => return true,
                Ok(Some(_)) => return false,
                Ok(None) => (),
            }
        }
        false
    }

    fn template(&mut self) -> Template {
        self.announced(Duration::from_secs(5)).0
    }

    /// A future template and the SetNewPrevHash that activates it.
    fn future_template(&mut self) -> (Template, Parent) {
        self.future_template_within(Duration::from_secs(5))
    }

    /// The same, waiting up to `wait` for the template.
    fn future_template_within(&mut self, wait: Duration) -> (Template, Parent) {
        let (template, parent) = self.announced(wait);
        assert!(template.future);
        (template, parent.unwrap())
    }

    /// The next template as a client of 0x4C54 reads it: the NewTemplate,
    /// its SetNewPrevHash when it is a future one, its TemplateLimits
    /// (CHIP "0x09 TemplateLimits" rule 1: after those, before any
    /// transaction data) and its push.
    fn announced(&mut self, wait: Duration) -> (Template, Option<Parent>) {
        let mut frame = self.receive_within(wait);
        assert_eq!(
            (frame.header().ext_type(), frame.header().msg_type()),
            (0, MESSAGE_TYPE_NEW_TEMPLATE)
        );
        let message: NewTemplate = binary_sv2::from_bytes(frame.payload()).unwrap();
        assert_eq!(message.coinbase_tx_version, 2);
        assert_eq!(message.coinbase_tx_input_sequence, u32::MAX);
        assert_eq!(message.coinbase_tx_outputs_count, 0);
        assert!(message.coinbase_tx_outputs.as_ref().is_empty());
        assert_eq!(message.coinbase_tx_locktime, 0);
        let (id, future, version) = (
            message.template_id,
            message.future_template,
            message.version,
        );
        let prefix = message.coinbase_prefix.as_ref().to_vec();
        let value = message.coinbase_tx_value_remaining;
        let path: Vec<Hash> = message
            .merkle_path
            .iter()
            .map(|hash| hash.as_ref().try_into().unwrap())
            .collect();
        let parent = if future {
            let mut frame = self.receive();
            assert_eq!(frame.header().msg_type(), MESSAGE_TYPE_SET_NEW_PREV_HASH);
            let message: SetNewPrevHash = binary_sv2::from_bytes(frame.payload()).unwrap();
            assert_eq!(message.template_id, id);
            let target: Hash = message.target.as_ref().try_into().unwrap();
            assert_eq!(target, compact_target(message.n_bits).unwrap());
            Some(Parent {
                previous: message.prev_hash.as_ref().try_into().unwrap(),
                time: message.ntime_start,
                bits: message.n_bits,
            })
        } else {
            None
        };
        let mut frame = self.receive();
        assert_eq!(
            (frame.header().ext_type(), frame.header().msg_type()),
            (LARGE_TEMPLATES, TEMPLATE_LIMITS),
            "TemplateLimits before any transaction data"
        );
        let limits = TemplateLimits::decode(frame.payload()).unwrap();
        assert_eq!(limits.template_id, id);
        limits.check().unwrap();
        self.received.announced(id);
        let frames = self.push(id, &path);
        let transactions = self
            .received
            .pushed(id)
            .unwrap()
            .transactions
            .iter()
            .map(|tx| tx.to_vec())
            .collect();
        let template = Template {
            id,
            future,
            version,
            prefix,
            value,
            path,
            limits,
            frames,
            transactions,
        };
        (template, parent)
    }

    fn submit(&mut self, solved: &Solved) {
        self.send(
            SubmitSolution {
                template_id: solved.id,
                version: solved.version,
                ntime: solved.time,
                nonce: solved.nonce,
                coinbase_tx: solved.sent.as_slice().try_into().unwrap(),
            },
            MESSAGE_TYPE_SUBMIT_SOLUTION,
        );
    }

    /// The same as Pickaxe's template client sends it: the coinbase in
    /// 0x08 chunks when it is over 65,535 bytes, the rest in SubmitSolution.
    fn submit_chunked(&mut self, solved: &Solved) {
        let (chunks, tail) = chunks::split(&solved.sent, SubmitSolutionCoinbaseTx::HEAD);
        for chunk in chunks {
            self.send_chunk(solved.id, chunk);
        }
        self.send(
            SubmitSolution {
                template_id: solved.id,
                version: solved.version,
                ntime: solved.time,
                nonce: solved.nonce,
                coinbase_tx: tail.try_into().unwrap(),
            },
            MESSAGE_TYPE_SUBMIT_SOLUTION,
        );
    }

    /// RequestExtensions `request_id` for
    /// `requested`, and the server's answer.
    fn negotiate(&mut self, request_id: u16, requested: &[u16]) -> SerializedFrame {
        self.sender
            .send(
                RequestExtensions {
                    request_id,
                    requested: requested.to_vec(),
                }
                .frame()
                .unwrap(),
            )
            .unwrap();
        self.receive()
    }

    /// The push of template `id`, frame by frame up to the core Success,
    /// read by `received` (which checks the list against `path`): each
    /// frame's extension type, message type and payload.
    fn push(&mut self, id: u64, path: &[Hash]) -> Vec<(u16, u8, Vec<u8>)> {
        let mut frames = Vec::new();
        loop {
            let mut frame = self.receive();
            let header = frame.header();
            let parts = (
                header.ext_type(),
                header.msg_type(),
                frame.payload().to_vec(),
            );
            match (parts.0, parts.1) {
                (LARGE_TEMPLATES, REQUEST_TRANSACTION_DATA_KEPT) => {
                    self.received.kept(&parts.2).unwrap()
                }
                (LARGE_TEMPLATES, REQUEST_TRANSACTION_DATA_TRANSACTIONS) => {
                    self.received.page(&parts.2).unwrap()
                }
                (0, MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS) => {
                    let data: RequestTransactionDataSuccess =
                        binary_sv2::from_bytes(frame.payload()).unwrap();
                    assert_eq!(data.template_id, id);
                    let last = data
                        .transaction_list
                        .iter()
                        .map(|tx| Arc::from(tx.as_ref()))
                        .collect();
                    self.received.finish(id, last, path).unwrap();
                    frames.push(parts);
                    return frames;
                }
                other => panic!("unexpected frame {other:#x?}"),
            }
            frames.push(parts);
        }
    }

    /// A template's transactions, or the error code.
    fn request(&mut self, id: u64) -> Result<Vec<Vec<u8>>, String> {
        self.send(
            RequestTransactionData { template_id: id },
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA,
        );
        let mut frame = self.receive();
        match frame.header().msg_type() {
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS => {
                let data: RequestTransactionDataSuccess =
                    binary_sv2::from_bytes(frame.payload()).unwrap();
                assert_eq!(data.template_id, id);
                assert!(data.excess_data.as_ref().is_empty());
                Ok(data
                    .transaction_list
                    .iter()
                    .map(|tx| tx.as_ref().to_vec())
                    .collect())
            }
            MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_ERROR => {
                let error: RequestTransactionDataError =
                    binary_sv2::from_bytes(frame.payload()).unwrap();
                assert_eq!(error.template_id, id);
                Err(String::from_utf8_lossy(error.error_code.as_ref()).into_owned())
            }
            other => panic!("unexpected message {other:#x}"),
        }
    }
}

/// A solution for `template` on `parent`, its coinbase built as SRI's job
/// factory builds one; `prefix` replaces the template's when given.
fn solve(
    template: &Template,
    parent: &Parent,
    extranonce: u8,
    witness: bool,
    prefix: Option<&[u8]>,
) -> Solved {
    let prefix = prefix.unwrap_or(&template.prefix);
    let plain = sri_coinbase(prefix, &[extranonce; 16], template.value, false);
    let sent = sri_coinbase(prefix, &[extranonce; 16], template.value, witness);
    let root = fold(double_sha256(&plain), &template.path);
    // Version rolling, as ASICs behind a pool do.
    let version = template.version ^ 0x2000;
    let mut bytes = version.to_le_bytes().to_vec();
    bytes.extend(parent.previous);
    bytes.extend(root);
    bytes.extend(parent.time.to_le_bytes());
    bytes.extend(parent.bits.to_le_bytes());
    bytes.extend(0u32.to_le_bytes());
    let mut header: Header = consensus::deserialize(&bytes).unwrap();
    let nonce = (0..10_000)
        .find(|nonce| {
            header.nonce = *nonce;
            header.validate_pow(header.target()).is_ok()
        })
        .expect("the test target yields a CPU solution");
    Solved {
        id: template.id,
        sent,
        plain,
        version,
        time: parent.time,
        nonce,
    }
}

/// The test transactions numbered `numbers`, in
/// CTOR order as a node lists them, and their bytes.
fn sorted(numbers: impl IntoIterator<Item = u32>) -> (Vec<Value>, Vec<Vec<u8>>) {
    let mut txs: Vec<Value> = numbers.into_iter().map(transaction).collect();
    txs.sort_by_key(|tx| tx["txid"].as_str().unwrap().to_owned());
    let bytes = txs
        .iter()
        .map(|tx| hex::decode(tx["data"].as_str().unwrap()).unwrap())
        .collect();
    (txs, bytes)
}

fn counts(stats: &ServerStats) -> TemplateServerStats {
    stats.template_server.clone().unwrap_or_default()
}

fn relay_journal(server: &Running) -> Value {
    serde_json::from_slice(&std::fs::read(server.relay_path()).unwrap()).unwrap()
}

// What: SetupConnection for Template Distribution version 2 with no flags
// succeeds; another protocol, a version range without 2 or any flag is
// answered with its error (echoing the flags) and the session closes.
// Look here if: tdp::server::setup changes.
#[test]
fn setup_succeeds_for_version_2_and_refuses_other_protocols_versions_and_flags() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    for (protocol, min, max, flags, refusal) in [
        (Protocol::TemplateDistributionProtocol, 1, 3, 0, None),
        (
            Protocol::MiningProtocol,
            2,
            2,
            0,
            Some(("unsupported-protocol", 0)),
        ),
        (
            Protocol::TemplateDistributionProtocol,
            3,
            3,
            0,
            Some(("protocol-version-mismatch", 0)),
        ),
        (
            Protocol::TemplateDistributionProtocol,
            2,
            2,
            0b101,
            Some(("unsupported-feature-flags", 0b101)),
        ),
    ] {
        let mut client = Client::connect(&server, Limits::TDP_CLIENT);
        client.send_setup(protocol, min, max, flags);
        let mut reply = client.receive();
        match refusal {
            None => assert_eq!(
                reply.header().msg_type(),
                common::MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS
            ),
            Some((code, echoed)) => {
                assert_eq!(
                    reply.header().msg_type(),
                    common::MESSAGE_TYPE_SETUP_CONNECTION_ERROR
                );
                let error: SetupConnectionError = binary_sv2::from_bytes(reply.payload()).unwrap();
                assert_eq!(error.error_code.as_ref(), code.as_bytes());
                assert_eq!(error.flags, echoed);
                assert!(client.closed_within(Duration::from_secs(3)));
            }
        }
    }
}

// What: no template goes out before the client's CoinbaseOutputConstraints;
// the first then follows at once; a client that never sends them is closed
// after the setup deadline (3 s in tests, 10 s otherwise).
// Look here if: the session's setup steps change.
#[test]
fn no_template_before_constraints_and_a_silent_client_is_closed() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut client = Client::setup(&server);
    assert!(client.quiet(Duration::from_millis(500)));
    client.constraints(0);
    let (template, parent) = client.future_template();
    assert_eq!(
        template.prefix,
        [3, 0x15, 0xf9, 0x04],
        "height 325,909 alone"
    );
    assert_eq!(template.value, 312_500_000);
    assert_eq!(parent.previous, [0xab; 32]);
    let mut silent = Client::setup(&server);
    assert!(silent.closed_within(Duration::from_secs(8)));
}

// What: the first template is a future one with its SetNewPrevHash; the
// same template's lease renewals send nothing; a constraints change on the
// same parent sends a current (not future) template only; a block moves the
// node to a new parent, which comes as a future template and its
// SetNewPrevHash; template ids always rise.
// Look here if: Active::offer or the session loop changes.
#[test]
fn templates_follow_the_node_future_on_a_new_parent_and_current_on_the_same_one() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut client = Client::setup(&server);
    client.constraints(122);
    let (first, parent) = client.future_template();
    assert!(client.quiet(Duration::from_millis(600)));
    client.constraints(221);
    let same = client.template();
    assert!(!same.future && same.id > first.id);
    assert!(client.quiet(Duration::from_millis(300)));
    client.submit(&solve(&same, &parent, 1, false, None));
    let (next, next_parent) = client.future_template();
    assert!(next.id > same.id);
    assert_ne!(next_parent.previous, parent.previous);
    server.wait(|stats| counts(stats).sent >= 3 && counts(stats).clients == 1);
}

// What: when the node's template moves to new bits on the same parent
// (Chipnet's limit at the parent's time plus 1200 s), the client gets a
// future template and a SetNewPrevHash on that parent with the new bits and
// their target, not a current template; its earlier template is then stale.
// Look here if: Active::offer's same-parent bits change.
#[test]
fn new_bits_on_the_same_parent_come_with_a_set_new_prev_hash() {
    let node = pool_node();
    // The point (the parent's time plus 1201 s) comes about 8 s from now,
    // so a slow runner has started the server and client well before it.
    node.lock().unwrap().parent_time = Some(super::super::server_tests::now() - 1193);
    let server = Running::templates(node, Arc::new(TestDirectory::new()));
    let mut client = Client::setup(&server);
    client.constraints(122);
    let (first, parent) = client.future_template();
    assert_eq!(parent.bits, 0x207f_ffff);
    let (next, limit) = client.future_template_within(Duration::from_secs(15));
    assert!(next.id > first.id);
    assert_eq!(limit.previous, parent.previous);
    assert_eq!(limit.bits, super::super::template::MIN_DIFFICULTY_BITS);
    assert_eq!(client.request(first.id), Err("stale-template-id".into()));
    assert!(client.request(next.id).is_ok());
}

// What: an SRI-shaped solution (version 2 coinbase with BIP141's marker,
// flag and one 32-byte zero item) is stripped, saved in the relay journal,
// submitted once and finished there: the node gets a block whose coinbase
// has no witness and whose merkle root checks, and this server's own block
// journal never holds it.
// Look here if: convert::assemble, the relay journal or the node worker's
// relay changes.
#[test]
fn an_sri_shaped_solution_with_a_bip141_witness_is_stripped_and_relayed() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut client = Client::setup(&server);
    client.constraints(122);
    let (template, parent) = client.future_template();
    let solved = solve(&template, &parent, 1, true, None);
    assert_eq!(solved.sent.len(), solved.plain.len() + 36);
    client.submit(&solved);
    server.wait(|stats| counts(stats).relay_accepted == 1);
    let node = server.node.lock().unwrap();
    assert_eq!(node.submissions, 1);
    let block: Block = consensus::deserialize(&hex::decode(&node.submitted[0]).unwrap()).unwrap();
    assert!(block.check_merkle_root());
    assert_eq!(consensus::serialize(&block.txdata[0]), solved.plain);
    assert!(block.txdata[0].input[0].witness.is_empty());
    drop(node);
    let stats = counts(&server.stats.lock().unwrap());
    assert_eq!(
        (
            stats.solutions,
            stats.invalid,
            stats.refused_locally,
            stats.unsaved
        ),
        (1, 0, 0, 0)
    );
    let saved = relay_journal(&server);
    assert_eq!(saved["accepted"], 1);
    assert_eq!(saved["pending"], json!([]));
    assert_eq!(saved["completed"].as_array().unwrap().len(), 1);
    let own: Value =
        serde_json::from_slice(&std::fs::read(server.state_directory.journal()).unwrap()).unwrap();
    assert_eq!(
        (own["accepted"].clone(), own["pending"].clone()),
        (json!(0), json!([]))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(server.relay_path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

// What: two solutions that fail Pickaxe's own check (a coinbase that does
// not begin with the height push sent) within 10 s give one submitblock;
// both are counted, neither is saved.
// Look here if: the bounded unchecked relay changes.
#[test]
fn a_solution_failing_pickaxes_own_check_reaches_the_node_at_a_bounded_rate() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut client = Client::setup(&server);
    client.constraints(122);
    let (template, parent) = client.future_template();
    for extranonce in [1, 2] {
        client.submit(&solve(
            &template,
            &parent,
            extranonce,
            false,
            Some(&[3, 1, 2, 3]),
        ));
    }
    server.wait(|stats| counts(stats).refused_locally == 2 && counts(stats).once_sent == 1);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(server.node.lock().unwrap().submissions, 1);
    let stats = counts(&server.stats.lock().unwrap());
    assert_eq!(
        (stats.once_sent, stats.relay_pending, stats.relay_accepted),
        (1, 0, 0)
    );
    assert_eq!(relay_journal(&server)["completed"], json!([]));
}

// What: a template's transactions come in block order for a current
// template; an unknown id is template-id-not-found, and a template whose
// parent was replaced is stale-template-id.
// Look here if: RequestTransactionData handling changes.
#[test]
fn transaction_data_is_sent_for_current_templates_and_refused_for_stale_or_unknown_ones() {
    let node = pool_node();
    let mut txs: Vec<Value> = (1..=3).map(transaction).collect();
    txs.sort_by_key(|tx| tx["txid"].as_str().unwrap().to_owned());
    node.lock().unwrap().transactions = txs.clone();
    let server = Running::templates(node, Arc::new(TestDirectory::new()));
    let mut client = Client::setup(&server);
    client.constraints(122);
    let (template, parent) = client.future_template();
    assert_eq!(template.path.len(), 2);
    let expected: Vec<Vec<u8>> = txs
        .iter()
        .map(|tx| hex::decode(tx["data"].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(client.request(template.id), Ok(expected.clone()));
    assert_eq!(
        client.request(template.id + 1_000),
        Err("template-id-not-found".into())
    );
    client.submit(&solve(&template, &parent, 1, true, None));
    let (next, _) = client.future_template();
    assert_eq!(client.request(template.id), Err("stale-template-id".into()));
    assert_eq!(client.request(next.id), Ok(expected));
}

// What: a template the client's reserve does not fit is withheld and
// counted, and the template follows once smaller constraints arrive.
// Look here if: the size budget in Active::offer changes.
#[test]
fn a_template_the_reserve_does_not_fit_is_withheld_until_it_fits() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut client = Client::setup(&server);
    client.constraints(u32::MAX);
    assert!(client.quiet(Duration::from_millis(600)));
    server.wait(|stats| counts(stats).withheld == 1 && counts(stats).sent == 0);
    client.constraints(122);
    client.future_template();
}

// What: a relayed block whose submission reply is lost stays pending in the
// relay journal across a restart; a server started without the template
// listener still opens that journal and finishes the block.
// Look here if: the relay journal's opening or the relay retries change.
#[test]
fn a_relayed_block_survives_lost_replies_and_a_restart_without_the_template_listener() {
    let node = pool_node();
    node.lock().unwrap().lose_replies = true;
    let directory = Arc::new(TestDirectory::new());
    let server = Running::templates(node.clone(), directory.clone());
    let mut client = Client::setup(&server);
    client.constraints(122);
    let (template, parent) = client.future_template();
    client.submit(&solve(&template, &parent, 1, false, None));
    server.wait(|stats| counts(stats).relay_pending == 1);
    let deadline = Instant::now() + Duration::from_secs(5);
    while node.lock().unwrap().submissions == 0 {
        assert!(Instant::now() < deadline, "the node never got the block");
        thread::sleep(Duration::from_millis(10));
    }
    drop(client);
    drop(server);
    assert_eq!(
        serde_json::from_slice::<Value>(
            &std::fs::read(directory.0.join("relay-blocks.json")).unwrap()
        )
        .unwrap()["pending"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    node.lock().unwrap().lose_replies = false;
    let server = Running::relay_only(node.clone(), directory);
    assert!(server.templates.is_none());
    server.wait(|stats| counts(stats).relay_accepted == 1 && counts(stats).relay_pending == 0);
    assert_eq!(
        node.lock().unwrap().submissions,
        1,
        "the retry found it known"
    );
}

// What: at most 8 template clients at once: a ninth is dropped before its
// handshake, and a place frees when a client leaves.
// Look here if: MAX_TP_CLIENTS or the template accept loop changes.
#[test]
fn template_clients_are_capped_at_eight() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let clients: Vec<Client> = (0..8).map(|_| Client::setup(&server)).collect();
    server.wait(|stats| counts(stats).clients == 8);
    assert!(Session::initiate_with(
        TcpStream::connect(server.templates.unwrap()).unwrap(),
        server.authority,
        Limits::TDP_CLIENT,
    )
    .is_err());
    drop(clients);
    server.wait(|stats| counts(stats).clients == 0);
    // The accept loop frees their places on its next turn.
    thread::sleep(Duration::from_millis(200));
    Client::setup(&server);
}

// What: before 0x4C54 is granted, a client frame over 64 KiB (more than
// the largest core solution) closes the session.
// Look here if: Limits::TDP_SERVER changes.
#[test]
fn client_frames_over_64_kib_close_the_session_before_the_grant() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut client = Client::connect(&server, Limits::DEVICE);
    client.send_setup(Protocol::TemplateDistributionProtocol, 2, 2, 0);
    client.receive();
    let big = vec![0u8; 70_000];
    let payload: binary_sv2::B016M = big.as_slice().try_into().unwrap();
    client.send(payload, MESSAGE_TYPE_SUBMIT_SOLUTION);
    assert!(client.closed_within(Duration::from_secs(5)));
}

// What: NEG-03. A RequestExtensions right after setup without 0x4C54
// (request 7 for 0x0002 and 0x5052) is answered with RequestExtensions.Error:
// extension type 0x0001 without the channel bit, the same request id, both
// requested extensions unsupported and 0x4C54 required. No template follows
// and the session closes; a constraints message first, with no
// RequestExtensions, gets the same error under request id 0.
// Why: CHIP "Serving Bitcoin Cash" rule 1.
// Look here if: tdp::server::extension or the setup steps change.
#[test]
fn a_client_without_0x4c54_is_refused_with_it_required_and_closed() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut client = Client::setup_only(&server);
    client.send_extension(
        EXTENSION_TYPE_EXTENSIONS_NEGOTIATION,
        MESSAGE_TYPE_REQUEST_EXTENSIONS,
        false,
        &[7, 0, 2, 0, 2, 0, 0x52, 0x50],
    );
    let mut reply = client.receive();
    assert_eq!(
        (reply.header().ext_type(), reply.header().msg_type()),
        (
            EXTENSION_TYPE_EXTENSIONS_NEGOTIATION,
            MESSAGE_TYPE_REQUEST_EXTENSIONS_ERROR
        )
    );
    // request_id | unsupported_extensions: 2 x U16 | required_extensions:
    // 1 x U16.
    assert_eq!(
        reply.payload().to_vec(),
        [7, 0, 2, 0, 2, 0, 0x52, 0x50, 1, 0, 0x54, 0x4c]
    );
    client.constraints(122);
    assert!(client.closed_within(Duration::from_secs(3)));
    let mut first = Client::setup_only(&server);
    first.constraints(122);
    let mut reply = first.receive();
    assert_eq!(
        (reply.header().ext_type(), reply.header().msg_type()),
        (
            EXTENSION_TYPE_EXTENSIONS_NEGOTIATION,
            MESSAGE_TYPE_REQUEST_EXTENSIONS_ERROR
        )
    );
    assert_eq!(reply.payload().to_vec(), [0, 0, 0, 0, 1, 0, 0x54, 0x4c]);
    assert!(first.closed_within(Duration::from_secs(3)));
    server.wait(|stats| counts(stats).sent == 0);
}

// What: RequestExtensions for 0x0002, 0x4C54 and 0x5052 (request 2) is
// answered with RequestExtensions.Success listing only 0x4C54. Each
// template's NewTemplate and SetNewPrevHash are then followed by its
// TemplateLimits (the template's 64,000,000-byte size limit, 1,000,000-byte
// transactions and coinbase, 65-byte smallest transaction) and, unasked,
// by its transactions (three fit the core Success alone), which rebuild its
// merkle path; RequestTransactionData is still answered; a 0x4C54 message
// only a provider sends then closes the session.
// Look here if: tdp::server::extension or the session's pushes change.
#[test]
fn large_templates_are_granted_and_each_template_is_pushed_after_its_limits() {
    let node = pool_node();
    let (txs, bytes) = sorted(1..=3);
    node.lock().unwrap().transactions = txs;
    let server = Running::templates(node, Arc::new(TestDirectory::new()));
    let mut client = Client::setup_only(&server);
    let mut reply = client.negotiate(2, &[0x0002, LARGE_TEMPLATES, PAYOUT_OUTPUTS]);
    assert_eq!(
        (reply.header().ext_type(), reply.header().msg_type()),
        (
            EXTENSION_TYPE_EXTENSIONS_NEGOTIATION,
            MESSAGE_TYPE_REQUEST_EXTENSIONS_SUCCESS
        )
    );
    // request_id | supported_extensions: 1 x U16.
    assert_eq!(reply.payload().to_vec(), [2, 0, 1, 0, 0x54, 0x4c]);
    client.constraints(122);
    let (template, _) = client.future_template();
    assert_eq!(
        template.limits,
        TemplateLimits {
            template_id: template.id,
            block_size_limit: 64_000_000,
            max_tx_size: 1_000_000,
            max_coinbase_size: 1_000_000,
            min_tx_size: 65,
        }
    );
    assert_eq!(template.frames.len(), 1, "one Success");
    assert_eq!(template.transactions, bytes);
    assert!(client.quiet(Duration::from_millis(300)));
    assert_eq!(client.request(template.id), Ok(bytes));
    client.send_extension(
        LARGE_TEMPLATES,
        REQUEST_TRANSACTION_DATA_KEPT,
        false,
        &[0; 19],
    );
    assert!(client.closed_within(Duration::from_secs(3)));
}

// What: after a block the next template (7 to 12, where the first had 1 to
// 10) is pushed as a delta against the first: Kept naming it, bit i set
// exactly when the first's i-th transaction stays, then only 11 and 12 in
// the core Success; the client's rebuilt list is the node's and checks
// against the merkle path. A RequestTransactionData after it gets the whole
// list.
// Look here if: the session's pushes or its base change.
#[test]
fn a_negotiating_client_gets_a_delta_after_a_new_parent() {
    let node = pool_node();
    let (first_txs, first) = sorted(1..=10);
    let (second_txs, second) = sorted(7..=12);
    {
        let mut node = node.lock().unwrap();
        node.transactions = first_txs.clone();
        // The block on the first template stays known once the node moves.
        node.spendable = first_txs;
    }
    let server = Running::templates(node.clone(), Arc::new(TestDirectory::new()));
    let mut client = Client::setup(&server);
    client.constraints(122);
    let (template, parent) = client.future_template();
    assert_eq!(template.transactions, first);
    node.lock().unwrap().transactions = second_txs;
    client.submit(&solve(&template, &parent, 1, false, None));
    let (next, _) = client.future_template();
    assert_eq!(next.frames.len(), 2, "Kept, then the Success");
    let kept = RequestTransactionDataKept::decode(&next.frames[0].2).unwrap();
    assert_eq!(
        (kept.template_id, kept.base_template_id, kept.kept.len()),
        (next.id, template.id, 2)
    );
    for (index, tx) in first.iter().enumerate() {
        let bit = kept.kept[index / 8] >> (index % 8) & 1 == 1;
        assert_eq!(bit, second.contains(tx), "{index}");
    }
    let mut success = next.frames[1].2.clone();
    let data: RequestTransactionDataSuccess = binary_sv2::from_bytes(&mut success).unwrap();
    assert_eq!(data.transaction_list.iter().count(), 2);
    assert_eq!(next.transactions, second);
    assert_eq!(client.request(next.id), Ok(second));
}

// What: a RequestExtensions after the constraints closes the session, as
// Knuth's provider closes it (template_provider.cpp:392).
// Look here if: tdp::server::extension changes.
#[test]
fn request_extensions_after_the_constraints_closes_the_session() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut client = Client::setup(&server);
    client.constraints(122);
    client.future_template();
    client
        .sender
        .send(
            RequestExtensions {
                request_id: 1,
                requested: vec![LARGE_TEMPLATES],
            }
            .frame()
            .unwrap(),
        )
        .unwrap();
    assert!(client.closed_within(Duration::from_secs(3)));
}

// What: frames of extensions this provider does not know (0x4001), with
// and without the channel bit, before the negotiation and after the
// constraints, get no reply and leave the session serving; a client's
// RequestExtensions.Success is one of them.
// Look here if: tdp::server::extension changes.
#[test]
fn frames_of_unknown_extensions_are_ignored() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut client = Client::setup_only(&server);
    client.send_extension(0x4001, 0x00, false, &[1, 2, 3]);
    client.send_extension(0x4001, 0x01, true, &[0; 8]);
    client.send_extension(
        EXTENSION_TYPE_EXTENSIONS_NEGOTIATION,
        MESSAGE_TYPE_REQUEST_EXTENSIONS_SUCCESS,
        false,
        &[7, 0, 0, 0],
    );
    let mut reply = client.negotiate(1, &[LARGE_TEMPLATES]);
    assert_eq!(
        reply.header().msg_type(),
        MESSAGE_TYPE_REQUEST_EXTENSIONS_SUCCESS
    );
    assert_eq!(reply.payload().to_vec(), [1, 0, 1, 0, 0x54, 0x4c]);
    client.constraints(122);
    let (template, _) = client.future_template();
    client.send_extension(0x4001, 0x02, false, &[]);
    assert!(client.request(template.id).is_ok());
}

// What: NEG-05. A frame of 0x4C54 before it is granted, and frames of
// 0x5052 and 0x4D4D (with and without the channel bit), which this provider
// never grants, close the session; so does a 0x4C54 message of Job
// Declaration after the grant.
// Why: CHIP "Handshake Rules" rule 5.
// Look here if: tdp::server::extension or extensions::ungranted changes.
#[test]
fn frames_of_ungranted_bitcoin_cash_extensions_close_the_session() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut early = Client::setup_only(&server);
    early.send_extension(
        LARGE_TEMPLATES,
        SUBMIT_SOLUTION_COINBASE_TX,
        false,
        &[0; 12],
    );
    assert!(early.closed_within(Duration::from_secs(3)));
    for (extension, channel) in [
        (PAYOUT_OUTPUTS, false),
        (MERGE_DISCLOSURE, false),
        (MERGE_DISCLOSURE, true),
        (LARGE_TEMPLATES, false),
    ] {
        let mut client = Client::setup(&server);
        client.constraints(122);
        client.future_template();
        // 0x4C54 0x02 is ProvideMissingTransactions.Positions, a Job
        // Declaration message.
        client.send_extension(extension, 0x02, channel, &[0; 6]);
        assert!(
            client.closed_within(Duration::from_secs(3)),
            "{extension:#x} {channel}"
        );
    }
}

// What: a RequestExtensions whose list is shorter than its count closes the
// session, as other malformed messages do, before the constraints and
// after. Before them the window is 1 s, well inside the 3 s setup deadline.
// Look here if: tdp::server::extension changes.
#[test]
fn a_malformed_request_extensions_closes_the_session() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    // Request 7 announces two extensions and carries one.
    let malformed: &[u8] = &[7, 0, 2, 0, 0x54, 0x4c];
    let mut first = Client::setup_only(&server);
    first.send_extension(
        EXTENSION_TYPE_EXTENSIONS_NEGOTIATION,
        MESSAGE_TYPE_REQUEST_EXTENSIONS,
        false,
        malformed,
    );
    assert!(first.closed_within(Duration::from_secs(1)));
    let mut later = Client::setup(&server);
    later.constraints(122);
    later.future_template();
    later.send_extension(
        EXTENSION_TYPE_EXTENSIONS_NEGOTIATION,
        MESSAGE_TYPE_REQUEST_EXTENSIONS,
        false,
        malformed,
    );
    assert!(later.closed_within(Duration::from_secs(3)));
}

// What: Template Distribution has no channel messages, so its
// CoinbaseOutputConstraints with the channel bit closes the session, as a
// first constraints and as a change. Taken as constraints, either would
// bring a template instead.
// Look here if: tdp::server::extension changes.
#[test]
fn a_template_distribution_frame_with_the_channel_bit_closes_the_session() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut first = Client::setup(&server);
    first.channel_constraints(122);
    assert!(first.closed_within(Duration::from_secs(1)));
    let mut later = Client::setup(&server);
    later.constraints(122);
    later.future_template();
    later.channel_constraints(221);
    assert!(later.closed_within(Duration::from_secs(3)));
}

// What: Pickaxe's own template client against this server, over Noise: it
// asks for 0x4C54, is granted it, takes the TemplateLimits as its
// template's bounds and builds its template from the push, which rebuilds
// the node's transactions and their merkle path.
// Look here if: either end's negotiation, TemplateLimits or pushes change.
#[test]
fn pickaxes_template_client_takes_its_templates_pushed() {
    use super::super::provider::TemplateSource;
    let node = pool_node();
    let (txs, bytes) = sorted(1..=3);
    node.lock().unwrap().transactions = txs;
    let server = Running::templates(node, Arc::new(TestDirectory::new()));
    let mut source = super::client::TdpSource::new(
        super::client::TdpAddress {
            address: server.templates.unwrap().to_string(),
            authority: Some(server.authority),
        },
        122,
        Box::new(|_, _| Ok(None)),
    );
    let (_, template) = source.refresh().unwrap();
    let got: Vec<Vec<u8>> = template
        .transactions()
        .iter()
        .map(|tx| tx.to_vec())
        .collect();
    assert_eq!(got, bytes);
    assert_eq!(
        template.bounds,
        Bounds {
            max_tx_size: 1_000_000,
            max_coinbase_size: 1_000_000,
            min_tx_size: 65,
            block_size_limit: Some(64_000_000),
        }
    );
}

// What: a template of 20,000 transactions (1.2 MB, over one 1 MiB page) is
// pushed as a RequestTransactionData.Transactions page and the core
// Success, and a RequestTransactionData for it is answered the same way,
// in pages; both give the node's list, and the push checks against the
// template's merkle path.
// Look here if: the session's pushes or its answers in pages change.
#[test]
fn a_template_over_one_page_is_pushed_and_answered_in_pages() {
    let node = pool_node();
    let (txs, bytes) = sorted(1..=20_000);
    node.lock().unwrap().transactions = txs;
    let server = Running::templates(node, Arc::new(TestDirectory::new()));
    let mut client = Client::setup(&server);
    client.constraints(122);
    let (template, _) = client.future_template_within(Duration::from_secs(15));
    let kinds: Vec<(u16, u8)> = template
        .frames
        .iter()
        .map(|frame| (frame.0, frame.1))
        .collect();
    assert_eq!(
        kinds,
        [
            (LARGE_TEMPLATES, REQUEST_TRANSACTION_DATA_TRANSACTIONS),
            (0, MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS)
        ]
    );
    assert_eq!(template.transactions, bytes);
    client.send(
        RequestTransactionData {
            template_id: template.id,
        },
        MESSAGE_TYPE_REQUEST_TRANSACTION_DATA,
    );
    let mut answer = Vec::new();
    let mut pages = 0;
    loop {
        let mut frame = client.receive();
        let header = frame.header();
        match (header.ext_type(), header.msg_type()) {
            (LARGE_TEMPLATES, REQUEST_TRANSACTION_DATA_TRANSACTIONS) => {
                let page = RequestTransactionDataTransactions::decode(frame.payload()).unwrap();
                assert_eq!(page.template_id, template.id);
                answer.extend(page.transactions);
                pages += 1;
            }
            (0, MESSAGE_TYPE_REQUEST_TRANSACTION_DATA_SUCCESS) => {
                let data: RequestTransactionDataSuccess =
                    binary_sv2::from_bytes(frame.payload()).unwrap();
                assert_eq!(data.template_id, template.id);
                answer.extend(data.transaction_list.iter().map(|tx| tx.as_ref().to_vec()));
                break;
            }
            other => panic!("unexpected frame {other:#x?}"),
        }
    }
    assert_eq!(pages, 1);
    assert_eq!(answer, bytes);
}

/// A solution for `template` on `parent` whose coinbase is `size` bytes.
fn solve_padded(template: &Template, parent: &Parent, size: usize) -> Solved {
    let coinbase = padded_coinbase(&template.prefix, &[7; 16], template.value, size);
    let mut solved = solve(template, parent, 7, false, None);
    let root = fold(double_sha256(&coinbase), &template.path);
    let mut bytes = solved.version.to_le_bytes().to_vec();
    bytes.extend(parent.previous);
    bytes.extend(root);
    bytes.extend(parent.time.to_le_bytes());
    bytes.extend(parent.bits.to_le_bytes());
    bytes.extend(0u32.to_le_bytes());
    let mut header: Header = consensus::deserialize(&bytes).unwrap();
    solved.nonce = (0..10_000)
        .find(|nonce| {
            header.nonce = *nonce;
            header.validate_pow(header.target()).is_ok()
        })
        .expect("the test target yields a CPU solution");
    solved.sent = coinbase.clone();
    solved.plain = coinbase;
    solved
}

// What: CB-03 and CB-08. A winning coinbase of exactly the template's
// max_coinbase_size (1,000,000 bytes) goes as one 0x08 chunk of every byte
// (a frame past the 64 KiB a core solution needs) and a SubmitSolution
// with an empty coinbase field; the provider rebuilds it byte for byte and
// the node gets the block.
// Why: CHIP "Chunking Rules" rules 2 and 6, "0x08 SubmitSolution.CoinbaseTx".
// Look here if: Active::handle's chunk path or Sequences changes.
#[test]
fn a_coinbase_of_max_coinbase_size_in_chunks_is_rebuilt_and_relayed() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut client = Client::setup(&server);
    client.constraints(122);
    let (template, parent) = client.future_template();
    let solved = solve_padded(&template, &parent, 1_000_000);
    let (chunks, tail) = chunks::split(&solved.sent, SubmitSolutionCoinbaseTx::HEAD);
    assert_eq!(
        (chunks.len(), chunks[0].len(), tail.len()),
        (1, 1_000_000, 0)
    );
    client.submit_chunked(&solved);
    server.wait(|stats| counts(stats).relay_accepted == 1);
    let node = server.node.lock().unwrap();
    let block: Block = consensus::deserialize(&hex::decode(&node.submitted[0]).unwrap()).unwrap();
    assert!(block.check_merkle_root());
    assert_eq!(consensus::serialize(&block.txdata[0]), solved.plain);
}

// What: CB-03 and CB-08 at one byte over: a 1,000,001-byte coinbase closes
// the session, whether its chunk alone passes max_coinbase_size or the
// SubmitSolution's tail takes it over; nothing reaches the node.
// Why: CHIP "Chunking Rules" rule 6.
// Look here if: Sequences::chunk or Sequences::end changes.
#[test]
fn a_coinbase_one_byte_over_max_coinbase_size_closes_the_session() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let mut client = Client::setup(&server);
    client.constraints(122);
    let (template, parent) = client.future_template();
    let solved = solve_padded(&template, &parent, 1_000_001);
    client.submit_chunked(&solved);
    assert!(client.closed_within(Duration::from_secs(3)));
    let mut split = Client::setup(&server);
    split.constraints(122);
    split.future_template();
    split.send_chunk(template.id, &solved.sent[..1_000_000]);
    split.submit(&Solved {
        sent: solved.sent[1_000_000..].to_vec(),
        plain: Vec::new(),
        ..solved
    });
    assert!(split.closed_within(Duration::from_secs(3)));
    assert_eq!(server.node.lock().unwrap().submissions, 0);
}

// What: CB-10 and the other 0x08 receive bounds, each on its own session:
// 17 one-byte chunks (the cap at max_coinbase_size 1,000,000) keep it open
// and an 18th closes it; an empty chunk closes it; a chunk for a template
// whose SubmitSolution already arrived closes it; four template ids open
// at once keep it open and a fifth closes it. A session kept open still
// answers RequestTransactionData.
// Why: CHIP "Chunking Rules" rules 1, 5, 7 and 8 (0x08: 4 open template
// ids).
// Look here if: Sequences or OPEN_COINBASES changes.
#[test]
fn coinbase_chunks_past_the_receive_bounds_close_the_session() {
    let server = Running::templates(pool_node(), Arc::new(TestDirectory::new()));
    let open = || {
        let mut client = Client::setup(&server);
        client.constraints(122);
        let (template, _) = client.future_template();
        (client, template.id)
    };
    assert_eq!(chunks::chunk_cap(1_000_000), 17);
    let (mut client, id) = open();
    for _ in 0..17 {
        client.send_chunk(id, &[1]);
    }
    assert!(client.request(id).is_ok());
    client.send_chunk(id, &[1]);
    assert!(client.closed_within(Duration::from_secs(3)));

    let (mut client, id) = open();
    client.send_chunk(id, &[]);
    assert!(client.closed_within(Duration::from_secs(3)));

    let (mut client, id) = open();
    client.submit(&Solved {
        id,
        sent: vec![1],
        plain: Vec::new(),
        version: 0,
        time: 0,
        nonce: 0,
    });
    assert!(client.request(id).is_ok());
    client.send_chunk(id, &[1]);
    assert!(client.closed_within(Duration::from_secs(3)));

    let (mut client, id) = open();
    for other in 1..=4 {
        client.send_chunk(id + other, &[1]);
    }
    assert!(client.request(id).is_ok());
    client.send_chunk(id + 5, &[1]);
    assert!(client.closed_within(Duration::from_secs(3)));
}
