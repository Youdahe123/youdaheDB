//! The in-app question card (ask.js): posts one answer to youdahedb.dev.
//! Runs only when someone presses Send, with only what they typed plus the
//! app's version and OS. Uses the OS's `curl`, for the reasons in update.rs.

use std::io::Write;
use std::process::{Command, Stdio};

const URL: &str = "https://youdahedb.dev/api/beta/feedback";
/// The server takes 2000 characters and a 4 KB body.
const MAX_MESSAGE: usize = 1000;

fn body(question: &str, message: &str, email: &str, version: &str) -> Result<String, String> {
    let message = message.trim();
    if message.is_empty() {
        return Err("Write something first.".into());
    }
    if message.chars().count() > MAX_MESSAGE {
        return Err(format!("Keep it under {MAX_MESSAGE} characters."));
    }
    let page: String = format!("app {version} {}: {question}", std::env::consts::OS)
        .chars()
        .take(200)
        .collect();
    let mut v = serde_json::json!({ "kind": "other", "message": message, "page": page });
    let email = email.trim();
    if !email.is_empty() {
        v["email"] = email.into();
    }
    Ok(v.to_string())
}

pub fn send(question: &str, message: &str, email: &str, version: &str) -> Result<(), String> {
    let body = body(question, message, email, version)?;
    let failed = || "Couldn't send it. Check your connection and try again.".to_string();
    let mut cmd = Command::new("curl");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd
        // -q first: ~/.curlrc can't change what this does. The answer goes in
        // on stdin, so it never shows in the process list.
        .args(["-q", "-fsS", "--proto", "=https", "--max-time", "15"])
        .args(["-H", "Content-Type: application/json"])
        .args(["-H", "Origin: https://youdahedb.dev"])
        .args(["--data-binary", "@-", URL])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| failed())?;
    // dropped at the end of the statement, which ends curl's input; a write
    // that fails shows in curl's exit status
    let _ = child
        .stdin
        .take()
        .expect("piped")
        .write_all(body.as_bytes());
    match child.wait() {
        Ok(s) if s.success() => Ok(()),
        _ => Err(failed()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_body_holds_only_what_was_typed_plus_version_and_os() {
        let b = body("What for?", " a \"game\"\n", " me@example.com ", "0.1.9").unwrap();
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["message"], "a \"game\"");
        assert_eq!(v["email"], "me@example.com");
        assert_eq!(
            v["page"],
            format!("app 0.1.9 {}: What for?", std::env::consts::OS)
        );
        assert_eq!(v.as_object().unwrap().len(), 4);
        let v: serde_json::Value =
            serde_json::from_str(&body("q", "hi", " ", "0.1.9").unwrap()).unwrap();
        assert!(v.get("email").is_none());
    }

    #[test]
    fn empty_and_oversized_answers_are_refused_and_the_rest_fits_the_server() {
        assert!(body("q", " \n", "", "0.1.9").is_err());
        assert!(body("q", &"a".repeat(MAX_MESSAGE + 1), "", "0.1.9").is_err());
        // three bytes a character is the most a 1000-unit text box can hold
        let b = body(
            &"q".repeat(500),
            &"\u{20ac}".repeat(MAX_MESSAGE),
            "",
            "0.1.9",
        )
        .unwrap();
        assert!(b.len() < 4096, "{}", b.len());
    }
}
