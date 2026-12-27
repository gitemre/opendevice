//! Child-process management with the shell scripts' teardown semantics:
//! SIGTERM first, a short grace period, then SIGKILL, plus an optional
//! parent-death watchdog and Ctrl-C/SIGTERM handling.

use std::io;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

static PENDING_SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn signal_handler(signal: libc::c_int) {
    // Only async-signal-safe work: stash the signal and let the main loop react.
    PENDING_SIGNAL.store(signal, Ordering::SeqCst);
}

/// Install SIGINT/SIGTERM handlers. Commands that use this must poll
/// [`wait_interruptible`] (or [`pending_signal`]) so the signal is not lost.
pub fn install_signal_handlers() -> io::Result<()> {
    #[cfg(unix)]
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = signal_handler as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = 0;
        for signal in [libc::SIGINT, libc::SIGTERM] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// Read and clear the pending signal.
pub fn pending_signal() -> Option<i32> {
    match PENDING_SIGNAL.swap(0, Ordering::SeqCst) {
        0 => None,
        signal => Some(signal),
    }
}

/// The exit code a shell reports for a signal-terminated process.
pub fn interrupted_code(signal: i32) -> i32 {
    128 + signal
}

pub fn send_signal(pid: u32, signal: i32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, signal);
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, signal);
    }
}

/// `kill -0 <pid>`: the process exists (zombies count, like the shell).
pub fn process_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    unsafe {
        if libc::kill(pid as libc::pid_t, 0) == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Child IDs of `pid`, the way the scripts used `pgrep -P`.
pub fn child_pids(pid: u32) -> Vec<u32> {
    let Ok(output) = Command::new("pgrep")
        .arg("-P")
        .arg(pid.to_string())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .filter_map(|value| value.parse().ok())
        .collect()
}

/// A spawned child that is killed (TERM, grace period, KILL) when dropped.
pub struct ChildGuard {
    child: Option<Child>,
    status: Option<ExitStatus>,
}

impl ChildGuard {
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        let child = command.spawn()?;
        Ok(Self {
            child: Some(child),
            status: None,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        match child.try_wait()? {
            Some(status) => {
                // Reaped: forget the handle so Drop never signals a recycled PID.
                self.status = Some(status);
                self.child = None;
                Ok(Some(status))
            }
            None => Ok(None),
        }
    }

    /// Block until the child exits (only safe once it is known to be dying).
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        let Some(mut child) = self.child.take() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "child already reaped",
            ));
        };
        let status = child.wait()?;
        self.status = Some(status);
        Ok(status)
    }

    /// TERM, wait up to `grace`, then KILL and reap.
    pub fn terminate_with_grace(&mut self, grace: Duration) {
        let Some(pid) = self.pid() else { return };
        send_signal(pid, term_signal());
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            match self.try_wait() {
                Ok(Some(_)) => return,
                _ => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        if self.pid().is_some() {
            send_signal(pid, kill_signal());
            // SIGKILL cannot be ignored; wait for the reaper.
            let _ = self.wait();
        }
    }

    pub fn terminate(&mut self) {
        self.terminate_with_grace(Duration::from_secs(1));
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.child.is_some() {
            self.terminate_with_grace(Duration::from_millis(500));
        }
    }
}

#[cfg(unix)]
pub fn term_signal() -> i32 {
    libc::SIGTERM
}

#[cfg(unix)]
pub fn kill_signal() -> i32 {
    libc::SIGKILL
}

#[cfg(not(unix))]
pub fn term_signal() -> i32 {
    15
}

#[cfg(not(unix))]
pub fn kill_signal() -> i32 {
    9
}

pub enum WaitOutcome {
    Exited(ExitStatus),
    Interrupted(i32),
}

/// Wait for a child while remaining responsive to SIGINT/SIGTERM.
pub fn wait_interruptible(child: &mut ChildGuard) -> io::Result<WaitOutcome> {
    loop {
        if let Some(signal) = pending_signal() {
            return Ok(WaitOutcome::Interrupted(signal));
        }
        if let Some(status) = child.try_wait()? {
            return Ok(WaitOutcome::Exited(status));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Watch the parent process and deliver SIGTERM to ourselves if it dies
/// without cleaning us up (the scripts' background watchdog subshell).
#[cfg(unix)]
type StopPair = std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>;
#[cfg(unix)]
type StopHandle = (StopPair, std::thread::JoinHandle<()>);

pub struct ParentWatchdog {
    #[cfg(unix)]
    stop: Option<StopHandle>,
}

impl ParentWatchdog {
    pub fn start() -> Self {
        #[cfg(unix)]
        {
            let parent = unsafe { libc::getppid() };
            let pair =
                std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
            let thread_pair = std::sync::Arc::clone(&pair);
            let handle = std::thread::spawn(move || {
                let (lock, condvar) = &*thread_pair;
                loop {
                    if *lock.lock().unwrap() {
                        return;
                    }
                    if !process_alive(parent) {
                        send_signal(std::process::id(), libc::SIGTERM);
                        return;
                    }
                    let guard = lock.lock().unwrap();
                    let _ = condvar.wait_timeout(guard, Duration::from_secs(1));
                }
            });
            Self {
                stop: Some((pair, handle)),
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }
}

impl Drop for ParentWatchdog {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some((pair, handle)) = self.stop.take() {
            let (lock, condvar) = &*pair;
            *lock.lock().unwrap() = true;
            condvar.notify_all();
            let _ = handle.join();
        }
    }
}
