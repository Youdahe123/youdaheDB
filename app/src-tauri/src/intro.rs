//! Also the window's links (welcome screen, update banner, feedback): the
//! window asks for one by name and this opens its fixed address in the
//! system browser. The webview can't open any other address this way.

use std::io;
use std::process::{Command, Stdio};

/// The links on the welcome screen, by the name the window uses.
pub const LINKS: &[(&str, &str)] = &[
    ("docs", "https://youdahedb.dev/docs.html"),
    ("github", "https://github.com/Youdahe123/youdaheDB"),
    (
        "protocol",
        "https://github.com/Youdahe123/youdaheDB/blob/main/docs/protocol.md",
    ),
    (
        "writeup",
        "https://news.algorythm.org/p/building-a-distributed-database-from",
    ),
    // the update banner and Send feedback
    ("download", "https://youdahedb.dev/download.html"),
    ("feedback", "https://youdahedb.dev/feedback.html"),
    // the one-time request, so its answers can be told apart
    (
        "feedback-prompt",
        "https://youdahedb.dev/feedback.html?from=app-prompt",
    ),
];

pub fn link(name: &str) -> Option<&'static str> {
    LINKS.iter().find(|(n, _)| *n == name).map(|(_, url)| *url)
}

/// Opens `url` in the default browser with the OS's own opener. Only ever
/// called with an address from `LINKS`.
pub fn open_in_browser(url: &str) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    let mut cmd = Command::new("open");
    #[cfg(target_os = "windows")]
    let mut cmd = {
        // `start` is a cmd builtin; the empty string is the window title
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.args(["/C", "start", ""]);
        // CREATE_NO_WINDOW: no console flashes up
        c.creation_flags(0x0800_0000);
        c
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = Command::new("xdg-open");
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_fixed_https_addresses() {
        assert_eq!(
            link("github"),
            Some("https://github.com/Youdahe123/youdaheDB")
        );
        assert_eq!(link("https://example.com"), None);
        assert_eq!(link(""), None);
        for (_, url) in LINKS {
            assert!(url.starts_with("https://"));
            // nothing a shell or `start` would read as more than one argument
            assert!(!url.contains(|c: char| c.is_whitespace() || "&|^\"<>".contains(c)));
        }
    }
}
