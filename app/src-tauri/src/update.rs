//! "Update available": asks youdahedb.dev which version the download page
//! offers and compares it with this app's.
//!
//! The app has no HTTP client of its own (the engine is std-only, with no
//! TLS by default), and the endpoint sends no CORS header the webview could
//! use, so this runs the OS's own `curl` (macOS, Windows 10+, most Linux).
//! Without it, or offline, the check is an error: not the same answer as
//! "nothing newer", so the window knows to ask again.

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

/// The released version if it's newer than `current`, `None` when it isn't.
/// An error when the check couldn't run (offline, no curl, a bad answer).
pub fn check(current: &str) -> Result<Option<Available>, String> {
    Ok(newer(&fetch(RELEASE_URL)?, current))
}

fn fetch(url: &str) -> Result<String, String> {
    let mut cmd = Command::new("curl");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd
        // https only, also across redirects; fail on HTTP errors; 10 s cap
        .args([
            // first: ~/.curlrc can't change what this does
            "-q",
            "-fsS",
            "--proto",
            "=https",
            "--max-time",
            "10",
            "--max-filesize",
            "65536",
        ])
        .arg(url)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("no answer from the update check ({})", out.status));
    }
    let r: Release = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    Ok(r.version)
}

/// `released` if it's a valid version newer than `current`.
pub fn newer(released: &str, current: &str) -> Option<Available> {
    let released = released.trim().trim_start_matches('v');
    let (a, b) = (
        parse(released)?,
        parse(current.trim().trim_start_matches('v'))?,
    );
    (compare(&a, &b) == Ordering::Greater).then(|| Available {
        version: a.shown.to_string(),
    })
}

struct Version<'a> {
    /// MAJOR.MINOR.PATCH[-PRE], what the banner shows: no build metadata
    shown: &'a str,
    nums: [u64; 3],
    pre: Option<&'a str>,
}

/// Strict semver: MAJOR.MINOR.PATCH, an optional -PRERELEASE and +BUILD,
/// each dot-separated fields of [0-9A-Za-z-]. Anything else is `None`; the
/// build metadata is checked, then dropped.
fn parse(v: &str) -> Option<Version<'_>> {
    if v.is_empty() || v.len() > 64 {
        return None;
    }
    let ident =
        |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-');
    let v = match v.split_once('+') {
        Some((v, build)) if build.split('.').all(ident) => v,
        Some(_) => return None,
        None => v,
    };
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
    if pre.is_some_and(|p| !p.split('.').all(ident)) {
        return None;
    }
    Some(Version {
        shown: v,
        nums,
        pre,
    })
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
        // build metadata is checked, then never shown
        assert_eq!(newer("0.1.6+build.7", "0.1.5").unwrap().version, "0.1.6");
        assert_eq!(
            newer("0.1.6-rc.1+b-2", "0.1.5").unwrap().version,
            "0.1.6-rc.1"
        );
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

    // an unanswered check must not look like "nothing newer"
    #[test]
    fn a_check_that_gets_no_answer_is_an_error() {
        assert!(fetch("https://127.0.0.1:1/").is_err());
        assert!(fetch("http://127.0.0.1:1/").is_err());
    }

    #[test]
    fn the_url_is_fixed_https() {
        assert!(RELEASE_URL.starts_with("https://youdahedb.dev/"));
    }

    #[test]
    fn qa_hostile_versions_are_never_shown() {
        let huge = format!("9.9.9-{}", "a".repeat(1 << 20));
        for bad in [
            "../",
            "../../9.9.9",
            "9.9.9/../x",
            "<script>alert(1)</script>",
            "9.9.9-<script>",
            "9.9.9 <b>",
            "9.9.9\n<b>",
            "99999999999999999999999.0.0",
            "\u{0663}.0.0",
            huge.as_str(),
        ] {
            assert!(!is_newer(bad, "0.1.5"), "{bad:?}");
        }
    }

    #[test]
    fn qa_build_metadata_is_validated_or_not_displayed() {
        // strict semver: build metadata is [0-9A-Za-z-] dot-separated
        for bad in [
            "9.9.9+<img src=x onerror=alert(1)>",
            "9.9.9+../../etc",
            "9.9.9+",
        ] {
            let shown = newer(bad, "0.1.5").map(|a| a.version);
            assert!(
                shown.is_none() || shown.as_deref() == Some("9.9.9"),
                "{bad:?} shown as {shown:?}"
            );
        }
    }

    #[test]
    fn qa_equal_or_older_never_shows() {
        for (r, c) in [
            ("0.1.5", "0.1.5"),
            ("v0.1.5", "0.1.5"),
            ("0.1.5", "v0.1.5"),
            ("0.1.4", "0.1.5"),
            ("0.0.99", "0.1.5"),
            ("0.1.5-rc.1", "0.1.5"),
        ] {
            assert!(!is_newer(r, c), "{r} vs {c}");
        }
    }

    #[test]
    fn qa_the_body_is_parsed_strictly() {
        for body in [
            &b"{}"[..],
            b"{\"version\":5}",
            b"<html>",
            b"{\"version\":null}",
        ] {
            assert!(serde_json::from_slice::<Release>(body).is_err());
        }
    }
}
