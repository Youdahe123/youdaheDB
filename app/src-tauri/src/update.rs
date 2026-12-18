//! "Update available": asks youdahedb.dev which version the download page
//! offers and compares it with this app's.
//!
//! The app has no HTTP client of its own (the engine is std-only, with no
//! TLS by default), and the endpoint sends no CORS header the webview could
//! use, so this runs the OS's own `curl` (macOS, Windows 10+, most Linux).
//! Without it, or offline, the check just finds nothing.

use std::cmp::Ordering;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

/// Public JSON: `{ "version": "0.1.5", "size": 12345678 }`.
pub const RELEASE_URL: &str = "https://youdahedb.dev/api/beta/release";

#[derive(Deserialize)]
struct Release {
    version: String,
}

/// What the window shows in its banner.
#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct Available {
    pub version: String,
}

/// The released version if it's newer than `current`. `None` when it isn't,
/// or when the check couldn't run (offline, no curl, a bad answer).
pub fn check(current: &str) -> Option<Available> {
    newer(&fetch()?, current)
}

fn fetch() -> Option<String> {
    let mut cmd = Command::new("curl");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd
        // https only, also across redirects; fail on HTTP errors; 10 s cap
        .args([
            "-fsS",
            "--proto",
            "=https",
            "--max-time",
            "10",
            "--max-filesize",
            "65536",
        ])
        .arg(RELEASE_URL)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let r: Release = serde_json::from_slice(&out.stdout).ok()?;
    Some(r.version)
}

/// `released` if it's a valid version newer than `current`.
pub fn newer(released: &str, current: &str) -> Option<Available> {
    let released = released.trim().trim_start_matches('v');
    let (a, b) = (
        parse(released)?,
        parse(current.trim().trim_start_matches('v'))?,
    );
    (compare(&a, &b) == Ordering::Greater).then(|| Available {
        version: released.to_string(),
    })
}

struct Version<'a> {
    nums: [u64; 3],
    pre: Option<&'a str>,
}

/// MAJOR.MINOR.PATCH with an optional -PRERELEASE (build metadata dropped).
fn parse(v: &str) -> Option<Version<'_>> {
    if v.is_empty() || v.len() > 64 {
        return None;
    }
    let v = v.split('+').next()?;
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let mut nums = [0u64; 3];
    let mut parts = core.split('.');
    for n in &mut nums {
        let p = parts.next()?;
        if p.is_empty() || !p.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        *n = p.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    if let Some(p) = pre {
        let ok =
            |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-');
        if !p.split('.').all(ok) {
            return None;
        }
    }
    Some(Version { nums, pre })
}

/// Semver precedence: numbers first; a pre-release sorts before its release;
/// pre-release fields compare numerically when both are numbers.
fn compare(a: &Version, b: &Version) -> Ordering {
    a.nums.cmp(&b.nums).then_with(|| match (a.pre, b.pre) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => {
            let (mut xs, mut ys) = (x.split('.'), y.split('.'));
            loop {
                match (xs.next(), ys.next()) {
                    (None, None) => return Ordering::Equal,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                    (Some(p), Some(q)) => {
                        let o = match (p.parse::<u64>(), q.parse::<u64>()) {
                            (Ok(m), Ok(n)) => m.cmp(&n),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => p.cmp(q),
                        };
                        if o != Ordering::Equal {
                            return o;
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_newer(a: &str, b: &str) -> bool {
        newer(a, b).is_some()
    }

    #[test]
    fn semver_order() {
        assert_eq!(
            newer("0.1.6", "0.1.5"),
            Some(Available {
                version: "0.1.6".into()
            })
        );
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("0.1.10", "0.1.9")); // numbers, not strings
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(is_newer("v0.1.6", "0.1.5"));
        assert!(!is_newer("0.1.5", "0.1.5"));
        assert!(!is_newer("0.1.4", "0.1.5"));
        // a pre-release sorts before its release
        assert!(!is_newer("0.1.6-beta.1", "0.1.6"));
        assert!(is_newer("0.1.6", "0.1.6-beta.1"));
        assert!(is_newer("0.1.6-beta.1", "0.1.5"));
        assert!(is_newer("0.1.6-beta.10", "0.1.6-beta.2"));
        assert!(is_newer("0.1.6-rc.1", "0.1.6-beta.9"));
        assert!(!is_newer("0.1.5+build.7", "0.1.5"));
    }

    #[test]
    fn junk_is_never_newer() {
        for bad in [
            "",
            "latest",
            "1.2",
            "1.2.3.4",
            "9.x.0",
            "99.0.0-",
            "99.0.0-a..b",
            "99.0.0-<b>",
            "-1.0.0",
        ] {
            assert!(!is_newer(bad, "0.1.5"), "{bad:?}");
        }
        assert!(!is_newer("0.1.6", "garbage"));
    }

    #[test]
    fn the_url_is_fixed_https() {
        assert!(RELEASE_URL.starts_with("https://youdahedb.dev/"));
    }
}
