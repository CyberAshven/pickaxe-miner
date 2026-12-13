//! Token-selected fee policy; a work recipient is fixed before hashing.
use crate::config::{self, MiningNetwork};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

pub mod bch;
pub mod host;

/// What: a token's donation, as a share of the mining work itself in
/// hundredths of a percent. Each token has a default a miner can raise in
/// Advanced settings: 4% for PHOTON and ELECTRIC, which is also their
/// minimum in every build (`raised_to`), and 1.5% for every token added
/// later. BCH and its merge-mined tokens keep their own policy
/// (`bch::BchDonation`), at least 1% in every build.
/// Why: the operator's rules (2026-10-08, 2026-11-22, 2026-12-12).
/// Check: raising it moves only the project's share; lowering it below the
/// default shrinks every share in proportion (`work_shares`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct TokenDonation(u16);

/// The default of every token added after PHOTON and ELECTRIC.
pub const NEW_TOKEN_DONATION: TokenDonation = TokenDonation(150);
/// The most a hosting site may take, out of the miner's remaining work.
pub const MAX_HOST_FEE_BPS: u16 = 1_000;
/// The most a miner can donate: the miner keeps a share of the work.
const MAX_TOKEN_DONATION_BPS: u16 = 9_950;
/// Steps of the Advanced setting: 0.5%.
const TOKEN_DONATION_STEP_BPS: u16 = 50;

impl TokenDonation {
    pub const fn from_bps(bps: u16) -> Self {
        Self(if bps > MAX_TOKEN_DONATION_BPS {
            MAX_TOKEN_DONATION_BPS
        } else {
            bps
        })
    }

    pub const fn bps(self) -> u16 {
        self.0
    }

    /// Not below `floor`. PHOTON and ELECTRIC pass their 4% default.
    pub const fn raised_to(self, floor: Self) -> Self {
        if self.0 < floor.0 {
            floor
        } else {
            self
        }
    }

    /// The next 0.5% step up or down, down to 0%.
    pub fn adjusted(self, increase: bool) -> Self {
        let next = if increase {
            (self.0 / TOKEN_DONATION_STEP_BPS + 1).saturating_mul(TOKEN_DONATION_STEP_BPS)
        } else {
            self.0.div_ceil(TOKEN_DONATION_STEP_BPS).saturating_sub(1) * TOKEN_DONATION_STEP_BPS
        };
        Self::from_bps(next)
    }

    /// The work shares `[project, collaborator]` of this donation, for a
    /// token whose `default` donation takes `shares`: at or above the
    /// default the rest goes to the project; below it both shrink in
    /// proportion, to none at 0%.
    pub fn work_shares(self, default: Self, shares: [u16; 2]) -> [u16; 2] {
        if self >= default {
            return [shares[0].saturating_add(self.0 - default.0), shares[1]];
        }
        let collaborator =
            (u32::from(shares[1]) * u32::from(self.0) / u32::from(default.0.max(1))) as u16;
        [self.0 - collaborator, collaborator]
    }
}

impl TryFrom<u16> for TokenDonation {
    type Error = String;
    fn try_from(bps: u16) -> Result<Self, String> {
        if bps > MAX_TOKEN_DONATION_BPS {
            return Err("a token donation must be below 100%".into());
        }
        Ok(Self(bps))
    }
}

impl From<TokenDonation> for u16 {
    fn from(value: TokenDonation) -> Self {
        value.0
    }
}

impl FromStr for TokenDonation {
    type Err = String;
    /// A percentage such as "4", "4.5" or "6.25".
    fn from_str(value: &str) -> Result<Self, String> {
        let invalid = || "use a donation percentage with at most two decimal places".to_owned();
        let (whole, fraction) = value.trim().split_once('.').unwrap_or((value.trim(), ""));
        if whole.is_empty()
            || whole.len() > 3
            || fraction.len() > 2
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return Err(invalid());
        }
        let whole: u16 = whole.parse().map_err(|_| invalid())?;
        let fraction: u16 = format!("{fraction:0<2}").parse().map_err(|_| invalid())?;
        let bps = whole
            .checked_mul(100)
            .and_then(|bps| bps.checked_add(fraction))
            .ok_or_else(invalid)?;
        Self::try_from(bps)
    }
}

impl fmt::Display for TokenDonation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:02}%", self.0 / 100, self.0 % 100)
    }
}

/// Basis points for project and collaborator. A hybrid's reward split applies
/// only to personal work, never to developer wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Work([u16; 2]),
    #[allow(dead_code)] // Selected by a token once its payout adapter supports splits.
    RewardSplit([u16; 2]),
    #[allow(dead_code)] // Selected independently by each token.
    Hybrid {
        work: [u16; 2],
        reward: [u16; 2],
    },
}
impl Scheme {
    pub fn work(self) -> [u16; 2] {
        match self {
            Self::Work(shares) | Self::Hybrid { work: shares, .. } => shares,
            Self::RewardSplit(_) => [0, 0],
        }
    }
    pub fn reward(self) -> [u16; 2] {
        match self {
            Self::RewardSplit(shares) | Self::Hybrid { reward: shares, .. } => shares,
            Self::Work(_) => [0, 0],
        }
    }
    pub fn validate(self) -> Result<(), String> {
        for shares in [self.work(), self.reward()] {
            if u32::from(shares[0]) + u32::from(shares[1]) >= 10_000 {
                return Err("fee shares must leave a positive miner allocation".into());
            }
        }
        Ok(())
    }
    /// Integer conservation without intermediate overflow, including u128::MAX.
    pub fn split_reward(self, amount: u128, recipient: Recipient) -> Result<[u128; 3], String> {
        self.validate()?;
        // A host is paid by mining its own work, never by dividing a reward.
        if recipient == Recipient::Host {
            return Err("a host fee is a share of work, not a cut of a reward".into());
        }
        if recipient != Recipient::Miner {
            let mut amounts = [0; 3];
            amounts[recipient as usize] = amount;
            return Ok(amounts);
        }
        let [a, b] = self.reward().map(|bps| {
            amount / 10_000 * u128::from(bps) + amount % 10_000 * u128::from(bps) / 10_000
        });
        Ok([amount - a - b, a, b])
    }
    pub fn description(self) -> String {
        let format = |shares: [u16; 2]| {
            format!(
                "{}%",
                (u32::from(shares[0]) + u32::from(shares[1])) as f64 / 100.0
            )
        };
        match self {
            Self::Work(shares) => format!("Donation: {}", format(shares)),
            Self::RewardSplit(shares) => format!("Reward fee: {}", format(shares)),
            Self::Hybrid { work, reward } => format!(
                "Work fee: {}; personal-reward fee: {}",
                format(work),
                format(reward)
            ),
        }
    }
}

/// Selected by the token registry, never inferred from network or difficulty.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub scheme: Scheme,
    pub addresses: [&'static str; 2],
    /// A launcher's host fee, out of the miner's share after the donation.
    /// Only solo GPU token mining sets it (`RuntimeConfig::host_fee`).
    pub host: Option<host::HostFee>,
}
impl Policy {
    /// The addresses of `[miner, project, collaborator, host]`, in
    /// `Recipient` order. With no host fee the host's slot is the miner's;
    /// its schedule never selects it.
    pub fn payouts(self, network: MiningNetwork, miner: &str) -> Result<[String; 4], String> {
        self.schedule(1, 0)?;
        let [a, b] = self.addresses;
        let miner = config::validate_payout_address(network, miner)?;
        let host = match self.host {
            Some(host) if host.network() != network => {
                return Err("the host address is for another network".into())
            }
            Some(host) => host.address(),
            None => miner.clone(),
        };
        Ok([
            miner,
            config::reprefix_p2pkh_payout(a, network)?,
            config::reprefix_p2pkh_payout(b, network)?,
            host,
        ])
    }

    /// The host fee in hundredths of a percent of the work; 0 without one.
    pub fn host_bps(self) -> u16 {
        self.host.map_or(0, host::HostFee::bps)
    }

    /// This policy's work schedule, the host's share included.
    pub fn schedule(self, unit: u64, random: u64) -> Result<Schedule, String> {
        Schedule::with_host(self.scheme, unit, random, self.host_bps())
    }

    // What: the recipients a win may pay, with their addresses: the miner
    // always, each donation recipient with a work share, and the host when
    // this policy has one.
    // Why: every winner is rebuilt independently for one of these before it
    // is journaled; a recipient with no share of the work never wins.
    // Look here if: a host's or donation's win is refused as unauthorized.
    pub fn authorized(
        self,
        network: MiningNetwork,
        miner: &str,
    ) -> Result<Vec<(Recipient, String)>, String> {
        let work = self.scheme.work();
        Ok(Recipient::EVERY
            .into_iter()
            .zip(self.payouts(network, miner)?)
            .filter(|(recipient, _)| match recipient {
                Recipient::Miner => true,
                Recipient::Project => work[0] > 0,
                Recipient::Collaborator => work[1] > 0,
                Recipient::Host => self.host.is_some(),
            })
            .collect())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Recipient {
    Miner,
    Project,
    Collaborator,
    /// A site that hosts the miner. Paid from the miner's remaining work.
    Host,
}
impl Recipient {
    pub const ALL: [Self; 3] = [Self::Miner, Self::Project, Self::Collaborator];
    /// `ALL` and the host, in `Policy::payouts` order.
    pub const EVERY: [Self; 4] = [Self::Miner, Self::Project, Self::Collaborator, Self::Host];
}

/// Counts completed hashes, retaining allocation across pauses, jobs and keys.
pub struct Schedule {
    unit: u64,
    weights: [u64; 4],
    position: u64,
    /// Zero unless a hosting site or a launcher set a fee.
    host_bps: u16,
}
impl Schedule {
    /// Change future work without resetting the nonce allocation
    /// or changing the recipient of an already reserved GPU batch.
    pub fn set_scheme(&mut self, scheme: Scheme) -> Result<(), String> {
        let old_cycle = self.weights.iter().sum::<u64>() * self.unit;
        let mut next = Self::with_host(scheme, self.unit, 0, self.host_bps)?;
        let new_cycle = next.weights.iter().sum::<u64>() * next.unit;
        // Preserve progress through the cycle when a different GCD changes
        // its length; toggling rates must not restart the personal-work part.
        next.position =
            (u128::from(self.position) * u128::from(new_cycle) / u128::from(old_cycle)) as u64;
        *self = next;
        Ok(())
    }

    pub fn new(scheme: Scheme, unit: u64, random: u64) -> Result<Self, String> {
        Self::with_host(scheme, unit, random, 0)
    }

    /// `host_bps` comes out of the miner's share. Zero keeps the donation split.
    pub fn with_host(
        scheme: Scheme,
        unit: u64,
        random: u64,
        host_bps: u16,
    ) -> Result<Self, String> {
        scheme.validate()?;
        if host_bps > MAX_HOST_FEE_BPS {
            return Err("a host fee must be at most 10%".into());
        }
        let [project, collaborator] = scheme.work().map(u64::from);
        let host = u64::from(host_bps);
        let miner = 10_000 - project - collaborator;
        if host >= miner {
            return Err("a host fee must leave the miner a share of the work".into());
        }
        let weights = [miner - host, project, collaborator, host];
        let gcd = |mut a: u64, mut b: u64| {
            while b != 0 {
                (a, b) = (b, a % b);
            }
            a
        };
        let divisor = gcd(gcd(gcd(weights[0], project), collaborator), host);
        let weights = weights.map(|weight| weight / divisor);
        let cycle = weights
            .iter()
            .sum::<u64>()
            .checked_mul(unit)
            .filter(|cycle| *cycle > 0)
            .ok_or("invalid work allocation period")?;
        Ok(Self {
            unit,
            weights,
            position: random % cycle,
            host_bps,
        })
    }
    pub fn recipient(&self) -> Recipient {
        let slot = self.position / self.unit;
        let mut covered = 0u64;
        for (weight, recipient) in self.weights.into_iter().zip([
            Recipient::Miner,
            Recipient::Project,
            Recipient::Collaborator,
            Recipient::Host,
        ]) {
            covered += weight;
            if slot < covered {
                return recipient;
            }
        }
        Recipient::Miner
    }
    pub fn limit_batch(&self, requested: u32) -> u32 {
        u64::from(requested).min(self.unit - self.position % self.unit) as u32
    }
    pub fn record(&mut self, completed: u32) -> Result<(), String> {
        if completed > self.limit_batch(completed) {
            return Err("GPU batch crossed its mining-work allocation".into());
        }
        let cycle = self.weights.iter().sum::<u64>() * self.unit;
        self.position =
            ((u128::from(self.position) + u128::from(completed)) % u128::from(cycle)) as u64;
        Ok(())
    }
}

pub(crate) fn require_direct_reward_policy(scheme: crate::donation::Scheme) -> Result<(), String> {
    scheme.validate()?;
    if scheme.reward() != [0, 0] {
        return Err(
            "this PHOTON deployment supports work fees only; a reward-split adapter is required"
                .into(),
        );
    }
    Ok(())
}

fn percent_bps(percent: f64, label: &str) -> Result<u16, String> {
    if !percent.is_finite() || percent < 0.0 {
        return Err(format!("{label} must be a percentage"));
    }
    let scaled = percent * 100.0;
    let bps = scaled.round();
    if (scaled - bps).abs() > 1e-6 || !(0.0..=10_000.0).contains(&bps) {
        return Err(format!(
            "{label} must be a percentage with at most two decimal places"
        ));
    }
    Ok(bps as u16)
}

/// "2%", "2.5%" or "2.25%".
fn percent_label(bps: u16) -> String {
    if bps.is_multiple_of(100) {
        format!("{}%", bps / 100)
    } else if bps.is_multiple_of(10) {
        format!("{}.{}%", bps / 100, bps % 100 / 10)
    } else {
        format!("{}.{:02}%", bps / 100, bps % 100)
    }
}

/// Browser work split. A donation of 0 means the token default. Lower is
/// rejected. Higher adds to the project share. The host percent, at most
/// 10%, comes out of the miner's remaining share.
pub fn host_work(
    scheme: Scheme,
    default: TokenDonation,
    donation_percent: f64,
    host_percent: f64,
) -> Result<(Scheme, u16), String> {
    require_direct_reward_policy(scheme)?;
    let Scheme::Work(shares) = scheme else {
        return Err("a host fee needs a work donation".into());
    };
    let donation = if donation_percent == 0.0 {
        default
    } else {
        let bps = percent_bps(donation_percent, "donation")?;
        if bps < default.bps() {
            return Err("a host cannot lower the donation".into());
        }
        TokenDonation::try_from(bps)?
    };
    let host_bps = percent_bps(host_percent, "host fee")?;
    if host_bps > MAX_HOST_FEE_BPS {
        return Err("a host fee must be at most 10%".into());
    }
    let scheme = Scheme::Work(donation.work_shares(default, shares));
    Schedule::with_host(scheme, 1, 0, host_bps)?;
    Ok((scheme, host_bps))
}

/// One line a page can show. The percentages are shares of the work.
pub fn describe_host_work(scheme: Scheme, host_bps: u16) -> String {
    let [project, collaborator] = scheme.work();
    let donation = u32::from(project) + u32::from(collaborator);
    let miner = 10_000u32 - donation - u32::from(host_bps);
    let donation = if collaborator == 0 {
        format!("donation {}", percent_label(donation as u16))
    } else {
        format!(
            "donation {} ({} + {})",
            percent_label(donation as u16),
            percent_label(project),
            percent_label(collaborator)
        )
    };
    if host_bps == 0 {
        format!("Work: {donation}, miner {}.", percent_label(miner as u16))
    } else {
        format!(
            "Work: {donation}, host {}, miner {}.",
            percent_label(host_bps),
            percent_label(miner as u16)
        )
    }
}

// What: a donation as a page shows it while mining: the one chosen, with
// "restart to apply" while it differs from the running one.
// Why: the owner's rule (2026-12-12): a donation change takes a restart.
// Look here if: a page shows a changed donation as already in effect.
pub fn donation_label<T: fmt::Display + PartialEq>(now: T, next: Option<T>) -> String {
    match next {
        Some(next) if next != now => format!("{next} · restart to apply"),
        _ => now.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_changed_donation_says_restart_to_apply() {
        let four = TokenDonation::from_bps(400);
        let five = TokenDonation::from_bps(500);
        assert_eq!(donation_label(four, None), "4.00%");
        assert_eq!(donation_label(four, Some(four)), "4.00%");
        assert_eq!(donation_label(four, Some(five)), "5.00% · restart to apply");
    }

    use super::*;

    #[test]
    fn a_token_donation_moves_in_half_percent_steps_down_to_zero() {
        let photon = TokenDonation::from_bps(400);
        assert_eq!("4".parse::<TokenDonation>().unwrap(), photon);
        assert_eq!("4.5".parse::<TokenDonation>().unwrap().bps(), 450);
        assert_eq!("6.25".parse::<TokenDonation>().unwrap().bps(), 625);
        for bad in ["", "-1", "4.555", "100", "1e2", "4,5", "1000"] {
            assert!(bad.parse::<TokenDonation>().is_err(), "{bad}");
        }
        assert_eq!(photon.to_string(), "4.00%");
        assert_eq!(photon.adjusted(true).bps(), 450);
        assert_eq!(photon.adjusted(false).bps(), 350);
        assert_eq!(TokenDonation::from_bps(475).adjusted(false).bps(), 450);
        assert_eq!(TokenDonation::from_bps(9_950).adjusted(true).bps(), 9_950);
        assert_eq!(NEW_TOKEN_DONATION.to_string(), "1.50%");
        // Down to 0%, and no lower.
        assert_eq!(TokenDonation::from_bps(50).adjusted(false).bps(), 0);
        assert_eq!(TokenDonation::from_bps(0).adjusted(false).bps(), 0);
        assert_eq!("0".parse::<TokenDonation>().unwrap().bps(), 0);
        // Shares: the rest to the project above the default, in proportion
        // below it.
        let split = [200, 200];
        assert_eq!(photon.work_shares(photon, split), [200, 200]);
        assert_eq!(
            TokenDonation::from_bps(600).work_shares(photon, split),
            [400, 200]
        );
        assert_eq!(
            TokenDonation::from_bps(150).work_shares(photon, split),
            [75, 75]
        );
        assert_eq!(
            TokenDonation::from_bps(75).work_shares(photon, split),
            [38, 37]
        );
        assert_eq!(
            TokenDonation::from_bps(0).work_shares(photon, split),
            [0, 0]
        );
        assert_eq!(
            TokenDonation::from_bps(150).work_shares(photon, [400, 0]),
            [150, 0]
        );
        let schedule = Schedule::new(Scheme::Work([0, 0]), 7, 3).unwrap();
        assert_eq!(schedule.recipient(), Recipient::Miner);
        assert!(serde_json::from_str::<TokenDonation>("10000").is_err());
        assert_eq!(serde_json::to_string(&photon).unwrap(), "400");
    }

    #[test]
    fn fee_description_reports_only_totals() {
        assert_eq!(Scheme::Work([200, 200]).description(), "Donation: 4%");
        assert_eq!(
            Scheme::Hybrid {
                work: [150, 100],
                reward: [100, 50],
            }
            .description(),
            "Work fee: 2.5%; personal-reward fee: 1.5%"
        );
    }

    #[test]
    fn policy_modes_conserve_rewards_and_actual_work() {
        for scheme in [
            Scheme::Work([200, 200]),
            Scheme::Work([400, 0]),
            Scheme::RewardSplit([100, 100]),
            Scheme::Hybrid {
                work: [200, 100],
                reward: [150, 50],
            },
        ] {
            for amount in [0, 1, 99, 10_000, u128::MAX] {
                for recipient in Recipient::ALL {
                    let split = scheme.split_reward(amount, recipient).unwrap();
                    assert_eq!(split.iter().sum::<u128>(), amount);
                    if recipient != Recipient::Miner {
                        assert_eq!(split[recipient as usize], amount);
                    }
                }
            }
            for start in [0, 1, 4799, 4900, u64::MAX] {
                let mut schedule = Schedule::new(scheme, 101, start).unwrap();
                let period = schedule.weights.iter().sum::<u64>() * schedule.unit;
                let mut remaining = period;
                let mut counts = [0u64; 4];
                while remaining > 0 {
                    let count = schedule.limit_batch(37.min(remaining as u32));
                    counts[schedule.recipient() as usize] += u64::from(count);
                    schedule.record(count).unwrap();
                    remaining -= u64::from(count);
                }
                assert_eq!(counts, schedule.weights.map(|weight| weight * 101));
                assert_eq!(schedule.position, start % period);
            }
        }
        assert!(Scheme::Work([u16::MAX, 1]).validate().is_err());
        assert!(Scheme::Hybrid {
            work: [0, 0],
            reward: [5000, 5000]
        }
        .validate()
        .is_err());
        assert!(Schedule::new(Scheme::Work([200, 200]), u64::MAX, 0).is_err());
        let mut schedule = Schedule::new(Scheme::Work([200, 200]), 100, 4799).unwrap();
        assert!(schedule.record(2).is_err());
        schedule.record(0).unwrap();
        assert_eq!(schedule.position, 4799);
    }

    // What: a launcher's host fee on a token policy: a fourth work share out
    // of the miner's, paid in full over each cycle, with the donation's
    // shares exactly as without it; at most 10%, and never all of the
    // miner's share.
    #[test]
    fn a_launchers_host_fee_is_a_work_share_beside_an_unchanged_donation() {
        use crate::config::{MiningNetwork, MiningToken};
        let network = MiningNetwork::Mainnet;
        let host = |bps| host::HostFee::new(network, [0x56; 20], false, bps);
        // 10.00% is accepted, 10.01% refused, and 0 is no fee.
        assert!(host(1_000).is_ok());
        assert_eq!(host(1_001).unwrap_err(), "a host fee must be at most 10%");
        assert!(host(0).is_err());
        let plain = MiningToken::Photon.fee_policy(network);
        let hosted = Policy {
            host: Some(host(250).unwrap()),
            ..plain
        };
        let cycle = |policy: Policy| {
            let mut schedule = policy.schedule(7, 12_345).unwrap();
            let period = schedule.weights.iter().sum::<u64>() * schedule.unit;
            let mut counts = [0u64; 4];
            let mut remaining = period;
            while remaining > 0 {
                let count = schedule.limit_batch(remaining.min(1_000) as u32);
                counts[schedule.recipient() as usize] += u64::from(count);
                schedule.record(count).unwrap();
                remaining -= u64::from(count);
            }
            assert_eq!(schedule.position, 12_345 % period);
            counts.map(|count| count * 10_000 / period)
        };
        // Basis points of the work over one whole cycle.
        assert_eq!(cycle(plain), [9_600, 400, 0, 0]);
        assert_eq!(cycle(hosted), [9_350, 400, 0, 250]);
        assert_eq!(hosted.scheme, plain.scheme);
        // The payouts and the recipients a win may pay.
        let miner = crate::tx::p2pkh_hash_to_cashaddr_for_network(&[0x12; 20], network).unwrap();
        let host_address = host(250).unwrap().address();
        let payouts = hosted.payouts(network, &miner).unwrap();
        assert_eq!(payouts[Recipient::Host as usize], host_address);
        assert_eq!(&payouts[..3], &plain.payouts(network, &miner).unwrap()[..3]);
        assert_eq!(plain.payouts(network, &miner).unwrap()[3], miner);
        let recipients = |policy: Policy| {
            policy
                .authorized(network, &miner)
                .unwrap()
                .into_iter()
                .map(|(recipient, _)| recipient)
                .collect::<Vec<_>>()
        };
        // PHOTON's whole donation goes to the project, so the collaborator
        // has no work and never wins; a split donation authorizes both.
        assert_eq!(recipients(plain), [Recipient::Miner, Recipient::Project]);
        assert_eq!(
            recipients(hosted),
            [Recipient::Miner, Recipient::Project, Recipient::Host]
        );
        let split = Policy {
            scheme: Scheme::Work([200, 200]),
            ..hosted
        };
        assert_eq!(cycle(split), [9_350, 200, 200, 250]);
        assert_eq!(recipients(split), Recipient::EVERY.to_vec());
        // A host for another network is refused.
        assert!(hosted
            .payouts(
                MiningNetwork::Chipnet,
                &miner.replace("bitcoincash", "bchtest")
            )
            .is_err());
        // The host fee equal to the miner's remaining share is refused; one
        // hundredth of a percent less is accepted.
        let nearly_all = Policy {
            scheme: Scheme::Work([9_000, 0]),
            ..plain
        };
        let with = |bps| Policy {
            host: Some(host(bps).unwrap()),
            ..nearly_all
        };
        assert_eq!(
            with(1_000).schedule(1, 0).err().unwrap(),
            "a host fee must leave the miner a share of the work"
        );
        assert!(with(1_000).payouts(network, &miner).is_err());
        assert!(with(999).schedule(1, 0).is_ok());
        assert!(with(999).payouts(network, &miner).is_ok());
    }

    #[test]
    fn a_host_fee_comes_out_of_the_miners_share() {
        let default = TokenDonation::from_bps(400);
        let (scheme, host) = host_work(Scheme::Work([200, 200]), default, 0.0, 10.0).unwrap();
        assert_eq!(scheme, Scheme::Work([200, 200]));
        assert_eq!(host, 1_000);
        assert_eq!(
            describe_host_work(scheme, host),
            "Work: donation 4% (2% + 2%), host 10%, miner 86%."
        );
        let mut schedule = Schedule::with_host(scheme, 100, 0, host).unwrap();
        let period = schedule.weights.iter().sum::<u64>() * schedule.unit;
        let mut counts = [0u64; 4];
        let mut remaining = period;
        while remaining > 0 {
            let count = schedule.limit_batch(remaining as u32);
            counts[schedule.recipient() as usize] += u64::from(count);
            schedule.record(count).unwrap();
            remaining -= u64::from(count);
        }
        let total = counts.iter().sum::<u64>();
        assert_eq!(counts[0] * 100 / total, 86);
        assert_eq!(counts[1] * 100 / total, 2);
        assert_eq!(counts[2] * 100 / total, 2);
        assert_eq!(counts[3] * 100 / total, 10);
        let plain = Schedule::new(Scheme::Work([200, 200]), 100, 0).unwrap();
        assert_eq!(plain.weights[3], 0);
        assert_eq!(
            &plain.weights[..3],
            &Schedule::with_host(Scheme::Work([200, 200]), 100, 0, 0)
                .unwrap()
                .weights[..3]
        );
        let (raised, _) = host_work(Scheme::Work([200, 200]), default, 6.0, 0.0).unwrap();
        assert_eq!(raised, Scheme::Work([400, 200]));
        assert_eq!(
            describe_host_work(raised, 0),
            "Work: donation 6% (4% + 2%), miner 94%."
        );
        let (chipnet, _) = host_work(Scheme::Work([400, 0]), default, 0.0, 0.0).unwrap();
        assert_eq!(
            describe_host_work(chipnet, 0),
            "Work: donation 4%, miner 96%."
        );
        assert!(host_work(Scheme::Work([200, 200]), default, 2.0, 0.0).is_err());
        assert!(host_work(Scheme::Work([200, 200]), default, 0.0, 10.5).is_err());
        assert!(Schedule::with_host(Scheme::Work([200, 200]), 1, 0, 1_001).is_err());
    }
}
