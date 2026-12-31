//! Process-level sandboxing and resource limits
//!
//! Implements CPU, memory, and file descriptor limits for module processes.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;
use tracing::{debug, warn};

use crate::module::traits::ModuleError;

/// Resource limits for a module process
#[derive(Debug, Clone)]
pub struct ResourceLimits {
    /// Maximum CPU usage (percentage, 0-100)
    pub max_cpu_percent: Option<u32>,
    /// Maximum memory usage (bytes)
    pub max_memory_bytes: Option<u64>,
    /// Maximum number of file descriptors
    pub max_file_descriptors: Option<u32>,
    /// Maximum number of child processes
    pub max_child_processes: Option<u32>,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_cpu_percent: Some(50),                 // Default: 50% CPU
            max_memory_bytes: Some(512 * 1024 * 1024), // Default: 512 MB
            max_file_descriptors: Some(256),           // Default: 256 FDs
            max_child_processes: Some(10),             // Default: 10 child processes
        }
    }
}

/// Sandbox configuration for a module
#[derive(Debug, Clone)]
pub struct SandboxConfig {
    /// Allowed data directory (modules can only access this)
    pub allowed_data_dir: std::path::PathBuf,
    /// Resource limits
    pub resource_limits: ResourceLimits,
    /// Whether to enable strict sandboxing (OS-level restrictions)
    pub strict_mode: bool,
}

impl SandboxConfig {
    /// Create a new sandbox config with default limits
    pub fn new<P: AsRef<Path>>(data_dir: P) -> Self {
        Self {
            allowed_data_dir: data_dir.as_ref().to_path_buf(),
            resource_limits: ResourceLimits::default(),
            strict_mode: false, // Default relaxed policy; use [`Self::strict`] for stronger isolation.
        }
    }

    /// Strict sandbox: enables `strict_mode` (stronger OS-level restrictions where supported).
    pub fn strict<P: AsRef<Path>>(data_dir: P) -> Self {
        Self {
            allowed_data_dir: data_dir.as_ref().to_path_buf(),
            resource_limits: ResourceLimits::default(),
            strict_mode: true,
        }
    }

    /// Create a new sandbox config with resource limits from ModuleResourceLimitsConfig
    pub fn with_resource_limits<P: AsRef<Path>>(
        data_dir: P,
        config: &crate::config::ModuleResourceLimitsConfig,
    ) -> Self {
        let resource_limits = ResourceLimits {
            max_cpu_percent: Some(config.default_max_cpu_percent),
            max_memory_bytes: Some(config.default_max_memory_bytes),
            max_file_descriptors: Some(config.default_max_file_descriptors),
            max_child_processes: Some(config.default_max_child_processes),
        };
        Self {
            allowed_data_dir: data_dir.as_ref().to_path_buf(),
            resource_limits,
            strict_mode: false,
        }
    }
}

/// Process sandbox manager
pub struct ProcessSandbox {
    config: SandboxConfig,
    /// Previous `/proc/<pid>/stat` CPU samples for delta-based CPU % (Linux).
    cpu_samples: Mutex<HashMap<u32, CpuSample>>,
}

#[derive(Debug, Clone)]
struct CpuSample {
    utime: u64,
    stime: u64,
    sampled_at: Instant,
}

/// Compute CPU usage percentage from two `/proc` stat samples.
fn cpu_percent_from_samples(prev: &CpuSample, utime: u64, stime: u64, now: Instant) -> f64 {
    let delta_ticks = (utime + stime).saturating_sub(prev.utime + prev.stime);
    let delta_wall = now.duration_since(prev.sampled_at).as_secs_f64();
    if delta_wall <= 0.0 || delta_ticks == 0 {
        return 0.0;
    }
    #[cfg(all(unix, feature = "libc"))]
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    #[cfg(not(all(unix, feature = "libc")))]
    let hz = 100.0;
    if hz <= 0.0 {
        return 0.0;
    }
    ((delta_ticks as f64 / hz) / delta_wall * 100.0).clamp(0.0, 100.0)
}

impl ProcessSandbox {
    /// Create a new process sandbox
    pub fn new(config: SandboxConfig) -> Self {
        Self {
            config,
            cpu_samples: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(target_os = "windows")]
    fn apply_windows_job_limits(
        &self,
        pid: u32,
        limits: &ResourceLimits,
    ) -> Result<(), ModuleError> {
        use std::ptr::null_mut;

        #[allow(unused_imports)]
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        #[allow(unused_imports)]
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_BASIC_LIMIT_INFORMATION,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        #[allow(unused_imports)]
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };

        let job_name: Vec<u16> = format!("blvm-module-{}", pid)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let job_handle = unsafe { CreateJobObjectW(null_mut(), job_name.as_ptr()) };

        if job_handle.is_null()
            || job_handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
        {
            warn!(
                "Failed to create Windows job object for PID {}: {}",
                pid,
                std::io::Error::last_os_error()
            );
            return Err(ModuleError::op_err(
                "Failed to create job object",
                std::io::Error::last_os_error(),
            ));
        }

        // Job handle is intentionally not closed: limits persist while the job exists.
        // Closing would destroy the job and remove limits. Handles are freed when our process exits.

        let mut limit_info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };

        if let Some(max_memory) = limits.max_memory_bytes {
            limit_info.ProcessMemoryLimit = max_memory as usize;
            limit_info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        }

        if self.config.strict_mode {
            limit_info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }

        let result = unsafe {
            SetInformationJobObject(
                job_handle,
                JobObjectExtendedLimitInformation,
                &limit_info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };

        if result == 0 {
            warn!(
                "Failed to set job object limits for PID {}: {}",
                pid,
                std::io::Error::last_os_error()
            );
            return Err(ModuleError::op_err(
                "Failed to set job limits",
                std::io::Error::last_os_error(),
            ));
        }

        let process_handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_QUOTA | PROCESS_TERMINATE,
                0,
                pid,
            )
        };

        if process_handle.is_null()
            || process_handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
        {
            warn!(
                "Failed to open process {} for job assignment: {}",
                pid,
                std::io::Error::last_os_error()
            );
            return Err(ModuleError::op_err(
                "Failed to open process",
                std::io::Error::last_os_error(),
            ));
        }

        let assign_result = unsafe { AssignProcessToJobObject(job_handle, process_handle) };
        unsafe {
            CloseHandle(process_handle);
        }

        if assign_result == 0 {
            warn!(
                "Failed to assign process {} to job object: {}",
                pid,
                std::io::Error::last_os_error()
            );
            return Err(ModuleError::op_err(
                "Failed to assign process to job",
                std::io::Error::last_os_error(),
            ));
        }

        debug!(
            "Applied Windows job object limits for PID {} (memory: {:?})",
            pid, limits.max_memory_bytes
        );
        Ok(())
    }

    /// Apply resource limits to a process
    ///
    /// On Unix (Linux): uses `prlimit` for memory and file descriptors.
    /// CPU percentage is sampled by the process monitor (`monitor_resources`), not `prlimit`.
    /// On Windows: uses job objects (memory limit, kill-on-close). CPU percentage uses the same monitor.
    pub fn apply_limits(&self, pid: Option<u32>) -> Result<(), ModuleError> {
        let limits = &self.config.resource_limits;

        #[cfg(unix)]
        {
            if let Some(pid) = pid {
                // Use prlimit (Linux-specific) to set limits on another process
                #[cfg(all(feature = "libc", target_os = "linux"))]
                {
                    use libc::{RLIMIT_NOFILE, prlimit64, rlimit64};

                    // Do not apply RLIMIT_AS. That limit is virtual address space,
                    // and the configured budget is resident memory. A module can
                    // sit near 512MB of mappings with about 45MB RSS; the next
                    // thread then fails with EAGAIN and the process aborts.
                    // The resource monitor already compares RSS to max_memory_bytes.
                    let _ = limits.max_memory_bytes;

                    // Apply file descriptor limit using prlimit
                    if let Some(max_fds) = limits.max_file_descriptors {
                        let rlim = rlimit64 {
                            rlim_cur: max_fds as u64,
                            rlim_max: max_fds as u64,
                        };
                        unsafe {
                            if prlimit64(
                                pid as libc::pid_t,
                                RLIMIT_NOFILE,
                                &rlim,
                                std::ptr::null_mut(),
                            ) != 0
                            {
                                return Err(ModuleError::op_err(
                                    "Failed to set file descriptor limit",
                                    std::io::Error::last_os_error(),
                                ));
                            }
                            debug!("Set file descriptor limit for PID {}: {}", pid, max_fds);
                        }
                    }

                    // Do not apply RLIMIT_NPROC. On Linux that limit counts every
                    // process and thread of the real user id, not the children of
                    // this module. The default of 10 is already below the node's
                    // own thread count, so the module panics as soon as Tokio
                    // tries to start a worker (`OS can't spawn worker thread`).
                    // `max_child_processes` stays on the resource monitor.
                    let _ = limits.max_child_processes;

                    // CPU percentage is not a prlimit. The process monitor samples it.

                    // Return early since we've applied limits via prlimit
                    return Ok(());
                }

                // setrlimit applies to this process. Do not use it to "limit" a child.
                #[cfg(not(all(feature = "libc", target_os = "linux")))]
                {
                    let _ = pid;
                    return Err(ModuleError::OperationError(
                        "module resource limits require Linux prlimit; refusing to setrlimit on the node"
                            .to_string(),
                    ));
                }
            } else {
                debug!("No PID provided, skipping resource limit application");
            }
        }

        #[cfg(target_os = "windows")]
        {
            if let Some(pid) = pid {
                self.apply_windows_job_limits(pid, limits)?;
            } else {
                debug!("No PID provided, skipping Windows job object limits");
            }
        }

        #[cfg(all(not(unix), not(target_os = "windows")))]
        {
            debug!("Resource limits not supported on this platform");
        }

        Ok(())
    }

    /// Monitor process resource usage
    pub async fn monitor_resources(&self, pid: Option<u32>) -> Result<ResourceUsage, ModuleError> {
        #[cfg(target_os = "linux")]
        {
            if let Some(pid) = pid {
                // Read resource usage from /proc/<pid>/stat (Linux-specific)
                let proc_stat_path = format!("/proc/{pid}/stat");
                if let Ok(stat_content) = tokio::fs::read_to_string(&proc_stat_path).await {
                    let fields: Vec<&str> = stat_content.split_whitespace().collect();
                    if fields.len() >= 24 {
                        // Field 14 (index 13): utime - CPU time spent in user mode (clock ticks)
                        // Field 15 (index 14): stime - CPU time spent in kernel mode (clock ticks)
                        // Field 23 (index 22): rss - Resident Set Size (pages)
                        let _utime: u64 = fields.get(13).and_then(|s| s.parse().ok()).unwrap_or(0);
                        let _stime: u64 = fields.get(14).and_then(|s| s.parse().ok()).unwrap_or(0);
                        let rss_pages: u64 =
                            fields.get(22).and_then(|s| s.parse().ok()).unwrap_or(0);

                        // Get page size (typically 4096 bytes on Linux)
                        #[cfg(all(unix, feature = "libc"))]
                        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
                        #[cfg(not(all(unix, feature = "libc")))]
                        let page_size = 4096u64; // Default page size
                        let memory_bytes = rss_pages * page_size;

                        let now = Instant::now();
                        let cpu_percent = {
                            let mut samples =
                                self.cpu_samples.lock().unwrap_or_else(|e| e.into_inner());
                            let percent = samples
                                .get(&pid)
                                .map(|prev| cpu_percent_from_samples(prev, _utime, _stime, now))
                                .unwrap_or(0.0);
                            samples.insert(
                                pid,
                                CpuSample {
                                    utime: _utime,
                                    stime: _stime,
                                    sampled_at: now,
                                },
                            );
                            percent
                        };

                        // Count file descriptors from /proc/<pid>/fd
                        let fd_count = match tokio::fs::read_dir(format!("/proc/{pid}/fd")).await {
                            Ok(mut dir) => {
                                let mut count = 0u32;
                                while dir.next_entry().await.ok().flatten().is_some() {
                                    count = count.saturating_add(1);
                                }
                                count
                            }
                            Err(_) => 0,
                        };

                        // Child process count not tracked (would require /proc tree walk).
                        let child_processes = 0;

                        return Ok(ResourceUsage {
                            cpu_percent,
                            memory_bytes,
                            file_descriptors: fd_count,
                            child_processes,
                        });
                    }
                }

                // Fallback: return zeros if we can't read proc
                Ok(ResourceUsage {
                    cpu_percent: 0.0,
                    memory_bytes: 0,
                    file_descriptors: 0,
                    child_processes: 0,
                })
            } else {
                Ok(ResourceUsage {
                    cpu_percent: 0.0,
                    memory_bytes: 0,
                    file_descriptors: 0,
                    child_processes: 0,
                })
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            // Windows/macOS: /proc doesn't exist. Return zeros; future: use sysinfo or platform APIs.
            Ok(ResourceUsage {
                cpu_percent: 0.0,
                memory_bytes: 0,
                file_descriptors: 0,
                child_processes: 0,
            })
        }
    }

    /// Get sandbox configuration
    pub fn config(&self) -> &SandboxConfig {
        &self.config
    }
}

/// Current resource usage for a process
#[derive(Debug, Clone)]
pub struct ResourceUsage {
    /// CPU usage percentage
    pub cpu_percent: f64,
    /// Memory usage in bytes
    pub memory_bytes: u64,
    /// Number of open file descriptors
    pub file_descriptors: u32,
    /// Number of child processes
    pub child_processes: u32,
}

impl ResourceUsage {
    /// Check if resource usage exceeds limits
    pub fn exceeds_limits(&self, limits: &ResourceLimits) -> bool {
        if let Some(max_cpu) = limits.max_cpu_percent
            && self.cpu_percent > max_cpu as f64
        {
            return true;
        }
        if let Some(max_memory) = limits.max_memory_bytes
            && self.memory_bytes > max_memory
        {
            return true;
        }
        if let Some(max_fds) = limits.max_file_descriptors
            && self.file_descriptors > max_fds
        {
            return true;
        }
        if let Some(max_children) = limits.max_child_processes
            && self.child_processes > max_children
        {
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cpu_percent_from_samples() {
        let prev = CpuSample {
            utime: 100,
            stime: 50,
            sampled_at: Instant::now() - std::time::Duration::from_secs(1),
        };
        let now = Instant::now();
        let pct = cpu_percent_from_samples(&prev, 200, 100, now);
        // 150 ticks over ~1s at 100Hz ≈ 150% raw, clamped to 100
        assert!(pct > 0.0);
        assert!(pct <= 100.0);
    }

    #[cfg(all(target_os = "linux", feature = "libc"))]
    #[test]
    fn apply_limits_does_not_cap_nproc_at_the_child_count() {
        use std::process::{Command, Stdio};
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let sandbox = ProcessSandbox::new(SandboxConfig::new(std::env::temp_dir()));
        sandbox
            .apply_limits(Some(child.id()))
            .expect("apply limits");
        let limits = std::fs::read_to_string(format!("/proc/{}/limits", child.id())).unwrap();
        let nproc = limits
            .lines()
            .find(|line| line.starts_with("Max processes"))
            .expect("Max processes line");
        let soft = nproc.split_whitespace().nth(2).unwrap_or("");
        let address = limits
            .lines()
            .find(|line| line.starts_with("Max address space"))
            .expect("Max address space line");
        let address_soft = address.split_whitespace().nth(3).unwrap_or("");
        let _ = child.kill();
        let _ = child.wait();
        assert_ne!(
            soft, "10",
            "RLIMIT_NPROC must not be set to max_child_processes: {nproc}"
        );
        assert_ne!(
            address_soft, "524288",
            "RLIMIT_AS must not be set to the RSS budget: {address}"
        );
    }
}
