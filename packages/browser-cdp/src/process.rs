//! Starting the browser's process so that it ends with ours.
//!
//! A daemon that is killed cannot close its browser. On Linux the kernel asks the browser to end
//! then, which it does as when it is closed. The kernel goes by the thread that started the
//! browser, not by the process, and tokio's threads come and go. So one thread, which is there
//! for as long as the process, starts all browsers. Other systems have nothing like it.

use std::io;

use tokio::process::{Child, Command};

#[cfg(not(target_os = "linux"))]
pub fn spawn(mut command: Command) -> io::Result<Child> {
    command.spawn()
}

/// Starts `command` as a process that is sent `SIGTERM` when this one ends in any way.
#[cfg(target_os = "linux")]
pub fn spawn(mut command: Command) -> io::Result<Child> {
    use std::sync::{OnceLock, mpsc};

    type Start = Box<dyn FnOnce() + Send>;
    static STARTER: OnceLock<Option<mpsc::Sender<Start>>> = OnceLock::new();

    let starter = STARTER.get_or_init(|| {
        let (sender, starts) = mpsc::channel::<Start>();
        std::thread::Builder::new()
            .name("browser-starter".to_string())
            // (The sender is never dropped, so this ends with the process.)
            .spawn(move || starts.into_iter().for_each(|start| start()))
            .is_ok()
            .then_some(sender)
    });
    let ended = || io::Error::other("the thread that starts browsers is gone");
    let runtime = tokio::runtime::Handle::current();
    let (done, result) = mpsc::sync_channel(1);
    let start: Start = Box::new(move || {
        let _runtime = runtime.enter();
        end_with_us(&mut command);
        let _ = done.send(command.spawn());
    });
    (starter.as_ref().ok_or_else(ended)?.send(start)).map_err(|_| ended())?;
    // (As long as a fork takes.)
    result.recv().map_err(|_| ended())?
}

#[cfg(target_os = "linux")]
fn end_with_us(command: &mut Command) {
    let us = std::process::id();
    let ask = move || {
        // SAFETY: a plain system call with constant arguments.
        if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // We may have ended before the kernel was asked.
        if std::os::unix::process::parent_id() != us {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        Ok(())
    };
    // SAFETY: between fork and exec, `ask` only makes system calls that are safe in a signal
    // handler and allocates nothing.
    unsafe { command.pre_exec(ask) };
}
