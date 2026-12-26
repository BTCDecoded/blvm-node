//! End-to-end native module load: the child handshakes, registers RPC, and unload/crash clean up.

use blvm_node::module::api::NodeApiImpl;
use blvm_node::module::integration::ModuleIntegration;
use blvm_node::module::manager::ModuleManager;
use blvm_node::module::traits::{ModuleMetadata, ModuleState};
use blvm_node::rpc::server::RpcServer;
use blvm_node::storage::Storage;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::Mutex;

fn helper_requested() -> bool {
    std::env::var_os("MODULE_ID").is_some() && std::env::var_os("SOCKET_PATH").is_some()
}

fn retryable_register_error(err: &blvm_node::module::traits::ModuleError) -> bool {
    let text = err.to_string();
    text.contains("RPC channel not found") || text.contains("IPC server not available")
}

async fn retry_register<F, Fut>(mut op: F) -> Result<(), blvm_node::module::traits::ModuleError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), blvm_node::module::traits::ModuleError>>,
{
    let mut last = None;
    for _ in 0..200 {
        match op().await {
            Ok(()) => return Ok(()),
            Err(err) if retryable_register_error(&err) => {
                last = Some(err);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => return Err(err),
        }
    }
    Err(last.expect("register retry"))
}

async fn run_helper() {
    let module_id = std::env::var("MODULE_ID").expect("MODULE_ID");
    let module_name = std::env::var("MODULE_NAME").unwrap_or_else(|_| "helper".to_string());
    let socket_path = PathBuf::from(std::env::var("SOCKET_PATH").expect("SOCKET_PATH"));
    let data_dir = PathBuf::from(std::env::var("DATA_DIR").unwrap_or_else(|_| ".".to_string()));
    let _ = std::fs::create_dir_all(&data_dir);
    let _ = std::fs::write(data_dir.join("pid"), std::process::id().to_string());
    let _ = std::fs::write(data_dir.join("module_id"), &module_id);

    let integration = ModuleIntegration::connect(
        socket_path,
        module_id,
        module_name.clone(),
        "1.0.0".to_string(),
        None,
    )
    .await
    .unwrap_or_else(|e| panic!("helper handshake failed: {e}"));

    let node_api = integration.node_api();
    if std::env::var("MODULE_CONFIG_REGISTER_RPC").ok().as_deref() == Some("1") {
        let method = format!("{module_name}_ping");
        retry_register(|| {
            node_api.register_rpc_endpoint(method.clone(), "helper ping".to_string())
        })
        .await
        .unwrap_or_else(|e| panic!("helper RPC registration failed: {e}"));
    }
    if std::env::var("MODULE_CONFIG_REGISTER_OVERRIDE")
        .ok()
        .as_deref()
        == Some("1")
    {
        match retry_register(|| {
            node_api.register_core_rpc_override("analyzepsbt".to_string(), "helper".to_string())
        })
        .await
        {
            Ok(()) => {}
            Err(err) => {
                let _ = std::fs::write(data_dir.join("override_error"), err.to_string());
            }
        }
    }
    if std::env::var("MODULE_CONFIG_UNREGISTER_OVERRIDE")
        .ok()
        .as_deref()
        == Some("1")
    {
        match node_api.unregister_core_rpc_override("analyzepsbt").await {
            Ok(()) => {
                let _ = std::fs::write(data_dir.join("unregister_ok"), b"1");
            }
            Err(err) => {
                let _ = std::fs::write(data_dir.join("unregister_error"), err.to_string());
            }
        }
    }

    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

fn metadata(name: &str, ipc_protocol: u32, rpc_overrides: Vec<String>) -> ModuleMetadata {
    ModuleMetadata {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        description: "native load helper".to_string(),
        author: "hunt".to_string(),
        capabilities: vec!["register_rpc_endpoint".to_string()],
        rpc_overrides,
        dependencies: HashMap::new(),
        optional_dependencies: HashMap::new(),
        entry_point: name.to_string(),
        ipc_protocol,
    }
}

struct Fixture {
    _dirs: TempDir,
    manager: Arc<Mutex<ModuleManager>>,
    rpc: Arc<RpcServer>,
    helper: PathBuf,
    data_dir: PathBuf,
}

async fn start_fixture() -> Fixture {
    let dirs = TempDir::new_in("/tmp").expect("temp dir");
    let modules_dir = dirs.path().join("modules");
    let data_dir = dirs.path().join("data");
    let socket_dir = dirs.path().join("sockets");
    std::fs::create_dir_all(&modules_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&socket_dir).unwrap();

    let storage = Arc::new(Storage::new(dirs.path().join("db")).unwrap());
    let rpc = Arc::new(RpcServer::new("127.0.0.1:0".parse().unwrap()));
    let manager = Arc::new(Mutex::new(ModuleManager::new(
        &modules_dir,
        &data_dir,
        &socket_dir,
    )));
    let mut node_api = NodeApiImpl::new(storage);
    node_api.set_rpc_server(Arc::clone(&rpc));
    node_api.set_module_manager(Arc::clone(&manager));
    let node_api = Arc::new(node_api);

    {
        let mut manager = manager.lock().await;
        manager.with_rpc_server(Arc::clone(&rpc));
        manager
            .start(socket_dir.join("n.sock"), Arc::clone(&node_api))
            .await
            .expect("module manager start");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !manager.ipc_ready() {
            if tokio::time::Instant::now() > deadline {
                panic!("IPC socket did not appear");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    Fixture {
        _dirs: dirs,
        manager,
        rpc,
        helper: std::env::current_exe().expect("current exe"),
        data_dir,
    }
}

async fn load_helper(
    fixture: &Fixture,
    name: &str,
    ipc_protocol: u32,
    config: HashMap<String, String>,
    rpc_overrides: Vec<String>,
) {
    let mut manager = fixture.manager.lock().await;
    manager
        .load_module(
            name,
            &fixture.helper,
            metadata(name, ipc_protocol, rpc_overrides),
            config,
        )
        .await
        .unwrap_or_else(|e| panic!("load_module({name}) failed: {e}"));
    assert_eq!(
        manager.get_module_state(name).await,
        Some(ModuleState::Running)
    );
}

fn read_module_id(data_dir: &Path, name: &str) -> String {
    let path = data_dir.join(name).join("module_id");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(id) = std::fs::read_to_string(&path) {
            if !id.is_empty() {
                return id;
            }
        }
        if std::time::Instant::now() > deadline {
            panic!("module_id file missing at {}", path.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

async fn wait_until_endpoint_gone(rpc: &RpcServer, method: &str, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match rpc.unregister_module_endpoint(method, "probe").await {
            Err(err) if err.contains("not found") => return,
            Err(_) => {}
            Ok(()) => panic!("{method} was unowned"),
        }
        if tokio::time::Instant::now() > deadline {
            panic!("{method} still registered after {timeout:?}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_until_override_gone(rpc: &RpcServer, method: &str, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match rpc.unregister_core_rpc_override(method, "probe").await {
            Err(err) if err.contains("No core RPC override") => return,
            Err(_) => {}
            Ok(()) => panic!("{method} override was unowned"),
        }
        if tokio::time::Instant::now() > deadline {
            panic!("{method} override still registered after {timeout:?}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn run_tests() {
    native_load_succeeds_for_protocol_0().await;
    native_load_succeeds_for_protocol_2().await;
    native_rpc_registration_survives_until_unload().await;
    native_crash_clears_rpc_endpoints().await;
    native_crash_clears_core_rpc_override().await;
    declared_override_registers_and_unload_clears_it().await;
    undeclared_override_is_rejected_after_native_load().await;
    second_module_cannot_unregister_first_override().await;
    second_module_unregister_rpc_cannot_drop_first_override().await;
}

async fn native_load_succeeds_for_protocol_0() {
    let fixture = start_fixture().await;
    load_helper(&fixture, "native0", 0, HashMap::new(), Vec::new()).await;
    fixture
        .manager
        .lock()
        .await
        .unload_module("native0")
        .await
        .unwrap();
    fixture.manager.lock().await.shutdown().await.unwrap();
}

async fn native_load_succeeds_for_protocol_2() {
    let fixture = start_fixture().await;
    load_helper(&fixture, "native2", 2, HashMap::new(), Vec::new()).await;
    fixture
        .manager
        .lock()
        .await
        .unload_module("native2")
        .await
        .unwrap();
    fixture.manager.lock().await.shutdown().await.unwrap();
}

async fn native_rpc_registration_survives_until_unload() {
    let fixture = start_fixture().await;
    let mut config = HashMap::new();
    config.insert("register_rpc".to_string(), "1".to_string());
    load_helper(&fixture, "rpcmod", 0, config, Vec::new()).await;
    let module_id = read_module_id(&fixture.data_dir, "rpcmod");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match fixture
            .rpc
            .unregister_module_endpoint("rpcmod_ping", "probe")
            .await
        {
            Err(err) if err.contains(&module_id) => break,
            Err(err) if err.contains("not found") => {}
            other => panic!("unexpected rpcmod_ping probe: {other:?}"),
        }
        if tokio::time::Instant::now() > deadline {
            panic!("rpcmod_ping was not registered by {module_id}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    fixture
        .manager
        .lock()
        .await
        .unload_module("rpcmod")
        .await
        .unwrap();
    wait_until_endpoint_gone(&fixture.rpc, "rpcmod_ping", Duration::from_secs(2)).await;
    fixture.manager.lock().await.shutdown().await.unwrap();
}

async fn native_crash_clears_rpc_endpoints() {
    let fixture = start_fixture().await;
    let mut config = HashMap::new();
    config.insert("register_rpc".to_string(), "1".to_string());
    load_helper(&fixture, "crashmod", 0, config, Vec::new()).await;
    let module_id = read_module_id(&fixture.data_dir, "crashmod");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match fixture
            .rpc
            .unregister_module_endpoint("crashmod_ping", "probe")
            .await
        {
            Err(err) if err.contains(&module_id) => break,
            Err(err) if err.contains("not found") => {}
            other => panic!("unexpected crashmod_ping probe: {other:?}"),
        }
        if tokio::time::Instant::now() > deadline {
            panic!("crashmod_ping was not registered by {module_id}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let pid: i32 = std::fs::read_to_string(fixture.data_dir.join("crashmod").join("pid"))
        .unwrap()
        .parse()
        .unwrap();
    let status = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("kill helper");
    assert!(status.success(), "kill helper pid {pid}");

    wait_until_endpoint_gone(&fixture.rpc, "crashmod_ping", Duration::from_secs(15)).await;
    fixture.manager.lock().await.shutdown().await.unwrap();
}

async fn native_crash_clears_core_rpc_override() {
    let fixture = start_fixture().await;
    let mut config = HashMap::new();
    config.insert("register_override".to_string(), "1".to_string());
    load_helper(
        &fixture,
        "crashov",
        0,
        config,
        vec!["analyzepsbt".to_string()],
    )
    .await;
    let module_id = read_module_id(&fixture.data_dir, "crashov");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match fixture
            .rpc
            .unregister_core_rpc_override("analyzepsbt", "probe")
            .await
        {
            Err(err) if err.contains(&module_id) => break,
            Err(err) if err.contains("No core RPC override") => {}
            other => panic!("unexpected crashov analyzepsbt probe: {other:?}"),
        }
        if tokio::time::Instant::now() > deadline {
            panic!("analyzepsbt was not registered by {module_id}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let pid: i32 = std::fs::read_to_string(fixture.data_dir.join("crashov").join("pid"))
        .unwrap()
        .parse()
        .unwrap();
    let status = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("kill helper");
    assert!(status.success(), "kill helper pid {pid}");

    wait_until_override_gone(&fixture.rpc, "analyzepsbt", Duration::from_secs(15)).await;
    fixture.manager.lock().await.shutdown().await.unwrap();
}

async fn declared_override_registers_and_unload_clears_it() {
    let fixture = start_fixture().await;
    let mut config = HashMap::new();
    config.insert("register_override".to_string(), "1".to_string());
    load_helper(
        &fixture,
        "ovmod",
        0,
        config,
        vec!["analyzepsbt".to_string()],
    )
    .await;
    let module_id = read_module_id(&fixture.data_dir, "ovmod");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match fixture
            .rpc
            .unregister_core_rpc_override("analyzepsbt", "probe")
            .await
        {
            Err(err) if err.contains(&module_id) => break,
            Err(err) if err.contains("No core RPC override") => {}
            other => panic!("unexpected analyzepsbt probe: {other:?}"),
        }
        if tokio::time::Instant::now() > deadline {
            panic!("analyzepsbt was not registered by {module_id}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    fixture
        .manager
        .lock()
        .await
        .unload_module("ovmod")
        .await
        .unwrap();
    wait_until_override_gone(&fixture.rpc, "analyzepsbt", Duration::from_secs(2)).await;
    fixture.manager.lock().await.shutdown().await.unwrap();
}

async fn undeclared_override_is_rejected_after_native_load() {
    let fixture = start_fixture().await;
    let mut config = HashMap::new();
    config.insert("register_override".to_string(), "1".to_string());
    load_helper(&fixture, "nodecl", 0, config, Vec::new()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let err_path = fixture.data_dir.join("nodecl").join("override_error");
    assert!(
        err_path.exists(),
        "undeclared override should fail in the helper"
    );
    assert!(
        fixture
            .rpc
            .unregister_core_rpc_override("analyzepsbt", "probe")
            .await
            .unwrap_err()
            .contains("No core RPC override")
    );
    fixture
        .manager
        .lock()
        .await
        .unload_module("nodecl")
        .await
        .unwrap();
    fixture.manager.lock().await.shutdown().await.unwrap();
}

async fn second_module_cannot_unregister_first_override() {
    let fixture = start_fixture().await;
    let mut config = HashMap::new();
    config.insert("register_override".to_string(), "1".to_string());
    load_helper(
        &fixture,
        "alpha",
        0,
        config.clone(),
        vec!["analyzepsbt".to_string()],
    )
    .await;
    let alpha_id = read_module_id(&fixture.data_dir, "alpha");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match fixture
            .rpc
            .unregister_core_rpc_override("analyzepsbt", "probe")
            .await
        {
            Err(err) if err.contains(&alpha_id) => break,
            Err(err) if err.contains("No core RPC override") => {}
            other => panic!("unexpected alpha analyzepsbt probe: {other:?}"),
        }
        if tokio::time::Instant::now() > deadline {
            panic!("alpha did not register analyzepsbt");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    load_helper(&fixture, "beta", 0, config, vec!["analyzepsbt".to_string()]).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        fixture
            .rpc
            .unregister_core_rpc_override("analyzepsbt", "probe")
            .await
            .unwrap_err()
            .contains(&alpha_id)
    );
    fixture.manager.lock().await.shutdown().await.unwrap();
}

async fn second_module_unregister_rpc_cannot_drop_first_override() {
    let fixture = start_fixture().await;
    let mut alpha_config = HashMap::new();
    alpha_config.insert("register_override".to_string(), "1".to_string());
    load_helper(
        &fixture,
        "alpha",
        0,
        alpha_config,
        vec!["analyzepsbt".to_string()],
    )
    .await;
    let alpha_id = read_module_id(&fixture.data_dir, "alpha");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match fixture
            .rpc
            .unregister_core_rpc_override("analyzepsbt", "probe")
            .await
        {
            Err(err) if err.contains(&alpha_id) => break,
            Err(err) if err.contains("No core RPC override") => {}
            other => panic!("unexpected alpha analyzepsbt probe: {other:?}"),
        }
        if tokio::time::Instant::now() > deadline {
            panic!("alpha did not register analyzepsbt");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let mut beta_config = HashMap::new();
    beta_config.insert("unregister_override".to_string(), "1".to_string());
    load_helper(
        &fixture,
        "beta",
        0,
        beta_config,
        vec!["analyzepsbt".to_string()],
    )
    .await;

    let err_path = fixture.data_dir.join("beta").join("unregister_error");
    let ok_path = fixture.data_dir.join("beta").join("unregister_ok");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if err_path.exists() {
            break;
        }
        if ok_path.exists() {
            panic!("beta unregistered alpha's analyzepsbt override");
        }
        if tokio::time::Instant::now() > deadline {
            panic!("beta did not report an unregister result");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        fixture
            .rpc
            .unregister_core_rpc_override("analyzepsbt", "probe")
            .await
            .unwrap_err()
            .contains(&alpha_id)
    );
    fixture.manager.lock().await.shutdown().await.unwrap();
}

fn main() {
    if helper_requested() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(run_helper());
        return;
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(run_tests());
}
