//! VerifyPayoutOutputs (0x5052 0x04) on the client side. With a second node
//! of the pool configured (`--jd-verify-node`), the uplink opens a third
//! pinned connection to it, a Coinbase-Only Job Declaration setup that asks
//! for 0x5052 and 0x4C54, and every payout answer of the pool that passes
//! its own checks goes there before the coinbase reaches devices. The
//! coinbase is used only when the second node recomputes the same answer
//! byte for byte, as the Knuth node's client does (docs/sv2.md, "Job
//! Declaration").

use super::super::{
    chunks::Sequences,
    extensions::{
        str0_255, ungranted, ExtensionMessage, PayoutOutputsChunk, PayoutOutputsStale,
        RequestPayoutOutputs, RequestPayoutOutputsSuccess, VerifyPayoutOutputs,
        VerifyPayoutOutputsError, VerifyPayoutOutputsSuccess, LARGE_TEMPLATES, PAYOUT_OUTPUTS,
        PAYOUT_OUTPUTS_CHUNK, PAYOUT_OUTPUTS_STALE, STALE_PAYOUT_OUTPUTS, UNKNOWN_ANCHOR,
        VERIFY_PAYOUT_OUTPUTS_ERROR, VERIFY_PAYOUT_OUTPUTS_SUCCESS, VERIFY_RATE_LIMITED,
    },
    transport::{Receiver, Sender},
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// The pool's second node: one that did not issue the tokens and
/// recomputes their outputs. Pinned by its own authority key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyNode {
    /// `host:port` of its SV2 listener.
    pub address: String,
    pub authority: [u8; 32],
}

/// VerifyPayoutOutputs one connection may send in any second (CHIP
/// "Requested Payout Outputs", "Limits and Error Codes" rule 2).
pub const VERIFIES_PER_SECOND: usize = 4;
/// How long the second node has to answer one request.
pub const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// First backoff after `verify-rate-limited`; doubles up to `BACKOFF_MAX`.
pub const BACKOFF_INITIAL: Duration = Duration::from_millis(250);
/// Maximum backoff after repeated `verify-rate-limited` responses.
pub const BACKOFF_MAX: Duration = Duration::from_secs(16);
/// Pause after `unknown-anchor` if the epoch does not advance first.
pub const UNKNOWN_ANCHOR_PAUSE: Duration = Duration::from_secs(10);
/// Open PayoutOutputs.Chunk sequences the connection holds (CHIP "Chunking
/// Rules"); one request is in flight, so one is open at most.
const OPEN_SEQUENCES: usize = 8;

// What: the pace of one verify connection: at most one VerifyPayoutOutputs
// in flight, and at most 4 sent in any second, counted as the pool's Job
// Declaration server counts them (a request leaves the window once it is a
// whole second old). `verify-rate-limited` backs off exponentially from
// `BACKOFF_INITIAL` up to `BACKOFF_MAX`; `unknown-anchor` pauses until the
// next epoch or `UNKNOWN_ANCHOR_PAUSE`.
// Why: CHIP "Limits and Error Codes" rule 2 has the node answer requests
// past either limit with verify-rate-limited; a client that keeps to them
// never draws one in the normal course.
// Look here if: verify requests are refused as rate limited, or wait while
// none is in flight.
/// The requests sent in the last second, whether one is in flight, and any
/// active backoff or unknown-anchor pause.
#[derive(Debug, Default)]
pub struct Pace {
    sent: VecDeque<Instant>,
    inflight: bool,
    backoff: Option<Duration>,
    blocked_until: Option<Instant>,
    paused_epoch: Option<u64>,
}

impl Pace {
    /// Whether a request may go at `now`.
    pub fn ready(&mut self, now: Instant) -> bool {
        while self
            .sent
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= Duration::from_secs(1))
        {
            self.sent.pop_front();
        }
        if self.blocked_until.is_some_and(|until| now >= until) {
            self.blocked_until = None;
            self.paused_epoch = None;
        }
        !self.inflight && self.sent.len() < VERIFIES_PER_SECOND && self.blocked_until.is_none()
    }

    /// A request went at `now`.
    pub fn send(&mut self, now: Instant) {
        self.sent.push_back(now);
        self.inflight = true;
    }

    /// The request in flight was answered.
    pub fn answered(&mut self) {
        self.inflight = false;
    }

    /// The second node agreed: clear rate-limit backoff.
    pub fn matched(&mut self) {
        self.backoff = None;
    }

    /// The second node answered `verify-rate-limited`: double the backoff.
    pub fn rate_limited(&mut self, now: Instant) {
        let next = self.backoff.map_or(BACKOFF_INITIAL, |prev| {
            prev.saturating_mul(2).min(BACKOFF_MAX)
        });
        self.backoff = Some(next);
        let until = now + next;
        self.blocked_until = Some(self.blocked_until.map_or(until, |prev| prev.max(until)));
    }

    /// The second node answered `unknown-anchor` at `epoch`: pause until the
    /// epoch advances or `UNKNOWN_ANCHOR_PAUSE` elapses.
    pub fn unknown_anchor(&mut self, now: Instant, epoch: u64) {
        self.paused_epoch = Some(epoch);
        let until = now + UNKNOWN_ANCHOR_PAUSE;
        self.blocked_until = Some(self.blocked_until.map_or(until, |prev| prev.max(until)));
    }

    /// Clear an `unknown-anchor` pause as soon as the anchor/epoch advances.
    pub fn note_epoch(&mut self, epoch: u64) {
        if self.paused_epoch.is_some_and(|paused| epoch > paused) {
            self.paused_epoch = None;
            self.blocked_until = None;
        }
    }
}

/// What the second node said of one answer of the pool.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The same answer, byte for byte.
    Same,
    /// It cannot check now (verify-rate-limited, unknown-anchor,
    /// stale-payout-outputs): the template is prepared again shortly, with
    /// no fallback.
    Later(String),
}

/// A request in flight on the verify connection.
struct Asked {
    id: u32,
    /// The pool's answer, its outputs whole, which the node's must equal.
    answer: RequestPayoutOutputsSuccess,
    sent: Instant,
}

/// The pool's answer and the second node's agree when every field after the
/// request id does: flags, version, sequence, lock time, the whole outputs
/// and the coinbase prefix.
pub fn same_answer(pool: &RequestPayoutOutputsSuccess, node: &RequestPayoutOutputsSuccess) -> bool {
    (
        pool.flags,
        pool.version,
        pool.sequence,
        pool.locktime,
        &pool.outputs,
        &pool.coinbase_prefix,
    ) == (
        node.flags,
        node.version,
        node.sequence,
        node.locktime,
        &node.outputs,
        &node.coinbase_prefix,
    )
}

/// The client's connection to the pool's second node.
pub struct Verifier {
    sender: Sender,
    replies: Receiver,
    /// 0x4C54 was granted too: outputs over 65,535 bytes come as
    /// PayoutOutputs.Chunk frames ahead of the Success.
    large: bool,
    pace: Pace,
    chunks: Sequences<u32>,
    next_id: u32,
    asked: Option<Asked>,
}

impl Verifier {
    /// The verify connection, set up and granted 0x5052 (and `large` when
    /// 0x4C54 was granted too).
    pub fn new(sender: Sender, replies: Receiver, large: bool) -> Self {
        Self {
            sender,
            replies,
            large,
            pace: Pace::default(),
            chunks: Sequences::new(Some(OPEN_SEQUENCES)),
            next_id: 1,
            asked: None,
        }
    }

    // What: VerifyPayoutOutputs for one answer of the pool: the fields of
    // the RequestPayoutOutputs it answered, with the identity the token was
    // allocated for as `user_identifier` right after the token, on the
    // verify connection's own request ids. It goes only when the pace
    // allows (`Pace`); otherwise it waits for a later pass.
    // Why: CHIP "Messages 0x02 to 0x06" (0x04 is the layout of 0x00 with
    // `user_identifier` after `mining_job_token`) and "Limits and Error
    // Codes" rule 2.
    // Look here if: a second node refuses the request as malformed, or as
    // rate limited.
    /// Sends the check of `answer` to `request` for the token's identity
    /// `user_identifier`, when the pace allows at `now`: whether it went.
    pub fn send(
        &mut self,
        request: &RequestPayoutOutputs,
        user_identifier: &str,
        answer: &RequestPayoutOutputsSuccess,
        now: Instant,
    ) -> Result<bool, String> {
        if !self.pace.ready(now) {
            return Ok(false);
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let frame = VerifyPayoutOutputs {
            request: RequestPayoutOutputs {
                request_id: id,
                ..request.clone()
            },
            user_identifier: str0_255(user_identifier),
        }
        .frame()?;
        self.sender.send(frame)?;
        self.pace.send(now);
        self.asked = Some(Asked {
            id,
            answer: answer.clone(),
            sent: now,
        });
        Ok(true)
    }

    /// Whether a request is in flight.
    pub fn asking(&self) -> bool {
        self.asked.is_some()
    }

    /// Clears an `unknown-anchor` pause when the pool advances past that epoch.
    pub fn note_epoch(&mut self, epoch: u64) {
        self.pace.note_epoch(epoch);
    }

    // What: the second node's frames. VerifyPayoutOutputs.Success for the
    // request in flight, its outputs rebuilt from any PayoutOutputs.Chunk
    // frames before it (only where 0x4C54 was granted) and held to the
    // coinbase size limit, must equal the pool's answer byte for byte;
    // VerifyPayoutOutputs.Error with verify-rate-limited, unknown-anchor or
    // stale-payout-outputs is a check that waits (the template is prepared
    // again shortly); PayoutOutputsStale is that node's own notice and is
    // read and set aside. A different answer, any other code, an answer to a
    // request never sent, a malformed frame, a frame of an extension not
    // granted, no answer within 10 s and a closed connection end the
    // session (the fallback).
    // Why: CHIP "Requested Payout Outputs": rule 4 of "Limits and Error
    // Codes" (codes do not close, malformed frames do), "0x07
    // PayoutOutputs.Chunk", "Handshake Rules" rule 5; Knuth's client ends
    // the attempt the same way on each.
    // Look here if: a verified pool falls back, or a different answer from
    // the second node is mined.
    /// Reads the node's frames: the verdict once the request in flight is
    /// answered, `None` meanwhile. Outputs are held to `max_coinbase`.
    pub fn poll(
        &mut self,
        max_coinbase: u64,
        epoch: u64,
        now: Instant,
    ) -> Result<Option<Verdict>, String> {
        self.pace.note_epoch(epoch);
        if self
            .asked
            .as_ref()
            .is_some_and(|asked| now.saturating_duration_since(asked.sent) >= VERIFY_TIMEOUT)
        {
            return Err("the verify node did not answer a payout check".into());
        }
        while let Some(mut frame) = self.replies.receive(Duration::from_millis(5))? {
            let header = frame.header();
            let extension = header.ext_type_without_channel_msg();
            if extension == 0 {
                continue;
            }
            let large = self.large;
            if ungranted(extension, |extension| {
                extension == PAYOUT_OUTPUTS || (extension == LARGE_TEMPLATES && large)
            }) {
                return Err(
                    "the verify node sent a frame of an extension it was not granted".into(),
                );
            }
            if extension != PAYOUT_OUTPUTS {
                if extension == LARGE_TEMPLATES {
                    return Err("the verify node sent an unexpected large template message".into());
                }
                continue;
            }
            if header.channel_msg() {
                return Err("the verify node sent a payout message with the channel bit".into());
            }
            match header.msg_type() {
                PAYOUT_OUTPUTS_CHUNK if self.large => {
                    let chunk = PayoutOutputsChunk::decode(frame.payload())
                        .ok_or("malformed PayoutOutputs.Chunk")?;
                    if self
                        .asked
                        .as_ref()
                        .is_none_or(|asked| asked.id != chunk.request_id)
                    {
                        return Err("the verify node sent chunks for a check never sent".into());
                    }
                    self.chunks
                        .chunk(chunk.request_id, &chunk.chunk, max_coinbase, 0)
                        .map_err(|error| format!("the verify node sent {error}"))?;
                }
                PAYOUT_OUTPUTS_STALE => {
                    PayoutOutputsStale::decode(frame.payload())
                        .ok_or("malformed PayoutOutputsStale")?;
                }
                VERIFY_PAYOUT_OUTPUTS_SUCCESS => {
                    let asked = self
                        .asked
                        .take()
                        .ok_or("the verify node answered a check never sent")?;
                    self.pace.answered();
                    let VerifyPayoutOutputsSuccess(mut success) =
                        VerifyPayoutOutputsSuccess::decode(frame.payload())
                            .filter(|success| success.0.request_id == asked.id)
                            .ok_or("malformed VerifyPayoutOutputs.Success")?;
                    success.outputs = self
                        .chunks
                        .end(asked.id, &success.outputs, max_coinbase)
                        .map_err(|error| format!("the verify node sent {error}"))?;
                    if !same_answer(&asked.answer, &success) {
                        return Err(
                            "the pool's payout outputs differ from its second node's".into()
                        );
                    }
                    self.pace.matched();
                    return Ok(Some(Verdict::Same));
                }
                VERIFY_PAYOUT_OUTPUTS_ERROR => {
                    let asked = self
                        .asked
                        .take()
                        .ok_or("the verify node answered a check never sent")?;
                    self.pace.answered();
                    let VerifyPayoutOutputsError(error) =
                        VerifyPayoutOutputsError::decode(frame.payload())
                            .filter(|error| error.0.request_id == asked.id)
                            .ok_or("malformed VerifyPayoutOutputs.Error")?;
                    // An Error ends the check: chunks sent ahead of it go.
                    self.chunks.drop_where(|key| *key == asked.id);
                    let code: String = error.code.chars().take(64).collect();
                    return match error.code.as_str() {
                        VERIFY_RATE_LIMITED => {
                            self.pace.rate_limited(now);
                            Ok(Some(Verdict::Later(format!(
                                "the pool's second node cannot check the payout outputs now \
                                 ({code}); preparing again shortly"
                            ))))
                        }
                        UNKNOWN_ANCHOR => {
                            self.pace.unknown_anchor(now, epoch);
                            Ok(Some(Verdict::Later(format!(
                                "the pool's second node cannot check the payout outputs now \
                                 ({code}); preparing again shortly"
                            ))))
                        }
                        STALE_PAYOUT_OUTPUTS => Ok(Some(Verdict::Later(format!(
                            "the pool's second node cannot check the payout outputs now \
                             ({code}); preparing again shortly"
                        )))),
                        _ => Err(format!(
                            "the pool's second node refused the payout outputs: {code}"
                        )),
                    };
                }
                _ => return Err("the verify node sent an unexpected payout outputs message".into()),
            }
        }
        Ok(None)
    }

    pub fn close(&mut self) {
        self.sender.close();
        self.replies.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stratum_v2::{
        extensions::{RequestPayoutOutputsError, EXACT_OUTPUTS, VERIFY_PAYOUT_OUTPUTS},
        jd::codec::serialize_outputs,
        transport::{Limits, Session},
    };
    use std::{net::TcpListener, thread};

    // What: the pace at its edges: four requests in one second go (each
    // once the one before was answered), a fifth within that second waits,
    // and goes once the first is a whole second old; a second request never
    // goes while one is in flight.
    // Look here if: `Pace` changes.
    #[test]
    fn the_pace_keeps_one_in_flight_and_four_a_second() {
        let start = Instant::now();
        let at = |millis: u64| start + Duration::from_millis(millis);
        let mut pace = Pace::default();
        for millis in [0, 100, 200, 300] {
            assert!(pace.ready(at(millis)), "{millis}");
            pace.send(at(millis));
            // In flight: nothing more goes until it is answered.
            assert!(!pace.ready(at(millis + 1)), "{millis}");
            pace.answered();
        }
        // A fifth at 999 ms is one too many; at 1,000 ms the first left.
        assert!(!pace.ready(at(999)));
        assert!(pace.ready(at(1_000)));
        pace.send(at(1_000));
        pace.answered();
        // Four in the window again (100, 200, 300, 1000): the sixth waits
        // until 100 ms is a second old.
        assert!(!pace.ready(at(1_099)));
        assert!(pace.ready(at(1_100)));
        // verify-rate-limited backoff doubles from BACKOFF_INITIAL up to
        // BACKOFF_MAX, +/-1 ms around each edge, and resets on matched().
        let mut backed = Pace::default();
        backed.rate_limited(at(0));
        assert!(!backed.ready(at(249)));
        assert!(backed.ready(at(250)));
        backed.rate_limited(at(250));
        assert!(!backed.ready(at(749)));
        assert!(backed.ready(at(750)));
        for _ in 0..10 {
            backed.rate_limited(at(1_000));
        }
        assert!(!backed.ready(at(16_999)));
        assert!(backed.ready(at(17_000)));
        backed.matched();
        backed.rate_limited(at(20_000));
        assert!(!backed.ready(at(20_249)));
        assert!(backed.ready(at(20_250)));
        // unknown-anchor pauses until UNKNOWN_ANCHOR_PAUSE (+/-1 ms) or until
        // the epoch advances.
        let mut paused = Pace::default();
        paused.unknown_anchor(at(0), 5);
        assert!(!paused.ready(at(9_999)));
        assert!(paused.ready(at(10_000)));
        paused.unknown_anchor(at(10_000), 5);
        paused.note_epoch(5);
        assert!(!paused.ready(at(10_001)));
        paused.note_epoch(6);
        assert!(paused.ready(at(10_001)));
    }

    fn answer(id: u32) -> RequestPayoutOutputsSuccess {
        RequestPayoutOutputsSuccess {
            request_id: id,
            flags: EXACT_OUTPUTS,
            version: 2,
            sequence: 0xffff_fffe,
            locktime: 100,
            outputs: serialize_outputs(&[(1_000, vec![0x51])]),
            coinbase_prefix: vec![0x01, 0x65, 0x03, b't', b'a', b'g'],
        }
    }

    fn request() -> RequestPayoutOutputs {
        RequestPayoutOutputs {
            request_id: 9,
            token: vec![0xaa; 26],
            available_payout_value: 1_000,
            height: 101,
            prev_hash: [3; 32],
            nbits: 0x207f_ffff,
            coinbase_script_head: vec![0x01, 0x65],
            operator_name: "MyPool".into(),
            node_subversion: "/Knuth:1.9.0/".into(),
        }
    }

    // What: each field after the request id decides the agreement: one byte
    // more or less in the outputs or the prefix, or another flag, version,
    // sequence or lock time, is a different answer; the request id is not
    // compared.
    // Look here if: `same_answer` changes.
    #[test]
    fn answers_agree_only_byte_for_byte() {
        let pool = answer(1);
        assert!(same_answer(&pool, &answer(2)));
        let mut longer = answer(1);
        longer.outputs.push(0);
        let mut shorter = answer(1);
        shorter.coinbase_prefix.pop();
        for (name, node) in [
            ("outputs", longer),
            ("prefix", shorter),
            (
                "flags",
                RequestPayoutOutputsSuccess {
                    flags: 0,
                    ..answer(1)
                },
            ),
            (
                "version",
                RequestPayoutOutputsSuccess {
                    version: 1,
                    ..answer(1)
                },
            ),
            (
                "sequence",
                RequestPayoutOutputsSuccess {
                    sequence: u32::MAX,
                    ..answer(1)
                },
            ),
            (
                "locktime",
                RequestPayoutOutputsSuccess {
                    locktime: 101,
                    ..answer(1)
                },
            ),
        ] {
            assert!(!same_answer(&pool, &node), "{name}");
        }
    }

    /// A Noise pair: the client's verifier and the node's two halves.
    fn pair(large: bool) -> (Verifier, Sender, Receiver) {
        let secret = [7; 32];
        let public = crate::stratum_v2::server::authority_public(&secret).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let node = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            Session::accept_with(stream, &public, &secret, Limits::JD)
                .unwrap()
                .split()
        });
        let stream = std::net::TcpStream::connect(address).unwrap();
        let (sender, replies) = Session::initiate_with(stream, public, Limits::JD)
            .unwrap()
            .split();
        let (node_send, node_receive) = node.join().unwrap();
        (
            Verifier::new(sender, replies, large),
            node_send,
            node_receive,
        )
    }

    fn next(receive: &mut Receiver) -> stratum_core::codec_sv2::SerializedFrame {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(frame) = receive.receive(Duration::from_millis(20)).unwrap() {
                return frame;
            }
        }
        panic!("no frame");
    }

    fn verdict(verifier: &mut Verifier) -> Result<Option<Verdict>, String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match verifier.poll(1_000_000, 0, Instant::now()) {
                Ok(None) if Instant::now() < deadline => continue,
                other => return other,
            }
        }
    }

    // What: over a Noise session, the request goes as VerifyPayoutOutputs
    // with the token's identity after the token and its own request id; the
    // node's same answer agrees; its answer one byte off ends the session;
    // verify-rate-limited, unknown-anchor and stale-payout-outputs are
    // checks that wait, any other code ends the session; an answer to a
    // request never sent breaks the protocol.
    // Look here if: `Verifier::send` or `Verifier::poll` changes.
    #[test]
    fn the_second_nodes_answer_decides_the_coinbase() {
        let (mut verifier, mut node_send, mut node_receive) = pair(false);
        let pool = answer(4);
        assert!(verifier
            .send(&request(), "bchtest:qq.rig", &pool, Instant::now())
            .unwrap());
        assert!(verifier.asking());
        let mut sent = next(&mut node_receive);
        assert_eq!(sent.header().ext_type(), PAYOUT_OUTPUTS);
        assert_eq!(sent.header().msg_type(), VERIFY_PAYOUT_OUTPUTS);
        let check = VerifyPayoutOutputs::decode(sent.payload()).unwrap();
        assert_eq!(check.user_identifier, "bchtest:qq.rig");
        assert_eq!(
            check.request,
            RequestPayoutOutputs {
                request_id: 1,
                ..request()
            }
        );
        // A second request waits while one is in flight.
        assert!(!verifier
            .send(&request(), "bchtest:qq.rig", &pool, Instant::now())
            .unwrap());
        node_send
            .send(VerifyPayoutOutputsSuccess(answer(1)).frame().unwrap())
            .unwrap();
        assert_eq!(verdict(&mut verifier), Ok(Some(Verdict::Same)));
        assert!(!verifier.asking());
        // The codes that wait, then one that ends the session.
        let mut next_at = Instant::now();
        for (id, code) in [
            (2, VERIFY_RATE_LIMITED),
            (3, UNKNOWN_ANCHOR),
            (4, STALE_PAYOUT_OUTPUTS),
        ] {
            next_at += Duration::from_secs(11);
            verifier.note_epoch(u64::from(id));
            assert!(verifier
                .send(&request(), "bchtest:qq.rig", &pool, next_at)
                .unwrap());
            next(&mut node_receive);
            node_send
                .send(
                    VerifyPayoutOutputsError(RequestPayoutOutputsError {
                        request_id: id,
                        code: code.into(),
                    })
                    .frame()
                    .unwrap(),
                )
                .unwrap();
            match verdict(&mut verifier) {
                Ok(Some(Verdict::Later(why))) => assert!(why.contains(code), "{why}"),
                other => panic!("{code}: {other:?}"),
            }
            if code == UNKNOWN_ANCHOR {
                // While paused on the same epoch, requests wait.
                assert!(!verifier
                    .send(&request(), "bchtest:qq.rig", &pool, Instant::now())
                    .unwrap());
                // Advancing the epoch resumes immediately.
                verifier.note_epoch(1);
            }
        }
        let later = next_at + Duration::from_secs(11);
        verifier
            .send(&request(), "bchtest:qq.rig", &pool, later)
            .unwrap();
        next(&mut node_receive);
        node_send
            .send(
                VerifyPayoutOutputsError(RequestPayoutOutputsError {
                    request_id: 5,
                    code: "invalid-mining-job-token".into(),
                })
                .frame()
                .unwrap(),
            )
            .unwrap();
        assert!(verdict(&mut verifier)
            .unwrap_err()
            .contains("invalid-mining-job-token"));
        // An answer one byte off is a different answer.
        let (mut verifier, mut node_send, mut node_receive) = pair(false);
        verifier
            .send(&request(), "bchtest:qq.rig", &pool, Instant::now())
            .unwrap();
        next(&mut node_receive);
        let mut off = answer(1);
        off.coinbase_prefix.push(0);
        node_send
            .send(VerifyPayoutOutputsSuccess(off).frame().unwrap())
            .unwrap();
        assert!(verdict(&mut verifier).unwrap_err().contains("differ"));
        // An answer to a request never sent.
        let (mut verifier, mut node_send, _node_receive) = pair(false);
        node_send
            .send(VerifyPayoutOutputsSuccess(answer(1)).frame().unwrap())
            .unwrap();
        assert!(verdict(&mut verifier).unwrap_err().contains("never sent"));
    }

    // What: the node's outputs over 65,535 bytes come as PayoutOutputs.Chunk
    // frames ahead of the Success where 0x4C54 was granted, and are rebuilt
    // and compared whole; a chunk without the grant, an empty chunk and a
    // chunk for another request break the protocol; the node's own
    // PayoutOutputsStale is set aside; no answer within 10 s ends the
    // session.
    // Look here if: a verify node's large outputs are refused.
    #[test]
    fn large_outputs_are_rebuilt_from_chunks_and_compared_whole() {
        let mut pool = answer(1);
        pool.outputs = (0..65_536u32).map(|i| i as u8).collect();
        let (head, tail) = pool.outputs.split_at(1);
        let (mut verifier, mut node_send, mut node_receive) = pair(true);
        verifier
            .send(&request(), "bchtest:qq.rig", &pool, Instant::now())
            .unwrap();
        next(&mut node_receive);
        node_send.send(PayoutOutputsStale.frame().unwrap()).unwrap();
        node_send
            .send(
                PayoutOutputsChunk {
                    request_id: 1,
                    chunk: tail.to_vec(),
                }
                .frame()
                .unwrap(),
            )
            .unwrap();
        // The tail after the chunk: here the chunk carried all but the
        // first byte, so the Success carries that one.
        let mut success = answer(1);
        success.outputs = head.to_vec();
        node_send
            .send(VerifyPayoutOutputsSuccess(success).frame().unwrap())
            .unwrap();
        // Chunked in another order than the pool's bytes: a different
        // answer.
        assert!(verdict(&mut verifier).unwrap_err().contains("differ"));
        let (mut verifier, mut node_send, mut node_receive) = pair(true);
        verifier
            .send(&request(), "bchtest:qq.rig", &pool, Instant::now())
            .unwrap();
        next(&mut node_receive);
        let (chunk, rest) = pool.outputs.split_at(65_535);
        node_send
            .send(
                PayoutOutputsChunk {
                    request_id: 1,
                    chunk: chunk.to_vec(),
                }
                .frame()
                .unwrap(),
            )
            .unwrap();
        let mut success = answer(1);
        success.outputs = rest.to_vec();
        node_send
            .send(VerifyPayoutOutputsSuccess(success).frame().unwrap())
            .unwrap();
        assert_eq!(verdict(&mut verifier), Ok(Some(Verdict::Same)));
        // A chunk where 0x4C54 was not granted.
        let (mut verifier, mut node_send, mut node_receive) = pair(false);
        verifier
            .send(&request(), "bchtest:qq.rig", &pool, Instant::now())
            .unwrap();
        next(&mut node_receive);
        node_send
            .send(
                PayoutOutputsChunk {
                    request_id: 1,
                    chunk: vec![1],
                }
                .frame()
                .unwrap(),
            )
            .unwrap();
        assert!(verdict(&mut verifier).unwrap_err().contains("unexpected"));
        // A chunk for another request, and an empty one.
        for (id, chunk) in [(2u32, vec![1u8]), (1u32, Vec::new())] {
            let (mut verifier, mut node_send, mut node_receive) = pair(true);
            verifier
                .send(&request(), "bchtest:qq.rig", &pool, Instant::now())
                .unwrap();
            next(&mut node_receive);
            let mut payload = id.to_le_bytes().to_vec();
            payload.extend_from_slice(&(chunk.len() as u32).to_le_bytes()[..3]);
            payload.extend_from_slice(&chunk);
            node_send
                .send(
                    crate::stratum_v2::wire::extension_frame(
                        PAYOUT_OUTPUTS,
                        PAYOUT_OUTPUTS_CHUNK,
                        false,
                        &payload,
                    )
                    .unwrap(),
                )
                .unwrap();
            assert!(verdict(&mut verifier).is_err(), "{id} {chunk:?}");
        }
        // No answer within the wait.
        let (mut verifier, _node_send, _node_receive) = pair(false);
        let sent = Instant::now();
        verifier
            .send(&request(), "bchtest:qq.rig", &pool, sent)
            .unwrap();
        assert_eq!(
            verifier.poll(
                1_000_000,
                0,
                sent + VERIFY_TIMEOUT - Duration::from_millis(1)
            ),
            Ok(None)
        );
        assert!(verifier
            .poll(1_000_000, 0, sent + VERIFY_TIMEOUT)
            .unwrap_err()
            .contains("did not answer"));
        // Exactly 65,535 bytes fits in the Success frame with no chunk;
        // max_coinbase exact passes and max_coinbase + 1 closes.
        let (mut verifier, mut node_send, mut node_receive) = pair(true);
        let mut exact = answer(1);
        exact.outputs = vec![0x42; 65_535];
        verifier
            .send(&request(), "bchtest:qq.rig", &exact, Instant::now())
            .unwrap();
        next(&mut node_receive);
        node_send
            .send(VerifyPayoutOutputsSuccess(exact.clone()).frame().unwrap())
            .unwrap();
        assert_eq!(
            verifier.poll(65_535, 0, Instant::now()),
            Ok(Some(Verdict::Same))
        );
        let (mut verifier, mut node_send, mut node_receive) = pair(true);
        verifier
            .send(&request(), "bchtest:qq.rig", &exact, Instant::now())
            .unwrap();
        next(&mut node_receive);
        node_send
            .send(VerifyPayoutOutputsSuccess(exact).frame().unwrap())
            .unwrap();
        assert!(verifier.poll(65_534, 0, Instant::now()).is_err());
        // Chunk count cap: chunk_cap(max_coinbase) chunks allowed, +1 closes.
        let cap = crate::stratum_v2::chunks::chunk_cap(65_535);
        let (mut verifier, mut node_send, mut node_receive) = pair(true);
        verifier
            .send(&request(), "bchtest:qq.rig", &pool, Instant::now())
            .unwrap();
        next(&mut node_receive);
        for _ in 0..cap {
            node_send
                .send(
                    PayoutOutputsChunk {
                        request_id: 1,
                        chunk: vec![1],
                    }
                    .frame()
                    .unwrap(),
                )
                .unwrap();
        }
        assert_eq!(verifier.poll(65_535, 0, Instant::now()), Ok(None));
        node_send
            .send(
                PayoutOutputsChunk {
                    request_id: 1,
                    chunk: vec![1],
                }
                .frame()
                .unwrap(),
            )
            .unwrap();
        assert!(verifier.poll(65_535, 0, Instant::now()).is_err());
        // Wrong request_id on VerifyPayoutOutputs.Success closes.
        let (mut verifier, mut node_send, mut node_receive) = pair(false);
        verifier
            .send(&request(), "bchtest:qq.rig", &answer(1), Instant::now())
            .unwrap();
        next(&mut node_receive);
        node_send
            .send(VerifyPayoutOutputsSuccess(answer(99)).frame().unwrap())
            .unwrap();
        assert!(verdict(&mut verifier).is_err());
    }
}
