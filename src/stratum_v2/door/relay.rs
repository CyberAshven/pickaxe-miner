//! One SV2 connection at the door, with the Pickaxe
//! donation mined as work.
//!
//! Each device channel opens at P2Pool under its miner's own identity (its
//! personal lane) and, while the donation is above 0%, a second channel
//! under the donation's identity (its donation lane), on the same link.
//! The device sees one channel: the door gives it one lane's jobs at a
//! time, with that lane's extranonce prefix moved into the coinbase part,
//! maps its job ids and shares back to the lane they came from, and
//! switches lanes by the SV1 adapter's rule (`WorkAllocation::
//! pool_donation_work`, repaid by accepted work). Verdicts come back under
//! the device's own channel and sequence numbers. A standard channel gets
//! standard jobs on both lanes, its own of each extended job a pool sends
//! the group it put the lane in. When a device channel closes, or the
//! connection ends, its donation lane closes at the pool with it, and
//! nothing more goes either way on a closed lane.
//!
//! The device and the pool negotiate SV2 extensions with each other through
//! the door, which follows what was granted: a job's coinbase suffix chunks
//! (0x4C54 0x07) and its token leaves and proofs (0x4D4D) name the pool's
//! channel and job, so the door sends them on under the device's.

use super::super::{
    channel::MAX_ACTIVE_JOBS,
    chunks::{self, Sequences},
    coinbase_limit,
    extensions::{
        ungranted, ExtensionMessage, NewExtendedMiningJobCoinbaseSuffix, RequestExtensions,
        RequestExtensionsSuccess, LARGE_TEMPLATES, MERGE_DISCLOSURE, NEGOTIATION,
        NEW_EXTENDED_MINING_JOB_COINBASE_SUFFIX, REQUEST_EXTENSIONS, REQUEST_EXTENSIONS_SUCCESS,
    },
    merge::disclosure::{JOB_LEAVES, WIN_PROOF},
    own_donation::{charged, OwnDonation},
    payout::{effective_donation, is_donation},
    server::WorkSplit,
    sv1::{
        miner_login, p2pool_retry_identity, DonationRoute, MinerLogins, DONATION_REFUSALS,
        P2PKH_ONLY,
    },
    telemetry::{expected_hashes, ShareEvent},
    template::{double_sha256, fold, Hash, MAX_TX_SIZE},
    wire::{extension_frame, mining},
    work_allocation::WorkAllocation,
};
use crate::donation::bch::BchDonation;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
    time::Instant,
};
use stratum_core::{
    binary_sv2::{self, Sv2Option},
    codec_sv2::SerializedFrame,
    common_messages_sv2::MESSAGE_TYPE_SETUP_CONNECTION,
    mining_sv2::*,
    parsers_sv2::Mining,
};

/// Channel requests of one connection the pool has not answered yet.
pub(super) const MAX_OPENING: usize = 256;
/// Shares a lane waits on the pool's verdict for; the oldest goes first.
const MAX_PENDING: usize = 64;
/// Closed channels at the pool whose late frames the door still drops.
const MAX_CLOSED: usize = 256;

/// A frame for the pool or for the device.
pub(super) enum Out {
    Up(SerializedFrame),
    Down(SerializedFrame),
}

/// What the workers page learns from a step of the relay.
#[derive(Default)]
pub(super) struct Noted {
    /// The device's username, once its first miner channel opened.
    pub name: Option<String>,
    pub verdicts: Vec<ShareEvent>,
    pub work: WorkSplit,
    /// The miner's effective Pickaxe donation and their own Pickaxe's
    /// credit, while a miner channel is open.
    pub terms: Option<(BchDonation, BchDonation)>,
}

/// What a device asked its channel for, kept for its donation lane.
#[derive(Clone, Copy, Debug)]
struct OpenParams {
    standard: bool,
    nominal: f32,
    max_target: [u8; 32],
    min_extranonce: u16,
}

/// A channel request the door sent the pool, by the door's request id.
enum Request {
    /// The device's own, under its request id `id`.
    Device {
        id: u32,
        name: String,
        /// The identity the channel was asked for under, for the one
        /// retry a P2Pool node's refusal earns.
        identity: String,
        pays_donation: bool,
        open: OpenParams,
        /// The share-address retry was already asked.
        retried: bool,
    },
    /// The donation lane of the device channel `channel`.
    Donation { channel: u32, retried: bool },
}

/// A job as the pool sent it, kept for when the device mines its lane.
#[derive(Clone)]
struct Held {
    /// The NewExtendedMiningJob's or NewMiningJob's payload.
    payload: Vec<u8>,
    /// The start of its coinbase suffix, when that came ahead of the job in
    /// chunks (0x4C54 0x07); the payload has the rest.
    ahead: Arc<[u8]>,
    /// The payload of its JobLeaves (0x4D4D), once the pool sent it.
    leaves: Option<Vec<u8>>,
}

impl Held {
    /// The earliest time the pool takes on this job, when the job names one
    /// itself; a future job takes its parent's.
    fn ntime_start(&self, extended: bool) -> Result<Option<u32>, String> {
        let mut bytes = self.payload.clone();
        let start = if extended {
            let job: NewExtendedMiningJob =
                binary_sv2::from_bytes(&mut bytes).map_err(invalid("invalid mining job"))?;
            job.ntime_start.into_inner()
        } else {
            let job: NewMiningJob =
                binary_sv2::from_bytes(&mut bytes).map_err(invalid("invalid mining job"))?;
            job.ntime_start.into_inner()
        };
        Ok(start)
    }
}

/// One channel at the pool, as the door follows it.
struct Lane {
    channel: u32,
    group: u32,
    /// The pool's extranonce prefix: of an extended channel, the part
    /// before the miner's bytes; of a standard channel, its whole
    /// extranonce.
    prefix: Vec<u8>,
    size: usize,
    target: [u8; 32],
    /// Future jobs by the pool's job id.
    future: BTreeMap<u32, Held>,
    /// The parent in force.
    prev: Option<Vec<u8>>,
    /// The newest job on that parent: the pool's job id and the job.
    latest: Option<(u32, Held)>,
    /// The device's job ids of this lane's jobs it has, by the pool's.
    sent: BTreeMap<u32, u32>,
    /// The pool's and the device's ids of the lane's last jobs the device
    /// was given, oldest first: a win's proof can come after a new parent
    /// or a switch took the job out of `sent`.
    issued: VecDeque<(u32, u32)>,
    sequence: u32,
    pending: BTreeMap<u32, Pending>,
}

/// A share forwarded to the pool and waiting for its verdict.
struct Pending {
    /// The device's sequence number.
    down: u32,
    target: [u8; 32],
    /// The donation rate the share was mined under, and what the credit
    /// spared it (`own_donation::OwnDonation::record`).
    rate: BchDonation,
    forgone: u16,
}

enum Slot {
    Off,
    Requested,
    Open(Box<Lane>),
    /// The pool refused or broke the donation lane; the device mines its
    /// own.
    Unavailable,
}

/// A device channel: its own lane and the donation's.
struct Relayed {
    /// The device's extranonce size on an extended channel; `None` for a
    /// standard channel.
    extranonce: Option<usize>,
    personal: Lane,
    donation: Slot,
    /// The channel's login pays the donation's own address: a joining
    /// Pickaxe's donation channel, whose work is the connection's own
    /// donation. It gets no donation lane.
    pays_donation: bool,
    /// The longest coinbase the channel's login names; the donation lane's
    /// jobs go to the same device, so its login names it too.
    coinbase: Option<u32>,
    on_donation: bool,
    allocation: WorkAllocation,
    /// The device's job ids: lane (true: donation), the pool's job id and
    /// the target it was given at.
    jobs: BTreeMap<u32, (bool, u32, [u8; 32])>,
    next_job: u32,
    refusals: u32,
    open: OpenParams,
}

/// One relayed SV2 connection.
pub(super) struct Relay {
    miners: Option<MinerLogins>,
    /// The identity every channel opens under where `miners` is None: the
    /// upstream's `--upstream-user`, or the payout address, as the SV1
    /// adapter opens its own channels (`sv1::open`).
    identity: String,
    route: Option<DonationRoute>,
    requests: BTreeMap<u32, Request>,
    next_request: u32,
    channels: BTreeMap<u32, Relayed>,
    /// The connection's donation choice, fixed by its first miner channel.
    choice: Option<Option<BchDonation>>,
    own: OwnDonation,
    named: bool,
    /// The pool's channels of this connection that closed, whose late
    /// frames go nowhere.
    closed: BTreeSet<u32>,
    /// The extensions the device asked for, and those of them the pool
    /// granted.
    asked: BTreeSet<u16>,
    granted: BTreeSet<u16>,
    /// Coinbase suffix chunks (0x4C54 0x07) whose job has not come yet, by
    /// the pool's channel (or group) and job id: no cap on open sequences,
    /// stale ones are dropped (CHIP "Chunking Rules" rule 9).
    suffixes: Sequences<(u32, u32)>,
    pub(super) noted: Noted,
}

fn invalid(what: &'static str) -> impl FnOnce(binary_sv2::Error) -> String {
    move |_| what.to_owned()
}

impl Lane {
    fn new(channel: u32, group: u32, prefix: &[u8], size: usize, target: &[u8]) -> Self {
        Self {
            channel,
            group,
            prefix: prefix.to_vec(),
            size,
            target: target.try_into().unwrap_or([0xff; 32]),
            future: BTreeMap::new(),
            prev: None,
            latest: None,
            sent: BTreeMap::new(),
            issued: VecDeque::new(),
            sequence: 0,
            pending: BTreeMap::new(),
        }
    }

    fn addressed(&self, channel: u32) -> bool {
        self.channel == channel || (self.group != 0 && self.group == channel)
    }

    /// The lane's job `pool_job`, in force or waiting for its parent.
    fn held_mut(&mut self, pool_job: u32) -> Option<&mut Held> {
        match &mut self.latest {
            Some((latest, held)) if *latest == pool_job => Some(held),
            _ => self.future.get_mut(&pool_job),
        }
    }

    // A standard channel in a P2Pool group
    // What: a pool may put standard channels in a group channel and send
    // the group extended jobs (SV2 does, for a connection that does not
    // require standard jobs). Each standard lane takes its own standard job
    // of each: the pool's job id, version and start time, and the merkle
    // root of the coinbase around the lane's own extranonce prefix, the one
    // the pool checks that channel's shares against.
    // Why: the device sees one standard channel outside any group, and its
    // two lanes (its own and the donation's) have different prefixes.
    // Look here if: a standard-channel device at the door gets no work, or
    // its shares are refused at P2Pool.
    /// This standard lane's job of the extended job `payload` sent to its
    /// group (`ahead`: the chunks of its suffix), as the pool would send it
    /// to the lane alone.
    fn standard_job(&self, payload: &[u8], ahead: &[u8]) -> Result<Vec<u8>, String> {
        let mut bytes = payload.to_vec();
        let job: NewExtendedMiningJob =
            binary_sv2::from_bytes(&mut bytes).map_err(invalid("invalid mining job"))?;
        let mut coinbase = job.coinbase_tx_prefix.as_ref().to_vec();
        coinbase.extend(&self.prefix);
        coinbase.extend(ahead);
        coinbase.extend(job.coinbase_tx_suffix.as_ref());
        let path = job
            .merkle_path
            .iter()
            .map(|hash| Hash::try_from(hash.as_ref()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "invalid merkle path")?;
        let root = fold(double_sha256(&coinbase), &path);
        let mut standard = mining(Mining::NewMiningJob(NewMiningJob {
            channel_id: self.channel,
            job_id: job.job_id,
            ntime_start: job.ntime_start,
            version: job.version,
            merkle_root: (&root).into(),
        }))?;
        Ok(standard.payload().to_vec())
    }
}

impl Relayed {
    fn lane(&self, donation: bool) -> Option<&Lane> {
        match (donation, &self.donation) {
            (false, _) => Some(&self.personal),
            (true, Slot::Open(lane)) => Some(lane),
            _ => None,
        }
    }

    fn lane_mut(&mut self, donation: bool) -> Option<&mut Lane> {
        match (donation, &mut self.donation) {
            (false, _) => Some(&mut self.personal),
            (true, Slot::Open(lane)) => Some(lane),
            _ => None,
        }
    }

    // A large coinbase through the door
    // What: a job whose coinbase suffix is over 65,535 bytes goes to the
    // device as the pool sent it: chunks (0x4C54 0x07), then the job with
    // the rest, all under the device's channel and the door's job id. The
    // pool's chunks are kept with the job, so a device that moves to the
    // lane later gets them too, and one that mines the other lane gets none.
    // The job's token leaves (0x4D4D) follow it the same way.
    // Why: CHIP-2026-12, "0x07 NewExtendedMiningJob.CoinbaseSuffix" rule 1:
    // chunks go by (channel, job id), and the door changes both. Chunks
    // passed on as they came named a job the device never got, so it hashed
    // a coinbase without them.
    // Look here if: a device's shares are refused once P2Pool pays many
    // miners in one coinbase, or it gets chunks or leaves of an unknown job.
    /// The device's frames of `lane`'s job `held`, under a new job id, with
    /// the pool's extranonce prefix (and any padding) in the coinbase part;
    /// a future job when `future`.
    fn job_out(
        &mut self,
        down: u32,
        donation: bool,
        held: &Held,
        future: bool,
    ) -> Result<Vec<Out>, String> {
        let (prefix, pad, target) = {
            let lane = self.lane(donation).ok_or("unknown lane")?;
            let pad = self
                .extranonce
                .map_or(0, |size| lane.size.saturating_sub(size));
            (lane.prefix.clone(), pad, lane.target)
        };
        self.next_job = self.next_job.wrapping_add(1).max(1);
        let job_id = self.next_job;
        let mut out = Vec::new();
        let mut bytes = held.payload.clone();
        let (frame, pool_job) = match self.extranonce {
            Some(_) => {
                let mut job: NewExtendedMiningJob =
                    binary_sv2::from_bytes(&mut bytes).map_err(invalid("invalid mining job"))?;
                let pool_job = job.job_id;
                let mut coinbase = job.coinbase_tx_prefix.as_ref().to_vec();
                coinbase.extend(&prefix);
                coinbase.resize(coinbase.len() + pad, 0);
                job.coinbase_tx_prefix = coinbase
                    .as_slice()
                    .try_into()
                    .map_err(invalid("invalid coinbase"))?;
                let suffix = [&held.ahead[..], job.coinbase_tx_suffix.as_ref()].concat();
                let (chunks, tail) =
                    chunks::split(&suffix, NewExtendedMiningJobCoinbaseSuffix::HEAD);
                for chunk in chunks {
                    out.push(Out::Down(
                        NewExtendedMiningJobCoinbaseSuffix {
                            channel_id: down,
                            job_id,
                            chunk: chunk.to_vec(),
                        }
                        .frame()?,
                    ));
                }
                job.coinbase_tx_suffix = tail.try_into().map_err(invalid("invalid coinbase"))?;
                job.channel_id = down;
                job.job_id = job_id;
                if future {
                    job.ntime_start = Sv2Option::new(None);
                }
                (mining(Mining::NewExtendedMiningJob(job))?, pool_job)
            }
            None => {
                let mut job: NewMiningJob =
                    binary_sv2::from_bytes(&mut bytes).map_err(invalid("invalid mining job"))?;
                let pool_job = job.job_id;
                job.channel_id = down;
                job.job_id = job_id;
                if future {
                    job.ntime_start = Sv2Option::new(None);
                }
                (mining(Mining::NewMiningJob(job))?, pool_job)
            }
        };
        self.jobs.insert(job_id, (donation, pool_job, target));
        while self.jobs.len() > 2 * MAX_ACTIVE_JOBS {
            self.jobs.pop_first();
        }
        if let Some(lane) = self.lane_mut(donation) {
            lane.sent.insert(pool_job, job_id);
            while lane.sent.len() > 2 * MAX_ACTIVE_JOBS {
                lane.sent.pop_first();
            }
            lane.issued.push_back((pool_job, job_id));
            while lane.issued.len() > 2 * MAX_ACTIVE_JOBS {
                lane.issued.pop_front();
            }
        }
        out.push(Out::Down(frame));
        if let Some(leaves) = &held.leaves {
            out.push(Self::disclosure_out(down, JOB_LEAVES, leaves, job_id)?);
        }
        Ok(out)
    }

    /// The pool's 0x4D4D message `payload` for the device's job `job_id`:
    /// both kinds start with the channel and the job id.
    fn disclosure_out(down: u32, kind: u8, payload: &[u8], job_id: u32) -> Result<Out, String> {
        let rest = payload.get(8..).ok_or("malformed merge disclosure")?;
        let bytes = [&down.to_le_bytes()[..], &job_id.to_le_bytes(), rest].concat();
        Ok(Out::Down(extension_frame(
            MERGE_DISCLOSURE,
            kind,
            true,
            &bytes,
        )?))
    }

    /// The parent `payload` for the device's job `job_id`, whose times start
    /// at `start` at the earliest.
    fn prev_out(
        down: u32,
        payload: &[u8],
        job_id: u32,
        start: Option<u32>,
    ) -> Result<SerializedFrame, String> {
        let mut bytes = payload.to_vec();
        let mut prev: SetNewPrevHash =
            binary_sv2::from_bytes(&mut bytes).map_err(invalid("invalid job activation"))?;
        prev.channel_id = down;
        prev.job_id = job_id;
        prev.ntime_start = prev.ntime_start.max(start.unwrap_or(0));
        mining(Mining::SetNewPrevHash(prev))
    }

    // A job keeps its start time through a switch
    // What: the parent sent with a lane's newest job starts at the later of
    // the pool's parent and that job's own `ntime_start`.
    // Why: a switch sends the job again as a future job, which carries no
    // time of its own. The device then started at the parent's time, older
    // than the job's, and P2Pool refused its shares as `invalid-ntime`.
    // Look here if: shares are refused as `invalid-ntime` after a device
    // moves between its own work and the donation's.
    /// The device moves to the lane it now mines (`on_donation`): that
    /// lane's target, its newest job as a future job and its parent, which
    /// drops the other lane's work; nothing until the lane has both.
    fn switch(&mut self, down: u32) -> Result<Vec<Out>, String> {
        let donation = self.on_donation;
        let Some(lane) = self.lane_mut(donation) else {
            return Ok(Vec::new());
        };
        let (Some((_, job)), Some(prev)) = (lane.latest.clone(), lane.prev.clone()) else {
            return Ok(Vec::new());
        };
        lane.sent.clear();
        let target = lane.target;
        let start = job.ntime_start(self.extranonce.is_some())?;
        self.jobs.clear();
        let set = mining(Mining::SetTarget(SetTarget {
            channel_id: down,
            target: (&target).into(),
        }))?;
        let mut out = vec![Out::Down(set)];
        out.extend(self.job_out(down, donation, &job, true)?);
        out.push(Out::Down(Self::prev_out(
            down,
            &prev,
            self.next_job,
            start,
        )?));
        Ok(out)
    }
}

impl Relay {
    /// A connection whose channels open under `miners`' logins, or under
    /// `identity` where there are none, with the donation's `route` (none:
    /// no donation lanes).
    pub(super) fn new(
        miners: Option<MinerLogins>,
        identity: String,
        route: Option<DonationRoute>,
    ) -> Self {
        Self {
            miners,
            identity,
            route,
            requests: BTreeMap::new(),
            next_request: 0,
            channels: BTreeMap::new(),
            choice: None,
            own: OwnDonation::default(),
            named: false,
            closed: BTreeSet::new(),
            asked: BTreeSet::new(),
            granted: BTreeSet::new(),
            suffixes: Sequences::new(None),
            noted: Noted::default(),
        }
    }

    /// Whether the pool granted the device 0x4C54: both links then take
    /// frames up to the full U24 payload.
    pub(super) fn large(&self) -> bool {
        self.granted.contains(&LARGE_TEMPLATES)
    }

    fn request_id(&mut self) -> u32 {
        self.next_request = self.next_request.wrapping_add(1).max(1);
        self.next_request
    }

    /// The pool's channel `channel` closed: its late frames go nowhere.
    fn mark_closed(&mut self, channel: u32) {
        if self.closed.len() >= MAX_CLOSED {
            self.closed.pop_first();
        }
        self.closed.insert(channel);
        self.suffixes.forget(|(keyed, _)| *keyed == channel);
    }

    /// Closes the pool's channel `channel` for `reason`.
    fn close_lane(&mut self, channel: u32, reason: &str) -> Result<Out, String> {
        self.mark_closed(channel);
        Ok(Out::Up(mining(Mining::CloseChannel(CloseChannel {
            channel_id: channel,
            reason_code: reason.try_into().map_err(invalid("invalid close"))?,
        }))?))
    }

    // A donation lane closes with its device channel
    // What: when the device closes its channel, the pool closes the
    // device's lane, or the connection ends, the donation lane closes at the
    // pool too (CloseChannel); a donation lane the pool opens after its
    // device channel closed, or that cannot carry the device's work, is
    // closed as soon as the pool answers. Frames the pool still sends on a
    // closed lane go nowhere, and the device's shares on a closed channel
    // are refused here, so nothing more goes either way on it.
    // Why: a donation channel left open at P2Pool is a miner P2Pool keeps
    // waiting on, and its late jobs are not the device's.
    // Look here if: P2Pool lists donation channels of devices that left.
    /// The connection ends: each device channel closes at the pool with its
    /// donation lane.
    pub(super) fn close(&mut self) -> Result<Vec<Out>, String> {
        let mut out = Vec::new();
        for relayed in std::mem::take(&mut self.channels).into_values() {
            out.push(self.close_lane(relayed.personal.channel, "connection-closed")?);
            if let Slot::Open(lane) = relayed.donation {
                out.push(self.close_lane(lane.channel, "connection-closed")?);
            }
        }
        Ok(out)
    }

    // What: the miner pays the higher of the server's rate and the rate
    // their login names (`payout::effective_donation`), once; a joining
    // Pickaxe's visible donation channel on the same connection is
    // credited (`own_donation`), and the door's donation lane takes the
    // rest (`own_donation::charged`) of the miner's own channels' work.
    // Why: the host runs Pickaxe, so every miner it serves pays the rate;
    // a typed `,pickaxe-donation=0` lowers nothing, only donation work the
    // door sees does.
    // Look here if: a door miner's donation work is off its rate, or a
    // joining Pickaxe pays twice.
    /// The effective rate, the own donation's credit, and what the door's
    /// donation lanes take.
    pub(super) fn rates(&self) -> (BchDonation, BchDonation, BchDonation) {
        let server = self.route.as_ref().map_or_else(
            || BchDonation::try_from(0).unwrap_or_default(),
            DonationRoute::rate,
        );
        let effective = effective_donation(server, self.choice.flatten());
        let credit = self.own.credit(effective);
        (effective, credit, charged(effective, credit))
    }

    /// The device channels whose lanes `channel` (a channel or group id)
    /// reaches: the device's channel id and whether it is the donation lane.
    fn addressed(&self, channel: u32) -> Vec<(u32, bool)> {
        let mut lanes = Vec::new();
        for (down, relayed) in &self.channels {
            for donation in [false, true] {
                if relayed
                    .lane(donation)
                    .is_some_and(|lane| lane.addressed(channel))
                {
                    lanes.push((*down, donation));
                }
            }
        }
        lanes
    }

    /// The device channel and lane of the pool's channel `channel` exactly.
    fn lane_of(&self, channel: u32) -> Option<(u32, bool)> {
        self.channels.iter().find_map(|(down, relayed)| {
            [false, true].into_iter().find_map(|donation| {
                relayed
                    .lane(donation)
                    .filter(|lane| lane.channel == channel)
                    .map(|_| (*down, donation))
            })
        })
    }

    /// A channel request refused here.
    fn refuse(request_id: u32, code: &str) -> Result<Out, String> {
        Ok(Out::Down(mining(Mining::OpenMiningChannelError(
            OpenMiningChannelError {
                request_id,
                error_code: code.try_into().map_err(invalid("invalid channel error"))?,
            },
        ))?))
    }

    /// A share refused here, under the device's channel and sequence.
    fn share_error(channel_id: u32, sequence_number: u32, code: &str) -> Result<Out, String> {
        Ok(Out::Down(mining(Mining::SubmitSharesError(
            SubmitSharesError {
                channel_id,
                sequence_number,
                error_code: code.try_into().map_err(invalid("invalid share error"))?,
            },
        ))?))
    }

    /// One frame from the device.
    pub(super) fn device_frame(&mut self, mut frame: SerializedFrame) -> Result<Vec<Out>, String> {
        let header = frame.header();
        let extension = header.ext_type_without_channel_msg();
        if extension != 0 {
            if extension == NEGOTIATION
                && header.msg_type() == REQUEST_EXTENSIONS
                && !header.channel_msg()
            {
                let request = RequestExtensions::decode(frame.payload())
                    .ok_or("malformed extensions request")?;
                self.asked.extend(request.requested);
            } else if extension == LARGE_TEMPLATES
                || ungranted(extension, |extension| self.granted.contains(&extension))
            {
                // A device's only 0x4C54 message is a custom job's outputs
                // (0x06), and the door takes no custom jobs.
                return Err("unexpected device extension message".into());
            }
            return Ok(vec![Out::Up(frame)]);
        }
        let kind = header.msg_type();
        let opening = matches!(
            kind,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL | MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL
        );
        // A public port: requests the pool has not answered stay few.
        if opening && self.requests.len() >= MAX_OPENING {
            return Err("too many channel requests".into());
        }
        match kind {
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL => {
                let mut request: OpenExtendedMiningChannel =
                    binary_sv2::from_bytes(frame.payload())
                        .map_err(invalid("malformed channel request"))?;
                let name = request.user_identity.as_utf8_or_hex();
                let open = OpenParams {
                    standard: false,
                    nominal: request.nominal_hash_rate,
                    max_target: request
                        .max_target
                        .as_ref()
                        .try_into()
                        .map_err(|_| "invalid max target")?,
                    min_extranonce: request.min_extranonce_size,
                };
                match self.login(request.request_id, &name, open)? {
                    Ok((id, identity)) => {
                        request.request_id = id;
                        request.user_identity = identity
                            .as_str()
                            .try_into()
                            .map_err(|_| "identity too long")?;
                        Ok(vec![Out::Up(mining(Mining::OpenExtendedMiningChannel(
                            request,
                        ))?)])
                    }
                    Err(refused) => Ok(vec![refused]),
                }
            }
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL => {
                let mut request: OpenStandardMiningChannel =
                    binary_sv2::from_bytes(frame.payload())
                        .map_err(invalid("malformed channel request"))?;
                let name = request.user_identity.as_utf8_or_hex();
                let open = OpenParams {
                    standard: true,
                    nominal: request.nominal_hash_rate,
                    max_target: request
                        .max_target
                        .as_ref()
                        .try_into()
                        .map_err(|_| "invalid max target")?,
                    min_extranonce: 0,
                };
                match self.login(request.request_id, &name, open)? {
                    Ok((id, identity)) => {
                        request.request_id = id;
                        request.user_identity = identity
                            .as_str()
                            .try_into()
                            .map_err(|_| "identity too long")?;
                        Ok(vec![Out::Up(mining(Mining::OpenStandardMiningChannel(
                            request,
                        ))?)])
                    }
                    Err(refused) => Ok(vec![refused]),
                }
            }
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED => {
                let mut share: SubmitSharesExtended =
                    binary_sv2::from_bytes(frame.payload()).map_err(invalid("invalid share"))?;
                let (down, sequence) = (share.channel_id, share.sequence_number);
                let (_, _, rate) = self.rates();
                let forgone = self.forgone();
                let Some(relayed) = self.channels.get_mut(&down) else {
                    return Ok(vec![Self::share_error(
                        down,
                        sequence,
                        "invalid-channel-id",
                    )?]);
                };
                let Some(&(donation, pool_job, target)) = relayed.jobs.get(&share.job_id) else {
                    return Ok(vec![Self::share_error(down, sequence, "invalid-job-id")?]);
                };
                let size = relayed.extranonce.unwrap_or(0);
                if share.extranonce.as_ref().len() != size {
                    return Ok(vec![Self::share_error(
                        down,
                        sequence,
                        "invalid-extranonce-size",
                    )?]);
                }
                let Some(lane) = relayed.lane_mut(donation) else {
                    return Ok(vec![Self::share_error(down, sequence, "stale-share")?]);
                };
                // The lane's miner bytes: any padding, then the device's.
                let mut extranonce = vec![0; lane.size.saturating_sub(size)];
                extranonce.extend(share.extranonce.as_ref());
                share.channel_id = lane.channel;
                share.job_id = pool_job;
                share.sequence_number = lane.sequence;
                share.extranonce = extranonce
                    .as_slice()
                    .try_into()
                    .map_err(invalid("invalid share"))?;
                Self::pending(lane, sequence, target, rate, forgone);
                Ok(vec![Out::Up(mining(Mining::SubmitSharesExtended(share))?)])
            }
            MESSAGE_TYPE_SUBMIT_SHARES_STANDARD => {
                let mut share: SubmitSharesStandard =
                    binary_sv2::from_bytes(frame.payload()).map_err(invalid("invalid share"))?;
                let (down, sequence) = (share.channel_id, share.sequence_number);
                let (_, _, rate) = self.rates();
                let forgone = self.forgone();
                let Some(relayed) = self.channels.get_mut(&down) else {
                    return Ok(vec![Self::share_error(
                        down,
                        sequence,
                        "invalid-channel-id",
                    )?]);
                };
                let Some(&(donation, pool_job, target)) = relayed.jobs.get(&share.job_id) else {
                    return Ok(vec![Self::share_error(down, sequence, "invalid-job-id")?]);
                };
                let Some(lane) = relayed.lane_mut(donation) else {
                    return Ok(vec![Self::share_error(down, sequence, "stale-share")?]);
                };
                share.channel_id = lane.channel;
                share.job_id = pool_job;
                share.sequence_number = lane.sequence;
                Self::pending(lane, sequence, target, rate, forgone);
                Ok(vec![Out::Up(mining(Mining::SubmitSharesStandard(share))?)])
            }
            MESSAGE_TYPE_UPDATE_CHANNEL => {
                let mut update: UpdateChannel = binary_sv2::from_bytes(frame.payload())
                    .map_err(invalid("invalid channel update"))?;
                let mut out = Vec::new();
                let donation_lane = self
                    .channels
                    .get(&update.channel_id)
                    .and_then(|relayed| relayed.lane(true))
                    .map(|lane| lane.channel);
                out.push(Out::Up(mining(Mining::UpdateChannel(update.clone()))?));
                if let Some(channel) = donation_lane {
                    update.channel_id = channel;
                    out.push(Out::Up(mining(Mining::UpdateChannel(update))?));
                }
                Ok(out)
            }
            MESSAGE_TYPE_CLOSE_CHANNEL => {
                let close: CloseChannel = binary_sv2::from_bytes(frame.payload())
                    .map_err(invalid("invalid channel close"))?;
                let channel = close.channel_id;
                let mut out = vec![Out::Up(mining(Mining::CloseChannel(close))?)];
                // A donation lane the pool has not opened yet is closed
                // once it answers (`pool_frame`).
                if let Some(relayed) = self.channels.remove(&channel) {
                    self.mark_closed(channel);
                    if let Slot::Open(lane) = relayed.donation {
                        out.push(self.close_lane(lane.channel, "channel-closed")?);
                    }
                }
                Ok(out)
            }
            MESSAGE_TYPE_SET_CUSTOM_MINING_JOB | MESSAGE_TYPE_SETUP_CONNECTION => {
                Err("unexpected device message".into())
            }
            _ => Ok(vec![Out::Up(frame)]),
        }
    }

    /// What the credit spares a miner's own share now, in hundredths of a
    /// percent.
    fn forgone(&self) -> u16 {
        let (effective, _, rate) = self.rates();
        u16::from(effective).saturating_sub(u16::from(rate))
    }

    fn pending(lane: &mut Lane, down: u32, target: [u8; 32], rate: BchDonation, forgone: u16) {
        if lane.pending.len() >= MAX_PENDING {
            lane.pending.pop_first();
        }
        lane.pending.insert(
            lane.sequence,
            Pending {
                down,
                target,
                rate,
                forgone,
            },
        );
        lane.sequence = lane.sequence.wrapping_add(1);
    }

    /// A device's channel request under its login: the door's request id
    /// and the identity at the pool, or the refusal to send back.
    fn login(
        &mut self,
        id: u32,
        name: &str,
        open: OpenParams,
    ) -> Result<Result<(u32, String), Out>, String> {
        let (identity, payout, donation) = match self.miners {
            Some(logins) => match miner_login(logins, name) {
                Ok(login) => (login.identity, Some(login.payout), login.donation),
                Err(reason) => return Ok(Err(Self::refuse(id, refusal_code(&reason))?)),
            },
            // The upstream's own identity, never the device's typed name:
            // at a remote pool only the configured account exists
            // (`Relay::new`), exactly as the SV1 adapter opens there.
            None => (self.identity.clone(), None, None),
        };
        let pays_donation = match (self.miners, &payout) {
            (Some(logins), Some(payout)) => is_donation(logins.network, payout),
            _ => false,
        };
        // As a Public Solo Endpoint does: one donation choice per
        // connection, which a donation channel neither fixes nor checks.
        if !pays_donation {
            match self.choice {
                Some(choice) if choice != donation => {
                    return Ok(Err(Self::refuse(id, "donation-mismatch")?));
                }
                _ => self.choice = Some(donation),
            }
        }
        let request = self.request_id();
        self.requests.insert(
            request,
            Request::Device {
                id,
                name: name.to_owned(),
                identity: identity.clone(),
                pays_donation,
                open,
                retried: false,
            },
        );
        Ok(Ok((request, identity)))
    }

    /// A channel open under `identity` for the door's request id `request`:
    /// both a donation lane and a device channel the pool refused ask the
    /// pool themselves, `size` the extranonce size already granted to the
    /// device channel a donation lane sits beside (none: its own ask).
    fn channel_open(
        request: u32,
        identity: &str,
        open: &OpenParams,
        size: Option<usize>,
    ) -> Result<SerializedFrame, String> {
        let user_identity = identity.try_into().map_err(|_| "identity too long")?;
        let max_target = (&open.max_target).into();
        if open.standard {
            mining(Mining::OpenStandardMiningChannel(
                OpenStandardMiningChannel {
                    request_id: request,
                    user_identity,
                    nominal_hash_rate: open.nominal,
                    max_target,
                },
            ))
        } else {
            mining(Mining::OpenExtendedMiningChannel(
                OpenExtendedMiningChannel {
                    request_id: request,
                    user_identity,
                    nominal_hash_rate: open.nominal,
                    max_target,
                    min_extranonce_size: size.map_or(open.min_extranonce, |size| size as u16),
                },
            ))
        }
    }

    /// The donation lane's request for the device channel `down`.
    fn donation_request(
        &mut self,
        down: u32,
        identity: &str,
        retried: bool,
    ) -> Result<Option<Out>, String> {
        let Some(relayed) = self.channels.get(&down) else {
            return Ok(None);
        };
        let open = relayed.open;
        let size = relayed.extranonce;
        let named = relayed
            .coinbase
            .and_then(|bytes| coinbase_limit::naming(identity, bytes));
        let identity = named.as_deref().unwrap_or(identity);
        let request_id = self.request_id();
        self.requests.insert(
            request_id,
            Request::Donation {
                channel: down,
                retried,
            },
        );
        Ok(Some(Out::Up(Self::channel_open(
            request_id, identity, &open, size,
        )?)))
    }

    /// Stops donating on the device channel `down`: the lane closes at the
    /// pool (`close`; otherwise the pool closed it) and the device goes back
    /// to its own jobs.
    fn drop_donation(&mut self, down: u32, close: bool) -> Result<Vec<Out>, String> {
        let Some(relayed) = self.channels.get_mut(&down) else {
            return Ok(Vec::new());
        };
        let slot = std::mem::replace(&mut relayed.donation, Slot::Unavailable);
        let switched = if relayed.on_donation {
            relayed.on_donation = false;
            relayed.switch(down)?
        } else {
            Vec::new()
        };
        let mut out = Vec::new();
        if let Slot::Open(lane) = slot {
            if close {
                out.push(self.close_lane(lane.channel, "donation-stopped")?);
            } else {
                self.mark_closed(lane.channel);
            }
        }
        out.extend(switched);
        Ok(out)
    }

    /// The pool's verdicts on shares of the lane `(down, donation)`:
    /// accepted (`accepted`) or refused for `reason`, for the workers page,
    /// the work allocation and the own donation measure, at unix time
    /// `unix`.
    fn verdicts(
        &mut self,
        down: u32,
        donation: bool,
        shares: Vec<Pending>,
        refused: Option<&'static str>,
        unix: u32,
    ) -> Result<Vec<Out>, String> {
        let Some(relayed) = self.channels.get_mut(&down) else {
            return Ok(Vec::new());
        };
        let pays_donation = relayed.pays_donation;
        let mut refusals = 0;
        for share in &shares {
            match refused {
                None => {
                    relayed
                        .allocation
                        .pool_accepted(&share.target, share.rate, donation);
                    self.noted.work.add(&share.target, donation, false);
                    self.noted.verdicts.push(ShareEvent::Accepted(share.target));
                    // A joining Pickaxe's donation channel is its own
                    // donation; the miner's own lane's shares carry what
                    // the credit spared them; the door's donation lane is
                    // the door's.
                    let work = expected_hashes(&share.target);
                    self.own.record(
                        unix,
                        work,
                        pays_donation,
                        if pays_donation || donation {
                            0
                        } else {
                            share.forgone
                        },
                    );
                    if donation {
                        relayed.refusals = 0;
                    }
                }
                Some(reason) => {
                    self.noted.verdicts.push(ShareEvent::Rejected(reason));
                    refusals += 1;
                }
            }
        }
        if donation && refusals > 0 {
            relayed.refusals = relayed.refusals.saturating_add(refusals);
            if relayed.refusals >= DONATION_REFUSALS {
                return self.drop_donation(down, true);
            }
        }
        Ok(Vec::new())
    }

    // The pool's extension frames
    // What: what the pool grants of the device's own request is noted as it
    // passes. A frame of 0x4C54, 0x5052 or 0x4D4D that was not granted, a
    // 0x4C54 message other than a suffix chunk, one without the channel bit,
    // and a chunk that breaks the chunking rules end the connection. A chunk
    // is kept until its job comes (`pool_frame`) and drops the unfinished
    // chunks of the channel's other jobs; JobLeaves and WinProof go to the
    // device under its own channel and job id. Frames on a closed lane, or
    // on a channel the door does not know, go nowhere.
    // Why: CHIP-2026-12, "Handshake Rules" rule 5 and "Chunking Rules" rules
    // 1, 5, 6 and 9.
    // Look here if: a device at the door is closed on an extension frame.
    /// One extension frame from the pool.
    fn pool_extension(&mut self, mut frame: SerializedFrame) -> Result<Vec<Out>, String> {
        let header = frame.header();
        let extension = header.ext_type_without_channel_msg();
        let (kind, channel_message) = (header.msg_type(), header.channel_msg());
        if extension == NEGOTIATION {
            if kind == REQUEST_EXTENSIONS_SUCCESS && !channel_message {
                let success = RequestExtensionsSuccess::decode(frame.payload())
                    .ok_or("malformed RequestExtensions.Success")?;
                self.granted.extend(
                    success
                        .supported
                        .iter()
                        .filter(|id| self.asked.contains(id)),
                );
            }
            return Ok(vec![Out::Down(frame)]);
        }
        if ungranted(extension, |extension| self.granted.contains(&extension)) {
            return Err("the pool sent a frame of an extension it did not grant".into());
        }
        if channel_message
            && frame
                .payload()
                .first_chunk::<4>()
                .is_some_and(|id| self.closed.contains(&u32::from_le_bytes(*id)))
        {
            return Ok(Vec::new());
        }
        match extension {
            LARGE_TEMPLATES => {
                if kind != NEW_EXTENDED_MINING_JOB_COINBASE_SUFFIX || !channel_message {
                    return Err("the pool sent an unexpected large template message".into());
                }
                let chunk = NewExtendedMiningJobCoinbaseSuffix::decode(frame.payload())
                    .ok_or("malformed NewExtendedMiningJob.CoinbaseSuffix")?;
                let (channel, job) = (chunk.channel_id, chunk.job_id);
                if !self.addressed(channel).is_empty() {
                    self.suffixes
                        .drop_where(|(keyed, other)| *keyed == channel && *other != job);
                    self.suffixes
                        .chunk((channel, job), &chunk.chunk, MAX_TX_SIZE, 0)
                        .map_err(|error| format!("the pool sent {error}"))?;
                }
                Ok(Vec::new())
            }
            MERGE_DISCLOSURE => self.disclosure(kind, frame.payload()),
            _ => Ok(vec![Out::Down(frame)]),
        }
    }

    /// The pool's JobLeaves or WinProof `payload` for the device: a job's
    /// leaves are kept with the job and sent when the device has it, a win's
    /// proof goes under the id the device mined the job by.
    fn disclosure(&mut self, kind: u8, payload: &[u8]) -> Result<Vec<Out>, String> {
        let word = |at: usize| {
            payload
                .get(at..)
                .and_then(|bytes| bytes.first_chunk::<4>())
                .map(|bytes| u32::from_le_bytes(*bytes))
                .ok_or("malformed merge disclosure")
        };
        let (channel, pool_job) = (word(0)?, word(4)?);
        let mut out = Vec::new();
        for (down, donation) in self.addressed(channel) {
            let Some(relayed) = self.channels.get_mut(&down) else {
                continue;
            };
            let current = donation == relayed.on_donation;
            let Some(lane) = relayed.lane_mut(donation) else {
                continue;
            };
            let job_id = match kind {
                JOB_LEAVES => {
                    if let Some(held) = lane.held_mut(pool_job) {
                        held.leaves = Some(payload.to_vec());
                    }
                    lane.sent.get(&pool_job).copied().filter(|_| current)
                }
                WIN_PROOF => lane
                    .issued
                    .iter()
                    .rev()
                    .find(|(job, _)| *job == pool_job)
                    .map(|(_, job_id)| *job_id),
                _ => None,
            };
            if let Some(job_id) = job_id {
                out.push(Relayed::disclosure_out(down, kind, payload, job_id)?);
            }
        }
        Ok(out)
    }

    /// One frame from the pool, at `unix` seconds.
    pub(super) fn pool_frame(
        &mut self,
        mut frame: SerializedFrame,
        unix: u32,
    ) -> Result<Vec<Out>, String> {
        let header = frame.header();
        if header.ext_type_without_channel_msg() != 0 {
            return self.pool_extension(frame);
        }
        let kind = header.msg_type();
        let channel_message = header.channel_msg();
        let payload = frame.payload().to_vec();
        // Late frames on a channel that closed go nowhere.
        if channel_message
            && payload
                .first_chunk::<4>()
                .is_some_and(|id| self.closed.contains(&u32::from_le_bytes(*id)))
        {
            return Ok(Vec::new());
        }
        let mut bytes = payload.clone();
        let mut out = Vec::new();
        match kind {
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
            | MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS => {
                let extended = kind == MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS;
                let (request_id, lane, mut reply) = if extended {
                    let open: OpenExtendedMiningChannelSuccess = binary_sv2::from_bytes(&mut bytes)
                        .map_err(invalid("invalid channel reply"))?;
                    let lane = Lane::new(
                        open.channel_id,
                        open.group_channel_id,
                        open.extranonce_prefix.as_ref(),
                        usize::from(open.extranonce_size),
                        open.target.as_ref(),
                    );
                    (open.request_id, lane, Some(open))
                } else {
                    let open: OpenStandardMiningChannelSuccess = binary_sv2::from_bytes(&mut bytes)
                        .map_err(invalid("invalid channel reply"))?;
                    let prefix = open.extranonce_prefix.as_ref();
                    let lane = Lane::new(
                        open.channel_id,
                        open.group_channel_id,
                        prefix,
                        prefix.len(),
                        open.target.as_ref(),
                    );
                    (open.request_id, lane, None)
                };
                // A channel id the pool gives again is a new channel.
                self.closed.remove(&lane.channel);
                match self.requests.remove(&request_id) {
                    Some(Request::Device {
                        id,
                        name,
                        identity,
                        pays_donation,
                        open,
                        ..
                    }) => {
                        let down = lane.channel;
                        // The device's own request id and its channel,
                        // outside any group: the door sends each channel
                        // its own frames, and the pool's prefix goes into
                        // the coinbase part of each job.
                        let frame = match reply.take() {
                            Some(mut success) => {
                                success.request_id = id;
                                success.group_channel_id = 0;
                                let empty: &[u8] = &[];
                                success.extranonce_prefix =
                                    empty.try_into().map_err(invalid("invalid prefix"))?;
                                mining(Mining::OpenExtendedMiningChannelSuccess(success))?
                            }
                            None => {
                                let mut copy = payload.clone();
                                let mut success: OpenStandardMiningChannelSuccess =
                                    binary_sv2::from_bytes(&mut copy)
                                        .map_err(invalid("invalid channel reply"))?;
                                success.request_id = id;
                                success.group_channel_id = 0;
                                mining(Mining::OpenStandardMiningChannelSuccess(success))?
                            }
                        };
                        self.channels.insert(
                            down,
                            Relayed {
                                extranonce: extended.then_some(lane.size),
                                personal: lane,
                                donation: Slot::Off,
                                pays_donation,
                                coinbase: coinbase_limit::named(&identity).ok().flatten(),
                                on_donation: false,
                                allocation: WorkAllocation::new(rand::random()),
                                jobs: BTreeMap::new(),
                                next_job: 0,
                                refusals: 0,
                                open,
                            },
                        );
                        if !pays_donation && !self.named {
                            self.noted.name = Some(name);
                            self.named = true;
                        }
                        out.push(Out::Down(frame));
                    }
                    Some(Request::Donation { channel, .. }) => {
                        let ours = self.lane_of(lane.channel).is_some();
                        match self.channels.get_mut(&channel) {
                            Some(relayed)
                                if matches!(relayed.donation, Slot::Requested)
                                    && !ours
                                    && relayed.extranonce.is_none_or(|size| lane.size >= size)
                                    && extended == relayed.extranonce.is_some() =>
                            {
                                relayed.donation = Slot::Open(Box::new(lane));
                            }
                            // The device channel closed meanwhile, or the
                            // lane cannot carry its work: closed at the pool
                            // (never a lane of the door's own).
                            relayed => {
                                if let Some(relayed) = relayed {
                                    relayed.donation = Slot::Unavailable;
                                }
                                if !ours {
                                    out.push(self.close_lane(lane.channel, "donation-unused")?);
                                }
                            }
                        }
                    }
                    None => out.push(Out::Down(frame)),
                }
            }
            MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR => {
                let mut error: OpenMiningChannelError =
                    binary_sv2::from_bytes(&mut bytes).map_err(invalid("invalid channel error"))?;
                match self.requests.remove(&error.request_id) {
                    Some(Request::Device {
                        id,
                        name,
                        identity,
                        pays_donation,
                        open,
                        retried,
                    }) => {
                        let code = String::from_utf8_lossy(error.error_code.as_ref());
                        // What: the one retry a BCH P2Pool node's
                        // share-address refusal earns: the channel asks
                        // again under `<identity>,p2p=<share address>` and
                        // the device never sees the refusal, as the SV1
                        // adapter asks once more (`sv1::open`).
                        // Why: such a node gives every share to an address,
                        // so a channel without one is refused there while
                        // the SV1 devices of the same run mine.
                        // Look here if: SV2 devices loop on
                        // share-address-required through an --upstream run.
                        match (!retried)
                            .then(|| p2pool_retry_identity(&identity, Some(code.as_ref())))
                            .flatten()
                        {
                            Some(next) => {
                                let request = error.request_id;
                                self.requests.insert(
                                    request,
                                    Request::Device {
                                        id,
                                        name,
                                        identity: next.clone(),
                                        pays_donation,
                                        open,
                                        retried: true,
                                    },
                                );
                                out.push(Out::Up(Self::channel_open(request, &next, &open, None)?));
                            }
                            None => {
                                error.request_id = id;
                                out.push(Out::Down(mining(Mining::OpenMiningChannelError(error))?));
                            }
                        }
                    }
                    // Asked once more under the route's fallback identity
                    // (the bare donation address), as the SV1 adapter does.
                    Some(Request::Donation { channel, retried }) => {
                        let fallback = self
                            .route
                            .as_ref()
                            .and_then(|route| route.fallback.clone())
                            .filter(|_| !retried);
                        match fallback {
                            Some(identity) => {
                                out.extend(self.donation_request(channel, &identity, true)?)
                            }
                            None => out.extend(self.drop_donation(channel, false)?),
                        }
                    }
                    None => out.push(Out::Down(frame)),
                }
            }
            MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB | MESSAGE_TYPE_NEW_MINING_JOB => {
                let extended = kind == MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB;
                // `core`: the coinbase bytes the job itself carries.
                let (channel, pool_job, future, core) = if extended {
                    let job: NewExtendedMiningJob = binary_sv2::from_bytes(&mut bytes)
                        .map_err(invalid("invalid mining job"))?;
                    let core = job.coinbase_tx_prefix.as_ref().len()
                        + job.coinbase_tx_suffix.as_ref().len();
                    (job.channel_id, job.job_id, job.is_future(), core)
                } else {
                    let job: NewMiningJob = binary_sv2::from_bytes(&mut bytes)
                        .map_err(invalid("invalid mining job"))?;
                    (job.channel_id, job.job_id, job.is_future(), 0)
                };
                // The job ends its own chunks and drops those of the
                // channel's other jobs.
                let ahead: Arc<[u8]> = if extended {
                    self.suffixes
                        .drop_where(|(keyed, job)| *keyed == channel && *job != pool_job);
                    self.suffixes
                        .end((channel, pool_job), &[], MAX_TX_SIZE)
                        .map_err(|error| format!("the pool sent {error}"))?
                        .into()
                } else {
                    Arc::default()
                };
                let lanes = self.addressed(channel);
                if lanes.is_empty() {
                    return Ok(vec![Out::Down(frame)]);
                }
                for (down, donation) in lanes {
                    let Some(relayed) = self.channels.get_mut(&down) else {
                        continue;
                    };
                    let standard = relayed.extranonce.is_none();
                    let Some(lane) = relayed.lane_mut(donation) else {
                        continue;
                    };
                    // The whole coinbase, a standard channel's extranonce
                    // being its prefix.
                    let extranonce = lane.prefix.len() + if standard { 0 } else { lane.size };
                    if (core + ahead.len() + extranonce) as u64 > MAX_TX_SIZE {
                        return Err("the pool sent a coinbase over the size limit".into());
                    }
                    // An extended channel takes extended jobs; a standard
                    // one standard jobs, and its own of each extended job
                    // its group is sent.
                    let (payload, ahead) = match (standard, extended) {
                        (true, true) => (lane.standard_job(&payload, &ahead)?, Arc::default()),
                        (false, true) | (true, false) => (payload.clone(), ahead.clone()),
                        (false, false) => continue,
                    };
                    let job = Held {
                        payload,
                        ahead,
                        leaves: None,
                    };
                    if future {
                        lane.future.insert(pool_job, job.clone());
                        while lane.future.len() > MAX_ACTIVE_JOBS {
                            lane.future.pop_first();
                        }
                    } else {
                        lane.latest = Some((pool_job, job.clone()));
                    }
                    if donation == relayed.on_donation {
                        out.extend(relayed.job_out(down, donation, &job, false)?);
                    }
                }
            }
            MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH => {
                let prev: SetNewPrevHash = binary_sv2::from_bytes(&mut bytes)
                    .map_err(invalid("invalid job activation"))?;
                let (channel, pool_job) = (prev.channel_id, prev.job_id);
                self.suffixes.drop_where(|(keyed, _)| *keyed == channel);
                let lanes = self.addressed(channel);
                if lanes.is_empty() {
                    return Ok(vec![Out::Down(frame)]);
                }
                for (down, donation) in lanes {
                    let Some(relayed) = self.channels.get_mut(&down) else {
                        continue;
                    };
                    let current = donation == relayed.on_donation;
                    let Some(lane) = relayed.lane_mut(donation) else {
                        continue;
                    };
                    let Some(job) = lane.future.remove(&pool_job) else {
                        continue;
                    };
                    lane.future.clear();
                    lane.prev = Some(payload.clone());
                    lane.latest = Some((pool_job, job.clone()));
                    let sent = lane.sent.get(&pool_job).copied();
                    if !current {
                        lane.sent.clear();
                        continue;
                    }
                    let job_id = match sent {
                        Some(job_id) => job_id,
                        None => {
                            out.extend(relayed.job_out(down, donation, &job, true)?);
                            relayed.next_job
                        }
                    };
                    // The device drops every other job on a new parent.
                    relayed.jobs.retain(|id, _| *id == job_id);
                    if let Some(lane) = relayed.lane_mut(donation) {
                        lane.sent.retain(|job, _| *job == pool_job);
                    }
                    out.push(Out::Down(Relayed::prev_out(down, &payload, job_id, None)?));
                }
            }
            MESSAGE_TYPE_SET_TARGET => {
                let set: SetTarget =
                    binary_sv2::from_bytes(&mut bytes).map_err(invalid("invalid target"))?;
                let target: [u8; 32] = set
                    .target
                    .as_ref()
                    .try_into()
                    .map_err(|_| "invalid target")?;
                let lanes = self.addressed(set.channel_id);
                if lanes.is_empty() {
                    return Ok(vec![Out::Down(frame)]);
                }
                for (down, donation) in lanes {
                    let Some(relayed) = self.channels.get_mut(&down) else {
                        continue;
                    };
                    let current = donation == relayed.on_donation;
                    if let Some(lane) = relayed.lane_mut(donation) {
                        lane.target = target;
                    }
                    if current {
                        out.push(Out::Down(mining(Mining::SetTarget(SetTarget {
                            channel_id: down,
                            target: (&target).into(),
                        }))?));
                    }
                }
            }
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS => {
                let ack: SubmitSharesSuccess = binary_sv2::from_bytes(&mut bytes)
                    .map_err(invalid("invalid share response"))?;
                let Some((down, donation)) = self.lane_of(ack.channel_id) else {
                    return Ok(Vec::new());
                };
                let mut accepted = Vec::new();
                if let Some(lane) = self
                    .channels
                    .get_mut(&down)
                    .and_then(|relayed| relayed.lane_mut(donation))
                {
                    // Pools may acknowledge a batch: every share up to the
                    // last sequence number.
                    while let Some(entry) = lane.pending.first_entry() {
                        if *entry.key() > ack.last_sequence_number {
                            break;
                        }
                        accepted.push(entry.remove());
                    }
                }
                let Some(last) = accepted.iter().map(|share| share.down).max() else {
                    return Ok(Vec::new());
                };
                out.push(Out::Down(mining(Mining::SubmitSharesSuccess(
                    SubmitSharesSuccess {
                        channel_id: down,
                        last_sequence_number: last,
                        new_submits_accepted_count: accepted.len() as u32,
                        new_shares_sum: ack.new_shares_sum,
                    },
                ))?));
                out.extend(self.verdicts(down, donation, accepted, None, unix)?);
            }
            MESSAGE_TYPE_SUBMIT_SHARES_ERROR => {
                let mut error: SubmitSharesError =
                    binary_sv2::from_bytes(&mut bytes).map_err(invalid("invalid share error"))?;
                let Some((down, donation)) = self.lane_of(error.channel_id) else {
                    return Ok(Vec::new());
                };
                let Some(share) = self
                    .channels
                    .get_mut(&down)
                    .and_then(|relayed| relayed.lane_mut(donation))
                    .and_then(|lane| lane.pending.remove(&error.sequence_number))
                else {
                    return Ok(Vec::new());
                };
                let reason = match error.error_code.as_ref() {
                    b"stale-share" => "stale-share",
                    b"duplicate-share" => "duplicate-share",
                    b"difficulty-too-low" => "difficulty-too-low",
                    b"invalid-job-id" => "invalid-job-id",
                    _ => "rejected-by-pool",
                };
                error.channel_id = down;
                error.sequence_number = share.down;
                out.push(Out::Down(mining(Mining::SubmitSharesError(error))?));
                out.extend(self.verdicts(down, donation, vec![share], Some(reason), unix)?);
            }
            MESSAGE_TYPE_SET_EXTRANONCE_PREFIX => {
                let set: SetExtranoncePrefix =
                    binary_sv2::from_bytes(&mut bytes).map_err(invalid("invalid prefix"))?;
                // The device's extranonce never changes: the new prefix
                // goes into the coinbase part of the lane's next jobs.
                let Some((down, donation)) = self.lane_of(set.channel_id) else {
                    return Ok(vec![Out::Down(frame)]);
                };
                let prefix = set.extranonce_prefix.as_ref().to_vec();
                if let Some(lane) = self
                    .channels
                    .get_mut(&down)
                    .and_then(|relayed| relayed.lane_mut(donation))
                {
                    lane.prefix = prefix;
                }
            }
            MESSAGE_TYPE_SET_GROUP_CHANNEL => {
                let set: SetGroupChannel =
                    binary_sv2::from_bytes(&mut bytes).map_err(invalid("invalid group channel"))?;
                let members = set.channel_ids.into_inner();
                for relayed in self.channels.values_mut() {
                    for donation in [false, true] {
                        if let Some(lane) = relayed.lane_mut(donation) {
                            if members.contains(&lane.channel) {
                                lane.group = set.group_channel_id;
                            }
                        }
                    }
                }
            }
            MESSAGE_TYPE_CLOSE_CHANNEL => {
                let close: CloseChannel =
                    binary_sv2::from_bytes(&mut bytes).map_err(invalid("invalid channel close"))?;
                let lanes = self.addressed(close.channel_id);
                if lanes.is_empty() {
                    return Ok(vec![Out::Down(frame)]);
                }
                for (down, donation) in lanes {
                    if donation {
                        out.extend(self.drop_donation(down, false)?);
                    } else if let Some(relayed) = self.channels.remove(&down) {
                        self.mark_closed(relayed.personal.channel);
                        let mut copy = payload.clone();
                        let mut closed: CloseChannel = binary_sv2::from_bytes(&mut copy)
                            .map_err(invalid("invalid channel close"))?;
                        closed.channel_id = down;
                        out.push(Out::Down(mining(Mining::CloseChannel(closed))?));
                        if let Slot::Open(lane) = relayed.donation {
                            out.push(self.close_lane(lane.channel, "channel-closed")?);
                        }
                    }
                }
            }
            _ => {
                // A message for a donation lane is the door's; anything else
                // goes on to the device as it came.
                let channel = payload
                    .first_chunk::<4>()
                    .map(|id| u32::from_le_bytes(*id))
                    .filter(|_| channel_message);
                let mine = channel.is_some_and(|channel| {
                    self.lane_of(channel).is_some_and(|(_, donation)| donation)
                });
                if !mine {
                    out.push(Out::Down(frame));
                }
            }
        }
        Ok(out)
    }

    /// Opens donation lanes and moves devices between lanes, at `now`.
    pub(super) fn tick(&mut self, now: Instant) -> Result<Vec<Out>, String> {
        let (effective, credit, rate) = self.rates();
        let mut out = Vec::new();
        let downs: Vec<u32> = self.channels.keys().copied().collect();
        for down in downs {
            let wants = self.channels.get(&down).is_some_and(|relayed| {
                !relayed.pays_donation
                    && matches!(relayed.donation, Slot::Off)
                    && relayed.personal.latest.is_some()
            }) && u16::from(rate) > 0;
            if let Some(identity) = self
                .route
                .as_ref()
                .map(|route| route.identity.clone())
                .filter(|_| wants)
            {
                out.extend(self.donation_request(down, &identity, false)?);
                if let Some(relayed) = self.channels.get_mut(&down) {
                    relayed.donation = Slot::Requested;
                }
            }
            let Some(relayed) = self.channels.get_mut(&down) else {
                continue;
            };
            if relayed.pays_donation {
                continue;
            }
            relayed
                .allocation
                .update(now, relayed.personal.latest.is_some());
            let usable = matches!(
                &relayed.donation,
                Slot::Open(lane) if lane.latest.is_some() && lane.prev.is_some()
            );
            let donate = usable && relayed.allocation.pool_donation_work(rate);
            if donate != relayed.on_donation {
                relayed.on_donation = donate;
                out.extend(relayed.switch(down)?);
            }
        }
        self.noted.terms = self
            .channels
            .values()
            .any(|relayed| !relayed.pays_donation)
            .then_some((effective, credit));
        Ok(out)
    }
}

/// The code a refused username is answered with: P2Pool's and SV2's own
/// codes where they exist.
pub(super) fn refusal_code(reason: &str) -> &'static str {
    if reason == super::super::payout::DONATION_OPTION_ERROR {
        "invalid-donation"
    } else if reason == P2PKH_ONLY {
        "p2pkh-payout-required"
    } else if reason.starts_with("p2p=") {
        "invalid-share-address"
    } else if reason == coinbase_limit::OPTION_ERROR {
        "invalid-max-coinbase"
    } else {
        "unknown-user"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MiningNetwork;
    use std::sync::{Arc, RwLock};

    const NETWORK: MiningNetwork = MiningNetwork::Chipnet;
    /// The start of an own donation bucket (five minutes: 6,000,000 of them).
    const T: u32 = 1_800_000_000;

    fn rate(text: &str) -> BchDonation {
        text.parse().unwrap()
    }

    fn miner(seed: u8) -> String {
        crate::tx::cashaddr_with_version(0, &[seed; 20], NETWORK)
    }

    fn share_identity(payout: &str) -> String {
        format!(
            "{payout},p2p={}",
            crate::tx::p2pool_share_address(payout).unwrap()
        )
    }

    /// The door's route at your own P2Pool: the donation key's own share
    /// address, the bare address as its fallback.
    fn relay(donation: &str) -> Relay {
        let address = crate::donation::bch::address(NETWORK);
        Relay::new(
            Some(MinerLogins {
                network: NETWORK,
                p2pool: true,
            }),
            miner(1),
            Some(DonationRoute {
                identity: share_identity(address),
                rate: Arc::new(RwLock::new(rate(donation))),
                fallback: Some(address.to_owned()),
            }),
        )
    }

    /// A pool-mode connection: no per-miner logins, so every channel opens
    /// under `identity` (the `--upstream-user` or payout address) and no
    /// donation lane exists.
    fn pool_relay(identity: &str) -> Relay {
        Relay::new(None, identity.to_owned(), None)
    }

    fn frame(message: Mining<'_>) -> SerializedFrame {
        mining(message).unwrap()
    }

    /// The frames for the pool and for the device, in order.
    fn split(out: Vec<Out>) -> (Vec<SerializedFrame>, Vec<SerializedFrame>) {
        let (mut up, mut down) = (Vec::new(), Vec::new());
        for frame in out {
            match frame {
                Out::Up(frame) => up.push(frame),
                Out::Down(frame) => down.push(frame),
            }
        }
        (up, down)
    }

    fn open(request_id: u32, identity: &str) -> SerializedFrame {
        frame(Mining::OpenExtendedMiningChannel(
            OpenExtendedMiningChannel {
                request_id,
                user_identity: identity.try_into().unwrap(),
                nominal_hash_rate: 1e12,
                max_target: (&[0xffu8; 32]).into(),
                min_extranonce_size: 8,
            },
        ))
    }

    /// The pool's request id and identity of a channel request it got.
    fn opened(mut request: SerializedFrame) -> (u32, String, u16) {
        assert_eq!(
            request.header().msg_type(),
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL
        );
        let open: OpenExtendedMiningChannel = binary_sv2::from_bytes(request.payload()).unwrap();
        (
            open.request_id,
            open.user_identity.as_utf8_or_hex(),
            open.min_extranonce_size,
        )
    }

    fn success(request_id: u32, channel_id: u32, size: u16, prefix: &[u8]) -> SerializedFrame {
        frame(Mining::OpenExtendedMiningChannelSuccess(
            OpenExtendedMiningChannelSuccess {
                request_id,
                channel_id,
                group_channel_id: 0,
                target: (&[0xffu8; 32]).into(),
                extranonce_size: size,
                extranonce_prefix: prefix.try_into().unwrap(),
            },
        ))
    }

    fn job(channel_id: u32, job_id: u32, coinbase: &[u8]) -> SerializedFrame {
        frame(Mining::NewExtendedMiningJob(NewExtendedMiningJob {
            channel_id,
            job_id,
            ntime_start: Sv2Option::new(None),
            version: 0x2000_0000,
            version_rolling_allowed: true,
            merkle_path: Vec::<binary_sv2::U256>::new().try_into().unwrap(),
            coinbase_tx_prefix: coinbase.try_into().unwrap(),
            coinbase_tx_suffix: [7u8; 8].as_slice().try_into().unwrap(),
        }))
    }

    fn prev(channel_id: u32, job_id: u32) -> SerializedFrame {
        frame(Mining::SetNewPrevHash(SetNewPrevHash {
            channel_id,
            job_id,
            prev_hash: (&[0u8; 32]).into(),
            ntime_start: 1_700_000_000,
            nbits: 0x1d00_ffff,
        }))
    }

    fn share(channel_id: u32, sequence_number: u32, job_id: u32) -> SerializedFrame {
        frame(Mining::SubmitSharesExtended(SubmitSharesExtended {
            channel_id,
            sequence_number,
            job_id,
            nonce: 1,
            ntime: 1_700_000_001,
            version: 0x2000_0000,
            extranonce: [9u8; 8].as_slice().try_into().unwrap(),
        }))
    }

    fn ack(channel_id: u32, last_sequence_number: u32) -> SerializedFrame {
        frame(Mining::SubmitSharesSuccess(SubmitSharesSuccess {
            channel_id,
            last_sequence_number,
            new_submits_accepted_count: 1,
            new_shares_sum: 1,
        }))
    }

    /// A job the device got: its channel, job id and coinbase part.
    fn device_job(mut frame: SerializedFrame) -> (u32, u32, Vec<u8>) {
        assert_eq!(
            frame.header().msg_type(),
            MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB
        );
        let job: NewExtendedMiningJob = binary_sv2::from_bytes(frame.payload()).unwrap();
        (
            job.channel_id,
            job.job_id,
            job.coinbase_tx_prefix.as_ref().to_vec(),
        )
    }

    /// A share the pool got: its channel, sequence, job and extranonce.
    fn pool_share(mut frame: SerializedFrame) -> (u32, u32, u32, Vec<u8>) {
        assert_eq!(
            frame.header().msg_type(),
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED
        );
        let share: SubmitSharesExtended = binary_sv2::from_bytes(frame.payload()).unwrap();
        (
            share.channel_id,
            share.sequence_number,
            share.job_id,
            share.extranonce.as_ref().to_vec(),
        )
    }

    /// The device's channel `channel` opened at the pool as `pool_channel`
    /// (size 8, prefix `[pool_channel; 4]`) with job 1 and its parent; the
    /// device's job id.
    fn open_device(relay: &mut Relay, request: u32, identity: &str, pool_channel: u32) -> u32 {
        let (up, _) = split(relay.device_frame(open(request, identity)).unwrap());
        let (pool_request, _, _) = opened(up.into_iter().next().unwrap());
        let (_, down) = split(
            relay
                .pool_frame(
                    success(pool_request, pool_channel, 8, &[pool_channel as u8; 4]),
                    T,
                )
                .unwrap(),
        );
        assert_eq!(down.len(), 1);
        let (_, down) = split(relay.pool_frame(job(pool_channel, 1, &[1; 8]), T).unwrap());
        let (_, _, _) = device_job(down.into_iter().next().unwrap());
        let (_, down) = split(relay.pool_frame(prev(pool_channel, 1), T).unwrap());
        assert_eq!(down.len(), 1, "the parent");
        relay.channels[&pool_channel].next_job
    }

    // The Pickaxe donation at the door
    // What: an SV2 device's channel opens at P2Pool under its own identity
    // and, once it has work, a donation lane opens beside it under the
    // donation key's share address. At 100% the device is moved to the
    // donation lane's job: the pool's prefix (and the lane's extra
    // extranonce byte as padding) in its coinbase part, under the device's
    // own channel and a job id of the door's. Each share goes to the lane
    // whose job it solved, with its extranonce padded to that lane's, and
    // the pool's verdict comes back under the device's own channel and
    // sequence number, counted as donation or personal work. At 0% no
    // lane opens.
    // Look here if: `Relay`'s lanes, job ids or share mapping change.
    #[test]
    fn an_sv2_device_mines_the_donation_for_its_share_and_shares_reach_their_channel() {
        let mut relay = relay("100");
        let payout = miner(2);
        let (up, _) = split(relay.device_frame(open(7, &payout)).unwrap());
        let (request, identity, _) = opened(up.into_iter().next().unwrap());
        assert_eq!(identity, share_identity(&payout));
        let (_, mut down) = split(
            relay
                .pool_frame(success(request, 5, 8, &[5; 4]), T)
                .unwrap(),
        );
        let reply: OpenExtendedMiningChannelSuccess =
            binary_sv2::from_bytes(down[0].payload()).unwrap();
        assert_eq!(
            (reply.request_id, reply.channel_id, reply.extranonce_size),
            (7, 5, 8)
        );
        assert!(reply.extranonce_prefix.as_ref().is_empty());
        let (_, down) = split(relay.pool_frame(job(5, 1, &[1; 8]), T).unwrap());
        let (channel, own_job, coinbase) = device_job(down.into_iter().next().unwrap());
        assert_eq!(
            (channel, coinbase),
            (5, [[1u8; 8].as_slice(), &[5; 4]].concat())
        );
        relay.pool_frame(prev(5, 1), T).unwrap();
        // A share on the device's own job goes to its own channel.
        let (up, _) = split(relay.device_frame(share(5, 40, own_job)).unwrap());
        assert_eq!(
            pool_share(up.into_iter().next().unwrap()),
            (5, 0, 1, vec![9; 8])
        );
        // The donation lane opens beside it.
        let (up, down) = split(relay.tick(Instant::now()).unwrap());
        assert!(down.is_empty());
        let (request, identity, size) = opened(up.into_iter().next().unwrap());
        assert_eq!(
            identity,
            share_identity(crate::donation::bch::address(NETWORK))
        );
        assert_eq!(size, 8);
        let (_, down) = split(
            relay
                .pool_frame(success(request, 6, 9, &[6; 4]), T)
                .unwrap(),
        );
        assert!(down.is_empty(), "the donation lane is the door's");
        assert!(split(relay.pool_frame(job(6, 3, &[2; 8]), T).unwrap())
            .1
            .is_empty());
        assert!(split(relay.pool_frame(prev(6, 3), T).unwrap()).1.is_empty());
        // At 100% the device moves to the donation lane's job.
        let (_, down) = split(relay.tick(Instant::now()).unwrap());
        assert_eq!(down.len(), 3, "target, job, parent");
        assert_eq!(down[0].clone().header().msg_type(), MESSAGE_TYPE_SET_TARGET);
        let (channel, donation_job, coinbase) = device_job(down[1].clone());
        assert_eq!(channel, 5);
        assert_eq!(coinbase, [[2u8; 8].as_slice(), &[6; 4], &[0]].concat());
        assert_ne!(donation_job, own_job);
        // Its share goes to the donation lane, padded to its extranonce.
        let (up, _) = split(relay.device_frame(share(5, 41, donation_job)).unwrap());
        let mut padded = vec![0];
        padded.extend([9; 8]);
        assert_eq!(
            pool_share(up.into_iter().next().unwrap()),
            (6, 0, 3, padded)
        );
        // The verdicts come back under the device's channel and sequence.
        let (_, mut down) = split(relay.pool_frame(ack(6, 0), T).unwrap());
        let reply: SubmitSharesSuccess = binary_sv2::from_bytes(down[0].payload()).unwrap();
        assert_eq!((reply.channel_id, reply.last_sequence_number), (5, 41));
        let (_, mut down) = split(relay.pool_frame(ack(5, 0), T).unwrap());
        let reply: SubmitSharesSuccess = binary_sv2::from_bytes(down[0].payload()).unwrap();
        assert_eq!((reply.channel_id, reply.last_sequence_number), (5, 40));
        assert!(relay.noted.work.donation > 0.0 && relay.noted.work.personal > 0.0);
        assert_eq!(relay.noted.verdicts.len(), 2);
        // An old job of the other lane is gone with the switch.
        let (_, mut down) = split(relay.device_frame(share(5, 42, own_job)).unwrap());
        let error: SubmitSharesError = binary_sv2::from_bytes(down[0].payload()).unwrap();
        assert_eq!(error.error_code.as_ref(), b"invalid-job-id");
        // At 0%, no donation lane.
        let mut free = relay_at("0");
        open_device(&mut free, 1, &miner(3), 5);
        assert!(free.tick(Instant::now()).unwrap().is_empty());
    }

    fn relay_at(donation: &str) -> Relay {
        relay(donation)
    }

    fn open_standard(request_id: u32, identity: &str) -> SerializedFrame {
        frame(Mining::OpenStandardMiningChannel(
            OpenStandardMiningChannel {
                request_id,
                user_identity: identity.try_into().unwrap(),
                nominal_hash_rate: 1e12,
                max_target: (&[0xffu8; 32]).into(),
            },
        ))
    }

    /// The pool's request id and identity of a standard channel request.
    fn opened_standard(mut request: SerializedFrame) -> (u32, String) {
        assert_eq!(
            request.header().msg_type(),
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL
        );
        let open: OpenStandardMiningChannel = binary_sv2::from_bytes(request.payload()).unwrap();
        (open.request_id, open.user_identity.as_utf8_or_hex())
    }

    fn standard_success(
        request_id: u32,
        channel_id: u32,
        group_channel_id: u32,
        prefix: &[u8],
    ) -> SerializedFrame {
        frame(Mining::OpenStandardMiningChannelSuccess(
            OpenStandardMiningChannelSuccess {
                request_id,
                channel_id,
                target: (&[0xffu8; 32]).into(),
                extranonce_prefix: prefix.try_into().unwrap(),
                group_channel_id,
            },
        ))
    }

    /// The sibling in the pool's jobs' merkle paths.
    const SIBLING: Hash = [3; 32];

    /// A future extended job, as a pool sends a group (one sibling).
    fn group_job(channel_id: u32, job_id: u32, coinbase: &[u8]) -> SerializedFrame {
        frame(Mining::NewExtendedMiningJob(NewExtendedMiningJob {
            channel_id,
            job_id,
            ntime_start: Sv2Option::new(None),
            version: 0x2000_0000,
            version_rolling_allowed: true,
            merkle_path: vec![(&SIBLING).into()].try_into().unwrap(),
            coinbase_tx_prefix: coinbase.try_into().unwrap(),
            coinbase_tx_suffix: [7u8; 8].as_slice().try_into().unwrap(),
        }))
    }

    /// The merkle root a pool gives a standard channel whose extranonce
    /// prefix is `prefix` for `group_job(_, _, coinbase)`.
    fn root(coinbase: &[u8], prefix: &[u8]) -> Hash {
        fold(
            double_sha256(&[coinbase, prefix, &[7u8; 8]].concat()),
            &[SIBLING],
        )
    }

    /// A future standard job with `merkle_root`.
    fn standard_job(channel_id: u32, job_id: u32, merkle_root: Hash) -> SerializedFrame {
        frame(Mining::NewMiningJob(NewMiningJob {
            channel_id,
            job_id,
            ntime_start: Sv2Option::new(None),
            version: 0x2000_0000,
            merkle_root: (&merkle_root).into(),
        }))
    }

    fn standard_share(channel_id: u32, sequence_number: u32, job_id: u32) -> SerializedFrame {
        frame(Mining::SubmitSharesStandard(SubmitSharesStandard {
            channel_id,
            sequence_number,
            job_id,
            nonce: 1,
            ntime: 1_700_000_001,
            version: 0x2000_0000,
        }))
    }

    /// A standard job the device got: its channel, job id, merkle root and
    /// whether it waits for its parent.
    fn device_standard_job(mut frame: SerializedFrame) -> (u32, u32, Hash, bool) {
        assert_eq!(frame.header().msg_type(), MESSAGE_TYPE_NEW_MINING_JOB);
        let job: NewMiningJob = binary_sv2::from_bytes(frame.payload()).unwrap();
        (
            job.channel_id,
            job.job_id,
            job.merkle_root.as_ref().try_into().unwrap(),
            job.is_future(),
        )
    }

    /// A parent the device got: its channel and job id.
    fn device_prev(mut frame: SerializedFrame) -> (u32, u32) {
        assert_eq!(
            frame.header().msg_type(),
            MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH
        );
        let prev: SetNewPrevHash = binary_sv2::from_bytes(frame.payload()).unwrap();
        (prev.channel_id, prev.job_id)
    }

    /// A standard share the pool got: its channel, sequence and job.
    fn pool_standard_share(mut frame: SerializedFrame) -> (u32, u32, u32) {
        assert_eq!(
            frame.header().msg_type(),
            MESSAGE_TYPE_SUBMIT_SHARES_STANDARD
        );
        let share: SubmitSharesStandard = binary_sv2::from_bytes(frame.payload()).unwrap();
        (share.channel_id, share.sequence_number, share.job_id)
    }

    /// The device's success, or refusal, of a share: its channel, sequence
    /// number and the refusal's code.
    fn verdict(mut frame: SerializedFrame) -> (u32, u32, Option<String>) {
        if frame.header().msg_type() == MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS {
            let ack: SubmitSharesSuccess = binary_sv2::from_bytes(frame.payload()).unwrap();
            return (ack.channel_id, ack.last_sequence_number, None);
        }
        let error: SubmitSharesError = binary_sv2::from_bytes(frame.payload()).unwrap();
        (
            error.channel_id,
            error.sequence_number,
            Some(error.error_code.as_utf8_or_hex()),
        )
    }

    fn share_refused(channel_id: u32, sequence_number: u32, code: &str) -> SerializedFrame {
        frame(Mining::SubmitSharesError(SubmitSharesError {
            channel_id,
            sequence_number,
            error_code: code.try_into().unwrap(),
        }))
    }

    /// The pool's job `job_id` (coinbase part `coinbase`) and its parent for
    /// a connection's standard lanes: one extended job and parent for the
    /// group 9 (`grouped`), or a standard job and parent for each lane in
    /// `lanes` (its channel and extranonce prefix). The device's frames.
    fn standard_work(
        relay: &mut Relay,
        grouped: bool,
        lanes: &[(u32, &[u8])],
        job_id: u32,
        coinbase: &[u8],
    ) -> Vec<SerializedFrame> {
        let mut frames = Vec::new();
        if grouped {
            frames.push(group_job(9, job_id, coinbase));
            frames.push(prev(9, job_id));
        } else {
            for (channel, prefix) in lanes {
                frames.push(standard_job(*channel, job_id, root(coinbase, prefix)));
            }
            for (channel, _) in lanes {
                frames.push(prev(*channel, job_id));
            }
        }
        frames
            .into_iter()
            .flat_map(|frame| split(relay.pool_frame(frame, T).unwrap()).1)
            .collect()
    }

    // The Pickaxe donation for a standard channel
    // What: an SV2 device on a standard channel (some Bitaxe firmware)
    // mines the donation for its share as an extended one does, whether
    // P2Pool sends each standard channel its own jobs or puts both lanes in
    // a group and sends the group extended jobs: the device's channel is
    // outside any group, each lane's job reaches it as a standard job whose
    // merkle root is over that lane's own extranonce prefix, under job ids
    // of the door's; at 100% it moves to the donation lane's job, its
    // shares reach the lane whose job they solved, and P2Pool's verdicts
    // (accepted or refused) come back under its channel and sequence
    // numbers, counted as donation or personal work.
    // Look here if: standard channels at the door get no work, mine one
    // lane only, or their shares reach the wrong channel.
    #[test]
    fn a_standard_channel_device_mines_the_donation_for_its_share_in_a_group_or_alone() {
        for grouped in [true, false] {
            let group = if grouped { 9 } else { 0 };
            let mut relay = relay("100");
            let payout = miner(2);
            let (up, _) = split(relay.device_frame(open_standard(7, &payout)).unwrap());
            let (request, identity) = opened_standard(up.into_iter().next().unwrap());
            assert_eq!(identity, share_identity(&payout));
            let (_, mut down) = split(
                relay
                    .pool_frame(standard_success(request, 5, group, &[5; 8]), T)
                    .unwrap(),
            );
            let reply: OpenStandardMiningChannelSuccess =
                binary_sv2::from_bytes(down[0].payload()).unwrap();
            assert_eq!(
                (reply.request_id, reply.channel_id, reply.group_channel_id),
                (7, 5, 0),
                "the device's channel is outside any group"
            );
            let own: &[(u32, &[u8])] = &[(5, &[5; 8])];
            let down = standard_work(&mut relay, grouped, own, 1, &[1; 8]);
            assert_eq!(down.len(), 2, "{grouped}: job and parent");
            let (channel, own_job, merkle_root, future) = device_standard_job(down[0].clone());
            assert_eq!(
                (channel, merkle_root, future),
                (5, root(&[1; 8], &[5; 8]), true)
            );
            assert_eq!(device_prev(down[1].clone()), (5, own_job));
            // A share on its own job goes to its own channel.
            let (up, _) = split(relay.device_frame(standard_share(5, 40, own_job)).unwrap());
            assert_eq!(pool_standard_share(up[0].clone()), (5, 0, 1));
            // The donation lane opens beside it, a standard channel too.
            let (up, down) = split(relay.tick(Instant::now()).unwrap());
            assert!(down.is_empty());
            let (request, identity) = opened_standard(up.into_iter().next().unwrap());
            assert_eq!(
                identity,
                share_identity(crate::donation::bch::address(NETWORK))
            );
            let (up, down) = split(
                relay
                    .pool_frame(standard_success(request, 6, group, &[6; 8]), T)
                    .unwrap(),
            );
            assert!(up.is_empty() && down.is_empty(), "the lane is the door's");
            // The next job reaches both lanes; the device mines its own.
            let both: &[(u32, &[u8])] = &[(5, &[5; 8]), (6, &[6; 8])];
            let down = standard_work(&mut relay, grouped, both, 2, &[2; 8]);
            assert_eq!(down.len(), 2, "{grouped}: its own job and parent");
            let (_, next_own, merkle_root, _) = device_standard_job(down[0].clone());
            assert_eq!(merkle_root, root(&[2; 8], &[5; 8]));
            // At 100% it moves to the donation lane's job.
            let (_, down) = split(relay.tick(Instant::now()).unwrap());
            assert_eq!(down.len(), 3, "target, job, parent");
            assert_eq!(down[0].clone().header().msg_type(), MESSAGE_TYPE_SET_TARGET);
            let (channel, donation_job, merkle_root, future) = device_standard_job(down[1].clone());
            assert_eq!(
                (channel, merkle_root, future),
                (5, root(&[2; 8], &[6; 8]), true),
                "{grouped}: the donation lane's extranonce in the merkle root"
            );
            assert_ne!(donation_job, next_own);
            assert_eq!(device_prev(down[2].clone()), (5, donation_job));
            // Its shares go to the donation lane, under the pool's job id.
            let (up, _) = split(
                relay
                    .device_frame(standard_share(5, 41, donation_job))
                    .unwrap(),
            );
            assert_eq!(pool_standard_share(up[0].clone()), (6, 0, 2));
            let (up, _) = split(
                relay
                    .device_frame(standard_share(5, 42, donation_job))
                    .unwrap(),
            );
            assert_eq!(pool_standard_share(up[0].clone()), (6, 1, 2));
            // The verdicts come back under the device's channel and sequence.
            let (_, down) = split(relay.pool_frame(ack(6, 0), T).unwrap());
            assert_eq!(verdict(down[0].clone()), (5, 41, None));
            let (_, down) = split(
                relay
                    .pool_frame(share_refused(6, 1, "difficulty-too-low"), T)
                    .unwrap(),
            );
            assert_eq!(
                verdict(down[0].clone()),
                (5, 42, Some("difficulty-too-low".into()))
            );
            let (_, down) = split(relay.pool_frame(ack(5, 0), T).unwrap());
            assert_eq!(verdict(down[0].clone()), (5, 40, None));
            assert!(relay.noted.work.donation > 0.0 && relay.noted.work.personal > 0.0);
            assert!(matches!(
                relay.noted.verdicts.as_slice(),
                [
                    ShareEvent::Accepted(_),
                    ShareEvent::Rejected("difficulty-too-low"),
                    ShareEvent::Accepted(_)
                ]
            ));
            // Its own lane's job is gone with the switch.
            let (up, down) = split(relay.device_frame(standard_share(5, 43, next_own)).unwrap());
            assert!(up.is_empty());
            assert_eq!(
                verdict(down[0].clone()),
                (5, 43, Some("invalid-job-id".into()))
            );
        }
    }

    /// The device's standard channel `channel` opened at the pool as the
    /// same channel (no group, prefix `[channel; 8]`) with job 1 and its
    /// parent; the device's job id.
    fn open_standard_device(relay: &mut Relay, request: u32, identity: &str, channel: u32) -> u32 {
        let (up, _) = split(
            relay
                .device_frame(open_standard(request, identity))
                .unwrap(),
        );
        let (pool_request, _) = opened_standard(up.into_iter().next().unwrap());
        let prefix = [channel as u8; 8];
        relay
            .pool_frame(standard_success(pool_request, channel, 0, &prefix), T)
            .unwrap();
        let down = standard_work(relay, false, &[(channel, &prefix)], 1, &[1; 8]);
        assert_eq!(down.len(), 2);
        device_standard_job(down[0].clone()).1
    }

    // One donation, the higher rate, for standard channels
    // What: as for extended channels, a standard-channel miner's typed
    // `,pickaxe-donation=0` leaves the server's 2%; a joining Pickaxe's
    // donation channel opened as a standard channel gets no lane and its
    // accepted work is credited (1.5%), so the door's lane, a standard
    // channel under the donation key's share address, takes the rest
    // (0.51% of the miner's own work).
    // Look here if: standard channels pay another rate than extended ones.
    #[test]
    fn a_standard_channel_pays_the_higher_rate_once_with_its_own_donation_credited() {
        let mut relay = relay("2");
        let payout = miner(2);
        let own_job = open_standard_device(
            &mut relay,
            1,
            &format!("{payout}.rig,pickaxe-donation=0"),
            5,
        );
        assert_eq!(relay.rates(), (rate("2"), rate("0"), rate("2")));
        let donation = crate::donation::bch::address(NETWORK);
        let donation_job = open_standard_device(&mut relay, 2, donation, 6);
        assert!(relay.channels[&6].pays_donation);
        // 3 shares of 200 on the donation channel, acknowledged one by one.
        let mut sequence = [0u32, 0u32];
        for index in 0..200u32 {
            let (channel, job_id, slot) = if index % 66 == 0 && index < 198 {
                (6, donation_job, 1)
            } else {
                (5, own_job, 0)
            };
            let (up, _) = split(
                relay
                    .device_frame(standard_share(channel, index, job_id))
                    .unwrap(),
            );
            assert_eq!(
                pool_standard_share(up[0].clone()),
                (channel, sequence[slot], 1)
            );
            relay.pool_frame(ack(channel, sequence[slot]), T).unwrap();
            sequence[slot] += 1;
        }
        relay.device_frame(standard_share(5, 200, own_job)).unwrap();
        relay.pool_frame(ack(5, sequence[0]), T + 300).unwrap();
        assert_eq!(relay.rates(), (rate("2"), rate("1.5"), rate("0.51")));
        let (up, _) = split(relay.tick(Instant::now()).unwrap());
        assert_eq!(relay.noted.terms, Some((rate("2"), rate("1.5"))));
        // The miner's channel gets a standard donation lane; the donation
        // channel none.
        assert_eq!(up.len(), 1);
        let (_, identity) = opened_standard(up[0].clone());
        assert_eq!(identity, share_identity(donation));
        assert!(matches!(relay.channels[&5].donation, Slot::Requested));
        assert!(matches!(relay.channels[&6].donation, Slot::Off));
    }

    fn close(channel_id: u32) -> SerializedFrame {
        frame(Mining::CloseChannel(CloseChannel {
            channel_id,
            reason_code: "bye".try_into().unwrap(),
        }))
    }

    /// The channels of the frames for the pool, each a CloseChannel.
    fn closes(up: Vec<SerializedFrame>) -> Vec<u32> {
        up.into_iter()
            .map(|mut frame| {
                assert_eq!(frame.header().msg_type(), MESSAGE_TYPE_CLOSE_CHANNEL);
                let close: CloseChannel = binary_sv2::from_bytes(frame.payload()).unwrap();
                close.channel_id
            })
            .collect()
    }

    /// The donation lane of the device channel `down` opened as
    /// `pool_channel` (size 8) with job 3 and its parent, and the device
    /// moved to it (at 100%); the device's job id.
    fn open_donation(relay: &mut Relay, down: u32, pool_channel: u32) -> u32 {
        let (up, _) = split(relay.tick(Instant::now()).unwrap());
        let (request, _, _) = opened(up.into_iter().next().unwrap());
        let prefix = [pool_channel as u8; 4];
        relay
            .pool_frame(success(request, pool_channel, 8, &prefix), T)
            .unwrap();
        relay.pool_frame(job(pool_channel, 3, &[2; 8]), T).unwrap();
        relay.pool_frame(prev(pool_channel, 3), T).unwrap();
        let (_, frames) = split(relay.tick(Instant::now()).unwrap());
        let (channel, job_id, _) = device_job(frames[1].clone());
        assert_eq!(channel, down);
        job_id
    }

    /// `frame`'s job as one on the parent in force whose times start at
    /// `start`.
    fn starting(mut frame: SerializedFrame, start: u32) -> SerializedFrame {
        if frame.header().msg_type() == MESSAGE_TYPE_NEW_MINING_JOB {
            let mut job: NewMiningJob = binary_sv2::from_bytes(frame.payload()).unwrap();
            job.ntime_start = Sv2Option::new(Some(start));
            return mining(Mining::NewMiningJob(job)).unwrap();
        }
        let mut job: NewExtendedMiningJob = binary_sv2::from_bytes(frame.payload()).unwrap();
        job.ntime_start = Sv2Option::new(Some(start));
        mining(Mining::NewExtendedMiningJob(job)).unwrap()
    }

    /// The job id and start time of the parent the device got.
    fn parent_start(mut frame: SerializedFrame) -> (u32, u32) {
        let prev: SetNewPrevHash = binary_sv2::from_bytes(frame.payload()).unwrap();
        (prev.job_id, prev.ntime_start)
    }

    // A switch never starts a device before its job's own time
    // What: the donation lane's newest job starts one second before, at or
    // one second after its parent, or is the parent's own future job. The
    // device is moved to it: the parent it gets starts at the later of the
    // two, on an extended and on a standard channel, whether the pool sends
    // that one its own jobs or its group's. A parent activating a future
    // job, on the lane the device mines, passes with its time unchanged.
    // Look here if: P2Pool refuses shares as `invalid-ntime` after a switch.
    #[test]
    fn a_switch_keeps_the_jobs_own_start_time() {
        const PARENT: u32 = 1_700_000_000;
        for (own, expected) in [
            (None, PARENT),
            (Some(PARENT - 1), PARENT),
            (Some(PARENT), PARENT),
            (Some(PARENT + 1), PARENT + 1),
        ] {
            // An extended channel.
            let mut relay = relay("100");
            open_device(&mut relay, 1, &miner(2), 5);
            let (up, _) = split(relay.tick(Instant::now()).unwrap());
            let (request, _, _) = opened(up.into_iter().next().unwrap());
            relay
                .pool_frame(success(request, 6, 8, &[6; 4]), T)
                .unwrap();
            relay.pool_frame(job(6, 3, &[2; 8]), T).unwrap();
            relay.pool_frame(prev(6, 3), T).unwrap();
            if let Some(start) = own {
                let newer = starting(job(6, 4, &[2; 8]), start);
                relay.pool_frame(newer, T).unwrap();
            }
            let (_, down) = split(relay.tick(Instant::now()).unwrap());
            assert_eq!(down.len(), 3, "target, job, parent");
            let (_, job_id, _) = device_job(down[1].clone());
            assert_eq!(parent_start(down[2].clone()), (job_id, expected), "{own:?}");
            // On the lane it mines, a new parent keeps its own time.
            relay.pool_frame(job(6, 5, &[2; 8]), T).unwrap();
            let (_, down) = split(relay.pool_frame(prev(6, 5), T).unwrap());
            assert_eq!(parent_start(down[0].clone()).1, PARENT);

            // A standard channel, with its own jobs or its group's.
            for grouped in [false, true] {
                let group = if grouped { 9 } else { 0 };
                let mut relay = relay_at("100");
                let (up, _) = split(relay.device_frame(open_standard(1, &miner(2))).unwrap());
                let (request, _) = opened_standard(up.into_iter().next().unwrap());
                relay
                    .pool_frame(standard_success(request, 5, group, &[5; 8]), T)
                    .unwrap();
                standard_work(&mut relay, grouped, &[(5, &[5; 8])], 1, &[1; 8]);
                let (up, _) = split(relay.tick(Instant::now()).unwrap());
                let (request, _) = opened_standard(up.into_iter().next().unwrap());
                relay
                    .pool_frame(standard_success(request, 6, group, &[6; 8]), T)
                    .unwrap();
                standard_work(&mut relay, grouped, &[(6, &[6; 8])], 3, &[2; 8]);
                if let Some(start) = own {
                    let newer = if grouped {
                        group_job(9, 4, &[2; 8])
                    } else {
                        standard_job(6, 4, root(&[2; 8], &[6; 8]))
                    };
                    relay.pool_frame(starting(newer, start), T).unwrap();
                }
                let (_, down) = split(relay.tick(Instant::now()).unwrap());
                assert_eq!(down.len(), 3, "target, job, parent");
                let (_, job_id, _, _) = device_standard_job(down[1].clone());
                assert_eq!(
                    parent_start(down[2].clone()),
                    (job_id, expected),
                    "{own:?}, grouped: {grouped}"
                );
            }
        }
    }

    // A donation lane closes with its device channel
    // What: the device closes its channel while mining the donation: both
    // its channel and its donation lane close at P2Pool, and nothing more
    // goes on either (P2Pool's late jobs, parents, targets and verdicts
    // reach no one; the device's share on the old job is refused here; no
    // lane is asked for again). A donation lane P2Pool opens after its
    // device channel closed, or too small for the device's extranonce, is
    // closed as soon as P2Pool answers. When P2Pool closes the device's
    // channel, its donation lane closes too; when the connection ends,
    // every channel closes with its donation lane.
    // Look here if: donation channels stay open at P2Pool after their
    // device left.
    #[test]
    fn a_donation_lane_closes_at_p2pool_with_its_device_channel_and_nothing_more_goes_on_it() {
        let mut relay = relay("100");
        open_device(&mut relay, 1, &miner(2), 5);
        let donation_job = open_donation(&mut relay, 5, 6);
        let (up, _) = split(relay.device_frame(share(5, 1, donation_job)).unwrap());
        assert_eq!(pool_share(up[0].clone()).0, 6, "a share waits on the lane");
        let (up, down) = split(relay.device_frame(close(5)).unwrap());
        assert!(down.is_empty());
        assert_eq!(closes(up), vec![5, 6]);
        for late in [
            job(6, 4, &[3; 8]),
            prev(6, 4),
            ack(6, 0),
            share_refused(6, 0, "stale-share"),
            job(5, 4, &[3; 8]),
            prev(5, 4),
            ack(5, 0),
            frame(Mining::SetTarget(SetTarget {
                channel_id: 6,
                target: (&[0x7fu8; 32]).into(),
            })),
        ] {
            assert!(relay.pool_frame(late, T).unwrap().is_empty());
        }
        let (up, mut down) = split(relay.device_frame(share(5, 2, donation_job)).unwrap());
        assert!(up.is_empty());
        let error: SubmitSharesError = binary_sv2::from_bytes(down[0].payload()).unwrap();
        assert_eq!(error.error_code.as_ref(), b"invalid-channel-id");
        assert!(relay.tick(Instant::now()).unwrap().is_empty());
        assert!(relay.noted.verdicts.is_empty(), "no late verdict counted");
        // A lane still being opened is closed once P2Pool answers.
        open_device(&mut relay, 2, &miner(3), 7);
        let (up, _) = split(relay.tick(Instant::now()).unwrap());
        let (request, _, _) = opened(up.into_iter().next().unwrap());
        let (up, _) = split(relay.device_frame(close(7)).unwrap());
        assert_eq!(closes(up), vec![7]);
        let (up, down) = split(
            relay
                .pool_frame(success(request, 8, 8, &[8; 4]), T)
                .unwrap(),
        );
        assert!(down.is_empty());
        assert_eq!(closes(up), vec![8]);
        assert!(relay.pool_frame(job(8, 1, &[1; 8]), T).unwrap().is_empty());
        // A lane too small for the device's 8 bytes is closed, not used.
        open_device(&mut relay, 3, &miner(4), 9);
        let (up, _) = split(relay.tick(Instant::now()).unwrap());
        let (request, _, _) = opened(up.into_iter().next().unwrap());
        let (up, down) = split(
            relay
                .pool_frame(success(request, 10, 4, &[10; 4]), T)
                .unwrap(),
        );
        assert!(down.is_empty());
        assert_eq!(closes(up), vec![10]);
        assert!(matches!(relay.channels[&9].donation, Slot::Unavailable));
        assert!(relay.tick(Instant::now()).unwrap().is_empty());
        // P2Pool closes a device's channel: its donation lane closes too.
        open_device(&mut relay, 4, &miner(5), 11);
        open_donation(&mut relay, 11, 12);
        let (up, mut down) = split(relay.pool_frame(close(11), T).unwrap());
        assert_eq!(closes(up), vec![12]);
        let closed: CloseChannel = binary_sv2::from_bytes(down[0].payload()).unwrap();
        assert_eq!(closed.channel_id, 11);
        // The connection ends: each channel closes with its donation lane.
        open_device(&mut relay, 5, &miner(6), 13);
        open_donation(&mut relay, 13, 14);
        let (up, down) = split(relay.close().unwrap());
        assert!(down.is_empty());
        assert_eq!(closes(up), vec![9, 13, 14]);
        assert!(relay.pool_frame(job(14, 5, &[1; 8]), T).unwrap().is_empty());
    }

    // A length P2Pool cannot use is refused with P2Pool's own code.
    #[test]
    fn a_login_with_an_unusable_coinbase_length_is_refused_as_p2pool_does() {
        let logins = MinerLogins {
            network: NETWORK,
            p2pool: true,
        };
        let refused = |login: String| miner_login(logins, &login).unwrap_err();
        let length = refused(format!("{},max-coinbase=499", miner(1)));
        assert_eq!(refusal_code(&length), "invalid-max-coinbase");
        let donation = refused(format!("{},donation=0.25", miner(1)));
        assert_eq!(refusal_code(&donation), "invalid-donation");
    }

    // The donation's jobs go to the same device, on either of the
    // donation's identities; a login without a length adds none.
    #[test]
    fn the_donation_lane_names_the_length_the_devices_login_does() {
        let address = crate::donation::bch::address(NETWORK);
        for (typed, named) in [
            (",max-coinbase=900", ",max-coinbase=900"),
            (",Max-Coinbase=900;donation=2", ",max-coinbase=900"),
            ("", ""),
        ] {
            let mut relay = relay("100");
            open_device(&mut relay, 7, &format!("{}{typed}", miner(2)), 5);
            let (up, _) = split(relay.tick(Instant::now()).unwrap());
            let (request, identity, _) = opened(up.into_iter().next().unwrap());
            assert_eq!(identity, format!("{}{named}", share_identity(address)));
            let refused = frame(Mining::OpenMiningChannelError(OpenMiningChannelError {
                request_id: request,
                error_code: "invalid-share-address".try_into().unwrap(),
            }));
            let (up, _) = split(relay.pool_frame(refused, T).unwrap());
            let (_, identity, _) = opened(up.into_iter().next().unwrap());
            assert_eq!(identity, format!("{address}{named}"));
        }
    }

    // One donation, the higher rate, at the door
    // What: a typed `,pickaxe-donation=0` leaves the server's 2%; a joining
    // Pickaxe's donation channel (its login the donation's address) opens
    // under the donation key's share address and gets no lane of its own;
    // once a bucket closes with its accepted work at 1.5% of the
    // connection's, the credit is 1.5% and the door's lane takes 0.51% of
    // the miner's own work (0.5% of all of it). A P2SH payout and a second
    // channel naming another donation are refused.
    // Look here if: `Relay::rates`, `own_donation` use or `login` change.
    #[test]
    fn a_joining_pickaxes_visible_donation_is_credited_and_a_typed_zero_lowers_nothing() {
        let mut relay = relay("2");
        let payout = miner(2);
        let own_job = open_device(
            &mut relay,
            1,
            &format!("{payout}.rig,pickaxe-donation=0"),
            5,
        );
        assert_eq!(relay.rates(), (rate("2"), rate("0"), rate("2")));
        let donation = crate::donation::bch::address(NETWORK);
        let donation_job = open_device(&mut relay, 2, donation, 6);
        assert!(relay.channels[&6].pays_donation);
        // 3 shares of 200 on the donation channel, acknowledged one by one.
        let mut sequence = [0u32, 0u32];
        for index in 0..200u32 {
            let (channel, job_id, slot) = if index % 66 == 0 && index < 198 {
                (6, donation_job, 1)
            } else {
                (5, own_job, 0)
            };
            relay.device_frame(share(channel, index, job_id)).unwrap();
            relay.pool_frame(ack(channel, sequence[slot]), T).unwrap();
            sequence[slot] += 1;
        }
        // The next bucket: one more of the miner's own.
        relay.device_frame(share(5, 200, own_job)).unwrap();
        relay.pool_frame(ack(5, sequence[0]), T + 300).unwrap();
        assert_eq!(relay.rates(), (rate("2"), rate("1.5"), rate("0.51")));
        relay.tick(Instant::now()).unwrap();
        assert_eq!(relay.noted.terms, Some((rate("2"), rate("1.5"))));
        // The donation channel never gets a donation lane of its own.
        assert!(matches!(relay.channels[&6].donation, Slot::Off));
        // Refusals: a P2SH payout, and another donation on the connection.
        let p2sh = crate::tx::cashaddr_with_version(8, &[4; 20], NETWORK);
        let (_, mut down) = split(relay.device_frame(open(3, &p2sh)).unwrap());
        let error: OpenMiningChannelError = binary_sv2::from_bytes(down[0].payload()).unwrap();
        assert_eq!(error.error_code.as_ref(), b"p2pkh-payout-required");
        let (_, mut down) = split(
            relay
                .device_frame(open(4, &format!("{payout},donation=3")))
                .unwrap(),
        );
        let error: OpenMiningChannelError = binary_sv2::from_bytes(down[0].payload()).unwrap();
        assert_eq!(error.error_code.as_ref(), b"donation-mismatch");
        // A login naming more raises the rate.
        let mut more = relay_at("1.5");
        open_device(&mut more, 1, &format!("{payout},donation=3"), 5);
        assert_eq!(more.rates().0, rate("3"));
    }

    // The proxy's own account at the remote pool
    // What: where the upstream names no per-miner logins (a --upstream
    // pool), a device's channel opens under the configured identity — the
    // `--upstream-user` or payout address — while the workers page still
    // shows the device's own typed name. A BCH P2Pool node's
    // share-address refusal earns one retry under
    // `<identity>,p2p=<share address>`, which the device never sees; the
    // second refusal reaches it under its own request id.
    // Why: the device's typed username is no account at the remote pool,
    // so every SV2 channel would be refused there while the SV1 devices of
    // the same run mine under the configured identity (`sv1::open`).
    // Look here if: an --upstream run's SV2 channels are refused, or a
    // device waits on a channel the pool refused twice.
    #[test]
    fn a_pool_mode_channel_opens_under_the_upstream_identity_and_once_more_with_a_share() {
        let identity = miner(7);
        let mut relay = pool_relay(&identity);
        // The device asks under its own name; the pool gets the account.
        let (up, down) = split(relay.device_frame(open(3, "rig1")).unwrap());
        assert!(down.is_empty());
        let (request, asked, _) = opened(up.into_iter().next().unwrap());
        assert_eq!(asked, identity);
        // The success comes back under the device's own request id, and
        // the workers page learns the device's name, not the account.
        let (_, mut down) = split(
            relay
                .pool_frame(success(request, 4, 8, &[4; 4]), T)
                .unwrap(),
        );
        let reply: OpenExtendedMiningChannelSuccess =
            binary_sv2::from_bytes(down[0].payload()).unwrap();
        assert_eq!(reply.request_id, 3);
        assert_eq!(relay.noted.name.as_deref(), Some("rig1"));
        // A node that needs a share address: asked once more the other
        // way, under the same door request id.
        let refused = |request: u32| {
            frame(Mining::OpenMiningChannelError(OpenMiningChannelError {
                request_id: request,
                error_code: "share-address-required".try_into().unwrap(),
            }))
        };
        let (up, down) = split(relay.device_frame(open(3, "rig2")).unwrap());
        let (second, _, _) = opened(up.into_iter().next().unwrap());
        assert!(down.is_empty());
        let (up, down) = split(relay.pool_frame(refused(second), T).unwrap());
        assert!(down.is_empty(), "the device never sees the refusal");
        let (again, asked, _) = opened(up.into_iter().next().unwrap());
        assert_eq!(again, second);
        assert_eq!(asked, share_identity(&identity));
        // The second refusal is the device's own, under its request id.
        let (up, mut down) = split(relay.pool_frame(refused(second), T).unwrap());
        assert!(up.is_empty());
        let error: OpenMiningChannelError = binary_sv2::from_bytes(down[0].payload()).unwrap();
        assert_eq!(error.request_id, 3);
        assert_eq!(error.error_code.as_ref(), b"share-address-required");
    }

    /// The device asks for `asked` and the pool grants `granted`, through
    /// the door unchanged.
    fn negotiate(relay: &mut Relay, asked: &[u16], granted: &[u16]) {
        let request = RequestExtensions {
            request_id: 4,
            requested: asked.to_vec(),
        };
        let (mut up, _) = split(relay.device_frame(request.frame().unwrap()).unwrap());
        assert_eq!(RequestExtensions::decode(up[0].payload()), Some(request));
        let success = RequestExtensionsSuccess {
            request_id: 4,
            supported: granted.to_vec(),
        };
        let (_, mut down) = split(relay.pool_frame(success.frame().unwrap(), T).unwrap());
        assert_eq!(
            RequestExtensionsSuccess::decode(down[0].payload()),
            Some(success)
        );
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

    /// `size` suffix bytes, each run its own.
    fn suffix(size: usize) -> Vec<u8> {
        (0..size).map(|at| (at % 251) as u8).collect()
    }

    /// A future extended job whose suffix is `suffix`, as a pool sends it:
    /// the chunks, then the job.
    fn large_job(channel_id: u32, job_id: u32, suffix: &[u8]) -> Vec<SerializedFrame> {
        let (chunks, tail) = chunks::split(suffix, NewExtendedMiningJobCoinbaseSuffix::HEAD);
        let mut frames: Vec<_> = chunks
            .into_iter()
            .map(|bytes| chunk(channel_id, job_id, bytes))
            .collect();
        let mut core = job(channel_id, job_id, &[1; 8]);
        let mut core: NewExtendedMiningJob = binary_sv2::from_bytes(core.payload()).unwrap();
        core.coinbase_tx_suffix = tail.try_into().unwrap();
        frames.push(frame(Mining::NewExtendedMiningJob(core)));
        frames
    }

    /// What the device gets of `frames` from the pool.
    fn relayed(relay: &mut Relay, frames: Vec<SerializedFrame>) -> Vec<SerializedFrame> {
        frames
            .into_iter()
            .flat_map(|frame| split(relay.pool_frame(frame, T).unwrap()).1)
            .collect()
    }

    /// The job the device got in `frames`, chunks first: its id, the chunks
    /// and the whole suffix, all on the device's channel `channel`.
    fn device_large_job(frames: &[SerializedFrame], channel: u32) -> (u32, usize, Vec<u8>) {
        let (last, chunks) = frames.split_last().unwrap();
        let mut last = last.clone();
        let job: NewExtendedMiningJob = binary_sv2::from_bytes(last.payload()).unwrap();
        assert_eq!(job.channel_id, channel);
        let mut whole = Vec::new();
        for frame in chunks {
            let mut frame = frame.clone();
            assert_eq!(frame.header().ext_type(), 0xCC54);
            let chunk = NewExtendedMiningJobCoinbaseSuffix::decode(frame.payload()).unwrap();
            assert_eq!((chunk.channel_id, chunk.job_id), (channel, job.job_id));
            whole.extend(chunk.chunk);
        }
        whole.extend(job.coinbase_tx_suffix.as_ref());
        (job.job_id, chunks.len(), whole)
    }

    /// Opens the donation lane beside the device's only channel as the
    /// pool's channel `channel`, with no job yet.
    fn open_idle_donation(relay: &mut Relay, channel: u32) {
        let (up, _) = split(relay.tick(Instant::now()).unwrap());
        let (request, _, _) = opened(up.into_iter().next().unwrap());
        relay
            .pool_frame(success(request, channel, 8, &[channel as u8; 4]), T)
            .unwrap();
    }

    // A large coinbase through the door
    // What: a job whose suffix is 65,535 bytes reaches the device with no
    // chunk and one of 65,536 with one, whole, under the device's channel
    // and the door's job id; its share goes back under the pool's. Chunks of
    // the donation lane's job stay at the door while the device mines its
    // own lane, and come with the job when it moves there.
    // Look here if: `job_out`, `pool_extension` or the chunk rules change
    // (CHIP conformance CB-01, CB-02).
    #[test]
    fn a_large_coinbase_reaches_the_device_whole_under_its_own_job() {
        let mut relay = relay("100");
        negotiate(&mut relay, &[LARGE_TEMPLATES], &[LARGE_TEMPLATES]);
        assert!(relay.large());
        open_device(&mut relay, 1, &miner(2), 5);
        for (pool_job, size, chunks) in [(12, 65_535, 0), (13, 65_536, 1), (14, 900_000, 1)] {
            let down = relayed(&mut relay, large_job(5, pool_job, &suffix(size)));
            let (job_id, count, whole) = device_large_job(&down, 5);
            assert_eq!((count, whole == suffix(size)), (chunks, true), "{size}");
            assert_ne!(job_id, pool_job);
            let down = relayed(&mut relay, vec![prev(5, pool_job)]);
            assert_eq!(device_prev(down[0].clone()), (5, job_id));
            let (up, _) = split(relay.device_frame(share(5, 9, job_id)).unwrap());
            assert_eq!(pool_share(up[0].clone()).2, pool_job);
        }
        open_idle_donation(&mut relay, 6);
        let mut donation = large_job(6, 8, &suffix(70_000));
        donation.push(prev(6, 8));
        assert!(relayed(&mut relay, donation).is_empty(), "the door's");
        let (_, down) = split(relay.tick(Instant::now()).unwrap());
        assert_eq!(down.len(), 4, "target, chunk, job, parent");
        let (job_id, _, whole) = device_large_job(&down[1..3], 5);
        assert_eq!(whole, suffix(70_000));
        assert_eq!(device_prev(down[3].clone()), (5, job_id));
    }

    // What: a standard channel in a group gets the merkle root of the whole
    // coinbase, the group job's chunks included.
    #[test]
    fn a_standard_channel_hashes_a_group_jobs_chunks() {
        let mut relay = relay("0");
        negotiate(&mut relay, &[LARGE_TEMPLATES], &[LARGE_TEMPLATES]);
        let (up, _) = split(relay.device_frame(open_standard(1, &miner(2))).unwrap());
        let (request, _) = opened_standard(up.into_iter().next().unwrap());
        relay
            .pool_frame(standard_success(request, 5, 9, &[5; 8]), T)
            .unwrap();
        let down = relayed(&mut relay, large_job(9, 1, &suffix(65_536)));
        assert_eq!(down.len(), 1, "no chunk for a standard channel");
        let (_, _, merkle_root, _) = device_standard_job(down[0].clone());
        let coinbase = [&[1u8; 8][..], &[5; 8], &suffix(65_536)].concat();
        assert_eq!(merkle_root, double_sha256(&coinbase));
    }

    // What: another job of the channel, or a new parent, drops the chunks
    // of a job that never came (CHIP "Chunking Rules" rule 9): the later job
    // is its own suffix alone. A channel id the pool gives again starts over.
    #[test]
    fn stale_chunks_are_dropped() {
        let mut relay = relay("0");
        negotiate(&mut relay, &[LARGE_TEMPLATES], &[LARGE_TEMPLATES]);
        open_device(&mut relay, 1, &miner(2), 5);
        let core = |job| large_job(5, job, &suffix(10));
        let own = |down: &[SerializedFrame]| device_large_job(down, 5).2 == suffix(10);
        relayed(&mut relay, vec![chunk(5, 2, &[9; 100])]);
        assert!(own(&relayed(&mut relay, core(3))), "another job");
        assert!(own(&relayed(&mut relay, core(2))), "its chunks are gone");
        relayed(
            &mut relay,
            vec![chunk(5, 4, &[9; 100]), chunk(5, 6, &[9; 100])],
        );
        assert!(own(&relayed(&mut relay, core(4))), "a chunk of another job");
        relayed(&mut relay, vec![chunk(5, 7, &[9; 100]), prev(5, 4)]);
        assert!(own(&relayed(&mut relay, core(7))), "a new parent");
        // A closed channel's chunks go nowhere, and its ids start over.
        relay
            .device_frame(frame(Mining::CloseChannel(CloseChannel {
                channel_id: 5,
                reason_code: "bye".try_into().unwrap(),
            })))
            .unwrap();
        assert!(relayed(&mut relay, vec![chunk(5, 1, &[9; 100])]).is_empty());
        open_device(&mut relay, 2, &miner(2), 5);
        let down = relayed(&mut relay, large_job(5, 2, &suffix(65_536)));
        assert_eq!(device_large_job(&down, 5).2, suffix(65_536));
    }

    // What: a whole coinbase of the size limit passes and one byte more
    // ends the connection; so do an empty chunk, a chunk after its job, one
    // without the channel bit, another 0x4C54 message, a frame of an
    // extension the pool did not grant (or the device did not ask for), and
    // a device's own 0x4C54 message.
    // Look here if: the rules of CHIP "Handshake Rules" 5 or "Chunking
    // Rules" 1, 5 and 6 change.
    #[test]
    fn frames_that_break_the_extensions_rules_end_the_connection() {
        let ready = |asked: &[u16], granted: &[u16]| {
            let mut relay = relay("0");
            negotiate(&mut relay, asked, granted);
            open_device(&mut relay, 1, &miner(2), 5);
            relay
        };
        let large = || ready(&[LARGE_TEMPLATES], &[LARGE_TEMPLATES]);
        // The job's own 8 bytes, the pool's 4-byte prefix and 8 miner bytes.
        let most = MAX_TX_SIZE as usize - 8 - 4 - 8;
        assert!(!relayed(&mut large(), large_job(5, 2, &suffix(most))).is_empty());
        let mut over = large_job(5, 2, &suffix(most + 1));
        let mut relay = large();
        let last = over.pop().unwrap();
        relayed(&mut relay, over);
        assert!(relay.pool_frame(last, T).is_err());
        let raw = |kind, channel, payload: &[u8]| {
            extension_frame(LARGE_TEMPLATES, kind, channel, payload).unwrap()
        };
        let suffix_kind = NEW_EXTENDED_MINING_JOB_COINBASE_SUFFIX;
        let mut good = chunk(5, 2, &[1]);
        let good = good.payload().to_vec();
        assert!(large().pool_frame(raw(suffix_kind, true, &good), T).is_ok());
        for bad in [
            raw(suffix_kind, true, &[5, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0]),
            raw(suffix_kind, true, &good[..good.len() - 1]),
            raw(suffix_kind, false, &good),
            raw(0x06, true, &good),
            chunk(5, 1, &[1]),
            extension_frame(MERGE_DISCLOSURE, WIN_PROOF, true, &[0; 8]).unwrap(),
        ] {
            assert!(large().pool_frame(bad, T).is_err());
        }
        for (asked, granted) in [(&[LARGE_TEMPLATES][..], &[][..]), (&[], &[LARGE_TEMPLATES])] {
            let mut relay = ready(asked, granted);
            assert!(!relay.large());
            assert!(relay.pool_frame(chunk(5, 2, &[1]), T).is_err());
        }
        assert!(large().device_frame(raw(0x06, true, &good)).is_err());
        assert!(large()
            .device_frame(extension_frame(MERGE_DISCLOSURE, 0, true, &good).unwrap())
            .is_err());
        // An extension the CHIP does not name passes, as before.
        let other = extension_frame(0x0777, 0, false, &[1]).unwrap();
        assert_eq!(split(large().pool_frame(other, T).unwrap()).1.len(), 1);
    }

    // What: a job's token leaves reach the device under its own channel and
    // job id, right after the job; the donation lane's only once the device
    // mines that lane, between its job and parent. A win's proof names the
    // job the device mined, even after a new parent; a proof for a job it
    // never had goes nowhere.
    // Look here if: a device at the door cannot match leaves to its jobs.
    #[test]
    fn token_leaves_and_proofs_name_the_devices_job() {
        let disclosed = |kind, channel: u32, job: u32| {
            let bytes = [&channel.to_le_bytes()[..], &job.to_le_bytes(), &[7; 40]].concat();
            extension_frame(MERGE_DISCLOSURE, kind, true, &bytes).unwrap()
        };
        let named = |frame: &SerializedFrame| {
            let mut frame = frame.clone();
            assert_eq!(frame.header().ext_type(), 0xCD4D);
            let payload = frame.payload();
            assert_eq!(payload[8..], [7; 40]);
            let word = |at: usize| u32::from_le_bytes(payload[at..at + 4].try_into().unwrap());
            (word(0), word(4))
        };
        let mut relay = relay("100");
        negotiate(&mut relay, &[MERGE_DISCLOSURE], &[MERGE_DISCLOSURE]);
        let first = open_device(&mut relay, 1, &miner(2), 5);
        let down = relayed(&mut relay, vec![disclosed(JOB_LEAVES, 5, 1)]);
        assert_eq!(named(&down[0]), (5, first));
        let down = relayed(&mut relay, vec![job(5, 2, &[1; 8]), prev(5, 2)]);
        let (_, second, _) = device_job(down[0].clone());
        let proofs = vec![
            disclosed(WIN_PROOF, 5, 1),
            disclosed(WIN_PROOF, 5, 2),
            disclosed(WIN_PROOF, 5, 99),
        ];
        let down = relayed(&mut relay, proofs);
        let names: Vec<_> = down.iter().map(named).collect();
        assert_eq!(names, vec![(5, first), (5, second)]);
        open_idle_donation(&mut relay, 6);
        let donation = vec![job(6, 8, &[2; 8]), disclosed(JOB_LEAVES, 6, 8), prev(6, 8)];
        assert!(relayed(&mut relay, donation).is_empty(), "the door's");
        let (_, down) = split(relay.tick(Instant::now()).unwrap());
        assert_eq!(down.len(), 4, "target, job, leaves, parent");
        let (_, moved, _) = device_job(down[1].clone());
        assert_eq!(named(&down[2]), (5, moved));
        assert_eq!(device_prev(down[3].clone()), (5, moved));
        // A malformed one closes.
        let short = extension_frame(MERGE_DISCLOSURE, JOB_LEAVES, true, &[5, 0, 0, 0, 1]).unwrap();
        assert!(relay.pool_frame(short, T).is_err());
    }
}
