//! Landlock domain for a module process.
//!
//! The ruleset is built in the parent. After fork the child only runs syscalls:
//! `PR_SET_NO_NEW_PRIVS`, `landlock_restrict_self`, a seccomp filter, then
//! `close_range`. The syscall drops inherited sockets, including a UDP socket
//! the node already holds. The filesystem is an allow-list: the module data
//! directory, the module binary, and the system paths a dynamic loader needs.
//! Path rules use `O_PATH`. `/dev/null`, `/dev/urandom`, `/dev/zero`, and
//! `/opt/cuda` are optional: errno 77 on those fds is skipped so a container
//! root can still spawn. Loader directories, the binary, and the data directory
//! stay mandatory. The IPC socket directory must exist but gets no access.
//!
//! Two generations share that filesystem rule. [`SandboxGeneration::Compat`] is
//! a manifest with no `ipc_protocol` (every published module binary). Stream
//! TCP stays available, because those binaries call `socket` and `bind`
//! themselves. UDP stays denied. [`SandboxGeneration::Strict`] is
//! `ipc_protocol = 2`: Landlock handles TCP bind and connect and adds no port
//! rule, and `socket` is allowed only for `AF_UNIX`.

use std::fs::OpenOptions;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(all(target_os = "linux", feature = "libc"))]
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
#[cfg(all(target_os = "linux", feature = "libc"))]
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_EXECUTE: u64 = 1 << 0;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_WRITE_FILE: u64 = 1 << 1;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_READ_FILE: u64 = 1 << 2;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_READ_DIR: u64 = 1 << 3;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_REMOVE_DIR: u64 = 1 << 4;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_REMOVE_FILE: u64 = 1 << 5;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_MAKE_CHAR: u64 = 1 << 6;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_MAKE_DIR: u64 = 1 << 7;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_MAKE_REG: u64 = 1 << 8;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_MAKE_SOCK: u64 = 1 << 9;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_MAKE_FIFO: u64 = 1 << 10;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_MAKE_BLOCK: u64 = 1 << 11;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_REFER: u64 = 1 << 13;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_TRUNCATE: u64 = 1 << 14;
#[cfg(all(target_os = "linux", feature = "libc"))]
const FS_IOCTL_DEV: u64 = 1 << 15;

#[cfg(all(target_os = "linux", feature = "libc"))]
const NET_BIND_TCP: u64 = 1 << 0;
#[cfg(all(target_os = "linux", feature = "libc"))]
const NET_CONNECT_TCP: u64 = 1 << 1;

#[cfg(all(target_os = "linux", feature = "libc"))]
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
#[cfg(all(target_os = "linux", feature = "libc"))]
const SCOPE_SIGNAL: u64 = 1 << 1;

#[cfg(all(target_os = "linux", feature = "libc"))]
const RO_DIRS: &[&str] = &["/usr", "/lib", "/lib64", "/etc"];
#[cfg(all(target_os = "linux", feature = "libc"))]
const RO_FILES: &[&str] = &["/dev/urandom", "/dev/zero"];

/// Which network policy the child gets. Selected from the manifest before spawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxGeneration {
    /// Published binaries. `AF_UNIX` and `AF_INET`/`AF_INET6` stream sockets.
    Compat,
    /// `ipc_protocol = 2`. Unix sockets only.
    Strict,
}

impl SandboxGeneration {
    pub fn from_ipc_protocol(protocol: u32) -> io::Result<Self> {
        match protocol {
            0 => Ok(Self::Compat),
            2 => Ok(Self::Strict),
            other => Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("module ipc_protocol {other} is not a supported generation"),
            )),
        }
    }

    fn allows_inet_stream(self) -> bool {
        matches!(self, Self::Compat)
    }
}

/// Ruleset fd. Dropping it closes the fd. It must stay open until the child
/// has called `landlock_restrict_self`.
pub struct ModuleLandlock {
    fd: OwnedFd,
    allow_inet_stream: bool,
}

#[cfg(all(target_os = "linux", feature = "libc"))]
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[cfg(all(target_os = "linux", feature = "libc"))]
#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

impl ModuleLandlock {
    /// Build a ruleset for one module. Fails when Landlock cannot deny TCP.
    ///
    /// `modules_dir` is the directory that holds `.master_key`. It is never
    /// granted, including when the module binary lives directly inside it.
    pub fn prepare(
        binary: &Path,
        data_dir: &Path,
        socket_path: &Path,
        modules_dir: &Path,
        generation: SandboxGeneration,
    ) -> io::Result<Self> {
        #[cfg(not(all(target_os = "linux", feature = "libc")))]
        {
            let _ = (binary, data_dir, socket_path, modules_dir, generation);
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "refusing to spawn a module without Landlock",
            ));
        }
        #[cfg(all(target_os = "linux", feature = "libc"))]
        {
            prepare_linux(binary, data_dir, socket_path, modules_dir, generation)
        }
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Install the domain on a Tokio child. The ruleset fd must outlive `spawn`.
    pub fn arm_tokio(&self, command: &mut tokio::process::Command) {
        #[cfg(unix)]
        {
            let fd = self.raw_fd();
            let allow_inet_stream = self.allow_inet_stream;
            // SAFETY: the child runs only `landlock_restrict_self`. No allocation.
            unsafe {
                command.pre_exec(move || restrict_fd(fd, allow_inet_stream));
            }
        }
        #[cfg(not(unix))]
        {
            let _ = command;
        }
    }

    /// Same domain for a std child. Used by the sandbox test.
    #[cfg(unix)]
    pub fn arm_std(&self, command: &mut Command) {
        use std::os::unix::process::CommandExt;
        let fd = self.raw_fd();
        let allow_inet_stream = self.allow_inet_stream;
        // SAFETY: the child runs only `landlock_restrict_self`. No allocation.
        unsafe {
            command.pre_exec(move || restrict_fd(fd, allow_inet_stream));
        }
    }
}

/// Enact `fd` on the calling thread. Safe to run after `fork`.
pub fn restrict_fd(fd: RawFd, allow_inet_stream: bool) -> io::Result<()> {
    #[cfg(all(target_os = "linux", feature = "libc"))]
    {
        let rc = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let rc = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, fd, 0) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        install_io_uring_deny()?;
        install_socket_filter(allow_inet_stream)?;
        // Drop inherited sockets after the Landlock fd has been used.
        // The glibc wrapper is `close_range@GLIBC_2.34`. The aarch64 release
        // links glibc 2.31, so use the syscall, as with landlock_restrict_self.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3 as libc::c_long,
                u32::MAX as libc::c_long,
                0,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(all(target_os = "linux", feature = "libc")))]
    {
        let _ = (fd, allow_inet_stream);
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "Landlock requires Linux",
        ))
    }
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn prepare_linux(
    binary: &Path,
    data_dir: &Path,
    socket_path: &Path,
    modules_dir: &Path,
    generation: SandboxGeneration,
) -> io::Result<ModuleLandlock> {
    let abi = landlock_abi()?;
    if generation == SandboxGeneration::Strict && abi < 4 {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            format!("Landlock ABI {abi} cannot deny TCP; refusing to spawn"),
        ));
    }
    let fs = fs_mask(abi);
    let net = if generation.allows_inet_stream() {
        0
    } else {
        NET_BIND_TCP | NET_CONNECT_TCP
    };
    let scoped = if abi >= 6 {
        SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL
    } else {
        0
    };
    let fd = create_ruleset(fs, net, scoped)?;
    let ruleset = ModuleLandlock {
        fd,
        allow_inet_stream: generation.allows_inet_stream(),
    };

    let ro = FS_READ_FILE | FS_READ_DIR | FS_EXECUTE;
    for path in RO_DIRS {
        add_if_exists(&ruleset, Path::new(path), ro)?;
    }
    // GPU builds link libcudart from here. The loader has to read it.
    add_optional(&ruleset, Path::new("/opt/cuda"), ro)?;
    add_optional(&ruleset, Path::new("/opt/cuda/lib64"), ro)?;
    for path in RO_FILES {
        add_optional(&ruleset, Path::new(path), FS_READ_FILE)?;
    }
    add_optional(
        &ruleset,
        Path::new("/dev/null"),
        FS_READ_FILE | FS_WRITE_FILE | FS_TRUNCATE,
    )?;

    let data_dir = data_dir.canonicalize()?;
    let modules_dir = modules_dir
        .canonicalize()
        .unwrap_or_else(|_| modules_dir.to_path_buf());
    if data_dir == Path::new("/") || data_dir == modules_dir || modules_dir.starts_with(&data_dir) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "module data directory would expose the modules directory",
        ));
    }
    add_path(&ruleset, &data_dir, fs)?;

    let binary = binary.canonicalize()?;
    add_path(&ruleset, &binary, FS_READ_FILE | FS_EXECUTE)?;
    if let Some(parent) = binary.parent() {
        let parent = parent
            .canonicalize()
            .unwrap_or_else(|_| parent.to_path_buf());
        if parent != Path::new("/") && parent != modules_dir && !modules_dir.starts_with(&parent) {
            add_path(&ruleset, &parent, ro)?;
        }
    }

    // `fs_mask` leaves connecting to a Unix socket alone, so the child needs no
    // rule here. A grant would expose whatever else shares that directory.
    socket_parent(socket_path)?;

    Ok(ruleset)
}

#[cfg(all(target_os = "linux", feature = "libc"))]
const BPF_LD: u16 = 0x20;
#[cfg(all(target_os = "linux", feature = "libc"))]
const BPF_JEQ: u16 = 0x15;
#[cfg(all(target_os = "linux", feature = "libc"))]
const BPF_JGE: u16 = 0x35;
#[cfg(all(target_os = "linux", feature = "libc"))]
const BPF_RET: u16 = 0x06;
#[cfg(all(target_os = "linux", feature = "libc"))]
const BPF_ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
#[cfg(all(target_os = "linux", feature = "libc"))]
const BPF_DENY: u32 = libc::SECCOMP_RET_ERRNO | (libc::EPERM as u32);
/// x32 syscalls set bit 30 of `seccomp_data.nr`. Native numbers stay below it.
#[cfg(all(target_os = "linux", feature = "libc", target_arch = "x86_64"))]
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

#[cfg(all(target_os = "linux", feature = "libc"))]
fn bpf_stmt(code: u16, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn bpf_jump(code: u16, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

/// io_uring_setup/enter/register are 425/426/427 on both arches.
#[cfg(all(
    target_os = "linux",
    feature = "libc",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn io_uring_deny_filter() -> Vec<libc::sock_filter> {
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7;
    #[cfg(target_arch = "x86_64")]
    {
        vec![
            bpf_stmt(BPF_LD, 4),
            bpf_jump(BPF_JEQ, AUDIT_ARCH, 0, 6),
            bpf_stmt(BPF_LD, 0),
            bpf_jump(BPF_JGE, X32_SYSCALL_BIT, 4, 0),
            bpf_jump(BPF_JEQ, 425, 3, 0),
            bpf_jump(BPF_JEQ, 426, 2, 0),
            bpf_jump(BPF_JEQ, 427, 1, 0),
            bpf_stmt(BPF_RET, BPF_ALLOW),
            bpf_stmt(BPF_RET, BPF_DENY),
        ]
    }
    #[cfg(target_arch = "aarch64")]
    {
        vec![
            bpf_stmt(BPF_LD, 4),
            bpf_jump(BPF_JEQ, AUDIT_ARCH, 0, 5),
            bpf_stmt(BPF_LD, 0),
            bpf_jump(BPF_JEQ, 425, 3, 0),
            bpf_jump(BPF_JEQ, 426, 2, 0),
            bpf_jump(BPF_JEQ, 427, 1, 0),
            bpf_stmt(BPF_RET, BPF_ALLOW),
            bpf_stmt(BPF_RET, BPF_DENY),
        ]
    }
}

#[cfg(all(
    target_os = "linux",
    feature = "libc",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn unix_only_socket_filter() -> Vec<libc::sock_filter> {
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7;
    #[cfg(target_arch = "x86_64")]
    {
        vec![
            bpf_stmt(BPF_LD, 4),
            bpf_jump(BPF_JEQ, AUDIT_ARCH, 0, 6),
            bpf_stmt(BPF_LD, 0),
            bpf_jump(BPF_JGE, X32_SYSCALL_BIT, 4, 0),
            bpf_jump(BPF_JEQ, libc::SYS_socket as u32, 0, 2),
            bpf_stmt(BPF_LD, 16),
            bpf_jump(BPF_JEQ, libc::AF_UNIX as u32, 0, 1),
            bpf_stmt(BPF_RET, BPF_ALLOW),
            bpf_stmt(BPF_RET, BPF_DENY),
        ]
    }
    #[cfg(target_arch = "aarch64")]
    {
        vec![
            bpf_stmt(BPF_LD, 4),
            bpf_jump(BPF_JEQ, AUDIT_ARCH, 0, 5),
            bpf_stmt(BPF_LD, 0),
            bpf_jump(BPF_JEQ, libc::SYS_socket as u32, 0, 2),
            bpf_stmt(BPF_LD, 16),
            bpf_jump(BPF_JEQ, libc::AF_UNIX as u32, 0, 1),
            bpf_stmt(BPF_RET, BPF_ALLOW),
            bpf_stmt(BPF_RET, BPF_DENY),
        ]
    }
}

#[cfg(all(
    target_os = "linux",
    feature = "libc",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn inet_stream_socket_filter() -> Vec<libc::sock_filter> {
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7;
    #[cfg(target_arch = "x86_64")]
    {
        vec![
            bpf_stmt(BPF_LD, 4),
            bpf_jump(BPF_JEQ, AUDIT_ARCH, 0, 11),
            bpf_stmt(BPF_LD, 0),
            bpf_jump(BPF_JGE, X32_SYSCALL_BIT, 9, 0),
            bpf_jump(BPF_JEQ, libc::SYS_socket as u32, 0, 7),
            bpf_stmt(BPF_LD, 16),
            bpf_jump(BPF_JEQ, libc::AF_UNIX as u32, 5, 0),
            bpf_jump(BPF_JEQ, libc::AF_INET as u32, 1, 0),
            bpf_jump(BPF_JEQ, libc::AF_INET6 as u32, 0, 4),
            bpf_stmt(BPF_LD, 24),
            bpf_stmt(0x54, 0xf),
            bpf_jump(BPF_JEQ, libc::SOCK_STREAM as u32, 0, 1),
            bpf_stmt(BPF_RET, BPF_ALLOW),
            bpf_stmt(BPF_RET, BPF_DENY),
        ]
    }
    #[cfg(target_arch = "aarch64")]
    {
        vec![
            bpf_stmt(BPF_LD, 4),
            bpf_jump(BPF_JEQ, AUDIT_ARCH, 0, 10),
            bpf_stmt(BPF_LD, 0),
            bpf_jump(BPF_JEQ, libc::SYS_socket as u32, 0, 7),
            bpf_stmt(BPF_LD, 16),
            bpf_jump(BPF_JEQ, libc::AF_UNIX as u32, 5, 0),
            bpf_jump(BPF_JEQ, libc::AF_INET as u32, 1, 0),
            bpf_jump(BPF_JEQ, libc::AF_INET6 as u32, 0, 4),
            bpf_stmt(BPF_LD, 24),
            bpf_stmt(0x54, 0xf),
            bpf_jump(BPF_JEQ, libc::SOCK_STREAM as u32, 0, 1),
            bpf_stmt(BPF_RET, BPF_ALLOW),
            bpf_stmt(BPF_RET, BPF_DENY),
        ]
    }
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn install_seccomp_filter(filter: &[libc::sock_filter]) -> io::Result<()> {
    let mut prog = libc::sock_fprog {
        len: filter.len() as libc::c_ushort,
        filter: filter.as_ptr() as *mut libc::sock_filter,
    };
    let rc = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &mut prog,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn install_io_uring_deny() -> io::Result<()> {
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "module io_uring filter is implemented for x86_64 and aarch64",
        ));
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        install_seccomp_filter(&io_uring_deny_filter())
    }
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn install_socket_filter(allow_inet_stream: bool) -> io::Result<()> {
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = allow_inet_stream;
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "module socket filter is implemented for x86_64 and aarch64",
        ));
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        // Non-socket syscalls are allowed. `socket` is allowed for `AF_UNIX`.
        // Generation 0 also allows `AF_INET` and `AF_INET6` `SOCK_STREAM`.
        // UDP and raw sockets stay denied: Landlock cannot name a UDP port.
        // x86_64 also denies x32 syscall numbers (`nr & 0x40000000`).
        let filter = if allow_inet_stream {
            inet_stream_socket_filter()
        } else {
            unix_only_socket_filter()
        };
        install_seccomp_filter(&filter)
    }
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn fs_mask(abi: i64) -> u64 {
    let mut mask = FS_EXECUTE
        | FS_WRITE_FILE
        | FS_READ_FILE
        | FS_READ_DIR
        | FS_REMOVE_DIR
        | FS_REMOVE_FILE
        | FS_MAKE_CHAR
        | FS_MAKE_DIR
        | FS_MAKE_REG
        | FS_MAKE_SOCK
        | FS_MAKE_FIFO
        | FS_MAKE_BLOCK;
    if abi >= 2 {
        mask |= FS_REFER;
    }
    if abi >= 3 {
        mask |= FS_TRUNCATE;
    }
    if abi >= 5 {
        mask |= FS_IOCTL_DEV;
    }
    mask
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn landlock_abi() -> io::Result<i64> {
    let ver = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<u8>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if ver <= 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ver)
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn create_ruleset(fs: u64, net: u64, scoped: u64) -> io::Result<OwnedFd> {
    let attr = RulesetAttr {
        handled_access_fs: fs,
        handled_access_net: net,
        scoped,
    };
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            std::mem::size_of::<RulesetAttr>(),
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = fd as RawFd;
    let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn add_if_exists(ruleset: &ModuleLandlock, path: &Path, access: u64) -> io::Result<()> {
    if path.exists() {
        add_path(ruleset, path, access)?;
    }
    Ok(())
}

/// A device or optional tree the module can run without. Errno 77 means the
/// open fd is not a path Landlock will name (internal mount, private inode).
#[cfg(all(target_os = "linux", feature = "libc"))]
fn add_optional(ruleset: &ModuleLandlock, path: &Path, access: u64) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    match add_rule(ruleset, path, access) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::EBADFD) => Ok(()),
        Err(err) => Err(io::Error::new(
            err.kind(),
            format!("landlock rule for {}: {err}", path.display()),
        )),
    }
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn add_path(ruleset: &ModuleLandlock, path: &Path, access: u64) -> io::Result<()> {
    add_rule(ruleset, path, access).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("landlock rule for {}: {err}", path.display()),
        )
    })
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn add_rule(ruleset: &ModuleLandlock, path: &Path, access: u64) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
        .open(path)?;
    let attr = PathBeneathAttr {
        allowed_access: access,
        parent_fd: file.as_raw_fd(),
    };
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.raw_fd(),
            LANDLOCK_RULE_PATH_BENEATH,
            &attr as *const PathBeneathAttr,
            0,
        )
    };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn socket_parent(socket_path: &Path) -> io::Result<PathBuf> {
    let candidate = if socket_path.exists() {
        socket_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(socket_path)
    } else if let Some(parent) = socket_path.parent().filter(|p| p.exists()) {
        parent
    } else {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!(
                "IPC socket directory does not exist: {}",
                socket_path.display()
            ),
        ));
    };
    candidate.canonicalize()
}

#[cfg(all(test, target_os = "linux", feature = "libc"))]
mod tests {
    use super::*;

    fn bpf_verdict(prog: &[libc::sock_filter], nr: u32, arch: u32, arg0: u64, arg1: u64) -> u32 {
        let mut data = [0u8; 64];
        data[0..4].copy_from_slice(&nr.to_ne_bytes());
        data[4..8].copy_from_slice(&arch.to_ne_bytes());
        data[16..24].copy_from_slice(&arg0.to_ne_bytes());
        data[24..32].copy_from_slice(&arg1.to_ne_bytes());
        let mut pc = 0usize;
        let mut a = 0u32;
        loop {
            let ins = prog[pc];
            match ins.code {
                BPF_LD => {
                    let off = ins.k as usize;
                    a = u32::from_ne_bytes(data[off..off + 4].try_into().unwrap());
                    pc += 1;
                }
                BPF_JEQ => {
                    pc += 1 + if a == ins.k {
                        ins.jt as usize
                    } else {
                        ins.jf as usize
                    };
                }
                BPF_JGE => {
                    pc += 1 + if a >= ins.k {
                        ins.jt as usize
                    } else {
                        ins.jf as usize
                    };
                }
                0x54 => {
                    a &= ins.k;
                    pc += 1;
                }
                BPF_RET => return ins.k,
                other => panic!("unexpected bpf opcode {other:#x}"),
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x32_socket_is_denied_and_native_unix_socket_is_allowed() {
        const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
        let unix = unix_only_socket_filter();
        let inet = inet_stream_socket_filter();
        let uring = io_uring_deny_filter();
        let x32_socket = libc::SYS_socket as u32 | X32_SYSCALL_BIT;
        assert_eq!(
            bpf_verdict(
                &unix,
                x32_socket,
                AUDIT_ARCH_X86_64,
                libc::AF_UNIX as u64,
                0
            ),
            BPF_DENY
        );
        assert_eq!(
            bpf_verdict(
                &unix,
                libc::SYS_socket as u32,
                AUDIT_ARCH_X86_64,
                libc::AF_UNIX as u64,
                0
            ),
            BPF_ALLOW
        );
        assert_eq!(
            bpf_verdict(
                &inet,
                libc::SYS_socket as u32,
                AUDIT_ARCH_X86_64,
                libc::AF_INET as u64,
                libc::SOCK_STREAM as u64
            ),
            BPF_ALLOW
        );
        assert_eq!(
            bpf_verdict(&uring, 425 | X32_SYSCALL_BIT, AUDIT_ARCH_X86_64, 0, 0),
            BPF_DENY
        );
        assert_eq!(bpf_verdict(&uring, 1, AUDIT_ARCH_X86_64, 0, 0), BPF_ALLOW);
    }

    #[test]
    #[serial_test::serial(landlock)]
    fn child_reads_its_data_dir_and_cannot_read_outside_or_connect_tcp() {
        // AF_UNIX paths must be shorter than SUN_LEN (108). CI points TMPDIR at the
        // work directory, and that path plus sock/node.sock does not fit.
        let name = format!("blvm-ll-{}", std::process::id());
        let under_tmp = std::env::temp_dir().join(&name);
        let root = if under_tmp.join("sock/node.sock").as_os_str().len() < 108 {
            under_tmp
        } else {
            PathBuf::from("/tmp").join(name)
        };
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        let socket_dir = root.join("sock");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&socket_dir).unwrap();
        std::fs::write(data.join("ok.txt"), b"hello").unwrap();
        let secret = root.join("secret.txt");
        std::fs::write(&secret, b"secret").unwrap();

        let ruleset = ModuleLandlock::prepare(
            Path::new("/bin/cat"),
            &data,
            &socket_dir.join("node.sock"),
            &root,
            SandboxGeneration::Strict,
        )
        .expect("landlock ruleset");

        let mut allow = Command::new("/bin/cat");
        allow.arg(data.join("ok.txt"));
        ruleset.arm_std(&mut allow);
        let allowed = allow.output().expect("spawn cat");
        assert!(
            allowed.status.success(),
            "cat of the data dir failed: {}",
            String::from_utf8_lossy(&allowed.stderr)
        );
        assert_eq!(allowed.stdout, b"hello");

        let mut deny = Command::new("/bin/cat");
        deny.arg(&secret);
        ruleset.arm_std(&mut deny);
        let denied = deny.output().expect("spawn cat");
        assert!(
            !denied.status.success(),
            "cat of a file outside the data dir succeeded"
        );

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let python = Path::new("/usr/bin/python3");
        if python.exists() {
            let mut tcp = Command::new(python);
            tcp.args([
                "-c",
                "import socket,sys\n\
                 try:\n\
                 \tsocket.create_connection((sys.argv[1], int(sys.argv[2])), 2)\n\
                 except PermissionError:\n\
                 \tsys.exit(13)\n\
                 except OSError as e:\n\
                 \tsys.stderr.write(f'oserror {e.errno}\\n')\n\
                 \tsys.exit(2)\n\
                 sys.exit(0)\n",
                "127.0.0.1",
                &port.to_string(),
            ]);
            ruleset.arm_std(&mut tcp);
            let out = tcp.output().expect("spawn python");
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.code(),
                Some(13),
                "expected permission denied from TCP connect, stderr: {err}"
            );

            let mut udp = Command::new(python);
            udp.args([
                "-c",
                "import socket,sys\n\
                 try:\n\
                 \ts=socket.socket(socket.AF_INET, socket.SOCK_DGRAM)\n\
                 \ts.sendto(b'x', ('127.0.0.1', 9))\n\
                 except PermissionError:\n\
                 \tsys.exit(13)\n\
                 except OSError as e:\n\
                 \tsys.stderr.write(f'oserror {e.errno}\\n')\n\
                 \tsys.exit(2)\n\
                 sys.exit(0)\n",
            ]);
            ruleset.arm_std(&mut udp);
            let out = udp.output().expect("spawn python udp");
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.code(),
                Some(13),
                "expected permission denied from UDP, stderr: {err}"
            );

            let ipc = socket_dir.join("node.sock");
            let _listener = std::os::unix::net::UnixListener::bind(&ipc).expect("unix listener");
            let mut unix = Command::new(python);
            unix.args([
                "-c",
                "import socket,sys\n\
                 s=socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n\
                 s.connect(sys.argv[1])\n\
                 sys.exit(0)\n",
                &ipc.to_string_lossy(),
            ]);
            ruleset.arm_std(&mut unix);
            let out = unix.output().expect("spawn python unix");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "AF_UNIX connect failed: {err}");
        }
        drop(listener);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[serial_test::serial(landlock)]
    fn a_shared_socket_dir_allows_connect_but_not_file_access() {
        let root = PathBuf::from(format!("/tmp/blvm-ll-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let modules = root.join("modules");
        let shared = root.join("data");
        let (mine, sibling) = (shared.join("mine"), shared.join("sibling"));
        for dir in [&modules, &mine, &sibling] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let secret = sibling.join("secret.txt");
        std::fs::write(&secret, b"secret").unwrap();
        let socket = shared.join("node.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        for generation in [SandboxGeneration::Compat, SandboxGeneration::Strict] {
            let ruleset = ModuleLandlock::prepare(
                Path::new("/bin/cat"),
                &mine,
                &socket,
                &modules,
                generation,
            )
            .expect("landlock ruleset");
            let mut cat = Command::new("/bin/cat");
            cat.arg(&secret);
            ruleset.arm_std(&mut cat);
            let out = cat.output().expect("spawn cat");
            assert!(!out.status.success(), "read a sibling module's file");

            let python = Path::new("/usr/bin/python3");
            if python.exists() {
                let mut unix = Command::new(python);
                unix.args([
                    "-c",
                    "import socket,sys\n\
                     s=socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n\
                     s.connect(sys.argv[1])\n",
                    &socket.to_string_lossy(),
                ]);
                ruleset.arm_std(&mut unix);
                let out = unix.output().expect("spawn python unix");
                let err = String::from_utf8_lossy(&out.stderr);
                assert!(out.status.success(), "AF_UNIX connect failed: {err}");
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[serial_test::serial(landlock)]
    fn no_socket_location_exposes_its_directory() {
        let dir = tempfile::TempDir::new_in("/tmp").unwrap();
        let root = dir.path();
        let (modules, mine) = (root.join("modules"), root.join("data"));
        let dedicated = root.join("sock");
        for path in [&modules, &mine, &dedicated] {
            std::fs::create_dir_all(path).unwrap();
        }
        let own = mine.join("own.txt");
        std::fs::write(&own, b"own").unwrap();
        // Beside the database, in the modules directory, and in a dedicated one.
        for socket_dir in [root, modules.as_path(), dedicated.as_path()] {
            let secret = socket_dir.join("secret.txt");
            std::fs::write(&secret, b"secret").unwrap();
            let ruleset = ModuleLandlock::prepare(
                Path::new("/bin/cat"),
                &mine,
                &socket_dir.join("node.sock"),
                &modules,
                SandboxGeneration::Compat,
            )
            .unwrap();
            let run = |program: &str, arg: &Path| {
                let mut command = Command::new(program);
                command.arg(arg);
                ruleset.arm_std(&mut command);
                command.output().unwrap().status.success()
            };
            assert!(run("/bin/cat", &own));
            assert!(!run("/bin/cat", &secret), "read {}", secret.display());
            assert!(
                !run("/bin/ls", socket_dir),
                "listed {}",
                socket_dir.display()
            );
        }
    }

    #[test]
    #[serial_test::serial(landlock)]
    fn a_socket_inside_the_data_dir_keeps_data_access() {
        let dir = tempfile::TempDir::new_in("/tmp").unwrap();
        let (modules, mine) = (dir.path().join("modules"), dir.path().join("data"));
        std::fs::create_dir_all(&modules).unwrap();
        std::fs::create_dir_all(&mine).unwrap();
        let own = mine.join("own.txt");
        std::fs::write(&own, b"own").unwrap();
        let ruleset = ModuleLandlock::prepare(
            Path::new("/bin/cat"),
            &mine,
            &mine.join("node.sock"),
            &modules,
            SandboxGeneration::Compat,
        )
        .unwrap();
        let mut cat = Command::new("/bin/cat");
        cat.arg(&own);
        ruleset.arm_std(&mut cat);
        assert_eq!(cat.output().unwrap().stdout, b"own");
    }

    #[test]
    fn a_missing_socket_dir_is_still_refused() {
        let dir = tempfile::TempDir::new_in("/tmp").unwrap();
        let (modules, mine) = (dir.path().join("modules"), dir.path().join("data"));
        std::fs::create_dir_all(&modules).unwrap();
        std::fs::create_dir_all(&mine).unwrap();
        let err = ModuleLandlock::prepare(
            Path::new("/bin/cat"),
            &mine,
            &dir.path().join("absent/node.sock"),
            &modules,
            SandboxGeneration::Compat,
        )
        .err()
        .expect("missing socket directory");
        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert!(err.to_string().contains("IPC socket directory"));
    }

    #[test]
    #[serial_test::serial(landlock)]
    fn compat_generation_allows_tcp_stream_and_denies_udp() {
        let name = format!("blvm-ll-compat-{}", std::process::id());
        let root = PathBuf::from("/tmp").join(name);
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        let socket_dir = root.join("sock");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&socket_dir).unwrap();
        let ruleset = ModuleLandlock::prepare(
            Path::new("/bin/true"),
            &data,
            &socket_dir.join("node.sock"),
            &root,
            SandboxGeneration::Compat,
        )
        .expect("compat ruleset");
        let python = Path::new("/usr/bin/python3");
        if python.exists() {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let mut tcp = Command::new(python);
            tcp.args([
                "-c",
                "import socket,sys\n\
                 bound=socket.socket()\n\
                 bound.bind(('127.0.0.1', 0))\n\
                 bound.listen(1)\n\
                 socket.create_connection((sys.argv[1], int(sys.argv[2])), 2)\n\
                 sys.exit(0)\n",
                "127.0.0.1",
                &port.to_string(),
            ]);
            ruleset.arm_std(&mut tcp);
            let out = tcp.output().expect("spawn python tcp");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "generation 0 TCP connect failed: {err}"
            );

            let mut udp = Command::new(python);
            udp.args([
                "-c",
                "import socket,sys\n\
                 try:\n\
                 \ts=socket.socket(socket.AF_INET, socket.SOCK_DGRAM)\n\
                 \ts.sendto(b'x', ('127.0.0.1', 9))\n\
                 except PermissionError:\n\
                 \tsys.exit(13)\n\
                 except OSError as e:\n\
                 \tsys.stderr.write(f'oserror {e.errno}\\n')\n\
                 \tsys.exit(2)\n\
                 sys.exit(0)\n",
            ]);
            ruleset.arm_std(&mut udp);
            let out = udp.output().expect("spawn python udp");
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.code(),
                Some(13),
                "generation 0 UDP should stay denied, stderr: {err}"
            );
            drop(listener);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[serial_test::serial(landlock)]
    fn spawn_sees_ebadfd_when_the_ruleset_is_dropped_before_exec() {
        // Regression for the ModuleProcessSpawner lifetime bug: arm_* captures
        // only the raw fd. Closing the OwnedFd before spawn leaves pre_exec with
        // errno 77 (EBADFD). The spawner must keep the guard alive through spawn.
        let name = format!("blvm-ll-drop-{}", std::process::id());
        let root = PathBuf::from("/tmp").join(name);
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        let socket_dir = root.join("sock");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&socket_dir).unwrap();

        let ruleset = ModuleLandlock::prepare(
            Path::new("/bin/true"),
            &data,
            &socket_dir.join("node.sock"),
            &root,
            SandboxGeneration::Compat,
        )
        .expect("landlock ruleset");

        let mut child = Command::new("/bin/true");
        ruleset.arm_std(&mut child);
        drop(ruleset);

        let err = child
            .spawn()
            .expect_err("spawn must fail after the ruleset closes");
        let code = err.raw_os_error();
        // EBADF (9) or EBADFD (77): the raw ruleset fd is no longer usable.
        // GridPool's beta.5 smoke saw 77; this host returns 9.
        assert!(
            code == Some(libc::EBADF) || code == Some(libc::EBADFD),
            "expected EBADF/EBADFD from a closed Landlock fd, got {err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
