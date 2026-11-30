//! Readiness wait on a raw (non-blocking) TCP socket: `poll(2)` on Unix, `WSAPoll` on Windows.
//!
//! Why: the channel WebSocket must not use `SO_RCVTIMEO` as its poll primitive. std creates
//! Windows sockets with `WSA_FLAG_OVERLAPPED`; a blocking `recv` that hits `SO_RCVTIMEO` leaves the
//! socket in an indeterminate state, and when the timeout races with arriving data the read fails
//! with `ERROR_IO_PENDING` (os error 997) and data may be lost. With a non-blocking socket, reads
//! return `WouldBlock` deterministically and this helper does the waiting.

use std::io;
use std::net::TcpStream;
use std::time::Duration;

use rustix::event::{poll, PollFd, PollFlags, Timespec};

/// Readiness to wait for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Interest {
    Read,
    Write,
}

/// Waits at most `timeout` until `sock` is readable / writable (or reports an error / hang-up,
/// which the next read / write surfaces). Returns normally on timeout, readiness and `EINTR`;
/// callers re-check their deadline and retry the I/O, so a spurious wake is harmless.
/// No allocation.
pub(crate) fn wait(sock: &TcpStream, interest: Interest, timeout: Duration) -> io::Result<()> {
    let flags = match interest {
        Interest::Read => PollFlags::IN,
        Interest::Write => PollFlags::OUT,
    };
    let mut fds = [PollFd::new(sock, flags)];
    // Cap far below `c_int` milliseconds (WSAPoll / poll take an int timeout).
    let timeout = timeout.min(Duration::from_secs(3600));
    let ts = Timespec {
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    match poll(&mut fds, Some(&ts)) {
        Ok(_) => Ok(()),
        Err(rustix::io::Errno::INTR) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::time::Instant;

    #[test]
    fn read_wait_times_out_then_wakes_on_data() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (b, _) = l.accept().unwrap();
        b.set_nonblocking(true).unwrap();
        let t = Instant::now();
        wait(&b, Interest::Read, Duration::from_millis(30)).unwrap();
        assert!(
            t.elapsed() >= Duration::from_millis(25),
            "{:?}",
            t.elapsed()
        );
        a.write_all(b"x").unwrap();
        let t = Instant::now();
        wait(&b, Interest::Read, Duration::from_secs(5)).unwrap();
        assert!(t.elapsed() < Duration::from_secs(2));
        let t = Instant::now();
        wait(&b, Interest::Write, Duration::from_secs(5)).unwrap();
        assert!(t.elapsed() < Duration::from_secs(2));
    }
}
