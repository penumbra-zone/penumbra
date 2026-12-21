//! Validator set, its canonical encoding and hash.
//!
//! ## Validator set hash (I3)
//!
//! A validator set is encoded exactly as the epoch header's extraData section that announces it
//! (parlia.go:380-410, snapshot.go:539-580, Bohr+):
//!
//! ```text
//! enc = n (1 byte) || for i in 0..n: address_i (20) || bls_pubkey_i (48) || turnLength (1 byte)
//! validator_set_hash = keccak256(enc)
//! ```
//!
//! i.e. `keccak256(extraData[32 .. 32 + 1 + 68n + 1])` of the epoch header. Requirements,
//! enforced on decode: 1 <= n <= 64 (the vote bitset is a uint64), addresses strictly ascending
//! (prepareValidators sorts them, parlia.go:1020-1030, and bit i of VoteAddressSet is the i-th
//! validator in ascending order, snapshot.go:447-454 + parlia.go:550-560), turnLength >= 1.
//! The hash binds n and turnLength, which fix the switch offset (n/2+1)*turnLength-1
//! (snapshot.go:243-245) and the in-turn proposer (snapshot.go:467-470).

use crate::bls::KeyCache;
use crate::error::Error;
use crate::{keccak256, Address, Hash};

#[derive(Clone, Debug)]
pub struct ValidatorSet {
    pub validators: Vec<(Address, [u8; 48])>,
    pub turn_length: u8,
    encoded: Vec<u8>,
    pub(crate) keys: KeyCache,
}

impl PartialEq for ValidatorSet {
    fn eq(&self, o: &Self) -> bool {
        self.encoded == o.encoded
    }
}
impl Eq for ValidatorSet {}

impl ValidatorSet {
    pub fn decode(enc: &[u8]) -> Result<Self, Error> {
        let n = *enc.first().ok_or(Error::ValidatorSet("empty"))? as usize;
        if n == 0 || n > 64 {
            return Err(Error::ValidatorSet("validator count must be 1..=64"));
        }
        if enc.len() != 1 + n * 68 + 1 {
            return Err(Error::ValidatorSet("wrong encoding length"));
        }
        let mut validators = Vec::with_capacity(n);
        for i in 0..n {
            let o = 1 + i * 68;
            let a: Address = enc[o..o + 20].try_into().unwrap();
            let k: [u8; 48] = enc[o + 20..o + 68].try_into().unwrap();
            if let Some((prev, _)) = validators.last() {
                if &a <= prev {
                    return Err(Error::ValidatorSet("addresses not strictly ascending"));
                }
            }
            validators.push((a, k));
        }
        let turn_length = enc[enc.len() - 1];
        if turn_length == 0 {
            return Err(Error::ValidatorSet("turnLength 0"));
        }
        Ok(Self { keys: KeyCache::new(n), validators, turn_length, encoded: enc.to_vec() })
    }

    pub fn encoded(&self) -> &[u8] {
        &self.encoded
    }

    pub fn hash(&self) -> Hash {
        keccak256(&self.encoded)
    }

    pub fn len(&self) -> usize {
        self.validators.len()
    }

    pub fn is_empty(&self) -> bool {
        self.validators.is_empty()
    }

    /// minerHistoryCheckLen (snapshot.go:243-245): the set announced at epoch block E replaces
    /// this (old) set in the snapshot after block E + check_len. Attestations targeting T use
    /// snapshot(T-1), so the new set signs targets T >= E + check_len + 1.
    pub fn check_len(&self) -> u64 {
        (self.len() as u64 / 2 + 1) * self.turn_length as u64 - 1
    }

    /// ceil(2n/3) (parlia.go:563-566)
    pub fn quorum(&self) -> usize {
        (2 * self.len()).div_ceil(3)
    }

    pub fn contains(&self, a: &Address) -> bool {
        self.validators.binary_search_by(|(x, _)| x.cmp(a)).is_ok()
    }

    /// In-turn validator for block `number` given this is snapshot(number-1)'s set
    /// (snapshot.go:467-470: validators[(snap.Number+1)/turnLength % n]).
    pub fn inturn(&self, number: u64) -> &Address {
        let i = (number / self.turn_length as u64) % self.len() as u64;
        &self.validators[i as usize].0
    }
}
