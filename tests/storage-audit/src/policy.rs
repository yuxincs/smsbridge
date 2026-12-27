//! Only inspect syscall metadata and descriptor targets. Never inspect write buffers.
use std::{collections::HashSet, fs, io, mem, path::Path};

use anyhow::{Context, Result, bail, ensure};
use linux_raw_sys::{general as sys, ptrace as abi};
use nix::{libc, sys::ptrace, unistd::Pid};

#[cfg(target_arch = "x86_64")]
const ARCH: u32 = abi::AUDIT_ARCH_X86_64;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = abi::AUDIT_ARCH_AARCH64;
#[cfg(target_arch = "arm")]
const ARCH: u32 = abi::AUDIT_ARCH_ARM;
#[cfg(target_arch = "riscv64")]
const ARCH: u32 = abi::AUDIT_ARCH_RISCV64;

pub(super) struct Audit {
    device: Option<String>,
    // Writable opens must be checked at exit, when the kernel has resolved
    // symlinks and returned the actual descriptor. Several threads can open at once.
    opening: HashSet<Pid>,
    observed: bool,
}

impl Audit {
    pub fn new(device: Option<String>) -> Self {
        Self {
            device,
            opening: HashSet::new(),
            observed: false,
        }
    }

    pub fn finish(&self) -> Result<()> {
        ensure!(self.observed, "no syscall entries observed");
        ensure!(self.opening.is_empty(), "incomplete writable open");
        Ok(())
    }

    pub fn syscall(&mut self, tid: Pid) -> Result<()> {
        // SAFETY: the kernel ABI structure contains only integers. The buffer
        // is initialized and the kernel receives its exact writable size.
        let mut info: abi::ptrace_syscall_info = unsafe { mem::zeroed() };
        let size = unsafe {
            libc::ptrace(
                abi::PTRACE_GET_SYSCALL_INFO as _,
                tid.as_raw(),
                size_of_val(&info) as *mut libc::c_void,
                &raw mut info,
            )
        };
        if size < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                // A sibling may have called exit_group while this thread was stopped.
                return Ok(());
            }
            return Err(err).context("PTRACE_GET_SYSCALL_INFO requires Linux 5.3+");
        }
        ensure!(info.arch == ARCH, "unexpected syscall architecture");
        let header = mem::offset_of!(abi::ptrace_syscall_info, __bindgen_anon_1);
        match u32::from(info.op) {
            abi::PTRACE_SYSCALL_INFO_ENTRY => {
                // SAFETY: the kernel tagged this union as a syscall entry.
                let entry = unsafe { info.__bindgen_anon_1.entry };
                ensure!(
                    size as usize >= header + size_of_val(&entry),
                    "short syscall entry"
                );
                self.observed = true;
                self.entry(tid, entry.nr.try_into()?, entry.args)
            }
            abi::PTRACE_SYSCALL_INFO_EXIT => {
                if self.opening.remove(&tid) {
                    ensure!(
                        size as usize >= header + size_of::<i64>(),
                        "short syscall return"
                    );
                    // SAFETY: this is a syscall exit, with a complete return value.
                    let fd = unsafe { info.__bindgen_anon_1.exit.rval };
                    ensure!(
                        fd >= 0 && self.allowed_fd(tid, fd as u64),
                        "forbidden filesystem operation: writable open"
                    );
                }
                Ok(())
            }
            _ => bail!("missing syscall entry or exit information"),
        }
    }

    fn entry(&mut self, tid: Pid, nr: u32, args: [u64; 6]) -> Result<()> {
        let forbidden = match nr {
            #[cfg(any(target_arch = "x86_64", target_arch = "arm"))]
            sys::__NR_open => return self.open(tid, args[1] as u32),
            sys::__NR_openat => return self.open(tid, args[2] as u32),
            sys::__NR_openat2 => {
                // The first field of open_how is flags. Only its low bits matter.
                let flags = ptrace::read(tid, args[2] as ptrace::AddressType)?;
                return self.open(tid, flags as u32);
            }
            sys::__NR_write
            | sys::__NR_writev
            | sys::__NR_pwrite64
            | sys::__NR_pwritev
            | sys::__NR_pwritev2
            | sys::__NR_sendfile => {
                return self.write(tid, args[0]);
            }
            #[cfg(target_arch = "arm")]
            sys::__NR_sendfile64 => return self.write(tid, args[0]),
            sys::__NR_copy_file_range | sys::__NR_splice => return self.write(tid, args[2]),
            #[cfg(target_arch = "arm")]
            sys::__NR_mmap2 => return mapping(args),
            #[cfg(not(target_arch = "arm"))]
            sys::__NR_mmap => return mapping(args),
            #[cfg(any(target_arch = "x86_64", target_arch = "arm"))]
            sys::__NR_creat
            | sys::__NR_unlink
            | sys::__NR_rename
            | sys::__NR_link
            | sys::__NR_symlink
            | sys::__NR_mkdir
            | sys::__NR_rmdir
            | sys::__NR_mknod
            | sys::__NR_chmod
            | sys::__NR_chown
            | sys::__NR_lchown
            | sys::__NR_utimes
            | sys::__NR_futimesat => "file or metadata change",
            #[cfg(target_arch = "x86_64")]
            sys::__NR_utime => "utime",
            #[cfg(target_arch = "arm")]
            sys::__NR_truncate64
            | sys::__NR_ftruncate64
            | sys::__NR_utimensat_time64
            | sys::__NR_chown32
            | sys::__NR_lchown32
            | sys::__NR_fchown32 => "file or metadata change",
            #[cfg(not(target_arch = "riscv64"))]
            sys::__NR_renameat => "renameat",
            sys::__NR_truncate | sys::__NR_ftruncate | sys::__NR_fallocate => "file size change",
            sys::__NR_unlinkat
            | sys::__NR_renameat2
            | sys::__NR_linkat
            | sys::__NR_symlinkat
            | sys::__NR_mkdirat
            | sys::__NR_mknodat => "directory entry change",
            sys::__NR_fchmod
            | sys::__NR_fchmodat
            | sys::__NR_fchmodat2
            | sys::__NR_fchown
            | sys::__NR_fchownat
            | sys::__NR_utimensat
            | sys::__NR_setxattr
            | sys::__NR_lsetxattr
            | sys::__NR_fsetxattr
            | sys::__NR_setxattrat
            | sys::__NR_removexattr
            | sys::__NR_lremovexattr
            | sys::__NR_fremovexattr
            | sys::__NR_removexattrat => "metadata change",
            // These interfaces can bypass individual open/write syscall checks.
            sys::__NR_io_submit
            | sys::__NR_io_uring_setup
            | sys::__NR_io_uring_enter
            | sys::__NR_open_by_handle_at => "unaudited I/O",
            _ => return Ok(()),
        };
        bail!("forbidden filesystem operation: {forbidden}");
    }

    fn open(&mut self, tid: Pid, flags: u32) -> Result<()> {
        // __O_TMPFILE alone excludes the O_DIRECTORY bit in O_TMPFILE.
        let change = sys::O_CREAT | sys::O_TRUNC | sys::O_APPEND | sys::__O_TMPFILE;
        ensure!(
            flags & change == 0,
            "forbidden filesystem operation: file creation, truncation or append"
        );
        if flags & sys::O_ACCMODE != sys::O_RDONLY {
            self.opening.insert(tid);
        }
        Ok(())
    }

    fn write(&self, tid: Pid, fd: u64) -> Result<()> {
        ensure!(
            self.allowed_fd(tid, fd),
            "forbidden filesystem operation: write"
        );
        Ok(())
    }

    fn allowed_fd(&self, tid: Pid, fd: u64) -> bool {
        let Ok(target) = fs::read_link(format!("/proc/{tid}/fd/{fd}")) else {
            return false;
        };
        self.device
            .as_deref()
            .is_some_and(|dev| target == Path::new(dev))
            || target.to_str().is_some_and(|s| {
                matches!(s, "/dev/null" | "anon_inode:[eventfd]")
                    || s.starts_with("pipe:[")
                    || s.starts_with("socket:[")
            })
    }
}

fn mapping(args: [u64; 6]) -> Result<()> {
    let prot = args[2] as u32;
    let flags = args[3] as u32;
    ensure!(
        prot & sys::PROT_WRITE == 0
            || flags & sys::MAP_SHARED == 0
            || flags & sys::MAP_ANONYMOUS != 0,
        "forbidden filesystem operation: shared writable mmap"
    );
    Ok(())
}
