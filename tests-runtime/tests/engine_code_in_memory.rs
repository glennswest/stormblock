//! #805: a serving engine runs from memory no volume backs. pvetest1's engine
//! faulted on a page of its own binary whose read was queued on a ublk volume
//! it served, with the extent map held; nothing moved again. The engine now
//! copies its binary into a sealed memfd and re-executes from it before its
//! runtime starts: same pid, same arguments.
//!
//! Needs `STORMBLOCK_BIN` (ci-runtime-tests.sh). No root, no devices.

use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tempfile::TempDir;

fn bin() -> String {
    let b = std::env::var("STORMBLOCK_BIN")
        .expect("STORMBLOCK_BIN must name the stormblock binary under test (ci-runtime-tests.sh sets it)");
    assert!(std::path::Path::new(&b).exists(), "STORMBLOCK_BIN={b} does not exist");
    b
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// The daemon on a free port, and its health once it answers.
async fn start(dir: &TempDir, opt_out: bool) -> (Child, serde_json::Value) {
    let mgmt = free_port();
    let data = dir.path().join(if opt_out { "data-file" } else { "data-mem" });
    std::fs::create_dir_all(&data).unwrap();
    let config = dir.path().join(format!("stormblock-{mgmt}.toml"));
    std::fs::write(
        &config,
        format!("[management]\nlisten_addr = \"127.0.0.1:{mgmt}\"\ndiscovery_disabled = true\nublk_transport = false\n"),
    )
    .unwrap();
    let mut cmd = Command::new(bin());
    cmd.args(["-c", config.to_str().unwrap(), "--data-dir", data.to_str().unwrap(), "--no-iscsi", "--no-nvmeof"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if opt_out {
        cmd.env("STORMBLOCK_EXEC_FROM_FILE", "1");
    } else {
        cmd.env_remove("STORMBLOCK_EXEC_FROM_FILE");
    }
    let mut child = cmd.spawn().unwrap();
    let url = format!("http://127.0.0.1:{mgmt}/api/v1/health");
    let c = reqwest::Client::new();
    for _ in 0..150 {
        if let Ok(r) = c.get(&url).send().await {
            if let Ok(v) = r.json::<serde_json::Value>().await {
                // Up before it serves, it answers `starting` and no more.
                if v["status"] != "starting" {
                    return (child, v);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("the engine did not come up on {url}");
}

fn stop(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[tokio::test]
async fn the_engine_runs_from_a_memfd_with_its_pid_and_says_so() {
    let dir = TempDir::new().unwrap();
    let (child, health) = start(&dir, false).await;
    let pid = child.id();
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let code = health["engine_code"].as_str().unwrap_or("").to_string();
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap_or_default();
    stop(child);
    println!("#805: pid {pid} runs {exe}; health engine_code={code}");
    if code == "memory-fs" {
        // The binary under test is on tmpfs already: nothing to copy.
        assert!(!exe.starts_with("/memfd:"), "{exe}");
        return;
    }
    assert_eq!(code, "memory", "health: {health}");
    assert!(exe.starts_with("/memfd:stormblock"), "the process the supervisor started (pid {pid}) runs from a memfd: {exe}");
    let bin = std::fs::canonicalize(bin()).unwrap();
    assert!(
        !maps.lines().any(|l| l.ends_with(bin.to_str().unwrap())),
        "nothing of the engine is mapped from its file {}:\n{maps}",
        bin.display()
    );
}

#[tokio::test]
async fn the_opt_out_runs_from_the_file_and_health_says_so() {
    let dir = TempDir::new().unwrap();
    let (child, health) = start(&dir, true).await;
    let pid = child.id();
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    stop(child);
    let code = health["engine_code"].as_str().unwrap_or("");
    if code == "memory-fs" {
        return;
    }
    assert_eq!(code, "file", "health: {health}");
    assert!(!exe.starts_with("/memfd:"), "{exe}");
    let why = health["engine_code_file"].as_str().unwrap_or("");
    assert!(why.contains("STORMBLOCK_EXEC_FROM_FILE=1"), "{why}");
}
