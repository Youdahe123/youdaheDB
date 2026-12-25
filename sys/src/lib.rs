//! The Windows system calls youdaheDB needs and std doesn't offer (#146).
//!
//! The engine forbids unsafe code. Calling the operating system needs it, so
//! the calls live here, each behind a safe function. Empty on other systems.
#![cfg(windows)]
// clippy.toml sends engine code through Env; this crate is what's under it
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod net;
mod private;

pub use net::wake_blocked;
pub use private::{create_private, is_private};

#[link(name = "bcryptprimitives", kind = "raw-dylib")]
extern "system" {
    // BOOL ProcessPrng(PBYTE pbData, SIZE_T cbData);
    fn ProcessPrng(data: *mut u8, len: usize) -> i32;
}

/// Fills `buf` from Windows' per-process secure random generator, the one std
/// seeds its hash maps from. False if the system refused; `buf` is then not
/// random. Microsoft documents that it never fails.
#[must_use]
pub fn fill_secure_random(buf: &mut [u8]) -> bool {
    // SAFETY: the pointer and length are those of one writable slice, which
    // the call fills and doesn't keep.
    unsafe { ProcessPrng(buf.as_mut_ptr(), buf.len()) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_every_byte_and_never_repeats() {
        assert!(fill_secure_random(&mut []));
        let mut seen = [false; 64];
        let mut last = [0u8; 64];
        for _ in 0..64 {
            let mut buf = [0u8; 64];
            assert!(fill_secure_random(&mut buf));
            assert_ne!(buf, last);
            for (seen, b) in seen.iter_mut().zip(buf) {
                *seen |= b != 0;
            }
            last = buf;
        }
        assert_eq!(seen, [true; 64], "a byte was never written");
    }
}
