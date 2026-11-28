use std::io::{self, Write};
use std::time::{Duration, Instant};

/// A write on a socket that can't block past `deadline`: non-blocking,
/// waiting in steps of at most 2 ms while the socket is full.
pub(crate) fn write_nonblocking<S: Write>(
    sock: &mut S,
    set_nonblocking: impl Fn(&S, bool) -> io::Result<()>,
    buf: &[u8],
    deadline: Instant,
) -> io::Result<usize> {
    set_nonblocking(sock, true)?;
    let r = loop {
        // Checked before every attempt: a writable socket would take
        // bytes past an expired deadline (Terra 2 #10025).
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Err(io::Error::new(io::ErrorKind::TimedOut, "write timed out"));
        }
        match sock.write(buf) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(left.min(Duration::from_millis(2)));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            r => break r,
        }
    };
    set_nonblocking(sock, false)?;
    r
}
