//! Run an interactive management command with its own controlling terminal.
use std::{
    collections::BTreeMap,
    os::{
        fd::{AsFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, Output, Stdio},
    time::Instant,
};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    event::{PollFd, PollFlags, poll},
    io::{self, Errno},
    process::{self, Pid, PidfdFlags},
    pty::{self, OpenptFlags},
    stdio,
    termios::{self, OptionalActions},
};

use crate::{TIMEOUT, device::Modem, transcript::Step};

// Management commands which write to the disposable image run outside the
// storage audit. Bound their execution just like the interactive ones.
pub fn run(mut cmd: Command) -> Result<Output> {
    let mut child = cmd.spawn()?;
    drop(cmd);
    if let Err(error) = wait_for_exit(&child, Instant::now() + TIMEOUT) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(child.wait_with_output()?)
}

fn wait_for_exit(child: &Child, deadline: Instant) -> Result<()> {
    let pid = process::pidfd_open(Pid::from_child(child), PidfdFlags::empty())?;
    wait(&mut [PollFd::new(&pid, PollFlags::IN)], deadline)
}

pub struct Terminal {
    master: OwnedFd,
    child: Child,
}

pub struct Screen {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
}

impl Terminal {
    pub fn spawn(mut cmd: Command) -> Result<Self> {
        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
        let master = pty::openpt(flags)?;
        pty::unlockpt(&master)?;
        let slave = pty::ioctl_tiocgptpeer(&master, flags)?;
        // rpassword prints its prompt before disabling echo. Start in raw
        // mode so even an immediate reply stays out of the captured output.
        let mut attrs = termios::tcgetattr(&slave)?;
        attrs.make_raw();
        termios::tcsetattr(&slave, OptionalActions::Now, &attrs)?;
        cmd.stdin(slave.try_clone()?)
            .stderr(slave)
            .stdout(Stdio::piped());
        // SAFETY: Only setsid and ioctl run between fork and exec. Connect
        // /dev/tty to the same PTY as the child's stdin and stderr.
        unsafe {
            cmd.pre_exec(|| {
                process::setsid()?;
                process::ioctl_tiocsctty(stdio::stdin())?;
                Ok(())
            });
        }
        let terminal = Self {
            master,
            child: cmd.spawn()?,
        };
        io::ioctl_fionbio(&terminal.master, true)?;
        io::ioctl_fionbio(terminal.child.stdout.as_ref().unwrap(), true)?;
        Ok(terminal)
    }

    // Poll the CLI and the connected modems together. Only answer probes
    // that the real discovery command initiates.
    pub fn read(
        &mut self,
        modems: &mut BTreeMap<&str, Modem>,
        out: &mut Step<'_>,
    ) -> Result<Screen> {
        let mut ports: Vec<_> = modems.iter_mut().collect();
        ports.sort_by_key(|(_, modem)| modem.index);
        let deadline = Instant::now() + TIMEOUT;
        let pipe = self.child.stdout.as_ref().unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let exit_code = loop {
            let mut fds = Vec::with_capacity(2 + ports.len());
            if drain(&self.master, &mut stderr, deadline)? {
                fds.push(PollFd::new(&self.master, PollFlags::IN));
            }
            if drain(pipe, &mut stdout, deadline)? {
                fds.push(PollFd::new(pipe, PollFlags::IN));
            }
            if stderr.ends_with(b" > ") {
                break None;
            }
            if fds.is_empty() {
                // Both output streams closed. Bound the wait for exit too.
                wait_for_exit(&self.child, deadline)?;
                break Some(
                    self.child
                        .wait()?
                        .code()
                        .context("command killed by signal")?,
                );
            }
            let streams = fds.len();
            fds.extend(
                ports
                    .iter()
                    .map(|(_, m)| PollFd::from_borrowed_fd(m.probe_fd(), PollFlags::IN)),
            );
            wait(&mut fds, deadline)?;
            if let Some((index, fd)) = fds[streams..]
                .iter()
                .enumerate()
                .find(|(_, fd)| !fd.revents().is_empty())
            {
                ensure!(fd.revents().contains(PollFlags::IN), "modem probe failed");
                let (name, modem) = &mut ports[index];
                let mut traffic = out.block();
                modem.probe(&mut traffic)?;
                out.nested(format!("probe [{name}]"), traffic);
            }
        };
        Ok(Screen {
            stdout: String::from_utf8(stdout)?,
            // rpassword ends the previous prompt line after reading a reply.
            stderr: str::from_utf8(stderr.strip_prefix(b"\n").unwrap_or(&stderr))?.into(),
            exit_code,
        })
    }

    pub fn input(&mut self, line: &str) -> Result<()> {
        ensure!(
            !line.contains(['\n', '\r']),
            "expected a single terminal reply"
        );
        let deadline = Instant::now() + TIMEOUT;
        let reply = format!("{line}\n");
        let mut rest = reply.as_bytes();
        while !rest.is_empty() {
            wait(&mut [PollFd::new(&self.master, PollFlags::OUT)], deadline)?;
            match io::write(&self.master, rest) {
                Ok(0) => bail!("terminal closed during reply"),
                Ok(n) => rest = &rest[n..],
                Err(Errno::AGAIN | Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait(fds: &mut [PollFd<'_>], deadline: Instant) -> Result<()> {
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .context("terminal timed out")?;
        match poll(fds, Some(&left.try_into()?)) {
            Ok(0) => bail!("terminal timed out"),
            Ok(_) => return Ok(()),
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

// Return true if the stream is still open. Linux signals PTY hangup with EIO.
fn drain(fd: &impl AsFd, bytes: &mut Vec<u8>, deadline: Instant) -> Result<bool> {
    let mut buf = [0; 4096];
    loop {
        ensure!(Instant::now() < deadline, "terminal timed out");
        match io::read(fd, &mut buf[..]) {
            Ok(0) | Err(Errno::IO) => return Ok(false),
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(Errno::AGAIN) => return Ok(true),
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}
