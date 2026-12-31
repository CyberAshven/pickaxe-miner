//! How long a coinbase a Stratum V1 device can read, as BCH P2Pool is told.
//!
//! A pool that pays its miners in the coinbase sends a longer one with every
//! miner it pays. A device that cannot read it takes no new job, says nothing
//! and mines on for nothing. P2Pool keeps a miner's jobs within the length its
//! login names, `max-coinbase=<bytes>`.

/// The login option P2Pool reads.
const OPTION: &str = "max-coinbase=";
/// The shortest limit P2Pool takes.
const SHORTEST: u32 = 500;
/// The longest identity an SV2 channel opens with (STR0_255).
const MAX_IDENTITY: usize = 255;

/// Why a login that names an unusable length is refused.
pub(super) const OPTION_ERROR: &str =
    "max-coinbase= takes one number of bytes, 500 or more, such as ,max-coinbase=6144";

// The length each device can read
// What: the longest coinbase, in bytes, by the name the device gave in
// mining.subscribe, else by the model it reported on its own interface, else
// 750. The name counts first: it is this connection's, while the model can be
// from an earlier one on the same address.
// Why: the Avalon Nano 3 was measured (6,144 bytes are mined, 6,145 are not)
// and calls itself cgminer, as old stock firmware does, so only its model
// tells it apart. The other lengths are what OCEAN's gateway sends each name
// (datum_gateway, `datum_stratum_fingerprint_by_UA`), not measured here; 750
// is its length for a name it does not know. Too short a length costs little
// (more miners are paid through P2Pool's payout tree), too long a one costs
// that device all its work.
// Look here if: a device behind the SV1 port shows a hashrate but finds no
// shares once P2Pool pays many miners.
/// The longest coinbase a device can read, from its `name` in
/// mining.subscribe and the `model` it reported, if any.
pub(super) fn of_device(name: &str, model: Option<&str>) -> u32 {
    if name.starts_with("NiceHash/") {
        500
    } else if name.starts_with("Antminer S21/") || name.contains("bosminer-plus-tuner") {
        2_250
    } else if name.starts_with("whatsminer/v1") || name.starts_with("bitaxe") {
        6_500
    } else if name.starts_with("PowerPlay-BM/") || name.starts_with("xminer-1.") {
        16_000
    } else if model.is_some_and(|model| model.contains("AvalonNano3")) {
        6_144
    } else {
        750
    }
}

/// The length a login's options name, if any; the same one twice is fine, as
/// at P2Pool.
pub(super) fn named(login: &str) -> Result<Option<u32>, String> {
    let mut found = None;
    let options = login.split_once(',').map_or("", |(_, options)| options);
    for given in options
        .split(',')
        .filter_map(|option| option.trim().strip_prefix(OPTION))
    {
        let bytes = Some(given)
            .filter(|given| given.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|given| given.parse::<u32>().ok())
            .filter(|bytes| *bytes >= SHORTEST)
            .ok_or(OPTION_ERROR)?;
        if found.is_some_and(|other| other != bytes) {
            return Err(OPTION_ERROR.into());
        }
        found = Some(bytes);
    }
    Ok(found)
}

/// `identity` naming `bytes` and no other length; `None` when it would no
/// longer fit a channel request.
pub(super) fn naming(identity: &str, bytes: u32) -> Option<String> {
    let (account, options) = identity.split_once(',').unwrap_or((identity, ""));
    let mut named = account.to_owned();
    for option in options
        .split(',')
        .filter(|option| !option.is_empty() && !option.trim().starts_with(OPTION))
    {
        named.push(',');
        named.push_str(option);
    }
    named.push_str(&format!(",{OPTION}{bytes}"));
    (named.len() <= MAX_IDENTITY).then_some(named)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_name_gets_the_length_its_device_reads() {
        assert_eq!(of_device("NiceHash/1.0.0", None), 500);
        assert_eq!(
            of_device("Antminer S21/Wed Oct 16 14:59:31 CST 2025", None),
            2_250
        );
        assert_eq!(
            of_device("bosminer-plus-tuner 0.2.0-36c56a9363", None),
            2_250
        );
        assert_eq!(of_device("whatsminer/v1.1", None), 6_500);
        assert_eq!(of_device("bitaxe/BM1370/v2.6.0", None), 6_500);
        assert_eq!(of_device("PowerPlay-BM/1.7.7", None), 16_000);
        assert_eq!(of_device("xminer-1.2.6", None), 16_000);
    }

    // The S21 Pro is not known to read as much as the S21, so the name has to
    // end there; a name counts where the device puts it, at the start.
    #[test]
    fn a_name_that_is_not_known_gets_the_shortest_stock_length() {
        assert_eq!(of_device("", None), 750);
        assert_eq!(of_device("cgminer/4.11.1", None), 750);
        assert_eq!(of_device("bmminer/2.0.0", None), 750);
        assert_eq!(of_device("Antminer S21 Pro/1", None), 750);
        assert_eq!(of_device("my whatsminer/v1", None), 750);
    }

    #[test]
    fn an_avalon_nano_3_is_known_by_its_model_only() {
        let named = "cgminer/4.11.1";
        assert_eq!(of_device(named, Some("Avalonminer AvalonNano3")), 6_144);
        assert_eq!(of_device(named, Some("Avalonminer AvalonNano3s")), 6_144);
        assert_eq!(of_device(named, Some("Avalonminer Avalon1246")), 750);
        assert_eq!(of_device(named, Some("Antminer S19")), 750);
    }

    // The router can give a Nano 3's old address to another device.
    #[test]
    fn a_known_name_counts_before_the_model_of_an_earlier_connection() {
        let earlier = Some("Avalonminer AvalonNano3");
        assert_eq!(of_device("NiceHash/1.0.0", earlier), 500);
        assert_eq!(of_device("Antminer S21/1", earlier), 2_250);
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
            named("rig,max-coinbase=750 donation=5"),
            Err(OPTION_ERROR.into())
        );
        assert_eq!(
            named("rig,max-coinbase=4294967296"),
            Err(OPTION_ERROR.into())
        );
        assert_eq!(
            named("rig,max-coinbase=750,max-coinbase=751"),
            Err(OPTION_ERROR.into())
        );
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
    }

    #[test]
    fn an_identity_that_would_not_fit_a_channel_request_names_none() {
        let option = ",max-coinbase=750".len();
        let fits = "a".repeat(MAX_IDENTITY - option);
        assert_eq!(naming(&fits, 750).map(|named| named.len()), Some(255));
        assert_eq!(naming(&format!("{fits}a"), 750), None);
    }
}
