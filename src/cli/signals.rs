use libc::{c_int, c_void, siginfo_t};
use std::io::{self, PipeWriter, Read, Write};
use std::sync::OnceLock;
use std::{mem, ptr, thread};

const STOPPING: [c_int; 8] = [
    libc::SIGINT,
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGALRM,
    libc::SIGXCPU,
];

static RECEIVED: OnceLock<PipeWriter> = OnceLock::new();

type Handler = extern "C" fn(c_int, *mut siginfo_t, *mut c_void);

pub struct Signal {
    pub number: c_int,
    /// Whether it's a key like Ctrl+C, which the terminal sends to everything that runs in it.
    pub is_key: bool,
}

/// Call a function on every signal that asks the program to stop, instead of just stopping.
pub fn listen(mut on_signal: impl FnMut(Signal) + Send + 'static) -> io::Result<()> {
    let (mut received, writer) = io::pipe()?;
    RECEIVED
        .set(writer)
        .map_err(|_| io::Error::other("already listening to signals"))?;
    thread::spawn(move || {
        let mut signal = [0; 2];
        while received.read_exact(&mut signal).is_ok() {
            on_signal(Signal {
                number: signal[0].into(),
                is_key: signal[1] != 0,
            });
        }
    });
    // writing over a file size limit is an error then, instead of the end of the program
    handle(libc::SIGXFSZ, do_nothing)?;
    let mut stopping = STOPPING.into_iter();
    stopping.try_for_each(|signal| handle(signal, note))
}

fn handle(signal: c_int, handler: Handler) -> io::Result<()> {
    // SAFETY: zeros are a valid `sigaction`, and handlers only do what they can in a signal
    unsafe {
        let mut action: libc::sigaction = mem::zeroed();
        check(libc::sigaction(signal, ptr::null(), &mut action))?;
        let is_ignored = action.sa_sigaction == libc::SIG_IGN;
        if is_ignored && !matches!(signal, libc::SIGINT | libc::SIGTERM) {
            return Ok(()); // `nohup` asks for this, and scripts do for background programs
        }
        action.sa_sigaction = handler as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
        check(libc::sigaction(signal, &action, ptr::null_mut()))
    }
}

/// Unlike ignoring a signal, this doesn't also apply to the programs that are started.
extern "C" fn do_nothing(_signal: c_int, _info: *mut siginfo_t, _context: *mut c_void) {}

/// Pass a signal on to where more than what's safe in a signal handler can be done.
extern "C" fn note(signal: c_int, info: *mut siginfo_t, _context: *mut c_void) {
    // SAFETY: this is the thread's own error number, which the code that was interrupted can need
    let error_number = unsafe { &mut *libc::__errno_location() };
    let before = *error_number;
    // SAFETY: the kernel always gives this to handlers with SA_SIGINFO
    let is_from_kernel = unsafe { (*info).si_code } == libc::SI_KERNEL;
    let is_key = matches!(signal, libc::SIGINT | libc::SIGQUIT) && is_from_kernel;
    if let Some(mut writer) = RECEIVED.get() {
        let _ = writer.write(&[signal as u8, is_key.into()]);
    }
    *error_number = before;
}

fn check(result: c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}
