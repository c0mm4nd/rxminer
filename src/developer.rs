//! Built-in developer payout addresses and pool routing.
use crate::{
    config::{Options, PoolOptions, TlsOptions},
    job::Algorithm,
    miner::DEV_ADDRESS,
    proxy::{PoolAddress, Proxy},
};
use anyhow::{ensure, Context, Result};

// Official endpoints checked 2026-11-07:
// https://github.com/HashVault/vltrig#default-pool
// https://pool.kryptex.com/en/xmr
const HASHVAULT_PIN: &str = "420c7850e09b7c0bdcf748a7da9eb3647daf8515718f36d9ccfdd6b9ff834b14";
const ENDPOINTS: [(&str, &str); 3] = [
    ("stratum+ssl://pool.hashvault.pro:443", HASHVAULT_PIN),
    ("stratum+ssl://pool.hashvault.sh:443", HASHVAULT_PIN),
    ("stratum+ssl://xmr-hk.kryptex.network:8029", ""),
];
const ZECNERO_MAINNET_ADDRESS: &str = "nu1aq40vx5mft6at357z6xd5ldw8t9vkqfcy55x54s7tm9fhjx20nlprhs8hrx85qqcfr7q6zge4geanjtmm47a58cfl3yruuspyccqxmnc";
const ZECNERO_TESTNET_ADDRESS: &str = "nutest1y3n2j4wkut8hxh0gmjqcl3da7dxu5ftwsr5duj5pyl3mppkgp0gg9ywmq74fvgtavddqypqgw2y7j4plesp8dv447mkvqa60kvmgmyuw";
const ZECNERO_TESTNET_TRANSPARENT_ADDRESS: &str = "nmJHrMb8gGJYR9JKSNGbC7DYmjaTnkfUHVu";

pub(crate) fn pools(options: &Options) -> Result<Vec<PoolOptions>> {
    let user = options.pool.as_ref().context("missing user pool")?;
    if cfg!(feature = "test-dev-fee") {
        // The existing local regression build must never contact public pools.
        // This branch is compiled out of ordinary/release builds.
        ensure!(
            user.address.host == "localhost"
                || user
                    .address
                    .host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback()),
            "test-dev-fee requires a loopback pool"
        );
    }
    if user.algorithm == Algorithm::Zecnero2 {
        // The active pool stays on the miner's chain and has a compatible seed.
        let mut pool = user.clone();
        pool.user = zecnero_payout(&user.user).into();
        pool.pass = "x".into();
        pool.rig_id = "rxminer-dev".into();
        pool.retries = 1;
        pool.retry_pause = 1;
        return Ok(vec![pool]);
    }
    if cfg!(feature = "test-dev-fee") {
        let mut pool = user.clone();
        pool.user = DEV_ADDRESS.into();
        pool.rig_id.push_str("-dev");
        return Ok(vec![pool]);
    }
    fixed_pools(options)
}

fn zecnero_payout(login: &str) -> &'static str {
    let wallet = login.split('.').next().unwrap_or_default();
    let prefix = |prefix: &str| {
        wallet
            .get(..prefix.len())
            .is_some_and(|value| value.eq_ignore_ascii_case(prefix))
    };
    if prefix("nutest1") || prefix("ntestsapling1") {
        ZECNERO_TESTNET_ADDRESS
    } else if wallet.len() == 35 && (wallet.starts_with("nm") || wallet.starts_with("n2")) {
        ZECNERO_TESTNET_TRANSPARENT_ADDRESS
    } else {
        ZECNERO_MAINNET_ADDRESS
    }
}

fn fixed_pools(options: &Options) -> Result<Vec<PoolOptions>> {
    let user = options.pool.as_ref().context("missing user pool")?;
    ENDPOINTS
        .iter()
        .map(|(url, pin)| {
            let address = PoolAddress::parse(url)?;
            // Only the global transport proxy applies; per-pool authentication and
            // trust settings belong to the user pool, not to developer endpoints.
            let proxy = if let Some(proxy) = options
                .source_cli
                .proxy
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                Some(Proxy::parse(&if proxy.contains("://") {
                    proxy.into()
                } else {
                    format!("socks5h://{proxy}")
                })?)
            } else if options.source_cli.no_proxy {
                None
            } else {
                Proxy::from_environment(&address)?
            };
            Ok(PoolOptions {
                algorithm: Algorithm::Monero,
                profile: None,
                address,
                user: DEV_ADDRESS.into(),
                pass: "rxminer-dev".into(),
                rig_id: "rxminer-dev".into(),
                tls: TlsOptions {
                    verify: pin.is_empty(),
                    ca: String::new(),
                    fingerprint: (*pin).into(),
                },
                proxy,
                nicehash: false,
                keepalive: 60,
                keepalive_auto: false,
                retries: 1,
                retry_pause: 1,
                user_agent: user.user_agent.clone(),
                dns: user.dns,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Cli;
    use clap::Parser;

    #[test]
    fn zecnero_fee_uses_the_current_pool_and_matching_payout_address() {
        for (login, payout) in [
            ("nu1mainnet.worker", ZECNERO_MAINNET_ADDRESS),
            ("pool-account", ZECNERO_MAINNET_ADDRESS),
            ("nutest1testnet.worker", ZECNERO_TESTNET_ADDRESS),
            (
                "nmC73WvtQTnZrZZRp7yVAVutVprDNEGVPpy.worker",
                ZECNERO_TESTNET_TRANSPARENT_ADDRESS,
            ),
        ] {
            let options = Options::from_cli(
                Cli::try_parse_from([
                    "rxminer",
                    "-o",
                    "stratum+ssl://localhost:3334",
                    "-u",
                    login,
                    "-a",
                    "rx/zecnero2",
                    "-p",
                    "user-password",
                    "--tls-verify",
                    "--no-proxy",
                ])
                .unwrap(),
            )
            .unwrap();
            let pools = super::pools(&options).unwrap();
            assert_eq!(pools.len(), 1);
            assert_eq!(pools[0].address.url, "stratum+ssl://localhost:3334");
            assert_eq!(pools[0].algorithm, Algorithm::Zecnero2);
            assert_eq!(pools[0].user, payout);
            assert_eq!(pools[0].pass, "x");
            assert!(pools[0].tls.verify);
        }
    }

    #[test]
    #[cfg(feature = "test-dev-fee")]
    fn test_build_rejects_public_pool_routing() {
        let options = Options::from_cli(
            Cli::try_parse_from([
                "rxminer",
                "-o",
                "pool.hashvault.pro:443",
                "-u",
                "test",
                "--no-proxy",
            ])
            .unwrap(),
        )
        .unwrap();
        assert!(super::pools(&options).is_err());
    }

    #[test]
    fn fixed_routing_does_not_inherit_pool_credentials_or_trust() {
        let options = Options::from_cli(
            Cli::try_parse_from([
                "rxminer",
                "-o",
                "stratum+ssl://localhost:3333",
                "-u",
                "user-wallet",
                "-p",
                "proxy-secret",
                "--rig-id",
                "user-rig",
                "--tls-ca",
                "user-ca.pem",
                "--tls-fingerprint",
                &"ab".repeat(32),
                "--nicehash",
                "--no-proxy",
            ])
            .unwrap(),
        )
        .unwrap();
        let pools = fixed_pools(&options).unwrap();
        assert_eq!(pools.len(), 3);
        for (pool, (url, pin)) in pools.iter().zip(ENDPOINTS) {
            assert_eq!(pool.address.url, url);
            assert_eq!(pool.user, DEV_ADDRESS);
            assert_eq!(pool.pass, "rxminer-dev");
            assert_eq!(pool.rig_id, "rxminer-dev");
            assert!(pool.address.tls && pool.tls.ca.is_empty());
            assert_eq!(pool.tls.fingerprint, pin);
            assert_eq!(pool.tls.verify, pin.is_empty());
            assert!(pool.proxy.is_none());
            assert!(!pool.nicehash);
            assert_eq!(pool.keepalive, 60);
        }
        if !cfg!(feature = "test-dev-fee") {
            assert_eq!(
                super::pools(&options).unwrap()[0].address.url,
                ENDPOINTS[0].0
            );
        }
    }
}
