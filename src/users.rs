//! The users file (#117): SCRAM-SHA-256 verifiers, never passwords.
//!
//! ```text
//! # youdaheDB users: SCRAM-SHA-256 verifiers. Change with --add-user / --remove-user.
//! #! secret=<base64, 32 bytes>
//! #! iterations=100000
//! alice:<salt b64>:100000:<StoredKey b64>:<ServerKey b64>
//! agent:<salt b64>:100000:<StoredKey b64>:<ServerKey b64>:ro
//! ```
//!
//! - An optional sixth field `ro` makes the user read-only (#129): the
//!   server refuses every request that writes. Files without it still parse,
//!   and a read-write user's line has no sixth field.
//!
//! - `secret` is made once, when the file is created, and never changes.
//!   Unknown user names get a stand-in verifier derived from it, so a
//!   login attempt can't tell an unknown name from a wrong password, even
//!   across restarts.
//! - `iterations` is the one PBKDF2 count every user has, so the count in
//!   the server-first message can't tell real users from stand-ins either.
//! - The file must be private (mode 0600): anyone holding a StoredKey and
//!   one sniffed login can log in as that user. Writes go to a new private
//!   temp file, fsync, rename, then a directory sync.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::crypto::{base64_decode, base64_encode, hmac_sha256_parts, DIGEST_LEN};
use crate::env::EnvRef;
use crate::scram::{valid_name, valid_password, Verifier, MIN_ITERATIONS};

/// Iterations for a new file. The server never runs PBKDF2 (it holds only
/// verifiers), so a high count costs only the client, once per login.
pub const DEFAULT_ITERATIONS: u32 = 100_000;
/// Most iterations a users file may set: a client must finish PBKDF2 well
/// within the server's handshake deadline (5 s by default).
pub const MAX_ITERATIONS: u32 = 1_000_000;
const SALT_LEN: usize = 16;
const MAX_FILE: u64 = 16 << 20;
const HEADER: &str =
    "# youdaheDB users: SCRAM-SHA-256 verifiers. Change with --add-user / --remove-user.\n";

pub struct UsersFile {
    secret: [u8; DIGEST_LEN],
    iterations: u32,
    users: BTreeMap<String, Verifier>,
    // names of the read-only users, each also in `users`
    readonly: BTreeSet<String>,
}

// the secret and verifiers stay out of logs
impl fmt::Debug for UsersFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsersFile")
            .field("iterations", &self.iterations)
            .field("users", &self.users.len())
            .field("readonly", &self.readonly.len())
            .finish_non_exhaustive()
    }
}

fn invalid(path: &Path, line: Option<usize>, msg: impl fmt::Display) -> io::Error {
    let at = match line {
        Some(l) => format!("{}:{l}", path.display()),
        None => path.display().to_string(),
    };
    io::Error::new(io::ErrorKind::InvalidData, format!("{at}: {msg}"))
}

fn invalid_kind(kind: io::ErrorKind, path: &Path, msg: impl fmt::Display) -> io::Error {
    io::Error::new(kind, format!("users file {}: {msg}", path.display()))
}

fn key32(s: &str) -> Option<[u8; DIGEST_LEN]> {
    base64_decode(s)?.try_into().ok()
}

impl UsersFile {
    /// A new, empty file's contents: a fresh secret and `iterations`.
    pub fn new(env: &EnvRef, iterations: u32) -> io::Result<UsersFile> {
        if !(MIN_ITERATIONS..=MAX_ITERATIONS).contains(&iterations) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("iterations must be between {MIN_ITERATIONS} and {MAX_ITERATIONS}"),
            ));
        }
        let mut secret = [0u8; DIGEST_LEN];
        env.fill_secure_random(&mut secret)?;
        Ok(UsersFile {
            secret,
            iterations,
            users: BTreeMap::new(),
            readonly: BTreeSet::new(),
        })
    }

    /// Reads and checks the file. Refuses one that group or others can
    /// read, one over 16 MiB, and any malformed line (naming it).
    pub fn load(env: &EnvRef, path: &Path) -> io::Result<UsersFile> {
        let named = |e: io::Error| invalid_kind(e.kind(), path, e);
        if !env.is_private(path).map_err(named)? {
            return Err(invalid(
                path,
                None,
                if cfg!(windows) {
                    "readable by other users; run `icacls FILE /inheritance:r /grant:r \
                     %USERNAME%:F` on it (its verifiers let anyone who also sniffs a login \
                     impersonate that user)"
                } else {
                    "readable by other users; run `chmod 600` on it (its verifiers let anyone \
                     who also sniffs a login impersonate that user)"
                },
            ));
        }
        let mut bytes = Vec::new();
        env.open_read(path)
            .and_then(|f| f.take(MAX_FILE + 1).read_to_end(&mut bytes))
            .map_err(named)?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(invalid(path, None, "larger than 16 MiB"));
        }
        let text = String::from_utf8(bytes).map_err(|_| invalid(path, None, "not UTF-8 text"))?;
        Self::parse(&text, path)
    }

    fn parse(text: &str, path: &Path) -> io::Result<UsersFile> {
        let mut secret = None;
        let mut iterations = None;
        let mut users = BTreeMap::new();
        let mut readonly = BTreeSet::new();
        for (i, line) in text.lines().enumerate() {
            let n = Some(i + 1);
            if let Some(h) = line.strip_prefix("#!") {
                if !users.is_empty() {
                    return Err(invalid(path, n, "header lines (#!) go before the users"));
                }
                match h.trim().split_once('=') {
                    Some(("secret", v)) if secret.is_none() => {
                        secret =
                            Some(key32(v).ok_or_else(|| {
                                invalid(path, n, "secret is not 32 bytes of base64")
                            })?)
                    }
                    Some(("iterations", v)) if iterations.is_none() => {
                        iterations = Some(
                            v.parse::<u32>()
                                .ok()
                                .filter(|i| (MIN_ITERATIONS..=MAX_ITERATIONS).contains(i))
                                .ok_or_else(|| {
                                    invalid(
                                        path,
                                        n,
                                        format!(
                                            "iterations must be between {MIN_ITERATIONS} and \
                                             {MAX_ITERATIONS}"
                                        ),
                                    )
                                })?,
                        )
                    }
                    _ => return Err(invalid(path, n, "unknown or repeated header line")),
                }
                continue;
            }
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (true, Some(iters)) = (secret.is_some(), iterations) else {
                return Err(invalid(
                    path,
                    n,
                    "a user before the #! secret and #! iterations lines",
                ));
            };
            let f: Vec<&str> = line.split(':').collect();
            let (name, salt, it, stored, server, ro) = match f[..] {
                [name, salt, it, stored, server] => (name, salt, it, stored, server, false),
                [name, salt, it, stored, server, "ro"] => (name, salt, it, stored, server, true),
                _ => {
                    return Err(invalid(
                        path,
                        n,
                        "expected name:salt:iterations:storedkey:serverkey, then :ro for a \
                         read-only user",
                    ))
                }
            };
            if !valid_name(name) {
                return Err(invalid(
                    path,
                    n,
                    "user names are [A-Za-z0-9_.-], 1 to 64 characters",
                ));
            }
            let salt = base64_decode(salt)
                .filter(|s| s.len() == SALT_LEN)
                .ok_or_else(|| invalid(path, n, "salt is not base64 of exactly 16 bytes"))?;
            if it.parse::<u32>().ok() != Some(iters) {
                return Err(invalid(
                    path,
                    n,
                    format!("every user must have the file's iteration count ({iters})"),
                ));
            }
            let (Some(stored_key), Some(server_key)) = (key32(stored), key32(server)) else {
                return Err(invalid(path, n, "keys must be 32 bytes of base64"));
            };
            let v = Verifier {
                salt,
                iterations: iters,
                stored_key,
                server_key,
            };
            if users.insert(name.to_string(), v).is_some() {
                return Err(invalid(path, n, format!("user {name} appears twice")));
            }
            if ro {
                readonly.insert(name.to_string());
            }
        }
        match (secret, iterations) {
            (Some(secret), Some(iterations)) => Ok(UsersFile {
                secret,
                iterations,
                users,
                readonly,
            }),
            _ => Err(invalid(
                path,
                None,
                "missing the #! secret or #! iterations line; create the file with --add-user",
            )),
        }
    }

    pub fn iterations(&self) -> u32 {
        self.iterations
    }

    pub fn len(&self) -> usize {
        self.users.len()
    }

    pub fn is_empty(&self) -> bool {
        self.users.is_empty()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.users.contains_key(name)
    }

    /// Whether `name` is a read-only user. False for an unknown name.
    pub fn is_readonly(&self, name: &str) -> bool {
        self.readonly.contains(name)
    }

    /// Makes an existing user read-only or read-write; false if there is no
    /// such user.
    pub fn set_readonly(&mut self, name: &str, readonly: bool) -> bool {
        if !self.users.contains_key(name) {
            return false;
        }
        if readonly {
            self.readonly.insert(name.to_string());
        } else {
            self.readonly.remove(name);
        }
        true
    }

    /// The user's verifier and true, or for an unknown name a stand-in and
    /// false. A stand-in has the same salt length and iteration count as a
    /// real one, and the same salt every time for the same name.
    pub fn lookup(&self, name: &str) -> (Verifier, bool) {
        // the stand-in is derived for every name, known or not, so the reply
        // takes as long either way
        let derive = |label: &[u8]| hmac_sha256_parts(&self.secret, &[label, name.as_bytes()]);
        let stand_in = Verifier {
            salt: derive(b"salt\0")[..SALT_LEN].to_vec(),
            iterations: self.iterations,
            stored_key: derive(b"stored\0"),
            server_key: derive(b"server\0"),
        };
        match self.users.get(name) {
            Some(v) => (std::hint::black_box(v.clone()), std::hint::black_box(true)),
            None => (stand_in, false),
        }
    }

    /// Adds `name`, or replaces its password. Runs PBKDF2 once.
    pub fn set_password(&mut self, env: &EnvRef, name: &str, password: &str) -> io::Result<()> {
        if !valid_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "user names are [A-Za-z0-9_.-], 1 to 64 characters, not starting with -",
            ));
        }
        valid_password(password).map_err(|m| io::Error::new(io::ErrorKind::InvalidInput, m))?;
        let mut salt = [0u8; SALT_LEN];
        env.fill_secure_random(&mut salt)?;
        self.users.insert(
            name.to_string(),
            Verifier::from_password(password, &salt, self.iterations),
        );
        Ok(())
    }

    /// Removes `name`; false if there was no such user.
    pub fn remove(&mut self, name: &str) -> bool {
        self.readonly.remove(name);
        self.users.remove(name).is_some()
    }

    pub fn to_text(&self) -> String {
        let mut out = String::from(HEADER);
        out.push_str(&format!("#! secret={}\n", base64_encode(&self.secret)));
        out.push_str(&format!("#! iterations={}\n", self.iterations));
        for (name, v) in &self.users {
            out.push_str(&format!(
                "{name}:{}:{}:{}:{}{}\n",
                base64_encode(&v.salt),
                v.iterations,
                base64_encode(&v.stored_key),
                base64_encode(&v.server_key),
                if self.readonly.contains(name) {
                    ":ro"
                } else {
                    ""
                }
            ));
        }
        out
    }

    /// Takes the edit lock for the users file at `path` (`<path>.lock`),
    /// waiting up to 10 s for another edit to finish. Hold it from load to
    /// save, or two edits at once can each save over the other's change.
    pub fn lock_for_edit(env: &EnvRef, path: &Path) -> io::Result<Box<dyn crate::env::EnvLock>> {
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        let deadline = env.now() + std::time::Duration::from_secs(10);
        loop {
            match env.lock_file(&lock_path) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && env.now() < deadline => {
                    env.sleep(std::time::Duration::from_millis(20))
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!("{} is held by another edit; try again", lock_path.display()),
                    ))
                }
                other => return other,
            }
        }
    }

    /// Replaces the file at `path` atomically and durably: a new private
    /// temp file beside it (a random name, created exclusively), fsync,
    /// rename over `path`, then a directory sync.
    pub fn save(&self, env: &EnvRef, path: &Path) -> io::Result<()> {
        let mut tag = [0u8; 8];
        env.fill_secure_random(&mut tag)?;
        let tag: String = tag.iter().map(|b| format!("{b:02x}")).collect();
        let mut tmp = PathBuf::from(path);
        let name = path
            .file_name()
            .ok_or_else(|| invalid(path, None, "not a file path"))?
            .to_string_lossy()
            .into_owned();
        tmp.set_file_name(format!(".{name}.{tag}.tmp"));
        let result = (|| {
            let mut f = env.create_private(&tmp)?;
            f.write_all(self.to_text().as_bytes())?;
            f.sync_all()?;
            drop(f);
            env.rename(&tmp, path)?;
            env.sync_dir(path)
        })();
        if result.is_err() {
            let _ = env.remove_file(&tmp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MemEnv;
    use std::sync::Arc;

    fn env() -> EnvRef {
        Arc::new(MemEnv::new(117))
    }

    fn file(iterations: u32) -> (EnvRef, UsersFile) {
        let env = env();
        let f = UsersFile::new(&env, iterations).unwrap();
        (env, f)
    }

    #[test]
    fn save_load_round_trip() {
        let (env, mut f) = file(MIN_ITERATIONS);
        f.set_password(&env, "alice", "correct horse").unwrap();
        f.set_password(&env, "bob", "battery staple").unwrap();
        env.create_dir_all(Path::new("/d")).unwrap();
        let p = Path::new("/d/users");
        f.save(&env, p).unwrap();
        let g = UsersFile::load(&env, p).unwrap();
        assert_eq!(g.to_text(), f.to_text());
        assert_eq!(g.len(), 2);
        assert!(g.lookup("alice").1);
        // no temp file left behind
        assert_eq!(env.read_dir(Path::new("/d")).unwrap().len(), 1);
    }

    #[test]
    fn unknown_users_look_like_real_ones_and_stay_the_same() {
        let (env, mut f) = file(20_000);
        f.set_password(&env, "alice", "correct horse").unwrap();
        let (real, known) = f.lookup("alice");
        assert!(known);
        let (fake, known) = f.lookup("mallory");
        assert!(!known);
        assert_eq!(fake.iterations, real.iterations);
        assert_eq!(fake.salt.len(), real.salt.len());
        // same answer every time, and after a save and reload (a restart)
        assert_eq!(f.lookup("mallory").0, fake);
        env.create_dir_all(Path::new("/d")).unwrap();
        f.save(&env, Path::new("/d/u")).unwrap();
        let g = UsersFile::load(&env, Path::new("/d/u")).unwrap();
        assert_eq!(g.lookup("mallory").0, fake);
        assert_ne!(g.lookup("trudy").0.salt, fake.salt);
    }

    #[test]
    fn malformed_files_name_the_line() {
        let (env, mut f) = file(MIN_ITERATIONS);
        f.set_password(&env, "alice", "correct horse").unwrap();
        let good = f.to_text();
        let p = Path::new("/u");
        assert!(UsersFile::parse(&good, p).is_ok());
        let alice = good.lines().nth(3).unwrap().to_string();
        let swap = |from: &str, to: &str| good.replacen(from, to, 1);
        for (bad, want) in [
            (good.replace("#! secret", "#! sekret"), ":2: unknown"),
            (
                good.replace("#! iterations=4096", "#! iterations=4095"),
                ":3: iterations",
            ),
            (format!("{good}{alice}\n"), ":5: user alice appears twice"),
            (swap("alice:", "al ice:"), ":4: user names"),
            (swap(":4096:", ":4097:"), ":4: every user"),
            (good.replace(&alice, "alice:AAAA:4096:x:y"), ":4: salt"),
            (format!("{good}bob:x\n"), ":5: expected"),
            (
                good.lines()
                    .filter(|l| !l.starts_with("#! secret"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                ":3: a user before",
            ),
            (format!("{good}#! iterations=4096\n"), ":5: header lines"),
            (HEADER.to_string(), "missing the #! secret"),
        ] {
            let e = UsersFile::parse(&bad, p).err().unwrap().to_string();
            assert!(e.contains(want), "{e} (wanted {want:?})");
        }
    }

    #[test]
    fn read_only_users_parse_and_round_trip() {
        let (env, mut f) = file(MIN_ITERATIONS);
        f.set_password(&env, "alice", "correct horse").unwrap();
        f.set_password(&env, "agent", "battery staple").unwrap();
        // an old file (five fields) parses, and nobody is read-only
        let old = f.to_text();
        assert!(!old.contains(":ro"));
        let p = Path::new("/u");
        let g = UsersFile::parse(&old, p).unwrap();
        assert!(!g.is_readonly("alice") && !g.is_readonly("agent"));
        // only the read-only user's line gets the sixth field
        assert!(f.set_readonly("agent", true));
        assert!(!f.set_readonly("nobody", true));
        let text = f.to_text();
        assert_eq!(text.matches(":ro\n").count(), 1);
        assert!(text
            .lines()
            .any(|l| l.starts_with("agent:") && l.ends_with(":ro")));
        let g = UsersFile::parse(&text, p).unwrap();
        assert!(g.is_readonly("agent"));
        assert!(!g.is_readonly("alice"));
        assert!(!g.is_readonly("mallory"));
        assert_eq!(g.to_text(), text);
        // and back to read-write; removing forgets it
        f.set_readonly("agent", false);
        assert!(!f.to_text().contains(":ro"));
        f.set_readonly("agent", true);
        f.remove("agent");
        f.set_password(&env, "agent", "battery staple").unwrap();
        assert!(!f.is_readonly("agent"));
        // a sixth field other than ro, or a seventh, is refused
        let agent = text.lines().find(|l| l.starts_with("agent:")).unwrap();
        for bad in [
            agent.replace(":ro", ":rw"),
            format!("{agent}:ro"),
            agent.replace(":ro", ":"),
        ] {
            let e = UsersFile::parse(&text.replace(agent, &bad), p)
                .err()
                .unwrap()
                .to_string();
            assert!(e.contains("expected"), "{e}");
        }
    }

    #[test]
    fn names_passwords_and_iterations_are_checked() {
        let (env, mut f) = file(MIN_ITERATIONS);
        assert!(f.set_password(&env, "a b", "correct horse").is_err());
        assert!(f.set_password(&env, "alice", "short").is_err());
        assert!(f.set_password(&env, "alice", "pässwörd!!").is_err());
        assert!(UsersFile::new(&env, MIN_ITERATIONS - 1).is_err());
        assert!(UsersFile::new(&env, MAX_ITERATIONS + 1).is_err());
        f.set_password(&env, "alice", "correct horse").unwrap();
        let before = f.lookup("alice").0;
        f.set_password(&env, "alice", "new password!").unwrap();
        assert_ne!(f.lookup("alice").0, before);
        assert!(f.remove("alice"));
        assert!(!f.remove("alice"));
    }
}
