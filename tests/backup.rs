// #48: `youdahedb-server --backup`, `--check-backup` and `--restore`.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::path::PathBuf;
use std::process::{Command, Output};

use youdaheDB::Engine;

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let p = std::env::temp_dir().join(format!("ydb-backup-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
    fn at(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn server(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_youdahedb-server"))
        .args(args)
        .output()
        .unwrap()
}

fn fails(args: &[&str], says: &str) {
    let out = server(args);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{args:?} succeeded");
    assert!(err.contains(says), "{args:?}: {err}");
}

#[test]
fn back_up_check_and_restore_from_the_command_line() {
    let t = Dir::new("cli");
    let (db, backup, copy) = (t.at("db"), t.at("some/backup"), t.at("copy"));
    let engine = Engine::open(&db).unwrap();
    for i in 0..500 {
        engine.put(&format!("k{i:03}"), &i.to_string()).unwrap();
    }
    // open elsewhere: refused, and says why
    fails(&["--dir", &db, "--backup", &backup], "already open");
    drop(engine);

    let out = server(&["--dir", &db, "--backup", &backup]);
    assert!(out.status.success(), "{out:?}");
    assert!(server(&["--check-backup", &backup]).status.success());
    fails(&["--dir", &db, "--backup", &backup], "not empty");
    fails(&["--dir", &db, "--restore", &backup], "not empty");

    let out = server(&["--dir", &copy, "--restore", &backup]);
    assert!(out.status.success(), "{out:?}");
    let engine = Engine::open(&copy).unwrap();
    for i in 0..500 {
        let got = engine.get(&format!("k{i:03}")).unwrap();
        assert_eq!(got, Some(i.to_string()));
    }
}

#[test]
fn a_mistyped_directory_is_an_error_not_an_empty_backup() {
    let t = Dir::new("typo");
    let (missing, backup) = (t.at("missing"), t.at("backup"));
    fails(&["--dir", &missing, "--backup", &backup], "no database");
    assert!(!t.0.join("missing").exists() && !t.0.join("backup").exists());
    fails(&["--check-backup", &missing], "not a finished backup");
    fails(
        &["--dir", &backup, "--restore", &missing],
        "not a finished backup",
    );
    assert!(!t.0.join("backup").exists());
    fails(
        &["--backup", &backup, "--restore", &backup],
        "one at a time",
    );
    fails(&["--backup"], "needs a value");
    fails(&["--restore", &backup], "--restore needs --dir");
}
