//! Module process spawning and management
//!
//! Handles spawning module processes as separate executables with process isolation.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::process::{Child, Command};
use tokio::time::{Duration, timeout};
use tracing::{debug, info, warn};

use crate::utils::retry::{RetryConfig, retry_async_with_backoff};

use crate::module::ipc::ModuleIpcClient;
#[cfg(unix)]
use crate::module::ipc::protocol::{MessageType, RequestMessage, RequestPayload};
use crate::module::sandbox::{FileSystemSandbox, ProcessSandbox, SandboxConfig};
use crate::module::traits::{ModuleContext, ModuleError};

/// Spawn and manage module processes
pub struct ModuleProcessSpawner {
    /// Base directory for module binaries
    pub modules_dir: PathBuf,
    /// Base directory for module data
    pub data_dir: PathBuf,
    /// IPC socket directory
    pub socket_dir: PathBuf,
    /// Process sandbox for resource limits
    process_sandbox: Option<Arc<ProcessSandbox>>,
    /// File system sandbox for access control
    filesystem_sandbox: Option<FileSystemSandbox>,
    /// Module resource limits configuration
    resource_limits_config: Option<crate::config::ModuleResourceLimitsConfig>,
}

impl ModuleProcessSpawner {
    /// Create a new module process spawner
    pub fn new<P: AsRef<Path>>(modules_dir: P, data_dir: P, socket_dir: P) -> Self {
        Self::with_config(modules_dir, data_dir, socket_dir, None)
    }

    /// Create a new module process spawner with resource limits configuration
    pub fn with_config<P: AsRef<Path>>(
        modules_dir: P,
        data_dir: P,
        socket_dir: P,
        resource_limits_config: Option<&crate::config::ModuleResourceLimitsConfig>,
    ) -> Self {
        let data_dir_path = data_dir.as_ref().to_path_buf();

        // Get resource limits from config or use defaults
        let limits_config = resource_limits_config
            .cloned()
            .unwrap_or_else(crate::config::ModuleResourceLimitsConfig::default);

        // Initialize sandboxes with config
        let sandbox_config = SandboxConfig::with_resource_limits(&data_dir_path, &limits_config);
        let process_sandbox = Some(Arc::new(ProcessSandbox::new(sandbox_config)));
        let filesystem_sandbox = Some(FileSystemSandbox::new(&data_dir_path));

        Self {
            modules_dir: modules_dir.as_ref().to_path_buf(),
            data_dir: data_dir_path,
            socket_dir: socket_dir.as_ref().to_path_buf(),
            process_sandbox,
            filesystem_sandbox,
            resource_limits_config: Some(limits_config),
        }
    }

    /// Shared sandbox so the process monitor can sample the CPU limit.
    pub fn process_sandbox(&self) -> Option<Arc<ProcessSandbox>> {
        self.process_sandbox.clone()
    }

    /// Spawn a module process
    pub async fn spawn(
        &self,
        module_name: &str,
        binary_path: &Path,
        context: ModuleContext,
        ipc_protocol: u32,
    ) -> Result<ModuleProcess, ModuleError> {
        info!("Spawning module process: {}", module_name);

        // Verify binary exists
        if !binary_path.exists() {
            return Err(ModuleError::ModuleNotFound(format!(
                "Module binary not found: {binary_path:?}"
            )));
        }

        // Create module data directory
        let module_data_dir = self.data_dir.join(module_name);
        std::fs::create_dir_all(&module_data_dir).map_err(|e| {
            ModuleError::InitializationError(format!("Failed to create module data directory: {e}"))
        })?;

        // Validate data directory is within sandbox
        if let Some(ref fs_sandbox) = self.filesystem_sandbox {
            fs_sandbox.validate_path(&module_data_dir)?;
        }

        // Use node's IPC socket path from context (modules connect to node; node listens on one socket)
        let socket_path = PathBuf::from(&context.socket_path);

        // Spawn the process. The child does not inherit the node environment.
        let mut command = Command::new(binary_path);
        command
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("MODULE_NAME", module_name)
            .env("MODULE_ID", &context.module_id)
            .env("MODULE_IPC_PROTOCOL", ipc_protocol.to_string())
            .env("SOCKET_PATH", &socket_path)
            .env("DATA_DIR", &module_data_dir);

        // Add module config as environment variables
        for (key, value) in &context.config {
            let env_key = sanitize_module_env_key(key);
            if env_key.is_empty() {
                continue;
            }
            command.env(format!("MODULE_CONFIG_{env_key}"), value);
        }

        debug!("{}", spawn_log_line(module_name, binary_path));

        // The Landlock ruleset is an OwnedFd. arm_tokio captures only the raw
        // descriptor, so the guard must stay open through spawn. Dropping it
        // first leaves the child with errno 77 (EBADFD) in pre_exec.
        #[cfg(target_os = "linux")]
        let _landlock = {
            let generation =
                crate::module::sandbox::landlock::SandboxGeneration::from_ipc_protocol(
                    ipc_protocol,
                )
                .map_err(|e| {
                    ModuleError::InitializationError(format!(
                        "refusing to spawn module {module_name}: {e}"
                    ))
                })?;
            let landlock = crate::module::sandbox::landlock::ModuleLandlock::prepare(
                binary_path,
                &module_data_dir,
                &socket_path,
                &self.modules_dir,
                generation,
            )
            .map_err(|e| {
                ModuleError::InitializationError(format!(
                    "refusing to spawn module {module_name} without a Landlock domain: {e}"
                ))
            })?;
            landlock.arm_tokio(&mut command);
            landlock
        };

        let mut child = command.spawn().map_err(|e| {
            ModuleError::InitializationError(format!("Failed to spawn module process: {e}"))
        })?;
        let stderr_tail = drain_module_stderr(module_name, child.stderr.take());

        // Apply resource limits if sandbox is configured. A failure kills the child.
        if let Some(ref sandbox) = self.process_sandbox {
            let pid = child.id();
            if let Err(e) = sandbox.apply_limits(pid) {
                let _ = child.kill().await;
                return Err(ModuleError::InitializationError(format!(
                    "refusing to run module {module_name} without resource limits: {e}"
                )));
            }
        }

        // Wait a moment for process to start (from config)
        let startup_wait = self
            .resource_limits_config
            .as_ref()
            .map(|c| c.module_startup_wait_millis)
            .unwrap_or(100);
        tokio::time::sleep(Duration::from_millis(startup_wait)).await;
        if let Some(status) = child.try_wait().map_err(|e| {
            ModuleError::InitializationError(format!("Failed to check module process: {e}"))
        })? {
            return Err(ModuleError::InitializationError(format!(
                "Module {module_name} exited during startup ({status}){}",
                stderr_suffix(&stderr_tail)
            )));
        }

        // Wait for socket to be created (with timeout from config)
        let socket_timeout = self
            .resource_limits_config
            .as_ref()
            .map(|c| c.module_socket_timeout_seconds)
            .unwrap_or(5);
        let socket_ready = timeout(
            Duration::from_secs(socket_timeout),
            self.wait_for_socket(&socket_path),
        )
        .await;
        match socket_ready {
            Ok(Ok(_)) => {
                info!("Module {} socket ready", module_name);
            }
            Ok(Err(e)) => {
                let _ = child.kill().await;
                return Err(ModuleError::InitializationError(format!(
                    "Failed to wait for module socket: {e}"
                )));
            }
            Err(_) => {
                let _ = child.kill().await;
                return Err(ModuleError::Timeout);
            }
        }

        // Connect to the node IPC (modules connect to node; spawner connects for heartbeat)
        let mut ipc_client = ModuleIpcClient::connect(&socket_path)
            .await
            .map_err(|e| {
                let _ = child.start_kill();
                ModuleError::IpcError(format!("Failed to connect to node IPC: {e}"))
            })?;

        // Send handshake so node registers this connection (for heartbeat)
        #[cfg(unix)]
        {
            let version = context
                .config
                .get("version")
                .cloned()
                .unwrap_or_else(|| "0.1.0".to_string());
            let handshake = RequestMessage {
                correlation_id: 1,
                request_type: MessageType::Handshake,
                payload: RequestPayload::Handshake {
                    module_id: context.module_id.clone(),
                    module_name: module_name.to_string(),
                    version,
                },
            };
            let response = ipc_client
                .request(handshake)
                .await
                .map_err(|e| {
                    let _ = child.start_kill();
                    ModuleError::IpcError(format!("Failed to send handshake: {e}"))
                })?;
            if !response.success {
                let _ = child.start_kill();
                return Err(ModuleError::IpcError(
                    response
                        .error
                        .unwrap_or_else(|| "Handshake failed".to_string()),
                ));
            }
        } // end #[cfg(unix)] handshake block

        // Handshake can succeed and the process can still die a moment later.
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Some(status) = child.try_wait().map_err(|e| {
            ModuleError::InitializationError(format!("Failed to check module process: {e}"))
        })? {
            return Err(ModuleError::InitializationError(format!(
                "Module {module_name} exited after handshake ({status}){}",
                stderr_suffix(&stderr_tail)
            )));
        }

        let client = Some(ipc_client);

        Ok(ModuleProcess {
            module_name: module_name.to_string(),
            process: child,
            socket_path,
            client,
            chain_tip_heartbeat: true,
        })
    }

    /// Wait for socket/pipe to be ready (Unix: file exists, Windows: connect succeeds)
    async fn wait_for_socket(&self, socket_path: &Path) -> Result<(), ModuleError> {
        let check_interval = self
            .resource_limits_config
            .as_ref()
            .map(|c| c.module_socket_check_interval_millis)
            .unwrap_or(100);
        let max_attempts = self
            .resource_limits_config
            .as_ref()
            .map(|c| c.module_socket_max_attempts)
            .unwrap_or(50);

        let path = socket_path.to_path_buf();
        let config = RetryConfig::new(
            max_attempts.try_into().unwrap_or(u32::MAX),
            Duration::from_millis(check_interval),
        );

        retry_async_with_backoff(&config, || {
            let p = path.clone();
            async move {
                #[cfg(unix)]
                if p.exists() {
                    return Ok(());
                }
                #[cfg(windows)]
                if ModuleIpcClient::connect(&p).await.is_ok() {
                    return Ok(());
                }
                Err(SocketNotReady)
            }
        })
        .await
        .map_err(|_| {
            ModuleError::InitializationError(
                "Module socket/pipe did not appear within timeout".to_string(),
            )
        })
    }
}

fn drain_module_stderr(
    module_name: &str,
    stderr: Option<tokio::process::ChildStderr>,
) -> std::sync::Arc<std::sync::Mutex<String>> {
    let tail = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let Some(stderr) = stderr else {
        return tail;
    };
    let module_name = module_name.to_string();
    let tail_for_task = std::sync::Arc::clone(&tail);
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            warn!("module {module_name}: {line}");
            if let Ok(mut buf) = tail_for_task.lock() {
                if buf.len() < 4000 {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(&line);
                }
            }
        }
    });
    tail
}

fn stderr_suffix(tail: &std::sync::Arc<std::sync::Mutex<String>>) -> String {
    let text = tail.lock().map(|buf| buf.clone()).unwrap_or_default();
    if text.is_empty() {
        String::new()
    } else {
        format!(": {text}")
    }
}

/// Spawn log text. It names the module and the binary only. The `Command`
/// debug format includes `MODULE_CONFIG_*` values, so it is not logged.
fn spawn_log_line(module_name: &str, binary_path: &Path) -> String {
    format!("Spawning module process {module_name} binary {binary_path:?}")
}

/// `MODULE_CONFIG_*` keys are ASCII letters, digits, and underscores.
fn sanitize_module_env_key(key: &str) -> String {
    key.chars()
        .filter_map(|c| {
            if c.is_ascii_alphanumeric() {
                Some(c.to_ascii_uppercase())
            } else if c == '_' || c == '-' {
                Some('_')
            } else {
                None
            }
        })
        .collect()
}

/// Used with retry_async_with_backoff when socket is not yet ready (Display required).
struct SocketNotReady;
impl std::fmt::Display for SocketNotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "socket not ready")
    }
}

/// Running module process
pub struct ModuleProcess {
    /// Module name
    pub module_name: String,
    /// Child process handle
    pub process: Child,
    /// IPC socket path
    pub socket_path: PathBuf,
    /// IPC client connection (optional, may be dropped for cleanup)
    client: Option<ModuleIpcClient>,
    chain_tip_heartbeat: bool,
}

impl ModuleProcess {
    pub(crate) fn set_chain_tip_heartbeat(&mut self, enabled: bool) {
        self.chain_tip_heartbeat = enabled;
    }

    pub(crate) fn heartbeat_client_mut(&mut self) -> Option<&mut ModuleIpcClient> {
        if self.chain_tip_heartbeat {
            self.client_mut()
        } else {
            None
        }
    }

    /// Get the process ID
    pub fn id(&self) -> Option<u32> {
        self.process.id()
    }

    /// Check if process is still running
    pub fn is_running(&mut self) -> bool {
        !matches!(self.process.try_wait(), Ok(Some(_)))
    }

    /// Wait for process to exit
    pub async fn wait(&mut self) -> Result<Option<std::process::ExitStatus>, ModuleError> {
        self.process
            .wait()
            .await
            .map_err(|e| ModuleError::op_err("Failed to wait for process", e))
            .map(Some)
    }

    /// Kill the process
    pub async fn kill(&mut self) -> Result<(), ModuleError> {
        debug!("Killing module process: {}", self.module_name);

        if let Err(e) = self.process.kill().await {
            warn!("Failed to kill module process {}: {}", self.module_name, e);
        }

        // Wait for process to exit
        let _ = self.process.wait().await;

        // `socket_path` is the node's shared IPC socket. Unlinking it here
        // leaves the listener alive for modules that already connected, and
        // every later load waits for a path that no longer exists.
        Ok(())
    }

    /// Get IPC client (mutable)
    pub fn client_mut(&mut self) -> Option<&mut ModuleIpcClient> {
        self.client.as_mut()
    }

    /// Take IPC client (for cleanup)
    pub fn take_client(&mut self) -> Option<ModuleIpcClient> {
        self.client.take()
    }
}

#[cfg(test)]
mod tests {
    use super::spawn_log_line;
    use std::path::Path;
    use tokio::process::Command;

    #[test]
    fn spawn_log_does_not_include_module_config() {
        let mut command = Command::new("true");
        command
            .env_clear()
            .env("MODULE_CONFIG_API_KEY", "super-secret-value");
        let line = spawn_log_line("demo", Path::new("demo"));
        let rendered = format!("{command:?}");
        assert!(rendered.contains("super-secret-value"));
        assert!(!line.contains("super-secret-value"));
        assert!(!line.contains("MODULE_CONFIG"));
        assert!(line.contains("demo"));
    }
}
