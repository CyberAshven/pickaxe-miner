//! A launcher's host fee: a program that starts Pickaxe (such as a node's
//! Mine button) may take a share of the mining it brings.
// What: the host fee a launcher sets at each start, from
// `PICKAXE_HOST_ADDRESS` and `PICKAXE_HOST_FEE` or `--host-address` and
// `--host-fee` (a flag wins over the environment). Both are needed, or
// neither. At most 10% (`MAX_HOST_FEE_BPS`), always out of the miner's share
// after the donation: never lower than, and never part of, the donation.
// Solo GPU tokens mine it as work (`Policy::host`, `Recipient::Host`); BCH
// solo on the ASIC server pays it as a coinbase output, the pool fee's
// (`PoolFee` in coinbase mode). Other modes leave it unused.
// Why: the owner's rule (2026-12-12): launchers earn from the mining they
// bring; the miner cannot change it and it is never saved.
// Look here if: a host fee is refused, saved to a profile, or lowers the
// donation.
use super::{percent_bps, percent_label, MAX_HOST_FEE_BPS};
use crate::config::{self, MiningNetwork};
use std::{fmt, sync::OnceLock};

/// The launcher's host address.
pub const ADDRESS_ENV: &str = "PICKAXE_HOST_ADDRESS";
/// The launcher's host fee, a percentage such as 2.5.
pub const FEE_ENV: &str = "PICKAXE_HOST_FEE";

/// A host fee as the launcher gave it: the rate is checked, the address is
/// checked for a network when a session starts (`for_network`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRequest {
    pub address: String,
    pub bps: u16,
}

impl HostRequest {
    /// The host fee from the flags and the environment. Each flag wins over
    /// its variable; an empty value is unset. A fee of 0 with no address is
    /// no host fee.
    pub fn resolve(
        flag_address: Option<&str>,
        flag_fee: Option<&str>,
        env_address: Option<&str>,
        env_fee: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let given = |flag: Option<&str>, env: Option<&str>| {
            flag.or(env)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let address = given(flag_address, env_address);
        let bps = given(flag_fee, env_fee)
            .map(|fee| parse_percent(&fee))
            .transpose()?
            .filter(|bps| *bps > 0);
        match (address, bps) {
            (None, None) => Ok(None),
            (Some(_), None) => Err("a host fee needs a percentage".into()),
            (None, Some(_)) => Err("a host fee needs an address".into()),
            (Some(address), Some(bps)) => Ok(Some(Self { address, bps })),
        }
    }

    /// `resolve` with this process's environment.
    pub fn from_env(
        flag_address: Option<&str>,
        flag_fee: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let env_address = std::env::var(ADDRESS_ENV).ok();
        let env_fee = std::env::var(FEE_ENV).ok();
        Self::resolve(
            flag_address,
            flag_fee,
            env_address.as_deref(),
            env_fee.as_deref(),
        )
    }

    /// The host fee on `network`: its address must be a P2PKH CashAddr of
    /// that network, as the miner's payout is.
    pub fn for_network(&self, network: MiningNetwork) -> Result<HostFee, String> {
        let address = config::validate_payout_address(network, &self.address)
            .map_err(|error| format!("host address: {error}"))?;
        let locking = crate::tx::cashaddr_to_p2pkh_locking(&address)?;
        let hash: [u8; 20] = locking
            .get(3..23)
            .and_then(|hash| hash.try_into().ok())
            .ok_or("host address: P2PKH locking bytecode omitted its hash")?;
        let token_aware = address
            .split_once(':')
            .is_some_and(|(_, payload)| payload.starts_with('z'));
        HostFee::new(network, hash, token_aware, self.bps)
    }
}

/// A percentage such as "2.5" in hundredths of a percent, at most 10%.
fn parse_percent(value: &str) -> Result<u16, String> {
    let percent: f64 = value
        .parse()
        .map_err(|_| "a host fee must be a percentage".to_owned())?;
    let bps = percent_bps(percent, "a host fee")?;
    if bps > MAX_HOST_FEE_BPS {
        return Err("a host fee must be at most 10%".into());
    }
    Ok(bps)
}

/// A host fee checked for one network. It is `Copy` (the address is kept as
/// its key hash), so it rides on `donation::Policy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostFee {
    network: MiningNetwork,
    hash: [u8; 20],
    token_aware: bool,
    bps: u16,
}

impl HostFee {
    pub fn new(
        network: MiningNetwork,
        hash: [u8; 20],
        token_aware: bool,
        bps: u16,
    ) -> Result<Self, String> {
        if bps == 0 {
            return Err("a host fee needs a percentage".into());
        }
        if bps > MAX_HOST_FEE_BPS {
            return Err("a host fee must be at most 10%".into());
        }
        Ok(Self {
            network,
            hash,
            token_aware,
            bps,
        })
    }

    pub fn bps(self) -> u16 {
        self.bps
    }

    pub fn network(self) -> MiningNetwork {
        self.network
    }

    /// The host's CashAddr on its network.
    pub fn address(self) -> String {
        if self.token_aware {
            crate::tx::token_p2pkh_hash_to_cashaddr_for_network(&self.hash, self.network)
        } else {
            crate::tx::p2pkh_hash_to_cashaddr_for_network(&self.hash, self.network)
        }
        .expect("a 20-byte key hash always encodes")
    }

    /// The BCH pool fee that pays this host from the coinbase: its rate of
    /// what the donation leaves (`BchPayout::amounts`).
    pub fn coinbase_fee(self) -> super::bch::PoolFee {
        super::bch::PoolFee {
            rate: super::bch::BchDonation::try_from(self.bps).expect("a host fee is at most 10%"),
            mode: super::bch::FeeMode::Coinbase,
        }
    }
}

/// The host fee this process was started with, set once by `install`.
static LAUNCHER: OnceLock<Option<HostRequest>> = OnceLock::new();

/// Sets the launcher's host fee for this process. The first call wins.
pub fn install(request: Option<HostRequest>) {
    let _ = LAUNCHER.set(request);
}

/// The launcher's host fee, if one was given.
pub fn launcher() -> Option<&'static HostRequest> {
    LAUNCHER.get().and_then(Option::as_ref)
}

/// The launcher's host fee on `network`, for a mode that pays one.
pub fn for_session(network: MiningNetwork) -> Result<Option<HostFee>, String> {
    launcher()
        .map(|request| request.for_network(network))
        .transpose()
}

/// The host fee line of an Advanced page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostShown {
    /// This session pays it.
    Used { bps: u16, address: String },
    /// The launcher set one, but this mode does not pay it.
    NotUsed,
}

impl HostShown {
    /// The line for a session paying `applied`; with none, "not used" when
    /// the launcher set one, and no line when it did not.
    pub fn of(applied: Option<HostFee>, launched: bool) -> Option<Self> {
        match applied {
            Some(host) => Some(Self::Used {
                bps: host.bps(),
                address: host.address(),
            }),
            None => launched.then_some(Self::NotUsed),
        }
    }

    /// `of` with this process's launcher.
    pub fn current(applied: Option<HostFee>) -> Option<Self> {
        Self::of(applied, launcher().is_some())
    }
}

// What: a GPU session's host fee value: PHOTON's (its runtime's), and with
// ELECTRIC beside it "PHOTON only"; ELECTRIC alone says "not used".
// Why: ELECTRIC's pot pays only the miner and the donation (`pot_redeem`), so
// it never pays a host.
// Look here if: a split or ELECTRIC session lists a host fee it does not pay.
/// The host fee value of a GPU session's Advanced settings, or `None` when
/// no launcher set one. `photon` is the PHOTON runtime's line, if it runs.
pub fn gpu_session_value(
    photon: Option<HostShown>,
    electric: bool,
    launched: bool,
) -> Option<String> {
    let shown = photon.or_else(|| launched.then_some(HostShown::NotUsed))?;
    Some(match shown {
        HostShown::Used { .. } if electric => {
            format!("{shown} · PHOTON only, not used for ELECTRIC")
        }
        shown => shown.to_string(),
    })
}

impl fmt::Display for HostShown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Used { bps, address } => write!(f, "{} · {address}", percent_label(*bps)),
            Self::NotUsed => f.write_str("not used in this mode"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHIPNET_HOST: &str = "bchtest:qrzq5f9ltv70u4su7d40agd4nlnp8qlgqcma6x2tvp";

    fn resolve(
        flags: (Option<&str>, Option<&str>),
        env: (Option<&str>, Option<&str>),
    ) -> Result<Option<HostRequest>, String> {
        HostRequest::resolve(flags.0, flags.1, env.0, env.1)
    }

    #[test]
    fn a_host_fee_takes_both_values_and_at_most_ten_percent() {
        let request = |fee| resolve((Some(CHIPNET_HOST), Some(fee)), (None, None));
        // 10.00% is accepted, 10.01% refused.
        assert_eq!(request("10").unwrap().unwrap().bps, 1_000);
        assert_eq!(request("10.00").unwrap().unwrap().bps, 1_000);
        assert_eq!(
            request("10.01").unwrap_err(),
            "a host fee must be at most 10%"
        );
        assert_eq!(request("0.01").unwrap().unwrap().bps, 1);
        assert_eq!(request("2.5").unwrap().unwrap().bps, 250);
        for bad in ["-1", "2.555", "ten", "NaN", "inf"] {
            assert!(request(bad).is_err(), "{bad}");
        }
        // 0 with an address, or an address alone, is an error.
        assert_eq!(request("0").unwrap_err(), "a host fee needs a percentage");
        assert_eq!(
            resolve((Some(CHIPNET_HOST), None), (None, None)).unwrap_err(),
            "a host fee needs a percentage"
        );
        // A rate alone is an error; nothing (or 0 alone) is no host fee.
        assert_eq!(
            resolve((None, Some("2")), (None, None)).unwrap_err(),
            "a host fee needs an address"
        );
        assert_eq!(resolve((None, None), (None, None)).unwrap(), None);
        assert_eq!(resolve((None, Some("0")), (Some(" "), None)).unwrap(), None);
    }

    #[test]
    fn a_flag_wins_over_the_environment() {
        let other = "bchtest:qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmc9d6md0";
        let env = (Some(other), Some("1"));
        assert_eq!(
            resolve((Some(CHIPNET_HOST), Some("2")), env).unwrap(),
            Some(HostRequest {
                address: CHIPNET_HOST.into(),
                bps: 200
            })
        );
        // Each value separately: the flag's address with the environment's
        // fee, and the environment's address with the flag's fee.
        assert_eq!(
            resolve((Some(CHIPNET_HOST), None), env).unwrap().unwrap(),
            HostRequest {
                address: CHIPNET_HOST.into(),
                bps: 100
            }
        );
        assert_eq!(
            resolve((None, Some("3")), env).unwrap().unwrap(),
            HostRequest {
                address: other.into(),
                bps: 300
            }
        );
        assert_eq!(resolve((None, None), env).unwrap().unwrap().bps, 100);
        // A flag's fee over the environment's is still checked.
        assert!(resolve((None, Some("11")), env).is_err());
    }

    #[test]
    fn a_host_address_must_be_on_the_sessions_network() {
        let request = HostRequest {
            address: CHIPNET_HOST.into(),
            bps: 250,
        };
        let host = request.for_network(MiningNetwork::Chipnet).unwrap();
        assert_eq!(host.address(), CHIPNET_HOST);
        assert_eq!(host.bps(), 250);
        assert!(request
            .for_network(MiningNetwork::Mainnet)
            .unwrap_err()
            .starts_with("host address: "));
        // Without its prefix it takes the session's.
        let bare = HostRequest {
            address: CHIPNET_HOST.trim_start_matches("bchtest:").into(),
            bps: 250,
        };
        assert_eq!(
            bare.for_network(MiningNetwork::Chipnet).unwrap().address(),
            CHIPNET_HOST
        );
        assert!(HostRequest {
            address: "not an address".into(),
            bps: 250
        }
        .for_network(MiningNetwork::Chipnet)
        .is_err());
    }

    #[test]
    fn the_advanced_line_names_the_rate_and_address_or_says_unused() {
        let host = HostRequest {
            address: CHIPNET_HOST.into(),
            bps: 250,
        }
        .for_network(MiningNetwork::Chipnet)
        .unwrap();
        assert_eq!(
            HostShown::of(Some(host), true).unwrap().to_string(),
            format!("2.5% · {CHIPNET_HOST}")
        );
        assert_eq!(
            HostShown::of(None, true).unwrap().to_string(),
            "not used in this mode"
        );
        assert_eq!(HostShown::of(None, false), None);
        // A GPU session: PHOTON's, PHOTON only beside ELECTRIC, ELECTRIC
        // alone unused.
        let used = HostShown::of(Some(host), true);
        assert_eq!(
            gpu_session_value(used.clone(), false, true).unwrap(),
            format!("2.5% · {CHIPNET_HOST}")
        );
        assert_eq!(
            gpu_session_value(used, true, true).unwrap(),
            format!("2.5% · {CHIPNET_HOST} · PHOTON only, not used for ELECTRIC")
        );
        assert_eq!(
            gpu_session_value(None, true, true).unwrap(),
            "not used in this mode"
        );
        assert_eq!(gpu_session_value(None, true, false), None);
    }
}
