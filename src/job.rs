use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use std::ops::Range;

pub const NONCE_OFFSET: usize = 39;
pub const MAX_BLOB: usize = 1024;
pub(crate) const ZECNERO_BLOB_SIZE: usize = 140;
const ZECNERO_NONCE_OFFSET: usize = 108;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Algorithm {
    #[default]
    Monero,
    Zecnero2,
}

impl Algorithm {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "rx/0" | "rx" => Ok(Self::Monero),
            "rx/zecnero2" => Ok(Self::Zecnero2),
            _ => bail!("unsupported algorithm {value}"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Monero => "rx/0",
            Self::Zecnero2 => "rx/zecnero2",
        }
    }

    pub fn salt(self) -> &'static [u8] {
        match self {
            Self::Monero => b"RandomX\x03",
            Self::Zecnero2 => b"ZecneroRX\x01",
        }
    }

    pub fn is_v2(self) -> bool {
        self == Self::Zecnero2
    }

    pub fn nonce_range(self) -> Range<usize> {
        let offset = match self {
            Self::Monero => NONCE_OFFSET,
            Self::Zecnero2 => ZECNERO_NONCE_OFFSET,
        };
        offset..offset + 4
    }

    pub(crate) fn valid_blob_len(self, len: usize) -> bool {
        match self {
            Self::Monero => (NONCE_OFFSET + 4..=MAX_BLOB).contains(&len),
            Self::Zecnero2 => len == ZECNERO_BLOB_SIZE,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Job {
    pub algorithm: Algorithm,
    pub id: String,
    pub blob: Vec<u8>,
    pub seed: [u8; 32],
    pub target: u64,
    pub height: u64,
    pub dev: bool,
    pub session: u64,
    pub nicehash: bool,
}

#[derive(Deserialize)]
struct WireJob {
    job_id: String,
    blob: String,
    seed_hash: String,
    target: String,
    #[serde(default)]
    height: u64,
    algo: Option<String>,
}

impl Job {
    // Difficulty/height updates do not create new nonce work. Changes to the
    // algorithm, session, seed, stream, job ID or blob start fresh work.
    pub(crate) fn same_work(&self, other: &Self) -> bool {
        self.nicehash == other.nicehash
            && self.algorithm == other.algorithm
            && self.session == other.session
            && self.dev == other.dev
            && self.seed == other.seed
            && self.id == other.id
            && self.blob == other.blob
    }

    pub fn parse(value: serde_json::Value, dev: bool, session: u64) -> Result<Self> {
        Self::parse_with_algorithm(value, dev, session, None)
    }

    pub(crate) fn parse_with_algorithm(
        value: serde_json::Value,
        dev: bool,
        session: u64,
        expected: Option<Algorithm>,
    ) -> Result<Self> {
        let wire: WireJob = serde_json::from_value(value).context("invalid job fields")?;
        let algorithm = wire
            .algo
            .as_deref()
            .map(Algorithm::parse)
            .transpose()?
            .or(expected)
            .unwrap_or_default();
        if let Some(expected) = expected {
            ensure!(
                algorithm == expected,
                "pool sent {}, expected {}",
                algorithm.name(),
                expected.name()
            );
        }
        ensure!(!wire.job_id.is_empty(), "empty job id");
        let blob = hex::decode(wire.blob).context("invalid job blob")?;
        ensure!(
            algorithm.valid_blob_len(blob.len()),
            "invalid {} blob length",
            algorithm.name()
        );
        let seed = decode_seed(&wire.seed_hash)?;
        let target = parse_target(&wire.target)?;
        Ok(Self {
            algorithm,
            id: wire.job_id,
            blob,
            seed,
            target,
            height: wire.height,
            dev,
            session,
            nicehash: false,
        })
    }

    pub fn nonce_base(&self) -> u32 {
        u32::from_le_bytes(self.blob[self.algorithm.nonce_range()].try_into().unwrap())
    }

    pub fn nonce_limit(&self) -> u64 {
        if self.nicehash {
            1 << 24
        } else {
            1 << 32
        }
    }

    pub fn nonce_at(&self, cursor: u64) -> u32 {
        let base = self.nonce_base();
        if self.nicehash {
            (base & 0xff00_0000) | (base.wrapping_add(cursor as u32) & 0x00ff_ffff)
        } else {
            base.wrapping_add(cursor as u32)
        }
    }

    pub fn benchmark(seed: [u8; 32]) -> Self {
        Self::benchmark_with_algorithm(seed, Algorithm::default())
    }

    pub fn benchmark_with_algorithm(seed: [u8; 32], algorithm: Algorithm) -> Self {
        let mut blob = match algorithm {
            Algorithm::Monero => vec![0x42; 76],
            Algorithm::Zecnero2 => vec![0x42; ZECNERO_BLOB_SIZE],
        };
        blob[0] = match algorithm {
            Algorithm::Monero => 0x0c,
            Algorithm::Zecnero2 => 0x04,
        };
        blob[algorithm.nonce_range()].fill(0);
        Self {
            algorithm,
            id: "benchmark".into(),
            blob,
            seed,
            target: 0,
            height: 0,
            dev: false,
            session: 0,
            nicehash: false,
        }
    }
}

pub fn decode_seed(value: &str) -> Result<[u8; 32]> {
    hex::decode(value)
        .context("seed must be 64 hex characters")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("seed must be 64 hex characters"))
}

pub fn parse_target(value: &str) -> Result<u64> {
    let bytes = hex::decode(value).context("invalid target hex")?;
    let target = match bytes.len() {
        4 => {
            let value = u32::from_le_bytes(bytes.try_into().unwrap()) as u64;
            ensure!(value != 0, "zero target");
            u64::MAX / (u32::MAX as u64 / value)
        }
        8 => u64::from_le_bytes(bytes.try_into().unwrap()),
        _ => bail!("target must contain 4 or 8 bytes"),
    };
    ensure!(target != 0, "zero target");
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nicehash_nonce_wrap_preserves_prefix_and_work_identity() {
        let mut job = Job::benchmark([0; 32]);
        job.nicehash = true;
        job.blob[NONCE_OFFSET..NONCE_OFFSET + 4].copy_from_slice(&0xabfffffe_u32.to_le_bytes());
        assert_eq!(job.nonce_limit(), 1 << 24);
        assert_eq!(job.nonce_at(0), 0xabfffffe);
        assert_eq!(job.nonce_at(1), 0xabffffff);
        assert_eq!(job.nonce_at(2), 0xab000000);
        assert_eq!(job.nonce_at((1 << 24) - 1), 0xabfffffd);
        let mut ordinary = job.clone();
        ordinary.nicehash = false;
        assert!(!ordinary.same_work(&job));
        assert_eq!(ordinary.nonce_at(2), 0xac000000);
    }

    #[test]
    fn targets_are_little_endian_and_normalized() {
        assert_eq!(parse_target("ffffffff").unwrap(), u64::MAX);
        assert_eq!(parse_target("01000000").unwrap(), 0x100000001);
        assert_eq!(parse_target("0100000000000000").unwrap(), 1);
        for bad in ["", "00", "00000000", "0000000000000000", "gggggggg"] {
            assert!(parse_target(bad).is_err());
        }
    }
    #[test]
    fn invalid_jobs_cannot_reach_the_hash_loop() {
        let mut value = serde_json::json!({"job_id":"a", "blob":"42".repeat(76),
            "seed_hash":"00".repeat(32), "target":"ffffffff"});
        assert!(Job::parse(value.clone(), false, 1).is_ok());
        value["blob"] = "42".repeat(1025).into();
        assert!(Job::parse(value.clone(), false, 1).is_err());
        value["blob"] = "42".repeat(76).into();
        value["seed_hash"] = "00".into();
        assert!(Job::parse(value, false, 1).is_err());
    }

    #[test]
    fn zecnero_jobs_require_a_full_header_prefix() {
        let mut value = serde_json::json!({"job_id":"a", "blob":"42".repeat(140),
            "seed_hash":"00".repeat(32), "target":"ffffffffffffffff", "algo":"rx/zecnero2"});
        assert_eq!(
            Job::parse(value.clone(), false, 1).unwrap().algorithm,
            Algorithm::Zecnero2
        );
        assert!(
            Job::parse_with_algorithm(value.clone(), false, 1, Some(Algorithm::Monero)).is_err()
        );
        value["blob"] = "42".repeat(139).into();
        assert!(Job::parse(value.clone(), false, 1).is_err());
        value["blob"] = "42".repeat(141).into();
        assert!(Job::parse(value, false, 1).is_err());
    }
}
