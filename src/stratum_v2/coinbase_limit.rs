//! How long a coinbase a Stratum V1 device can read, as BCH P2Pool is told.
//!
//! A pool that pays its miners in the coinbase sends a longer one with every
//! miner it pays. A device that cannot read it takes no new job, says nothing
//! and mines on for nothing. P2Pool keeps a miner's jobs within the length its
//! login names, `max-coinbase=<bytes>`.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// The login option P2Pool reads.
const OPTION: &str = "max-coinbase";
/// What P2Pool takes as the end of a login option (its `OPTION_SEPARATORS`).
pub(super) const SEPARATORS: [char; 4] = [',', ' ', '\t', ';'];
/// The shortest limit P2Pool takes: every device reads it.
pub(super) const SHORTEST: u32 = 500;
/// The longest identity an SV2 channel opens with (STR0_255).
const MAX_IDENTITY: usize = 255;

/// Why a login that names an unusable length is refused.
pub(super) const OPTION_ERROR: &str =
    "max-coinbase= takes one number of bytes, 500 or more, such as ,max-coinbase=6144";

// The length each device can read
// What: the longest coinbase, in bytes, by the name the device gave in
// mining.subscribe; 750 for a name that is not known.
// Why: the lengths are what OCEAN's gateway sends each name (datum_gateway,
// `datum_stratum_fingerprint_by_UA`), not measured here; about 750 is what it
// sends a name it does not know. Too short a length costs little (more miners
// are paid through P2Pool's payout tree), too long a one costs that device all
// its work. So an Avalon Nano 3, which reads 6,144 (measured: 6,145 are not
// mined), gets 750: it calls itself cgminer, as old stock firmware does. The
// model it reports on its own interface is no help, because all Pickaxe has
// for that is the address, which can be another device's by then.
// Look here if: a device behind the SV1 port shows a hashrate but finds no
// shares once P2Pool pays many miners.
/// The longest coinbase a device can read, from its `name` in
/// mining.subscribe.
pub(super) fn of_device(name: &str) -> u32 {
    if name.starts_with("NiceHash/") {
        500
    } else if name.starts_with("Antminer S21/") || name.contains("bosminer-plus-tuner") {
        2_250
    } else if name.starts_with("whatsminer/v1") || name.starts_with("bitaxe") {
        6_500
    } else if name.starts_with("PowerPlay-BM/") || name.starts_with("xminer-1.") {
        16_000
    } else {
        750
    }
}

/// The value of the login option `token`, if that is the length.
fn value(token: &str) -> Option<&str> {
    token
        .split_once('=')
        .filter(|(key, _)| key.eq_ignore_ascii_case(OPTION))
        .map(|(_, value)| value)
}

/// Whether a login names a share address, as only one for P2Pool does.
pub(super) fn names_share(login: &str) -> bool {
    login
        .split(SEPARATORS)
        .skip(1)
        .filter_map(|token| token.split_once('='))
        .any(|(key, _)| key.eq_ignore_ascii_case("p2p"))
}

/// The length a login's options name, if any, read as P2Pool reads it; the
/// same one twice is fine.
pub(super) fn named(login: &str) -> Result<Option<u32>, String> {
    let mut found = None;
    for given in login.split(SEPARATORS).skip(1).filter_map(value) {
        let bytes = Some(given)
            .filter(|given| given.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|given| given.parse::<u64>().ok())
            .map(|bytes| u32::try_from(bytes).unwrap_or(u32::MAX))
            .filter(|bytes| *bytes >= SHORTEST)
            .ok_or(OPTION_ERROR)?;
        if found.is_some_and(|other| other != bytes) {
            return Err(OPTION_ERROR.into());
        }
        found = Some(bytes);
    }
    Ok(found)
}

/// `identity` naming `bytes` and no other length, its other options as they
/// were; `None` when it would no longer fit a channel request.
pub(super) fn naming(identity: &str, bytes: u32) -> Option<String> {
    let mut parts = identity.split_inclusive(SEPARATORS);
    let mut named = parts.next().unwrap_or_default().to_owned();
    named.extend(parts.filter(|part| value(part).is_none()));
    let named = format!("{},{OPTION}={bytes}", named.trim_end_matches(SEPARATORS));
    (named.len() <= MAX_IDENTITY).then_some(named)
}

// One length for the jobs of Job Declaration
// What: the lengths of the Stratum V1 devices that mine this server's own
// jobs at P2Pool. Each job token names the shortest of them, for the miner's
// own session and the donation's, and a token that names none or a longer one
// is not used any more.
// Why: such a job is one for all devices, unlike a channel at the pool, and a
// device that cannot read it mines on for nothing. The others lose nothing:
// more miners are paid through P2Pool's payout tree instead.
// Look here if: a device behind Job Declaration at P2Pool finds no shares, or
// the coinbase stays short after the last older device is gone.
/// The lengths the connected devices can read.
#[derive(Clone, Debug, Default)]
pub struct Devices(Arc<Mutex<BTreeMap<u32, usize>>>);

impl Devices {
    /// A device that reads `bytes` is there until the answer is dropped.
    pub(crate) fn connect(&self, bytes: u32) -> Device {
        *self.lengths().entry(bytes).or_default() += 1;
        Device {
            devices: self.clone(),
            bytes,
        }
    }

    /// What every connected device can read; `None` without any.
    pub(crate) fn shortest(&self) -> Option<u32> {
        self.lengths().keys().next().copied()
    }

    /// Whether every connected device can read a job asked for with `named`.
    pub(crate) fn read(&self, named: Option<u32>) -> bool {
        self.shortest()
            .is_none_or(|shortest| named.is_some_and(|named| named <= shortest))
    }

    fn lengths(&self) -> MutexGuard<'_, BTreeMap<u32, usize>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One connected device.
#[derive(Debug)]
pub(crate) struct Device {
    devices: Devices,
    pub(super) bytes: u32,
}

impl Drop for Device {
    fn drop(&mut self) {
        let mut lengths = self.devices.lengths();
        if let Some(count) = lengths.get_mut(&self.bytes) {
            *count -= 1;
            if *count == 0 {
                lengths.remove(&self.bytes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shortest_length_is_that_of_the_devices_that_are_there() {
        let devices = Devices::default();
        assert_eq!(devices.shortest(), None);
        assert!(devices.read(None) && devices.read(Some(6_500)));
        let whatsminer = devices.connect(6_500);
        let [one, other] = [750, 750].map(|bytes| devices.clone().connect(bytes));
        assert_eq!(devices.shortest(), Some(750));
        assert!(devices.read(Some(749)) && devices.read(Some(750)));
        assert!(!devices.read(Some(751)) && !devices.read(None));
        drop(one);
        assert_eq!(devices.shortest(), Some(750));
        drop(other);
        assert_eq!(devices.shortest(), Some(6_500));
        drop(whatsminer);
        assert_eq!(devices.shortest(), None);
    }

    #[test]
    fn each_name_gets_the_length_its_device_reads() {
        assert_eq!(of_device("NiceHash/1.0.0"), 500);
        assert_eq!(
            of_device("Antminer S21/Wed Oct 16 14:59:31 CST 2025"),
            2_250
        );
        assert_eq!(of_device("bosminer-plus-tuner 0.2.0-36c56a9363"), 2_250);
        assert_eq!(of_device("whatsminer/v1.1"), 6_500);
        assert_eq!(of_device("bitaxe/BM1370/v2.6.0"), 6_500);
        assert_eq!(of_device("PowerPlay-BM/1.7.7"), 16_000);
        assert_eq!(of_device("xminer-1.2.6"), 16_000);
    }

    // The S21 Pro is not known to read as much as the S21, so the name has to
    // end there; a name counts where the device puts it, at the start.
    #[test]
    fn a_name_that_is_not_known_gets_the_shortest_stock_length() {
        assert_eq!(of_device(""), 750);
        assert_eq!(of_device("cgminer/4.11.1"), 750);
        assert_eq!(of_device("bmminer/2.0.0"), 750);
        assert_eq!(of_device("Antminer S21 Pro/1"), 750);
        assert_eq!(of_device("my whatsminer/v1"), 750);
    }

    #[test]
    fn a_login_names_a_length_only_among_its_options() {
        assert_eq!(named("bchtest:qq.rig"), Ok(None));
        assert_eq!(named("bchtest:qq.max-coinbase=600"), Ok(None));
        assert_eq!(named("bchtest:qq.rig,p2p=bchtest:qs"), Ok(None));
        assert_eq!(named("bchtest:qq,max-coinbase=6144"), Ok(Some(6_144)));
        assert_eq!(named("rig1, max-coinbase=750,donation=1"), Ok(Some(750)));
        assert_eq!(
            named("rig1,max-coinbase=750,max-coinbase=750"),
            Ok(Some(750))
        );
    }

    #[test]
    fn a_length_p2pool_would_refuse_is_an_error() {
        assert_eq!(named("rig,max-coinbase=500"), Ok(Some(500)));
        assert_eq!(named("rig,max-coinbase=499"), Err(OPTION_ERROR.into()));
        assert_eq!(named("rig,max-coinbase="), Err(OPTION_ERROR.into()));
        assert_eq!(named("rig,max-coinbase=6k"), Err(OPTION_ERROR.into()));
        assert_eq!(named("rig,max-coinbase=+750"), Err(OPTION_ERROR.into()));
        assert_eq!(
            named("rig,max-coinbase=750,max-coinbase=751"),
            Err(OPTION_ERROR.into())
        );
    }

    #[test]
    fn a_login_for_p2pool_names_a_share_address_among_its_options() {
        assert!(names_share("bchtest:qq.rig,p2p=bchtest:qs"));
        assert!(names_share("bchtest:qq donation=1;P2P=bchtest:qs"));
        assert!(!names_share("bchtest:qq.p2p=1"));
        assert!(!names_share("bchtest:qq,donation=1"));
        assert!(!names_share("bchtest:qq,p2p"));
    }

    // P2Pool's `parse_miner_coinbase_limit` reads all of these.
    #[test]
    fn a_length_is_read_as_p2pool_reads_it() {
        for login in [
            "rig,max-coinbase=750;donation=5",
            "rig,max-coinbase=750 donation=5",
            "rig,donation=5\tmax-coinbase=750",
            "rig max-coinbase=750",
            "rig;Max-Coinbase=750",
        ] {
            assert_eq!(named(login), Ok(Some(750)), "{login}");
        }
        assert_eq!(named("rig,max-coinbase=4294967295"), Ok(Some(u32::MAX)));
        assert_eq!(named("rig,max-coinbase=4294967296"), Ok(Some(u32::MAX)));
        assert_eq!(named("rig,pickaxe-max-coinbase=1"), Ok(None));
    }

    #[test]
    fn an_identity_names_one_length_and_keeps_its_other_options() {
        assert_eq!(
            naming("bchtest:qq.rig", 750).as_deref(),
            Some("bchtest:qq.rig,max-coinbase=750")
        );
        assert_eq!(
            naming(
                "bchtest:qq,max-coinbase=6144,p2p=bchtest:qs,donation=1",
                750
            )
            .as_deref(),
            Some("bchtest:qq,p2p=bchtest:qs,donation=1,max-coinbase=750")
        );
        assert_eq!(
            naming("bchtest:qq.a rig;MAX-coinbase=6144;donation=1", 750).as_deref(),
            Some("bchtest:qq.a rig;donation=1,max-coinbase=750")
        );
    }

    #[test]
    fn an_identity_that_would_not_fit_a_channel_request_names_none() {
        let option = ",max-coinbase=750".len();
        let fits = "a".repeat(MAX_IDENTITY - option);
        assert_eq!(naming(&fits, 750).map(|named| named.len()), Some(255));
        assert_eq!(naming(&format!("{fits}a"), 750), None);
    }
}
