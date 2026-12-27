//! Run a test command and fail on storage writes. Only Linux has the syscall audit.
use std::{
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod policy;

#[cfg(target_os = "linux")]
use linux::Process;

#[cfg(not(target_os = "linux"))]
use std::process::Child as Process;

pub struct Child(Option<Process>);

/// The optional device is the exact pseudo-terminal allocated for this test.
pub fn spawn(command: Command, device: Option<String>) -> Result<Child> {
    #[cfg(target_os = "linux")]
    let process = Process::spawn(command, device)?;
    #[cfg(not(target_os = "linux"))]
    let process = {
        let _ = device;
        let mut command = command;
        command.spawn()?
    };
    Ok(Child(Some(process)))
}

impl Child {
    pub fn terminate(&mut self) -> Result<()> {
        let process = self.0.as_mut().context("already waited for child")?;
        #[cfg(target_os = "linux")]
        process.terminate()?;
        #[cfg(not(target_os = "linux"))]
        {
            use nix::{
                sys::signal::{Signal, kill},
                unistd::Pid,
            };
            kill(Pid::from_raw(process.id() as i32), Signal::SIGTERM)?;
        }
        Ok(())
    }

    pub fn wait(&mut self, timeout: Duration) -> Result<Output> {
        let process = self.0.as_mut().context("already waited for child")?;
        let start = Instant::now();
        loop {
            #[cfg(target_os = "linux")]
            let finished = process.finished();
            #[cfg(not(target_os = "linux"))]
            let finished = process.try_wait()?.is_some();
            if finished {
                return self
                    .0
                    .take()
                    .unwrap()
                    .wait_with_output()
                    .context("waiting for test child");
            }
            ensure!(
                start.elapsed() < timeout,
                "timed out waiting for test child"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // Also clean up if the test fails mid-script.
        if let Some(mut process) = self.0.take() {
            let _ = process.kill();
            let _ = process.wait_with_output();
        }
    }
}
