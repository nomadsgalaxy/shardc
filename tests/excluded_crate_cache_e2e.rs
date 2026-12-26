//! `cache_excluded_crates`: a crate in `exclude_crates` is compiled on the machine that needs it first, and every
//! other checkout gets it from the coordinator. The coordinator, worker and daemons here are private to the test.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use std::fs;
use std::path::PathBuf;
use std::process::Output;
use std::sync::Arc;
use std::time::{Duration, Instant};

use shardc::client::daemon::DaemonClient;
use shardc::client::trace::TraceRecord;
use shardc::config::{Config, SANDBOX_MODE_LINUX_NS};
use shardc::coordinator::{CoordinatorState, serve_coordinator_on_listener};
use shardc::proto::GetClusterStatusRequest;
use shardc::proto::execution_service_client::ExecutionServiceClient;
use shardc::worker::run_worker_with_shutdown_with_driver_exe;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const CRATECREW: &str = env!("CARGO_BIN_EXE_cratecrew");
const ON: &str = "cache_excluded_crates = true";
const EXCLUDED: &str = r#"["heavy", "path_baked", "reads_outside"]"#;

struct Cluster {
    _dir: TempDir,
    url: String,
    coordinator: JoinHandle<()>,
    worker: JoinHandle<()>,
    _stop_worker: oneshot::Sender<()>,
}

impl Drop for Cluster {
    fn drop(&mut self) {
        self.worker.abort();
        self.coordinator.abort();
    }
}

impl Cluster {
    async fn start(allow_client_writes: bool) -> Self {
        let dir = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: Some(dir.path().join("coordinator")),
            ..Config::default()
        };
        config.coordinator.allow_client_action_cache_writes = allow_client_writes;
        let state = CoordinatorState::open(&config).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let coordinator = tokio::spawn(async move {
            let _ = serve_coordinator_on_listener(listener, Arc::clone(&state)).await;
        });

        let mut config = Config {
            data_dir: Some(dir.path().join("worker")),
            ..Config::default()
        };
        config.worker.coordinator_url = url.clone();
        config.worker.worker_id = Some("private".to_string());
        config.worker.max_concurrent_jobs = 4;
        config.worker.allow_root = true;
        config.worker.sandbox_mode = SANDBOX_MODE_LINUX_NS.to_string();
        config.worker.auto_install_toolchains = false;
        let (stop_worker, stopped) = oneshot::channel();
        let worker = tokio::spawn(async move {
            let _ = run_worker_with_shutdown_with_driver_exe(
                &config,
                stopped,
                Some(PathBuf::from(CRATECREW)),
            )
            .await;
        });

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(mut client) = ExecutionServiceClient::connect(url.clone()).await
                && let Ok(status) = client
                    .get_cluster_status(GetClusterStatusRequest { host_triple: None })
                    .await
                && status
                    .get_ref()
                    .workers
                    .iter()
                    .any(|w| w.supports_tree_bundles && !w.toolchains.is_empty())
            {
                break;
            }
            assert!(Instant::now() < deadline, "the worker never got ready");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Self {
            _dir: dir,
            url,
            coordinator,
            worker,
            _stop_worker: stop_worker,
        }
    }
}

/// A copy of the same workspace at its own path, with its own client daemon and data folder.
struct Checkout {
    dir: TempDir,
}

impl Checkout {
    fn new() -> Self {
        let checkout = Self {
            dir: TempDir::new().unwrap(),
        };
        let package = |name: &str, deps: &str| {
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\n{deps}"
            )
        };
        checkout.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"app\", \"heavy\", \"path_baked\", \"reads_outside\"]\nresolver = \"2\"\n",
        );
        checkout.write("heavy/Cargo.toml", &package("heavy", ""));
        checkout.write("heavy/greeting.txt", "hello");
        checkout.write(
            "heavy/build.rs",
            r#"fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/generated.rs"), "pub const GENERATED: u32 = 7;").unwrap();
}
"#,
        );
        // Uses the manifest folder too, but only to find a file, so its path isn't in the output.
        checkout.write(
            "heavy/src/lib.rs",
            r#"include!(concat!(env!("OUT_DIR"), "/generated.rs"));
fn never_used_warning() {}
pub fn greeting() -> String {
    let text = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/greeting.txt"));
    format!("{text} from {} {GENERATED}", env!("CARGO_PKG_NAME"))
}
"#,
        );
        checkout.write("path_baked/Cargo.toml", &package("path_baked", ""));
        checkout.write(
            "path_baked/src/lib.rs",
            "pub const FIXTURES: &str = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/fixtures\");\n",
        );
        checkout.write("reads_outside/Cargo.toml", &package("reads_outside", ""));
        let outside = checkout.dir.path().join("outside.txt");
        fs::write(&outside, "outside").unwrap();
        checkout.write(
            "reads_outside/src/lib.rs",
            "pub const TEXT: &str = include_str!(\"../../../outside.txt\");\n",
        );
        checkout.write(
            "app/Cargo.toml",
            &package(
                "app",
                "heavy = { path = \"../heavy\" }\npath_baked = { path = \"../path_baked\" }\nreads_outside = { path = \"../reads_outside\" }\n",
            ),
        );
        checkout.write(
            "app/src/main.rs",
            "fn main() { println!(\"{} | {} | {}\", heavy::greeting(), path_baked::FIXTURES, reads_outside::TEXT); }\n",
        );
        checkout
    }

    fn workspace(&self) -> PathBuf {
        self.dir.path().join("workspace")
    }

    fn write(&self, rel: &str, contents: &str) {
        let path = self.workspace().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("daemon.sock")
    }

    async fn build(&self, cluster: &Cluster, client_settings: &str) -> (Output, Vec<TraceRecord>) {
        let config = self.dir.path().join("client.toml");
        fs::write(
            &config,
            format!(
                "[client]\ncoordinator_url = \"{}\"\ncolocated_worker = true\nthin_target = false\nexclude_crates = {EXCLUDED}\n{client_settings}\n",
                cluster.url
            ),
        )
        .unwrap();
        let trace = self.dir.path().join("trace.jsonl");
        let _ = fs::remove_file(&trace);

        let mut cmd = Command::new(CRATECREW);
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if ["CARGO", "SHARDC_", "RUST", "MAKEFLAGS", "MFLAGS", "OUT_DIR"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
                && !["CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"].contains(&name.as_ref())
            {
                cmd.env_remove(&key);
            }
        }
        let out = cmd
            .current_dir(self.workspace())
            .arg("--config")
            .arg(&config)
            .args(["cargo", "run", "-p", "app"])
            .env("SHARDC_NO_UPDATE_CHECK", "1")
            .env("SHARDC_SPLIT_DEBUGINFO", "off")
            .env("SHARDC_DATA_DIR", self.dir.path().join("client"))
            .env("SHARDC_DAEMON_SOCKET", self.socket())
            .env("SHARDC_TRACE_FILE", &trace)
            .env("XDG_CONFIG_HOME", self.dir.path().join("xdg"))
            .env("CARGO_TARGET_DIR", self.workspace().join("target"))
            .output()
            .await
            .unwrap();
        // The next build may have other settings.
        let _ = DaemonClient::for_socket(self.socket()).shutdown().await;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let expected = format!(
            "hello from heavy 7 | {}/path_baked/fixtures | outside\n",
            self.workspace().display()
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
        let trace = fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (out, trace)
    }

    fn rlib(&self, crate_name: &str) -> Vec<u8> {
        let prefix = format!("lib{crate_name}-");
        let path = fs::read_dir(self.workspace().join("target/debug/deps"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.starts_with(&prefix) && name.ends_with(".rlib")
            })
            .unwrap();
        fs::read(path).unwrap()
    }
}

/// How the crate was built: `(outcome, why, milliseconds of local rustc)`.
fn how<'a>(trace: &'a [TraceRecord], crate_name: &str) -> (&'a str, &'a str, u64) {
    let record = trace
        .iter()
        .find(|r| r.crate_name.as_deref() == Some(crate_name))
        .unwrap_or_else(|| panic!("no trace of {crate_name}"));
    (
        &record.outcome,
        record.fallback_reason.as_deref().unwrap_or(""),
        record.local_exec_ms,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn excluded_crate_misses_once_then_hits_in_another_checkout() {
    let cluster = Cluster::start(true).await;

    let first = Checkout::new();
    let (_, trace) = first.build(&cluster, ON).await;
    let (outcome, why, _) = how(&trace, "heavy");
    assert_eq!((outcome, why), ("local_only", "excluded crate"));
    let refused = |trace: &[TraceRecord]| {
        let (outcome, why, _) = how(trace, "path_baked");
        assert_eq!(outcome, "local_only");
        assert!(
            why.contains("a path of this checkout is baked into"),
            "{why}"
        );
        let (outcome, why, _) = how(trace, "reads_outside");
        assert_eq!(outcome, "local_only");
        assert!(
            why.contains("outside.txt, which is not part of the action key"),
            "{why}"
        );
    };
    refused(&trace);

    let second = Checkout::new();
    let (out, trace) = second.build(&cluster, ON).await;
    assert_eq!(how(&trace, "heavy"), ("remote_hit", "", 0));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("never_used_warning"),
        "a hit shows the warnings of the compile it came from"
    );
    assert!(first.rlib("heavy") == second.rlib("heavy"));
    // Still compiled here, or it would have the first checkout's path in it.
    refused(&trace);

    // A changed input is a new key.
    let third = Checkout::new();
    third.write("heavy/src/extra.rs", "");
    let (_, trace) = third.build(&cluster, ON).await;
    assert_eq!(how(&trace, "heavy").0, "local_only");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn excluded_crates_stay_uncached_by_default() {
    let cluster = Cluster::start(true).await;
    for checkout in [Checkout::new(), Checkout::new()] {
        let (_, trace) = checkout.build(&cluster, "").await;
        for name in ["heavy", "path_baked", "reads_outside"] {
            let (outcome, why, _) = how(&trace, name);
            assert_eq!((outcome, why), ("local_only", "excluded crate"), "{name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_can_refuse_client_built_crates() {
    let cluster = Cluster::start(false).await;
    for checkout in [Checkout::new(), Checkout::new()] {
        let (_, trace) = checkout.build(&cluster, ON).await;
        let (outcome, why, _) = how(&trace, "heavy");
        assert_eq!(outcome, "local_only");
        assert!(
            why.contains("allow_client_action_cache_writes off"),
            "{why}"
        );
    }
}
