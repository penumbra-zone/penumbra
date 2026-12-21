//! Fork rules table, keyed by (chain id, header time).
//!
//! Source: bnb-chain/bsc `4bd1c73016e31038a0ce9fdadce24d19d7128e25`
//!   - mainnet `BSCChainConfig`  params/config.go:214-266 (fork lines cited per row)
//!   - Chapel  `ChapelChainConfig` params/config.go:269-322
//!   - parlia constants consensus/parlia/parlia.go:56-64 (epoch length, block interval), :89 (kAncestorGenerationDepth)
//!   - epoch length switch snapshot.go:360-372, interval snapshot.go:352-358
//!   - header field presence parlia.go:646-690 (VerifyUnsealedHeader: parentBeaconRoot from Bohr,
//!     requestsHash from Prague, balHash/slotNumber only from Amsterdam; AmsterdamTime = nil on both chains)
//!   - attestation target depth parlia.go:2507-2513 (3 from Fermi, else 1)
//!
//! Fail closed:
//!   - unknown chain id -> reject
//!   - header time before the first *supported* era -> reject (pre-Fermi rows are informational:
//!     no recorded data, and the 200->500->1000 epoch-length transition is not implemented)
//!   - header time >= `RULES_VALID_UNTIL` -> reject. A BNB hard fork scheduled after the pinned
//!     commit would appear only in a later bsc release; the horizon forces a re-review (and a
//!     `FORK_RULES_VERSION` bump, i.e. a Penumbra upgrade) before it. POLICY VALUE, needs human sign-off.

use crate::error::Error;

/// Bumped whenever this table changes. A client state created against another version is rejected.
pub const FORK_RULES_VERSION: u32 = 1;

/// Headers with `time >= RULES_VALID_UNTIL` are rejected (2027-06-01T00:00:00Z). POLICY, UNVERIFIED as a choice.
pub const RULES_VALID_UNTIL: u64 = 1_811_808_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activation {
    Block(u64),
    Time(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForkRow {
    pub name: &'static str,
    pub activation: Activation,
    /// file:line at the pinned bsc commit
    pub source: &'static str,
    pub epoch_length: u64,
    pub block_interval_ms: u64,
    /// RLP item count of a header in this era (15 base fields + optional tail).
    pub header_items: usize,
    pub attestation_depth: u64,
    /// Verified against recorded real headers in /vectors (see `verified_on`).
    pub verified_on: &'static str,
    /// This client accepts headers in this era.
    pub supported: bool,
}

/// Rules in force at a given header time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rules {
    pub chain_id: u64,
    pub era: &'static str,
    pub epoch_length: u64,
    pub block_interval_ms: u64,
    pub header_items: usize,
    pub attestation_depth: u64,
}

#[allow(clippy::too_many_arguments)]
const fn row(
    name: &'static str,
    activation: Activation,
    source: &'static str,
    epoch_length: u64,
    block_interval_ms: u64,
    header_items: usize,
    attestation_depth: u64,
    verified_on: &'static str,
    supported: bool,
) -> ForkRow {
    ForkRow { name, activation, source, epoch_length, block_interval_ms, header_items, attestation_depth, verified_on, supported }
}

use Activation::{Block, Time};

// Pre-Fermi rows: header_items for eras before Prague are UNVERIFIED (read from
// VerifyUnsealedHeader, not observed); they are not used because the eras are unsupported.
// Chapel and mainnet share parlia constants; only activation points differ (N9).
const UNV: &str = "UNVERIFIED (informational, era unsupported)";

/// BSC mainnet (56), params/config.go:214-266.
pub const MAINNET: &[ForkRow] = &[
    row("Luban", Block(29_020_050), "params/config.go:234", 200, 3000, 16, 1, UNV, false),
    row("Plato", Block(30_720_096), "params/config.go:235", 200, 3000, 16, 1, UNV, false),
    row("Hertz", Block(31_302_048), "params/config.go:238", 200, 3000, 16, 1, UNV, false),
    row("Hertzfix", Block(34_140_700), "params/config.go:239", 200, 3000, 16, 1, UNV, false),
    row("Shanghai/Kepler", Time(1_705_996_800), "params/config.go:240-241", 200, 3000, 16, 1, UNV, false),
    row("Feynman/FeynmanFix", Time(1_713_419_340), "params/config.go:242-243", 200, 3000, 16, 1, UNV, false),
    row("Cancun/Haber", Time(1_718_863_500), "params/config.go:244-245", 200, 3000, 19, 1, UNV, false),
    row("HaberFix", Time(1_727_316_120), "params/config.go:246", 200, 3000, 19, 1, UNV, false),
    row("Bohr", Time(1_727_317_200), "params/config.go:247", 200, 3000, 20, 1, UNV, false),
    row("Pascal/Prague", Time(1_742_436_600), "params/config.go:248-249", 200, 3000, 21, 1, UNV, false),
    row("Lorentz", Time(1_745_903_100), "params/config.go:250", 500, 1500, 21, 1, UNV, false),
    row("Maxwell", Time(1_751_250_600), "params/config.go:251", 1000, 750, 21, 1, UNV, false),
    row("Fermi", Time(1_768_357_800), "params/config.go:252", 1000, 450, 21, 3, "UNVERIFIED (no recorded header in this era)", true),
    row("Osaka/Mendel", Time(1_777_343_400), "params/config.go:253-254", 1000, 450, 21, 3, "UNVERIFIED (no recorded header in this era)", true),
    row("Pasteur", Time(1_787_625_000), "params/config.go:255", 1000, 450, 21, 3, "vectors/bsc/mainnet (2026-11-18)", true),
    // Jenner: BEP-718, no header/timing change found in source; not yet active on mainnet. Re-check after 2026-12-08 (N6).
    row("Jenner", Time(1_796_697_000), "params/config.go:256", 1000, 450, 21, 3, "UNVERIFIED on mainnet (activates 2026-12-08); same rules verified on Chapel", true),
];

/// BSC Chapel testnet (97), params/config.go:269-322.
pub const CHAPEL: &[ForkRow] = &[
    row("Luban", Block(29_295_050), "params/config.go:289", 200, 3000, 16, 1, UNV, false),
    row("Plato", Block(29_861_024), "params/config.go:290", 200, 3000, 16, 1, UNV, false),
    row("Hertz", Block(31_103_030), "params/config.go:293", 200, 3000, 16, 1, UNV, false),
    row("Hertzfix", Block(35_682_300), "params/config.go:294", 200, 3000, 16, 1, UNV, false),
    row("Shanghai/Kepler", Time(1_702_972_800), "params/config.go:295-296", 200, 3000, 16, 1, UNV, false),
    row("Feynman", Time(1_710_136_800), "params/config.go:297", 200, 3000, 16, 1, UNV, false),
    row("FeynmanFix", Time(1_711_342_800), "params/config.go:298", 200, 3000, 16, 1, UNV, false),
    row("Cancun", Time(1_713_330_442), "params/config.go:299", 200, 3000, 19, 1, UNV, false),
    row("Haber", Time(1_716_962_820), "params/config.go:300", 200, 3000, 19, 1, UNV, false),
    row("HaberFix", Time(1_719_986_788), "params/config.go:301", 200, 3000, 19, 1, UNV, false),
    row("Bohr", Time(1_724_116_996), "params/config.go:302", 200, 3000, 20, 1, UNV, false),
    row("Pascal/Prague", Time(1_740_452_880), "params/config.go:303-304", 200, 3000, 21, 1, UNV, false),
    row("Lorentz", Time(1_744_097_580), "params/config.go:305", 500, 1500, 21, 1, UNV, false),
    row("Maxwell", Time(1_748_243_100), "params/config.go:306", 1000, 750, 21, 1, UNV, false),
    row("Fermi", Time(1_762_741_500), "params/config.go:307", 1000, 450, 21, 3, "UNVERIFIED (no recorded header in this era)", true),
    row("Osaka/Mendel", Time(1_774_319_400), "params/config.go:308-309", 1000, 450, 21, 3, "UNVERIFIED (no recorded header in this era)", true),
    row("Pasteur", Time(1_784_601_000), "params/config.go:310", 1000, 450, 21, 3, "UNVERIFIED (no recorded header in this era)", true),
    row("Jenner", Time(1_793_241_000), "params/config.go:311", 1000, 450, 21, 3, "vectors/bsc/chapel (2026-11-18)", true),
];

pub fn table(chain_id: u64) -> Result<&'static [ForkRow], Error> {
    match chain_id {
        56 => Ok(MAINNET),
        97 => Ok(CHAPEL),
        other => Err(Error::UnsupportedChainId(other)),
    }
}

/// Rules for a header with `time` (seconds) on `chain_id`. Only time-activated rows are
/// considered (all supported eras are time-activated; block-activated rows predate them).
pub fn rules_at(chain_id: u64, time: u64) -> Result<Rules, Error> {
    rules_at_with(table(chain_id)?, chain_id, time, RULES_VALID_UNTIL)
}

pub fn rules_at_with(t: &[ForkRow], chain_id: u64, time: u64, valid_until: u64) -> Result<Rules, Error> {
    if time >= valid_until {
        return Err(Error::ForkRules("header time beyond the fork table horizon"));
    }
    let r = t
        .iter()
        .rfind(|r| matches!(r.activation, Time(a) if a <= time))
        .ok_or(Error::ForkRules("header time before any known era"))?;
    if !r.supported {
        return Err(Error::ForkRules("header era not supported by this client"));
    }
    Ok(Rules {
        chain_id,
        era: r.name,
        epoch_length: r.epoch_length,
        block_interval_ms: r.block_interval_ms,
        header_items: r.header_items,
        attestation_depth: r.attestation_depth,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_ordered_and_supported_eras_share_epoch_length() {
        for t in [MAINNET, CHAPEL] {
            let times: Vec<u64> = t.iter().filter_map(|r| match r.activation { Time(x) => Some(x), _ => None }).collect();
            assert!(times.windows(2).all(|w| w[0] < w[1]), "time rows strictly ascending");
            // verifier assumes one epoch length across an update; all supported rows must agree
            let sup: Vec<_> = t.iter().filter(|r| r.supported).collect();
            assert!(sup.iter().all(|r| r.epoch_length == 1000 && r.header_items == 21));
            // once supported, every later row is supported (no holes)
            let first = t.iter().position(|r| r.supported).unwrap();
            assert!(t[first..].iter().all(|r| r.supported));
            assert!(times.last().unwrap() < &RULES_VALID_UNTIL);
        }
    }

    #[test]
    fn lookup_fail_closed() {
        // Chapel Jenner (live 2026-10-29)
        assert_eq!(rules_at(97, 1_795_000_000).unwrap().era, "Jenner");
        // mainnet before Jenner -> Pasteur; after -> Jenner
        assert_eq!(rules_at(56, 1_796_696_999).unwrap().era, "Pasteur");
        assert_eq!(rules_at(56, 1_796_697_000).unwrap().era, "Jenner");
        // pre-Fermi -> unsupported
        assert!(rules_at(56, 1_768_357_799).is_err());
        // beyond horizon -> reject
        assert!(rules_at(56, RULES_VALID_UNTIL).is_err());
        assert!(rules_at(97, u64::MAX).is_err());
        // unknown chain
        assert_eq!(rules_at(1, 1_795_000_000), Err(Error::UnsupportedChainId(1)));
        // custom horizon: last row start is not itself beyond the horizon
        assert!(rules_at_with(MAINNET, 56, 1_796_697_000, 1_796_697_001).is_ok());
        assert!(rules_at_with(MAINNET, 56, 1_796_697_001, 1_796_697_001).is_err());
    }
}
