//! youdaheDB desktop app (#132): a window around the bundled server.
//!
//! On launch it starts `youdahedb-server` with its data in the OS app-data
//! folder and a local admin login, and stops it on quit. The window (ui/)
//! polls `status` and `logs`, can point at another server (a project), and
//! browses and queries its data through the `db_*` and `kv_*` commands, which
//! use the engine's own client over one logged-in connection.

// no console window behind the app on Windows release builds
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod credential;
mod db;
mod intro;
mod projects;
mod sidecar;

use tauri::{Manager, RunEvent, State};

use db::{Cond, Db, DbError, DbResult, Index, One, Rows};
use intro::Intro;
use projects::{ProjectView, Projects};
use sidecar::{Connected, LogLine, Sidecar, Snapshot};

#[tauri::command]
fn status(s: State<'_, Sidecar>) -> Snapshot {
    s.snapshot()
}

#[tauri::command]
fn logs(s: State<'_, Sidecar>, after: u64) -> Vec<LogLine> {
    s.logs_after(after)
}

/// Stops the server if it runs, then starts it. Returns at once; the window
/// sees the progress through `status`.
#[tauri::command]
fn restart_server(s: State<'_, Sidecar>) {
    let s = s.inner().clone();
    std::thread::spawn(move || s.restart());
}

#[tauri::command]
async fn connect_remote(
    s: State<'_, Sidecar>,
    addr: String,
    user: String,
    password: String,
) -> Result<Connected, String> {
    let s = s.inner().clone();
    tauri::async_runtime::spawn_blocking(move || s.connect_remote(&addr, &user, &password))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn use_local(s: State<'_, Sidecar>) {
    s.use_local();
}

/* ── projects: Local plus saved remote servers ── */

#[tauri::command]
fn projects(p: State<'_, Projects>) -> Result<Vec<ProjectView>, String> {
    p.list()
}

/// Connects to a server and, once it answers, saves it as a project.
#[tauri::command]
async fn project_add(
    s: State<'_, Sidecar>,
    p: State<'_, Projects>,
    name: String,
    addr: String,
    user: String,
    password: String,
    remember: bool,
) -> Result<String, String> {
    let (s, p) = (s.inner().clone(), p.inner().clone());
    tauri::async_runtime::spawn_blocking(move || {
        let c = s.connect_remote(&addr, user.trim(), &password)?;
        let pw = (remember && !user.trim().is_empty()).then_some(password.as_str());
        p.save(&name, &c.addr, user.trim(), pw)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Switches to a saved project. `password` is needed when none is saved.
#[tauri::command]
async fn project_open(
    s: State<'_, Sidecar>,
    p: State<'_, Projects>,
    id: String,
    password: Option<String>,
) -> Result<Connected, String> {
    let (s, p) = (s.inner().clone(), p.inner().clone());
    tauri::async_runtime::spawn_blocking(move || {
        let (addr, user, saved) = p.login(&id)?;
        let pw = password.or(saved).unwrap_or_default();
        if !user.is_empty() && pw.is_empty() {
            return Err("NEED_PASSWORD".to_string());
        }
        s.connect_remote(&addr, &user, &pw)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn project_remove(p: State<'_, Projects>, id: String) -> Result<(), String> {
    p.remove(&id)
}

/// Bytes in the local server's data folder (read from disk, not the wire).
#[tauri::command]
async fn data_dir_bytes(s: State<'_, Sidecar>) -> Result<u64, String> {
    let s = s.inner().clone();
    tauri::async_runtime::spawn_blocking(move || s.data_dir_bytes())
        .await
        .map_err(|e| e.to_string())?
}

/* ── first launch: the intro, sign-in screen and walkthrough ── */

#[tauri::command]
fn intro_seen(i: State<'_, Intro>) -> bool {
    i.seen()
}

/// `seen: false` shows the intro again on the next launch.
#[tauri::command]
fn intro_set_seen(i: State<'_, Intro>, seen: bool) -> Result<(), String> {
    i.set_seen(seen).map_err(|e| e.to_string())
}

/// Opens one of the sign-in screen's links, by name, in the system browser.
#[tauri::command]
fn open_link(name: String) -> Result<(), String> {
    let url = intro::link(&name).ok_or_else(|| format!("no link named {name:?}"))?;
    intro::open_in_browser(url).map_err(|e| format!("couldn't open {url}: {e}"))
}

/* ── data: documents, indexes, find and key-value reads ── */

async fn blocking<T: Send + 'static>(
    db: &State<'_, Db>,
    f: impl FnOnce(Db) -> DbResult<T> + Send + 'static,
) -> DbResult<T> {
    let db = db.inner().clone();
    tauri::async_runtime::spawn_blocking(move || f(db))
        .await
        .map_err(|e| DbError {
            code: None,
            message: e.to_string(),
        })?
}

#[tauri::command]
async fn db_collections(db: State<'_, Db>) -> DbResult<Vec<String>> {
    blocking(&db, |d| d.collections()).await
}

#[tauri::command]
async fn db_docs(
    db: State<'_, Db>,
    coll: String,
    after: Option<String>,
    limit: u32,
) -> DbResult<Rows> {
    blocking(&db, move |d| d.docs(&coll, after.as_deref(), limit)).await
}

#[tauri::command]
async fn db_get(db: State<'_, Db>, coll: String, id: String) -> DbResult<One> {
    blocking(&db, move |d| d.get_doc(&coll, &id)).await
}

#[tauri::command]
async fn db_insert(db: State<'_, Db>, coll: String, id: String, json: String) -> DbResult<()> {
    blocking(&db, move |d| d.insert(&coll, &id, &json)).await
}

#[tauri::command]
async fn db_replace(db: State<'_, Db>, coll: String, id: String, json: String) -> DbResult<()> {
    blocking(&db, move |d| d.replace(&coll, &id, &json)).await
}

#[tauri::command]
async fn db_patch(db: State<'_, Db>, coll: String, id: String, patch: String) -> DbResult<String> {
    blocking(&db, move |d| d.patch(&coll, &id, &patch)).await
}

#[tauri::command]
async fn db_delete(db: State<'_, Db>, coll: String, id: String) -> DbResult<bool> {
    blocking(&db, move |d| d.delete_doc(&coll, &id)).await
}

#[tauri::command]
async fn db_indexes(db: State<'_, Db>, coll: String) -> DbResult<Vec<Index>> {
    blocking(&db, move |d| d.indexes(&coll)).await
}

#[tauri::command]
async fn db_create_index(db: State<'_, Db>, coll: String, path: String) -> DbResult<()> {
    blocking(&db, move |d| d.create_index(&coll, &path)).await
}

#[tauri::command]
async fn db_drop_index(db: State<'_, Db>, coll: String, path: String) -> DbResult<()> {
    blocking(&db, move |d| d.drop_index(&coll, &path)).await
}

#[tauri::command]
async fn db_find(
    db: State<'_, Db>,
    coll: String,
    path: String,
    cond: Cond,
    after: Option<String>,
    limit: u32,
) -> DbResult<Rows> {
    blocking(&db, move |d| {
        d.find(&coll, &path, cond, after.as_deref(), limit)
    })
    .await
}

#[tauri::command]
async fn kv_get(db: State<'_, Db>, key: String) -> DbResult<One> {
    blocking(&db, move |d| d.kv_get(&key)).await
}

#[tauri::command]
async fn kv_scan(
    db: State<'_, Db>,
    start: Option<String>,
    end: Option<String>,
    limit: u32,
) -> DbResult<Rows> {
    blocking(&db, move |d| {
        d.kv_scan(start.as_deref(), end.as_deref(), limit)
    })
    .await
}

/// A signal (Ctrl+C under `cargo tauri dev`, `kill`, logout) quits the app
/// the normal way, so `RunEvent::Exit` still stops the server.
#[cfg(unix)]
fn quit_on_signals(app: tauri::AppHandle) -> std::io::Result<()> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGINT, SIGHUP])?;
    std::thread::spawn(move || {
        if signals.forever().next().is_some() {
            app.exit(0);
        }
    });
    Ok(())
}

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            let dir = app.path().app_data_dir()?;
            let projects = Projects::new(&dir);
            app.manage(Intro::new(&dir));
            let sidecar = Sidecar::new(dir);
            sidecar.launch();
            app.manage(Db::new(sidecar.clone()));
            app.manage(projects);
            app.manage(sidecar);
            #[cfg(unix)]
            quit_on_signals(app.handle().clone())?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            status,
            logs,
            restart_server,
            connect_remote,
            use_local,
            projects,
            project_add,
            project_open,
            project_remove,
            data_dir_bytes,
            intro_seen,
            intro_set_seen,
            open_link,
            db_collections,
            db_docs,
            db_get,
            db_insert,
            db_replace,
            db_patch,
            db_delete,
            db_indexes,
            db_create_index,
            db_drop_index,
            db_find,
            kv_get,
            kv_scan
        ])
        .build(tauri::generate_context!())
        .expect("youdaheDB couldn't start its window")
        .run(|app, event| {
            if let RunEvent::Exit = event {
                if let Some(s) = app.try_state::<Sidecar>() {
                    s.stop();
                }
            }
        });
}
