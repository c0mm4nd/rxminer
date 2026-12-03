# RxMiner v0.3.0-rc.2

This release candidate expands RandomX pool support and routes all developer
fees through Monero.

## Pool algorithms

Both the Rust and C++ backends support the following new variants. Select a
variant with `--algo` or the pool's `algo` setting.

| Algorithm | Coin | Stratum protocol |
| --- | --- | --- |
| `rx/2` | Zycord and standard RandomX v2 | XMRig |
| `rx/opca` | Opacra | XMRig |
| `rx/grox` | Grox | XMRig |
| `rx/pbc` | Privacy Bank Chain | XMRig |
| `rx/pp` | PoolPayCoin | XMRig |
| `rx/kad` | Kadikama | XMRig |
| `rx/2b` | ConnectCoin | Bitcoin Stratum with a per-job RandomX seed |
| `rx/scash` | Satoshi Cash | Bitcoin Stratum |
| `rx/north` | TrueNorth | Bitcoin Stratum with an inline or separate RandomX seed |

Monero (`rx/0`) and Zecnero (`rx/zecnero2`) are also supported. Independent
connections and per-pool job layouts keep user shares on the selected pool.

## Developer fee

- Fee windows always mine Monero (`rx/0`) on the built-in pools to the existing
  XMR address. Non-Monero algorithms allocate 0.9% of mining time to these
  windows. Monero keeps its existing rate below 1%.
- Switching can rebuild the dataset when the seed or cache salt changes.
  Workers resume from the previous nonce when returning to an unchanged job.
- When a developer job is unavailable, workers continue with the user's job.
  The HTTP summary shows the active fee phase, payout address and developer
  connection.

## Stratum recovery

This candidate includes the response timeouts and recovery from the first
candidate. Unanswered shares or heartbeats and idle connections trigger a
reconnect. Jobs for an expired session or template are dropped from the queue.
The speed log and HTTP API distinguish unconfirmed and dropped shares from
explicit rejections.

## Packages

Archives use the name `rxminer-v0.3.0-rc.2-<platform>-<rust|cpp>.<tar.gz|zip>`.
The tagged release workflow builds Linux x86-64, ARM64 and RV64, macOS Intel and
Apple Silicon, and Windows x64. It verifies the full matrix before creating a
GitHub release draft with build metadata, SHA-256 sidecars and `SHA256SUMS`.
