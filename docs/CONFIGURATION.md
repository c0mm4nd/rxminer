# Configuration

Local Rust migration: x86-64, ARM64 and Linux RV64 use Rust JITs by default.
`randomx.jit: false` selects the interpreter; `randomx.secure: true` requests
strict JIT write protection. Hardware AES and cache kernels are selected at
runtime. Page preferences, Linux THP policy and scratchpad pooling are active.
See [RandomX status](RANDOMX.md) for the validation scope.

RxMiner uses familiar `pools`, `cpu`, `randomx`, `http`, and logging options.
CLI values override JSON. Start from [config.example.json](../config.example.json)
and validate with `rxminer -c config.json --dry-run`. Validation does not connect
to pools, allocate datasets, or write MSRs. TLS server certificates are checked
when configured. Mining defaults to Monero `rx/0`. See the
[available pool algorithms](../README.md#pool-algorithms) and
[platform support](PLATFORMS.md).

Option names follow the [CLI reference](https://xmrig.com/docs/miner/command-line-options)
and [CPU configuration reference](https://xmrig.com/docs/miner/config/cpu).
Unsupported settings are rejected; accepting a configuration does not imply
identical automatic CPU selection or identical API responses in other miners.

## Pools and networking

| CLI | JSON | Behavior |
| --- | --- | --- |
| `-o`, `--url` | `pools[].url` | Host:port or Stratum URL; default port 3333 |
| `-a`, `--algo` | `pools[].algo` | [Pool algorithm](../README.md#pool-algorithms), defaults to `rx/0` (alias `rx`) |
| `--coin` | `pools[].coin` | `monero`, `zecnero`, `zycord`, `opacra`, `grox`, `pbcchain`, `poolpaycoin`, `scash`, `connectcoin`, `kadikama`, or `truenorth` |
| `-u`, `--user` | `pools[].user` | Username or wallet |
| `-p`, `--pass` | `pools[].pass` | Password; default `x` |
| `-O`, `--userpass` | User and password | `USER:PASS`; excludes separate `-u`/`-p` |
| `--rig-id` | `pools[].rig-id` | Optional worker identifier |
| `--tls` | `pools[].tls` | TLS to the pool |
| `--tls-fingerprint` | `pools[].tls-fingerprint` | SHA-256 certificate pin |
| `-x`, `--proxy` | `pools[].socks5` | SOCKS5; bare host:port uses remote DNS |
| `--nicehash` | `pools[].nicehash` | Preserve the nonce prefix and enumerate the lower 24 bits |
| `-k`, `--keepalive` | `pools[].keepalive` | Omitted/`null`: every 60 seconds if the server advertises keepalive; `true` forces 60 seconds; JSON also accepts seconds; `false`/`0` disables |
| `-r`, `--retries` | `retries` | Attempts before switching pools; default 5 |
| `-R`, `--retry-pause` | `retry-pause` | Seconds between attempts; default 5 |
| `--user-agent` | `user-agent` | Login agent string |

The first enabled pool is primary; other enabled entries are backups. All
workers and connections stop before another user pool starts.
User pools cycle indefinitely, including when only one is configured. Developer
endpoints also retry indefinitely, rotating after each failed connection with a
one-second pause. A missing user job pauses mining and the fee clock.
If the developer job is unavailable, workers keep mining the user's job.
For Monero user jobs, the developer pool must also have the same seed.
Missed developer time is skipped. TLS verification remains in
effect during retries; connection errors are logged rather than terminating
the miner after a temporary outage.
NiceHash support can also be negotiated by the login response.
Share submissions include the job's `algo` when the server advertises the `algo`
extension. Negotiated capabilities are reset on reconnect.

The developer pool always mines Monero (`rx/0`) to the built-in XMR address.
Other algorithms use a 0.9% fee window and switch to the Monero pool's seed
during that window. Switching can rebuild the RandomX dataset if the seed or
cache salt changes. Dataset build time is excluded from the fee interval.
The HTTP summary reports the fee address and the current developer connection.

When keepalive is enabled, RxMiner sends `keepalived` over the pool connection
and waits up to 15 seconds for a reply with the same request ID. An unanswered
heartbeat triggers a reconnect. If the pool explicitly rejects the request,
RxMiner disables keepalive for that session and continues checking for share
replies and Stratum activity.

An unanswered share submission expires the connection after 30 seconds. A
connection also expires after 120 seconds without a Stratum message, or after
the configured keepalive interval plus 30 seconds if that is longer. Mining
pauses while the user pool reconnects using its configured transport.

RxMiner handles incoming job updates before sending queued shares. After a
known height changes, queued shares for the previous height are discarded
locally. Rejection logs show time spent in the local share queue and time spent
waiting for the pool reply.

### Automatic recovery

Pool mining runs under a built-in Rust foreground supervisor by default. The
foreground process manages one mining child; no shell loop or extra daemon flag
is needed. Both processes use the supplied configuration and proxy settings.
Retrying a failed proxy never switches the miner to a direct connection.

Initialization failures and worker errors/panics trigger cleanup and
reconstruction of the mining session. Repeated
failures wait 5, 10, 20, 40, then at most 60 seconds between attempts. The delay
resets after a session has lasted 60 seconds. Old workers, datasets and connection
threads are released before another session starts.

If the mining child aborts, crashes in native code, or is killed by the OS, the
foreground supervisor starts a fresh child with the same bounded retry delay.
Ctrl+C, SIGTERM and an authenticated API `stop` remain intentional shutdowns.
Stopping only the parent also stops and reaps its child; a child that does not
respond within 30 seconds is terminated. Losing the parent control pipe requests
child shutdown. The supervisor itself must remain running to restart a child.

`--background` remains an explicit opt-in. Help, configuration validation and
finite benchmarks retain their normal completion/error exit statuses; benchmark
checksum failures are not retried or hidden.

### Stratum proxies

Use `pools[].url` (or `-o`) for xmrig-proxy or P2Pool. `--proxy` is a
SOCKS5/HTTP CONNECT transport setting, not a Stratum proxy address.

xmrig-proxy's NiceHash and Simple modes, and P2Pool, use their own configured
payout wallet. Changing a miner login wallet does not change that payout.

Existing configurations with `keepalive: false` still disable heartbeats.
Use `null` for negotiation or `true` to enable them explicitly for the user pool.

`dns.ip_version` accepts 0 (both), 4 or 6; `dns.ttl` caches successful local
lookups for that many seconds (default 30, zero disables caching). A bounded
resolver worker allows callers to stop while a system lookup is pending.
SOCKS5h and HTTP CONNECT leave target-name resolution to the proxy.

`--no-proxy` disables environment proxy discovery. Explicit proxy settings take
precedence. `--proxy http://...` supports HTTP CONNECT. `--tls-verify`, `--tls-ca`
and matching pool fields are client-trust extensions. The root `tls` section
configures the API server, separately from pool TLS.

## CPU and memory

| CLI | JSON | Behavior |
| --- | --- | --- |
| `-t`, `--threads` | `cpu.rx` profile | Explicit worker count; zero selects automatically |
| `--cpu-affinity` | Profile affinity | Decimal or hexadecimal CPU mask |
| `--cpu-max-threads-hint` | `cpu.max-threads-hint` | Percentage hint for automatic selection |
| `--cpu-priority` | `cpu.priority` | 0..5; priorities above 2 require scheduling privileges |
| `--cpu-no-yield` | `cpu.yield: false` | Disable the default batch-scheduling preference |
| `--no-huge-pages` | `cpu.huge-pages: false` | Disable reserved 2 MiB scratchpad/dataset pages |
| `--hugepage-size 2048` | `cpu.huge-pages: 2048` | Explicit page size in KiB |
| `--huge-pages-jit` | `cpu.huge-pages-jit` | Request reserved pages for JIT buffers |
| `--randomx-1gb-pages` | `randomx.1gb-pages` | Request 1 GiB dataset pages; fall back to smaller pages |
| `--randomx-mode` | `randomx.mode` | `fast`: dataset; `light`: shared cache; `auto`: dataset with memory fallback |
| `--randomx-init` | `randomx.init` | Initialization threads per dataset; -1/0 selects automatically |
| `--randomx-no-numa` | `randomx.numa: false` | Share one dataset/cache |
| `--argon2-impl` | `cpu.argon2-impl` | `auto`, `x86_64`, `SSSE3`, `AVX2`; CPU support is checked |

`cpu.hw-aes` is `null` for detection or a boolean override. AES-NI on x86-64
and ARMv8 AES on ARM64 work in both the interpreter and JIT. A forced hardware
backend is rejected when unavailable. `cpu.argon2-impl` accepts `auto`, `x86_64`
(the scalar kernel), `SSSE3` and `AVX2`; the latter two require x86-64 CPU support.
Auto prefers AVX2, then SSSE3, then scalar. `randomx.init-avx2: 1` still denotes
an unimplemented dataset initializer in the retained C++ fork and is rejected.

`randomx.jit` defaults to `true` on supported JIT platforms. Set it to `false`
to select the interpreter independently of full/light and software/hardware AES.
`randomx.secure` defaults to `false`; enabling it selects a single RW/RX code
mapping on Linux x86-64/ARM64. Windows and RV64 always use single RW/RX mappings.
Apple Silicon uses MAP_JIT and per-thread write protection. Linux x86-64/ARM64
normally use separate RW and RX aliases; neither alias is writable and executable.

`cpu.huge-pages` requests reserved 2 MiB pages for cache, dataset and scratchpads.
`randomx.1gb-pages` requests 1 GiB dataset pages on Linux. Failed page reservations
fall back to smaller pages; status reports the actual allocation. `cpu.thp`
controls Linux MADV_HUGEPAGE/MADV_NOHUGEPAGE on ordinary mappings and does not
modify system-wide kernel settings. With THP enabled, both backends also try
to promote initialized datasets, retained light-mode caches and scratchpads
before mining. All worker scratchpads are prepared first, so dataset promotion
cannot consume the huge pages needed by these hotter buffers. Full mode also
releases its temporary cache before promoting the dataset. Promotion runs on the configured NUMA node, in 32 MiB chunks (or one
native huge page when larger), with cancellation checks; two failed chunks stop that allocation's attempt.
Unsupported kernels or allocation failures keep ordinary pages usable. This
may increase initialization time, and cannot guarantee full THP coverage.
`RXM_COLLAPSE=0` disables synchronous promotion while retaining THP advice;
`RXM_DEBUG` logs promotion errors. `RXM_THP=0` disables THP before any explicit
policy is set; miner configuration takes precedence over `RXM_THP`.
`--no-thp` disables both THP advice and synchronous promotion.
`cpu.memory-pool` retains idle scratchpads
up to the configured capacity, separated by NUMA node and page type; resetting
the policy releases idle pages. `cpu.huge-pages-jit` requests reserved code pages
where supported; Apple Silicon retains its OS-managed MAP_JIT allocation.

`randomx.scratchpad_prefetch_mode` selects 0 (none), 1 (T0), 2 (NTA), or 3 (load)
on x86-64. Other architectures retain their native template policy and accept
only the default value 1.

Profiles use the selected algorithm name as the CPU key, such as `cpu["rx/0"]` or `cpu["rx/grox"]`,
then fall back to `cpu.rx` and `cpu["*"]`. Entries can be
CPU IDs (`-1` means unbound), `[1, CPU_ID]` pairs, or an object containing
`threads`, `intensity: 1` and `affinity`. Profile names can reference other profiles:

```json
{"cpu":{"rx":"small","small":[-1,-1]}}
```

Unknown references and cycles fail validation. Explicit CPU IDs must be in the
process's allowed set. `-t N` overrides the profile with N unbound workers unless
an affinity mask is supplied. `--smt`/`cpu.smt` and `--no-thp`/`cpu.thp` remain
extensions. `--no-numa` is an alias for `--randomx-no-numa`.

## MSRs

MSR writes are opt-in: `randomx.wrmsr` defaults to false. `true` selects a known
CPU preset; unsupported CPU models require explicit register definitions.
Intel also accepts a numeric prefetch value from 0 to 15. Custom entries use
`"register:value[:mask]"`, with decimal or hexadecimal integers. Register
presets follow the [MSR reference](https://xmrig.com/docs/miner/randomx-optimization-guide/msr).

`randomx.rdmsr` defaults to true and restores original values after workers
stop. False explicitly leaves successful changes applied. Partial setup failures
always roll back. RxMiner takes an exclusive process lock and snapshots all
selected CPUs before writing; device access must already be available.
It does not load kernel modules. Forced process termination cannot run cleanup.

## Runtime and output

`autosave` defaults to true and writes a generated CPU profile to the file passed
with `-c`. `watch` defaults to true; `--no-watch` disables it. Writes are atomic.
Reload first validates the configuration and CPU IDs, then stops and joins old
workers before starting replacements. Invalid edits keep the old configuration.
Changing background mode requires a process restart.

`-B`/`--background`, `-l`/`--log-file`, `-S`/`--syslog`, `--no-color`, and
`--verbose` map to `background`, `log-file`, `syslog`, `colors`, and `verbose`.
Log files append; syslog uses the local Unix socket.
`print-time` controls speed output; `health-print-time` controls available-memory
and worker-count output. Both default to 60 seconds; zero disables periodic output.
`pause-on-battery`/`--pause-on-battery` pauses mining when Linux reports a
discharging battery without an online external power supply. Pauses preserve
nonce progress.

## HTTP API

Enable with `http.enabled` plus a nonzero `http.port`, or `--http-port`.
`--http-host` and `--http-access-token` override the corresponding fields.
Tokens use `Authorization: Bearer TOKEN`. Authentication covers every endpoint.

Read-only endpoints: `/`, `/summary`, `/hashrates`, `/shares`. `/1/summary` and
`/2/summary` expose common summary fields and a three-window hashrate array;
they do not implement the entire external API schema.

The speed log and native share counters include `unconfirmed` for submissions
that were waiting for a reply when the connection ended and `dropped` for shares
whose submission was skipped or failed locally. `rejected` counts pool replies
that explicitly reject a share.

`http.restricted: false` requires a token and enables:

- `POST /json_rpc`: `pause`, `resume`, `stop`. Pause/resume apply to mining.
- `GET /1/config` or `/2/config`: read the source configuration, including secrets.
- `PUT /1/config` or `/2/config`: validate and atomically save the replacement;
  restart workers even when file watching is disabled. Requires `-c`.

Root `tls` accepts `enabled`, `cert`, `cert_key`, `protocols`, `ciphers`,
`ciphersuites`, and `dhparam`. Certificates and keys use PEM. Allowed protocols
are `TLSv1.2` and/or `TLSv1.3`, separated by spaces. TLS is provided by rustls.
Keys must be unencrypted PKCS#8, PKCS#1 (RSA), or SEC1 (EC) PEM keys matching
the leaf certificate; certificate chains are leaf-first.

`ciphers` selects TLS 1.2 suites with colon-separated explicit IANA names or
OpenSSL-style ECDHE names, such as `ECDHE-RSA-AES128-GCM-SHA256`.
Supported suites use ECDHE with RSA or ECDSA authentication and AES-128-GCM,
AES-256-GCM or ChaCha20-Poly1305. `ciphersuites` selects TLS 1.3 suites from
`TLS_AES_128_GCM_SHA256`, `TLS_AES_256_GCM_SHA384` and
`TLS_CHACHA20_POLY1305_SHA256`, also separated by colons. Omit these fields
to use provider defaults. OpenSSL cipher expressions such as `HIGH:!aNULL`
are rejected. Custom finite-field `dhparam` is unsupported and must be omitted
or null; key exchange uses the provider's ECDHE groups.

Client verification uses the platform root store (`SSL_CERT_FILE` and
`SSL_CERT_DIR` override native loading), plus any `--tls-ca` bundle. A configured
fingerprint must match the leaf certificate even when CA/hostname validation
is also enabled. All modes verify TLS handshake signatures.
API requests have bounded headers, bodies and read deadlines; ambiguous framing
is rejected. TLS handshakes are cancellable and have an overall deadline.

## Offline benchmarks

`--bench 250K`, `500K`, or `1M`..`10M` runs an exact hash count. JSON uses
`benchmark.size`. `--seed`/`benchmark.seed` takes a 32-byte hex seed.
`--hash`/`benchmark.hash` verifies a 16-digit hexadecimal checksum: the XOR of
the first little-endian 64-bit word of every hash. It is independent of worker
count for a fixed input and seed. RxMiner uses its own benchmark input; checksums
are not interchangeable with other miners' benchmark results.

`--benchmark-seconds N` (legacy `--benchmark N`) and `benchmark.seconds` run a
timed test; checksum verification requires an exact-count test. Benchmarks have
no pool connection. Online `submit` and remote-ID `verify`
options are removed, with no calls to an external benchmark service.
Use `--algo` or `benchmark.algo` to benchmark a specific algorithm.

## Remaining implementation work

These features are still unavailable and must not be treated as implemented:

- GPU backends and Windows ARM64 validation.
- Non-Linux NUMA placement and Windows multi-group CPU discovery; see [platform support](PLATFORMS.md).
- Daemon RPC mining and self-select/origin submission.
- Cache QoS, named assembly kernels, and SSE2/XOP/AVX-512 Argon2 kernels.
- AVX2 dataset initialization (`randomx.init-avx2: 1`); selecting an AVX2 Argon2
  cache kernel is a different setting. Values -1/0 retain the current initializer.
- Activity-based pausing and the complete external HTTP API schema.
