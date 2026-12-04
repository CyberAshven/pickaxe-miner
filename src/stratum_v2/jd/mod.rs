//! SV2 Job Declaration for BCH. A Pickaxe public pool accepts miners' own
//! templates: a miner's Job Declaration client allocates tokens on the
//! pool's SV2 port, declares each template with its transactions
//! (Full-Template) or not (Coinbase-only), then sets its own job on a
//! work-selection mining channel, and the pool checks that job's coinbase
//! pays the miner, the pool's fee and the Pickaxe donation. See
//! docs/job-declaration.md.

pub mod client;
pub mod codec;
pub mod declared;
pub mod payouts;
pub mod plan;
pub mod policy;
pub mod server;
pub mod share_chain;
pub mod token;

use super::template::Hash;
use std::time::Duration;

/// Rollable extranonce bytes a work-selection channel gets.
pub const JD_ROLLABLE: usize = 16;
/// The compact layout for pools that grant only 8 rollable
/// bytes, as BCH P2Pool does (its share chain stores the extranonce as 4
/// prefix and 8 rolled bytes): a 2-byte job id, a 2-byte lane and 4 bytes
/// for each device.
pub const JD_COMPACT_ROLLABLE: usize = 8;
/// Bytes each device rolls under the compact layout.
pub const COMPACT_DEVICE_EXTRANONCE: usize = 4;
/// How long an allocated token can be redeemed.
pub const TOKEN_TTL: Duration = Duration::from_secs(600);
/// How long a declared job's token can be redeemed.
pub const DECLARED_TTL: Duration = Duration::from_secs(3_600);
/// Tokens the pool holds at once.
pub const MAX_TOKENS: usize = 1_024;
/// Token allocations one client connection may make per minute; more are
/// answered late.
pub const ALLOCATIONS_PER_MINUTE: usize = 20;
/// Declarations one client connection may make per minute; more are
/// refused.
pub const DECLARATIONS_PER_MINUTE: usize = 30;
/// Transactions one DeclareMiningJob may list: SV2 counts them in 16 bits.
/// BCH large templates (0x4C54) page the rest ahead of it.
pub const MAX_DECLARED_TXS: usize = 65_535;
/// Bytes of BCH's smallest transaction since Upgrade 9 (BCHN
/// `MIN_TX_SIZE_UPGRADE9`): a block of `size_limit` bytes holds at most
/// `size_limit / 65` of them, which bounds a declaration's list.
pub const MIN_TX_SIZE: u64 = 65;
/// Missing transactions the pool asks a client without BCH large templates
/// for at once: its reply must carry all of them in one 16 MiB frame. A
/// client with large templates may answer a prefix, so it is asked for up to
/// 65,535 at once.
pub const MISSING_PER_ROUND: usize = 2_048;
/// How long a request for missing transactions waits for its reply.
pub const PENDING_EXPIRY: Duration = Duration::from_secs(30);
/// Declared transaction memory the pool allows at least: twice the 32 MB
/// floor of BCH's block size limit, to the next MiB power.
pub const DECLARED_BYTES_FLOOR: usize = 64 * 1024 * 1024;
/// Blocks' worth of declared transactions the pool holds at the published
/// template's size limit, when that is above the floor.
pub const DECLARED_BLOCKS: usize = 2;
/// How often the pool's node checks a connection's declarations on one
/// parent, at most (a provided transaction is always checked).
pub const FULL_CHECK_EVERY: Duration = Duration::from_secs(60);
/// Node checks running at once across the pool, and how long a declaration
/// waits for one.
pub const VALIDATIONS_IN_FLIGHT: usize = 4;
pub const VALIDATION_WAIT: Duration = Duration::from_secs(20);
/// Declared jobs a connection keeps for PushSolution.
pub const DECLARED_KEPT: usize = 8;
/// Custom job ids carry this bit, so they never meet the pool's own.
pub const CUSTOM_JOB_BIT: u32 = 0x8000_0000;

/// An accepted share on a Job Declaration job, on its way to the pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardShare {
    /// The original job's recipient, including block-only and late shares.
    pub donation: bool,
    /// The local server's template generation the job was built from.
    pub serial: u64,
    pub version: u32,
    pub ntime: u32,
    pub nonce: u32,
    /// The bytes the pool lets the client roll: the job id, the pad, the
    /// lane and the device's 8.
    pub extranonce: Vec<u8>,
    pub hash: Hash,
    /// Whether it is a block, which a Full-Template client also pushes to
    /// the pool.
    pub block: bool,
}

/// The Job Declaration modes a pool accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcceptJd {
    /// The client sets jobs from allocated tokens; the pool never sees its
    /// transactions, and the client's node submits its blocks.
    CoinbaseOnly,
    /// The client declares each template with its transactions; the pool
    /// checks it with its node and propagates its blocks too.
    FullTemplate,
    Both,
}

impl AcceptJd {
    /// Whether a client asking for Full-Template (`full`) or Coinbase-only
    /// is accepted.
    pub fn allows(self, full: bool) -> bool {
        match self {
            Self::CoinbaseOnly => !full,
            Self::FullTemplate => full,
            Self::Both => true,
        }
    }
}

/// How a client declares its templates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JdMode {
    FullTemplate,
    CoinbaseOnly,
}

impl JdMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FullTemplate => "full-template",
            Self::CoinbaseOnly => "coinbase-only",
        }
    }
}

/// Why the pool refused a declaration: the spec's error code and what to
/// send as `error_details`, which never names an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub details: String,
}

impl Refusal {
    pub fn new(code: &'static str, details: impl Into<String>) -> Self {
        Self {
            code,
            details: details.into(),
        }
    }
}
