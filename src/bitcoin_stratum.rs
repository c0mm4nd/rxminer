use crate::job::{decode_seed, Algorithm, Job};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;

const MAX_RECENT_JOBS: usize = 32;
const WEEK: u32 = 7 * 24 * 60 * 60;

struct Submission {
    local_id: String,
    pool_id: String,
    extranonce: Vec<u8>,
    time: u32,
}

pub(crate) struct Session {
    algorithm: Algorithm,
    session: u64,
    authorized: bool,
    extranonce: Option<(Vec<u8>, usize)>,
    difficulty: f64,
    seed: Option<[u8; 32]>,
    work: Option<Value>,
    work_pending: bool,
    next_job: u64,
    submissions: VecDeque<Submission>,
}

impl Session {
    pub(crate) fn new(algorithm: Algorithm, session: u64) -> Self {
        Self {
            algorithm,
            session,
            authorized: false,
            extranonce: None,
            difficulty: 1.0,
            seed: None,
            work: None,
            work_pending: false,
            next_job: 0,
            submissions: VecDeque::new(),
        }
    }

    pub(crate) fn subscribed(&mut self, result: &Value) -> Result<()> {
        self.set_extranonce(&result[1], &result[2])
    }

    pub(crate) fn authorize(&mut self) {
        self.authorized = true;
    }

    fn set_extranonce(&mut self, prefix: &Value, size: &Value) -> Result<()> {
        let prefix = hex::decode(string(prefix)?)?;
        let size = size
            .as_u64()
            .filter(|size| *size <= 32)
            .context("invalid extranonce size")?;
        ensure!(prefix.len() <= 32, "invalid extranonce prefix");
        let extranonce = (prefix, size as usize);
        if self.extranonce.as_ref() != Some(&extranonce) {
            self.extranonce = Some(extranonce);
            self.submissions.clear();
            self.work_pending = self.work.is_some();
        }
        Ok(())
    }

    pub(crate) fn notify(&mut self, method: &str, params: &Value) -> Result<()> {
        match method {
            "mining.set_difficulty" => {
                self.difficulty = params[0]
                    .as_f64()
                    .filter(|diff| diff.is_finite() && *diff > 0.0)
                    .context("invalid Stratum difficulty")?;
            }
            "mining.set_extranonce" => self.set_extranonce(&params[0], &params[1])?,
            "mining.set_randomx_seed" => {
                // IronPool sends the block hash in display order.
                let mut seed = decode_seed(string(&params[0])?)?;
                seed.reverse();
                self.seed = Some(seed);
            }
            "mining.notify" => {
                if params[8].as_bool().context("missing clean-jobs flag")? {
                    self.submissions.clear();
                }
                self.work = Some(params.clone());
                self.work_pending = true;
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn take_job(&mut self) -> Result<Option<Job>> {
        let (Some(work), Some((prefix, extranonce_size))) = (&self.work, &self.extranonce) else {
            return Ok(None);
        };
        if !self.authorized || !self.work_pending {
            return Ok(None);
        }

        let pool_id = string(&work[0])?;
        let time = u32::from_str_radix(string(&work[7])?, 16)?;
        let seed = if self.algorithm == Algorithm::Scash {
            sha256d(format!("Scash/RandomX/Epoch/{}", time / WEEK).as_bytes())
        } else if let Some(seed) = work[9].as_str() {
            // AriaPool appends the raw RandomX key to each template.
            decode_seed(seed)?
        } else if let Some(seed) = self.seed {
            seed
        } else {
            return Ok(None);
        };

        let mut extranonce = vec![0u8; *extranonce_size];
        // Advance the extranonce for repeated notifications with the same pool ID.
        if let Some(previous) = self
            .submissions
            .iter()
            .rev()
            .find(|job| job.pool_id == pool_id)
        {
            extranonce.copy_from_slice(&previous.extranonce);
            for byte in &mut extranonce {
                *byte = byte.wrapping_add(1);
                if *byte != 0 {
                    break;
                }
            }
        }

        let mut coinbase = hex::decode(string(&work[2])?)?;
        coinbase.extend_from_slice(prefix);
        coinbase.extend_from_slice(&extranonce);
        coinbase.extend(hex::decode(string(&work[3])?)?);
        let mut merkle = sha256d(&coinbase);
        for branch in work[4].as_array().context("invalid merkle branches")? {
            let mut pair = [0; 64];
            pair[..32].copy_from_slice(&merkle);
            pair[32..].copy_from_slice(&decode_seed(string(branch)?)?);
            merkle = sha256d(&pair);
        }

        let mut prevhash = decode_seed(string(&work[1])?)?;
        for word in prevhash.as_chunks_mut::<4>().0 {
            word.reverse();
        }
        let mut blob = Vec::with_capacity(112);
        blob.extend_from_slice(&word(&work[5])?);
        blob.extend_from_slice(&prevhash);
        blob.extend_from_slice(&merkle);
        blob.extend_from_slice(&word(&work[7])?);
        blob.extend_from_slice(&word(&work[6])?);
        blob.resize(
            if self.algorithm == Algorithm::Scash {
                112
            } else {
                80
            },
            0,
        );

        let id = self.next_job.to_string();
        let full_target = share_target(self.algorithm, self.difficulty);
        let job = Job {
            algorithm: self.algorithm,
            id: id.clone(),
            blob,
            seed,
            target: u64::from_le_bytes(full_target[24..].try_into().unwrap()),
            full_target: Some(full_target),
            height: 0,
            dev: false,
            session: self.session,
            nicehash: false,
        };
        self.next_job += 1;
        self.work_pending = false;
        if self.submissions.len() == MAX_RECENT_JOBS {
            self.submissions.pop_front();
        }
        self.submissions.push_back(Submission {
            local_id: id,
            pool_id: pool_id.into(),
            extranonce,
            time,
        });
        Ok(Some(job))
    }

    pub(crate) fn submit(&self, id: u64, user: &str, job_id: &str, nonce: u32) -> Option<Value> {
        let work = self
            .submissions
            .iter()
            .find(|work| work.local_id == job_id)?;
        Some(
            json!({"id":id,"method":"mining.submit","params":[user,work.pool_id,
            hex::encode(&work.extranonce),format!("{:08x}", work.time),format!("{nonce:08x}")]}),
        )
    }
}

fn string(value: &Value) -> Result<&str> {
    value.as_str().context("invalid Stratum string")
}

fn word(value: &Value) -> Result<[u8; 4]> {
    let mut bytes = [0; 4];
    hex::decode_to_slice(string(value)?, &mut bytes)?;
    bytes.reverse();
    Ok(bytes)
}

fn sha256d(input: &[u8]) -> [u8; 32] {
    Sha256::digest(Sha256::digest(input)).into()
}

fn share_target(algorithm: Algorithm, difficulty: f64) -> [u8; 32] {
    // SCASH's cpuminer uses its 65536-adjusted Bitcoin difficulty.
    // IronMiner defines difficulty one at 2^224 (all lower limbs set).
    if algorithm == Algorithm::TrueNorth {
        let mut target = [0xff; 32];
        let high = (2f64.powi(96) / difficulty) as u128;
        target[16..].copy_from_slice(&high.to_le_bytes());
        return target;
    }
    let mut diff = if algorithm == Algorithm::Scash {
        difficulty / 65536.0
    } else {
        difficulty
    };
    let mut limb = 6;
    while limb > 0 && diff > 1.0 {
        diff /= 4294967296.0;
        limb -= 1;
    }
    let mut target = [0; 32];
    let mantissa = (4294901760.0 / diff) as u64;
    target[limb * 4..limb * 4 + 8].copy_from_slice(&mantissa.to_le_bytes());
    target
}
