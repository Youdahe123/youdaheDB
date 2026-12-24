//! Waking a thread that is blocked on a socket.

use std::ffi::c_void;
use std::net::TcpStream;
use std::os::windows::io::{AsRawSocket, RawHandle};

#[link(name = "kernel32", kind = "raw-dylib")]
extern "system" {
    fn CancelIoEx(handle: RawHandle, overlapped: *mut c_void) -> i32;
}

/// Makes reads and writes other threads are blocked in on this socket (or a
/// clone of it) return an error now. Later calls aren't affected, so shut the
/// socket down first: on Windows a shutdown stops new reads but doesn't wake
/// one already waiting.
pub fn wake_blocked(stream: &TcpStream) {
    // SAFETY: the socket stays open for the call, a socket is a valid handle
    // here, and null means every pending operation on it. It fails only when
    // nothing was pending.
    unsafe { CancelIoEx(stream.as_raw_socket() as RawHandle, std::ptr::null_mut()) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::{Shutdown, TcpListener};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn a_blocked_read_wakes_after_a_shutdown() {
        for timeout in [None, Some(Duration::from_secs(120))] {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let _peer = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let (server, _) = l.accept().unwrap();
            server.set_read_timeout(timeout).unwrap();
            let mut reader = server.try_clone().unwrap();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let first = reader.read(&mut [0u8; 8]).is_ok_and(|n| n > 0);
                // reading again must not block either
                let again = reader.read(&mut [0u8; 8]).is_ok_and(|n| n > 0);
                tx.send((first, again)).unwrap();
            });
            std::thread::sleep(Duration::from_millis(200));
            server.shutdown(Shutdown::Read).unwrap();
            wake_blocked(&server);
            let got = rx.recv_timeout(Duration::from_secs(10));
            assert_eq!(got.expect("the read never woke"), (false, false));
        }
    }
}
