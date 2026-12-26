# cratecrew

cratecrew is a distributed compiler for Rust, for people who want to build on their own machines. You run `cargo` as usual on one computer, and each `rustc` call goes to whichever machine on your network has room for it, with one shared cache behind all of them.

It's a fork of [shardc](https://github.com/cetra-ai/shardc) by SEBASTIENCS, who designed it and wrote nearly all of the code. This project isn't affiliated with or endorsed by them. If you want the hosted service, macOS workers or support, use the original.

## Why I forked it

I build a large Rust workspace across a few desktops and laptops that people are also using. The original places jobs by free CPU cores, and my machines kept running out of memory long before they ran out of cores. I also hit a few cases where a remote build gave a different result than a local one. I fixed those for myself, and this is where the fixes live.

## What's different

- **Jobs are placed by memory.** You give each worker a memory budget and list the crates you know are large. A crate only goes to a worker with enough room left, and it compiles locally if no worker has it.
- **Nothing waits for a machine that can't help.** A job only waits for an online worker that could actually take it.
- **Temporary worker paths are refused.** If a compiled library contains a path from the worker's job folder, the client throws it away and compiles that crate locally. Otherwise that path ends up in the shared cache, and tests in your next checkout can't find their files.
- **Early metadata and the final library come from the same compile.** If they don't match, the build stops with an error, and you don't get a library that breaks something later.
- **More crates recover on their own.** Macros that read your source tree and generated code with absolute paths are handled or retried locally.

## What to expect

- I only run it on x86_64 Linux. The macOS and Windows code from the original is still here, but I don't test it.
- Every push runs the test suite with Rust 1.99.1. A few tests fail there, and they fail on the original code too. They're listed in [`.github/known-failures.txt`](.github/known-failures.txt), and any other failure makes the run fail.
- My workers run without a sandbox, so a build job has the same access as the user running the worker. Only use that setup on machines and with code you trust.
- Give every cluster a token, and don't put the coordinator on the public internet.
- The settings, environment variables and config folder still use the `shardc` name, so an existing setup keeps working.

## Getting started

### Install a release

Releases are built for x86_64 Linux only. The installer checks the download against its SHA-256 checksum, puts `cratecrew` in `~/.local/bin`, and adds a small `cargo` shim to your `PATH` so that plain `cargo build` uses the cluster. Add `--no-shim` if you only want the binary.

```bash
curl -fsSL https://raw.githubusercontent.com/nomadsgalaxy/cratecrew/main/scripts/install.sh | sh
```

`cratecrew update` installs newer releases from this repository. If there's no matching release, it tells you to build from source.

### Build from source

You need a current stable Rust toolchain and `protoc`.

```bash
git clone https://github.com/nomadsgalaxy/cratecrew
cd cratecrew
cargo build --release --locked
install -Dm755 target/release/cratecrew ~/.local/bin/cratecrew
```

The repository uses SHA-256 object names, so you need Git 2.29 or newer to clone it.

### Set up a cluster

1. Put `cratecrew` on every machine, and make one token file that they all share. Copy it to each machine and keep it readable only by you.

   ```bash
   mkdir -p ~/.config/shardc
   (umask 077; openssl rand -hex 32 > ~/.config/shardc/token)
   ```

2. Start the coordinator on a machine that's always on. Use that machine's own address, so it doesn't listen on networks you didn't mean.

   ```bash
   cratecrew coordinator --listen 192.168.1.10:9876 --auth-token-file ~/.config/shardc/token
   ```

3. On every other machine, write `~/.config/shardc/config.toml`. The last line in each section allows the token over plain HTTP, which is only reasonable on a network you trust. Use TLS everywhere else (`--tls-cert` and `--tls-key` on the coordinator, and an `https://` address here).

   ```toml
   [client]
   coordinator_url = "http://192.168.1.10:9876"
   auth_token_file = "/home/you/.config/shardc/token"
   allow_insecure_http_token = true

   [worker]
   coordinator_url = "http://192.168.1.10:9876"
   auth_token_file = "/home/you/.config/shardc/token"
   allow_insecure_http_token = true
   ```

4. Start `cratecrew worker` on each machine that should compile. Workers need the same Rust toolchain as the machine that starts the build.

5. Run `cratecrew doctor` on the machine you build from. It checks the setup and tells you what's missing. Then run `cratecrew cargo build` in any Rust workspace.

### Place jobs by memory

Add this to the coordinator's `config.toml`. The names under `worker_memory_mb` are worker IDs, and all sizes are in MB.

```toml
[coordinator]
# What a crate is assumed to need if it isn't listed below
default_job_memory_mb = 512
# What one piece of a crate that is split across workers is assumed to need
codegen_piece_memory_mb = 1600
# Workers that take jobs when they have room, but that no job waits for
no_wait_workers = ["desk"]

# How much memory each worker may hand out. A worker that isn't listed has no limit.
[coordinator.worker_memory_mb]
desk = 8000
build-box = 48000

# The peak memory of your large crates. Add ":test" or ":clippy" for that kind of compile only.
[coordinator.crate_memory_mb]
my_large_crate = 6000
"my_large_crate:test" = 9000
```

## Coding agents

`cratecrew mcp` is a local MCP server for coding agents, and [`skills/cratecrew/SKILL.md`](skills/cratecrew/SKILL.md) is a matching skill. Add the server to your agent's MCP config:

```json
{
  "mcpServers": {
    "cratecrew": {
      "command": "cratecrew",
      "args": ["mcp"]
    }
  }
}
```

It has three tools: `shardc_status` shows the cluster's state, `shardc_cargo` runs cargo build, test, check, clippy, bench and doc commands with a time limit, and `shardc_doctor` runs the same checks as `cratecrew doctor`.

## Reference

<details>
<summary><strong>CLI Commands &amp; Flags</strong></summary>

<br />

```text
# Global flags (must appear before the subcommand)
--config <PATH>              Override config file path
--no-cache                   Bypass Action Cache reads and writes
--thin-target                Force thin local ./target stubs on
--no-thin-target             Force full local ./target materialization
--tls-ca-cert <PATH>         Custom TLS CA certificate for Coordinator
--auth-token-file <PATH>     Override auth token file path

# Developer & AI Agent
cratecrew login                 Save the coordinator address and token on this machine (--coordinator, --token-stdin, --json)
cratecrew doctor                Verify config, auth, toolchain, cluster, and cache (--fix, --json, -v)
cratecrew status                Show cluster readiness, burst CPUs, and cache hit rate (-v, --json)
cratecrew cargo <ARGS...>       Run cargo with remote compilation, C/C++ caching, and waterfalls
cratecrew wrap <RUSTC> <ARGS>   Explicit RUSTC_WRAPPER mode (auto-detected when invoked by Cargo)
cratecrew enable | disable      Toggle the passive cargo PATH shim (~/.shardc/shims/cargo)
cratecrew hydrate [PATH]        Hydrate thin-target stubs on demand (--why, --json)
cratecrew daemon [CMD]          Manage local daemon: status | stop | restart (--socket, --idle-timeout)
cratecrew mcp                   Start local stdio JSON-RPC 2.0 MCP server for AI coding agents
cratecrew init                  Inspect a Cargo workspace and optionally configure .cargo/config.toml
cratecrew whoami | usage        Show active account/tenant or CPU and cache quota usage
cratecrew update | uninstall    Install the latest release of this fork, or remove the binary and shim

# Self-Host & Cluster Operations
cratecrew coordinator           Run the coordinator (--listen, --data-dir, --tls-cert/key, --s3-bucket)
cratecrew worker                Run a Linux worker (--coordinator, --max-jobs, --auto-install-toolchains, --sandbox-mode)
cratecrew vmm-launcher          Privileged host daemon managing jailed Firecracker microVMs
cratecrew tenant | token        Manage multi-tenant accounts and scoped API tokens
cratecrew prewarm               Seed and manage the shared public crates.io cache
```

Run `cratecrew <command> --help` for the complete flag reference.

</details>

<details>
<summary><strong>Configuration (<code>config.toml</code>) &amp; Environment Variables</strong></summary>

<br />

cratecrew reads `$XDG_CONFIG_HOME/shardc/config.toml` (default `~/.config/shardc/config.toml`). Precedence order: **CLI flags > environment variables > config file > built-in defaults**.

The values below are the defaults, except for the addresses. Lines that start with `#` show optional settings.

```toml
# Optional unified base directory (partitioned into coordinator/, worker/, client/)
# data_dir = "/var/cache/shardc"

[client]
coordinator_url = "http://192.168.1.10:9876"
no_cache = false
disable = false
# Set true if a Worker runs on the same machine as the Client using all local cores
colocated_worker = false
max_source_bytes = 134217728 # 128 MiB
# Upper limit for the job count cargo is given. Default: 8 per local CPU thread, between 16 and 128
# max_cargo_jobs = 64
# max_local_jobs = 8
daemon_idle_timeout_secs = 600
cgu_sharding = true
# thin_target = true # defaults to true for remote clusters
remote_clippy = true
remote_rustdoc_tests = true
cache_c_compiles = true
remote_c_compiles = true
upload_build_telemetry = true
# Crates that always compile locally, for example ["sqlx-macros"]
exclude_crates = []
# Share the local compiles of those crates through the coordinator's cache (see below)
cache_excluded_crates = false
# Extra environment variables to forward into remote rustc invocations
forward_env = []

[coordinator]
# The default is 0.0.0.0:9876, which listens on every network
listen_addr = "192.168.1.10:9876"
cas_max_bytes = 53687091200 # 50 GiB
action_cache_max_entries = 100000
action_cache_max_bytes = 1073741824 # 1 GiB
heartbeat_interval_secs = 3
lease_ttl_secs = 20
queue_wait_ms = 2000

[worker]
coordinator_url = "http://192.168.1.10:9876"
# worker_id = "build-box-01"
# work_dir = "/nvme/shardc-work"
cas_max_bytes = 21474836480 # 20 GiB
# max_concurrent_jobs defaults to worker CPU core count
# max_concurrent_jobs = 16
job_timeout_secs = 1200
allow_root = false
auto_install_toolchains = false
# Isolation mode: "none", "linux-ns", or "kvm-microvm"
sandbox_mode = "none"
```

| Variable | Effect |
|---|---|
| `SHARDC_CONFIG` | Path to TOML config file |
| `SHARDC_COORDINATOR` | Coordinator gRPC URL (client & worker) |
| `SHARDC_AUTH_TOKEN` | Bearer token for CI / headless auth (alternative to `cratecrew login`) |
| `SHARDC_AUTH_TOKEN_FILE` | Path to `0600` auth token file |
| `SHARDC_ALLOW_INSECURE_HTTP_TOKEN` | `1`/`true` allows sending the token to an `http://` coordinator |
| `SHARDC_CLIENT_CACHE_EXCLUDED_CRATES` | `1`/`true` caches the local compiles of `exclude_crates` |
| `SHARDC_TLS_CA_CERT` | Custom TLS CA certificate path |
| `SHARDC_DISABLE` | `1`/`true` passes `cargo`/`rustc` straight through locally |
| `SHARDC_CARGO_SHIM` | `0`/`false` disables the passive `cargo` PATH shim for one command |
| `SHARDC_NO_CACHE` | `1`/`true` bypasses Action Cache reads and writes |
| `SHARDC_THIN_TARGET` | `1`/`true` or `0`/`false` toggles thin local `./target` stubs |
| `SHARDC_KEEP_INCREMENTAL` | `1`/`true` keeps Cargo's default `-C incremental` (forces local compile) |
| `SHARDC_CGU_SHARDING` | `0`/`false` disables multi-server LLVM CGU sharding |
| `SHARDC_COLOCATED_WORKER` | `1`/`true` avoids double-subscribing local CPUs when a worker runs locally |
| `SHARDC_DATA_DIR` | Unified base data directory (`coordinator/`, `worker/`, `client/`) |
| `SHARDC_WORK_DIR` | Override worker sandbox directory |
| `SHARDC_DAEMON_SOCKET` | Override local client daemon Unix socket path |
| `SHARDC_MAX_LOCAL_JOBS` | Override local fallback CPU budget |
| `SHARDC_MAX_CARGO_JOBS` | Cap auto-computed `CARGO_BUILD_JOBS` |
| `SHARDC_TELEMETRY` | `0`/`false` disables build waterfall telemetry upload |
| `SHARDC_NO_UPDATE_CHECK` | `1`/`true` suppresses CLI update check notices |
| `SHARDC_COORDINATOR_CAS_MAX_BYTES` | Override Coordinator CAS byte limit |
| `SHARDC_COORDINATOR_QUEUE_WAIT_MS` | Override scheduler queue wait timeout (ms) |
| `SHARDC_WORKER_CAS_MAX_BYTES` | Override Worker CAS byte limit |
| `SHARDC_WORKER_MAX_JOBS` | Override Worker `max_concurrent_jobs` |
| `SHARDC_WORKER_ID` | Override Worker ID |
| `SHARDC_WORKER_AUTO_INSTALL` | `1`/`true` enables automatic `rustup` toolchain installation |
| `SHARDC_WORKER_SANDBOX_MODE` | Override Worker isolation mode (`none`, `linux-ns`, `kvm-microvm`) |

### Caching excluded crates

A crate in `exclude_crates` never runs on a worker, and by default its result isn't cached either, so every checkout compiles it again. With `cache_excluded_crates = true`, cratecrew asks the coordinator for the crate first. If the coordinator doesn't have it, your machine compiles it and uploads the result for the next checkout.

- This is for libraries. Tests, binaries and proc macros in `exclude_crates` compile locally every time, as before.
- The coordinator needs a version that knows this setting. An older one can still answer lookups, but it doesn't take the upload. To keep clients from uploading, set `allow_client_action_cache_writes = false` under `[coordinator]`.
- A result isn't uploaded when it contains a path from your checkout, for example from a public constant made with `env!("CARGO_MANIFEST_DIR")`. It also isn't uploaded when the crate reads a file or an environment variable that the cache key doesn't cover. Your local compile is kept either way, and `RUST_LOG=info` shows the reason.
- On Linux, set `split_debuginfo = "off"` for builds with debug info. The split files contain the path of your target folder, so those results aren't uploaded.
- Don't turn it on for a crate with a macro that reads something Cargo isn't told about, such as a database or the network. cratecrew can't see that input, so you could get an outdated result.

</details>

## License

cratecrew is source-available under the same license as the original: the Functional Source License 1.1 with an Apache 2.0 future license (`FSL-1.1-ALv2`), copyright 2026 SEBASTIENCS. You can use it, change it and share it, including for your company's own builds. You can't sell it as a product or service that competes with the original. Each version becomes Apache-2.0 two years after its release. The full text is in [LICENSE.md](LICENSE.md).
