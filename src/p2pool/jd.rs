//! P2Pool-specific coinbase preparation stays in the P2Pool process. The
//! miner's own BCH template and transaction list never leave this adapter
//! until it sends the standard Full-Template Job Declaration, if selected.
use crate::stratum_v2::coinbase_limit::Devices;
use crate::stratum_v2::extensions::str0_255;
use crate::stratum_v2::jd::declared::CoinbaseShape;
use crate::stratum_v2::merge::commitment::AuxCommitment;
use serde::Deserialize;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Debug)]
pub struct Plan {
    pub api: String,
    pub payout: String,
    pub share_owner: String,
    /// The operator's name (`--pool-tag`) as given, from which P2Pool writes
    /// the coinbase tag; empty when none.
    pub operator_name: String,
    pub tokens: Mutex<VecDeque<Token>>,
    pub consumed: AtomicUsize,
    /// The Stratum V1 devices that mine the jobs.
    pub devices: Devices,
}

/// A job token in hand.
#[derive(Debug)]
pub struct Token {
    pub came: Instant,
    /// The coinbase length it was asked for with, if any.
    pub length: Option<u32>,
    pub bytes: Vec<u8>,
}

impl PartialEq for Plan {
    fn eq(&self, other: &Self) -> bool {
        (
            self.api.as_str(),
            self.payout.as_str(),
            self.share_owner.as_str(),
        ) == (
            other.api.as_str(),
            other.payout.as_str(),
            other.share_owner.as_str(),
        )
    }
}
impl Eq for Plan {}

#[derive(Debug, Clone)]
pub struct Prepared {
    pub token: Vec<u8>,
    /// The coinbase length the token was asked for with, if any.
    pub length: Option<u32>,
    pub coinbase: CoinbaseShape,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    version: u8,
    token_hash: String,
    anchor: String,
    height: u32,
    coinbase_value: u64,
    /// The scriptSig before the extranonce: the head sent, then the push of
    /// the coinbase tag P2Pool wrote.
    script_prefix: String,
    coinbase_prefix: String,
    coinbase_suffix: String,
    extranonce_size: u8,
}

/// The whole of one preparation request: the name lookup, the
/// connection, TLS, the request and every read of the reply (see
/// `http::post_json`).
pub const PREPARE_DEADLINE: Duration = Duration::from_secs(2);

// Only a new token is sent
// What: a token that came more than a second ago is dropped, a new one is
// asked for, and the preparation waits up to a second for it.
// Why: P2Pool binds a token to the share its chain stood on when it gave it,
// and refuses it (HTTP 503) once the next share is in, about every ten
// seconds. Two tokens are kept ahead, so between retries five seconds apart
// each one sent was ten seconds old, and devices had no work for up to 25 s
// after a block. A token asked for before a device with a shorter coinbase
// length came is dropped the same way: its job would be too long for it.
// Look here if: preparations fail with "anchors differ", or wait for a token.
/// How old a token may be when it is sent.
const TOKEN_FRESH: Duration = Duration::from_secs(1);
/// Why a preparation ended when no new token came in time. The offer goes out
/// again at once then, see `failed_preparation` in the server.
pub const NO_TOKEN: &str = "waiting for a P2Pool job token";
/// How long a preparation waits for a new token.
const TOKEN_WAIT: Duration = Duration::from_secs(1);

/// Whether a token that came at `came` may still be sent at `now`.
fn is_fresh(came: Instant, now: Instant) -> bool {
    now.saturating_duration_since(came) <= TOKEN_FRESH
}

/// P2Pool's reason for a refusal: its first 120 printable ASCII characters.
fn refusal_reason(body: &[u8]) -> String {
    body.iter()
        .filter(|byte| (0x20..0x7f).contains(*byte))
        .take(120)
        .map(|byte| char::from(*byte))
        .collect()
}

impl Plan {
    /// The next token to send; every token taken or dropped is counted in
    /// `consumed`, so the session asks for as many new ones.
    fn take_token(&self) -> Result<Token, String> {
        let start = Instant::now();
        loop {
            {
                let mut tokens = self
                    .tokens
                    .lock()
                    .map_err(|_| "P2Pool token queue unavailable")?;
                while let Some(token) = tokens.pop_front() {
                    // Replenish even if the HTTP helper fails. Otherwise two
                    // preparation failures would permanently empty the queue.
                    self.consumed.fetch_add(1, Ordering::Relaxed);
                    if is_fresh(token.came, Instant::now()) && self.devices.read(token.length) {
                        return Ok(token);
                    }
                }
            }
            if start.elapsed() >= TOKEN_WAIT {
                return Err(NO_TOKEN.into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Uses an already allocated token. Returned bytes are checked before any
    /// device can hash them; the SV2 pool independently checks PPLNS membership.
    /// `head` is the scriptSig before the coinbase tag (the height push and
    /// the node's flags) and `node_subversion` the BIP 14 subversion of the
    /// node that built the template (empty when unknown): P2Pool writes the
    /// tag from them and this plan's operator name, and the coinbase carries
    /// the scriptSig it answers.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &self,
        height: u32,
        bits: u32,
        previous_hash: &[u8; 32],
        value: u64,
        head: &[u8],
        node_subversion: &str,
        auxiliary: Option<AuxCommitment>,
    ) -> Result<Prepared, String> {
        let token = self.take_token()?;
        // The merge-mining commitment as P2Pool's MergeMiningCommitment
        // reads it: the root as hashed, the tree height and the salt.
        let aux = auxiliary.unwrap_or(AuxCommitment::EMPTY);
        // The names as 0x5052 carries them (STR0_255).
        let body = serde_json::to_vec(&serde_json::json!({
            "version":2,"token":hex::encode(&token.bytes),"payout":self.payout,
            "share_owner":self.share_owner,"height":height,"nbits":bits,"coinbase_value":value,
            "previous_hash":hex::encode(previous_hash.iter().rev().copied().collect::<Vec<_>>()),
            "script_head":hex::encode(head),"operator_name":str0_255(&self.operator_name),
            "node_subversion":str0_255(node_subversion),
            "auxiliary":{"root":aux.root,"height":aux.height,"salt":aux.salt},
        }))
        .map_err(|_| "cannot encode P2Pool preparation")?;
        let response = super::http::post_json(&self.api, &body, 160_000, PREPARE_DEADLINE)?;
        let reason = refusal_reason(&response.body);
        let response = response.ok("P2Pool preparation").map_err(|error| {
            if reason.is_empty() {
                error
            } else {
                format!("{error}: {reason}")
            }
        })?;
        let reply: Reply =
            serde_json::from_slice(&response).map_err(|_| "invalid P2Pool preparation response")?;
        let prepared = validate(reply, &token.bytes, height, value, head, &aux)?;
        Ok(Prepared {
            length: token.length,
            ..prepared
        })
    }
}

fn validate(
    reply: Reply,
    token: &[u8],
    height: u32,
    value: u64,
    head: &[u8],
    aux: &AuxCommitment,
) -> Result<Prepared, String> {
    use sha2::{Digest, Sha256};
    // The answer is bound to the token by its hash alone. Its anchor share is
    // in the token too, but only P2Pool reads that: the layout is its own and
    // moves with its share chain.
    if reply.version != 2
        || reply.extranonce_size != 12
        || reply.height != height
        || reply.coinbase_value != value
        || reply.token_hash != hex::encode(Sha256::digest(token))
        || hex::decode_to_slice(&reply.anchor, &mut [0; 32]).is_err()
        || reply.script_prefix.len() > 510
        || reply.coinbase_prefix.len() > 131070
        || reply.coinbase_suffix.len() > 131070
    {
        return Err("P2Pool preparation does not match this token and template".into());
    }
    let script_prefix = hex::decode(reply.script_prefix).map_err(|_| "invalid P2Pool coinbase")?;
    let prefix = hex::decode(reply.coinbase_prefix).map_err(|_| "invalid P2Pool coinbase")?;
    let tail = hex::decode(reply.coinbase_suffix).map_err(|_| "invalid P2Pool coinbase")?;
    let coinbase =
        CoinbaseShape::parse(&prefix, &tail).map_err(|_| "invalid P2Pool coinbase shape")?;
    // The scriptSig before the extranonce is the head sent and the tag
    // P2Pool wrote after it, as its answer names it.
    if coinbase.prefix != prefix
        || coinbase.suffix != tail
        || coinbase.tx_version != 2
        || coinbase.sequence != 0xffff_fffe
        || coinbase.locktime != height.checked_sub(1).ok_or("invalid BCH height")?
        || coinbase.extranonce_len() != 12
        || coinbase.head != script_prefix
        || !script_prefix.starts_with(head)
        || coinbase
            .outputs
            .iter()
            .try_fold(0u64, |sum, (amount, _)| sum.checked_add(*amount))
            != Some(value)
    {
        return Err("P2Pool preparation changed template revenue or coinbase layout".into());
    }
    // Output 0 is the merge-mining commitment every BCH coinbase P2Pool
    // builds carries (common format v2, `merge::commitment`): the one asked.
    match coinbase.outputs.first() {
        Some((0, script)) if script.as_slice() == aux.script().as_slice() => {}
        _ => return Err("P2Pool preparation changed the aux commitment".into()),
    }
    // Whose coinbase this is
    // The reply names no payout or share owner, and the share commitment
    // (the 32-byte OP_RETURN) is a hash whose preimage stays with P2Pool,
    // while the PPLNS outputs pay whoever holds shares in the window, so
    // these bytes cannot show which session (personal or donation) they are
    // for. They are bound to this session's own token (`token_hash` above),
    // which the pool allocated to this session's identity; the pool's
    // acknowledgement of the declared job, which it validates for that
    // identity, is the guard against swapped coinbases. Devices mine a
    // P2Pool job only once its own session acknowledged it.
    Ok(Prepared {
        token: token.to_vec(),
        length: None,
        coinbase,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stratum_v2::jd::codec::serialize_outputs;
    use sha2::{Digest, Sha256};

    /// The scriptSig P2Pool answers for the head [1, 100]: the head, then
    /// the push of its coinbase tag (here "tag").
    const TAGGED: [u8; 6] = [1, 100, 3, b't', b'a', b'g'];

    fn fixture() -> (Reply, Vec<u8>, AuxCommitment) {
        let mut token = vec![0; 76];
        token[0] = 1;
        token[33..65].fill(0x37);
        let mut head = 2u32.to_le_bytes().to_vec();
        head.push(1);
        head.extend([0; 32]);
        head.extend(u32::MAX.to_le_bytes());
        head.push((TAGGED.len() + 12) as u8);
        head.extend(TAGGED);
        // P2Pool's layout: the merge-mining commitment as output 0, the
        // PPLNS outputs, then its other zero-value outputs.
        let mut tail = 0xffff_fffeu32.to_le_bytes().to_vec();
        tail.extend(serialize_outputs(&[
            (0, AuxCommitment::EMPTY.script().to_vec()),
            (10000, vec![0x51]),
            (0, vec![0x6a, 32]),
            (0, vec![0x6a]),
        ]));
        tail.extend(99u32.to_le_bytes());
        (
            Reply {
                version: 2,
                token_hash: hex::encode(Sha256::digest(&token)),
                anchor: hex::encode([0x37; 32]),
                height: 100,
                coinbase_value: 10000,
                script_prefix: hex::encode(TAGGED),
                coinbase_prefix: hex::encode(head),
                coinbase_suffix: hex::encode(tail),
                extranonce_size: 12,
            },
            token,
            AuxCommitment::EMPTY,
        )
    }

    #[test]
    fn prepared_coinbase_preserves_revenue_and_all_pplns_bytes() {
        let (reply, token, aux) = fixture();
        let raw_head = hex::decode(&reply.coinbase_prefix).unwrap();
        let raw_tail = hex::decode(&reply.coinbase_suffix).unwrap();
        let prepared = validate(reply, &token, 100, 10000, &[1, 100], &aux).unwrap();
        let raw = prepared.coinbase.coinbase(&[5; 12]).unwrap();
        assert_eq!(&raw[..raw_head.len()], raw_head);
        assert_eq!(&raw[raw.len() - raw_tail.len()..], raw_tail);
        assert_eq!(prepared.token, token);
        assert_eq!(prepared.coinbase.head, TAGGED);
        assert!(prepared.coinbase.coinbase(&[5; 16]).is_none());
    }

    // What: an answer for another token, tip, revenue or aux root is
    // refused, and so is one whose scriptSig is not the head sent followed
    // by P2Pool's tag: a script_prefix that does not start with the head, or
    // a coinbase whose scriptSig is not the script_prefix named. Version 1
    // (the whole prefix sent) is refused too.
    // Look here if: P2Pool's /jd_prepare answers are refused, or a job
    // carries a scriptSig the client did not send the head of.
    #[test]
    fn preparation_refuses_changed_token_tip_revenue_and_aux_root() {
        let (mut reply, token, aux) = fixture();
        reply.token_hash = hex::encode([0; 32]);
        assert!(validate(reply, &token, 100, 10000, &[1, 100], &aux).is_err());
        // The anchor names a share, 32 bytes.
        let (mut reply, token, aux) = fixture();
        reply.anchor = hex::encode([0x37; 31]);
        assert!(validate(reply, &token, 100, 10000, &[1, 100], &aux).is_err());
        let (reply, token, aux) = fixture();
        assert!(validate(reply, &token, 100, 10001, &[1, 100], &aux).is_err());
        let (reply, token, mut aux) = fixture();
        aux.root[0] = 1;
        assert!(validate(reply, &token, 100, 10000, &[1, 100], &aux).is_err());
        let (mut reply, token, aux) = fixture();
        reply.version = 1;
        assert!(validate(reply, &token, 100, 10000, &[1, 100], &aux).is_err());
        // The coinbase is the answered one, but not after the head sent.
        let (reply, token, aux) = fixture();
        assert!(validate(reply, &token, 100, 10000, &[1, 101], &aux)
            .unwrap_err()
            .contains("layout"));
        // The named prefix is not the coinbase's.
        let (mut reply, token, aux) = fixture();
        reply.script_prefix = hex::encode([1, 100]);
        assert!(validate(reply, &token, 100, 10000, &[1, 100], &aux)
            .unwrap_err()
            .contains("layout"));
    }

    #[test]
    fn failed_preparation_replenishes_the_token_without_reusing_it() {
        let port = super::super::http::tests::serve(vec![
            b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec(),
        ]);
        let plan = Plan {
            api: format!("http://127.0.0.1:{port}/jd_prepare"),
            payout: "test".into(),
            share_owner: "owner".into(),
            operator_name: String::new(),
            tokens: Mutex::new(VecDeque::from([token(Instant::now(), None, 1)])),
            consumed: AtomicUsize::new(0),
            devices: Devices::default(),
        };
        assert!(plan
            .prepare(100, 0x1d00ffff, &[2; 32], 10000, &[1, 100], "", None)
            .is_err());
        assert_eq!(plan.consumed.load(Ordering::Relaxed), 1);
        assert!(plan.tokens.lock().unwrap().is_empty());
        assert!(plan
            .prepare(100, 0x1d00ffff, &[2; 32], 10000, &[1, 100], "", None)
            .unwrap_err()
            .contains("waiting"));
        assert_eq!(plan.consumed.load(Ordering::Relaxed), 1);
    }

    // What: a token that waited too long is never sent; the preparation asks
    // for new ones and sends the one that comes.
    // Why: P2Pool refuses a token once its share chain moved on.
    // Look here if: TOKEN_FRESH or take_token changes.
    #[test]
    fn an_old_token_is_replaced_before_the_request() {
        let came = Instant::now() - TOKEN_FRESH - Duration::from_millis(500);
        replaced([token(came, None, 1), token(came, None, 2)], None);
    }

    // What: a token that names no length, or one the newest device cannot
    // read, is never sent, however new it is.
    // Why: the job from it would be too long for that device.
    // Look here if: an older ASIC behind Job Declaration finds no shares.
    #[test]
    fn a_token_for_a_longer_coinbase_is_replaced_before_the_request() {
        let now = Instant::now();
        replaced([token(now, None, 1), token(now, Some(751), 2)], Some(750));
    }

    #[test]
    fn a_token_for_a_coinbase_every_device_reads_is_sent() {
        for (length, shortest) in [(Some(750), Some(750)), (Some(500), Some(750)), (None, None)] {
            let plan = super::fake::plan("http://127.0.0.1:1/", "owner", 0);
            let _device = shortest.map(|bytes| plan.devices.connect(bytes));
            plan.tokens
                .lock()
                .unwrap()
                .push_back(token(Instant::now(), length, 7));
            assert_eq!(plan.take_token().unwrap().bytes, [7; 76], "{length:?}");
        }
    }

    fn token(came: Instant, length: Option<u32>, byte: u8) -> Token {
        Token {
            came,
            length,
            bytes: vec![byte; 76],
        }
    }

    /// Neither of `useless` is sent while a device that reads `shortest` is
    /// there, but the token that the session brings for them.
    fn replaced(useless: [Token; 2], shortest: Option<u32>) {
        use super::fake::{plan, serve, Answer};
        let (url, requests) = serve(vec![Answer::Valid]);
        let plan = plan(&url, "owner", 0);
        let _device = shortest.map(|bytes| plan.devices.connect(bytes));
        plan.tokens.lock().unwrap().extend(useless);
        std::thread::scope(|scope| {
            let preparing =
                scope.spawn(|| plan.prepare(100, 0x1d00ffff, &[2; 32], 10000, &[1, 100], "", None));
            // The session: one new token for each one gone.
            let start = Instant::now();
            while plan.consumed.load(Ordering::Relaxed) < 2 && start.elapsed() < TOKEN_WAIT {
                std::thread::sleep(Duration::from_millis(1));
            }
            plan.tokens
                .lock()
                .unwrap()
                .push_back(token(Instant::now(), shortest, 7));
            assert_eq!(preparing.join().unwrap().unwrap().token, vec![7; 76]);
        });
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1["token"], hex::encode([7; 76]));
        assert_eq!(plan.consumed.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn a_token_is_fresh_up_to_the_limit_and_not_past_it() {
        let came = Instant::now();
        assert!(is_fresh(came, came + TOKEN_FRESH));
        assert!(!is_fresh(
            came,
            came + TOKEN_FRESH + Duration::from_millis(1)
        ));
    }

    // Look here if: the dashboard shows a bare "HTTP 503" for a preparation.
    #[test]
    fn a_refusal_names_the_reason_the_pool_gave() {
        let port = super::super::http::tests::serve(vec![
            b"HTTP/1.1 503 Unavailable\r\nContent-Length: 12\r\n\r\ntips\x1b\ndiffer".to_vec(),
        ]);
        let plan = super::fake::plan(&format!("http://127.0.0.1:{port}/jd_prepare"), "owner", 1);
        assert_eq!(
            plan.prepare(100, 0x1d00ffff, &[2; 32], 10000, &[1, 100], "", None)
                .unwrap_err(),
            "P2Pool preparation: HTTP 503: tipsdiffer"
        );
    }

    #[test]
    fn a_long_refusal_is_cut() {
        assert_eq!(refusal_reason(&[b'a'; 121]).len(), 120);
        assert_eq!(refusal_reason(&[b'a'; 120]).len(), 120);
    }

    // What: a preparation sends schema version 2: the script head, the
    // operator's name as given and the node's subversion, and no prefix;
    // the coinbase then carries the scriptSig P2Pool answered (the head and
    // the tag it wrote), which is what the job declares.
    // Why: P2Pool writes the coinbase tag; a client that sent or kept its
    // own prefix would declare a job the pool refuses.
    // Look here if: P2Pool refuses /jd_prepare requests, or a declared job's
    // scriptSig lacks P2Pool's tag.
    #[test]
    fn a_preparation_sends_the_names_and_carries_the_tag_p2pool_wrote() {
        use super::fake::{plan, serve, Answer};
        let (url, requests) = serve(vec![Answer::Valid]);
        let mut plan = plan(&url, "owner", 1);
        plan.operator_name = " /MyPool/ ".into();
        let prepared = plan
            .prepare(
                100,
                0x1d00ffff,
                &[2; 32],
                10000,
                &[1, 100],
                "/Knuth:1.9.0/",
                None,
            )
            .unwrap();
        let body = requests.lock().unwrap()[0].1.clone();
        assert_eq!(body["version"], 2);
        assert_eq!(body["script_head"], "0164");
        assert_eq!(body["operator_name"], " /MyPool/ ");
        assert_eq!(body["node_subversion"], "/Knuth:1.9.0/");
        assert!(body.get("script_prefix").is_none());
        // P2Pool's MergeMiningCommitment: root, tree height and salt.
        assert_eq!(
            body["auxiliary"],
            serde_json::json!({"root": vec![0u8; 32], "height": 0, "salt": 0})
        );
        let mut tagged = vec![1, 100];
        tagged.extend(super::fake::tag_push(" /MyPool/ ", "/Knuth:1.9.0/"));
        assert_eq!(prepared.coinbase.head, tagged);
        assert_eq!(prepared.coinbase.prefix[41] as usize, tagged.len() + 12);
    }

    // What: a token goes through a preparation unread, whatever the layout
    // its first byte names: 5 today.
    // Why: only a P2Pool node reads its tokens. Pickaxe asked for layout 1,
    // and so mined nothing on P2Pool's preparation once the layout moved on.
    // Look here if: `Plan::prepare` or `validate` reads the token again.
    #[test]
    fn a_preparation_carries_a_token_of_any_layout() {
        use super::fake::{plan, serve, Answer};
        let (url, requests) = serve(vec![Answer::Valid]);
        let plan = plan(&url, "owner", 0);
        plan.tokens.lock().unwrap().push_back(Token {
            bytes: vec![5; 93],
            ..token(Instant::now(), None, 5)
        });
        let prepared = plan
            .prepare(100, 0x1d00ffff, &[2; 32], 10000, &[1, 100], "", None)
            .unwrap();
        assert_eq!(prepared.token, vec![5; 93]);
        assert_eq!(requests.lock().unwrap()[0].1["token"], hex::encode([5; 93]));
    }

    // What: the fake helper's answers prepare exactly, and one that never
    // answers fails the preparation at its 2 s deadline.
    // Look here if: PREPARE_DEADLINE or the fake helper changes.
    #[test]
    fn a_hung_helper_fails_the_preparation_at_its_deadline() {
        use super::fake::{plan, serve, Answer};
        let (url, requests) = serve(vec![Answer::Valid, Answer::Hang]);
        let plan = plan(&url, "owner", 2);
        let prepared = plan
            .prepare(100, 0x1d00ffff, &[2; 32], 10000, &[1, 100], "", None)
            .unwrap();
        assert!(prepared.coinbase.head.starts_with(&[1, 100]));
        let start = std::time::Instant::now();
        let error = plan
            .prepare(100, 0x1d00ffff, &[2; 32], 10000, &[1, 100], "", None)
            .unwrap_err();
        let took = start.elapsed();
        assert!(error.contains("failed"), "{error}");
        assert!(
            took >= PREPARE_DEADLINE - Duration::from_millis(100)
                && took < PREPARE_DEADLINE + Duration::from_secs(1),
            "{took:?}"
        );
        assert_eq!(requests.lock().unwrap().len(), 2);
    }
}

/// A /jd_prepare helper on 127.0.0.1 for tests.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use crate::stratum_v2::jd::codec::serialize_outputs;
    use sha2::{Digest, Sha256};
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::Arc,
        time::Instant,
    };

    /// What the helper does with a request.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Answer {
        /// A preparation that passes `validate` for the request's template.
        Valid,
        /// HTTP 503.
        Refuse,
        /// Reads the request and keeps the connection without answering
        /// for 5 s.
        Hang,
    }

    /// When each request came, and its JSON body.
    pub(crate) type Requests = Arc<Mutex<Vec<(Instant, serde_json::Value)>>>;

    /// Serves `answers` to requests in turn, the last one for all later
    /// requests, each connection on its own thread; the helper's URL and
    /// the requests it got.
    pub(crate) fn serve(answers: Vec<Answer>) -> (String, Requests) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Requests::default();
        let seen = requests.clone();
        std::thread::spawn(move || {
            for (n, stream) in listener.incoming().enumerate() {
                let Ok(stream) = stream else { return };
                let answer = answers[n.min(answers.len() - 1)];
                let seen = seen.clone();
                std::thread::spawn(move || answer_one(stream, answer, &seen));
            }
        });
        (format!("http://127.0.0.1:{port}/jd_prepare"), requests)
    }

    fn answer_one(mut stream: std::net::TcpStream, answer: Answer, seen: &Requests) {
        let mut raw = Vec::new();
        let mut buffer = [0u8; 4096];
        let body = loop {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(read) => raw.extend_from_slice(&buffer[..read]),
            }
            let Some(end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if raw.len() >= end + 4 + length {
                break raw[end + 4..end + 4 + length].to_vec();
            }
        };
        let request: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        if let Ok(mut seen) = seen.lock() {
            seen.push((Instant::now(), request.clone()));
        }
        let reply = match answer {
            Answer::Hang => {
                std::thread::sleep(Duration::from_secs(5));
                return;
            }
            Answer::Refuse => b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec(),
            Answer::Valid => {
                let json = serde_json::to_vec(&reply(&request)).unwrap();
                let mut reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                    json.len()
                )
                .into_bytes();
                reply.extend(json);
                reply
            }
        };
        let _ = stream.write_all(&reply);
    }

    /// The push of the fake's coinbase tag for these names: `P2Poolv2`, the
    /// first 20 bytes of each name (or Unknown) and a chain line, split by
    /// 0x0F, as P2Pool lays out its tag (not its fitting rules).
    pub(crate) fn tag_push(operator: &str, node: &str) -> Vec<u8> {
        let line = |name: &str| {
            let name = if name.is_empty() { "Unknown" } else { name };
            name.as_bytes()[..name.len().min(20)].to_vec()
        };
        let tag = [
            b"P2Poolv2".to_vec(),
            line(operator),
            line(node),
            b"fake".to_vec(),
        ]
        .join(&0x0f);
        let mut push = vec![tag.len() as u8];
        push.extend(tag);
        push
    }

    /// The exact preparation for `request`: its script head and the fake's
    /// coinbase tag, the empty aux commitment as output 0, its revenue paid
    /// to an output naming the share owner and two more P2Pool outputs.
    pub(crate) fn reply(request: &serde_json::Value) -> serde_json::Value {
        let token = hex::decode(request["token"].as_str().unwrap_or_default()).unwrap_or_default();
        let height = request["height"].as_u64().unwrap_or_default() as u32;
        let value = request["coinbase_value"].as_u64().unwrap_or_default();
        let mut prefix =
            hex::decode(request["script_head"].as_str().unwrap_or_default()).unwrap_or_default();
        prefix.extend(tag_push(
            request["operator_name"].as_str().unwrap_or_default(),
            request["node_subversion"].as_str().unwrap_or_default(),
        ));
        let owner = request["share_owner"]
            .as_str()
            .unwrap_or_default()
            .as_bytes();
        let mut head = 2u32.to_le_bytes().to_vec();
        head.push(1);
        head.extend([0; 32]);
        head.extend(u32::MAX.to_le_bytes());
        head.push((prefix.len() + 12) as u8);
        head.extend(&prefix);
        let mut pays = vec![0x6a, owner.len().min(64) as u8];
        pays.extend(&owner[..owner.len().min(64)]);
        let mut tail = 0xffff_fffeu32.to_le_bytes().to_vec();
        tail.extend(serialize_outputs(&[
            (0, AuxCommitment::EMPTY.script().to_vec()),
            (value, pays),
            (0, vec![0x6a, 32]),
            (0, vec![0x6a]),
        ]));
        tail.extend(height.saturating_sub(1).to_le_bytes());
        let anchor: Vec<u8> = token
            .get(33..65)
            .unwrap_or_default()
            .iter()
            .rev()
            .copied()
            .collect();
        serde_json::json!({
            "version": 2,
            "token_hash": hex::encode(Sha256::digest(&token)),
            "anchor": hex::encode(anchor),
            "height": height,
            "coinbase_value": value,
            "script_prefix": hex::encode(prefix),
            "coinbase_prefix": hex::encode(head),
            "coinbase_suffix": hex::encode(tail),
            "extranonce_size": 12,
        })
    }

    /// A preparation plan at `url` for `share_owner`, with `tokens` tokens.
    pub(crate) fn plan(url: &str, share_owner: &str, tokens: usize) -> Plan {
        Plan {
            api: url.to_owned(),
            payout: "payout".into(),
            share_owner: share_owner.to_owned(),
            operator_name: String::new(),
            // They stay fresh: no session replaces them.
            tokens: Mutex::new(
                (0..tokens)
                    .map(|_| Token {
                        came: Instant::now() + Duration::from_secs(3_600),
                        length: None,
                        bytes: vec![1; 76],
                    })
                    .collect(),
            ),
            consumed: AtomicUsize::new(0),
            devices: Devices::default(),
        }
    }
}
