//! Parallel IBD interrupt and resume must finish with the same UTXO count and
//! MuHash as an uninterrupted sync of the same chain.
//!
//! The node binary and a local peer are required, so the test stays idle unless
//! `BLVM_NODE_BIN` and `BLVM_F006_PEER` are set. Completion is the Phase 3
//! export, not `getblockcount`: during resume the header tip can move ahead of
//! UTXO validation.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct NodeProc {
    child: Child,
    datadir: PathBuf,
    log: PathBuf,
    rpc: SocketAddr,
}

fn env_or_skip() -> Option<(PathBuf, String, u64, u64)> {
    let bin = std::env::var_os("BLVM_NODE_BIN")?;
    let peer = std::env::var("BLVM_F006_PEER").ok()?;
    let tip = std::env::var("BLVM_F006_TIP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8000);
    let stop = std::env::var("BLVM_F006_STOP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4500);
    Some((PathBuf::from(bin), peer, tip, stop))
}

fn rpc(datadir: &Path, rpc_addr: SocketAddr, method: &str, params: Value) -> Result<Value, String> {
    let cookie = fs::read_to_string(datadir.join(".cookie")).map_err(|e| e.to_string())?;
    let auth = base64_encode(cookie.trim().as_bytes());
    let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string();
    let mut stream = TcpStream::connect(rpc_addr).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .map_err(|e| e.to_string())?;
    let req = format!(
        "POST / HTTP/1.1\r\nHost: {rpc_addr}\r\nAuthorization: Basic {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut resp = String::new();
    stream.read_to_string(&mut resp).map_err(|e| e.to_string())?;
    let payload = resp
        .split("\r\n\r\n")
        .nth(1)
        .ok_or_else(|| format!("rpc response missing body: {resp}"))?;
    let value: Value = serde_json::from_str(payload).map_err(|e| e.to_string())?;
    if let Some(err) = value.get("error").filter(|e| !e.is_null()) {
        return Err(err.to_string());
    }
    value
        .get("result")
        .cloned()
        .ok_or_else(|| "rpc result missing".to_string())
}

fn base64_encode(input: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
        out.push(T[(b0 >> 2) as usize] as char);
        out.push(T[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < input.len() {
            out.push(T[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(T[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

fn start(bin: &Path, datadir: &Path, log: &Path, rpc: SocketAddr, listen: SocketAddr) -> NodeProc {
    fs::create_dir_all(datadir).expect("datadir");
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .expect("log");
    let child = Command::new(bin)
        .args([
            "--network",
            "regtest",
            "--data-dir",
            datadir.to_str().unwrap(),
            "--rpc-addr",
            &rpc.to_string(),
            "--listen-addr",
            &listen.to_string(),
        ])
        .stdout(Stdio::from(log_file.try_clone().expect("log clone")))
        .stderr(Stdio::from(log_file))
        .spawn()
        .expect("start node");
    NodeProc {
        child,
        datadir: datadir.to_path_buf(),
        log: log.to_path_buf(),
        rpc,
    }
}

fn stop(node: &mut NodeProc) {
    if node.child.try_wait().ok().flatten().is_none() {
        let _ = Command::new("kill")
            .args(["-TERM", &node.child.id().to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(90);
        while Instant::now() < deadline {
            if node.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(200));
        }
        let _ = node.child.kill();
        let _ = node.child.wait();
    }
}

fn wait_rpc(node: &NodeProc) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if node.datadir.join(".cookie").exists()
            && rpc(&node.datadir, node.rpc, "getblockcount", json!([])).is_ok()
        {
            return;
        }
        thread::sleep(Duration::from_millis(300));
    }
    panic!("rpc did not come up for {}", node.datadir.display());
}

fn log_text(node: &NodeProc) -> String {
    fs::read_to_string(&node.log).unwrap_or_default()
}

fn ibd_height(text: &str) -> u64 {
    let mut last = 0;
    for line in text.lines() {
        if let Some(rest) = line.split("IBD:").nth(1)
            && rest.contains(" / ")
            && rest.contains("blocks/s")
            && let Ok(h) = rest.split('/').next().unwrap_or("").trim().parse::<u64>()
        {
            last = h;
        }
    }
    last
}

fn wait_phase3(node: &NodeProc, tip: u64) -> Value {
    let deadline = Instant::now() + Duration::from_secs(900);
    while Instant::now() < deadline {
        let text = log_text(node);
        if text.contains("Parallel IBD completed") || text.contains("Phase 3") {
            if let Ok(info) = rpc(
                &node.datadir,
                node.rpc,
                "gettxoutsetinfo",
                json!(["muhash"]),
            ) && info.get("height").and_then(Value::as_u64).unwrap_or(0) >= tip
                && info.get("txouts").and_then(Value::as_u64).unwrap_or(0) > 0
            {
                return info;
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
    panic!("timed out waiting for Phase 3 in {}", node.log.display());
}

fn connect_peer(node: &NodeProc, peer: &str) {
    rpc(
        &node.datadir,
        node.rpc,
        "addnode",
        json!([peer, "add"]),
    )
    .expect("addnode");
}

#[test]
fn interrupted_parallel_ibd_matches_uninterrupted_utxo_set() {
    let Some((bin, peer, tip, stop_at)) = env_or_skip() else {
        eprintln!("skip: set BLVM_NODE_BIN and BLVM_F006_PEER to run the node interrupt");
        return;
    };
    let root = tempfile::tempdir().expect("temp");
    let clean_dir = root.path().join("clean");
    let resume_dir = root.path().join("resume");
    let clean_log = root.path().join("clean.log");
    let resume_log = root.path().join("resume.log");

    let mut clean = start(
        &bin,
        &clean_dir,
        &clean_log,
        "127.0.0.1:28741".parse().unwrap(),
        "127.0.0.1:28742".parse().unwrap(),
    );
    wait_rpc(&clean);
    connect_peer(&clean, &peer);
    let clean_info = wait_phase3(&clean, tip);
    stop(&mut clean);

    let mut first = start(
        &bin,
        &resume_dir,
        &resume_log,
        "127.0.0.1:28751".parse().unwrap(),
        "127.0.0.1:28752".parse().unwrap(),
    );
    wait_rpc(&first);
    connect_peer(&first, &peer);
    let deadline = Instant::now() + Duration::from_secs(900);
    loop {
        let h = ibd_height(&log_text(&first));
        if h >= stop_at {
            break;
        }
        if Instant::now() > deadline {
            stop(&mut first);
            panic!("interrupt height {stop_at} not reached");
        }
        thread::sleep(Duration::from_millis(400));
    }
    stop(&mut first);

    let mut resumed = start(
        &bin,
        &resume_dir,
        &resume_log,
        "127.0.0.1:28751".parse().unwrap(),
        "127.0.0.1:28752".parse().unwrap(),
    );
    wait_rpc(&resumed);
    connect_peer(&resumed, &peer);
    let resumed_info = wait_phase3(&resumed, tip);
    stop(&mut resumed);

    assert_eq!(
        resumed_info.get("txouts"),
        clean_info.get("txouts"),
        "resume txouts {:?} != uninterrupted {:?}",
        resumed_info.get("txouts"),
        clean_info.get("txouts")
    );
    assert_eq!(
        resumed_info.get("muhash"),
        clean_info.get("muhash"),
        "resume muhash {:?} != uninterrupted {:?}",
        resumed_info.get("muhash"),
        clean_info.get("muhash")
    );
    assert_eq!(resumed_info.get("bestblock"), clean_info.get("bestblock"));
}
