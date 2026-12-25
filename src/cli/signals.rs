use libc::{c_int, c_void, siginfo_t};
use std::io::{self, PipeWriter, Read, Write};
use std::sync::OnceLock;
use std::{mem, ptr, thread};

const STOPPING: [c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

static RECEIVED: OnceLock<PipeWriter> = OnceLock::new();

/// Call a function on every signal that asks the program to stop, instead of just stopping.
pub fn listen(mut on_signal: impl FnMut(c_int) + Send + 'static) -> io::Result<()> {
    let (mut received, writer) = io::pipe()?;
    RECEIVED
        .set(writer)
        .map_err(|_| io::Error::other("already listening to signals"))?;
    thread::spawn(move || {
        let mut signal = [0];
        while received.read_exact(&mut signal).is_ok() {
            on_signal(signal[0].into());
        }
    });
    STOPPING.into_iter().try_for_each(handle)
}

fn handle(signal: c_int) -> io::Result<()> {
    // SAFETY: zeros are a valid `sigaction`, and `note` only does what a signal handler can do
    unsafe {
        let mut action: libc::sigaction = mem::zeroed();
        check(libc::sigaction(signal, ptr::null(), &mut action))?;
        if signal == libc::SIGHUP && action.sa_sigaction == libc::SIG_IGN {
            return Ok(()); // `nohup` asks for this
        }
        action.sa_sigaction = note as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
        check(libc::sigaction(signal, &action, ptr::null_mut()))
    }
}

/// Pass a signal on to where more than what's safe in a signal handler can be done.
extern "C" fn note(signal: c_int, _info: *mut siginfo_t, _context: *mut c_void) {
    // SAFETY: this is the thread's own error number, which the code that was interrupted can need
    let error_number = unsafe { &mut *libc::__errno_location() };
    let before = *error_number;
    if let Some(mut writer) = RECEIVED.get() {
        let _ = writer.write(&[signal as u8]);
    }
    *error_number = before;
}

fn check(result: c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}
