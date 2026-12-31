//! Control and utility RPC methods
//!
//! Implements node control, monitoring, and utility methods:
//! - stop: Graceful node shutdown
//! - uptime: Node uptime tracking
//! - getmemoryinfo: Memory usage statistics
//! - getrpcinfo: RPC server information
//! - help: List available RPC methods
//! - logging: Control logging levels
//! - loadmodule, unloadmodule, reloadmodule: Hot reload module lifecycle

use crate::module::manager::ModuleManager;
use crate::module::registry::discovery::ModuleDiscovery;
use crate::network::NetworkManager;
use crate::node::health::HealthChecker;
use crate::node::metrics::MetricsCollector;
use crate::rpc::cache::ThreadLocalTimedCache;
use crate::rpc::errors::{RpcError, RpcResult};
use crate::rpc::params::param_str;
use crate::storage::Storage;
use crate::utils::{CACHE_REFRESH_MEMORY, CACHE_REFRESH_UPTIME};
use serde_json::{Number, Value, json};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use tracing::debug;

thread_local! {
    static CACHED_UPTIME: ThreadLocalTimedCache<u64> = ThreadLocalTimedCache::new();
}

const HELP_COMMANDS: &[&str] = &[
    "getblockchaininfo",
    "getdeploymentinfo",
    "getblock",
    "getblockhash",
    "getblockheader",
    "getbestblockhash",
    "getblockcount",
    "getdifficulty",
    "gettxoutsetinfo",
    "loadtxoutset",
    "verifychain",
    "getrawtransaction",
    "sendrawtransaction",
    "testmempoolaccept",
    "decoderawtransaction",
    "gettxout",
    "gettxoutproof",
    "verifytxoutproof",
    "getmempoolinfo",
    "getrawmempool",
    "savemempool",
    "importmempool",
    "submitpackage",
    "getnetworkinfo",
    "getpeerinfo",
    "getconnectioncount",
    "ping",
    "addnode",
    "disconnectnode",
    "getnettotals",
    "clearbanned",
    "setban",
    "listbanned",
    "getmininginfo",
    "getblocktemplate",
    "generatetoaddress",
    "submitblock",
    "estimatesmartfee",
    "listfeeestimators",
    "stop",
    "uptime",
    "getmemoryinfo",
    "getrpcinfo",
    "help",
    "logging",
    "loadmodule",
    "unloadmodule",
    "reloadmodule",
    "listmodules",
    "getmoduleclispecs",
    "getmoduleaudit",
    "runmodulecli",
];

fn memory_stats_value(used: u64, free: u64, total: u64, available: u64) -> Value {
    json!({
        "used": used,
        "free": free,
        "total": total,
        "available": available,
        "locked": {
            "locked": 0
        }
    })
}

/// Memory stats from /proc/meminfo (Linux fallback when sysinfo not available)
#[cfg(all(not(feature = "sysinfo"), target_os = "linux"))]
struct ProcMemStats {
    total: u64,
    free: u64,
    available: u64,
    used: u64,
}

#[cfg(all(not(feature = "sysinfo"), target_os = "linux"))]
async fn read_proc_meminfo() -> Result<ProcMemStats, std::io::Error> {
    let content = tokio::fs::read_to_string("/proc/meminfo").await?;
    let mut mem_total_kb: Option<u64> = None;
    let mut mem_free_kb: Option<u64> = None;
    let mut mem_available_kb: Option<u64> = None;
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let key = parts.next().unwrap_or("");
        let val: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        match key {
            "MemTotal:" => mem_total_kb = Some(val),
            "MemFree:" => mem_free_kb = Some(val),
            "MemAvailable:" => mem_available_kb = Some(val),
            _ => {}
        }
    }
    let total = mem_total_kb.unwrap_or(0) * 1024;
    let free = mem_free_kb.unwrap_or(0) * 1024;
    let available = mem_available_kb.unwrap_or(free);
    let used = total.saturating_sub(available);
    Ok(ProcMemStats {
        total,
        free,
        available,
        used,
    })
}

/// Control RPC methods
pub struct ControlRpc {
    /// Node start time for uptime calculation
    start_time: Instant,
    /// Shutdown channel for graceful shutdown
    shutdown_tx: Option<mpsc::UnboundedSender<()>>,
    /// Node shutdown callback (optional)
    node_shutdown: Option<Arc<dyn Fn() -> Result<(), String> + Send + Sync>>,
    /// Cached memory info (refreshed periodically, not every call)
    #[cfg(feature = "sysinfo")]
    cached_memory_info: Option<(Instant, Value)>,
    /// Module manager for load/unload/reload (optional)
    module_manager: Option<Arc<tokio::sync::Mutex<ModuleManager>>>,
    /// Whether marketplace auto-fetch is permitted for unknown modules.
    /// Defaults to false to prevent remote code load via RPC.
    marketplace_fetch_enabled: bool,
    /// Metrics collector for getmetrics / gethealth (optional).
    metrics: Option<Arc<MetricsCollector>>,
    /// Network manager for health checks (optional).
    network_manager: Option<Arc<NetworkManager>>,
    /// Storage for health checks (optional).
    storage: Option<Arc<Storage>>,
}

impl ControlRpc {
    /// Validate a module name: only allow `[a-zA-Z0-9_-]`, reject path separators.
    fn validate_module_name(name: &str) -> RpcResult<()> {
        if name.is_empty() || name.len() > 64 {
            return Err(RpcError::invalid_params(
                "module name must be 1–64 characters".to_string(),
            ));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(RpcError::invalid_params(
                "module name may only contain ASCII letters, digits, hyphens, and underscores"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// RPC accepts `loadmodule` before the manager binds `node.sock`. Wait
    /// without holding the manager lock so startup can finish that bind.
    async fn wait_for_module_ipc(mgr: &Arc<tokio::sync::Mutex<ModuleManager>>) -> RpcResult<()> {
        loop {
            {
                let manager = mgr.lock().await;
                if manager.ipc_ready() {
                    return Ok(());
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Create a new control RPC handler
    pub fn new() -> Self {
        Self {
            start_time: Instant::now(),
            shutdown_tx: None,
            node_shutdown: None,
            #[cfg(feature = "sysinfo")]
            cached_memory_info: None,
            module_manager: None,
            marketplace_fetch_enabled: false,
            metrics: None,
            network_manager: None,
            storage: None,
        }
    }

    /// Enable marketplace auto-fetch for `loadmodule` (opt-in, off by default).
    pub fn with_marketplace_fetch(mut self, enabled: bool) -> Self {
        self.marketplace_fetch_enabled = enabled;
        self
    }

    /// Create with shutdown capability
    pub fn with_shutdown(
        shutdown_tx: mpsc::UnboundedSender<()>,
        node_shutdown: Option<Arc<dyn Fn() -> Result<(), String> + Send + Sync>>,
    ) -> Self {
        Self {
            start_time: Instant::now(),
            shutdown_tx: Some(shutdown_tx),
            node_shutdown,
            #[cfg(feature = "sysinfo")]
            cached_memory_info: None,
            module_manager: None,
            marketplace_fetch_enabled: false,
            metrics: None,
            network_manager: None,
            storage: None,
        }
    }

    /// Add module manager for load/unload/reload RPC methods
    pub fn with_module_manager(
        mut self,
        module_manager: Arc<tokio::sync::Mutex<ModuleManager>>,
    ) -> Self {
        self.module_manager = Some(module_manager);
        self
    }

    /// Wire monitoring dependencies for `gethealth` / `getmetrics`.
    pub fn with_monitoring(
        mut self,
        metrics: Arc<MetricsCollector>,
        network_manager: Option<Arc<NetworkManager>>,
        storage: Option<Arc<Storage>>,
    ) -> Self {
        self.metrics = Some(metrics);
        self.network_manager = network_manager;
        self.storage = storage;
        self
    }

    /// Stop the node gracefully
    ///
    /// Params: [] (no parameters)
    pub async fn stop(&self, _params: &Value) -> RpcResult<Value> {
        debug!("RPC: stop");

        // Trigger node shutdown if callback provided
        if let Some(ref shutdown_fn) = self.node_shutdown
            && let Err(e) = shutdown_fn()
        {
            return Err(RpcError::internal_error(format!(
                "Failed to shutdown node: {e}"
            )));
        }

        // Send shutdown signal to RPC server
        if let Some(ref tx) = self.shutdown_tx {
            let _ = tx.send(());
        }

        // Return success immediately (shutdown happens asynchronously)
        Ok(json!("Bitcoin node stopping"))
    }

    /// Get node uptime
    ///
    /// Params: [] (no parameters)
    pub async fn uptime(&self, _params: &Value) -> RpcResult<Value> {
        #[cfg(debug_assertions)]
        debug!("RPC: uptime");

        let start_time = self.start_time;
        let uptime = CACHED_UPTIME
            .with(|c| c.get_or_refresh(CACHE_REFRESH_UPTIME, || start_time.elapsed().as_secs()));
        Ok(Value::Number(Number::from(uptime)))
    }

    /// Get memory usage information
    ///
    /// Params: ["mode"] (optional, "stats" or "mallocinfo", default: "stats")
    pub async fn getmemoryinfo(&self, params: &Value) -> RpcResult<Value> {
        #[cfg(debug_assertions)]
        debug!("RPC: getmemoryinfo");

        let mode = param_str(params, 0).unwrap_or("stats");

        match mode {
            "stats" => {
                // Get system memory information
                #[cfg(feature = "sysinfo")]
                {
                    use sysinfo::System;

                    // Use thread_local for better performance (no mutex contention)
                    thread_local! {
                        static CACHED_SYSTEM: std::cell::RefCell<(System, Instant, Value)> = {
                            let mut system = System::new();
                            system.refresh_memory();
                            let total_memory = system.total_memory();
                            let used_memory = system.used_memory();
                            let free_memory = system.free_memory();
                            let available_memory = system.available_memory();
                            let value =
                                memory_stats_value(used_memory, free_memory, total_memory, available_memory);
                            std::cell::RefCell::new((system, Instant::now(), value))
                        };
                    }

                    CACHED_SYSTEM.with(|cache| {
                        let mut cache = cache.borrow_mut();
                        let tuple_ref = &mut *cache;
                        let system: &mut System = &mut tuple_ref.0;
                        let last_refresh: &mut Instant = &mut tuple_ref.1;
                        let cached_value: &mut Value = &mut tuple_ref.2;

                        // Memory stats don't need millisecond accuracy, 5s is fine
                        if last_refresh.elapsed() >= CACHE_REFRESH_MEMORY {
                            system.refresh_memory();
                            let total_memory = system.total_memory();
                            let used_memory = system.used_memory();
                            let free_memory = system.free_memory();
                            let available_memory = system.available_memory();
                            let value = memory_stats_value(
                                used_memory,
                                free_memory,
                                total_memory,
                                available_memory,
                            );
                            *last_refresh = Instant::now();
                            *cached_value = value.clone();
                            Ok(value.clone())
                        } else {
                            Ok(cached_value.clone())
                        }
                    })
                }

                #[cfg(not(feature = "sysinfo"))]
                {
                    // Fallback: parse /proc/meminfo on Linux when sysinfo not available
                    #[cfg(target_os = "linux")]
                    {
                        if let Ok(stats) = read_proc_meminfo().await {
                            return Ok(memory_stats_value(
                                stats.used,
                                stats.free,
                                stats.total,
                                stats.available,
                            ));
                        }
                    }
                    let mut value = memory_stats_value(0, 0, 0, 0);
                    value["note"] =
                        json!("Memory statistics unavailable (sysinfo feature not enabled)");
                    Ok(value)
                }
            }
            "mallocinfo" => {
                // Bitcoin Core returns glibc malloc_info() XML here; we do not implement that.
                // Empty string keeps the result type compatible with callers that expect a string.
                Ok(json!(""))
            }
            _ => Err(RpcError::invalid_params(format!(
                "Invalid mode: {mode}. Must be 'stats' or 'mallocinfo'"
            ))),
        }
    }

    /// Get RPC server information
    ///
    /// Params: [] (no parameters)
    pub async fn getrpcinfo(&self, _params: &Value) -> RpcResult<Value> {
        #[cfg(debug_assertions)]
        debug!("RPC: getrpcinfo");

        use std::sync::OnceLock;
        static RPC_INFO_VALUE: OnceLock<Value> = OnceLock::new();
        Ok(RPC_INFO_VALUE
            .get_or_init(|| {
                json!({
                    "active_commands": crate::rpc::methods::CORE_RPC_METHODS,
                    "logpath": ""
                })
            })
            .clone())
    }

    /// Load a module at runtime (hot load)
    ///
    /// Params: ["name"] (module name)
    ///
    /// Discovery order:
    /// 1. Local modules_dir scan.
    /// 2. If not found locally, ask `blvm-marketplace` to fetch + install it, then retry.
    pub async fn loadmodule(&self, params: &Value) -> RpcResult<Value> {
        let mgr = self
            .module_manager
            .as_ref()
            .ok_or_else(|| RpcError::internal_error("Module system not available".to_string()))?;
        let name = params.get(0).and_then(|v| v.as_str()).ok_or_else(|| {
            RpcError::invalid_params("loadmodule requires module name".to_string())
        })?;
        Self::validate_module_name(name)?;
        Self::wait_for_module_ipc(mgr).await?;

        // Helper: try local discovery + load.
        let try_local = |manager: &mut ModuleManager| {
            let discovery = ModuleDiscovery::new(manager.modules_dir());
            discovery.discover_module(name)
        };

        // Phase 1: local discovery.  Hold lock only briefly so we can release before any
        // async inter-module call (avoids deadlock with ModuleRouter re-acquiring the lock).
        let (local_result, hub_arc) = {
            let mut manager = mgr.lock().await;
            let r = try_local(&mut manager);
            let h = manager.api_hub_arc();
            (r, h)
        };

        let discovered = match local_result {
            Ok(d) => d,
            Err(_local_err) => {
                // Marketplace fetch is opt-in (disabled by default) to prevent remote code load
                // via RPC. Enable with `with_marketplace_fetch(true)` in node configuration.
                if !self.marketplace_fetch_enabled {
                    return Err(RpcError::invalid_params(format!(
                        "Module '{name}' not found locally. Marketplace auto-fetch is disabled."
                    )));
                }
                // Module not found locally — ask marketplace to fetch + install it.
                // The module_manager lock is already released at this point.
                debug!(
                    "Module '{}' not found locally; asking blvm-marketplace to fetch it",
                    name
                );
                let fetch_result: Result<Vec<u8>, crate::module::traits::ModuleError> =
                    if let Some(hub) = hub_arc {
                        let node_api = hub.lock().await.node_api();
                        node_api
                            .call_module(
                                Some("blvm-marketplace"),
                                "fetch_module",
                                name.as_bytes().to_vec(),
                            )
                            .await
                    } else {
                        Err(crate::module::traits::ModuleError::OperationError(
                            "Module API hub not available".to_string(),
                        ))
                    };

                match fetch_result {
                    Ok(resp_bytes) => {
                        let resp: serde_json::Value =
                            serde_json::from_slice(&resp_bytes).unwrap_or_default();
                        if !resp
                            .get("installed")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                        {
                            let err_msg = resp
                                .get("error")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown marketplace error");
                            return Err(RpcError::internal_error(format!(
                                "Module '{name}' not found locally and marketplace install failed: {err_msg}"
                            )));
                        }
                        // Re-discover after marketplace install.
                        let mut manager = mgr.lock().await;
                        try_local(&mut manager).map_err(|e| {
                            RpcError::internal_error(format!(
                                "Module '{name}' installed by marketplace but still not discoverable: {e}"
                            ))
                        })?
                    }
                    Err(e) => {
                        return Err(RpcError::internal_error(format!(
                            "Module '{name}' not found locally and marketplace unavailable: {e}"
                        )));
                    }
                }
            }
        };

        let config = crate::module::loader::ModuleLoader::load_module_config(
            name,
            discovered.directory.join("config.toml"),
        )
        .map_err(|e| RpcError::internal_error(e.to_string()))?;

        {
            let mut manager = mgr.lock().await;
            match crate::module::loader::ModuleLoader::load_discovered_module(
                &mut manager,
                &discovered,
                config,
            )
            .await
            {
                Ok(()) => {}
                // Auto-load can win the race after IPC comes up. The module is
                // loaded, which is what `loadmodule` asked for.
                Err(e) if e.to_string().contains("already loaded") => {}
                Err(e) => return Err(RpcError::internal_error(e.to_string())),
            }
        }

        Ok(json!("Module loaded"))
    }

    /// Unload a module at runtime (hot unload)
    ///
    /// Params: ["name"] (module name)
    pub async fn unloadmodule(&self, params: &Value) -> RpcResult<Value> {
        let mgr = self
            .module_manager
            .as_ref()
            .ok_or_else(|| RpcError::internal_error("Module system not available".to_string()))?;
        let name = params.get(0).and_then(|v| v.as_str()).ok_or_else(|| {
            RpcError::invalid_params("unloadmodule requires module name".to_string())
        })?;
        let mut manager = mgr.lock().await;
        manager
            .unload_module(name)
            .await
            .map_err(|e| RpcError::internal_error(e.to_string()))?;
        Ok(json!("Module unloaded"))
    }

    /// Reload a module at runtime (hot reload)
    ///
    /// Params: ["name"] (module name)
    pub async fn reloadmodule(&self, params: &Value) -> RpcResult<Value> {
        let mgr = self
            .module_manager
            .as_ref()
            .ok_or_else(|| RpcError::internal_error("Module system not available".to_string()))?;
        let name = params.get(0).and_then(|v| v.as_str()).ok_or_else(|| {
            RpcError::invalid_params("reloadmodule requires module name".to_string())
        })?;
        Self::validate_module_name(name)?;
        Self::wait_for_module_ipc(mgr).await?;
        let mut manager = mgr.lock().await;
        let discovery = ModuleDiscovery::new(manager.modules_dir());
        let discovered = discovery
            .discover_module(name)
            .map_err(|e| RpcError::internal_error(e.to_string()))?;
        let config = crate::module::loader::ModuleLoader::load_module_config(
            name,
            discovered.directory.join("config.toml"),
        )
        .map_err(|e| RpcError::internal_error(e.to_string()))?;
        manager
            .reload_module(
                name,
                &discovered.binary_path,
                discovered.manifest.to_metadata(),
                config,
            )
            .await
            .map_err(|e| RpcError::internal_error(e.to_string()))?;
        Ok(json!("Module reloaded"))
    }

    /// Recent module API audit entries, oldest first within the returned window.
    ///
    /// Params: [limit] (optional number, default 100, capped at 1000)
    pub async fn getmoduleaudit(&self, params: &Value) -> RpcResult<Value> {
        debug!("RPC: getmoduleaudit");
        let limit = match params.get(0) {
            None => 100u64,
            Some(value) => value.as_u64().ok_or_else(|| {
                RpcError::invalid_params("getmoduleaudit limit must be a number".to_string())
            })?,
        };
        let limit = usize::try_from(limit).unwrap_or(usize::MAX).min(1000);
        let mgr = self
            .module_manager
            .as_ref()
            .ok_or_else(|| RpcError::internal_error("Module system not available".to_string()))?;
        let manager = mgr.lock().await;
        let Some(hub) = manager.api_hub_arc() else {
            return Ok(json!([]));
        };
        let entries = hub.lock().await.get_audit_log(limit);
        Ok(json!(entries))
    }

    /// List loaded modules
    ///
    /// Params: [] (no parameters)
    pub async fn listmodules(&self, _params: &Value) -> RpcResult<Value> {
        let mgr = self
            .module_manager
            .as_ref()
            .ok_or_else(|| RpcError::internal_error("Module system not available".to_string()))?;
        let manager = mgr.lock().await;
        let modules = manager.list_modules().await;
        Ok(json!(modules))
    }

    /// Get CLI specs from all loaded modules
    ///
    /// Returns { "sync-policy": {...}, "hello": {...} } for blvm to build dynamic CLI.
    /// Params: [] (no parameters)
    #[cfg(unix)]
    pub async fn getmoduleclispecs(&self, _params: &Value) -> RpcResult<Value> {
        let mgr = self
            .module_manager
            .as_ref()
            .ok_or_else(|| RpcError::internal_error("Module system not available".to_string()))?;
        let ipc_server = {
            let manager = mgr.lock().await;
            manager
                .ipc_server()
                .ok_or_else(|| RpcError::internal_error("IPC server not available".to_string()))?
        };
        let specs = ipc_server.lock().await.get_cli_specs().await;
        // Convert to JSON: use spec.name as key for blvm CLI building
        let mut result = serde_json::Map::new();
        for (_module_id, spec) in specs {
            if let Ok(v) = serde_json::to_value(&spec) {
                result.insert(spec.name.clone(), v);
            }
        }
        Ok(Value::Object(result))
    }

    #[cfg(not(unix))]
    pub async fn getmoduleclispecs(&self, _params: &Value) -> RpcResult<Value> {
        Ok(json!({}))
    }

    /// Run a module CLI subcommand
    ///
    /// Params: ["module_name", "subcommand", ...args]
    /// Returns: { "stdout": "...", "stderr": "...", "exit_code": 0 }
    #[cfg(unix)]
    pub async fn runmodulecli(&self, params: &Value) -> RpcResult<Value> {
        let mgr = self
            .module_manager
            .as_ref()
            .ok_or_else(|| RpcError::internal_error("Module system not available".to_string()))?;
        let ipc_server = {
            let manager = mgr.lock().await;
            manager
                .ipc_server()
                .ok_or_else(|| RpcError::internal_error("IPC server not available".to_string()))?
        };
        let module_name = params.get(0).and_then(|p| p.as_str()).ok_or_else(|| {
            RpcError::invalid_params("runmodulecli requires module_name".to_string())
        })?;
        Self::validate_module_name(module_name)?;
        let subcommand = params.get(1).and_then(|p| p.as_str()).ok_or_else(|| {
            RpcError::invalid_params("runmodulecli requires subcommand".to_string())
        })?;
        // Validate subcommand: no shell metacharacters
        if !subcommand
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
        {
            return Err(RpcError::invalid_params(
                "runmodulecli subcommand may only contain ASCII letters, digits, hyphens, underscores, and colons".to_string(),
            ));
        }
        let args: Vec<String> = params
            .as_array()
            .map(|a| {
                a.iter()
                    .skip(2)
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let payload = ipc_server
            .lock()
            .await
            .invoke_cli(module_name, subcommand, args)
            .await
            .map_err(|e| RpcError::internal_error(e.to_string()))?;
        match payload {
            crate::module::ipc::protocol::InvocationResultPayload::Cli {
                stdout,
                stderr,
                exit_code,
            } => Ok(json!({
                "stdout": stdout,
                "stderr": stderr,
                "exit_code": exit_code
            })),
            _ => Err(RpcError::internal_error(
                "Expected CLI result from module".to_string(),
            )),
        }
    }

    #[cfg(not(unix))]
    pub async fn runmodulecli(&self, _params: &Value) -> RpcResult<Value> {
        Ok(json!({}))
    }

    /// List available RPC methods
    ///
    /// Params: ["command"] (optional, specific command to get help for)
    pub async fn help(&self, params: &Value) -> RpcResult<Value> {
        debug!("RPC: help");

        // If specific command requested, return detailed help
        if let Some(command) = param_str(params, 0) {
            let help_text = match command {
                "stop" => {
                    "Stop Bitcoin node.\n\nResult:\n\"Bitcoin node stopping\" (string)\n\nExamples:\n> bitcoin-cli stop"
                }
                "uptime" => {
                    "Returns the total uptime of the server.\n\nResult:\nuptime (numeric) The number of seconds that the server has been running\n\nExamples:\n> bitcoin-cli uptime"
                }
                "getmemoryinfo" => {
                    "Returns an object containing information about memory usage.\n\nArguments:\n1. mode (string, optional, default=\"stats\") determines what kind of information is returned.\n   - \"stats\" returns general statistics about memory usage in the daemon.\n   - \"mallocinfo\" is accepted for Bitcoin Core compatibility; in BLVM it returns an empty string (glibc mallocinfo XML is not implemented). Use \"stats\" for usable memory figures.\n\nResult (mode \"stats\"):\n{\n  \"locked\": {               (json object) Information about locked memory manager\n    \"used\": xxxxx,          (numeric) Number of bytes used\n    \"free\": xxxxx,          (numeric) Number of bytes available in current arenas\n    \"total\": xxxxx,         (numeric) Total number of bytes managed\n    \"locked\": xxxxx,        (numeric) Amount of bytes that succeeded locking. If this number is smaller than total, locking pages failed at some point and key data could be swapped to disk.\n    \"chunks_used\": xxxxx,   (numeric) Number allocated chunks\n    \"chunks_free\": xxxxx,   (numeric) Number unused chunks\n  }\n}\n\nExamples:\n> bitcoin-cli getmemoryinfo"
                }
                "getrpcinfo" => {
                    "Returns details about the RPC server.\n\nResult:\n{\n  \"active_commands\" (array) All active commands\n  \"logpath\" (string) The complete file path to the debug log\n}\n\nExamples:\n> bitcoin-cli getrpcinfo"
                }
                "help" => {
                    "List all commands, or get help for a specified command.\n\nArguments:\n1. \"command\"     (string, optional) The command to get help on\n\nResult:\n\"text\"     (string) The help text\n\nExamples:\n> bitcoin-cli help\n> bitcoin-cli help getblock"
                }
                "logging" => {
                    "Gets and sets the logging configuration.\n\nArguments:\n1. \"include\" (array of strings, optional) A list of categories to add debug logging\n2. \"exclude\" (array of strings, optional) A list of categories to remove debug logging\n\nResult:\n{ (json object)\n  \"active\" (boolean) Whether debug logging is active\n}\n\nExamples:\n> bitcoin-cli logging [\"all\"]\n> bitcoin-cli logging [\"http\"] [\"net\"]"
                }
                "loadmodule" => {
                    "Load a module at runtime (hot load).\n\nArguments:\n1. \"name\" (string, required) Module name\n\nResult:\n\"Module loaded\" (string)\n\nExamples:\n> bitcoin-cli loadmodule \"simple-module\""
                }
                "unloadmodule" => {
                    "Unload a module at runtime (hot unload).\n\nArguments:\n1. \"name\" (string, required) Module name\n\nResult:\n\"Module unloaded\" (string)\n\nExamples:\n> bitcoin-cli unloadmodule \"simple-module\""
                }
                "reloadmodule" => {
                    "Reload a module at runtime (hot reload). Picks up new binary/config.\n\nArguments:\n1. \"name\" (string, required) Module name\n\nResult:\n\"Module reloaded\" (string)\n\nExamples:\n> bitcoin-cli reloadmodule \"simple-module\""
                }
                "listmodules" => {
                    "List loaded modules.\n\nResult:\n[\"module1\", \"module2\", ...] (array of strings)\n\nExamples:\n> bitcoin-cli listmodules"
                }
                "getmoduleclispecs" => {
                    "Get CLI specs from all loaded modules for dynamic CLI building.\n\nResult:\n{ \"sync-policy\": {...}, \"hello\": {...} } (object mapping CLI name to spec)\n\nExamples:\n> bitcoin-cli getmoduleclispecs"
                }
                "getmoduleaudit" => {
                    "Return recent module API audit entries.\n\nArguments:\n1. limit (numeric, optional, default=100) Number of newest entries to return. Capped at 1000.\n\nResult:\n[ { \"module_id\": \"...\", \"api_call\": \"...\", \"timestamp\": n, \"success\": true }, ... ]\n\nExamples:\n> bitcoin-cli getmoduleaudit\n> bitcoin-cli getmoduleaudit 20"
                }
                "runmodulecli" => {
                    "Run a module CLI subcommand.\n\nArguments:\n1. module_name (string, required) CLI name from getmoduleclispecs\n2. subcommand (string, required) Subcommand name\n3. ...args (strings, optional) Arguments for the subcommand\n\nResult:\n{ \"stdout\": \"...\", \"stderr\": \"...\", \"exit_code\": 0 }\n\nExamples:\n> bitcoin-cli runmodulecli \"sync-policy\" \"list\""
                }
                other => {
                    if HELP_COMMANDS.contains(&other) {
                        return Ok(json!(format!("{other}\n\nReturns the {other} result.")));
                    }
                    return Err(RpcError::invalid_params(format!(
                        "Unknown command: {command}"
                    )));
                }
            };
            Ok(json!(help_text.to_string()))
        } else {
            // No command specified, return list of all commands
            Ok(json!(HELP_COMMANDS.join("\n")))
        }
    }

    /// Control logging levels
    ///
    /// Params: ["include"], ["exclude"] (optional arrays of log categories)
    pub async fn logging(&self, params: &Value) -> RpcResult<Value> {
        debug!("RPC: logging");

        // Get include/exclude categories
        let _include = params
            .get(0)
            .and_then(|p| p.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let exclude = params
            .get(1)
            .and_then(|p| p.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        // Basic logging control implementation
        // Note: Full dynamic filter updates would require access to the global subscriber
        // which is complex. This implementation provides basic status and documents
        // the current filter state. For full control, the node would need to:
        // 1. Store a reference to the EnvFilter layer
        // 2. Provide methods to update the filter dynamically
        // 3. Rebuild the subscriber with the new filter

        // Check current filter state from environment
        use crate::utils::env_or_default;
        let current_filter = env_or_default("RUST_LOG", "info");

        // Determine if debug logging is active based on filter
        let _ = exclude;
        let active = current_filter.contains("debug") || current_filter.contains("trace");

        Ok(json!({
            "active": active,
            "current_filter": current_filter,
            "note": "Full dynamic filter updates require subscriber access. Use RUST_LOG environment variable for full control."
        }))
    }

    /// Get node health status
    ///
    /// Returns comprehensive health report for all node components
    pub async fn gethealth(&self, _params: &Value) -> RpcResult<Value> {
        debug!("RPC: gethealth");

        let checker = HealthChecker::new().with_uptime(self.start_time.elapsed().as_secs());
        let network_healthy = self
            .network_manager
            .as_ref()
            .map(|nm| nm.is_network_active())
            .unwrap_or(false);
        let storage_healthy = self
            .storage
            .as_ref()
            .and_then(|s| s.check_storage_bounds().ok())
            .unwrap_or(false);

        let (network_metrics, storage_metrics) = if let Some(ref metrics) = self.metrics {
            let collected = metrics.collect();
            (Some(collected.network), Some(collected.storage))
        } else {
            (None, None)
        };

        let report = checker.check_health(
            network_healthy,
            storage_healthy,
            true,
            network_metrics.as_ref(),
            storage_metrics.as_ref(),
        );

        serde_json::to_value(report).map_err(|e| {
            RpcError::internal_error(format!("Failed to serialize health report: {e}"))
        })
    }

    /// Get node metrics
    ///
    /// Returns comprehensive metrics for monitoring
    pub async fn getmetrics(&self, _params: &Value) -> RpcResult<Value> {
        debug!("RPC: getmetrics");

        if let Some(ref metrics) = self.metrics {
            let collected = metrics.collect();
            return serde_json::to_value(collected).map_err(|e| {
                RpcError::internal_error(format!("Failed to serialize metrics: {e}"))
            });
        }

        Ok(json!({
            "uptime_seconds": self.start_time.elapsed().as_secs(),
            "note": "MetricsCollector not configured on this RPC server"
        }))
    }
}

impl Default for ControlRpc {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod help_health_tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn help_logging_health_and_memory_follow_the_locks() {
        unsafe {
            std::env::set_var("RUST_LOG", "info");
        }
        let rpc = ControlRpc::new();
        let help = rpc.help(&json!(["getblock"])).await.unwrap();
        let text = help.as_str().unwrap();
        assert!(text.contains("getblock"));
        assert!(!text.contains("Unknown command"));

        let quiet = rpc.logging(&json!([])).await.unwrap();
        assert_eq!(quiet["active"], false);
        let net_only = rpc.logging(&json!([[], ["net"]])).await.unwrap();
        assert_eq!(net_only["active"], false);
        let excluded = rpc.logging(&json!([[], ["all"]])).await.unwrap();
        assert_eq!(excluded["active"], false);

        let health = rpc.gethealth(&json!([])).await.unwrap();
        let uptime = rpc.uptime(&json!([])).await.unwrap();
        assert_eq!(health["uptime_seconds"], uptime);
        let storage = health["components"]
            .as_array()
            .unwrap()
            .iter()
            .find(|component| component["component"] == "storage")
            .unwrap();
        assert_ne!(storage["status"], "Healthy");

        let memory = rpc.getmemoryinfo(&json!(["stats"])).await.unwrap();
        assert!(memory.get("used").is_some());
        assert_eq!(memory["locked"]["locked"], 0);
        assert!(memory["locked"].get("used").is_none());
        assert!(memory.get("chunks_used").is_none());
        assert_eq!(rpc.getmemoryinfo(&json!(["mallocinfo"])).await.unwrap(), "");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn module_cli_rpcs_answer_while_the_ipc_server_is_listening() {
        use crate::module::api::node_api::NodeApiImpl;
        use crate::module::manager::ModuleManager;
        use crate::storage::Storage;

        let temp = tempfile::tempdir().unwrap();
        let manager = Arc::new(tokio::sync::Mutex::new(ModuleManager::new(
            temp.path(),
            temp.path(),
            temp.path(),
        )));
        let socket = manager.lock().await.ipc_socket_path();
        let node = NodeApiImpl::new(Arc::new(Storage::new(temp.path().join("db")).unwrap()));
        manager
            .lock()
            .await
            .start(&socket, Arc::new(node))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !manager.lock().await.ipc_ready() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let rpc = ControlRpc::new().with_module_manager(Arc::clone(&manager));
        let specs = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            rpc.getmoduleclispecs(&json!([])),
        )
        .await
        .expect("getmoduleclispecs blocked on the IPC server")
        .unwrap();
        assert_eq!(specs, json!({}));
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            rpc.runmodulecli(&json!(["missing", "ping"])),
        )
        .await
        .expect("runmodulecli blocked on the IPC server")
        .unwrap_err();
        assert!(
            err.message.contains("No module with CLI name"),
            "{}",
            err.message
        );
        manager.lock().await.shutdown().await.unwrap();
    }
}
