//! One owner thread per launch. No other thread waits on the traced process.
use std::{
    io::{self, Read},
    os::{
        fd::OwnedFd,
        unix::process::{CommandExt, ExitStatusExt},
    },
    process::{Command, ExitStatus, Output},
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use nix::{
    errno::Errno,
    sys::{
        ptrace::{self, Options},
        signal::Signal,
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::Pid,
};
use rustix::process::{self, PidfdFlags, pidfd_open, pidfd_send_signal};

use crate::policy::Audit;

pub(super) struct Process {
    // The owner may already have reaped the child. Never signal a recycled PID.
    handle: OwnedFd,
    owner: JoinHandle<Result<Output>>,
}

impl Process {
    pub fn spawn(mut command: Command, device: Option<String>) -> Result<Self> {
        // SAFETY: the callback only requests tracing by the parent. No locks
        // or allocations are allowed between fork and exec.
        unsafe {
            command.pre_exec(|| ptrace::traceme().map_err(io::Error::from));
        }
        let (ready, started) = mpsc::sync_channel(0);
        let owner = thread::Builder::new()
            .name("storage-audit".into())
            .spawn(move || run(command, device, ready))?;
        match started.recv() {
            Ok(handle) => Ok(Self { handle, owner }),
            Err(_) => {
                join(owner)?;
                bail!("tracer did not start")
            }
        }
    }

    pub fn terminate(&self) -> Result<()> {
        pidfd_send_signal(&self.handle, process::Signal::TERM)?;
        Ok(())
    }

    pub fn kill(&mut self) -> rustix::io::Result<()> {
        pidfd_send_signal(&self.handle, process::Signal::KILL)
    }

    pub fn finished(&self) -> bool {
        self.owner.is_finished()
    }

    pub fn wait_with_output(self) -> Result<Output> {
        join(self.owner)
    }
}

fn run(
    mut command: Command,
    device: Option<String>,
    ready: mpsc::SyncSender<OwnedFd>,
) -> Result<Output> {
    let mut child = command
        .spawn()
        .context("launching test child with PTRACE_TRACEME")?;
    let pid = Pid::from_raw(child.id() as i32);
    loop {
        match waitpid(pid, None) {
            Ok(WaitStatus::Stopped(_, Signal::SIGTRAP)) => break,
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
            _ => bail!("expected initial ptrace exec stop"),
        }
    }
    if let Err(e) = initialize(&child, ready) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e).context("initializing Linux syscall tracing");
    }
    // Only the owner reaps this child, via waitpid in watch().
    let status = watch(pid, Audit::new(device))?;
    Ok(Output {
        status,
        stdout: capture(child.stdout)?,
        stderr: capture(child.stderr)?,
    })
}

fn initialize(child: &std::process::Child, ready: mpsc::SyncSender<OwnedFd>) -> Result<()> {
    ptrace::setoptions(
        Pid::from_raw(child.id() as i32),
        Options::PTRACE_O_TRACESYSGOOD
            | Options::PTRACE_O_EXITKILL
            | Options::PTRACE_O_TRACECLONE
            | Options::PTRACE_O_TRACEFORK
            | Options::PTRACE_O_TRACEVFORK
            | Options::PTRACE_O_TRACEEXEC,
    )?;
    let handle = pidfd_open(process::Pid::from_child(child), PidfdFlags::empty())?;
    ready.send(handle).context("test stopped before startup")
}

fn join(owner: JoinHandle<Result<Output>>) -> Result<Output> {
    owner
        .join()
        .map_err(|_| anyhow!("storage tracer panicked"))?
}

fn capture(pipe: Option<impl Read>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut bytes)?;
    }
    Ok(bytes)
}

fn watch(root: Pid, mut audit: Audit) -> Result<ExitStatus> {
    // __WNOTHREAD isolates concurrent tests. __WALL includes traced threads.
    let mut flags = WaitPidFlag::__WNOTHREAD | WaitPidFlag::__WALL;
    let mut result: Option<(ExitStatus, Instant)> = None;
    let mut failure = None;
    ptrace::syscall(root, None)?;
    loop {
        let event = match waitpid(None, Some(flags)) {
            Ok(event) => event,
            Err(Errno::EINTR) => continue,
            Err(Errno::ECHILD) => break,
            Err(e) => return Err(e.into()),
        };
        // Bound cleanup even when a descendant keeps generating syscall stops.
        if let Some((_, exited)) = result {
            ensure!(
                exited.elapsed() < Duration::from_secs(1),
                "child process outlived the bridge"
            );
        }
        let (tid, signal) = match event {
            WaitStatus::PtraceSyscall(tid) => {
                // Finish the test script even after a violation, so its error
                // isn't hidden behind a timeout waiting for a modem command.
                if failure.is_none() {
                    failure = audit.syscall(tid).err();
                }
                (tid, None)
            }
            // Traced descendants start with a synthetic SIGSTOP.
            WaitStatus::PtraceEvent(tid, _, _) | WaitStatus::Stopped(tid, Signal::SIGSTOP) => {
                (tid, None)
            }
            WaitStatus::Stopped(tid, sig) => (tid, Some(sig)),
            WaitStatus::Exited(tid, _) | WaitStatus::Signaled(tid, _, _) => {
                if tid == root {
                    let status = match event {
                        WaitStatus::Exited(_, code) => code << 8,
                        WaitStatus::Signaled(_, sig, _) => sig as i32,
                        _ => unreachable!(),
                    };
                    result = Some((ExitStatus::from_raw(status), Instant::now()));
                    flags |= WaitPidFlag::WNOHANG;
                }
                continue;
            }
            WaitStatus::StillAlive => {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            _ => bail!("unexpected ptrace wait status"),
        };
        match ptrace::syscall(tid, signal) {
            // A thread can be killed by group exit while stopped.
            Ok(()) | Err(Errno::ESRCH) => {}
            Err(e) => return Err(e.into()),
        }
    }
    if let Some(e) = failure {
        return Err(e);
    }
    audit.finish()?;
    Ok(result.context("missing test child exit status")?.0)
}
