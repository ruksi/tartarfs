use super::signals::Signal;
use libc::c_int;
use std::ffi::OsString;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus};
use std::{io, mem, thread};

/// The command to run while the archives are mounted.
pub struct Running {
    child: Child,
}

impl Running {
    pub fn start(
        command: &[OsString],
        on_exit: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        let (program, args) = command.split_first().expect("the command isn't empty");
        let child = Command::new(program).args(args).spawn()?;
        let id = child.id();
        thread::spawn(move || {
            // its id stays taken with WNOWAIT, so signals for it can't reach another process
            // SAFETY: zeros are a valid `siginfo_t`
            unsafe {
                let mut info = mem::zeroed();
                libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT);
            }
            on_exit();
        });
        Ok(Self { child })
    }

    /// Send a signal to the command, unless it got it already.
    pub fn pass_on(&self, signal: &Signal) {
        if !signal.is_ctrl_c {
            // SAFETY: this only sends a signal
            unsafe { libc::kill(self.child.id() as c_int, signal.number) };
        }
    }

    /// Get what a shell would exit with after the command.
    pub fn exit_code(mut self) -> u8 {
        let code = |status: ExitStatus| status.code().or(status.signal().map(|s| 128 + s));
        let status = self.child.wait().ok();
        status.and_then(code).unwrap_or(1) as u8
    }
}

/// Get what a shell would exit with if it can't start a command.
pub fn exit_code_without_start(error: &io::Error) -> u8 {
    match error.kind() {
        io::ErrorKind::NotFound => 127,
        _ => 126,
    }
}
