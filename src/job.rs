use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use std::ops::Range;

pub const NONCE_OFFSET: usize = 39;
pub const MAX_BLOB: usize = 1024;
const ZECNERO_BLOB_SIZE: usize = 140;
const BITCOIN_HEADER_SIZE: usize = 80;
const COMMITMENT_HEADER_SIZE: usize = 112;
const ZECNERO_NONCE_OFFSET: usize = 108;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Algorithm {
    #[default]
    Monero,
    Zecnero2,
    RandomX2,
    Opacra,
    Grox,
    Pbc,
    PoolPay,
    Scash,
    Connect,
    Kadikama,
    TrueNorth,
}

impl Algorithm {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "rx/0" | "rx" => Ok(Self::Monero),
            "rx/zecnero2" => Ok(Self::Zecnero2),
            "rx/2" => Ok(Self::RandomX2),
            "rx/opca" => Ok(Self::Opacra),
            "rx/grox" => Ok(Self::Grox),
            "rx/pbc" => Ok(Self::Pbc),
            "rx/pp" => Ok(Self::PoolPay),
            "rx/scash" => Ok(Self::Scash),
            "rx/2b" => Ok(Self::Connect),
            "rx/kad" => Ok(Self::Kadikama),
            "rx/north" => Ok(Self::TrueNorth),
            _ => bail!("unsupported algorithm {value}"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Monero => "rx/0",
            Self::Zecnero2 => "rx/zecnero2",
            Self::RandomX2 => "rx/2",
            Self::Opacra => "rx/opca",
            Self::Grox => "rx/grox",
            Self::Pbc => "rx/pbc",
            Self::PoolPay => "rx/pp",
            Self::Scash => "rx/scash",
            Self::Connect => "rx/2b",
            Self::Kadikama => "rx/kad",
            Self::TrueNorth => "rx/north",
        }
    }

    pub(crate) fn bitcoin_stratum(self) -> bool {
        matches!(self, Self::Connect | Self::Scash | Self::TrueNorth)
    }

    pub fn salt(self) -> &'static [u8] {
        match self {
            Self::Monero | Self::RandomX2 | Self::Connect | Self::Kadikama => b"RandomX\x03",
            Self::Zecnero2 => b"ZecneroRX\x01",
            Self::Opacra => b"RandomOPCA\x01",
            Self::Grox => b"GroxRandomX\x01",
            Self::Pbc => b"RandomPBC\x01",
            Self::PoolPay => b"RandomX-PoolPay\x01",
            Self::Scash => b"RandomX-Scash\x01",
            Self::TrueNorth => b"TrueNorth/RandomNorth/v1",
        }
    }

    pub fn is_v2(self) -> bool {
        !matches!(
            self,
            Self::Monero | Self::Opacra | Self::PoolPay | Self::Scash
        )
    }

    pub(crate) fn uses_commitment(self) -> bool {
        matches!(
            self,
            Self::Zecnero2 | Self::RandomX2 | Self::PoolPay | Self::Scash
        )
    }

    fn header_size(self) -> Option<usize> {
        match self {
            Self::Monero | Self::RandomX2 | Self::Opacra | Self::Grox | Self::Pbc => None,
            Self::Zecnero2 => Some(ZECNERO_BLOB_SIZE),
            Self::PoolPay | Self::Scash => Some(COMMITMENT_HEADER_SIZE),
            Self::Connect | Self::Kadikama | Self::TrueNorth => Some(BITCOIN_HEADER_SIZE),
        }
    }

    pub fn nonce_range(self) -> Range<usize> {
        let offset = match self {
            Self::Monero | Self::RandomX2 | Self::Opacra | Self::Grox | Self::Pbc => NONCE_OFFSET,
            Self::Zecnero2 => ZECNERO_NONCE_OFFSET,
            Self::PoolPay | Self::Scash | Self::Connect | Self::Kadikama | Self::TrueNorth => 76,
        };
        offset..offset + 4
    }

    pub(crate) fn valid_blob_len(self, len: usize) -> bool {
        self.header_size().map_or_else(
            || (NONCE_OFFSET + 4..=MAX_BLOB).contains(&len),
            |size| len == size,
        )
    }
}

#[derive(Clone, Debug)]
pub struct Job {
    pub algorithm: Algorithm,
    pub id: String,
    pub blob: Vec<u8>,
    pub seed: [u8; 32],
    pub target: u64,
    pub(crate) full_target: Option<[u8; 32]>,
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
        let mut blob = hex::decode(wire.blob).context("invalid job blob")?;
        ensure!(
            algorithm.valid_blob_len(blob.len()),
            "invalid {} blob length",
            algorithm.name()
        );
        if matches!(algorithm, Algorithm::PoolPay | Algorithm::Scash) {
            blob[BITCOIN_HEADER_SIZE..].fill(0);
        }
        let seed = decode_seed(&wire.seed_hash)?;
        let target = parse_target(&wire.target)?;
        Ok(Self {
            algorithm,
            id: wire.job_id,
            blob,
            seed,
            target,
            full_target: None,
            height: wire.height,
            dev,
            session,
            nicehash: false,
        })
    }

    pub(crate) fn is_benchmark(&self) -> bool {
        self.target == 0 && self.full_target.is_none()
    }

    pub(crate) fn accepts(&self, hash: &[u8; 32]) -> bool {
        let high = u64::from_le_bytes(hash[24..].try_into().unwrap());
        high < self.target
            || (high == self.target
                && self.full_target.is_some_and(|target| {
                    hash[..24]
                        .iter()
                        .rev()
                        .cmp(target[..24].iter().rev())
                        .is_le()
                }))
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
        let mut blob = vec![0x42; algorithm.header_size().unwrap_or(76)];
        blob[0] = if algorithm.header_size().is_some() {
            0x04
        } else {
            0x0c
        };
        if matches!(algorithm, Algorithm::PoolPay | Algorithm::Scash) {
            blob[BITCOIN_HEADER_SIZE..].fill(0);
        }
        blob[algorithm.nonce_range()].fill(0);
        Self {
            algorithm,
            id: "benchmark".into(),
            blob,
            seed,
            target: 0,
            full_target: None,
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

    #[test]
    #[ignore = "chain reference vectors; initializes several RandomX caches"]
    fn randomx_variant_reference_vectors() {
        use std::sync::{atomic::AtomicBool, Arc};

        #[cfg(all(feature = "randomx-cpp", not(feature = "randomx-rust")))]
        use randomx_cpp as backend;
        #[cfg(feature = "randomx-rust")]
        use randomx_rust as backend;

        let vector =
            |algorithm: Algorithm, seed: &[u8], blob: &[u8], raw: &str, proof: Option<&str>| {
                let tuning = backend::Tuning {
                    mode: backend::MemoryMode::Light,
                    ..Default::default()
                };
                let dataset = backend::Dataset::build_with_salt(
                    seed,
                    algorithm.salt(),
                    1,
                    &AtomicBool::new(false),
                    false,
                    tuning,
                    |_| Ok(()),
                )
                .unwrap();
                let hash = backend::Vm::new(Arc::new(dataset))
                    .unwrap()
                    .hash(blob, algorithm.is_v2())
                    .unwrap();
                assert_eq!(hex::encode(hash), raw, "{}", algorithm.name());
                assert_eq!(algorithm.uses_commitment(), proof.is_some());
                if let Some(proof) = proof {
                    assert_eq!(
                        hex::encode(backend::commitment(blob, &hash)),
                        proof,
                        "{}",
                        algorithm.name()
                    );
                }
            };
        let reverse_hex = |value: &str| {
            let mut bytes = hex::decode(value).unwrap();
            bytes.reverse();
            bytes
        };

        // Opacra and RandomX upstream known-answer tests.
        vector(
            Algorithm::Opacra,
            b"test key 000",
            b"This is a test",
            "460b9dbac09aa34bd64b275599f95195d2cd2eaf3dd6eb0b1e2631d9d3e7cafc",
            None,
        );
        vector(
            Algorithm::RandomX2,
            b"test key 000",
            b"This is a test",
            "22ec6b861b3eb23686b2efbad69513c967ecfce80983df66c9c5b4fbfb4cdb6f",
            Some("133be717399046b03ae82ce8ddd9d1ee4d3ea7fca03a50dec09b6848cbb98e18"),
        );

        // Zero-key and zero-blob hashes from each chain's bundled RandomX library.
        vector(
            Algorithm::Grox,
            &[0; 32],
            &[0; 76],
            "0fad68c09f9189f7458f49dfa35a986ad5084774d0e9031ff860c605db9147d1",
            None,
        );
        vector(
            Algorithm::Pbc,
            &[0; 32],
            &[0; 76],
            "810da262278c41bdc9e213a5f6b3589066c98cfe9dca67926b1bcb0e67d71ee8",
            None,
        );

        // IronMiner's randomx_smoke_test.cpp.
        vector(
            Algorithm::TrueNorth,
            &[0; 32],
            &[0; 80],
            "0e021857f70c234c061f0b6409c653a41ad2a6780ad5b13f952621dd62a257f0",
            None,
        );

        // ConnectCoin's mainnet-genesis.md. Kadikama uses the same VM and raw proof.
        let conn_header = hex::decode(concat!(
            "010000000000000000000000000000000000000000000000000000000000000000000000",
            "8c2cdc3e56edbd33cf4f75eed6f3f867b9d708c8782a971041d06e1a4a60f12f",
            "a38dbe6a0033331e44490300"
        ))
        .unwrap();
        let conn_seed =
            reverse_hex("d91b262aecaac2c4868b2cbe1563538f107c33fbee8c5d373bdaa8e551567fe5");
        let conn_hash = hex::encode(reverse_hex(
            "000016a94be04d8a4d9657f6d79466bfeb26798b02adaf4e50da26c123407def",
        ));
        for algorithm in [Algorithm::Connect, Algorithm::Kadikama] {
            vector(algorithm, &conn_seed, &conn_header, &conn_hash, None);
        }

        // PoolPayCoin genesis and SCASH mainnet height 1, with the header's hash field zeroed.
        let ppc_header = hex::decode(concat!(
            "010000000000000000000000000000000000000000000000000000000000000000000000",
            "65a2f98ce10694102cfae766f06d1588f01622e0584865926eb321a608e7c725c",
            "0cce96affff0f1e79f717000000000000000000000000000000000000000000000000000000000000000000"
        )).unwrap();
        let ppc_hash =
            reverse_hex("6f1a5b8dc0fa4eeb91b5d5f421c2665ca82cd3bed0f5468c28c1a61b2c0aa0a5");
        vector(
            Algorithm::PoolPay,
            &hex::decode("55a8ed0b62bcdf4b25b23be9d51859c144a556e811a04ecf019e32969ccf98a7")
                .unwrap(),
            &ppc_header,
            &hex::encode(ppc_hash),
            Some("c3f0485d05453bf2fa6f589e90f40736fbc27f1c74907bd1684045b3e3000000"),
        );
        let scash_header = hex::decode(concat!(
            "000000202de89e02d4a9bc3c8c15e741f0195d009bf045096adadb22602168a59",
            "715bfe32c3e87ff89e2960b9aea85ea987eade5a81c2877ac0a4b76bff82258b4",
            "08c3daf601d865ffff0f1eaa1e01c00000000000000000000000000000000000000000000000000000000000000000"
        )).unwrap();
        vector(
            Algorithm::Scash,
            &hex::decode("3b2051a667788744977a19a7d89d7f1baa7946c88980f39f4d7adf56b6d862d6")
                .unwrap(),
            &scash_header,
            &hex::encode(reverse_hex(
                "00267400c29ce0434f137f40d56c72af9018d2649ff7065f96018dfdc39dd3c2",
            )),
            Some(&hex::encode(reverse_hex(
                "0000008cff41b23a995fb5f962244906bdaf4f2d641c829363a5ade1788987e2",
            ))),
        );
    }
}
