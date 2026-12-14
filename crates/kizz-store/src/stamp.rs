// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Stamps: `UUIDv7` values (RFC 9562) that say when a value was written.
//!
//! A [`Stamp`] is 16 bytes: 48 bits of Unix milliseconds, the version (7), 12 bits,
//! the variant (`10`), and 62 bits. The 74 bits after the milliseconds are a counter
//! (the counter method of RFC 9562, section 6.2): a new millisecond seeds it with 73
//! random bits, so its top bit starts clear and leaves room to count, and every
//! further stamp in the same millisecond, or after the clock went back, adds one to
//! it. Stamps therefore order by their bytes, which is the order by time and then
//! counter.
//!
//! [`Stamp::now`] takes stamps from one generator for the whole process, so they are
//! strictly increasing across all threads. When the counter runs out within one
//! millisecond, the generator moves its milliseconds one ahead of the clock, as
//! RFC 9562 allows.
//!
//! The random bits come from the `getrandom` system call. Where it fails, the
//! generator falls back to a BLAKE3 hash of the process ID, the wall clock in
//! nanoseconds, and a process-wide count of fallbacks: the stamps stay strictly
//! increasing within the process, and only their randomness between processes is
//! weaker.

use std::{
    fmt,
    str::FromStr,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use minicbor::{Decode, Decoder, Encode, Encoder, bytes::ByteArray, decode, encode};

/// The largest number of milliseconds that a stamp holds (48 bits).
pub const MAX_MILLIS: u64 = (1 << 48) - 1;

/// The largest counter that a stamp holds (74 bits).
pub const MAX_COUNTER: u128 = (1 << 74) - 1;

/// The bits of the counter that the version and variant split: the low 62 bits go
/// after the variant.
const LOW_COUNTER_MASK: u128 = (1 << 62) - 1;

/// The mask of a fresh counter: 73 random bits, the top bit clear.
const SEED_MASK: u128 = (1 << 73) - 1;

/// The version and variant bits of a `UUIDv7`, in place.
const VERSION_VARIANT: u128 = (0x7 << 76) | (0x2 << 62);

/// The mask of the version and variant bits.
const VERSION_VARIANT_MASK: u128 = (0xF << 76) | (0x3 << 62);

/// A `UUIDv7` that says when a value was written; stamps order by their bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Stamp([u8; 16]);

impl Stamp {
    /// Takes the next stamp of the process's generator, from the wall clock.
    ///
    /// # Errors
    ///
    /// [`StampError::Exhausted`] when no larger stamp exists (the year 10889), and
    /// [`StampError::Lock`] when another thread keeps the generator locked for too long.
    pub fn now() -> Result<Self, StampError> {
        /// The generator of the whole process.
        static GENERATOR: Mutex<StampGenerator> = Mutex::new(StampGenerator::new());
        let mut generator = kizz_threads::lock(&GENERATOR, "the stamp generator")?;
        generator.stamp_at(clock_millis())
    }

    /// Makes a stamp from its milliseconds and its 74-bit counter, or `None` when
    /// either is too large.
    #[must_use]
    pub fn from_parts(
        millis: u64,
        counter: u128,
    ) -> Option<Self> {
        if millis > MAX_MILLIS || counter > MAX_COUNTER {
            return None;
        }
        let high =
            u128::from(millis).wrapping_shl(80) | (counter.wrapping_shr(62).wrapping_shl(64));
        let low = counter & LOW_COUNTER_MASK;
        Some(Self((high | low | VERSION_VARIANT).to_be_bytes()))
    }

    /// The smallest stamp of the Unix millisecond `millis`, its counter 0; milliseconds
    /// past [`MAX_MILLIS`] are taken as [`MAX_MILLIS`].
    #[must_use]
    pub fn from_millis(millis: u64) -> Self {
        let high = u128::from(millis.min(MAX_MILLIS)).wrapping_shl(80);
        Self((high | VERSION_VARIANT).to_be_bytes())
    }

    /// Takes a stamp from its 16 bytes, or `None` when they lack the version and
    /// variant of a `UUIDv7`.
    #[must_use]
    pub fn from_bytes(bytes: [u8; 16]) -> Option<Self> {
        (u128::from_be_bytes(bytes) & VERSION_VARIANT_MASK == VERSION_VARIANT)
            .then_some(Self(bytes))
    }

    /// The 16 bytes of the stamp.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// The Unix milliseconds of the stamp; at most [`MAX_MILLIS`].
    #[must_use]
    pub fn millis(&self) -> u64 {
        let value = u128::from_be_bytes(self.0).wrapping_shr(80);
        u64::try_from(value).unwrap_or(MAX_MILLIS)
    }

    /// The 74-bit counter of the stamp.
    #[must_use]
    pub fn counter(&self) -> u128 {
        let value = u128::from_be_bytes(self.0);
        let high = value.wrapping_shr(64) & 0xFFF;
        high.wrapping_shl(62) | (value & LOW_COUNTER_MASK)
    }
}

impl fmt::Display for Stamp {
    /// The text form of a UUID: lowercase hexadecimal in groups of 8, 4, 4, 4 and 12.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// A text that is not a `UUIDv7` in the text form of a UUID.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a UUIDv7 in the text form of a UUID: {0:?}")]
pub struct ParseStampError(pub String);

impl FromStr for Stamp {
    type Err = ParseStampError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let error = || ParseStampError(text.to_owned());
        let groups: Vec<&str> = text.split('-').collect();
        let lengths: Vec<usize> = text.split('-').map(str::len).collect();
        if lengths != [8, 4, 4, 4, 12] {
            return Err(error());
        }
        let digits: String = groups.concat();
        if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(error());
        }
        let value = u128::from_str_radix(&digits, 16).map_err(|_| error())?;
        Self::from_bytes(value.to_be_bytes()).ok_or_else(error)
    }
}

impl<C> Encode<C> for Stamp {
    fn encode<W: encode::Write>(
        &self,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.bytes(&self.0)?.ok()
    }
}

impl<'b, C> Decode<'b, C> for Stamp {
    fn decode(
        d: &mut Decoder<'b>,
        ctx: &mut C,
    ) -> Result<Self, decode::Error> {
        let bytes: [u8; 16] = ByteArray::<16>::decode(d, ctx)?.into();
        Self::from_bytes(bytes).ok_or_else(|| decode::Error::message("not a UUIDv7"))
    }
}

/// Why no stamp could be taken.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StampError {
    /// The last stamp has the largest milliseconds and counter, so no larger one exists.
    #[error("no stamp is larger than the last one")]
    Exhausted,
    /// The process's generator stayed locked by another thread.
    #[error(transparent)]
    Lock(#[from] kizz_threads::LockError),
}

/// A generator of strictly increasing stamps, for a clock that the caller reads.
///
/// [`Stamp::now`] keeps one for the process; tests make their own to give it any clock.
#[derive(Debug, Clone, Default)]
pub struct StampGenerator {
    /// The milliseconds and counter of the last stamp, if any.
    last: Option<(u64, u128)>,
}

impl StampGenerator {
    /// A generator that has taken no stamp yet.
    #[must_use]
    pub const fn new() -> Self {
        Self { last: None }
    }

    /// Takes the next stamp at the clock's `now` in Unix milliseconds: larger than the
    /// last stamp, even when the clock stood still or went back.
    ///
    /// # Errors
    ///
    /// [`StampError::Exhausted`] when no larger stamp exists.
    pub fn stamp_at(
        &mut self,
        now: u64,
    ) -> Result<Stamp, StampError> {
        let now = now.min(MAX_MILLIS);
        let (millis, counter) = match self.last {
            Some((last_millis, last_counter)) if now <= last_millis => {
                if let Some(next) = last_counter
                    .checked_add(1)
                    .filter(|next| *next <= MAX_COUNTER)
                {
                    (last_millis, next)
                } else {
                    let millis = last_millis
                        .checked_add(1)
                        .filter(|next| *next <= MAX_MILLIS)
                        .ok_or(StampError::Exhausted)?;
                    (millis, random_seed())
                }
            },
            _ => (now, random_seed()),
        };
        let stamp = Stamp::from_parts(millis, counter).ok_or(StampError::Exhausted)?;
        self.last = Some((millis, counter));
        Ok(stamp)
    }
}

/// The wall clock in Unix milliseconds: 0 before 1970, saturated past the `u64` range.
fn clock_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// A fresh counter: 73 random bits, the top bit of the 74 clear.
fn random_seed() -> u128 {
    u128::from_be_bytes(random_bytes()) & SEED_MASK
}

/// 16 random bytes from `getrandom`, or the fallback of the module comment when it fails.
fn random_bytes() -> [u8; 16] {
    let mut bytes = [0_u8; 16];
    if fill_random(&mut bytes) {
        bytes
    } else {
        fallback_bytes()
    }
}

/// Fills `buffer` from the `getrandom` system call; `false` when it fails.
fn fill_random(buffer: &mut [u8]) -> bool {
    let mut filled = 0_usize;
    while let Some(rest) = buffer.get_mut(filled..) {
        if rest.is_empty() {
            return true;
        }
        // SAFETY: the pointer and length describe `rest`, which outlives the call.
        let count = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
        match usize::try_from(count) {
            Ok(0) => return false,
            Ok(count) => {
                match filled.checked_add(count) {
                    Some(next) => filled = next,
                    None => return false,
                }
            },
            Err(_) => {
                if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    return false;
                }
            },
        }
    }
    false
}

/// 16 bytes of a BLAKE3 hash of the process ID, the wall clock in nanoseconds and a
/// process-wide count of fallbacks, for when `getrandom` fails.
fn fallback_bytes() -> [u8; 16] {
    /// How many fallbacks the process took, so two in one nanosecond still differ.
    static FALLBACKS: AtomicU64 = AtomicU64::new(0);
    let count = FALLBACKS.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let mut hasher = blake3::Hasher::new();
    hasher.update(&std::process::id().to_le_bytes());
    hasher.update(&nanos.to_le_bytes());
    hasher.update(&count.to_le_bytes());
    let hash = hasher.finalize();
    let mut bytes = [0_u8; 16];
    for (byte, hashed) in bytes.iter_mut().zip(hash.as_bytes()) {
        *byte = *hashed;
    }
    bytes
}

/// Unit tests for stamps and their generator.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: the tests assert, unwrap and index"
)]
mod tests {
    use std::{collections::HashSet, thread};

    use super::*;

    #[test]
    fn threads_take_distinct_increasing_stamps() {
        const THREADS: usize = 8;
        const PER_THREAD: usize = 12_500;
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                thread::spawn(|| {
                    (0..PER_THREAD)
                        .map(|_| Stamp::now().unwrap())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut all = HashSet::new();
        for handle in handles {
            let stamps = handle.join().unwrap();
            assert!(stamps.windows(2).all(|pair| pair[0] < pair[1]));
            all.extend(stamps);
        }
        assert_eq!(all.len(), THREADS * PER_THREAD);
    }

    #[test]
    fn a_clock_going_back_still_gives_larger_stamps() {
        let mut generator = StampGenerator::new();
        let first = generator.stamp_at(1_000_000).unwrap();
        let back = generator.stamp_at(999_000).unwrap();
        let still = generator.stamp_at(999_000).unwrap();
        assert!(first < back && back < still);
        assert_eq!(back.millis(), 1_000_000);
        assert_eq!(back.counter(), first.counter() + 1);
        let forward = generator.stamp_at(1_000_001).unwrap();
        assert!(still < forward);
        assert_eq!(forward.millis(), 1_000_001);
    }

    #[test]
    fn a_full_counter_moves_the_milliseconds_ahead() {
        let mut generator = StampGenerator {
            last: Some((5, MAX_COUNTER)),
        };
        let next = generator.stamp_at(5).unwrap();
        assert_eq!(next.millis(), 6);
        assert!(next > Stamp::from_parts(5, MAX_COUNTER).unwrap());
        let mut generator = StampGenerator {
            last: Some((MAX_MILLIS, MAX_COUNTER)),
        };
        assert_eq!(generator.stamp_at(0), Err(StampError::Exhausted));
    }

    #[test]
    fn a_fresh_counter_leaves_room() {
        let mut generator = StampGenerator::new();
        let stamp = generator.stamp_at(42).unwrap();
        assert!(stamp.counter() <= SEED_MASK);
    }

    #[test]
    fn version_variant_and_byte_order() {
        let stamp = Stamp::from_parts(0x0123_4567_89AB, MAX_COUNTER).unwrap();
        let bytes = stamp.as_bytes();
        assert_eq!(bytes[6] >> 4, 7);
        assert_eq!(bytes[8] >> 6, 0b10);
        assert_eq!(&bytes[..6], &[0x01, 0x23, 0x45, 0x67, 0x89, 0xAB]);
        assert_eq!(stamp.millis(), 0x0123_4567_89AB);
        assert_eq!(stamp.counter(), MAX_COUNTER);
        let now = Stamp::now().unwrap();
        assert_eq!(now.as_bytes()[6] >> 4, 7);
        assert_eq!(now.as_bytes()[8] >> 6, 0b10);

        let parts = [
            (1, 0),
            (1, 1),
            (1, 1 << 62),
            (1, MAX_COUNTER),
            (2, 0),
            (2, 5),
        ];
        for pair in parts.windows(2) {
            let earlier = Stamp::from_parts(pair[0].0, pair[0].1).unwrap();
            let later = Stamp::from_parts(pair[1].0, pair[1].1).unwrap();
            assert!(earlier < later);
            assert!(earlier.as_bytes() < later.as_bytes());
        }
        assert!(Stamp::from_parts(MAX_MILLIS + 1, 0).is_none());
        assert!(Stamp::from_parts(0, MAX_COUNTER + 1).is_none());
        assert!(Stamp::from_bytes([0; 16]).is_none());
    }

    #[test]
    fn cbor_round_trip() {
        let stamp = Stamp::from_parts(1_765_000_000_000, 0x1_2345_6789).unwrap();
        let bytes = minicbor::to_vec(stamp).unwrap();
        assert_eq!(bytes[0], 0x50);
        assert_eq!(&bytes[1..], stamp.as_bytes());
        assert_eq!(minicbor::decode::<Stamp>(&bytes).unwrap(), stamp);
        assert!(minicbor::decode::<Stamp>(&minicbor::to_vec([0_u8; 16]).unwrap()).is_err());
        let short = minicbor::to_vec(minicbor::bytes::ByteArray::from([0_u8; 4])).unwrap();
        assert!(minicbor::decode::<Stamp>(&short).is_err());
    }

    #[test]
    fn text_form() {
        let stamp = Stamp::from_parts(0x0123_4567_89AB, 0).unwrap();
        let text = stamp.to_string();
        assert_eq!(text, "01234567-89ab-7000-8000-000000000000");
        assert_eq!(text.parse::<Stamp>().unwrap(), stamp);
        let now = Stamp::now().unwrap();
        assert_eq!(now.to_string().parse::<Stamp>().unwrap(), now);
        for bad in [
            "",
            "01234567-89ab-4000-8000-000000000000",
            "01234567-89ab-7000-c000-000000000000",
            "0123456789ab70008000000000000000",
            "01234567-89ab-7000-8000-00000000000g",
            "+1234567-89ab-7000-8000-000000000000",
        ] {
            assert!(bad.parse::<Stamp>().is_err(), "{bad}");
        }
    }

    #[test]
    fn fallback_bytes_differ() {
        assert_ne!(fallback_bytes(), fallback_bytes());
    }
}
