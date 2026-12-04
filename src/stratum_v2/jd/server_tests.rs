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

/// A Full-Template session with one token.
fn full_session(
    declarator: &Declarator,
    now: Instant,
) -> (DeclaratorSession, Vec<u8>, Vec<Vec<u8>>) {
    let mut session = DeclaratorSession::new(declarator);
    session
        .receive(&mut setup(1), declarator, &NO_CONTEXT, now)
        .unwrap();
    assert!(session.full_template());
    let (token, scripts) = new_token(&mut session, declarator, now);
    (session, token, scripts)
}

/// `template_tests::transaction(nonce)`'s id and bytes.
fn tx(nonce: u32) -> (Hash, Vec<u8>) {
    let value = transaction(nonce);
    let mut id: Hash = hex::decode(value["txid"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    id.reverse();
    (id, hex::decode(value["data"].as_str().unwrap()).unwrap())
}

/// The ids of transactions `nonces`, in canonical order.
fn ids(nonces: impl IntoIterator<Item = u32>) -> Vec<Hash> {
    let mut ids: Vec<Hash> = nonces.into_iter().map(|nonce| tx(nonce).0).collect();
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
// missing-declare-tx-data-flag (flags 1), as SRI does; a pool accepting
// both takes either; an undefined bit is refused and echoed; tokens from a
// Full-Template connection say so.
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
            return Ok(session.full_template());
        }
        let error: SetupConnectionError = binary_sv2::from_bytes(frame.payload()).unwrap();
        Err((
            String::from_utf8(error.error_code.as_ref().to_vec()).unwrap(),
            error.flags,
        ))
    };
    assert_eq!(
        answer(AcceptJd::FullTemplate, 0),
        Err(("missing-declare-tx-data-flag".into(), 1))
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
// ProvideMissingTransactions round asks for the third by its position, the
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
    let ask: ProvideMissingTransactions =
        binary_sv2::from_bytes(reply.frames[0].payload()).unwrap();
    assert_eq!(ask.request_id, 7);
    let third = txids.iter().position(|id| *id == tx(3).0).unwrap() as u16;
    assert_eq!(
        ask.unknown_tx_position_list
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![third]
    );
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
    let mut flood = DeclaratorSession::new(&declarator);
    flood
        .receive(&mut setup(1), &declarator, &NO_CONTEXT, now)
        .unwrap();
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

// What: Knuth's negotiation on a JD session. A Full-Template session is
// granted Requested Payout Outputs (0x5052) and BCH large templates
// (0x4C54), in the order asked; a Coinbase-only one only 0x5052; a request
// for neither gets RequestExtensions.Error naming it. Before the grant a
// RequestPayoutOutputs is discarded; before setup the negotiation ends the
// session; an unknown extension's frame, or one with the channel bit, is
// discarded; once granted, a message only the pool sends breaks the
// protocol.
// Look here if: `DeclaratorSession::extension` changes.
#[test]
fn a_jd_session_grants_payout_outputs_and_large_templates() {
    use crate::stratum_v2::extensions::{
        RequestExtensionsError, RequestExtensionsSuccess, REQUEST_EXTENSIONS_ERROR, WORKER_HASHRATE,
    };
    let declarator = declarator_accepting(AcceptJd::Both);
    let now = Instant::now();
    let mut early = DeclaratorSession::new(&declarator);
    assert!(early
        .receive(
            &mut negotiate(vec![PAYOUT_OUTPUTS]),
            &declarator,
            &NO_CONTEXT,
            now
        )
        .is_err());
    let (mut full, token, _) = full_session(&declarator, now);
    let pool = Arc::new(context(1));
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    let mut discarded = full
        .receive(
            &mut payout_request(3, &token, &pool),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert!(discarded.frames.is_empty());
    let mut granted = full
        .receive(
            &mut negotiate(vec![WORKER_HASHRATE, LARGE_TEMPLATES, PAYOUT_OUTPUTS]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert_eq!(granted.frames[0].header().ext_type(), NEGOTIATION);
    assert_eq!(
        RequestExtensionsSuccess::decode(granted.frames[0].payload()),
        Some(RequestExtensionsSuccess {
            request_id: 1,
            supported: vec![LARGE_TEMPLATES, PAYOUT_OUTPUTS],
        })
    );
    discarded = full
        .receive(
            &mut crate::stratum_v2::wire::extension_frame(0x0003, 0, false, &[1]).unwrap(),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert!(discarded.frames.is_empty());
    discarded = full
        .receive(
            &mut crate::stratum_v2::wire::extension_frame(PAYOUT_OUTPUTS, 0, true, &[1]).unwrap(),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    assert!(discarded.frames.is_empty());
    assert!(full
        .receive(
            &mut PayoutOutputsStale.frame().unwrap(),
            &declarator,
            &current,
            now
        )
        .is_err());
    let mut coinbase_only = DeclaratorSession::new(&declarator);
    coinbase_only
        .receive(&mut setup(0), &declarator, &NO_CONTEXT, now)
        .unwrap();
    let mut answer = coinbase_only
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
            supported: vec![PAYOUT_OUTPUTS],
        })
    );
    let mut refused = coinbase_only
        .receive(
            &mut negotiate(vec![LARGE_TEMPLATES]),
            &declarator,
            &NO_CONTEXT,
            now,
        )
        .unwrap();
    assert_eq!(
        refused.frames[0].header().msg_type(),
        REQUEST_EXTENSIONS_ERROR
    );
    assert_eq!(
        RequestExtensionsError::decode(refused.frames[0].payload()),
        Some(RequestExtensionsError {
            request_id: 1,
            unsupported: vec![LARGE_TEMPLATES],
            required: Vec::new(),
        })
    );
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
            &mut negotiate(vec![PAYOUT_OUTPUTS]),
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
            &mut negotiate(vec![PAYOUT_OUTPUTS]),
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
// then the declaration is accepted with every id in order. Before the grant
// a page is discarded. The paged limit follows the pool's block size.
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
    let nonces: HashMap<Hash, u32> = (1..=COUNT).map(|nonce| (tx(nonce).0, nonce)).collect();
    let missing = [nonces[&txids[7]], nonces[&txids[65_536]]];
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
    let ignored = session
        .receive(&mut page.frame().unwrap(), &declarator, &current, now)
        .unwrap();
    assert!(ignored.frames.is_empty() && session.paging.is_none());
    session
        .receive(
            &mut negotiate(vec![LARGE_TEMPLATES]),
            &declarator,
            &current,
            now,
        )
        .unwrap();
    session
        .receive(&mut page.frame().unwrap(), &declarator, &current, now)
        .unwrap();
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
    // Both bounds follow the block size limit, with no fixed cap above it.
    assert_eq!(declared_limit(32_000_000), 492_307);
    assert_eq!(declared_limit(65 * 10_000_000), 10_000_000);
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

/// The positions a ProvideMissingTransactions asks for, or `None` for any
/// other answer.
fn asked(responses: &mut JdResponses) -> Option<Vec<u16>> {
    let frame = responses.frames.last_mut()?;
    if frame.header().ext_type() != 0
        || frame.header().msg_type() != MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS
    {
        return None;
    }
    let ask: ProvideMissingTransactions = binary_sv2::from_bytes(frame.payload()).unwrap();
    Some(ask.unknown_tx_position_list.iter().copied().collect())
}

// What: a declaration of 40,000 transactions the pool's node has none of is
// asked for until every one has arrived, with no count of rounds: without
// BCH large templates 2,048 at a time (20 requests), with them all 40,000 at
// once, the client answering 15,000 at a time (3 requests). Each reply
// restarts the 30-second wait, so 20 requests 2 s apart do not expire. With
// large templates a reply with no transaction is refused, so every round
// makes progress. A list past `size_limit / 65` ids is refused before
// anything is asked. Before, the 17th request was refused with missing-txs.
// Look here if: `advance`, `provide`, `expire` or `declared_limit` change.
#[test]
fn every_missing_transaction_is_asked_for_until_the_declaration_is_complete() {
    const COUNT: u32 = 40_000;
    let txids = ids(1..=COUNT);
    let by_id: HashMap<Hash, Vec<u8>> = (1..=COUNT).map(tx).collect();
    let pool = empty_template(64_000_000);
    let current = Context {
        current: Some(&pool),
        recent: &[],
    };
    for (large, answer, requests) in [(false, MISSING_PER_ROUND, 20), (true, 15_000, 3)] {
        let declarator = declarator_accepting(AcceptJd::FullTemplate);
        let mut at = Instant::now();
        let (mut session, token, scripts) = full_session(&declarator, at);
        if large {
            session
                .receive(
                    &mut negotiate(vec![LARGE_TEMPLATES]),
                    &declarator,
                    &current,
                    at,
                )
                .unwrap();
        }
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
                .take(answer)
                .map(|position| by_id[&txids[usize::from(*position)]].clone())
                .collect();
            reply = session
                .receive(&mut provide_frame(5, &txs), &declarator, &current, at)
                .unwrap();
        }
        assert_eq!(asked_for.len(), requests, "large templates: {large}");
        if large {
            assert_eq!(asked_for, [40_000, 25_000, 10_000]);
        } else {
            assert!(asked_for.iter().all(|count| *count <= MISSING_PER_ROUND));
        }
        let declared = declared_token(&mut reply);
        match declarator.redeem(&declared, &payout(), at) {
            Ok(Custom::Declared(job)) => {
                assert_eq!(job.template.transaction_ids(), txids.as_slice());
            }
            _ => panic!("the declared job"),
        }
        if large {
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
        }
    }
    // A block of 65,000 bytes holds at most 1,000 transactions.
    let small = empty_template(65 * 1_000);
    let declarator = declarator_accepting(AcceptJd::FullTemplate);
    let now = Instant::now();
    let (mut session, token, scripts) = full_session(&declarator, now);
    let mut reply = session
        .receive(
            &mut declare_frame(
                7,
                &token,
                small.version,
                &coinbase_parts(small.height, &scripts),
                &txids[..1_001],
            ),
            &declarator,
            &Context {
                current: Some(&small),
                recent: &[],
            },
            now,
        )
        .unwrap();
    assert_eq!(
        error(&mut reply),
        (
            "invalid-job".into(),
            "more transactions than a block of this pool's size can hold".into()
        )
    );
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
