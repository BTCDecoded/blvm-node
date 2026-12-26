//! Module process health monitoring
//!
//! Monitors module processes for crashes and health issues.

use tokio::sync::mpsc;
use tokio::time::Duration;
use tracing::{debug, error, info, warn};

use crate::module::process::spawner::ModuleProcess;
use crate::module::sandbox::process::{ProcessSandbox, ResourceLimits};
use crate::module::traits::ModuleError;
use std::sync::Arc;

/// Module health monitor
pub struct ModuleProcessMonitor {
    /// Monitoring interval
    interval: Duration,
    /// Crash notification channel
    crash_tx: mpsc::UnboundedSender<(String, ModuleError)>,
}

/// Module health status
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ModuleHealth {
    /// Module is healthy
    Healthy,
    /// Module is unresponsive
    Unresponsive,
    /// Module has crashed
    Crashed(String),
}

impl ModuleProcessMonitor {
    /// Create a new module process monitor
    pub fn new(crash_tx: mpsc::UnboundedSender<(String, ModuleError)>) -> Self {
        Self {
            interval: Duration::from_secs(5),
            crash_tx,
        }
    }

    /// Set monitoring interval
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Start monitoring a module
    pub async fn monitor_module(
        &self,
        module_name: String,
        mut process: ModuleProcess,
    ) -> Result<(), ModuleError> {
        info!("Starting health monitoring for module: {}", module_name);

        let mut ticker = tokio::time::interval(self.interval);

        loop {
            ticker.tick().await;

            // Check if process is still running
            if !process.is_running() {
                // Process exited, check exit status
                match process.wait().await? {
                    Some(status) => {
                        if status.success() {
                            info!("Module {} exited normally", module_name);
                        } else {
                            let error_msg = format!(
                                "Module {} exited with error: {:?}",
                                module_name,
                                status.code()
                            );
                            error!("{}", error_msg);

                            let _ = self
                                .crash_tx
                                .send((module_name.clone(), ModuleError::ModuleCrashed(error_msg)));
                        }
                        return Ok(());
                    }
                    None => {
                        warn!("Module {} process status unknown", module_name);
                        return Ok(());
                    }
                }
            }

            if process.ipc_session_alive().await {
                debug!("Module {} heartbeat OK", module_name);
            } else {
                warn!("Module {} has no active IPC session", module_name);
            }

            // Loop continues to next iteration
        }
    }

    /// Start monitoring a module (with shared process via Arc<Mutex<>>)
    pub async fn monitor_module_shared(
        &self,
        module_name: String,
        shared_process: Arc<tokio::sync::Mutex<ModuleProcess>>,
        resource_sandbox: Option<Arc<ProcessSandbox>>,
    ) -> Result<(), ModuleError> {
        info!("Starting health monitoring for module: {}", module_name);

        let mut ticker = tokio::time::interval(self.interval);

        loop {
            ticker.tick().await;

            // Check if process is still running
            let is_running = {
                let mut process_guard = shared_process.lock().await;
                process_guard.is_running()
            };

            if !is_running {
                // Process exited, check exit status
                let exit_status = {
                    let mut process_guard = shared_process.lock().await;
                    process_guard.wait().await?
                };

                match exit_status {
                    Some(status) => {
                        if status.success() {
                            info!("Module {} exited normally", module_name);
                        } else {
                            let error_msg = format!(
                                "Module {} exited with error: {:?}",
                                module_name,
                                status.code()
                            );
                            error!("{}", error_msg);

                            let _ = self
                                .crash_tx
                                .send((module_name.clone(), ModuleError::ModuleCrashed(error_msg)));
                        }
                        return Ok(());
                    }
                    None => {
                        warn!("Module {} process status unknown", module_name);
                        return Ok(());
                    }
                }
            }

            {
                let process_guard = shared_process.lock().await;
                if process_guard.ipc_session_alive().await {
                    debug!("Module {} heartbeat OK", module_name);
                } else {
                    warn!("Module {} has no active IPC session", module_name);
                }
            }

            if let Some(sandbox) = resource_sandbox.as_ref() {
                let pid = shared_process.lock().await.id();
                if let Some(pid) = pid {
                    match sandbox.monitor_resources(Some(pid)).await {
                        Ok(usage) => {
                            let configured = &sandbox.config().resource_limits;
                            let cpu_limits = ResourceLimits {
                                max_cpu_percent: configured.max_cpu_percent,
                                max_memory_bytes: None,
                                max_file_descriptors: None,
                                max_child_processes: None,
                            };
                            if cpu_limits.max_cpu_percent.is_some()
                                && usage.exceeds_limits(&cpu_limits)
                            {
                                let error_msg = format!(
                                    "Module {module_name} exceeded CPU limit: {:.1}% > {}%",
                                    usage.cpu_percent,
                                    cpu_limits.max_cpu_percent.unwrap_or(0)
                                );
                                warn!("{error_msg}");
                                let _ = shared_process.lock().await.kill().await;
                                let _ = self.crash_tx.send((
                                    module_name.clone(),
                                    ModuleError::ModuleCrashed(error_msg),
                                ));
                                return Ok(());
                            }
                        }
                        Err(e) => {
                            warn!("Module {module_name} CPU sample failed: {e}");
                        }
                    }
                }
            }

            // Loop continues to next iteration
        }
    }

    /// Check module health
    pub fn check_health(process: &mut ModuleProcess) -> ModuleHealth {
        if !process.is_running() {
            ModuleHealth::Crashed("Process exited".to_string())
        } else {
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    if handle.block_on(process.ipc_session_alive()) {
                        ModuleHealth::Healthy
                    } else {
                        ModuleHealth::Unresponsive
                    }
                }
                Err(_) => ModuleHealth::Healthy,
            }
        }
    }
}
