#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
//! Local fixtures only; enable test-dev-fee and run ignored tests sequentially.
#![cfg(feature = "test-dev-fee")]
#[path = "support/network.rs"]
mod network;
mod support;

use anyhow::{ensure, Result};
use network::{Api, Certificate, Pool, Proxy};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    io::{BufRead, BufReader, ErrorKind, Write},
    net::TcpListener,
    path::Path,
    thread,
    time::Duration,
};
use support::{miner_command, port, test_cpus, wait_until, write_json, Process, TempDir};

fn binary() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_rxminer"))
}
fn shares_ready(data: &Value, threads: u64) -> bool {
    data["threads"] == threads
        && data["shares"]["accepted"].as_u64().unwrap_or(0) > 0
        && data["dev_shares"]["accepted"].as_u64().unwrap_or(0) > 0
}

fn worker_pid(miner: &Process) -> Option<i32> {
    miner.output().lines().rev().find_map(|line| {
        line.strip_prefix("[supervisor] started mining process ")?
            .parse()
            .ok()
    })
}

fn signal_pid(pid: i32, signal: i32) -> Result<()> {
    // SAFETY: callers use the PID of their live fixture child or its worker.
    let result = unsafe { libc::kill(pid, signal) };
    ensure!(
        result == 0,
        "signal {pid}: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

#[test]
#[ignore = "local Zecnero Stratum regression; initializes a RandomX cache"]
fn zecnero2_submits_official_proof() -> Result<()> {
    check_zecnero2_proof("light")
}

#[test]
#[ignore = "local Zecnero Stratum regression; allocates a full dataset"]
fn zecnero2_fast_submits_official_proof() -> Result<()> {
    check_zecnero2_proof("fast")
}

fn check_zecnero2_proof(mode: &str) -> Result<()> {
    // Zecnero's vectors-v2.json, chain_height_1 (12fa94a9).
    let seed = "d085a20629600cdc33434aba1a204bbcef5cc35b8d8f6a8afc75cb1248a943a5";
    let mut blob = hex::decode(concat!(
        "04000000d085a20629600cdc33434aba1a204bbcef5cc35b8d8f6a8afc75cb1248a943a5",
        "14c54978be2283f44eb0998a2f6ef6460a284495d8f1ebf429e8c9a4815dde12",
        "09c862f73a6f7030da7670af943c383237e05beaa375585e58da2e770cb02922",
        "cbec366b0000101e0000000000000000000000000000000000000000000000000000000000000000"
    ))?;
    // The second attempt wraps to the vector's zero nonce.
    blob[108..112].fill(0xff);
    let temp = TempDir::new("zecnero2")?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let api = Api {
        port: port()?,
        token: "zecnero-test".into(),
        certificate: None,
    };
    let mut command = miner_command(binary())?;
    command.args([
        "-o",
        &listener.local_addr()?.to_string(),
        "-u",
        "nutest1user-wallet",
        "-a",
        "rx/zecnero2",
        "--no-proxy",
        "--threads",
        "1",
        "--no-huge-pages",
        "--randomx-mode",
        mode,
        "--http-port",
        &api.port.to_string(),
        "--http-access-token",
        &api.token,
    ]);
    let mut miner = Process::spawn(&mut command, temp.0.join("miner.log"))?;
    let mut connect = || -> Result<_> {
        let socket = wait_until(10, || match listener.accept() {
            Ok((socket, _)) => Ok(Some(socket)),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                miner.ensure_running()?;
                Ok(None)
            }
            Err(error) => Err(error.into()),
        })?;
        socket.set_read_timeout(Some(Duration::from_secs(60)))?;
        let mut stream = BufReader::new(socket);
        let mut line = String::new();
        stream.read_line(&mut line)?;
        let login: Value = serde_json::from_str(&line)?;
        assert_eq!(login["method"], "login");
        Ok((stream, login))
    };
    let mut user = connect()?;
    let mut dev = connect()?;
    if user.1["params"]["login"] != "nutest1user-wallet" {
        std::mem::swap(&mut user, &mut dev);
    }
    let (mut stream, login) = user;
    let (mut dev_stream, dev_login) = dev;
    assert_eq!(login["params"]["login"], "nutest1user-wallet");
    let fee_address = dev_login["params"]["login"].as_str().unwrap();
    assert!(fee_address.starts_with('4'));
    assert_eq!(login["params"]["algo"], json!(["rx/zecnero2"]));
    assert_eq!(dev_login["params"]["algo"], json!(["rx/0"]));
    assert_ne!(fee_address, login["params"]["login"]);
    writeln!(
        dev_stream.get_mut(),
        "{}",
        json!({"id":dev_login["id"], "result":{
            "id":"monero-fee-session", "extensions":["algo"], "job":{
                "job_id":"monero-fee-job", "blob":"42".repeat(76), "seed_hash":"13".repeat(32),
                "algo":"rx/0", "target":"ffffffffffffffff", "height":3500000
            }
        }})
    )?;
    // The initial fee window is shorter than a light-mode batch under load.
    // Let the fee job arrive before the first user job starts the workers.
    api.wait_for(&mut miner, 10, |value| {
        value["dev_pool"]["connected"] == true
    })?;
    writeln!(
        stream.get_mut(),
        "{}",
        json!({"id":login["id"], "result":{
            "id":"zecnero-session", "extensions":["algo"], "job":{
                "job_id":"zecnero-job", "blob":hex::encode(blob), "seed_hash":seed,
                "algo":"rx/zecnero2", "target":"00000000000000e0", "height":52063
            }
        }})
    )?;
    let mut line = String::new();
    dev_stream.read_line(&mut line)?;
    let share: Value = serde_json::from_str(&line)?;
    assert_eq!(share["method"], "submit");
    assert_eq!(share["params"]["id"], "monero-fee-session");
    assert_eq!(share["params"]["job_id"], "monero-fee-job");
    assert_eq!(share["params"]["algo"], "rx/0");
    assert!(share["params"]["commitment"].is_null());
    writeln!(
        dev_stream.get_mut(),
        "{}",
        json!({"id":share["id"], "result":{"status":"OK"}})
    )?;
    // The target is between the vector's commitment and its raw hash.
    let mut found = false;
    for _ in 0..8 {
        line.clear();
        stream.read_line(&mut line)?;
        let share: Value = serde_json::from_str(&line)?;
        assert_eq!(share["method"], "submit");
        let params = &share["params"];
        if params["nonce"] == "00000000" {
            assert_eq!(params["id"], "zecnero-session");
            assert_eq!(params["job_id"], "zecnero-job");
            assert_eq!(params["algo"], "rx/zecnero2");
            assert_eq!(
                params["result"],
                "2de9d334cb540df54e2c393fd3629d8771bfd42f66775de45581d7cdd061cdd0"
            );
            assert_eq!(
                params["commitment"],
                "4a089c2937164e3415646ed789a4828358ab92686cba2fe727c223f0709344f5"
            );
            writeln!(
                stream.get_mut(),
                "{}",
                json!({"id":share["id"], "result":{"status":"OK"}})
            )?;
            found = true;
            break;
        }
    }
    assert!(found, "Zecnero vector nonce was not submitted");
    api.wait_for(&mut miner, 10, |value| {
        value["algorithm"] == "rx/zecnero2"
            && value["shares"]["accepted"] == 1
            && value["dev_shares"]["accepted"] == 1
            && value["dev_fee"]["percent"] == "0.9%"
            && value["dev_fee"]["address"] == fee_address
    })?;
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    signal_pid(miner.id() as i32, libc::SIGTERM)?;
    miner.success(10)
}

#[test]
#[ignore = "foreground supervisor, initialization recovery and killed worker regression"]
fn automatic_recovery() -> Result<()> {
    let temp = TempDir::new("recovery")?;
    let pool = Pool::new(None, false, 0)?;
    let occupied = TcpListener::bind(("127.0.0.1", 0))?;
    let api = Api {
        port: port()?,
        token: "recovery-token".into(),
        certificate: None,
    };
    let config = temp.0.join("recovery.json");
    let mut settings = json!({
        "pools": [{"url": format!("127.0.0.1:{}", pool.port()), "user": "recovery-wallet"}],
        "cpu": {"rx": [-1], "huge-pages": false},
        "randomx": {"mode": "light", "numa": false},
        "http": {"enabled": true, "host": "127.0.0.1", "port": occupied.local_addr()?.port(),
            "access-token": api.token},
        "watch": true
    });
    write_json(&config, &settings)?;
    let mut command = miner_command(binary())?;
    command.arg("-c").arg(&config).arg("--no-proxy");
    let mut miner = Process::spawn(&mut command, temp.0.join("recovery.log"))?;
    wait_until(10, || {
        miner.ensure_running()?;
        Ok(miner
            .output()
            .contains("rebuilding mining session in 5s")
            .then_some(()))
    })?;
    assert!(miner.output().contains("bind HTTP API"));
    let first = worker_pid(&miner).unwrap();
    // Fix configuration during recovery backoff; the old port stays occupied.
    settings["http"]["port"] = json!(api.port);
    write_json(&config, &settings)?;
    api.wait_for(&mut miner, 30, |v| shares_ready(v, 1))?;
    drop(occupied);
    assert_eq!(
        worker_pid(&miner),
        Some(first),
        "initialization recovery must keep the worker process"
    );

    // Exercise a real process death, as for an OOM kill; no test hook in production.
    signal_pid(first, libc::SIGKILL)?;
    let second = wait_until(20, || {
        miner.ensure_running()?;
        Ok(worker_pid(&miner).filter(|pid| *pid != first))
    })?;
    api.wait_for(&mut miner, 30, |v| shares_ready(v, 1))?;
    // Signal only the foreground parent: its control pipe must stop the worker.
    signal_pid(miner.id() as i32, libc::SIGTERM)?;
    miner.success(15)?;
    // SAFETY: signal zero only queries existence of our now-reaped worker PID.
    let exists = unsafe { libc::kill(second, 0) };
    assert_eq!(exists, -1, "worker survived parent shutdown");

    let mut miner = Process::spawn(&mut command, temp.0.join("backoff.log"))?;
    let worker = wait_until(10, || {
        miner.ensure_running()?;
        Ok(worker_pid(&miner))
    })?;
    signal_pid(worker, libc::SIGKILL)?;
    wait_until(10, || {
        miner.ensure_running()?;
        Ok(miner
            .output()
            .contains("restarting mining process in 5s")
            .then_some(()))
    })?;
    signal_pid(miner.id() as i32, libc::SIGTERM)?;
    miner.success(3)?;
    assert_eq!(miner.output().matches("started mining process").count(), 1);
    println!("PASS initialization recovery, killed worker restart, parent-only stop, stop during backoff");
    Ok(())
}

#[test]
#[ignore = "TLS/proxy/share regression; full-memory execution is covered by portable tests"]
fn protocol_and_fee_windows() -> Result<()> {
    let temp = TempDir::new("protocol")?;
    let cert = Certificate::new(&temp.0)?;
    for mode in ["direct-tls", "http-tls", "socks5h-tls", "plain"] {
        let tls = mode != "plain";
        let pool = Pool::new(tls.then_some(&cert), false, 0)?;
        let proxy = if matches!(mode, "http-tls" | "socks5h-tls") {
            Some(Proxy::new(mode == "socks5h-tls", pool.port())?)
        } else {
            None
        };
        let api = Api {
            port: port()?,
            token: "integration-token".into(),
            certificate: None,
        };
        let mut command = miner_command(binary())?;
        if mode == "direct-tls" {
            let config = temp.0.join("config.json");
            let cpus: Vec<_> = test_cpus()?.into_iter().cycle().take(2).collect();
            write_json(
                &config,
                &json!({
                    "pools": [{"url": format!("127.0.0.1:{}", pool.port()), "user": "test-wallet", "tls": true,
                        "tls-ca": cert.cert, "tls-fingerprint": cert.fingerprint}],
                    "cpu": {"rx": cpus, "huge-pages": false},
                    "randomx": {"numa": false, "init": 2, "mode": "light"},
                    "http": {"enabled": true, "host": "127.0.0.1", "port": api.port,
                        "access-token": api.token, "restricted": true}, "print-time": 0,
                    "retries": 100, "retry-pause": 1
                }),
            )?;
            command.arg("-c").arg(config).arg("--no-proxy");
        } else {
            let scheme = if tls { "stratum+ssl" } else { "stratum+tcp" };
            command
                .arg("-o")
                .arg(format!("{scheme}://127.0.0.1:{}", pool.port()))
                .args([
                    "-u",
                    "test-wallet",
                    "-t",
                    "2",
                    "--randomx-mode",
                    "light",
                    "--randomx-no-numa",
                    "--no-huge-pages",
                    "--no-proxy",
                    "--http-port",
                ])
                .arg(api.port.to_string())
                .arg("--http-access-token")
                .arg(&api.token);
            // Keep the same engine/API alive throughout the simulated outage.
            command.args(["--retries", "100", "--retry-pause", "1"]);
            if tls {
                command
                    .arg("--tls-ca")
                    .arg(&cert.cert)
                    .arg("--tls-fingerprint")
                    .arg(&cert.fingerprint);
            }
            if let Some(proxy) = &proxy {
                let prefix = if mode == "http-tls" { "http://" } else { "" };
                command
                    .arg("--proxy")
                    .arg(format!("{prefix}127.0.0.1:{}", proxy.port()));
            }
        }
        let mut miner = Process::spawn(&mut command, temp.0.join(format!("{mode}.log")))?;
        let data = api.wait_for(&mut miner, 90, |data| shares_ready(data, 2))?;
        assert_eq!(data["nodes"], 1);
        assert_eq!(data["dev_fee"]["percent"], "<1%");
        assert_eq!(api.request("GET", "/summary", None, false)?.0, 401);
        if mode == "direct-tls" {
            thread::sleep(Duration::from_secs(6));
            miner.ensure_running()?;
            for path in ["/", "/hashrates", "/shares"] {
                assert!(api.get(path)?.is_object());
            }
            assert_eq!(api.request("GET", "/missing", None, true)?.0, 404);
            let shares = pool.snapshot().shares;
            let wallets: HashSet<_> = shares.iter().map(|(wallet, _)| wallet.as_str()).collect();
            assert_eq!(
                wallets,
                HashSet::from(["test-wallet", data["dev_fee"]["address"].as_str().unwrap()])
            );
            // Independent connections have no guaranteed arrival order. Check
            // both wallets and nonce continuity across developer fee windows.
            let unique: HashSet<_> = shares.iter().collect();
            assert_eq!(
                unique.len(),
                shares.len(),
                "duplicate nonce across fee windows"
            );
        }
        if matches!(mode, "plain" | "direct-tls") {
            pool.set_available(false);
            wait_until(10, || {
                miner.ensure_running()?;
                let status = api.get("/summary")?;
                Ok((status["paused"] == true
                    && status["pool"]["connected"] == false
                    && status["dev_pool"]["connected"] == false)
                    .then_some(()))
            })?;
            // Stay offline through several attempts, beyond the old fatal limit.
            thread::sleep(Duration::from_secs(3));
            miner.ensure_running()?;
            let paused = api.get("/summary")?;
            let hashes = paused["hashes"].as_u64().unwrap();
            thread::sleep(Duration::from_secs(1));
            assert_eq!(api.get("/summary")?["hashes"], hashes);
            pool.set_available(true);
            wait_until(20, || {
                miner.ensure_running()?;
                let status = api.get("/summary")?;
                Ok((status["paused"] == false
                    && status["pool"]["connected"] == true
                    && status["dev_pool"]["connected"] == true
                    && status["hashes"].as_u64().unwrap() > hashes
                    && status["shares"]["accepted"].as_u64()
                        > paused["shares"]["accepted"].as_u64())
                .then_some(()))
            })?;
        }
        miner.signal(libc::SIGINT)?;
        miner.success(15)?;
        println!(
            "PASS {mode}: user={} dev={}",
            data["shares"]["accepted"], data["dev_shares"]["accepted"]
        );
    }
    Ok(())
}

#[test]
#[ignore = "local TLS and developer-login rejection with persistent retries"]
fn rejected_connections() -> Result<()> {
    let temp = TempDir::new("rejections")?;
    let cert = Certificate::new(&temp.0)?;
    for name in ["untrusted-cert", "wrong-pin"] {
        let pool = Pool::new(Some(&cert), false, 0)?;
        let mut command = miner_command(binary())?;
        command
            .arg("-o")
            .arg(format!("stratum+ssl://127.0.0.1:{}", pool.port()))
            .args([
                "-u",
                "test-wallet",
                "-t",
                "2",
                "--no-proxy",
                "--retries",
                "100",
                "--retry-pause",
                "1",
            ]);
        match name {
            "untrusted-cert" => {
                command.arg("--tls-verify");
            }
            "wrong-pin" => {
                command.arg("--tls-fingerprint").arg("00".repeat(32));
            }
            _ => (),
        }
        let mut miner = Process::spawn(&mut command, temp.0.join(format!("{name}.log")))?;
        wait_until(15, || {
            miner.ensure_running()?;
            Ok((miner
                .output()
                .matches("[net] developer connection:")
                .count()
                >= 3)
                .then_some(()))
        })?;
        assert!(
            pool.snapshot().shares.is_empty(),
            "rejected login must not allow mining"
        );
        let expected_error = match name {
            "untrusted-cert" => "UnknownIssuer",
            "wrong-pin" => "TLS certificate fingerprint mismatch",
            _ => "pool rejected login",
        };
        assert!(
            miner.output().contains(expected_error),
            "{}",
            miner.output()
        );
        miner.signal(libc::SIGINT)?;
        miner.success(15)?;
        println!("PASS {name}");
    }
    Ok(())
}

#[test]
#[ignore = "developer-only rejection, outage and recovery without idling user workers"]
fn developer_outage_keeps_user_mining() -> Result<()> {
    let temp = TempDir::new("developer-outage")?;
    let pool = Pool::new(None, true, 0)?;
    let api = Api {
        port: port()?,
        token: "developer-outage-token".into(),
        certificate: None,
    };
    let mut command = miner_command(binary())?;
    command
        .arg("-o")
        .arg(format!("127.0.0.1:{}", pool.port()))
        .args([
            "-u",
            "test-wallet",
            "-t",
            "2",
            "--randomx-mode",
            "light",
            "--randomx-no-numa",
            "--no-huge-pages",
            "--no-proxy",
            "--http-port",
        ])
        .arg(api.port.to_string())
        .arg("--http-access-token")
        .arg(&api.token);
    let mut miner = Process::spawn(&mut command, temp.0.join("miner.log"))?;
    let initial = api.wait_for(&mut miner, 30, |s| {
        s["shares"]["accepted"].as_u64().unwrap_or(0) > 0 && s["paused"] == false
    })?;
    assert_eq!(initial["dev_pool"]["connected"], false);
    assert_eq!(initial["dev_fee"]["phase"], "user");
    let pid = worker_pid(&miner);
    // Recovery resumes fee windows without allocating another dataset.
    pool.set_developer_available(true);
    api.wait_for(&mut miner, 30, |s| shares_ready(s, 2))?;
    pool.set_developer_available(false);
    let disconnected = api.wait_for(&mut miner, 10, |s| {
        s["dev_pool"]["connected"] == false && s["dev_fee"]["phase"] == "user"
    })?;
    // Cover a complete accelerated fee cycle while only the developer pool is down.
    for _ in 0..12 {
        thread::sleep(Duration::from_millis(500));
        miner.ensure_running()?;
        let s = api.get("/summary")?;
        assert_eq!(s["paused"], false);
        assert_eq!(s["dev_fee"]["phase"], "user");
    }
    let after = api.get("/summary")?;
    assert!(after["hashes"].as_u64() > disconnected["hashes"].as_u64());
    assert!(after["shares"]["accepted"].as_u64() > disconnected["shares"]["accepted"].as_u64());
    assert_eq!(
        after["dev_shares"]["accepted"],
        disconnected["dev_shares"]["accepted"]
    );
    assert_eq!(worker_pid(&miner), pid);
    assert_eq!(miner.output().matches("dataset(s) ready").count(), 1);
    pool.set_developer_available(true);
    api.wait_for(&mut miner, 30, |s| {
        s["dev_shares"]["accepted"].as_u64() > after["dev_shares"]["accepted"].as_u64()
    })?;
    miner.signal(libc::SIGINT)?;
    miner.success(15)?;
    Ok(())
}

#[test]
#[ignore = "real Stratum heartbeat and share reply deadlines across local SOCKS5"]
fn missing_replies_pause_and_reconnect_through_proxy() -> Result<()> {
    let temp = TempDir::new("missing-replies")?;
    let cert = Certificate::new(&temp.0)?;
    let pool = Pool::new(Some(&cert), true, 0)?;
    let proxy = Proxy::new(true, pool.port())?;
    let api = Api {
        port: port()?,
        token: "missing-replies-token".into(),
        certificate: None,
    };
    let config = temp.0.join("config.json");
    write_json(
        &config,
        &json!({"pools":[{"keepalive":1}], "autosave":false, "watch":false}),
    )?;
    let mut command = miner_command(binary())?;
    command
        .arg("-c")
        .arg(&config)
        .arg("-o")
        .arg(format!("stratum+ssl://127.0.0.1:{}", pool.port()))
        .arg("--proxy")
        .arg(format!("socks5h://127.0.0.1:{}", proxy.port()))
        .arg("--tls-ca")
        .arg(&cert.cert)
        .arg("--tls-fingerprint")
        .arg(&cert.fingerprint)
        .args([
            "-u",
            "test-wallet",
            "-t",
            "1",
            "--randomx-mode",
            "light",
            "--randomx-no-numa",
            "--no-huge-pages",
            "--retry-pause",
            "3",
            "--http-port",
        ])
        .arg(api.port.to_string())
        .arg("--http-access-token")
        .arg(&api.token);
    let mut miner = Process::spawn(&mut command, temp.0.join("miner.log"))?;
    api.wait_for(&mut miner, 90, |s| {
        s["shares"]["accepted"].as_u64().unwrap_or(0) > 0 && s["paused"] == false
    })?;
    let pid = worker_pid(&miner);
    wait_until(5, || Ok((pool.snapshot().keepalives >= 2).then_some(())))?;
    pool.set_user_keepalive_replies(false);
    let paused = api.wait_for(&mut miner, 25, |s| {
        s["paused"] == true && s["pool"]["connected"] == false
    })?;
    assert!(miner
        .output()
        .contains("pool has not replied to keepalive request"));
    pool.set_user_keepalive_replies(true);
    let resumed = api.wait_for(&mut miner, 20, |s| {
        s["paused"] == false
            && s["shares"]["accepted"].as_u64() > paused["shares"]["accepted"].as_u64()
    })?;
    pool.set_user_submit_replies(false);
    let paused = api.wait_for(&mut miner, 45, |s| {
        s["paused"] == true
            && s["pool"]["connected"] == false
            && s["shares"]["unconfirmed"].as_u64() > resumed["shares"]["unconfirmed"].as_u64()
    })?;
    assert_eq!(paused["shares"]["rejected"], 0);
    assert!(miner
        .output()
        .contains("pool has not replied to share request"));
    pool.set_user_submit_replies(true);
    api.wait_for(&mut miner, 20, |s| {
        s["paused"] == false
            && s["shares"]["accepted"].as_u64() > paused["shares"]["accepted"].as_u64()
    })?;
    assert_eq!(worker_pid(&miner), pid);
    assert_eq!(miner.output().matches("dataset(s) ready").count(), 1);
    miner.signal(libc::SIGINT)?;
    miner.success(15)?;
    Ok(())
}

fn rpc(api: &Api, method: &str) -> Result<Value> {
    let (status, body) = api.request(
        "POST",
        "/json_rpc",
        Some(&json!({"id": 1, "method": method})),
        true,
    )?;
    ensure!(status == 200, "RPC failed: {status} {body}");
    Ok(body)
}

#[test]
#[ignore = "local failover, NiceHash, reload, authenticated TLS API and background regression"]
fn runtime_controls() -> Result<()> {
    let temp = TempDir::new("runtime")?;
    let cert = Certificate::new(&temp.0)?;
    let pool = Pool::new(None, false, 0xabfffffe)?;
    let api = Api {
        port: port()?,
        token: "local-token".into(),
        certificate: Some(cert.cert.clone()),
    };
    let config = temp.0.join("config.json");
    let configured_log = temp.0.join("configured.log");
    let pools = [port()?, pool.port()].map(|port| {
        json!({"url": format!("127.0.0.1:{port}"),
        "user": "runtime-test", "nicehash": true, "keepalive": 1})
    });
    let mut data = json!({
        "pools": pools,
        "randomx": {"mode": "light", "numa": false, "wrmsr": false, "scratchpad_prefetch_mode": 2},
        "cpu": {"rx": [-1], "huge-pages": false, "memory-pool": true, "priority": 1},
        "http": {"enabled": true, "port": api.port, "access-token": api.token, "restricted": false},
        "tls": {"enabled": true, "cert": cert.cert, "cert_key": cert.key, "protocols": "TLSv1.2 TLSv1.3"},
        "retries": 2, "retry-pause": 0, "user-agent": "runtime-agent", "print-time": 0,
        "health-print-time": 1, "autosave": false, "watch": true, "log-file": configured_log,
        "dns": {"ip_version": 4, "ttl": 1}
    });
    write_json(&config, &data)?;
    let mut command = miner_command(binary())?;
    command.arg("-c").arg(&config).arg("--no-proxy");
    let mut miner = Process::spawn(&mut command, temp.0.join("miner.log"))?;
    api.wait_for(&mut miner, 30, |v| shares_ready(v, 1))?;
    assert!(miner.output().contains("switching to pool 2"));
    wait_until(5, || Ok((pool.snapshot().keepalives > 0).then_some(())))?;
    assert!(pool
        .snapshot()
        .agents
        .iter()
        .any(|agent| agent.contains("runtime-agent")));
    wait_until(5, || {
        Ok(fs::read_to_string(&configured_log)
            .unwrap_or_default()
            .contains("[health]")
            .then_some(()))
    })?;
    assert!(pool
        .snapshot()
        .shares
        .iter()
        .all(|(_, nonce)| nonce.ends_with("ab")));
    println!("PASS failover, NiceHash wrap, keepalive, user-agent, light mining, logging");

    assert_eq!(
        api.request(
            "POST",
            "/json_rpc",
            Some(&json!({"id":1, "method":"stop"})),
            false
        )?
        .0,
        401
    );
    assert_eq!(api.request("GET", "/1/config", None, false)?.0, 401);
    let before = fs::read(&config)?;
    assert_eq!(
        api.request("PUT", "/1/config", Some(&json!({"cpu":{"rx":[-9]}})), true)?
            .0,
        400
    );
    assert_eq!(fs::read(&config)?, before);
    assert_eq!(rpc(&api, "pause")?["result"]["status"], "OK");
    thread::sleep(Duration::from_millis(500));
    let frozen = api.get("/summary")?["hashes"].as_u64().unwrap();
    thread::sleep(Duration::from_millis(500));
    assert_eq!(api.get("/summary")?["hashes"], frozen);
    let paused = api.get("/2/summary")?;
    assert_eq!(paused["paused"], true);
    let rates: Vec<_> = paused["hashrate"]["total"]
        .as_array()
        .unwrap()
        .iter()
        .map(Value::as_f64)
        .collect();
    assert_eq!(rates, vec![Some(0.0); 3]);
    rpc(&api, "resume")?;
    api.wait_for(&mut miner, 5, |v| {
        v["hashes"].as_u64().unwrap_or(0) > frozen
    })?;
    println!("PASS authenticated HTTPS API, invalid PUT, pause/resume");

    fs::write(&config, "{ invalid JSON")?;
    wait_until(5, || {
        miner.ensure_running()?;
        Ok(miner.output().contains("reload rejected").then_some(()))
    })?;
    assert!(shares_ready(&api.get("/summary")?, 1));
    data["cpu"]["rx"] = json!([-1, -1]);
    data["watch"] = json!(false);
    write_json(&config, &data)?;
    api.wait_for(&mut miner, 30, |v| shares_ready(v, 2))?;
    assert_eq!(api.get("/1/config")?["cpu"]["rx"], json!([-1, -1]));
    data["cpu"]["rx"] = json!([-1]);
    assert_eq!(api.request("PUT", "/1/config", Some(&data), true)?.0, 200);
    api.wait_for(&mut miner, 30, |v| shares_ready(v, 1))?;
    rpc(&api, "stop")?;
    miner.success(10)?;
    println!("PASS invalid reload, worker replacement, API reload with watch disabled, stop");

    let generated = temp.0.join("generated.json");
    let background_log = temp.0.join("background.log");
    write_json(
        &generated,
        &json!({
            "cpu": {"max-threads-hint": 1, "huge-pages": false},
            "randomx": {"mode": "light", "numa": false, "wrmsr": false},
            "benchmark": {"seconds": 1}, "background": true,
            "log-file": background_log, "autosave": true
        }),
    )?;
    let mut command = miner_command(binary())?;
    command.arg("-c").arg(&generated);
    let mut background = Process::spawn(&mut command, temp.0.join("background-parent.log"))?;
    background.success(10)?;
    wait_until(30, || {
        Ok(fs::read_to_string(&background_log)
            .unwrap_or_default()
            .contains(" [final]")
            .then_some(()))
    })?;
    let saved: Value = serde_json::from_slice(&fs::read(generated)?)?;
    assert_eq!(saved["cpu"]["rx"].as_array().unwrap().len(), 1);
    assert!(!fs::read_to_string(background_log)?.contains("restarting workers"));
    println!("PASS background completion and automatic profile persistence");
    Ok(())
}
