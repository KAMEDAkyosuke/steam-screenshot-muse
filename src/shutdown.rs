//! Lets a token refresh finish before SIGTERM, SIGINT or SIGHUP ends the
//! process. The server replaces both tokens when it takes a refresh, so an end
//! before the new ones are saved would lose them. The old refresh token works
//! once more, but a second loss in a row would end the pairing.

use std::io::Read;
use std::os::fd::IntoRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread;

static REFRESHING: Mutex<()> = Mutex::new(());
static PIPE: AtomicI32 = AtomicI32::new(-1);

/// While this is held, the process does not end on a signal. A refresh takes
/// at most the API client's 30 s; systemd waits longer than that by default.
pub fn hold() -> MutexGuard<'static, ()> {
    REFRESHING.lock().unwrap()
}

extern "C" fn on_signal(signal: libc::c_int) {
    let byte = signal as u8;
    // SAFETY: write is async-signal-safe, and the descriptor stays open.
    unsafe { libc::write(PIPE.load(Ordering::Relaxed), (&byte as *const u8).cast(), 1) };
}

/// Makes the signals wait for `hold`.
pub fn install() {
    let (mut signals, writer) = UnixStream::pair().expect("a socket pair");
    PIPE.store(writer.into_raw_fd(), Ordering::Relaxed);
    thread::spawn(move || {
        let mut signal = [0u8];
        if signals.read_exact(&mut signal).is_ok() {
            let _held = hold();
            let signal = libc::c_int::from(signal[0]);
            // SAFETY: back to the default action, which ends the process.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
        }
    });
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only writes to a socket. SA_RESTART, so that
        // reads and waits elsewhere go on.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}
