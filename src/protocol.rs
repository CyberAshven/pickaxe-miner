//! PHOTON mainnet protocol constants extracted from reference/miner.js (M67.38).
//! Electrum/win-tx stay in Dev Assist modules — this is search/crypto shared facts only.

use num_bigint::BigUint;
use sha2::{Digest, Sha256};

/// Mainnet PHOTON relaunch category (genesis
/// 248ef0474ac9cdf5cf1fe7abd325864f6d82891db682ec4437a77d77a24c1c30 at
/// height 971212), the author's `PHOTON_CATEGORY` in 2qx/vox
/// packages/photon/src/index.ts. Mainnet and Chipnet run the identical v3.2
/// contract (`template.v3.2.json`, v20260930); only the category differs.
/// A different contract replaces the lock, script hash, redeem script,
/// addresses and proof rule below together.
pub const MAINNET_CATEGORY_HEX: &str =
    "53bd86e3f123918d2d7040449f88f7ed1bbddc309b66f2ac67cd429278f5ea58";

/// Covenant locking bytecode (hex): P2SH32 of the v3.2 redeem script.
pub const COVENANT_LOCKING_BYTECODE_HEX: &str =
    "aa200ab476a6dab00ba11118a11c078f871c5060a66e18140368425202772d0e80c287";

/// Expected Electrum script hash for the covenant (hex, reversed-SHA256 of lock).
pub const EXPECTED_SCRIPT_HASH_HEX: &str =
    "0cea1bfb91d50a9a3fb88bdf4f9d466c15738d7feba0873a5e85313d42035261";

/// Redeem script hex (P2SH32 / covenant spend path): the compiled 273-byte
/// `lock` script of the v3.2 template.
pub const REDEEM_SCRIPT_HEX: &str = include_str!("../reference/photon_v32_redeem.hex");

pub const MAINNET_COVENANT_ADDRESS: &str =
    "bitcoincash:rv9tga4xm2cqhgg3rzs3cpu0suw9qc9xdcvpgqmggffqyaedp6qvynuy0nm8t";

/// The original mainnet PHOTON (v0), retired by its author for the
/// relaunch. Kept as the GPU kernels' base layout, the reference test
/// vectors and the legacy self-funded settlement.
pub const MAINNET_V0_CATEGORY_HEX: &str =
    "29972959d6f0dc766cdcb81bfaf8171c5605a64dd0a81fa46080f84ac87c9bef";
pub const MAINNET_V0_COVENANT_LOCKING_BYTECODE_HEX: &str =
    "aa209a2c0f31147dda170e59aaa7982e4fe3fc25928bf09f15fe1e797a2ccb05c6e087";
pub const MAINNET_V0_EXPECTED_SCRIPT_HASH_HEX: &str =
    "720bad85599cd504b114c65caedb76098cab45df5553be1c7cf260c4c2954031";
/// Redeem script hex (P2SH32 / covenant spend path) — from postcorps miner.js.
pub const MAINNET_V0_REDEEM_SCRIPT_HEX: &str = include_str!("../reference/photon_redeem.hex");

/// The author's Chipnet PHOTON (`tPHOTON_CATEGORY`) on the same v3.2 contract.
pub const CHIPNET_CATEGORY_HEX: &str =
    "a852635be88f7291bc42e427b8107546f943e73636945a2f6cc9532af71896c0";
pub const CHIPNET_COVENANT_LOCKING_BYTECODE_HEX: &str =
    "aa200ab476a6dab00ba11118a11c078f871c5060a66e18140368425202772d0e80c287";
pub const CHIPNET_EXPECTED_SCRIPT_HASH_HEX: &str =
    "0cea1bfb91d50a9a3fb88bdf4f9d466c15738d7feba0873a5e85313d42035261";
pub const CHIPNET_REDEEM_SCRIPT_HEX: &str = REDEEM_SCRIPT_HEX;
pub const CHIPNET_COVENANT_ADDRESS: &str =
    "bchtest:rv9tga4xm2cqhgg3rzs3cpu0suw9qc9xdcvpgqmggffqyaedp6qvysm43tgje";

/// How a covenant compares `HASH256(tx)` with its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofRule {
    /// v0: `ABS(BIN2NUM(hash)) < target`, so the sign bit never matters.
    Absolute,
    /// v3.2: the hash and the target must both be positive script numbers.
    Positive,
}

#[derive(Debug, Clone, Copy)]
pub struct PhotonDeployment {
    pub category_hex: &'static str,
    pub covenant_lock_hex: &'static str,
    pub script_hash_hex: &'static str,
    pub redeem_script_hex: &'static str,
    pub covenant_address: &'static str,
    pub proof_rule: ProofRule,
    /// First block of the chain's Faster Blocks (60-tick) schedule, when
    /// known; see [`baton_age`].
    pub faster_blocks_height: Option<u32>,
    /// The chain's Faster Blocks activation time (median time past); see
    /// [`faster_blocks_switch`].
    pub faster_blocks_activation_time: u32,
}

pub const MAINNET_PHOTON: PhotonDeployment = PhotonDeployment {
    category_hex: MAINNET_CATEGORY_HEX,
    covenant_lock_hex: COVENANT_LOCKING_BYTECODE_HEX,
    script_hash_hex: EXPECTED_SCRIPT_HASH_HEX,
    redeem_script_hex: REDEEM_SCRIPT_HEX,
    covenant_address: MAINNET_COVENANT_ADDRESS,
    proof_rule: ProofRule::Positive,
    faster_blocks_height: None,
    faster_blocks_activation_time: MAINNET_FASTER_BLOCKS_ACTIVATION_TIME,
};

/// Retired mainnet v0 deployment; see [`MAINNET_V0_CATEGORY_HEX`].
pub const MAINNET_V0_PHOTON: PhotonDeployment = PhotonDeployment {
    category_hex: MAINNET_V0_CATEGORY_HEX,
    covenant_lock_hex: MAINNET_V0_COVENANT_LOCKING_BYTECODE_HEX,
    script_hash_hex: MAINNET_V0_EXPECTED_SCRIPT_HASH_HEX,
    redeem_script_hex: MAINNET_V0_REDEEM_SCRIPT_HEX,
    covenant_address: "bitcoincash:rwdzcre3z37a59cwtx420xpwfl3lcfvj30cf7907reuh5txtqhrwqtx8rf5ms",
    proof_rule: ProofRule::Absolute,
    faster_blocks_height: None,
    faster_blocks_activation_time: MAINNET_FASTER_BLOCKS_ACTIVATION_TIME,
};

pub const CHIPNET_PHOTON: PhotonDeployment = PhotonDeployment {
    category_hex: CHIPNET_CATEGORY_HEX,
    covenant_lock_hex: CHIPNET_COVENANT_LOCKING_BYTECODE_HEX,
    script_hash_hex: CHIPNET_EXPECTED_SCRIPT_HASH_HEX,
    redeem_script_hex: CHIPNET_REDEEM_SCRIPT_HEX,
    covenant_address: CHIPNET_COVENANT_ADDRESS,
    proof_rule: ProofRule::Positive,
    faster_blocks_height: Some(CHIPNET_FASTER_BLOCKS_HEIGHT),
    faster_blocks_activation_time: CHIPNET_FASTER_BLOCKS_ACTIVATION_TIME,
};

/// Chipnet's first 60-tick block: `block_postactivation_height` of the
/// May 2027 upgrade in BCHN's `getblockchaininfo`.
pub const CHIPNET_FASTER_BLOCKS_HEIGHT: u32 = 332_451;
/// CHIP-2025-03 activation: 2026-11-15 12:00 UTC on Chipnet, 2027-05-15
/// 12:00 UTC on mainnet (BCHN `upgrade2027ActivationTime`, Knuth
/// `bch_cantor_activation_time`).
pub const CHIPNET_FASTER_BLOCKS_ACTIVATION_TIME: u32 = 1_794_744_000;
pub const MAINNET_FASTER_BLOCKS_ACTIVATION_TIME: u32 = 1_810_382_400;
/// Blocks a found switch must lie below the tip before it is remembered:
/// BCHN finalizes 6000 ticks, 100 blocks of 60 ticks.
const FASTER_BLOCKS_SETTLED: u32 = 100;

// What: the baton age is the spending input's height-based relative lock
// (BIP68), which Faster Blocks counts in ticks: a lock of n is final once the
// blocks after the baton add up to 600 * n ticks. Blocks before
// `faster_blocks_height` count 600 ticks, blocks from it on count 60. The age
// is the ticks of blocks baton_height+1..=height over 600, which is
// height - baton_height on a chain without the switch.
// Why: a block count is up to ten times the age the node accepts, and the
// node refuses such a claim as non-BIP68-final (Chipnet, baton at 329,956).
// Look here if: the switch is wrong; [`faster_blocks_switch`] finds it.
pub fn baton_age(height: u32, baton_height: u32, faster_blocks_height: Option<u32>) -> u32 {
    if baton_height == 0 || height <= baton_height {
        return 0;
    }
    let Some(switch) = faster_blocks_height else {
        return height - baton_height;
    };
    let (first, end) = (u64::from(baton_height) + 1, u64::from(height) + 1);
    let switch = u64::from(switch).clamp(first, end);
    let ticks = (switch - first) * 600 + (end - switch) * 60;
    u32::try_from(ticks / 600).expect("age fits the block count")
}

// What: the chain's first 60-tick block, from block timestamps. BCHN
// (CHIP-2025-03, MR !2184) and Knuth decide it the same way: block h runs at
// 60 ticks once the median time past of block h - 1 (the median of its 11
// timestamps) reaches the activation time, and the median time past never
// falls along a chain. `timestamps(first, last)` gives the times of blocks
// first..=last: any node (getblockheader) or Fulcrum server
// (blockchain.block.headers) answers it. The answer is kept for the tip it
// was read at, and for good once the switch is FASTER_BLOCKS_SETTLED deep.
// Why: the activation is a time, so its height is known only once the chain
// passes it; a missed switch makes every claim non-BIP68-final.
// Look here if: a claim is refused as non-BIP68-final around an activation.
pub fn faster_blocks_switch(
    deployment: &PhotonDeployment,
    tip: u32,
    tip_hash: &str,
    now: u64,
    mut timestamps: impl FnMut(u32, u32) -> Result<Vec<u32>, String>,
) -> Result<Option<u32>, String> {
    if deployment.faster_blocks_height.is_some() {
        return Ok(deployment.faster_blocks_height);
    }
    let activation = deployment.faster_blocks_activation_time;
    // A median time past at the activation needs blocks timed at or after
    // it, and no block is timed more than two hours past the network clock;
    // a day leaves room for a host clock that is off.
    if tip == 0 || now + 86_400 < u64::from(activation) {
        return Ok(None);
    }
    let memory = || {
        found_switches()
            .lock()
            .map_err(|_| "Faster Blocks memory is poisoned")
    };
    match memory()?.get(&activation) {
        Some(FoundSwitch::Settled(switch)) => return Ok(Some(*switch)),
        Some(FoundSwitch::AtTip { hash, switch }) if hash.eq_ignore_ascii_case(tip_hash) => {
            return Ok(*switch);
        }
        _ => {}
    }
    let mut reached = |height: u32| -> Result<bool, String> {
        let first = height.saturating_sub(10);
        let mut times = timestamps(first, height)?;
        if times.len() != (height - first + 1) as usize {
            return Err(format!(
                "Faster Blocks: asked for the times of blocks {first}..={height}, got {}",
                times.len()
            ));
        }
        times.sort_unstable();
        Ok(times[times.len() / 2] >= activation)
    };
    // Block tip is fast when block tip - 1 reached the activation.
    let switch = if !reached(tip - 1)? {
        None
    } else {
        // Step down in doubling strides to a block below the activation,
        // then halve the gap to the first block that reached it.
        let (mut below, mut high, mut stride) = (None, tip - 1, 1u32);
        while high > 0 {
            let probe = high.saturating_sub(stride);
            if !reached(probe)? {
                below = Some(probe);
                break;
            }
            high = probe;
            stride = stride.saturating_mul(2);
        }
        match below {
            // Even block 0 reached it: every block is fast.
            None => Some(1),
            Some(mut low) => {
                while high - low > 1 {
                    let middle = low + (high - low) / 2;
                    if reached(middle)? {
                        high = middle;
                    } else {
                        low = middle;
                    }
                }
                Some(high + 1)
            }
        }
    };
    let found = match switch {
        Some(switch) if tip - (switch - 1) >= FASTER_BLOCKS_SETTLED => FoundSwitch::Settled(switch),
        _ => FoundSwitch::AtTip {
            hash: tip_hash.to_owned(),
            switch,
        },
    };
    memory()?.insert(activation, found);
    Ok(switch)
}

/// What [`faster_blocks_switch`] last found for an activation time.
enum FoundSwitch {
    /// Deep enough below the tip not to move.
    Settled(u32),
    /// Good while the tip stays `hash`.
    AtTip { hash: String, switch: Option<u32> },
}

fn found_switches() -> &'static std::sync::Mutex<std::collections::HashMap<u32, FoundSwitch>> {
    static FOUND: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<u32, FoundSwitch>>,
    > = std::sync::OnceLock::new();
    FOUND.get_or_init(Default::default)
}

impl PhotonDeployment {
    /// Refuses any deployment whose redeem script, P2SH32 lock, or Fulcrum hash disagree.
    pub fn verify(self) -> Result<(), String> {
        let redeem = hex::decode(self.redeem_script_hex.trim())
            .map_err(|error| format!("invalid PHOTON redeem script: {error}"))?;
        let lock = hex::decode(self.covenant_lock_hex)
            .map_err(|error| format!("invalid PHOTON covenant: {error}"))?;
        let category = hex::decode(self.category_hex)
            .map_err(|error| format!("invalid PHOTON category: {error}"))?;
        if category.len() != 32
            || lock.len() != 35
            || lock[0] != 0xaa
            || lock[1] != 0x20
            || lock[34] != 0x87
        {
            return Err("PHOTON deployment has invalid category or P2SH32 lock".into());
        }
        if lock[2..34] != hash256(&redeem) {
            return Err("PHOTON deployment redeem script does not match its lock".into());
        }
        let script_hash = Sha256::digest(&lock);
        if hex::encode(script_hash.into_iter().rev().collect::<Vec<_>>()) != self.script_hash_hex {
            return Err("PHOTON deployment Fulcrum script hash does not match its lock".into());
        }
        Ok(())
    }

    pub fn single_input_max_baton_decrease_sats(self) -> Result<u64, String> {
        self.verify()?;
        let redeem =
            hex::decode(self.redeem_script_hex.trim()).map_err(|error| error.to_string())?;
        extract_baton_decrease_rule(
            &redeem,
            &[0xc0, 0xcc, 0xc0, 0xc6],
            &[0x94, 0xa2, 0x69],
            "single-input",
        )
    }

    pub fn multi_input_min_baton_increase_sats(self) -> Result<u64, String> {
        self.verify()?;
        let redeem =
            hex::decode(self.redeem_script_hex.trim()).map_err(|error| error.to_string())?;
        extract_baton_decrease_rule(
            &redeem,
            &[0xc0, 0xcc, 0xc0, 0xc6],
            &[0x93, 0xa2, 0x69],
            "multi-input increase",
        )
    }
}

/// Computes double SHA-256 over the protocol bytes.
fn hash256(data: &[u8]) -> [u8; 32] {
    let first = Sha256::digest(data);
    let second = Sha256::digest(first);
    let mut out = [0u8; 32];
    out.copy_from_slice(&second);
    out
}

/// Decodes a minimally encoded positive BCH script number.
fn decode_positive_script_number(bytes: &[u8]) -> Result<u64, String> {
    if bytes.is_empty() {
        return Ok(0);
    }
    if bytes.len() > 8 {
        return Err("PHOTON covenant value rule exceeds u64 ScriptNum range".into());
    }
    if bytes.last().is_some_and(|byte| byte & 0x80 != 0) {
        return Err("PHOTON covenant value rule must be non-negative".into());
    }
    if bytes == [0]
        || (bytes.len() > 1 && bytes.last() == Some(&0) && bytes[bytes.len() - 2] & 0x80 == 0)
    {
        return Err("PHOTON covenant value rule uses a non-minimal ScriptNum".into());
    }

    let mut value = 0u64;
    for (index, byte) in bytes.iter().enumerate() {
        value |= u64::from(*byte) << (index * 8);
    }
    Ok(value)
}

/// Returns the v0 PHOTON baton redeem script the self-funded settlement
/// budgets were proven against.
fn authoritative_redeem_script() -> Result<Vec<u8>, String> {
    let redeem_script =
        hex::decode(MAINNET_V0_REDEEM_SCRIPT_HEX.trim()).map_err(|error| error.to_string())?;
    if redeem_script.len() != 259 {
        return Err(format!(
            "PHOTON redeem script must be 259 bytes (got {})",
            redeem_script.len()
        ));
    }

    let covenant_lock =
        hex::decode(MAINNET_V0_COVENANT_LOCKING_BYTECODE_HEX).map_err(|error| error.to_string())?;
    if covenant_lock.len() != 35
        || covenant_lock[0] != 0xaa
        || covenant_lock[1] != 0x20
        || covenant_lock[34] != 0x87
    {
        return Err("PHOTON covenant locking bytecode is not canonical P2SH32".into());
    }
    if covenant_lock[2..34] != hash256(&redeem_script) {
        return Err("PHOTON redeem script does not match the covenant locking bytecode".into());
    }
    Ok(redeem_script)
}

/// Constructs the exact PHOTON baton redeem script.
pub fn photon_authoritative_redeem_script() -> Result<Vec<u8>, String> {
    authoritative_redeem_script()
}

/// Reads the maximum baton decrease from the redeem script.
fn extract_baton_decrease_rule(
    redeem_script: &[u8],
    prefix: &[u8],
    suffix: &[u8],
    label: &str,
) -> Result<u64, String> {
    let mut found = None;
    for start in 0..redeem_script.len() {
        if redeem_script.get(start..start + prefix.len()) != Some(prefix) {
            continue;
        }
        let push_len = match redeem_script.get(start + prefix.len()) {
            Some(1..=8) => usize::from(redeem_script[start + prefix.len()]),
            _ => continue,
        };
        let data_start = start + prefix.len() + 1;
        let Some(data_end) = data_start.checked_add(push_len) else {
            continue;
        };
        let Some(suffix_end) = data_end.checked_add(suffix.len()) else {
            continue;
        };
        if redeem_script.get(data_end..suffix_end) != Some(suffix) {
            continue;
        }
        let data = redeem_script
            .get(data_start..data_end)
            .ok_or("truncated PHOTON covenant value rule")?;
        let value = decode_positive_script_number(data)?;
        if found.replace(value).is_some() {
            return Err(format!(
                "PHOTON redeem script contains multiple {label} value rules"
            ));
        }
    }
    found.ok_or_else(|| format!("PHOTON redeem script {label} value rule was not found"))
}

/// Returns the authorized single-input baton decrease in satoshis.
pub fn photon_single_input_max_baton_decrease_sats() -> Result<u64, String> {
    let redeem_script = authoritative_redeem_script()?;
    // output[active].value >= input[active].value - <budget>
    extract_baton_decrease_rule(
        &redeem_script,
        &[0xc0, 0xcc, 0xc0, 0xc6],
        &[0x94, 0xa2, 0x69],
        "single-input",
    )
}

/// Returns the authorized multi-input baton decrease in satoshis.
pub fn photon_multi_input_max_baton_decrease_sats() -> Result<u64, String> {
    let redeem_script = authoritative_redeem_script()?;
    // output[active].value + <budget> >= input[active].value
    extract_baton_decrease_rule(
        &redeem_script,
        &[0xc0, 0xcc],
        &[0x93, 0xc0, 0xc6, 0xa2, 0x69],
        "multi-input",
    )
}

/// Selene's published BCH mainnet WebSocket endpoints.
pub const SELENE_WSS_BOOTSTRAP: &[&str] = &[
    "wss://cashnode.bch.ninja:50004",
    "wss://bch.imaginary.cash:50004",
    "wss://bitcoincash.network:50004",
    "wss://blackie.c3-soft.com:50004",
    "wss://bch.loping.net:50004",
    "wss://bch.soul-dev.com:50004",
    "wss://bitcoincash.stackwallet.com:50004",
    "wss://node.minisatoshi.cash:50004",
    "wss://fulcrum.criptolayer.net:50004",
];

/// Published/curated BCH mainnet **WSS** endpoints used by the current client.
/// Do not infer WSS support from Electron Cash's TLS/TCP ports.
pub const FULCRUM_WSS_BOOTSTRAP: &[&str] = &[
    "wss://cashnode.bch.ninja:50004",
    "wss://bch.imaginary.cash:50004",
    "wss://bitcoincash.network:50004",
    "wss://blackie.c3-soft.com:50004",
    "wss://bch.loping.net:50004",
    "wss://bch.soul-dev.com:50004",
    "wss://bitcoincash.stackwallet.com:50004",
    "wss://node.minisatoshi.cash:50004",
    "wss://fulcrum.criptolayer.net:50004",
    "wss://electrum.imaginary.cash:50004",
    "wss://electroncash.dk:50004",
    "wss://fulcrum.greyh.at:50004",
    "wss://electron.jochen-hoenicke.de:51004",
    "wss://fulcrum.jettscythe.xyz:50004",
    "wss://fulcrum.kronbit.com:50004",
];

/// Chipnet WSS bootstrap for PHOTON baton discovery. Public Chipnet Fulcrum
/// servers (Electron Cash's Chipnet list plus OPTN) that answered a live
/// Chipnet PHOTON baton query over WSS on 2026-10-02; the source health policy
/// picks among them. `blackie.c3-soft.com` serves mainnet on 50004 and
/// Chipnet on 64004.
pub const CHIPNET_FULCRUM_WSS_BOOTSTRAP: &[&str] = &[
    "wss://chipnet.bch.ninja:50004",
    "wss://chipnet.imaginary.cash:50004",
    "wss://blackie.c3-soft.com:64004",
    "wss://chipnet.c3-soft.com:64004",
    "wss://cbch.loping.net:62104",
    "wss://electrum-chipnet.optnlabs.com",
];

/// Electron Cash mainnet servers published with the `s` (TLS) transport.
/// These are catalog metadata until Pickaxe grows a native Electrum TLS client.
pub const ELECTRON_CASH_TLS_BOOTSTRAP: &[(&str, u16)] = &[
    ("bch.crypto.mldlabs.com", 50002),
    ("bch.cyberbits.eu", 50002),
    ("bch.imaginary.cash", 50002),
    ("bch.loping.net", 50002),
    (
        "j2tjfxntnsqpojaamnndgmfrc6lh3thattnlpc2xx53h2ojoi7agccid.onion",
        50002,
    ),
    ("bch.soul-dev.com", 50002),
    ("bch0.kister.net", 50002),
    ("bch2.electroncash.dk", 50002),
    ("bitcoincash.network", 50002),
    ("blackie.c3-soft.com", 50002),
    ("cashnode.bch.ninja", 50002),
    ("electron.jochen-hoenicke.de", 51002),
    ("electroncash.dk", 50002),
    ("electrs.bitcoinunlimited.info", 50002),
    ("electrum.bitcoinverde.org", 50002),
    ("electrum.imaginary.cash", 50002),
    (
        "jh3jgcrwweh6yvmprtjnp72u2hqn34nlftlg3msrr4vmlapft4yvt2id.onion",
        50002,
    ),
    ("fulcrum.aglauck.com", 50002),
    ("fulcrum.criptolayer.net", 50002),
    ("fulcrum.jettscythe.xyz", 50002),
    ("node.minisatoshi.cash", 50002),
];

/// Electron Cash mainnet servers published with the `t` (plain TCP) transport.
/// They remain catalog-only while the runtime transport is WebSocket-only.
pub const ELECTRON_CASH_TCP_BOOTSTRAP: &[(&str, u16)] = &[
    ("bch.crypto.mldlabs.com", 50001),
    ("bch.imaginary.cash", 50001),
    ("bch0.kister.net", 50001),
    ("bch.loping.net", 50001),
    (
        "j2tjfxntnsqpojaamnndgmfrc6lh3thattnlpc2xx53h2ojoi7agccid.onion",
        50001,
    ),
    ("blackie.c3-soft.com", 50001),
    ("electron.jochen-hoenicke.de", 51001),
    ("electroncash.dk", 50001),
    ("bch2.electroncash.dk", 50001),
    ("electrum.imaginary.cash", 50001),
    (
        "kisternet5tgeekwidrj7r7yd3n2l5j7y72b74y6xu3q2b6xdjrte6id.onion",
        50001,
    ),
    (
        "jh3jgcrwweh6yvmprtjnp72u2hqn34nlftlg3msrr4vmlapft4yvt2id.onion",
        50001,
    ),
    ("electrum.bitcoinverde.org", 50001),
    ("cashnode.bch.ninja", 50001),
    ("fulcrum.criptolayer.net", 50001),
];

/// Curated native **node** JSON-RPC bootstrap (BCHN/bitcoind-style HTTP).
/// Unauthenticated `getblockchaininfo` did not answer on public host:8332
/// (timeout or connection refused) or on common HTTPS RPC hostnames (404 or
/// DNS failure). This list stays empty instead of shipping dead RPC URLs.
/// A configured node is used when it is healthy and its PHOTON proof is current.
pub const NODE_RPC_BOOTSTRAP: &[&str] = &[];
/// Chipnet's curated node RPCs (none yet), so the node list is
/// network data, as Fulcrum's is.
pub const CHIPNET_NODE_RPC_BOOTSTRAP: &[&str] = &[];
/// The port an SV2 Template Distribution server listens on by
/// default: 8442 on mainnet, as SV2 template providers use, and 48442 on
/// Chipnet.
pub const TEMPLATE_PORT: u16 = 8442;
pub const CHIPNET_TEMPLATE_PORT: u16 = 48442;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhotonDerivedState {
    pub age: u32,
    pub target_le_hex: String,
    pub reward_raw: u128,
}

/// Derive provider-independent PHOTON mining state from the authoritative
/// mutable baton fields.
pub fn derive_photon_state(
    commitment_hex: &str,
    token_amount: u128,
    height: u32,
    baton_height: u32,
    faster_blocks_height: Option<u32>,
) -> Result<PhotonDerivedState, String> {
    if commitment_hex.len() < 72 || !commitment_hex.len().is_multiple_of(2) {
        return Err("Live PHOTON baton commitment is missing or too short.".into());
    }
    if !commitment_hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("Live PHOTON baton commitment is not hexadecimal.".into());
    }

    let age = baton_age(height, baton_height, faster_blocks_height);
    let previous_target = le_hex_to_biguint(&commitment_hex[8..72])?;
    let next_target = previous_target * (BigUint::from(age as u64) + BigUint::from(143u64))
        / BigUint::from(144u64);
    let target_le_hex = biguint_to_le_hex32(&next_target)?;
    let reward_raw = token_amount
        .checked_div(420_000)
        .and_then(|value| value.checked_sub(1))
        .ok_or("reward_raw underflow")?;

    Ok(PhotonDerivedState {
        age,
        target_le_hex,
        reward_raw,
    })
}

/// Decodes little-endian hexadecimal bytes into an integer.
fn le_hex_to_biguint(hex_str: &str) -> Result<BigUint, String> {
    if !hex_str.len().is_multiple_of(2) {
        return Err("Invalid little-endian hex.".into());
    }
    let bytes = hex::decode(hex_str).map_err(|error| error.to_string())?;
    Ok(BigUint::from_bytes_le(&bytes))
}

/// Encodes an integer as a 32-byte little-endian hex string.
fn biguint_to_le_hex32(value: &BigUint) -> Result<String, String> {
    let mut bytes = value.to_bytes_le();
    if bytes.len() > 32 {
        return Err("Target does not fit in 256 bits.".into());
    }
    bytes.resize(32, 0);
    Ok(hex::encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deployment whose chain switches when the median time past reaches
    /// `activation`; each test uses its own time, so what one test leaves in
    /// the switch memory cannot answer another.
    fn switching(activation: u32) -> PhotonDeployment {
        PhotonDeployment {
            faster_blocks_height: None,
            faster_blocks_activation_time: activation,
            ..MAINNET_PHOTON
        }
    }

    /// Block h is timed 1000 * h, so its median time past is 1000 * (h - 5)
    /// from height 10 on.
    fn chain_times(first: u32, last: u32) -> Result<Vec<u32>, String> {
        Ok((first..=last).map(|height| 1_000 * height).collect())
    }

    fn unread(_: u32, _: u32) -> Result<Vec<u32>, String> {
        panic!("no timestamp needed")
    }

    #[test]
    fn faster_blocks_switch_follows_the_median_time_past() {
        // A known switch needs no timestamps.
        assert_eq!(
            faster_blocks_switch(&CHIPNET_PHOTON, 400_000, "aa", 0, unread),
            Ok(Some(CHIPNET_FASTER_BLOCKS_HEIGHT))
        );
        // More than a day before the activation by the clock, nothing is
        // read; a second later the chain is asked.
        let deployment = switching(1_086_500);
        assert_eq!(
            faster_blocks_switch(&deployment, 2_000, "aa", 1_000_099, unread),
            Ok(None)
        );
        assert_eq!(
            faster_blocks_switch(&deployment, 2_000, "aa", 1_000_100, chain_times),
            Ok(Some(1_093))
        );
        // Block 1005 is the first whose median time past (1_000_000) reaches
        // 1_000_000, so block 1006 is the first fast one.
        let deployment = switching(1_000_000);
        let switch =
            |tip, hash: &str| faster_blocks_switch(&deployment, tip, hash, 1_000_000, chain_times);
        assert_eq!(switch(1_005, "05"), Ok(None));
        assert_eq!(switch(1_006, "06"), Ok(Some(1_006)));
        assert_eq!(switch(1_007, "07"), Ok(Some(1_006)));
        assert_eq!(switch(1_050, "50"), Ok(Some(1_006)));
        // The same tip is answered from memory, another tip is read again.
        assert_eq!(
            faster_blocks_switch(&deployment, 1_050, "50", 1_000_000, unread),
            Ok(Some(1_006))
        );
        assert_eq!(
            faster_blocks_switch(&deployment, 1_005, "05b", 1_000_000, chain_times),
            Ok(None)
        );
        assert_eq!(
            faster_blocks_switch(&deployment, 1_005, "05b", 1_000_000, unread),
            Ok(None)
        );
        // Block 0 reaching the activation makes every block fast.
        assert_eq!(
            faster_blocks_switch(&switching(0), 50, "aa", 0, chain_times),
            Ok(Some(1))
        );
        // A short answer is an error, not a guess.
        assert!(
            faster_blocks_switch(&switching(3_000_000), 50, "aa", u64::MAX / 2, |_, _| Ok(
                vec![1]
            ))
            .is_err()
        );
    }

    #[test]
    fn faster_blocks_switch_is_remembered_once_settled() {
        // The switch is block 2006; block 2005 is the last 600-tick one.
        let deployment = switching(2_000_000);
        let reads = std::cell::Cell::new(0);
        let counted = |first, last| {
            reads.set(reads.get() + 1);
            chain_times(first, last)
        };
        // 99 blocks above block 2005: kept only for that tip.
        assert_eq!(
            faster_blocks_switch(&deployment, 2_104, "a", 2_000_000, counted),
            Ok(Some(2_006))
        );
        let first = reads.get();
        assert!(first > 0);
        assert_eq!(
            faster_blocks_switch(&deployment, 2_104, "b", 2_000_000, counted),
            Ok(Some(2_006))
        );
        assert_eq!(reads.get(), 2 * first);
        // 100 blocks above it: kept for every tip.
        assert_eq!(
            faster_blocks_switch(&deployment, 2_105, "c", 2_000_000, chain_times),
            Ok(Some(2_006))
        );
        assert_eq!(
            faster_blocks_switch(&deployment, 2_500, "d", 2_000_000, unread),
            Ok(Some(2_006))
        );
    }

    #[test]
    fn baton_age_counts_faster_blocks_ticks() {
        // Without the switch the age is the block count.
        assert_eq!(baton_age(1_000, 900, None), 100);
        assert_eq!(baton_age(1_000, 0, None), 0);
        assert_eq!(baton_age(900, 1_000, None), 0);
        // Chipnet, 2026-12-19: the baton from 329,956 at tip 381,243 (51,288
        // confirmations, 4,424,580 ticks). BCHN took sequence 7373 and
        // refused 7374 as non-BIP68-final.
        let chipnet = CHIPNET_PHOTON.faster_blocks_height;
        assert_eq!(baton_age(381_243, 329_956, chipnet), 7_373);
        // Before the switch a block is one age unit.
        let switch = CHIPNET_FASTER_BLOCKS_HEIGHT;
        assert_eq!(baton_age(switch - 1, switch - 101, chipnet), 100);
        // The first 60-tick block adds no full unit.
        assert_eq!(baton_age(switch, switch - 101, chipnet), 100);
        // Nine more fast blocks make 600 ticks: one unit, not ten.
        assert_eq!(baton_age(switch + 8, switch - 101, chipnet), 100);
        assert_eq!(baton_age(switch + 9, switch - 101, chipnet), 101);
        // A baton after the switch: ten blocks per unit.
        assert_eq!(baton_age(switch + 14, switch + 5, chipnet), 0);
        assert_eq!(baton_age(switch + 15, switch + 5, chipnet), 1);
        // The derived state uses the same age.
        let commitment = format!("00000000{}00", "11".repeat(31));
        let state = derive_photon_state(
            &commitment,
            2_100_000_000_000_000,
            381_243,
            329_956,
            chipnet,
        )
        .unwrap();
        assert_eq!(state.age, 7_373);
    }

    #[test]
    fn photon_deployments_match_their_redeem_scripts_and_fulcrum_hashes() {
        MAINNET_PHOTON.verify().unwrap();
        CHIPNET_PHOTON.verify().unwrap();
        assert_eq!(
            hex::decode(CHIPNET_REDEEM_SCRIPT_HEX.trim()).unwrap().len(),
            273
        );
        assert_eq!(
            CHIPNET_PHOTON
                .single_input_max_baton_decrease_sats()
                .unwrap(),
            1_500
        );
        assert_eq!(
            CHIPNET_PHOTON
                .multi_input_min_baton_increase_sats()
                .unwrap(),
            8_000
        );
    }

    #[test]
    fn mainnet_relaunch_runs_the_chipnet_contract() {
        MAINNET_V0_PHOTON.verify().unwrap();
        assert_eq!(
            MAINNET_PHOTON.covenant_lock_hex,
            CHIPNET_PHOTON.covenant_lock_hex
        );
        assert_eq!(
            MAINNET_PHOTON.script_hash_hex,
            CHIPNET_PHOTON.script_hash_hex
        );
        assert_eq!(
            MAINNET_PHOTON.redeem_script_hex,
            CHIPNET_PHOTON.redeem_script_hex
        );
        assert_ne!(MAINNET_PHOTON.category_hex, CHIPNET_PHOTON.category_hex);
        assert_eq!(MAINNET_PHOTON.proof_rule, ProofRule::Positive);
        assert_eq!(CHIPNET_PHOTON.proof_rule, ProofRule::Positive);
        assert_eq!(MAINNET_V0_PHOTON.proof_rule, ProofRule::Absolute);
    }

    #[test]
    fn mainnet_initial_baton_derives_positive_targets() {
        // The relaunch's initial baton commitment, published by the author.
        let commitment = "00000000ffffffffffffffffffffffffffffffffffffffffffffffffffffff0000000000";
        let unconfirmed =
            derive_photon_state(commitment, 2_100_000_000_000_000, 971_300, 0, None).unwrap();
        assert_eq!(unconfirmed.age, 0);
        assert_eq!(
            unconfirmed.target_le_hex,
            "e2388ee3388ee3388ee3388ee3388ee3388ee3388ee3388ee338fe0000000000"
        );
        let aged =
            derive_photon_state(commitment, 2_100_000_000_000_000, 971_400, 971_300, None).unwrap();
        assert_eq!(aged.age, 100);
        assert_eq!(
            aged.target_le_hex,
            "feffffffffffffffffffffffffffffffffffffffffffffffffffaf0100000000"
        );
    }

    #[test]
    fn photon_target_derivation_preserves_reference_little_endian_math() {
        let previous_target = "ae9b80bd66e57a8a081b68832ee48cf7f1be0d06ab3e33a34c1e61f014000000";
        let commitment = format!("00000000{previous_target}");
        let state = derive_photon_state(&commitment, 2_100_000_000_000_000, 1_000, 1_000, None)
            .expect("reference-shaped PHOTON state");

        assert_eq!(state.age, 0);
        let expected = le_hex_to_biguint(previous_target).unwrap() * BigUint::from(143u32)
            / BigUint::from(144u32);
        assert_eq!(state.target_le_hex, biguint_to_le_hex32(&expected).unwrap());
        assert_eq!(state.reward_raw, 4_999_999_999);
    }

    #[test]
    fn covenant_baton_decrease_budgets_come_from_authoritative_redeem_script() {
        assert_eq!(
            photon_single_input_max_baton_decrease_sats().unwrap(),
            1_500
        );
        assert_eq!(photon_multi_input_max_baton_decrease_sats().unwrap(), 8_000);
    }

    #[test]
    fn covenant_value_rule_extractors_fail_closed_on_script_drift() {
        let mut redeem_script = authoritative_redeem_script().unwrap();

        let single_rule = [0xc0, 0xcc, 0xc0, 0xc6, 0x02, 0xdc, 0x05, 0x94, 0xa2, 0x69];
        let single = redeem_script
            .windows(single_rule.len())
            .position(|window| window == single_rule)
            .expect("authoritative single-input value rule");
        redeem_script[single + 7] = 0x93;
        assert!(extract_baton_decrease_rule(
            &redeem_script,
            &[0xc0, 0xcc, 0xc0, 0xc6],
            &[0x94, 0xa2, 0x69],
            "single-input",
        )
        .is_err());

        let mut redeem_script = authoritative_redeem_script().unwrap();
        let multi_rule = [0xc0, 0xcc, 0x02, 0x40, 0x1f, 0x93, 0xc0, 0xc6, 0xa2, 0x69];
        let multi = redeem_script
            .windows(multi_rule.len())
            .position(|window| window == multi_rule)
            .expect("authoritative multi-input value rule");
        redeem_script[multi + 5] = 0x94;
        assert!(extract_baton_decrease_rule(
            &redeem_script,
            &[0xc0, 0xcc],
            &[0x93, 0xc0, 0xc6, 0xa2, 0x69],
            "multi-input",
        )
        .is_err());
    }
}
