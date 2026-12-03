use crate::{
    bitcoin_stratum,
    config::PoolOptions,
    control::Control,
    job::{Algorithm, Job, MAX_BLOB},
    proxy,
    randomx::commitment,
};
use anyhow::{bail, ensure, Context, Result};
use arc_swap::ArcSwapOption;
use rustls::{pki_types::ServerName, ClientConnection, StreamOwned};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    net::{Shutdown, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const QUEUE_LIMIT: usize = 8192;
const LINE_LIMIT: usize = 4 * 1024 * 1024;
const SHARE_REPLY_TIMEOUT: Duration = Duration::from_secs(30);
const KEEPALIVE_REPLY_TIMEOUT: Duration = Duration::from_secs(15);
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Default)]
pub struct ClientState {
    pub connected: AtomicBool,
    pub endpoint: Mutex<String>,
    nicehash: AtomicBool,
    algo: AtomicBool,
    keepalive: AtomicBool,
    pub submitted: AtomicU64,
    pub accepted: AtomicU64,
    pub rejected: AtomicU64,
    pub unconfirmed: AtomicU64,
    pub dropped: AtomicU64,
    pub job: ArcSwapOption<Job>,
}
impl ClientState {
    pub fn shares(&self) -> Value {
        json!({"submitted":self.submitted.load(Ordering::Relaxed),
            "accepted":self.accepted.load(Ordering::Relaxed), "rejected":self.rejected.load(Ordering::Relaxed),
            "unconfirmed":self.unconfirmed.load(Ordering::Relaxed), "dropped":self.dropped.load(Ordering::Relaxed)})
    }
}

struct Share {
    algorithm: Algorithm,
    job_id: String,
    session: u64,
    height: u64,
    nonce: u32,
    result: [u8; 32],
    randomx_hash: Option<[u8; 32]>,
    queued_at: Instant,
}

impl Share {
    fn is_current(&self, session: u64, height: u64) -> bool {
        self.session == session && (self.height == 0 || height == 0 || self.height == height)
    }
}

#[derive(Clone)]
pub struct Submitter {
    sender: SyncSender<Share>,
    state: Arc<ClientState>,
}
impl Submitter {
    pub fn submit(&self, job: &Job, nonce: u32, hash: [u8; 32]) {
        if !self.state.connected.load(Ordering::Acquire) {
            self.state.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let (result, randomx_hash) = if job.algorithm.uses_commitment() {
            if !job.algorithm.valid_blob_len(job.blob.len()) {
                self.state.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let mut buffer = [0; MAX_BLOB];
            let blob = &mut buffer[..job.blob.len()];
            blob.copy_from_slice(&job.blob);
            blob[job.algorithm.nonce_range()].copy_from_slice(&nonce.to_le_bytes());
            (commitment(blob, &hash), Some(hash))
        } else {
            (hash, None)
        };
        let share = Share {
            algorithm: job.algorithm,
            job_id: job.id.clone(),
            session: job.session,
            height: job.height,
            nonce,
            result,
            randomx_hash,
            queued_at: Instant::now(),
        };
        if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) =
            self.sender.try_send(share)
        {
            self.state.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub struct Client {
    pub state: Arc<ClientState>,
    pub submitter: Submitter,
    stop: Arc<ConnectionStop>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct ConnectionStop {
    stopped: AtomicBool,
    socket: Mutex<Option<TcpStream>>,
}
impl ConnectionStop {
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    fn register(&self, stream: &TcpStream) -> Result<()> {
        let mut socket = self.socket.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(!self.stopped(), "connection interrupted");
        *socket = Some(stream.try_clone()?);
        Ok(())
    }
    fn clear(&self) {
        self.socket.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let socket = self.socket.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(socket) = socket.as_ref() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}
impl Client {
    pub fn start(options: PoolOptions, dev: bool, control: Control) -> Result<Self> {
        Self::start_pools(vec![options], dev, control)
    }

    pub(crate) fn start_developer(pools: Vec<PoolOptions>, control: Control) -> Result<Self> {
        Self::start_pools(pools, true, control)
    }

    fn start_pools(pools: Vec<PoolOptions>, dev: bool, control: Control) -> Result<Self> {
        ensure!(!pools.is_empty(), "no pool endpoints");
        let state = Arc::new(ClientState::default());
        let (sender, receiver) = mpsc::sync_channel(QUEUE_LIMIT);
        let submitter = Submitter {
            sender,
            state: state.clone(),
        };
        let stop = Arc::new(ConnectionStop::default());
        let thread_state = state.clone();
        let thread_stop = stop.clone();
        let thread = thread::Builder::new()
            .name(if dev { "stratum-dev" } else { "stratum-user" }.into())
            .spawn(move || {
                let _panic = control.watch_thread("Stratum worker");
                let mut session = 0;
                let mut failures = 0usize;
                let mut pool_index = 0;
                while !thread_stop.stopped() && !control.stopped() {
                    let options = &pools[pool_index];
                    *thread_state
                        .endpoint
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = options.address.url.clone();
                    session += 1;
                    let result = session_loop(
                        options,
                        dev,
                        session,
                        &thread_state,
                        &receiver,
                        &thread_stop,
                        &control,
                    );
                    if thread_state.connected.load(Ordering::Acquire) {
                        failures = 0;
                    }
                    failures = failures.saturating_add(1);
                    thread_stop.clear();
                    thread_state.connected.store(false, Ordering::Release);
                    thread_state.job.store(None);
                    let queued = receiver.try_iter().take(QUEUE_LIMIT).count();
                    thread_state
                        .dropped
                        .fetch_add(queued as u64, Ordering::Relaxed);
                    if let Err(error) = result {
                        if !control.stopped() && !thread_stop.stopped() {
                            if dev {
                                // An outage can affect every endpoint (for example,
                                // a local proxy restart). Keep cycling: the miner
                                // keeps user work running while these endpoints recover.
                                pool_index = (pool_index + 1) % pools.len();
                                crate::status!(
                                    "[net] developer connection: {error:#}; retrying {} in {}s",
                                    pools[pool_index].address.authority(),
                                    options.retry_pause
                                );
                            } else {
                                crate::status!("[net] user connection: {error:#}");
                            }
                        }
                    }
                    if !dev
                        && failures >= options.retries as usize
                        && !control.stopped()
                        && !thread_stop.stopped()
                    {
                        control.fail("user pool retries exhausted");
                        break;
                    }
                    for _ in 0..options.retry_pause.saturating_mul(10) {
                        if control.stopped() || thread_stop.stopped() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            })
            .context("spawn Stratum thread")?;
        Ok(Self {
            state,
            submitter,
            stop,
            thread: Some(thread),
        })
    }
    pub fn stop(&mut self) {
        self.stop.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        self.stop();
    }
}

enum Transport {
    Tcp(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}
impl Read for Transport {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(data),
            Self::Tls(s) => s.read(data),
        }
    }
}
impl Write for Transport {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(data),
            Self::Tls(s) => s.write(data),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}
impl Transport {
    fn connect(
        options: &PoolOptions,
        stop: &ConnectionStop,
        control: &Control,
        dev: bool,
    ) -> Result<Self> {
        let tcp = proxy::connect_interruptible(
            &options.address,
            options.proxy.as_ref(),
            options.dns,
            |stream| stop.register(stream),
            || stop.stopped() || control.stopped(),
        )?;
        if !options.address.tls {
            tcp.set_read_timeout(Some(Duration::from_millis(100)))?;
            if !dev {
                crate::status!("[net] TCP connected to {}", options.address.authority());
            }
            return Ok(Self::Tcp(tcp));
        }
        let config = crate::tls::client_config(&options.tls)?;
        let name = ServerName::try_from(options.address.host.clone())
            .context("invalid TLS server name")?;
        let mut stream = StreamOwned::new(ClientConnection::new(config, name)?, tcp);
        stream.sock.set_nonblocking(true)?;
        crate::tls::handshake(
            || {
                stream.conn.complete_io(&mut stream.sock)?;
                Ok(!stream.conn.is_handshaking() && !stream.conn.wants_write())
            },
            || stop.stopped() || control.stopped(),
            Duration::from_secs(5),
        )?;
        stream.sock.set_nonblocking(false)?;
        stream
            .sock
            .set_read_timeout(Some(Duration::from_millis(100)))?;
        if !dev {
            crate::status!(
                "[net] TLS connected to {} ({:?})",
                options.address.authority(),
                stream
                    .conn
                    .protocol_version()
                    .context("TLS version not negotiated")?
            );
        }
        Ok(Self::Tls(Box::new(stream)))
    }

    fn send(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        self.write_all(&bytes).context("write Stratum request")?;
        self.flush().context("flush Stratum request")
    }
}

struct PendingShare {
    sent_at: Instant,
    queued_for: Duration,
}

struct SessionActivity {
    last_message: Instant,
    pending: BTreeMap<u64, PendingShare>,
    keepalive_request: Option<(u64, Instant)>,
    keepalive_rejected: bool,
    last_rejection_log: Option<Instant>,
}

impl SessionActivity {
    fn new(now: Instant) -> Self {
        Self {
            last_message: now,
            pending: BTreeMap::new(),
            keepalive_request: None,
            keepalive_rejected: false,
            last_rejection_log: None,
        }
    }

    fn check(&self, now: Instant, keepalive: u64) -> Result<()> {
        // Request IDs increase in send order. A reply to a newer request or a
        // job notification does not extend the oldest outstanding share's deadline.
        if let Some((&id, share)) = self.pending.first_key_value() {
            let elapsed = now.duration_since(share.sent_at);
            ensure!(
                elapsed < SHARE_REPLY_TIMEOUT,
                "pool has not replied to share request {id} for {}s ({} pending)",
                elapsed.as_secs(),
                self.pending.len()
            );
        }
        if let Some((id, sent_at)) = self.keepalive_request {
            let elapsed = now.duration_since(sent_at);
            ensure!(
                elapsed < KEEPALIVE_REPLY_TIMEOUT,
                "pool has not replied to keepalive request {id} for {}s",
                elapsed.as_secs()
            );
        }
        let idle_timeout = SESSION_IDLE_TIMEOUT
            .max(Duration::from_secs(keepalive).saturating_add(SHARE_REPLY_TIMEOUT));
        let idle = now.duration_since(self.last_message);
        ensure!(
            idle < idle_timeout,
            "no Stratum messages from pool for {}s",
            idle.as_secs()
        );
        Ok(())
    }

    fn log_rejection(&mut self, error: &Value, share: PendingShare) {
        let now = Instant::now();
        if self
            .last_rejection_log
            .is_none_or(|last| now.duration_since(last) >= SHARE_REPLY_TIMEOUT)
        {
            self.last_rejection_log = Some(now);
            let reason: String = error.to_string().chars().take(240).collect();
            crate::status!(
                "[net] user share rejected: {reason} (local queue {} ms, reply {} ms)",
                share.queued_for.as_millis(),
                now.duration_since(share.sent_at).as_millis()
            );
        }
    }
}

fn session_loop(
    options: &PoolOptions,
    dev: bool,
    session: u64,
    state: &ClientState,
    receiver: &Receiver<Share>,
    stop: &ConnectionStop,
    control: &Control,
) -> Result<()> {
    state.nicehash.store(options.nicehash, Ordering::Relaxed);
    state.algo.store(false, Ordering::Relaxed);
    state.keepalive.store(false, Ordering::Relaxed);
    let mut transport = Transport::connect(options, stop, control, dev)?;
    let mut bitcoin = options
        .algorithm
        .bitcoin_stratum()
        .then(|| bitcoin_stratum::Session::new(options.algorithm, session));
    if bitcoin.is_some() {
        transport
            .send(json!({"id":1,"method":"mining.subscribe","params":[options.user_agent]}))?;
    } else {
        transport.send(json!({"id":1,"jsonrpc":"2.0","method":"login","params":{
            "login":options.user, "pass":options.pass, "rigid":options.rig_id,
            "agent":options.user_agent, "algo":[options.algorithm.name()]}}))?;
    }
    let mut login_id: Option<String> = None;
    let mut last_keepalive = Instant::now();
    let login_deadline = last_keepalive + Duration::from_secs(10);
    let mut activity = SessionActivity::new(last_keepalive);
    let mut next_id = if bitcoin.is_some() { 3 } else { 2 };
    let mut buffer = Vec::new();
    let result = (|| -> Result<()> {
        while !stop.stopped() && !control.stopped() {
            ensure!(
                state.connected.load(Ordering::Relaxed) || Instant::now() < login_deadline,
                "pool login timed out"
            );
            let keepalive = if bitcoin.is_some() || activity.keepalive_rejected {
                0
            } else {
                keepalive_interval(options, state)
            };
            if state.connected.load(Ordering::Relaxed) {
                activity.check(Instant::now(), keepalive)?;
            }
            let mut chunk = [0; 32768];
            let size = match transport.read(&mut chunk) {
                Ok(0) => bail!("pool connection closed"),
                Ok(size) => size,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    0
                }
                Err(error) => return Err(error).context("read Stratum response"),
            };
            buffer.extend_from_slice(&chunk[..size]);
            ensure!(buffer.len() <= LINE_LIMIT, "pool sent an oversized line");
            let mut consumed = 0;
            while let Some(newline) = buffer[consumed..].iter().position(|byte| *byte == b'\n') {
                let end = consumed + newline;
                let line = &buffer[consumed..end];
                if !line.iter().all(u8::is_ascii_whitespace) {
                    let message: Value =
                        serde_json::from_slice(line).context("invalid pool JSON")?;
                    if let Some(bitcoin) = &mut bitcoin {
                        if let Some(method) = message["method"].as_str() {
                            bitcoin.notify(method, &message["params"])?;
                        } else {
                            match message["id"].as_u64().context("invalid response id")? {
                                1 => {
                                    ensure!(
                                        message["error"].is_null(),
                                        "pool rejected subscription: {}",
                                        message["error"]
                                    );
                                    bitcoin.subscribed(&message["result"])?;
                                    transport.send(json!({"id":2,"method":"mining.authorize",
                                        "params":[options.user,options.pass]}))?;
                                }
                                2 => {
                                    ensure!(
                                        message["result"] == true && message["error"].is_null(),
                                        "pool rejected authorization: {}",
                                        message["error"]
                                    );
                                    bitcoin.authorize();
                                }
                                _ => handle_message(
                                    message,
                                    (dev, false, options.algorithm),
                                    session,
                                    state,
                                    &mut login_id,
                                    &mut activity,
                                )?,
                            }
                        }
                        if let Some(job) = bitcoin.take_job()? {
                            state.job.store(Some(Arc::new(job)));
                            if !state.connected.swap(true, Ordering::AcqRel) {
                                crate::status!("[net] user login accepted");
                            }
                        }
                    } else {
                        handle_message(
                            message,
                            (dev, options.nicehash, options.algorithm),
                            session,
                            state,
                            &mut login_id,
                            &mut activity,
                        )?;
                    }
                    activity.last_message = Instant::now();
                }
                consumed = end + 1;
            }
            buffer.drain(..consumed);
            if !state.connected.load(Ordering::Relaxed) {
                continue;
            }
            if stop.stopped() || control.stopped() {
                break;
            }
            // Read pending job updates before sending queued shares. Jobs at the
            // same height can still be valid after a template update.
            let height = state.job.load().as_ref().map_or(0, |job| job.height);
            for _ in 0..64 {
                if activity.pending.len() >= QUEUE_LIMIT {
                    break;
                }
                let Ok(share) = receiver.try_recv() else {
                    break;
                };
                if !share.is_current(session, height) {
                    state.dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let id = next_id;
                let request = if let Some(bitcoin) = &bitcoin {
                    bitcoin.submit(id, &options.user, &share.job_id, share.nonce)
                } else {
                    login_id
                        .as_ref()
                        .map(|login_id| share_request(id, login_id, &share, state))
                };
                let Some(request) = request else {
                    state.dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                next_id += 1;
                let queued_for = share.queued_at.elapsed();
                transport.send(request).inspect_err(|_| {
                    state.dropped.fetch_add(1, Ordering::Relaxed);
                })?;
                activity.pending.insert(
                    id,
                    PendingShare {
                        sent_at: Instant::now(),
                        queued_for,
                    },
                );
                state.submitted.fetch_add(1, Ordering::Relaxed);
            }
            if keepalive > 0
                && !activity.keepalive_rejected
                && activity.keepalive_request.is_none()
                && last_keepalive.elapsed() >= Duration::from_secs(keepalive)
            {
                transport.send(json!({"id":next_id,"jsonrpc":"2.0","method":"keepalived","params":{"id":login_id}}))?;
                last_keepalive = Instant::now();
                activity.keepalive_request = Some((next_id, last_keepalive));
                next_id += 1;
            }
        }
        Ok(())
    })();
    state
        .unconfirmed
        .fetch_add(activity.pending.len() as u64, Ordering::Relaxed);
    result
}

fn keepalive_interval(options: &PoolOptions, state: &ClientState) -> u64 {
    if options.keepalive_auto && state.keepalive.load(Ordering::Relaxed) {
        60
    } else {
        options.keepalive
    }
}

fn share_request(id: u64, login_id: &str, share: &Share, state: &ClientState) -> Value {
    let mut request = json!({"id":id,"jsonrpc":"2.0","method":"submit","params":{
        "id":login_id,"job_id":share.job_id,"nonce":hex::encode(share.nonce.to_le_bytes()),"result":hex::encode(share.result)}});
    if state.algo.load(Ordering::Relaxed) {
        request["params"]["algo"] = share.algorithm.name().into();
    }
    if let Some(hash) = share.randomx_hash {
        request["params"]["commitment"] = hex::encode(hash).into();
    }
    request
}

fn handle_message(
    message: Value,
    mode: (bool, bool, Algorithm),
    session: u64,
    state: &ClientState,
    login_id: &mut Option<String>,
    activity: &mut SessionActivity,
) -> Result<()> {
    let (dev, nicehash, algorithm) = mode;
    if let Some(method) = message.get("method").and_then(Value::as_str) {
        if method == "job" {
            ensure!(login_id.is_some(), "job notification before login");
            let mut job = Job::parse_with_algorithm(
                message["params"].clone(),
                dev,
                session,
                Some(algorithm),
            )?;
            job.nicehash = nicehash || state.nicehash.load(Ordering::Relaxed);
            let job = Arc::new(job);
            state.job.store(Some(job.clone()));
            if !dev {
                crate::status!("[net] new job {} height {}", job.id, job.height);
            }
        }
        return Ok(());
    }
    let id = message
        .get("id")
        .and_then(Value::as_u64)
        .context("invalid response id")?;
    let failed = !message["error"].is_null() || message["result"] == false;
    if id == 1 {
        ensure!(!failed, "pool rejected login: {}", message["error"]);
        let result = &message["result"];
        let id = result["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("login response has no session id")?;
        let mut job =
            Job::parse_with_algorithm(result["job"].clone(), dev, session, Some(algorithm))?;
        let extension = |name: &str| {
            result["extensions"]
                .as_array()
                .is_some_and(|xs| xs.iter().any(|x| x == name))
        };
        job.nicehash = nicehash || extension("nicehash");
        state.nicehash.store(job.nicehash, Ordering::Relaxed);
        state.algo.store(extension("algo"), Ordering::Relaxed);
        state
            .keepalive
            .store(extension("keepalive"), Ordering::Relaxed);
        *login_id = Some(id.into());
        state.job.store(Some(Arc::new(job)));
        state.connected.store(true, Ordering::Release);
        if !dev {
            crate::status!("[net] user login accepted");
        }
    } else if activity
        .keepalive_request
        .is_some_and(|(request_id, _)| request_id == id)
    {
        activity.keepalive_request = None;
        activity.keepalive_rejected = failed;
        if failed && !dev {
            let reason: String = message["error"].to_string().chars().take(240).collect();
            crate::status!(
                "[net] disabling keepalive for this session after pool rejection ({reason})"
            );
        }
    } else if let Some(share) = activity.pending.remove(&id) {
        if failed {
            state.rejected.fetch_add(1, Ordering::Relaxed);
            if !dev {
                activity.log_rejection(&message["error"], share);
            }
        } else {
            state.accepted.fetch_add(1, Ordering::Relaxed);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Cli, Options};
    use clap::Parser;
    use std::{net::TcpListener, sync::Barrier};

    fn await_condition(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "Stratum test timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn pending_share(sent_at: Instant) -> PendingShare {
        PendingShare {
            sent_at,
            queued_for: Duration::ZERO,
        }
    }

    #[test]
    fn developer_failover_drops_old_sessions_and_heights_and_reports_endpoint() {
        use std::io::{BufRead, BufReader};
        let mut pools = Vec::new();
        let mut servers = Vec::new();
        let mut releases = Vec::new();
        for number in 1..=2u32 {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let mut pool = Options::from_cli(
                Cli::try_parse_from([
                    "rxminer",
                    "-o",
                    &address,
                    "-u",
                    crate::miner::DEV_ADDRESS,
                    "--no-proxy",
                ])
                .unwrap(),
            )
            .unwrap()
            .pool
            .unwrap();
            pool.retry_pause = 0;
            pools.push(pool);
            let (release, receiver) = mpsc::channel();
            releases.push(release);
            servers.push(thread::spawn(move || {
                let mut socket = None;
                await_condition(|| match listener.accept() {
                    Ok((peer, _)) => {
                        socket = Some(peer);
                        true
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
                    Err(e) => panic!("accept: {e}"),
                });
                let socket = socket.unwrap();
                // Accepted sockets can inherit the listener's nonblocking mode
                // on macOS/Windows. This fixture uses blocking, bounded reads.
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut peer = BufReader::new(socket);
                let mut line = String::new();
                peer.read_line(&mut line).unwrap();
                let login: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(login["params"]["login"], crate::miner::DEV_ADDRESS);
                let response = json!({"id":1,"result":{"id":format!("session-{number}"),
                    "extensions":["algo"], "job":{"job_id":"same-id", "blob":"00".repeat(76),
                    "seed_hash":"00".repeat(32), "target":"ffffffff", "height":100}}});
                writeln!(peer.get_mut(), "{response}").unwrap();
                line.clear();
                peer.read_line(&mut line).unwrap();
                let share: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(share["method"], "submit");
                assert_eq!(share["params"]["id"], format!("session-{number}"));
                assert_eq!(share["params"]["nonce"], hex::encode(number.to_le_bytes()));
                assert_eq!(share["params"]["algo"], "rx/0");
                writeln!(
                    peer.get_mut(),
                    "{}",
                    json!({"id":share["id"],"error":null,"result":{"status":"OK"}})
                )
                .unwrap();
                receiver.recv_timeout(Duration::from_secs(5)).unwrap();
                // Dropping the peer closes this connection; the client may
                // already have shut it down during the final fixture cleanup.
            }));
        }
        let backup = pools[1].address.url.clone();
        let control = Control::new(Arc::new(AtomicBool::new(false)));
        let mut client = Client::start_developer(pools, control.clone()).unwrap();
        await_condition(|| client.state.connected.load(Ordering::Acquire));
        let old = client.state.job.load_full().unwrap();
        client.submitter.submit(&old, 1, [0; 32]);
        await_condition(|| client.state.accepted.load(Ordering::Relaxed) == 1);
        releases[0].send(()).unwrap();
        await_condition(|| {
            client
                .state
                .job
                .load_full()
                .is_some_and(|job| job.session != old.session)
        });
        let current = client.state.job.load_full().unwrap();
        let mut older_height = (*current).clone();
        older_height.height -= 1;
        client.submitter.submit(&old, 99, [0; 32]);
        client.submitter.submit(&older_height, 98, [0; 32]);
        client.submitter.submit(&current, 2, [0; 32]);
        await_condition(|| client.state.accepted.load(Ordering::Relaxed) == 2);
        assert_eq!(client.state.dropped.load(Ordering::Relaxed), 2);
        assert_eq!(client.state.rejected.load(Ordering::Relaxed), 0);
        assert_eq!(*client.state.endpoint.lock().unwrap(), backup);
        assert!(!control.stopped());
        client.stop();
        releases[1].send(()).unwrap();
        for server in servers {
            server.join().unwrap();
        }
    }

    #[test]
    fn developer_recovers_after_every_endpoint_fails_repeatedly() {
        use std::io::{BufRead, BufReader};

        let listeners: Vec<_> = (0..2)
            .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        let pools = listeners
            .iter()
            .map(|listener| {
                let address = listener.local_addr().unwrap().to_string();
                let mut pool = Options::from_cli(
                    Cli::try_parse_from(["rxminer", "-o", &address, "-u", "test", "--no-proxy"])
                        .unwrap(),
                )
                .unwrap()
                .pool
                .unwrap();
                pool.retry_pause = 0;
                pool
            })
            .collect();
        let (release, released) = mpsc::channel();
        let server = thread::spawn(move || {
            for listener in &listeners {
                listener.set_nonblocking(true).unwrap();
            }
            // Fail two complete rounds, then allow the first endpoint to recover.
            for attempt in 0..5 {
                let listener = &listeners[attempt % listeners.len()];
                let mut socket = None;
                await_condition(|| match listener.accept() {
                    Ok((peer, _)) => {
                        socket = Some(peer);
                        true
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
                    Err(e) => panic!("accept: {e}"),
                });
                let socket = socket.unwrap();
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut peer = BufReader::new(socket);
                let mut line = String::new();
                peer.read_line(&mut line).unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&line).unwrap()["method"],
                    "login"
                );
                if attempt == 4 {
                    writeln!(
                        peer.get_mut(),
                        "{}",
                        json!({"id":1,"result":{"id":"recovered",
                        "job":{"job_id":"job", "blob":"00".repeat(76),
                        "seed_hash":"00".repeat(32), "target":"ffffffff"}}})
                    )
                    .unwrap();
                    released.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            }
        });
        let control = Control::new(Arc::new(AtomicBool::new(false)));
        let mut client = Client::start_developer(pools, control.clone()).unwrap();
        await_condition(|| client.state.connected.load(Ordering::Acquire));
        assert!(!control.stopped());
        assert!(control.error().is_none());
        assert_eq!(client.state.job.load_full().unwrap().session, 5);
        client.stop();
        release.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn bitcoin_stratum_subscribes_reassembles_work_and_submits() {
        use std::io::{BufRead, BufReader};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let options = Options::from_cli(Cli::parse_from([
            "rxminer",
            "-o",
            &listener.local_addr().unwrap().to_string(),
            "-u",
            "test-wallet",
            "-a",
            "rx/north",
            "--no-proxy",
        ]))
        .unwrap();
        let control = Control::new(Arc::new(AtomicBool::new(false)));
        let mut client = Client::start(options.pool.unwrap(), false, control).unwrap();
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut peer = BufReader::new(socket);
        let read = |peer: &mut BufReader<TcpStream>| -> Value {
            let mut line = String::new();
            peer.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        };

        let subscribe = read(&mut peer);
        assert_eq!(subscribe["method"], "mining.subscribe");
        writeln!(
            peer.get_mut(),
            "{}",
            json!({"id":subscribe["id"],"result":[[],"0102",3]})
        )
        .unwrap();
        let authorize = read(&mut peer);
        assert_eq!(authorize["method"], "mining.authorize");
        assert_eq!(authorize["params"][0], "test-wallet");

        // IronPool may send jobs and seed notifications before the auth response.
        writeln!(
            peer.get_mut(),
            "{}",
            json!({"id":null,"method":"mining.set_difficulty","params":[0.0001]})
        )
        .unwrap();
        writeln!(peer.get_mut(), "{}", json!({"id":null,"method":"mining.notify","params":[
            "job", "01020304".repeat(8), "00", "ff", [], "20000000", "1e00ffff", "01020304", true
        ]})).unwrap();
        writeln!(
            peer.get_mut(),
            "{}",
            json!({"id":null,"method":"mining.set_randomx_seed","params":[
                format!("01{}", "00".repeat(31)), 2048
            ]})
        )
        .unwrap();
        writeln!(
            peer.get_mut(),
            "{}",
            json!({"id":authorize["id"],"result":true})
        )
        .unwrap();

        await_condition(|| client.state.connected.load(Ordering::Acquire));
        let job = client.state.job.load_full().unwrap();
        assert_eq!(job.seed[31], 1);
        assert_eq!(
            hex::encode(&job.blob),
            concat!(
                "000000200403020104030201040302010403020104030201040302010403020104030201",
                "2fb2f1f105489116f37c90cab7de4994f496ac77976a120a2a7811ac09ca51f4",
                "04030201ffff001e00000000"
            )
        );
        assert!(!job.is_benchmark());
        assert!(job.accepts(&[0; 32]));
        assert!(!job.accepts(&[0xff; 32]));

        client.submitter.submit(&job, 0x00abcdef, [0; 32]);
        let share = read(&mut peer);
        assert_eq!(share["method"], "mining.submit");
        assert_eq!(
            share["params"],
            json!(["test-wallet", "job", "000000", "01020304", "00abcdef"])
        );
        writeln!(
            peer.get_mut(),
            "{}",
            json!({"id":share["id"],"result":true})
        )
        .unwrap();
        await_condition(|| client.state.accepted.load(Ordering::Relaxed) == 1);
        client.submitter.submit(&job, 1, [0; 32]);
        let share = read(&mut peer);
        writeln!(
            peer.get_mut(),
            "{}",
            json!({"id":share["id"],"result":false})
        )
        .unwrap();
        await_condition(|| client.state.rejected.load(Ordering::Relaxed) == 1);

        // A clean job invalidates the old extranonce and nonce context.
        writeln!(peer.get_mut(), "{}", json!({"id":null,"method":"mining.notify","params":[
            "job2", "11111111".repeat(8), "00", "ff", [], "20000000", "1e00ffff", "01020304", true,
            format!("02{}", "00".repeat(31))
        ]})).unwrap();
        await_condition(|| {
            client
                .state
                .job
                .load()
                .as_ref()
                .is_some_and(|new| new.id != job.id)
        });
        assert_eq!(client.state.job.load().as_ref().unwrap().seed[0], 2);
        client.submitter.submit(&job, 2, [0; 32]);
        await_condition(|| client.state.dropped.load(Ordering::Relaxed) == 1);
        client.stop();
    }

    #[test]
    fn negotiated_extensions_control_submits_and_idle_keepalives() {
        let state = ClientState::default();
        let mut login = None;
        let mut activity = SessionActivity::new(Instant::now());
        let options = Options::from_cli(
            Cli::try_parse_from([
                "rxminer",
                "-o",
                "localhost:3333",
                "-u",
                "test",
                "--no-proxy",
            ])
            .unwrap(),
        )
        .unwrap();
        let mut pool = options.pool.unwrap();
        let share = Share {
            algorithm: Algorithm::Monero,
            job_id: "job".into(),
            session: 1,
            height: 0,
            nonce: 0xab123456,
            result: [0x12; 32],
            randomx_hash: None,
            queued_at: Instant::now(),
        };
        // A reconnect to a server without extensions must clear the old capabilities.
        for extensions in [json!(["algo", "nicehash", "keepalive"]), json!([])] {
            let advertised = !extensions.as_array().unwrap().is_empty();
            handle_message(json!({"id":1,"result":{"id":"session", "extensions":extensions,
                "job":{"job_id":"job", "blob":"00".repeat(76), "seed_hash":"00".repeat(32), "target":"ffffffff"}}}),
                (false, false, Algorithm::Monero), 1, &state, &mut login, &mut activity).unwrap();
            let request = share_request(2, "session", &share, &state);
            assert_eq!(request["params"]["nonce"], "563412ab");
            assert_eq!(request["params"].get("algo").is_some(), advertised);
            if advertised {
                assert_eq!(request["params"]["algo"], "rx/0");
            }
            assert_eq!(state.job.load_full().unwrap().nicehash, advertised);
            pool.keepalive_auto = true;
            pool.keepalive = 0;
            assert_eq!(
                keepalive_interval(&pool, &state),
                if advertised { 60 } else { 0 }
            );
            pool.keepalive_auto = false;
            assert_eq!(keepalive_interval(&pool, &state), 0);
            pool.keepalive = 7;
            assert_eq!(keepalive_interval(&pool, &state), 7);
        }
    }

    #[test]
    fn stop_racing_socket_registration_never_leaves_a_live_socket() {
        for _ in 0..64 {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let stop = ConnectionStop::default();
            let barrier = Barrier::new(2);
            thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    let _ = stop.register(&stream);
                });
                barrier.wait();
                stop.stop();
            });
            // If stop won the race, registration must reject and the caller's
            // stream is dropped; otherwise shutdown wakes all socket clones.
            drop(stream);
            assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
        }
    }

    #[test]
    fn stop_interrupts_stalled_tls_and_proxy_handshakes() {
        for proxy in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let pool = format!("stratum+ssl://{address}");
            let proxy_url = format!("http://{address}");
            let mut args = vec!["rxminer", "-o", &pool, "-u", "test", "--no-proxy"];
            if proxy {
                args.extend(["--proxy", &proxy_url]);
            }
            let options = Options::from_cli(Cli::try_parse_from(args).unwrap()).unwrap();
            let control = Control::new(Arc::new(AtomicBool::new(false)));
            let mut client = Client::start(options.pool.unwrap(), false, control).unwrap();
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            assert!(peer.read(&mut [0; 1024]).unwrap() > 0); // handshake began
            let start = Instant::now();
            client.stop();
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "shutdown stalled (proxy={proxy}): {:?}",
                start.elapsed()
            );
            assert!(!client.state.connected.load(Ordering::Acquire));
        }
    }

    #[test]
    fn rejected_login_and_submit_responses() {
        let state = ClientState::default();
        let mut login = None;
        let now = Instant::now();
        let mut activity = SessionActivity::new(now);
        activity
            .pending
            .extend([(2, pending_share(now)), (3, pending_share(now))]);
        assert!(handle_message(
            json!({"id":1,"error":{"message":"denied"}}),
            (true, false, Algorithm::Monero),
            1,
            &state,
            &mut login,
            &mut activity
        )
        .is_err());
        handle_message(
            json!({"id":2,"error":{"message":"stale"}}),
            (false, false, Algorithm::Monero),
            1,
            &state,
            &mut login,
            &mut activity,
        )
        .unwrap();
        handle_message(
            json!({"id":3,"error":null,"result":{"status":"OK"}}),
            (false, false, Algorithm::Monero),
            1,
            &state,
            &mut login,
            &mut activity,
        )
        .unwrap();
        assert_eq!(state.rejected.load(Ordering::Relaxed), 1);
        assert_eq!(state.accepted.load(Ordering::Relaxed), 1);
        assert!(activity.pending.is_empty());
    }

    #[test]
    fn newer_pool_messages_do_not_extend_an_unanswered_share_deadline() {
        let start = Instant::now();
        let mut activity = SessionActivity::new(start);
        let newer = start + SHARE_REPLY_TIMEOUT - Duration::from_secs(1);
        activity
            .pending
            .extend([(2, pending_share(start)), (3, pending_share(newer))]);
        activity.last_message = newer;
        assert!(activity.check(newer, 0).is_ok());
        let deadline = start + SHARE_REPLY_TIMEOUT;
        let error = activity.check(deadline, 0).unwrap_err();
        assert!(error.to_string().contains("share request 2"));
        activity.pending.remove(&2);
        assert!(activity.check(deadline, 0).is_ok());
    }

    #[test]
    fn silent_pool_expires_even_without_shares() {
        let start = Instant::now();
        let activity = SessionActivity::new(start);
        let deadline = start + SESSION_IDLE_TIMEOUT;
        assert!(activity
            .check(deadline - Duration::from_secs(1), 60)
            .is_ok());
        let error = activity.check(deadline, 60).unwrap_err();
        assert!(error.to_string().contains("no Stratum messages"));
        let long_keepalive = SESSION_IDLE_TIMEOUT.as_secs() * 2;
        assert!(activity.check(deadline, long_keepalive).is_ok());
    }

    #[test]
    fn keepalive_requires_a_matching_reply_and_does_not_count_as_a_share() {
        let state = ClientState::default();
        let mut login = Some("session".into());
        let now = Instant::now();
        let mut activity = SessionActivity::new(now);
        activity.keepalive_request = Some((2, now));
        activity.pending.insert(3, pending_share(now));

        handle_message(
            json!({"id":3,"result":{"status":"OK"}}),
            (false, false, Algorithm::Monero),
            1,
            &state,
            &mut login,
            &mut activity,
        )
        .unwrap();
        let deadline = now + KEEPALIVE_REPLY_TIMEOUT;
        assert!(activity
            .check(deadline, 60)
            .unwrap_err()
            .to_string()
            .contains("keepalive request 2"));
        handle_message(
            json!({"id":2,"result":{"status":"KEEPALIVED"}}),
            (false, false, Algorithm::Monero),
            1,
            &state,
            &mut login,
            &mut activity,
        )
        .unwrap();
        assert!(activity.check(deadline, 60).is_ok());
        assert!(activity.keepalive_request.is_none());
        assert!(!activity.keepalive_rejected);
        assert_eq!(state.accepted.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn explicit_keepalive_rejection_preserves_the_session() {
        let state = ClientState::default();
        let mut login = Some("session".into());
        let now = Instant::now();
        let mut activity = SessionActivity::new(now);
        activity.keepalive_request = Some((2, now));
        handle_message(
            json!({"id":2,"error":{"code":-32601,"message":"method not found"}}),
            (false, false, Algorithm::Monero),
            1,
            &state,
            &mut login,
            &mut activity,
        )
        .unwrap();
        assert!(activity.keepalive_request.is_none());
        assert!(activity.keepalive_rejected);
        assert!(activity.check(now + KEEPALIVE_REPLY_TIMEOUT, 0).is_ok());
        assert_eq!(state.rejected.load(Ordering::Relaxed), 0);
    }
}
