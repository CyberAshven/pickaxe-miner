//! The Job Declaration server session, without sockets: setup per accepted
//! mode, allocation, Full-Template declarations with missing transactions,
//! the node check's cadence and tip-race mapping, and PushSolution.

use super::super::{codec::parse_outputs, declared::tests::context, token::PxToken};
use super::*;
use crate::{
    donation::bch::{FeeMode, PoolFee},
    stratum_v2::{
        template::{double_sha256, fold, meets_target},
        template_tests::{payout, rpc_template, transaction},
    },
};
use stratum_core::bitcoin::{consensus, Block};

pub(in crate::stratum_v2) fn declarator() -> Declarator {
    declarator_accepting(AcceptJd::CoinbaseOnly)
}

pub(in crate::stratum_v2) fn declarator_accepting(accept: AcceptJd) -> Declarator {
    Declarator::new(
        accept,
        MiningNetwork::Chipnet,
        PublicPool {
            fee: Some(PoolFee {
                rate: "1".parse().unwrap(),
                mode: FeeMode::Coinbase,
            }),
            address: crate::tx::p2pkh_hash_to_cashaddr_for_network(
                &[0x34; 20],
                MiningNetwork::Chipnet,
            )
            .unwrap(),
        },
        Arc::new(RwLock::new(Default::default())),
    )
}

/// A node check that records the blocks it is asked about and answers
/// `verdict` (passes without one).
#[derive(Default)]
pub(in crate::stratum_v2) struct FakeNode {
    pub blocks: Mutex<Vec<Vec<u8>>>,
    pub verdict: Mutex<Option<Verdict>>,
}

impl Validator for FakeNode {
    fn check(&self, block: &[u8]) -> Result<(), Verdict> {
        self.blocks.lock().unwrap().push(block.to_vec());
        match self.verdict.lock().unwrap().clone() {
            Some(verdict) => Err(verdict),
            None => Ok(()),
        }
    }

    fn kind(&self) -> &'static str {
        "test"
    }
}

fn setup(flags: u32) -> SerializedFrame {
    encoded(
        SetupConnection {
            protocol: Protocol::JobDeclarationProtocol,
            min_version: 2,
            max_version: 2,
            flags,
            endpoint_host: "pool.example".try_into().unwrap(),
            endpoint_port: 3336,
            vendor: "test".try_into().unwrap(),
            hardware_version: "".try_into().unwrap(),
            firmware: "".try_into().unwrap(),
            device_id: "".try_into().unwrap(),
        },
        common::MESSAGE_TYPE_SETUP_CONNECTION,
        false,
    )
    .unwrap()
}

fn allocate(identity: &str, request: u32) -> SerializedFrame {
    encoded(
        AllocateMiningJobToken {
            user_identifier: identity.try_into().unwrap(),
            request_id: request,
        },
        MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
        false,
    )
    .unwrap()
}

const NO_CONTEXT: Context<'static> = Context {
    current: None,
    recent: &[],
};

/// A token for the test miner and the pool's output scripts, in its order.
fn new_token(
    session: &mut DeclaratorSession,
    declarator: &Declarator,
    now: Instant,
) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut reply = session
        .receive(&mut allocate(&payout(), 1), declarator, &NO_CONTEXT, now)
        .unwrap();
    let success: AllocateMiningJobTokenSuccess =
        binary_sv2::from_bytes(reply.frames[0].payload()).unwrap();
    let scripts = parse_outputs(success.coinbase_outputs.as_ref())
        .unwrap()
        .into_iter()
        .map(|(_, script)| script)
        .collect();
    (success.mining_job_token.as_ref().to_vec(), scripts)
}

/// A Full-Template session granted BCH large templates (0x4C54), which a
/// Full-Template session must negotiate before it is given tokens.
fn full_setup(declarator: &Declarator, now: Instant) -> DeclaratorSession {
    let mut session = DeclaratorSession::new(declarator);
    session
        .receive(&mut setup(1), declarator, &NO_CONTEXT, now)
        .unwrap();
    assert!(session.full_template());
    let granted = session
        .receive(
            &mut negotiate(vec![LARGE_TEMPLATES]),
            declarator,
            &NO_CONTEXT,
            now,
        )
        .unwrap();
    assert!(!granted.close);
    session
}

/// A Full-Template session with one token.
fn full_session(
    declarator: &Declarator,
    now: Instant,
) -> (DeclaratorSession, Vec<u8>, Vec<Vec<u8>>) {
    let mut session = full_setup(declarator, now);
    let (token, scripts) = new_token(&mut session, declarator, now);
    (session, token, scripts)
}

/// `template_tests::transaction(vout)`'s id and bytes.
fn tx(vout: u32) -> (Hash, Vec<u8>) {
    let value = transaction(vout);
    let mut id: Hash = hex::decode(value["txid"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    id.reverse();
    (id, hex::decode(value["data"].as_str().unwrap()).unwrap())
}

/// The ids of transactions `vouts`, in canonical order.
fn ids(vouts: impl IntoIterator<Item = u32>) -> Vec<Hash> {
    let mut ids: Vec<Hash> = vouts.into_iter().map(|vout| tx(vout).0).collect();
    ids.sort_by(|a, b| a.iter().rev().cmp(b.iter().rev()));
    ids
}

/// The coinbase prefix and suffix of a declaration at `height` paying the
/// pool's rule: miner 306,281,250, fee 3,093,750, donation 3,125,000.
fn coinbase_parts(height: u32, scripts: &[Vec<u8>]) -> (Vec<u8>, Vec<u8>) {
    let mut head = height_script(height);
    head.extend(b"jd");
    let mut prefix = 2u32.to_le_bytes().to_vec();
    prefix.push(1);
    prefix.extend([0; 32]);
    prefix.extend([0xff; 4]);
    prefix.push((head.len() + 32) as u8);
    prefix.extend(&head);
    let mut suffix = u32::MAX.to_le_bytes().to_vec();
    suffix.extend(serialize_outputs(
        &[306_281_250, 3_093_750, 3_125_000]
            .into_iter()
            .zip(scripts.iter().cloned())
            .collect::<Vec<_>>(),
    ));
    suffix.extend(0u32.to_le_bytes());
    (prefix, suffix)
}

fn declare_frame(
    id: u32,
    token: &[u8],
    version: u32,
    parts: &(Vec<u8>, Vec<u8>),
    txids: &[Hash],
) -> SerializedFrame {
    declare_frame_with(id, token, version, parts, txids, &[])
}

/// A declaration with `excess` as its excess data.
fn declare_frame_with(
    id: u32,
    token: &[u8],
    version: u32,
    (prefix, suffix): &(Vec<u8>, Vec<u8>),
    txids: &[Hash],
    excess: &[u8],
) -> SerializedFrame {
    let list: Vec<binary_sv2::U256> = txids.iter().map(Into::into).collect();
    encoded(
        DeclareMiningJob {
            request_id: id,
            mining_job_token: token.try_into().unwrap(),
            version,
            coinbase_tx_prefix: prefix.as_slice().try_into().unwrap(),
            coinbase_tx_suffix: suffix.as_slice().try_into().unwrap(),
            wtxid_list: list.try_into().unwrap(),
            excess_data: excess.try_into().unwrap(),
        },
        MESSAGE_TYPE_DECLARE_MINING_JOB,
        false,
    )
    .unwrap()
}

fn provide_frame(id: u32, txs: &[Vec<u8>]) -> SerializedFrame {
    let list: Vec<binary_sv2::B016M> = txs
        .iter()
        .map(|tx| tx.as_slice().try_into().unwrap())
        .collect();
    encoded(
        ProvideMissingTransactionsSuccess {
            request_id: id,
            transaction_list: list.try_into().unwrap(),
        },
        MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS_SUCCESS,
        false,
    )
    .unwrap()
}

/// The error code and details of a DeclareMiningJob.Error.
fn error(responses: &mut JdResponses) -> (String, String) {
    let frame = responses.frames.last_mut().unwrap();
    assert_eq!(
        frame.header().msg_type(),
        MESSAGE_TYPE_DECLARE_MINING_JOB_ERROR
    );
    let error: DeclareMiningJobError = binary_sv2::from_bytes(frame.payload()).unwrap();
    (
        String::from_utf8(error.error_code.as_ref().to_vec()).unwrap(),
        String::from_utf8(error.error_details.as_ref().to_vec()).unwrap(),
    )
}

/// The new token of a DeclareMiningJob.Success.
fn declared_token(responses: &mut JdResponses) -> Vec<u8> {
    let frame = responses.frames.last_mut().unwrap();
    assert_eq!(
        frame.header().msg_type(),
        MESSAGE_TYPE_DECLARE_MINING_JOB_SUCCESS,
        "the declaration was refused"
    );
    let success: DeclareMiningJobSuccess = binary_sv2::from_bytes(frame.payload()).unwrap();
    success.new_mining_job_token.as_ref().to_vec()
}

// What: Coinbase-only setup succeeds; Full-Template (bit 0) is refused
// with unsupported-feature-flags echoing the bit; a token request names
// a PX v1 token with the pool's rates and the miner, fee and donation
// outputs worth 0; an identity that is not an address ends the session;
// the 21st request in a minute is answered a minute after the first.
// Look here if: DeclaratorSession changes.
#[test]
fn coinbase_only_is_offered_and_full_template_is_refused_until_enabled() {
    let declarator = declarator();
    let now = Instant::now();
    let mut session = DeclaratorSession::new(&declarator);
    let mut reply = session
        .receive(&mut setup(1), &declarator, &NO_CONTEXT, now)
        .unwrap();
    let error: SetupConnectionError = binary_sv2::from_bytes(reply.frames[0].payload()).unwrap();
    assert_eq!(error.error_code.as_ref(), b"unsupported-feature-flags");
    assert_eq!(error.flags, 1);
    assert!(reply.close);
    let mut session = DeclaratorSession::new(&declarator);
    let reply = session
        .receive(&mut setup(0), &declarator, &NO_CONTEXT, now)
        .unwrap();
    assert_eq!(
        reply.frames[0].header().msg_type(),
        common::MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS
    );
    // Coinbase-Only without 0x4C54 is refused on both AllocateMiningJobToken
    // and RequestExtensions without 0x4C54.
    let refused = session
        .receive(&mut allocate(&payout(), 1), &declarator, &NO_CONTEXT, now)
        .unwrap();
    assert!(refused.close);
    assert_eq!(refused.frames[0].header().ext_type(), NEGOTIATION);
    let mut refused_ext = DeclaratorSession::new(&declarator);
    refused_ext
        .receive(&mut setup(0), &declarator, &NO_CONTEXT, now)
        .unwrap();
    let refused_reply = refused_ext
        .receive(
            &mut negotiate(vec![PAYOUT_OUTPUTS]),
            &declarator,
            &NO_CONTEXT,
            now,
        )
        .unwrap();
    assert!(refused_reply.close);
    assert_eq!(refused_reply.frames[0].header().ext_type(), NEGOTIATION);
    // Negotiating 0x4C54 grants access.
    session
        .receive(
            &mut negotiate(vec![LARGE_TEMPLATES]),
            &declarator,
            &NO_CONTEXT,
            now,
        )
        .unwrap();
    assert!(session.large_templates());
    let miner = payout();
    let mut reply = session
        .receive(
            &mut allocate(&format!("{miner}.rig1"), 9),
            &declarator,
            &NO_CONTEXT,
            now,
        )
        .unwrap();
    assert_eq!(reply.allocated, 1);
    assert!(reply.not_before.is_none());
    let success: AllocateMiningJobTokenSuccess =
        binary_sv2::from_bytes(reply.frames[0].payload()).unwrap();
    assert_eq!(success.request_id, 9);
    let token = PxToken::decode(success.mining_job_token.as_ref()).unwrap();
    assert_eq!((token.rates.donation_bps, token.rates.fee_bps), (100, 100));
    assert!(!token.full_template);
    // The miner's own donation choice is in the
    // token's donation rate; the fee stays. A malformed choice is refused.
    // The token carries the higher of
    // the pool's rate and the login's: a login's 0 or 0.5% leaves the
    // pool's 1.5%, a login's 3% raises it, and at a pool of 0% a login's
    // 1.5% is 1.5%; at 0 overall the token names no donation output. A
    // custom job paying the donation less than the token's rate is refused.
    for (pool, option, donation_bps, outputs) in [
        ("1.5", ",donation=0.5", 150, 3),
        ("1.5", ",donation=0", 150, 3),
        ("1.5", ",pickaxe-donation=0", 150, 3),
        ("1.5", ",donation=3", 300, 3),
        ("0", ",donation=1.5", 150, 3),
        ("0", "", 0, 2),
    ] {
        *declarator.donation.write().unwrap() = pool.parse().unwrap();
        let mut chosen = session
            .receive(
                &mut allocate(&format!("{miner}.rig1{option}"), 11),
                &declarator,
                &NO_CONTEXT,
                now,
            )
            .unwrap();
        let success: AllocateMiningJobTokenSuccess =
            binary_sv2::from_bytes(chosen.frames[0].payload()).unwrap();
        let token = PxToken::decode(success.mining_job_token.as_ref()).unwrap();
        assert_eq!(
            (token.rates.donation_bps, token.rates.fee_bps),
            (donation_bps, 100),
            "{pool} {option}"
        );
        let allocated = parse_outputs(success.coinbase_outputs.as_ref()).unwrap();
        assert_eq!(allocated.len(), outputs);
        if donation_bps == 0 {
            continue;
        }
        let Ok(Custom::CoinbaseOnly(rule)) =
            declarator.redeem(success.mining_job_token.as_ref(), &miner, now)
        else {
            panic!("a Coinbase-only token");
        };
        // The miner, the fee and the donation, as allocated: the donation
        // at the token's rate passes, one satoshi less is refused.
        let value = 312_500_000u64;
        let (donation, fee) = rule.minimums(value);
        assert_eq!(donation, value * u64::from(donation_bps) / 10_000);
        let paying = |donation: u64| {
            vec![
                (value - fee - donation, allocated[0].1.clone()),
                (fee, allocated[1].1.clone()),
                (donation, allocated[2].1.clone()),
            ]
        };
        assert_eq!(rule.check(&paying(donation)), Ok(value));
        assert!(
            rule.check(&paying(donation - 1)).is_err(),
            "{pool} {option}"
        );
    }
    *declarator.donation.write().unwrap() = "1.5".parse().unwrap();
    assert_eq!(
        session
            .receive(
                &mut allocate(&format!("{miner},donation=7.25"), 12),
                &declarator,
                &NO_CONTEXT,
                now
            )
            .err(),
        Some(crate::stratum_v2::payout::DONATION_OPTION_ERROR.into())
    );
    let outputs = parse_outputs(success.coinbase_outputs.as_ref()).unwrap();
    assert_eq!(outputs.len(), 3);
    assert!(outputs.iter().all(|(value, _)| *value == 0));
    assert!(matches!(
        declarator.redeem(success.mining_job_token.as_ref(), &miner, now),
        Ok(Custom::CoinbaseOnly(_))
    ));
    // The chosen-donation token at 0% above is not redeemed here.
    session.close(&declarator);
    assert!(session
        .receive(
            &mut allocate("not-an-address", 10),
            &declarator,
            &NO_CONTEXT,
            now
        )
        .is_err());
    let mut busy = DeclaratorSession::new(&declarator);
    busy.receive(&mut setup(0), &declarator, &NO_CONTEXT, now)
        .unwrap();
    busy.receive(
        &mut negotiate(vec![LARGE_TEMPLATES]),
        &declarator,
        &NO_CONTEXT,
        now,
    )
    .unwrap();
    for request in 0..20 {
        let reply = busy
            .receive(
                &mut allocate(&miner, request),
                &declarator,
                &NO_CONTEXT,
                now,
            )
            .unwrap();
        assert!(reply.not_before.is_none());
    }
    let reply = busy
        .receive(&mut allocate(&miner, 20), &declarator, &NO_CONTEXT, now)
        .unwrap();
    assert_eq!(reply.not_before, Some(now + Duration::from_secs(60)));
    busy.close(&declarator);
    assert!(declarator.book.lock().unwrap().is_empty());
}

// What: a Full-Template pool refuses a Coinbase-only client with
// unsupported-feature-flags and flags 1 (DECLARE_TX_DATA), and closes the
// connection (CO-01); a pool accepting both takes either; an undefined bit
// is refused and echoed; tokens from a Full-Template connection say so.
// Look here if: AcceptJd or the JD setup changes.
#[test]
fn the_accepted_modes_decide_the_setup() {
    let now = Instant::now();
    let answer = |accept, flags| {
        let declarator = declarator_accepting(accept);
        let mut session = DeclaratorSession::new(&declarator);
        let mut reply = session
            .receive(&mut setup(flags), &declarator, &NO_CONTEXT, now)
            .unwrap();
        let frame = &mut reply.frames[0];
        if frame.header().msg_type() == common::MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS {
            assert!(!reply.close);
            return Ok(session.full_template());
        }
        assert!(reply.close);
        let error: SetupConnectionError = binary_sv2::from_bytes(frame.payload()).unwrap();
        Err((
            String::from_utf8(error.error_code.as_ref().to_vec()).unwrap(),
            error.flags,
        ))
    };
    assert_eq!(
        answer(AcceptJd::FullTemplate, 0),
        Err(("unsupported-feature-flags".into(), 1))
    );
    assert_eq!(answer(AcceptJd::FullTemplate, 1), Ok(true));
    assert_eq!(answer(AcceptJd::Both, 0), Ok(false));
    assert_eq!(answer(AcceptJd::Both, 1), Ok(true));
    assert_eq!(
        answer(AcceptJd::Both, 0b101),
        Err(("unsupported-feature-flags".into(), 0b100))
    );
    let declarator = declarator_accepting(AcceptJd::Both);
    let (_, token, _) = full_session(&declarator, now);
    assert!(PxToken::decode(&token).unwrap().full_template);
    assert_eq!(
        declarator.redeem(&token, &payout(), now).err(),
        Some("job-not-yet-validated")
    );
}

// What: the pool's template has 2 of the client's 3 transactions: one
// ProvideMissingTransactions.Positions round (0x4C54 0x02, which every
// Full-Template session is asked with) asks for the third by its position, the
// client's answer is checked, the node checks the whole block once (a
// provided transaction), and Success carries a declared PX token whose job
// holds the 3 transactions. On the same parent, the next declaration finds
// the third among the provided ones and is not checked again within the
// minute; a minute later it is, and at once on a new parent.
// Look here if: DeclareMiningJob, the missing transactions or the validator
// cadence change.
#[test]
fn session_full_template_flow() {
    let node = Arc::new(FakeNode::default());
    let declarator = declarator_accepting(AcceptJd::FullTemplate).with_validator(node.clone());
    assert_eq!(declarator.validator_kind(), "test");
    let now = Instant::now();
    let (mut session, token1, scripts) = full_session(&declarator, now);
    let pool = Arc::new(context(2));
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let txids = ids(1..=3);
    let parts = coinbase_parts(pool.height, &scripts);
    let mut reply = session
        .receive(
            &mut declare_frame(7, &token1, pool.version, &parts, &txids),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert_eq!((reply.missing_rounds, reply.declared), (1, 0));
    let third = txids.iter().position(|id| *id == tx(3).0).unwrap() as u32;
    assert_eq!(asked(&mut reply), Some(vec![third]));
    assert!(node.blocks.lock().unwrap().is_empty());
    let mut reply = session
        .receive(
            &mut provide_frame(7, &[tx(3).1]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert_eq!((reply.declared, reply.validations), (1, 1));
    let declared = declared_token(&mut reply);
    let decoded = PxToken::decode(&declared).unwrap();
    assert!(decoded.declared && decoded.full_template);
    let checked: Block = consensus::deserialize(&node.blocks.lock().unwrap()[0]).unwrap();
    assert_eq!(checked.txdata.len(), 4);
    assert!(checked.check_merkle_root());
    match declarator.redeem(&declared, &payout(), now) {
        Ok(Custom::Declared(job)) => {
            assert_eq!(job.template.transaction_ids(), txids.as_slice());
            assert_eq!(job.shape.extranonce_len(), 32);
        }
        _ => panic!("the declared job"),
    }
    let mut again = |id, at| {
        let (token, _) = new_token(&mut session, &declarator, at);
        session
            .receive(
                &mut declare_frame(id, &token, pool.version, &parts, &txids),
                &declarator,
                &current,
                at,
            )
            .unwrap()
    };
    let reply = again(8, now + Duration::from_secs(1));
    assert_eq!(
        (reply.missing_rounds, reply.validations, reply.declared),
        (0, 0, 1),
        "the provided transaction is known now; checked within the minute"
    );
    let reply = again(9, now + FULL_CHECK_EVERY);
    assert_eq!((reply.validations, reply.declared), (1, 1));
    let mut raw = rpc_template();
    raw["previousblockhash"] = serde_json::json!("cd".repeat(32));
    let next = Arc::new(BchTemplate::from_rpc(&raw).unwrap());
    let recent = [pool.clone()];
    let moved = Context {
        current: Some(&next),
        recent: &recent,
    };
    let (token, _) = new_token(&mut session, &declarator, now);
    let reply = session
        .receive(
            &mut declare_frame(10, &token, next.version, &parts, &txids),
            &declarator,
            &moved,
            now + FULL_CHECK_EVERY,
        )
        .unwrap();
    assert_eq!(
        (reply.missing_rounds, reply.validations, reply.declared),
        (0, 1, 1),
        "a new parent is checked at once; its transactions come from recent templates"
    );
}

// What: an SRI-shaped Full-Template declaration (BIP141's marker, flag and
// one 32-byte witness item, and a zero-value witness-commitment OP_RETURN as
// SRI's factory may add) is declared: the pool's node checks a block whose
// coinbase has no witness, keeps the OP_RETURN, and whose merkle root holds;
// the declared job rebuilds the same coinbase.
// Look here if: CoinbaseShape's BIP141 strip or the payout rule changes.
#[test]
fn an_sri_shaped_declaration_is_checked_without_its_witness() {
    let node = Arc::new(FakeNode::default());
    let declarator = declarator_accepting(AcceptJd::FullTemplate).with_validator(node.clone());
    let now = Instant::now();
    let (mut session, token, scripts) = full_session(&declarator, now);
    let pool = Arc::new(context(1));
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let txids = ids(1..=1);
    let (prefix, suffix) = coinbase_parts(pool.height, &scripts);
    // SRI's shape: the marker and flag, a witness-commitment output worth
    // 0, and one 32-byte witness item before the locktime.
    let mut commitment = vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
    commitment.extend([0x5c; 32]);
    let mut outputs = parse_outputs(&suffix[4..suffix.len() - 4]).unwrap();
    outputs.push((0, commitment.clone()));
    let mut marked = prefix.clone();
    marked.splice(4..4, [0, 1]);
    let mut witnessed = u32::MAX.to_le_bytes().to_vec();
    witnessed.extend(serialize_outputs(&outputs));
    witnessed.extend([1, 32]);
    witnessed.extend([0; 32]);
    witnessed.extend(0u32.to_le_bytes());
    let mut reply = session
        .receive(
            &mut declare_frame(3, &token, pool.version, &(marked, witnessed), &txids),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert_eq!((reply.validations, reply.declared), (1, 1));
    let declared = declared_token(&mut reply);
    let checked: Block = consensus::deserialize(&node.blocks.lock().unwrap()[0]).unwrap();
    assert!(checked.check_merkle_root());
    let coinbase = &checked.txdata[0];
    assert!(coinbase.input[0].witness.is_empty());
    assert_eq!(
        coinbase.output.last().unwrap().script_pubkey.as_bytes(),
        commitment.as_slice()
    );
    match declarator.redeem(&declared, &payout(), now) {
        Ok(Custom::Declared(job)) => {
            assert_eq!(job.shape.prefix, prefix);
            assert_eq!(job.shape.outputs, outputs);
        }
        _ => panic!("the declared job"),
    }
}

// What: the node's refusals map as ckpool's do: "does not build on chain
// tip" is stale-chain-tip and any other reason invalid-job, both with the
// node's reason as details; a node that cannot be asked gives
// internal-error; a coinbase for the block before or after the pool's is
// stale-chain-tip, any other height invalid-coinbase-tx.
// Look here if: node_refusal or the height check changes.
#[test]
fn tip_races_become_stale_chain_tip_with_the_reason_in_details() {
    let node = Arc::new(FakeNode::default());
    let declarator = declarator_accepting(AcceptJd::FullTemplate).with_validator(node.clone());
    let now = Instant::now();
    let pool = Arc::new(context(2));
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let txids = ids(1..=2);
    let outcome = |verdict: Option<Verdict>, height: u32| {
        *node.verdict.lock().unwrap() = verdict;
        let (mut session, token, scripts) = full_session(&declarator, now);
        let mut reply = session
            .receive(
                &mut declare_frame(
                    1,
                    &token,
                    pool.version,
                    &coinbase_parts(height, &scripts),
                    &txids,
                ),
                &declarator,
                &current,
                now,
            )
            .unwrap();
        error(&mut reply)
    };
    let tip = "Invalid block: does not build on chain tip";
    assert_eq!(
        outcome(Some(Verdict::Invalid(tip.into())), pool.height),
        ("stale-chain-tip".into(), tip.into())
    );
    let spent = "Invalid block: bad-txns-inputs-missingorspent";
    assert_eq!(
        outcome(Some(Verdict::Invalid(spent.into())), pool.height),
        ("invalid-job".into(), spent.into())
    );
    assert_eq!(
        outcome(Some(Verdict::Unavailable), pool.height),
        ("internal-error".into(), "validation unavailable".into())
    );
    assert_eq!(
        outcome(None, pool.height + 1),
        ("stale-chain-tip".into(), "wrong height".into())
    );
    assert_eq!(
        outcome(None, pool.height + 5),
        ("invalid-coinbase-tx".into(), "wrong height".into())
    );
    assert_eq!(
        node_error(r#"rpc error: {"code":-32601,"message":"Method not found"}"#),
        Some((-32601, "Method not found".into()))
    );
    assert_eq!(node_error("connect: refused"), None);
}

// What: the pool never asks for anything until a declaration passes its
// checks: a coinbase short of the fee, transactions out of canonical order,
// a version outside the rolling bits, another connection's token and a
// 31st declaration in a minute are each refused; an answer that is not the
// transaction asked for is invalid-job; missing transactions that never
// come are missing-txs after 30 seconds; a Coinbase-only connection cannot
// declare.
// Look here if: the declaration checks change.
// The pool's check of declared leaves
// What: a Full-Template declaration whose output 0 is a token root is
// accepted when its excess_data discloses leaves paying the miner with the
// miner's donation and the pool's fee, and refused (invalid-coinbase-tx)
// when their fee slot is wrong or the leaves are missing.
// Look here if: `policy::check_leaves` or `declare` changes.
#[test]
fn a_declaration_with_a_wrong_fee_slot_is_refused() {
    use crate::stratum_v2::merge::{
        disclosure::Disclosure,
        set::{tests::test_set, AuxJob, LeafTerms},
        split::{Slot, Split},
    };
    let declarator = declarator_accepting(AcceptJd::FullTemplate);
    let now = Instant::now();
    let pool = Arc::new(context(2));
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let (mut session, _, scripts) = full_session(&declarator, now);
    // The pool's outputs: the miner, the fee (1%) and the donation (1%).
    let declare = |session: &mut DeclaratorSession, fee_bps: u16, leaves: bool| {
        let (token, _) = new_token(session, &declarator, now);
        let split = Split::new(
            Slot::new(100, &scripts[2]).unwrap(),
            Slot::new(fee_bps, &scripts[1]).unwrap(),
        );
        let job = AuxJob::build(
            &test_set(),
            &LeafTerms {
                payout: &scripts[0],
                split,
                plain_payout: &scripts[0],
            },
        );
        let (prefix, mut suffix) = coinbase_parts(pool.height, &scripts);
        // Output 0 before the pool's outputs: one more output.
        let mut with_root = suffix[..4].to_vec();
        with_root.push(suffix[4] + 1);
        with_root.extend(job.output);
        with_root.extend(&suffix[5..]);
        suffix = with_root;
        let excess = if leaves {
            Disclosure::from_job(&job).encode()
        } else {
            Vec::new()
        };
        session
            .receive(
                &mut declare_frame_with(
                    1,
                    &token,
                    pool.version,
                    &(prefix, suffix),
                    &ids(1..=2),
                    &excess,
                ),
                &declarator,
                &current,
                now,
            )
            .unwrap()
    };
    let mut reply = declare(&mut session, 50, true);
    let (code, details) = error(&mut reply);
    assert_eq!(code, "invalid-coinbase-tx");
    assert!(details.contains("pool's fee"), "{details}");
    let mut reply = declare(&mut session, 100, false);
    assert!(error(&mut reply).1.contains("needs its leaves"));
    // The right leaves pass the leaf check: the declaration goes on.
    let reply = declare(&mut session, 100, true);
    assert!(reply
        .frames
        .iter()
        .all(|frame| frame.header().msg_type() != MESSAGE_TYPE_DECLARE_MINING_JOB_ERROR));
}

#[test]
fn declarations_are_checked_before_anything_is_asked() {
    let declarator = declarator_accepting(AcceptJd::Both);
    let now = Instant::now();
    let pool = Arc::new(context(2));
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let (mut session, _, scripts) = full_session(&declarator, now);
    let parts = coinbase_parts(pool.height, &scripts);
    let mut refused = |version: u32, parts: &(Vec<u8>, Vec<u8>), txids: &[Hash]| {
        let (token, _) = new_token(&mut session, &declarator, now);
        let mut reply = session
            .receive(
                &mut declare_frame(1, &token, version, parts, txids),
                &declarator,
                &current,
                now,
            )
            .unwrap();
        error(&mut reply)
    };
    let mut cheap = scripts.clone();
    cheap.swap(1, 2);
    let (code, details) = refused(
        pool.version,
        &coinbase_parts(pool.height, &cheap),
        &ids(1..=2),
    );
    assert_eq!(code, "invalid-coinbase-tx");
    assert!(details.contains("needs at least"), "{details}");
    assert!(!details.contains("bchtest"));
    let mut backwards = ids(1..=2);
    backwards.reverse();
    assert_eq!(
        refused(pool.version, &parts, &backwards),
        (
            "invalid-job".into(),
            "transactions are not in canonical (CTOR) order".into()
        )
    );
    assert_eq!(
        refused(pool.version ^ 1, &parts, &ids(1..=2)).0,
        "invalid-job"
    );
    let (mut other, foreign, _) = full_session(&declarator, now);
    let mut reply = session
        .receive(
            &mut declare_frame(2, &foreign, pool.version, &parts, &ids(1..=2)),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert_eq!(error(&mut reply).0, "invalid-mining-job-token");
    let (token, _) = new_token(&mut other, &declarator, now);
    let reply = other
        .receive(
            &mut declare_frame(3, &token, pool.version, &parts, &ids(1..=3)),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert_eq!(reply.missing_rounds, 1);
    let mut reply = other
        .receive(
            &mut provide_frame(3, &[tx(4).1]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert_eq!(
        error(&mut reply),
        (
            "invalid-job".into(),
            "a provided transaction is not the one asked for".into()
        )
    );
    let (token, _) = new_token(&mut other, &declarator, now);
    other
        .receive(
            &mut declare_frame(4, &token, pool.version, &parts, &ids(1..=5)),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert!(other
        .expire(now + Duration::from_secs(29))
        .unwrap()
        .frames
        .is_empty());
    let mut expired = other.expire(now + PENDING_EXPIRY).unwrap();
    assert_eq!(error(&mut expired).0, "missing-txs");
    let mut flood = full_setup(&declarator, now);
    for request in 0..DECLARATIONS_PER_MINUTE as u32 {
        let (token, _) = new_token(&mut flood, &declarator, now);
        let mut reply = flood
            .receive(
                &mut declare_frame(request, &token, pool.version, &parts, &ids(1..=2)),
                &declarator,
                &current,
                now,
            )
            .unwrap();
        declared_token(&mut reply);
    }
    let (token, _) = new_token(&mut flood, &declarator, now);
    let mut reply = flood
        .receive(
            &mut declare_frame(99, &token, pool.version, &parts, &ids(1..=2)),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert_eq!(
        error(&mut reply),
        (
            "invalid-job".into(),
            "more than 30 declarations a minute".into()
        )
    );
    let mut coinbase_only = DeclaratorSession::new(&declarator);
    coinbase_only
        .receive(&mut setup(0), &declarator, &NO_CONTEXT, now)
        .unwrap();
    coinbase_only
        .receive(
            &mut negotiate(vec![LARGE_TEMPLATES]),
            &declarator,
            &NO_CONTEXT,
            now,
        )
        .unwrap();
    let (token, _) = new_token(&mut coinbase_only, &declarator, now);
    assert!(coinbase_only
        .receive(
            &mut declare_frame(1, &token, pool.version, &parts, &ids(1..=2)),
            &declarator,
            &current,
            now,
        )
        .is_err());
}

// What: a PushSolution is matched to the declared job by proof of work: the
// coinbase rebuilt with the pushed extranonce on the job's parent and bits
// meets the target, and the whole block (the job's transactions) comes back
// for the journal; a solution on another parent is only counted.
// Look here if: PushSolution handling or DeclaredJob::solved changes.
#[test]
fn push_solution_finds_the_declared_job_by_proof_of_work() {
    let declarator = declarator_accepting(AcceptJd::FullTemplate);
    let now = Instant::now();
    let pool = Arc::new(context(2));
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let (mut session, token, scripts) = full_session(&declarator, now);
    let parts = coinbase_parts(pool.height, &scripts);
    let txids = ids(1..=2);
    let mut reply = session
        .receive(
            &mut declare_frame(1, &token, pool.version, &parts, &txids),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    declared_token(&mut reply);
    let extranonce = [0x42u8; 32];
    let mut coinbase = parts.0.clone();
    coinbase.extend(extranonce);
    coinbase.extend(&parts.1);
    let root = fold(double_sha256(&coinbase), pool.merkle_path());
    let header = |nonce: u32| {
        let mut header = pool.version.to_le_bytes().to_vec();
        header.extend(pool.previous_hash);
        header.extend(root);
        header.extend(pool.current_time.to_le_bytes());
        header.extend(pool.bits.to_le_bytes());
        header.extend(nonce.to_le_bytes());
        header
    };
    let nonce = (0..1_000)
        .find(|nonce| meets_target(&double_sha256(&header(*nonce)), &pool.target))
        .unwrap();
    let push = |prev_hash: Hash| {
        encoded(
            PushSolution {
                extranonce: extranonce.as_slice().try_into().unwrap(),
                prev_hash: (&prev_hash).into(),
                nonce,
                ntime: pool.current_time,
                nbits: pool.bits,
                version: pool.version,
            },
            MESSAGE_TYPE_PUSH_SOLUTION,
            false,
        )
        .unwrap()
    };
    let reply = session
        .receive(&mut push(pool.previous_hash), &declarator, &current, now)
        .unwrap();
    assert_eq!(reply.blocks.len(), 1);
    let pushed = &reply.blocks[0];
    assert_eq!(pushed.parent, pool.previous_hash);
    assert_eq!(pushed.height, pool.height);
    assert_eq!(pushed.hash, double_sha256(&header(nonce)));
    let block: Block = consensus::deserialize(&pushed.block).unwrap();
    assert_eq!(block.txdata.len(), 3);
    assert!(block.check_merkle_root());
    let reply = session
        .receive(&mut push([1; 32]), &declarator, &current, now)
        .unwrap();
    assert_eq!((reply.blocks.len(), reply.unmatched), (0, 1));
}

/// RequestExtensions for `requested`, as Knuth's client sends it.
fn negotiate(requested: Vec<u16>) -> SerializedFrame {
    RequestExtensions {
        request_id: 1,
        requested,
    }
    .frame()
    .unwrap()
}

/// RequestPayoutOutputs for `token` on `pool`'s template, with the
/// declaration's script head and an operator's name.
fn payout_request(request_id: u32, token: &[u8], pool: &BchTemplate) -> SerializedFrame {
    let mut head = height_script(pool.height);
    head.extend(b"jd");
    RequestPayoutOutputs {
        request_id,
        token: token.to_vec(),
        available_payout_value: pool.coinbase_value,
        height: pool.height,
        prev_hash: pool.previous_hash,
        nbits: pool.bits,
        coinbase_script_head: head,
        operator_name: "MyPool".into(),
        node_subversion: "/Bitcoin Cash Node:29.1.0(EB32.0)/".into(),
    }
    .frame()
    .unwrap()
}

/// The success or the error code an answer to RequestPayoutOutputs is.
fn payout_answer(
    responses: &mut JdResponses,
) -> Result<crate::stratum_v2::extensions::RequestPayoutOutputsSuccess, String> {
    use crate::stratum_v2::extensions::{
        REQUEST_PAYOUT_OUTPUTS_ERROR, REQUEST_PAYOUT_OUTPUTS_SUCCESS,
    };
    assert_eq!(responses.frames.len(), 1);
    let frame = &mut responses.frames[0];
    assert_eq!(frame.header().ext_type(), PAYOUT_OUTPUTS);
    match frame.header().msg_type() {
        REQUEST_PAYOUT_OUTPUTS_SUCCESS => {
            Ok(RequestPayoutOutputsSuccess::decode(frame.payload()).unwrap())
        }
        REQUEST_PAYOUT_OUTPUTS_ERROR => Err(RequestPayoutOutputsError::decode(frame.payload())
            .unwrap()
            .code),
        other => panic!("message {other}"),
    }
}

/// The coinbase prefix and suffix a client builds from a
/// RequestPayoutOutputs.Success: its coinbase prefix, then a 32-byte
/// extranonce.
fn exact_parts(
    success: &crate::stratum_v2::extensions::RequestPayoutOutputsSuccess,
) -> (Vec<u8>, Vec<u8>) {
    let head = &success.coinbase_prefix;
    let mut prefix = success.version.to_le_bytes().to_vec();
    prefix.push(1);
    prefix.extend([0; 32]);
    prefix.extend([0xff; 4]);
    prefix.push((head.len() + 32) as u8);
    prefix.extend(head);
    let mut suffix = success.sequence.to_le_bytes().to_vec();
    suffix.extend(&success.outputs);
    suffix.extend(success.locktime.to_le_bytes());
    (prefix, suffix)
}

// What: the negotiation on a JD session. A Full-Template session is
// granted BCH large templates (0x4C54) and Requested Payout Outputs
// (0x5052), in the order asked; so is a Coinbase-only one, where 0x4C54
// carries only its chunked outputs. A Full-Template request without 0x4C54,
// or a token request before any, gets RequestExtensions.Error requiring
// 0x4C54 and the connection closes. Before setup the negotiation ends the
// session; an unknown extension's frame is discarded; a frame of 0x5052
// before its grant, one of 0x4C54 or 0x5052 with the channel bit, a
// message only the pool sends, and a page or suffix chunk on Coinbase-only
// end it.
// Why: CHIP "Serving Bitcoin Cash" rule 2, "Handshake Rules" rule 5 and
// "Job Declaration Mode Granting Rules" (NEG-03, NEG-05, CO-02).
// Look here if: `DeclaratorSession::extension` changes.
#[test]
fn a_jd_session_requires_large_templates_and_grants_payout_outputs() {
    use crate::stratum_v2::extensions::{
        DeclareMiningJobCoinbaseSuffix, DeclareMiningJobTransactions, RequestExtensionsError,
        RequestExtensionsSuccess, REQUEST_EXTENSIONS_ERROR, WORKER_HASHRATE,
    };
    let declarator = declarator_accepting(AcceptJd::Both);
    let now = Instant::now();
    let pool = Arc::new(context(1));
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let set_up = |flags| {
        let mut session = DeclaratorSession::new(&declarator);
        session
            .receive(&mut setup(flags), &declarator, &NO_CONTEXT, now)
            .unwrap();
        session
    };
    let refusal = |reply: &mut JdResponses| {
        assert!(reply.close);
        assert_eq!(reply.frames.len(), 1);
        let frame = &mut reply.frames[0];
        assert_eq!(
            (frame.header().ext_type(), frame.header().msg_type()),
            (NEGOTIATION, REQUEST_EXTENSIONS_ERROR)
        );
        RequestExtensionsError::decode(frame.payload()).unwrap()
    };
    let mut early = DeclaratorSession::new(&declarator);
    assert!(early
        .receive(
            &mut negotiate(vec![PAYOUT_OUTPUTS]),
            &declarator,
            &NO_CONTEXT,
            now
        )
        .is_err());
    // Full-Template without 0x4C54: asked for something else, or not asked.
    let mut reply = set_up(1)
        .receive(
            &mut negotiate(vec![WORKER_HASHRATE, PAYOUT_OUTPUTS]),
            &declarator,
            &NO_CONTEXT,
            now,
        )
        .unwrap();
    assert_eq!(
        refusal(&mut reply),
        RequestExtensionsError {
            request_id: 1,
            unsupported: vec![WORKER_HASHRATE],
            required: vec![LARGE_TEMPLATES],
        }
    );
    let mut reply = set_up(1)
        .receive(&mut allocate(&payout(), 4), &declarator, &NO_CONTEXT, now)
        .unwrap();
    assert_eq!(
        refusal(&mut reply),
        RequestExtensionsError {
            request_id: 0,
            unsupported: Vec::new(),
            required: vec![LARGE_TEMPLATES],
        }
    );
    // An ungranted 0x5052 frame closes; an unknown extension's is dropped.
    let (_, token, _) = full_session(&declarator, now);
    assert!(set_up(1)
        .receive(
            &mut payout_request(3, &token, &pool),
            &declarator,
            &current,
            now,
        )
        .is_err());
    let mut full = set_up(1);
    let mut granted = full
        .receive(
            &mut negotiate(vec![WORKER_HASHRATE, LARGE_TEMPLATES, PAYOUT_OUTPUTS]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert!(!granted.close);
    assert_eq!(granted.frames[0].header().ext_type(), NEGOTIATION);
    assert_eq!(
        RequestExtensionsSuccess::decode(granted.frames[0].payload()),
        Some(RequestExtensionsSuccess {
            request_id: 1,
            supported: vec![LARGE_TEMPLATES, PAYOUT_OUTPUTS],
        })
    );
    let discarded = full
        .receive(
            &mut crate::stratum_v2::wire::extension_frame(0x0003, 0, false, &[1]).unwrap(),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert!(discarded.frames.is_empty() && !discarded.close);
    for extension in [PAYOUT_OUTPUTS, LARGE_TEMPLATES] {
        let mut session = full_setup(&declarator, now);
        session
            .receive(
                &mut negotiate(vec![PAYOUT_OUTPUTS]),
                &declarator,
                &current,
                now,
            )
            .unwrap();
        assert!(session
            .receive(
                &mut crate::stratum_v2::wire::extension_frame(extension, 0, true, &[1]).unwrap(),
                &declarator,
                &current,
                now,
            )
            .is_err());
    }
    assert!(full
        .receive(
            &mut PayoutOutputsStale.frame().unwrap(),
            &declarator,
            &current,
            now
        )
        .is_err());
    // Coinbase-only: both granted, then no pages or suffix chunks.
    let coinbase_only = || {
        let mut session = set_up(0);
        let mut answer = session
            .receive(
                &mut negotiate(vec![LARGE_TEMPLATES, PAYOUT_OUTPUTS]),
                &declarator,
                &NO_CONTEXT,
                now,
            )
            .unwrap();
        assert_eq!(
            RequestExtensionsSuccess::decode(answer.frames[0].payload()),
            Some(RequestExtensionsSuccess {
                request_id: 1,
                supported: vec![LARGE_TEMPLATES, PAYOUT_OUTPUTS],
            })
        );
        session
    };
    assert!(coinbase_only()
        .receive(
            &mut DeclareMiningJobTransactions {
                request_id: 1,
                txids: ids(1..=1),
            }
            .frame()
            .unwrap(),
            &declarator,
            &current,
            now,
        )
        .is_err());
    assert!(coinbase_only()
        .receive(
            &mut DeclareMiningJobCoinbaseSuffix {
                request_id: 1,
                chunk: vec![0; 70_000],
            }
            .frame()
            .unwrap(),
            &declarator,
            &current,
            now,
        )
        .is_err());
    // A Coinbase-only session without 0x4C54 is also refused (matching P2Pool #337).
    let mut plain = set_up(0);
    let reply = plain
        .receive(&mut allocate(&payout(), 5), &declarator, &NO_CONTEXT, now)
        .unwrap();
    assert!(reply.close);
    assert_eq!(reply.allocated, 0);
    assert_eq!(reply.frames[0].header().ext_type(), NEGOTIATION);
}

// What: a 0x5052 exchange. RequestPayoutOutputs for an allocated token on
// the pool's template is answered with EXACT_OUTPUTS, version 2, sequence
// 0xffffffff and lock time 0, and the token's rule's outputs (miner
// 306,281,250, fee 3,093,750, donation 3,125,000 at 1% and 1%) in the
// allocation's order and size. A Full-Template declaration built from them
// is accepted, and a Coinbase-only token's rule accepts them. Another
// height, parent or bits is stale-payout-outputs; an unknown or another
// session's token is invalid-mining-job-token. When the pool's donation
// changes, the session gets PayoutOutputsStale (once), tokens from before
// are stale, and a new token's outputs pay the new rate.
// Look here if: `DeclaratorSession::payout` or `poll` changes.
#[test]
fn requested_payout_outputs_pass_the_pools_own_check() {
    let declarator = declarator_accepting(AcceptJd::Both);
    let now = Instant::now();
    let (mut session, token, scripts) = full_session(&declarator, now);
    let pool = Arc::new(context(1));
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    session
        .receive(
            &mut negotiate(vec![LARGE_TEMPLATES, PAYOUT_OUTPUTS]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    let reservation = {
        let mut reply = session
            .receive(&mut allocate(&payout(), 2), &declarator, &NO_CONTEXT, now)
            .unwrap();
        let success: AllocateMiningJobTokenSuccess =
            binary_sv2::from_bytes(reply.frames[0].payload()).unwrap();
        success.coinbase_outputs.as_ref().len()
    };
    let success = payout_answer(
        &mut session
            .receive(
                &mut payout_request(4, &token, &pool),
                &declarator,
                &current,
                now,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        (success.request_id, success.flags, success.version),
        (4, EXACT_OUTPUTS, 2)
    );
    assert_eq!((success.sequence, success.locktime), (u32::MAX, 0));
    // A Pickaxe pool writes no coinbase tag: the prefix is the head asked
    // with, the names unread.
    assert_eq!(
        success.coinbase_prefix,
        [height_script(pool.height), b"jd".to_vec()].concat()
    );
    assert_eq!(success.outputs.len(), reservation);
    assert_eq!(
        parse_outputs(&success.outputs).unwrap(),
        [306_281_250, 3_093_750, 3_125_000]
            .into_iter()
            .zip(scripts.iter().cloned())
            .collect::<Vec<_>>()
    );
    // The token is not spent: the declaration built from the outputs is
    // accepted.
    let txids = ids(1..=1);
    let parts = exact_parts(&success);
    let mut declared = session
        .receive(
            &mut declare_frame(5, &token, pool.version, &parts, &txids),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    declared_token(&mut declared);
    // Coinbase-only: the token's own rule takes the same outputs.
    let mut coinbase_only = DeclaratorSession::new(&declarator);
    coinbase_only
        .receive(&mut setup(0), &declarator, &NO_CONTEXT, now)
        .unwrap();
    coinbase_only
        .receive(
            &mut negotiate(vec![LARGE_TEMPLATES, PAYOUT_OUTPUTS]),
            &declarator,
            &NO_CONTEXT,
            now,
        )
        .unwrap();
    let (allocated, _) = new_token(&mut coinbase_only, &declarator, now);
    let success = payout_answer(
        &mut coinbase_only
            .receive(
                &mut payout_request(6, &allocated, &pool),
                &declarator,
                &current,
                now,
            )
            .unwrap(),
    )
    .unwrap();
    match declarator.redeem(&allocated, &payout(), now) {
        Ok(Custom::CoinbaseOnly(rule)) => assert_eq!(
            rule.check(&parse_outputs(&success.outputs).unwrap()),
            Ok(pool.coinbase_value)
        ),
        _ => panic!("a Coinbase-only token"),
    }
    // Stale: another height, parent or bits; refused: unknown tokens.
    let (token, _) = new_token(&mut session, &declarator, now);
    let mut ask = |frame: &mut SerializedFrame| {
        payout_answer(&mut session.receive(frame, &declarator, &current, now).unwrap())
    };
    for change in 0..3 {
        let mut other = (*pool).clone();
        match change {
            0 => other.height += 1,
            1 => other.previous_hash = [9; 32],
            _ => other.bits ^= 1,
        }
        assert_eq!(
            ask(&mut payout_request(7, &token, &other)).unwrap_err(),
            STALE_PAYOUT_OUTPUTS
        );
    }
    let mut forged = token.clone();
    *forged.last_mut().unwrap() ^= 1;
    assert_eq!(
        ask(&mut payout_request(8, &forged, &pool)).unwrap_err(),
        "invalid-mining-job-token"
    );
    assert_eq!(
        ask(&mut payout_request(9, &allocated, &pool)).unwrap_err(),
        "invalid-mining-job-token",
        "another session's (and spent) token"
    );
    assert!(ask(&mut payout_request(10, &token, &pool)).is_ok());
    // The donation setting changes: one notice, then old tokens are stale
    // and new ones pay the new rate (no donation output at 0%).
    assert!(session.poll(&declarator).unwrap().frames.is_empty());
    *declarator.donation.write().unwrap() = BchDonation::try_from(0).unwrap();
    let notice = session.poll(&declarator).unwrap();
    assert_eq!(notice.frames.len(), 1);
    assert_eq!(
        notice.frames[0].as_bytes(),
        [0x52, 0x50, 0x03, 0x00, 0x00, 0x00]
    );
    assert!(session.poll(&declarator).unwrap().frames.is_empty());
    let mut ask = |frame: &mut SerializedFrame| {
        payout_answer(&mut session.receive(frame, &declarator, &current, now).unwrap())
    };
    assert_eq!(
        ask(&mut payout_request(11, &token, &pool)).unwrap_err(),
        STALE_PAYOUT_OUTPUTS
    );
    let (fresh, fresh_scripts) = new_token(&mut session, &declarator, now);
    assert_eq!(fresh_scripts.len(), 2);
    let success = payout_answer(
        &mut session
            .receive(
                &mut payout_request(12, &fresh, &pool),
                &declarator,
                &current,
                now,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        parse_outputs(&success.outputs).unwrap(),
        vec![
            (309_375_000, fresh_scripts[0].clone()),
            (3_125_000, fresh_scripts[1].clone())
        ]
    );
}

// What: BCH large templates (0x4C54) on a Full-Template session. A template
// of 65,537 transactions is declared as one DeclareMiningJob.Transactions
// page of 65,535 ids and a DeclareMiningJob carrying the last 2; the pool,
// missing two of them (one past position 65,535), asks with
// ProvideMissingTransactions.Positions (U32 positions in the whole list);
// a reply carrying only the first is taken and the rest asked for again;
// then the declaration is accepted with every id in order. The declared
// memory follows the pool's block size.
// Look here if: `DeclaratorSession::page`, `advance` or `provide` change.
#[test]
fn large_templates_are_paged_and_asked_for_by_u32_position() {
    use crate::stratum_v2::extensions::{
        ProvideMissingTransactionsPositions, PROVIDE_MISSING_TRANSACTIONS_POSITIONS,
    };
    const COUNT: u32 = 65_537;
    let declarator = declarator_accepting(AcceptJd::FullTemplate);
    let now = Instant::now();
    let (mut session, token, scripts) = full_session(&declarator, now);
    let txids = ids(1..=COUNT);
    let vouts: HashMap<Hash, u32> = (1..=COUNT).map(|vout| (tx(vout).0, vout)).collect();
    let missing = [vouts[&txids[7]], vouts[&txids[65_536]]];
    let mut raw = rpc_template();
    let mut txs: Vec<serde_json::Value> = (1..=COUNT)
        .filter(|nonce| !missing.contains(nonce))
        .map(transaction)
        .collect();
    txs.sort_by_key(|tx| tx["txid"].as_str().unwrap().to_owned());
    raw["transactions"] = serde_json::json!(txs);
    let pool = Arc::new(BchTemplate::from_rpc(&raw).unwrap());
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let page = DeclareMiningJobTransactions {
        request_id: 9,
        txids: txids[..SEQ_MAX].to_vec(),
    };
    let quiet = session
        .receive(&mut page.frame().unwrap(), &declarator, &current, now)
        .unwrap();
    assert!(quiet.frames.is_empty() && !quiet.close);
    let parts = coinbase_parts(pool.height, &scripts);
    let mut reply = session
        .receive(
            &mut declare_frame(9, &token, pool.version, &parts, &txids[SEQ_MAX..]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    let positions = |reply: &mut JdResponses| {
        let frame = &mut reply.frames[0];
        assert_eq!(frame.header().ext_type(), LARGE_TEMPLATES);
        assert_eq!(
            frame.header().msg_type(),
            PROVIDE_MISSING_TRANSACTIONS_POSITIONS
        );
        let ask = ProvideMissingTransactionsPositions::decode(frame.payload()).unwrap();
        assert_eq!(ask.request_id, 9);
        ask.positions
    };
    assert_eq!(positions(&mut reply), [7, 65_536]);
    let mut reply = session
        .receive(
            &mut provide_frame(9, &[tx(missing[0]).1]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert_eq!(positions(&mut reply), [65_536]);
    let mut reply = session
        .receive(
            &mut provide_frame(9, &[tx(missing[1]).1]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    let declared = declared_token(&mut reply);
    match declarator.redeem(&declared, &payout(), now) {
        Ok(Custom::Declared(job)) => {
            assert_eq!(job.template.transaction_ids(), txids.as_slice());
        }
        _ => panic!("the declared job"),
    }
    // The declared memory follows the block size limit, with no fixed cap
    // above it.
    assert_eq!(declared_bytes_limit(32_000_000), DECLARED_BYTES_FLOOR);
    assert_eq!(declared_bytes_limit(256_000_000), 512_000_000);
}

/// A template like the pool's with none of the client's transactions, and
/// a block size limit of `size_limit` bytes.
fn empty_template(size_limit: u64) -> Arc<BchTemplate> {
    let mut raw = rpc_template();
    raw["sizelimit"] = serde_json::json!(size_limit);
    Arc::new(BchTemplate::from_rpc(&raw).unwrap())
}

/// The positions a ProvideMissingTransactions.Positions (0x4C54 0x02) asks
/// for, or `None` for any other answer.
fn asked(responses: &mut JdResponses) -> Option<Vec<u32>> {
    use crate::stratum_v2::extensions::{
        ProvideMissingTransactionsPositions, PROVIDE_MISSING_TRANSACTIONS_POSITIONS,
    };
    let frame = responses.frames.last_mut()?;
    if frame.header().ext_type() != LARGE_TEMPLATES
        || frame.header().msg_type() != PROVIDE_MISSING_TRANSACTIONS_POSITIONS
    {
        return None;
    }
    Some(
        ProvideMissingTransactionsPositions::decode(frame.payload())
            .unwrap()
            .positions,
    )
}

// What: a declaration of 40,000 transactions the pool's node has none of is
// asked for until every one has arrived, with no count of rounds: all
// 40,000 at once in ProvideMissingTransactions.Positions, the client
// answering 15,000 at a time (3 requests). Each reply restarts the
// 30-second wait, so requests 2 s apart do not expire. A reply with no
// transaction is refused, so every round makes progress. A list of
// floor(size_limit / 65) ids is taken; one more closes the connection
// before anything is asked, in the DeclareMiningJob or in a page.
// Why: CHIP "0x01" rule 3 and "0x02" rule 3 (JD-04, JD-06).
// Look here if: `advance`, `provide`, `expire` or `chunks::Pages` change.
#[test]
fn every_missing_transaction_is_asked_for_until_the_declaration_is_complete() {
    use crate::stratum_v2::extensions::DeclareMiningJobTransactions;
    const COUNT: u32 = 40_000;
    let txids = ids(1..=COUNT);
    let by_id: HashMap<Hash, Vec<u8>> = (1..=COUNT).map(tx).collect();
    let pool = empty_template(64_000_000);
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let declarator = declarator_accepting(AcceptJd::FullTemplate);
    let mut at = Instant::now();
    let (mut session, token, scripts) = full_session(&declarator, at);
    let parts = coinbase_parts(pool.height, &scripts);
    let mut reply = session
        .receive(
            &mut declare_frame(5, &token, pool.version, &parts, &txids),
            &declarator,
            &current,
            at,
        )
        .unwrap();
    let mut asked_for = Vec::new();
    while let Some(positions) = asked(&mut reply) {
        asked_for.push(positions.len());
        at += Duration::from_secs(2);
        assert!(session.expire(at).unwrap().frames.is_empty());
        let txs: Vec<Vec<u8>> = positions
            .iter()
            .take(15_000)
            .map(|position| by_id[&txids[*position as usize]].clone())
            .collect();
        reply = session
            .receive(&mut provide_frame(5, &txs), &declarator, &current, at)
            .unwrap();
    }
    assert_eq!(asked_for, [40_000, 25_000, 10_000]);
    let declared = declared_token(&mut reply);
    match declarator.redeem(&declared, &payout(), at) {
        Ok(Custom::Declared(job)) => {
            assert_eq!(job.template.transaction_ids(), txids.as_slice());
        }
        _ => panic!("the declared job"),
    }
    let (token, _) = new_token(&mut session, &declarator, at);
    let mut reply = session
        .receive(
            &mut declare_frame(6, &token, pool.version, &parts, &ids([COUNT + 1])),
            &declarator,
            &current,
            at,
        )
        .unwrap();
    assert_eq!(asked(&mut reply).map(|positions| positions.len()), Some(1));
    let mut reply = session
        .receive(&mut provide_frame(6, &[]), &declarator, &current, at)
        .unwrap();
    assert_eq!(error(&mut reply).0, "invalid-job");
    // A block of 65,000 bytes holds at most 1,000 transactions. A new pool,
    // whose node has none of the transactions provided above.
    let declarator = declarator_accepting(AcceptJd::FullTemplate);
    let small = empty_template(65 * 1_000);
    let small_context = Context {
        current: Some(&small),
        recent: &[],
    };
    let now = Instant::now();
    let small_parts = coinbase_parts(small.height, &scripts);
    let (mut session, token, _) = full_session(&declarator, now);
    let mut reply = session
        .receive(
            &mut declare_frame(7, &token, small.version, &small_parts, &txids[..1_000]),
            &declarator,
            &small_context,
            now,
        )
        .unwrap();
    assert_eq!(
        asked(&mut reply).map(|positions| positions.len()),
        Some(1_000)
    );
    let (mut session, token, _) = full_session(&declarator, now);
    assert!(session
        .receive(
            &mut declare_frame(8, &token, small.version, &small_parts, &txids[..1_001]),
            &declarator,
            &small_context,
            now,
        )
        .is_err());
    // In pages: 1,000 ids, then one more in the DeclareMiningJob or a page.
    for in_page in [false, true] {
        let (mut session, token, _) = full_session(&declarator, now);
        session
            .receive(
                &mut DeclareMiningJobTransactions {
                    request_id: 9,
                    txids: txids[..1_000].to_vec(),
                }
                .frame()
                .unwrap(),
                &declarator,
                &small_context,
                now,
            )
            .unwrap();
        let more = DeclareMiningJobTransactions {
            request_id: 9,
            txids: txids[1_000..1_001].to_vec(),
        };
        let closed = if in_page {
            session.receive(&mut more.frame().unwrap(), &declarator, &small_context, now)
        } else {
            session.receive(
                &mut declare_frame(9, &token, small.version, &small_parts, &more.txids),
                &declarator,
                &small_context,
                now,
            )
        };
        assert!(closed.is_err(), "in a page: {in_page}");
    }
}

// What: the declared transaction memory is one count for every connection.
// A pending declaration holds its ids (32 bytes each) and the transactions
// revealed for it; one that would take the count past two blocks at the
// published template's size limit (at least 64 MiB) is refused
// internal-error. The count falls back when a declaration is accepted,
// expires or its session closes.
// Look here if: `Held` or `declared_bytes_limit` change.
#[test]
fn declared_transaction_memory_is_shared_and_given_back() {
    let declarator = declarator_accepting(AcceptJd::FullTemplate);
    let held = || declarator.held.load(Ordering::Relaxed);
    let now = Instant::now();
    let pool = empty_template(64_000_000);
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let (mut first, token, scripts) = full_session(&declarator, now);
    let parts = coinbase_parts(pool.height, &scripts);
    // Three transactions the pool has not seen, from `nonce` on.
    let declare = |session: &mut DeclaratorSession, id, token: &[u8], nonce| {
        let txids = ids(nonce..nonce + 3);
        session
            .receive(
                &mut declare_frame(id, token, pool.version, &parts, &txids),
                &declarator,
                &current,
                now,
            )
            .unwrap()
    };
    assert!(asked(&mut declare(&mut first, 1, &token, 1)).is_some());
    assert_eq!(held(), 3 * 32);
    // Other declarations fill the rest: one more is refused.
    let others = declared_bytes_limit(pool.size_limit) - held();
    assert_eq!(others + held(), 128_000_000);
    declarator.held.fetch_add(others, Ordering::Relaxed);
    let (mut second, token, _) = full_session(&declarator, now);
    assert_eq!(
        error(&mut declare(&mut second, 2, &token, 4)),
        (
            "internal-error".into(),
            "the pool holds as many declared transactions as it allows".into()
        )
    );
    declarator.held.fetch_sub(others, Ordering::Relaxed);
    assert_eq!(held(), 3 * 32);
    let txids = ids(1..4);
    let txs: Vec<Vec<u8>> = txids
        .iter()
        .map(|txid| (1..4).map(tx).find(|(id, _)| id == txid).unwrap().1)
        .collect();
    let mut reply = first
        .receive(&mut provide_frame(1, &txs), &declarator, &current, now)
        .unwrap();
    declared_token(&mut reply);
    assert_eq!(held(), 0, "accepted");
    let (token, _) = new_token(&mut second, &declarator, now);
    declare(&mut second, 3, &token, 7);
    assert_eq!(held(), 3 * 32);
    let mut expired = second.expire(now + PENDING_EXPIRY).unwrap();
    assert_eq!(error(&mut expired).0, "missing-txs");
    assert_eq!(held(), 0, "expired");
    let (token, _) = new_token(&mut first, &declarator, now);
    declare(&mut first, 4, &token, 10);
    assert_eq!(held(), 3 * 32);
    drop(first);
    assert_eq!(held(), 0, "its session closed");
}

/// `coinbase_parts` with zero-value OP_RETURN outputs after the pool's that
/// make the suffix exactly `size` bytes. Each script stays within the
/// pool's 10,000-byte output script bound: whole 9,000-byte fillers, then
/// one that makes up the rest (a script under 253 bytes has a one-byte
/// length, a longer one three).
fn padded_parts(height: u32, scripts: &[Vec<u8>], size: usize) -> (Vec<u8>, Vec<u8>) {
    let (prefix, _) = coinbase_parts(height, scripts);
    let paid: Vec<(u64, Vec<u8>)> = [306_281_250, 3_093_750, 3_125_000]
        .into_iter()
        .zip(scripts.iter().cloned())
        .collect();
    let suffix = |fillers: &[usize]| {
        let mut outputs = paid.clone();
        for filler in fillers {
            let mut script = vec![0x6a];
            script.resize(*filler, 0);
            outputs.push((0, script));
        }
        let mut suffix = u32::MAX.to_le_bytes().to_vec();
        suffix.extend(serialize_outputs(&outputs));
        suffix.extend(0u32.to_le_bytes());
        suffix
    };
    let mut fillers = Vec::new();
    while size - suffix(&fillers).len() > 9_011 + 300 {
        fillers.push(9_000);
    }
    if (262..=263).contains(&(size - suffix(&fillers).len())) {
        fillers.push(100);
    }
    let room = size - suffix(&fillers).len();
    let suffix = [room.saturating_sub(9), room.saturating_sub(11)]
        .into_iter()
        .filter(|last| *last > 0)
        .map(|last| {
            let mut all = fillers.clone();
            all.push(last);
            suffix(&all)
        })
        .find(|suffix| suffix.len() == size)
        .expect("a filler for this size");
    (prefix, suffix)
}

/// DeclareMiningJob.CoinbaseSuffix chunk `chunk` of declaration `id`,
/// written by hand so an empty chunk, which the encoder refuses, can be
/// sent too.
fn suffix_chunk(id: u32, chunk: &[u8]) -> SerializedFrame {
    use crate::stratum_v2::{
        extensions::DECLARE_MINING_JOB_COINBASE_SUFFIX, wire::extension_frame,
    };
    let mut payload = id.to_le_bytes().to_vec();
    payload.extend_from_slice(&(chunk.len() as u32).to_le_bytes()[..3]);
    payload.extend_from_slice(chunk);
    extension_frame(
        LARGE_TEMPLATES,
        DECLARE_MINING_JOB_COINBASE_SUFFIX,
        false,
        &payload,
    )
    .unwrap()
}

// What: 0x4C54 0x05 on a Full-Template session. A suffix of 65,535 bytes
// goes in the DeclareMiningJob alone; one of 65,536 as one chunk and an
// empty tail, rebuilt into the declared job. The whole coinbase (prefix,
// extranonce and suffix) of max_coinbase_size (1,000,000 bytes) is
// declared; one byte more closes the connection. An empty chunk, a chunk
// after its DeclareMiningJob, an 18th chunk (the cap is
// max(16, ceil(1,000,000 / 65,535) + 1) = 17) and a ninth pending request
// id, pages and chunks together, close it too.
// Why: CHIP "Chunking Rules" 1 to 8 and "0x05" (CB-01 to CB-03, CB-10,
// JD-05, JD-09).
// Look here if: `DeclaratorSession::suffix_chunk` or `rebuilt` change.
#[test]
fn declared_coinbase_suffixes_in_chunks_are_rebuilt_and_bounded() {
    use crate::stratum_v2::extensions::{
        DeclareMiningJobCoinbaseSuffix, DeclareMiningJobTransactions,
    };
    let declarator = declarator_accepting(AcceptJd::FullTemplate);
    let now = Instant::now();
    let pool = empty_template(64_000_000);
    assert_eq!(pool.limits(0).max_coinbase_size, 1_000_000);
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let declared_suffix = |session: &mut DeclaratorSession, id, suffix_size: usize| {
        let (token, scripts) = new_token(session, &declarator, now);
        let (prefix, suffix) = padded_parts(pool.height, &scripts, suffix_size);
        let (chunks, tail) = chunks::split(&suffix, DeclareMiningJobCoinbaseSuffix::HEAD);
        for chunk in &chunks {
            let quiet = session
                .receive(&mut suffix_chunk(id, chunk), &declarator, &current, now)
                .unwrap();
            assert!(quiet.frames.is_empty());
        }
        let reply = session.receive(
            &mut declare_frame(
                id,
                &token,
                pool.version,
                &(prefix.clone(), tail.to_vec()),
                &[],
            ),
            &declarator,
            &current,
            now,
        );
        (chunks.len(), prefix, suffix, reply)
    };
    let (mut session, _, _) = full_session(&declarator, now);
    for (size, count) in [(65_535, 0), (65_536, 1)] {
        let (chunks, _, suffix, reply) = declared_suffix(&mut session, size as u32, size);
        assert_eq!(chunks, count);
        let declared = declared_token(&mut reply.unwrap());
        match declarator.redeem(&declared, &payout(), now) {
            Ok(Custom::Declared(job)) => assert_eq!(job.shape.suffix, suffix),
            _ => panic!("the declared job"),
        }
    }
    // The whole coinbase at max_coinbase_size, then one byte over.
    let prefix_len = padded_parts(pool.height, &vec![vec![0x51]; 3], 70_000)
        .0
        .len();
    let most = 1_000_000 - prefix_len - 32;
    let (chunks, prefix, _, reply) = declared_suffix(&mut session, 20, most);
    assert_eq!((chunks, prefix.len()), (1, prefix_len));
    declared_token(&mut reply.unwrap());
    let (mut session, _, _) = full_session(&declarator, now);
    assert!(declared_suffix(&mut session, 21, most + 1).3.is_err());
    // Empty, late, past the count cap, a ninth pending request id.
    let (mut session, _, _) = full_session(&declarator, now);
    assert!(session
        .receive(&mut suffix_chunk(1, &[]), &declarator, &current, now)
        .is_err());
    let (mut session, _, _) = full_session(&declarator, now);
    declared_suffix(&mut session, 2, 70_000).3.unwrap();
    assert!(session
        .receive(&mut suffix_chunk(2, &[1]), &declarator, &current, now)
        .is_err());
    let (mut session, _, _) = full_session(&declarator, now);
    for _ in 0..17 {
        session
            .receive(&mut suffix_chunk(3, &[1]), &declarator, &current, now)
            .unwrap();
    }
    assert!(session
        .receive(&mut suffix_chunk(3, &[1]), &declarator, &current, now)
        .is_err());
    for ninth_is_a_page in [false, true] {
        let (mut session, _, _) = full_session(&declarator, now);
        for id in 0..4 {
            session
                .receive(&mut suffix_chunk(id, &[1]), &declarator, &current, now)
                .unwrap();
            let page = DeclareMiningJobTransactions {
                request_id: 10 + id,
                txids: ids([id + 1]),
            };
            session
                .receive(&mut page.frame().unwrap(), &declarator, &current, now)
                .unwrap();
        }
        // A page and a chunk of one request id are one pending id.
        session
            .receive(&mut suffix_chunk(10, &[1]), &declarator, &current, now)
            .unwrap();
        let mut ninth = if ninth_is_a_page {
            DeclareMiningJobTransactions {
                request_id: 99,
                txids: ids([9]),
            }
            .frame()
            .unwrap()
        } else {
            suffix_chunk(99, &[1])
        };
        assert!(session
            .receive(&mut ninth, &declarator, &current, now)
            .is_err());
    }
    // No template yet: nothing bounds a chunk, so it closes.
    let (mut session, _, _) = full_session(&declarator, now);
    assert!(session
        .receive(&mut suffix_chunk(1, &[1]), &declarator, &NO_CONTEXT, now)
        .is_err());
}

// What: outputs over 65,535 bytes go in chunks ahead of the message that
// ends them: PayoutOutputs.Chunk (0x5052 0x07) for a payout answer,
// AllocateMiningJobToken.CoinbaseOutputs (0x4C54 0x0A) for a token; 65,535
// bytes go whole. A connection without 0x4C54 is sent at most 65,535 bytes
// (payout-outputs-too-large past that); with it, at most max_coinbase_size.
// Why: CHIP "0x0A", "0x07 PayoutOutputs.Chunk" rules 1 and 4 (CB-06,
// CB-07).
// Look here if: `chunked`, `carries` or `sized` change.
#[test]
fn payout_outputs_over_the_core_field_go_in_chunks() {
    use crate::stratum_v2::extensions::{
        AllocateMiningJobTokenCoinbaseOutputs, PayoutOutputsChunk,
        ALLOCATE_MINING_JOB_TOKEN_COINBASE_OUTPUTS, PAYOUT_OUTPUTS_CHUNK,
    };
    for (size, chunk) in [
        (65_535, None),
        (65_536, Some(65_536)),
        (1_000_000, Some(1_000_000)),
    ] {
        let outputs = vec![7; size];
        let mut responses = JdResponses::default();
        let tail = chunked_outputs(3, &outputs, &mut responses).unwrap();
        assert_eq!(
            responses.frames.len(),
            usize::from(chunk.is_some()),
            "{size}"
        );
        for frame in &mut responses.frames {
            assert_eq!(
                (frame.header().ext_type(), frame.header().msg_type()),
                (PAYOUT_OUTPUTS, PAYOUT_OUTPUTS_CHUNK)
            );
            let sent = PayoutOutputsChunk::decode(frame.payload()).unwrap();
            assert_eq!((sent.request_id, Some(sent.chunk.len())), (3, chunk));
        }
        assert_eq!(tail.len(), size - chunk.unwrap_or(0));
        let mut responses = JdResponses::default();
        let tail = chunked(
            &outputs,
            AllocateMiningJobTokenCoinbaseOutputs::HEAD,
            |chunk| {
                AllocateMiningJobTokenCoinbaseOutputs {
                    request_id: 4,
                    chunk,
                }
                .frame()
            },
            &mut responses,
        )
        .unwrap();
        for frame in &mut responses.frames {
            assert_eq!(
                (frame.header().ext_type(), frame.header().msg_type()),
                (LARGE_TEMPLATES, ALLOCATE_MINING_JOB_TOKEN_COINBASE_OUTPUTS)
            );
        }
        assert_eq!(tail.len(), size - chunk.unwrap_or(0));
    }
    let declarator = declarator_accepting(AcceptJd::Both);
    let now = Instant::now();
    let pool = empty_template(64_000_000);
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let (mut large, _, _) = full_session(&declarator, now);
    large
        .receive(
            &mut negotiate(vec![PAYOUT_OUTPUTS]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    let mut plain = DeclaratorSession::new(&declarator);
    plain
        .receive(&mut setup(0), &declarator, &current, now)
        .unwrap();
    for (session, fits, over) in [(&large, 1_000_000, 1_000_001), (&plain, 65_535, 65_536)] {
        assert_eq!(
            session.sized(vec![0; fits]).map(|outputs| outputs.len()),
            Ok(fits)
        );
        assert_eq!(session.sized(vec![0; over]), Err(PAYOUT_OUTPUTS_TOO_LARGE));
    }
    assert!(plain.carries(&[0; 65_535]) && !plain.carries(&[0; 65_536]));
    assert!(large.carries(&[0; 65_536]));
}

/// VerifyPayoutOutputs for `token` on `pool`'s template, for `identity`.
fn verify_request(
    request_id: u32,
    token: &[u8],
    pool: &BchTemplate,
    identity: &str,
) -> SerializedFrame {
    let mut frame = payout_request(request_id, token, pool);
    let request = RequestPayoutOutputs::decode(frame.payload()).unwrap();
    VerifyPayoutOutputs {
        request,
        user_identifier: identity.into(),
    }
    .frame()
    .unwrap()
}

/// The success or error code a VerifyPayoutOutputs answer is.
fn verify_answer(responses: &mut JdResponses) -> Result<RequestPayoutOutputsSuccess, String> {
    use crate::stratum_v2::extensions::{
        VERIFY_PAYOUT_OUTPUTS_ERROR, VERIFY_PAYOUT_OUTPUTS_SUCCESS,
    };
    assert!(!responses.close);
    assert_eq!(responses.frames.len(), 1);
    let frame = &mut responses.frames[0];
    assert_eq!(frame.header().ext_type(), PAYOUT_OUTPUTS);
    match frame.header().msg_type() {
        VERIFY_PAYOUT_OUTPUTS_SUCCESS => Ok(VerifyPayoutOutputsSuccess::decode(frame.payload())
            .unwrap()
            .0),
        VERIFY_PAYOUT_OUTPUTS_ERROR => Err(VerifyPayoutOutputsError::decode(frame.payload())
            .unwrap()
            .0
            .code),
        other => panic!("message {other}"),
    }
}

// What: VerifyPayoutOutputs (0x5052 0x04) recomputes a token's outputs from
// the request alone (the PX v1 token's rates and the user identifier's
// payout), the same outputs RequestPayoutOutputs gave the token's holder.
// Four a second are answered; the fifth is verify-rate-limited and the
// connection stays; a second later one is answered again. An anchor one
// block below the pool's (a recent template) verifies; one that is not
// among its templates, or two blocks below, is unknown-anchor. A token
// that does not decode, or a declared one, is invalid-mining-job-token;
// height 0, a head without the height's push or over 23 bytes, and a user
// identifier that is not a payout address are invalid-request.
// Why: CHIP "Requested Payout Outputs", "Limits and Error Codes" rules 2
// and 3 (P2-01).
// Look here if: `DeclaratorSession::verify` changes.
#[test]
fn verify_payout_outputs_recomputes_them_within_its_limits() {
    let declarator = declarator_accepting(AcceptJd::Both);
    let now = Instant::now();
    let pool = Arc::new(context(1));
    let mut raw = rpc_template();
    raw["height"] = serde_json::json!(pool.height - 1);
    raw["previousblockhash"] = serde_json::json!("cd".repeat(32));
    let parent = Arc::new(BchTemplate::from_rpc(&raw).unwrap());
    raw["height"] = serde_json::json!(pool.height - 2);
    raw["previousblockhash"] = serde_json::json!("ef".repeat(32));
    let grandparent = Arc::new(BchTemplate::from_rpc(&raw).unwrap());
    let recent = [parent.clone(), grandparent.clone()];
    let current = Context {
        current: Some(&pool),
        recent: &recent,
    };
    let (mut session, token, _) = full_session(&declarator, now);
    session
        .receive(
            &mut negotiate(vec![LARGE_TEMPLATES, PAYOUT_OUTPUTS]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    let asked = payout_answer(
        &mut session
            .receive(
                &mut payout_request(1, &token, &pool),
                &declarator,
                &current,
                now,
            )
            .unwrap(),
    )
    .unwrap();
    // Another node verifies: a session of its own, the same answer.
    let mut verifier = DeclaratorSession::new(&declarator);
    verifier
        .receive(&mut setup(0), &declarator, &NO_CONTEXT, now)
        .unwrap();
    verifier
        .receive(
            &mut negotiate(vec![LARGE_TEMPLATES, PAYOUT_OUTPUTS]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    let mut at = now;
    let mut verify = |frame: &mut SerializedFrame, at: Instant| {
        verify_answer(&mut verifier.receive(frame, &declarator, &current, at).unwrap())
    };
    let verified = verify(&mut verify_request(2, &token, &pool, &payout()), at).unwrap();
    assert_eq!(verified.outputs, asked.outputs);
    assert_eq!(verified.request_id, 2);
    assert!(verify(&mut verify_request(3, &token, &parent, &payout()), at).is_ok());
    assert!(verify(&mut verify_request(4, &token, &pool, &payout()), at).is_ok());
    assert!(verify(&mut verify_request(5, &token, &pool, &payout()), at).is_ok());
    assert_eq!(
        verify(&mut verify_request(6, &token, &pool, &payout()), at).unwrap_err(),
        VERIFY_RATE_LIMITED
    );
    at += Duration::from_secs(1);
    assert_eq!(
        verify(&mut verify_request(7, &token, &grandparent, &payout()), at).unwrap_err(),
        UNKNOWN_ANCHOR
    );
    let mut elsewhere = (*pool).clone();
    elsewhere.previous_hash = [9; 32];
    assert_eq!(
        verify(&mut verify_request(8, &token, &elsewhere, &payout()), at).unwrap_err(),
        UNKNOWN_ANCHOR
    );
    let mut forged = token.clone();
    forged.truncate(3);
    assert_eq!(
        verify(&mut verify_request(9, &forged, &pool, &payout()), at).unwrap_err(),
        INVALID_MINING_JOB_TOKEN
    );
    at += Duration::from_secs(1);
    let declared = {
        let mut decoded = PxToken::decode(&token).unwrap();
        decoded.declared = true;
        decoded.encode().to_vec()
    };
    assert_eq!(
        verify(&mut verify_request(10, &declared, &pool, &payout()), at).unwrap_err(),
        INVALID_MINING_JOB_TOKEN
    );
    assert_eq!(
        verify(&mut verify_request(11, &token, &pool, "not-an-address"), at).unwrap_err(),
        INVALID_REQUEST
    );
    let request = |change: u8| {
        let mut frame = payout_request(12, &token, &pool);
        let mut request = RequestPayoutOutputs::decode(frame.payload()).unwrap();
        match change {
            0 => request.height = 0,
            1 => request.coinbase_script_head = b"jd".to_vec(),
            _ => request
                .coinbase_script_head
                .resize(MAX_COINBASE_SCRIPT_HEAD + 1, 0),
        }
        VerifyPayoutOutputs {
            request,
            user_identifier: payout(),
        }
        .frame()
        .unwrap()
    };
    assert_eq!(verify(&mut request(0), at).unwrap_err(), INVALID_REQUEST);
    at += Duration::from_secs(1);
    assert_eq!(verify(&mut request(1), at).unwrap_err(), INVALID_REQUEST);
    assert_eq!(verify(&mut request(2), at).unwrap_err(), INVALID_REQUEST);
    // A head of exactly 23 bytes is well formed.
    let mut frame = payout_request(13, &token, &pool);
    let mut longest = RequestPayoutOutputs::decode(frame.payload()).unwrap();
    longest
        .coinbase_script_head
        .resize(MAX_COINBASE_SCRIPT_HEAD, 0);
    assert!(verify(
        &mut VerifyPayoutOutputs {
            request: longest,
            user_identifier: payout(),
        }
        .frame()
        .unwrap(),
        at
    )
    .is_ok());
}

// What: a connection asks for payout outputs of at most 8 open tokens (ones
// the pool still holds for it unspent); asking again for one already open
// does not count; a ninth closes the connection.
// Why: CHIP "Requested Payout Outputs", "Limits and Error Codes" rule 1.
// Look here if: `DeclaratorSession::hold_token` changes.
#[test]
fn a_ninth_open_payout_token_closes_the_connection() {
    let declarator = declarator_accepting(AcceptJd::Both);
    let now = Instant::now();
    let pool = Arc::new(context(1));
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let mut session = DeclaratorSession::new(&declarator);
    session
        .receive(&mut setup(0), &declarator, &NO_CONTEXT, now)
        .unwrap();
    session
        .receive(
            &mut negotiate(vec![LARGE_TEMPLATES, PAYOUT_OUTPUTS]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    let tokens: Vec<Vec<u8>> = (0..9)
        .map(|_| new_token(&mut session, &declarator, now).0)
        .collect();
    for (id, token) in tokens[..8].iter().enumerate() {
        let mut reply = session
            .receive(
                &mut payout_request(id as u32, token, &pool),
                &declarator,
                &current,
                now,
            )
            .unwrap();
        assert!(payout_answer(&mut reply).is_ok());
    }
    let mut again = session
        .receive(
            &mut payout_request(8, &tokens[0], &pool),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert!(payout_answer(&mut again).is_ok());
    assert!(session
        .receive(
            &mut payout_request(9, &tokens[8], &pool),
            &declarator,
            &current,
            now
        )
        .is_err());
}

// What: on Coinbase-only a PushSolution is ignored (no block, nothing
// sent); a SetupConnection string, or a token request's identity, that is
// not printable ASCII closes the connection.
// Why: CHIP "Job Declaration Mode Granting Rules" (CO-05) and "STR0_255"
// (printable ASCII 0x20 to 0x7E).
// Look here if: Coinbase-only sessions submit blocks, or a client with a
// non-ASCII name is served.
#[test]
fn coinbase_only_push_solutions_are_ignored_and_strings_are_ascii() {
    let declarator = declarator_accepting(AcceptJd::Both);
    let now = Instant::now();
    let pool = Arc::new(context(1));
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let mut session = DeclaratorSession::new(&declarator);
    session
        .receive(&mut setup(0), &declarator, &NO_CONTEXT, now)
        .unwrap();
    let prev_hash = pool.previous_hash;
    let mut push = encoded(
        PushSolution {
            extranonce: [0u8; 8].as_slice().try_into().unwrap(),
            prev_hash: (&prev_hash).into(),
            nonce: 1,
            ntime: pool.current_time,
            nbits: pool.bits,
            version: pool.version,
        },
        MESSAGE_TYPE_PUSH_SOLUTION,
        false,
    )
    .unwrap();
    let reply = session
        .receive(&mut push, &declarator, &current, now)
        .unwrap();
    assert!(reply.frames.is_empty() && reply.blocks.is_empty() && !reply.close);
    assert_eq!(reply.unmatched, 0);
    let named = |vendor: &str| {
        encoded(
            SetupConnection {
                protocol: Protocol::JobDeclarationProtocol,
                min_version: 2,
                max_version: 2,
                flags: 0,
                endpoint_host: "pool.example".try_into().unwrap(),
                endpoint_port: 3336,
                vendor: vendor.try_into().unwrap(),
                hardware_version: "".try_into().unwrap(),
                firmware: "".try_into().unwrap(),
                device_id: "".try_into().unwrap(),
            },
            common::MESSAGE_TYPE_SETUP_CONNECTION,
            false,
        )
        .unwrap()
    };
    assert!(DeclaratorSession::new(&declarator)
        .receive(&mut named(" ~test~ "), &declarator, &NO_CONTEXT, now)
        .is_ok());
    for vendor in ["t\u{e9}st", "t\u{7f}", "t\u{1f}"] {
        assert!(
            DeclaratorSession::new(&declarator)
                .receive(&mut named(vendor), &declarator, &NO_CONTEXT, now)
                .is_err(),
            "{vendor:?}"
        );
    }
    let mut coinbase_only = DeclaratorSession::new(&declarator);
    coinbase_only
        .receive(&mut setup(0), &declarator, &NO_CONTEXT, now)
        .unwrap();
    coinbase_only
        .receive(
            &mut negotiate(vec![LARGE_TEMPLATES]),
            &declarator,
            &NO_CONTEXT,
            now,
        )
        .unwrap();
    assert!(coinbase_only
        .receive(
            &mut allocate(&format!("{}\u{e9}", payout()), 1),
            &declarator,
            &NO_CONTEXT,
            now
        )
        .is_err());
}
