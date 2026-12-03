# RxMiner v0.3.0-rc.1

The first v0.3.0 release candidate adds Zecnero mining and improves recovery
when a Stratum server stops replying.

## Zecnero mining

- Select Zecnero with `--algo rx/zecnero2`, `--coin zecnero`, or
  `"algo": "rx/zecnero2"` in the pool configuration. Both Rust and C++ support
  full and light memory modes and offline benchmarks. Monero uses `rx/0` by
  default.
- Zecnero uses RandomX v2 with its own cache salt and block header layout.
  The miner submits the share commitment and the raw RandomX hash.
- Zecnero schedules 0.9% of mining time for the developer fee through a separate
  login at the active pool. The HTTP summary shows the fee payout address and
  connection. If the fee session has no compatible job, mining continues on the
  user's job.

## Stratum recovery

- Reconnect when the pool leaves a share or heartbeat unanswered or the
  Stratum session becomes idle. A pool that explicitly rejects keepalives can
  continue serving jobs and accepting shares.
- Read job updates before sending queued shares and discard work for a known
  previous height or session. The speed log and HTTP API now report
  `unconfirmed` and `dropped` separately from explicit pool rejections.

## Packages

Archives use the name `rxminer-v0.3.0-rc.1-<platform>-<rust|cpp>.<tar.gz|zip>`.
The release workflow builds both backends for Linux x86-64, ARM64 and RV64,
macOS Intel and Apple Silicon, and Windows x64. The verified draft includes
build identity metadata, SHA-256 sidecars and a combined `SHA256SUMS` file.
