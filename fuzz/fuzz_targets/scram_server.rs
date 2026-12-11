//! The server side of a SCRAM-SHA-256 login (#117) against arbitrary client
//! messages.
//!
//! The input is split at its first 0xFF byte into a client-first and a
//! client-final message. Whatever they are, the server session must return
//! an error or a server-final, never panic. And it must never accept a login
//! for an unknown user, or for a known one without the password: a fuzzer
//! can't compute a valid proof, so any success is a bypass.
#![no_main]

use std::sync::{Arc, OnceLock};

use libfuzzer_sys::fuzz_target;
use youdaheDB::env::{EnvRef, MemEnv};
use youdaheDB::scram::{ServerSession, MIN_ITERATIONS};
use youdaheDB::users::UsersFile;

fn users() -> &'static UsersFile {
    static USERS: OnceLock<UsersFile> = OnceLock::new();
    USERS.get_or_init(|| {
        let env: EnvRef = Arc::new(MemEnv::new(117));
        let mut u = UsersFile::new(&env, MIN_ITERATIONS).unwrap();
        u.set_password(&env, "alice", "a password nobody guesses")
            .unwrap();
        u
    })
}

fuzz_target!(|data: &[u8]| {
    let (first, last) = match data.iter().position(|&b| b == 0xFF) {
        Some(i) => (&data[..i], &data[i + 1..]),
        None => (data, &[][..]),
    };
    let (Ok(first), Ok(last)) = (std::str::from_utf8(first), std::str::from_utf8(last)) else {
        return;
    };
    let users = users();
    let Ok((session, _server_first)) = ServerSession::start(
        first,
        |name| users.lookup(name),
        "fuzzservernonce0123456789",
    ) else {
        return;
    };
    assert!(
        session.finish(last).is_err(),
        "accepted a login without the password: {first:?} / {last:?}"
    );
});
