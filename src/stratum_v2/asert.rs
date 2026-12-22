//! BCH's aserti3-2d difficulty with CHIP-2025-03's ticks: the bits a node
//! requires of the next block, from the network's anchor and the parent's
//! height and time. Integer-exact as `CalculateASERT` and
//! `GetNextASERTWorkRequired` in Bitcoin Cash Node with Faster Blocks
//! (BCHN MR !2184), written here from that reference, the aserti3-2d
//! specification and CHIP-2025-03. Only Chipnet's anchor is used: the server
//! needs it to tell whether the limit's bits are allowed before Chipnet's
//! minimum-difficulty point (see `BchTemplate::wrong_bits`).

use super::template::compact_target;
use num_bigint::BigUint;
use num_traits::Zero;

/// A block interval switch pinned to the block it follows (CHIP-2025-03):
/// every block after `height` has `interval` ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Switch {
    /// The last block with the old interval.
    pub height: u32,
    /// The interval, in ticks, of every block after it.
    pub interval: i64,
}

/// An ASERT anchor as BCHN's chain parameters fix it (`asertAnchorParams`),
/// with the network's block interval switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub height: u32,
    pub bits: u32,
    /// The time of the anchor block's parent.
    pub parent_time: i64,
    /// Seconds behind (ahead of) schedule that double (halve) the target.
    pub half_life: i64,
    /// The interval switches that have happened, in height order.
    pub switches: &'static [Switch],
}

/// Chipnet's anchor, the same as testnet4's (BCHN v29.2.0
/// `src/chainparams.cpp`, `CChipNetParams`): block 16844 on bits
/// 0x1d00ffff, its parent at 1605451779, and a one-hour half-life.
/// One-minute blocks follow block 332,450, the first whose median time past
/// (1,794,744,504) reached Chipnet's activation time, 1,794,744,000.
pub const CHIPNET: Anchor = Anchor {
    height: 16_844,
    bits: 0x1d00_ffff,
    parent_time: 1_605_451_779,
    half_life: 60 * 60,
    switches: &[Switch {
        height: 332_450,
        interval: 60,
    }],
};

/// The interval, in ticks, of every block before a network's first switch
/// and of every ASERT anchor block: 10 minutes.
pub const SPACING: i64 = 600;

impl Anchor {
    // Ticks by height
    // What: a block's ticks, the sum of the target intervals of the blocks
    // up to it: 600 for each block up to the first switch, then each
    // switch's interval. Genesis has none.
    // Why: CHIP-2025-03 counts ASERT's schedule in ticks, not heights, and
    // Chipnet's switch has happened at a known block, so the ticks of any
    // Chipnet parent follow from its height.
    // Look here if: a network switches interval again, or a Chipnet block is
    // refused as bad-diffbits.
    /// The ticks of the block at `height`.
    pub fn ticks(&self, height: u32) -> i64 {
        let height = i64::from(height);
        let (mut ticks, mut from, mut interval) = (0, 0, SPACING);
        for switch in self.switches {
            let switch_height = i64::from(switch.height);
            if height <= switch_height {
                break;
            }
            ticks += (switch_height - from) * interval;
            from = switch_height;
            interval = switch.interval;
        }
        ticks + (height - from) * interval
    }

    /// The target interval, in ticks, of the block after the one at
    /// `height`.
    pub fn interval_after(&self, height: u32) -> i64 {
        self.switches
            .iter()
            .rev()
            .find(|switch| switch.height <= height)
            .map_or(SPACING, |switch| switch.interval)
    }

    // The minimum-difficulty gap
    // What: how long after its parent's time a test network block may take
    // the proof-of-work limit's bits: more than twice the new block's
    // interval, 1200 s for a ten-minute block and 120 s for a one-minute
    // one.
    // Why: BCHN's GetNextASERTWorkRequired returns the limit when the block's
    // time is strictly greater than the parent's plus twice the target
    // spacing, and Faster Blocks made that spacing the new block's interval.
    // Look here if: devices get the minimum-difficulty job too late or too
    // early on Chipnet.
    /// The minimum-difficulty gap after the block at `parent_height`.
    pub fn min_difficulty_gap(&self, parent_height: u32) -> u32 {
        u32::try_from(2 * self.interval_after(parent_height)).unwrap_or(u32::MAX)
    }
}

/// The latest header timestamp allowed on a parent whose next block uses
/// `interval` ticks and median time past `mtp`, at local clock `now`
/// (CHIP-2025-03 / BCHN MR !2184 / P2Pool 4315b437).
pub fn max_block_time(interval: i64, now: u32, mtp: u32) -> u32 {
    if interval >= SPACING {
        return now.saturating_add(7_200);
    }
    if u64::from(mtp) > u64::from(now) + 720 {
        return now.saturating_add(7_200).min(mtp.saturating_add(1));
    }
    now.saturating_add(720)
}

/// The proof-of-work limit on Chipnet and mainnet, 2^224 - 1
/// (`00000000ffff…ff`), whose bits are 0x1d00ffff.
fn pow_limit() -> BigUint {
    (BigUint::from(1u8) << 224u32) - 1u8
}

// ASERT's next bits
// What: the bits ASERT gives the block after a parent at `parent_height`
// and `parent_time` (before any testnet rule such as Chipnet's
// minimum-difficulty one), counting the parent's ticks and the new block's
// interval from the anchor's switches. None where BCHN would assert
// instead: a parent below the anchor, or a time so far from the schedule
// that the exponent's fixed point would overflow.
// Why: the limit's bits are valid before Chipnet's minimum-difficulty point only when
// ASERT itself reaches the limit.
// Look here if: a Chipnet block on the limit's bits is refused or sent
// wrongly, or BCHN changes ASERT.
pub fn next_bits(anchor: &Anchor, parent_height: u32, parent_time: u32) -> Option<u32> {
    parent_height.checked_sub(anchor.height)?;
    // Every anchor is a ten-minute block, so its ticks are 600 times its
    // height.
    let tick_delta = anchor.ticks(parent_height) - i64::from(anchor.height) * SPACING;
    let time_diff = i64::from(parent_time) - anchor.parent_time;
    let reference = BigUint::from_bytes_le(&compact_target(anchor.bits).ok()?);
    let target = calculate(
        &reference,
        time_diff,
        tick_delta,
        anchor.interval_after(parent_height),
        &pow_limit(),
        anchor.half_life,
    )?;
    Some(compact(&target))
}

/// BCHN's `CalculateASERT` with CHIP-2025-03's ticks: `reference *
/// 2^((time_diff - (tick_delta + 600)) / half_life) * 600 / next_interval`
/// in 16-bit fixed point, with the cubic approximation of 2^x for the
/// fraction, clamped to `limit` and to at least 1. `tick_delta` is the
/// parent's ticks less the anchor's (600 times the height difference before
/// any switch), and `next_interval` the new block's interval, which divides
/// 600.
fn calculate(
    reference: &BigUint,
    time_diff: i64,
    tick_delta: i64,
    next_interval: i64,
    limit: &BigUint,
    half_life: i64,
) -> Option<BigUint> {
    if reference.is_zero() || reference > limit || half_life <= 0 || tick_delta < 0 {
        return None;
    }
    if !(1..=SPACING).contains(&next_interval) || SPACING % next_interval != 0 {
        return None;
    }
    // BCHN asserts |time_diff - tick_delta| < 2^47.
    let span = time_diff.checked_sub(tick_delta)?;
    if span.unsigned_abs() >= 1 << 47 {
        return None;
    }
    // C++ and Rust both divide toward zero, and `>>` on a negative i64 is
    // arithmetic (rounds down) in both, so the integer part and the 16-bit
    // fraction split exactly as BCHN's.
    let exponent = (span - SPACING) * 65_536 / half_life;
    let shifts = (exponent >> 16) - 16;
    let fraction = u64::from(exponent as u16);
    // 65536 * 2^fraction; the sum stays below 2^64 for every 16-bit
    // fraction (at most 18,446,563,080,438,344,768).
    let factor = 65_536
        + ((195_766_423_245_049 * fraction
            + 971_821_376 * fraction * fraction
            + 5_127 * fraction * fraction * fraction
            + (1 << 47))
            >> 48);
    let mut next = reference * factor;
    if shifts <= 0 {
        next >>= shifts.unsigned_abs().min(256);
    } else if next.bits() + shifts.unsigned_abs() > 256 {
        // BCHN's 256-bit shift would lose high bits: the limit.
        next = limit.clone();
    } else {
        next <<= shifts.unsigned_abs();
    }
    // The interval ratio, a whole number from 1 to 600: a one-minute block's
    // target is ten times a ten-minute block's. BCHN's 256-bit product past
    // 2^256 gives the limit, as does the clamp below.
    next *= BigUint::from((SPACING / next_interval) as u64);
    if next.is_zero() {
        next = BigUint::from(1u8);
    } else if next > *limit {
        next = limit.clone();
    }
    Some(next)
}

/// BCHN's `arith_uint256::GetCompact` for a positive target.
fn compact(target: &BigUint) -> u32 {
    let low = |value: &BigUint| value.iter_u64_digits().next().unwrap_or(0);
    let mut size = target.bits().div_ceil(8) as u32;
    let mut word = if size <= 3 {
        (low(target) << (8 * (3 - size))) as u32
    } else {
        low(&(target >> (8 * (size - 3)))) as u32
    };
    if word & 0x0080_0000 != 0 {
        word >>= 8;
        size += 1;
    }
    word | size << 24
}

#[cfg(test)]
mod tests {
    use super::*;

    // What: real Chipnet blocks: the bits each carries are the ones ASERT
    // gives from Chipnet's anchor and its parent's height and time (both at
    // most 1200 s apart, so the 20-minute rule did not apply). From the
    // chaingraph.cash Chipnet explorer: block 300000 (bits 1c2b1b94) on
    // 299999 (time 1775336127); block 300002 (1c34e28b) on the
    // minimum-difficulty block 300001 (1775338388); block 328001 (1a1394ac)
    // on 328000 (1792075028).
    // Look here if: the anchor, the half-life or the fixed point changes.
    #[test]
    fn chipnet_blocks_carry_the_bits_asert_gives_them() {
        for (parent_height, parent_time, bits) in [
            (299_999, 1_775_336_127, 0x1c2b_1b94),
            (300_001, 1_775_338_388, 0x1c34_e28b),
            (328_000, 1_792_075_028, 0x1a13_94ac),
        ] {
            assert_eq!(
                next_bits(&CHIPNET, parent_height, parent_time),
                Some(bits),
                "{parent_height}"
            );
        }
        // On schedule from the anchor the target is the anchor's, the limit;
        // far behind schedule it stays there; below the anchor nothing.
        assert_eq!(
            next_bits(&CHIPNET, 16_845, 1_605_451_779 + 1200),
            Some(0x1d00_ffff)
        );
        assert_eq!(next_bits(&CHIPNET, 16_845, u32::MAX), Some(0x1d00_ffff));
        assert_eq!(next_bits(&CHIPNET, 16_843, 1_605_451_779), None);
    }

    // What: lines of the aserti3-2d specification's test vectors (BCHN's
    // qa-assets repository, test_vectors/aserti3-2d, runs 1 to 6, 11 and
    // 12: the anchor at height 1, a two-day half-life and the limit
    // 00000000ffff…ff); each gives the bits for the block after the one at
    // (height, time). They cover the limit, the smallest target, halving and
    // doubling each block, fractional exponents both ways, and times that
    // go backwards. A time far ahead of schedule clamps to the limit
    // through the shift-overflow path.
    // Look here if: calculate or compact changes.
    #[test]
    fn the_specification_vectors_give_the_same_bits() {
        let two_days = 2 * 24 * 60 * 60;
        let vectors: &[(u32, i64, u32, u32, u32)] = &[
            // (anchor bits, anchor parent time, height, time, bits)
            (0x1d00_ffff, 0, 2, 1200, 0x1d00_ffff),
            (0x1a2b_3c4d, 0, 11, 6600, 0x1a2b_3c4d),
            (0x0101_0000, 0, 2, 1200, 0x0101_0000),
            (0x0101_0000, 0, 2, 174_000, 0x0102_0000),
            (0x0101_0000, 0, 51, 8_670_600, 0x0704_0000),
            (0x0101_0000, 0, 224, 38_668_800, 0x1d00_8000),
            (0x0101_0000, 0, 225, 38_842_200, 0x1d00_ffff),
            (0x1d00_ffff, 0, 2, 0, 0x1d00_fec5),
            (0x1d00_ffff, 0, 290, 0, 0x1c7f_62c0),
            (0x1d00_ffff, 0, 63_074, 0, 0x011f_0000),
            (0x1d00_ffff, 0, 64_514, 0, 0x0101_0000),
            (0x1802_aee8, 0, 3, 1310, 0x1802_ad91),
            (0x1802_aee8, 0, 9, 7099, 0x1802_b39c),
            (0x1802_aee8, 0, 101, 63_201, 0x1802_b620),
            (0x1802_aee8, 0, 1001, 589_738, 0x1802_91ad),
            (0x1802_aee8, 0, 4, 1398, 0x1802_ac28),
            (0x1802_aee8, 0, 1001, 293_713, 0x1800_c896),
            (0x1802_aee8, 10_000, 3, 11_199, 0x1802_ad44),
            (0x1802_aee8, 10_000, 3876, 7326, 0x160f_74a0),
        ];
        for &(anchor_bits, anchor_time, height, time, bits) in vectors {
            let anchor = Anchor {
                height: 1,
                bits: anchor_bits,
                parent_time: anchor_time,
                half_life: two_days,
                switches: &[],
            };
            assert_eq!(
                next_bits(&anchor, height, time),
                Some(bits),
                "{anchor_bits:#x} {height} {time}"
            );
        }
        let anchor = Anchor {
            height: 1,
            bits: 0x1d00_ffff,
            parent_time: 0,
            half_life: two_days,
            switches: &[],
        };
        assert_eq!(
            next_bits(&anchor, 2, 40 * two_days as u32),
            Some(0x1d00_ffff)
        );
    }

    // What: real Chipnet blocks around the one-minute switch (height, time,
    // bits), from a node that follows the upgraded chain (2026-11-15, the
    // same rows P2Poolv2's ASERT tests read). Each block carries the bits
    // ASERT gives from its parent, ten times easier from block 332,451 on,
    // or the limit's after a gap of more than 20 minutes before the switch
    // (332,441 and 332,445) and of more than 2 minutes after it (332,451 and
    // 332,454).
    // Look here if: the switch, the ticks or the interval ratio changes.
    #[test]
    fn chipnet_blocks_around_the_switch_carry_the_bits_computed_for_them() {
        const BLOCKS: [(u32, u32, u32); 22] = [
            (332_439, 1_794_740_864, 0x1a21_8c7e),
            (332_440, 1_794_741_541, 0x1a1f_4cf0),
            (332_441, 1_794_742_743, 0x1d00_ffff),
            (332_442, 1_794_742_920, 0x1a23_ac7c),
            (332_443, 1_794_743_094, 0x1a20_e1df),
            (332_444, 1_794_743_302, 0x1a1e_4b31),
            (332_445, 1_794_744_504, 0x1d00_ffff),
            (332_446, 1_794_744_756, 0x1a1f_8ac0),
            (332_447, 1_794_745_241, 0x1a1d_8002),
            (332_448, 1_794_745_658, 0x1a1c_dab3),
            (332_449, 1_794_745_967, 0x1a1b_dac4),
            (332_450, 1_794_745_996, 0x1a1a_55f5),
            (332_451, 1_794_746_156, 0x1d00_ffff),
            (332_452, 1_794_746_219, 0x1b00_f080),
            (332_453, 1_794_746_263, 0x1b00_f0a4),
            (332_454, 1_794_746_387, 0x1d00_ffff),
            (332_455, 1_794_746_301, 0x1b00_f2e0),
            (332_456, 1_794_746_372, 0x1b00_ec23),
            (332_457, 1_794_746_406, 0x1b00_eca3),
            (332_458, 1_794_746_447, 0x1b00_eb75),
            (332_459, 1_794_746_537, 0x1b00_ea99),
            (332_460, 1_794_746_573, 0x1b00_ebf4),
        ];
        let mut minimum = Vec::new();
        for pair in BLOCKS.windows(2) {
            let [(parent_height, parent_time, _), (height, time, bits)] = pair else {
                unreachable!()
            };
            let gap = CHIPNET.min_difficulty_gap(*parent_height);
            let expected = if *time > parent_time + gap {
                minimum.push(*height);
                0x1d00_ffff
            } else {
                next_bits(&CHIPNET, *parent_height, *parent_time).unwrap()
            };
            assert_eq!(expected, *bits, "block {height}");
        }
        assert_eq!(minimum, [332_441, 332_445, 332_451, 332_454]);
    }

    // What: Chipnet's ticks and intervals on each side of the switch, the
    // minimum-difficulty gap one block either side of it, and a ten-times
    // easier target for the first one-minute block on schedule.
    // Look here if: the switch moves or a second one is added.
    #[test]
    fn chipnet_switches_to_one_minute_blocks_after_block_332450() {
        assert_eq!(CHIPNET.ticks(332_449), 332_449 * 600);
        assert_eq!(CHIPNET.ticks(332_450), 199_470_000);
        assert_eq!(CHIPNET.ticks(332_451), 199_470_060);
        assert_eq!(CHIPNET.ticks(332_460), 199_470_600);
        assert_eq!(CHIPNET.interval_after(332_449), 600);
        assert_eq!(CHIPNET.interval_after(332_450), 60);
        assert_eq!(CHIPNET.min_difficulty_gap(332_449), 1_200);
        assert_eq!(CHIPNET.min_difficulty_gap(332_450), 120);
        // A ten-minute-only network never changes.
        let ten = Anchor {
            switches: &[],
            ..CHIPNET
        };
        assert_eq!(ten.ticks(950_000), 950_000 * 600);
        assert_eq!(ten.min_difficulty_gap(950_000), 1_200);
        // On mainnet's numbers, below the limit: the same schedule gives a
        // target exactly ten times larger for a 60-tick block.
        let reference = BigUint::from_bytes_le(&compact_target(0x1804_dafe).unwrap());
        let limit = pow_limit();
        let slow = calculate(&reference, 600 * 1_001, 600 * 1_000, 600, &limit, 172_800);
        let fast = calculate(&reference, 600 * 1_001, 600 * 1_000, 60, &limit, 172_800);
        assert_eq!(fast.unwrap(), slow.unwrap() * 10u8);
        // An interval that does not divide 600, or none, is refused.
        for interval in [0, 7, 601] {
            assert_eq!(
                calculate(&reference, 0, 0, interval, &limit, 172_800),
                None,
                "{interval}"
            );
        }
    }

    #[test]
    fn max_block_time_follows_faster_blocks_activation_and_transition_floor() {
        let now = 1_800_000_000;
        // Before Faster Blocks (interval 600): fixed 2-hour future limit.
        assert_eq!(max_block_time(SPACING, now, now), now + 7_200);
        assert_eq!(max_block_time(SPACING, now, now + 5_000), now + 7_200);
        // Active Faster Blocks (interval 60) with MTP at or below now + 720:
        // exactly now + 720 (+/-1 s around MTP boundary).
        assert_eq!(max_block_time(60, now, now + 719), now + 720);
        assert_eq!(max_block_time(60, now, now + 720), now + 720);
        // Transition floor: MTP > now + 720 allows mtp + 1, capped at now + 7200.
        assert_eq!(max_block_time(60, now, now + 721), now + 722);
        assert_eq!(max_block_time(60, now, now + 7_199), now + 7_200);
        assert_eq!(max_block_time(60, now, now + 7_200), now + 7_200);
        assert_eq!(max_block_time(60, now, now + 8_000), now + 7_200);
        // Chipnet activation boundary: parent 332,449 -> 600 (7200 s), 332,450 -> 60 (720 s).
        assert_eq!(
            max_block_time(CHIPNET.interval_after(332_449), now, now),
            now + 7_200
        );
        assert_eq!(
            max_block_time(CHIPNET.interval_after(332_450), now, now),
            now + 720
        );
    }
}
