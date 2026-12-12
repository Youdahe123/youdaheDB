//! youdaheDB desktop app (#132): a window around the bundled server.
//!
//! On launch it starts `youdahedb-server` with its data in the OS app-data
//! folder and a local admin login, and stops it on quit. The window (ui/)
//! polls `status` and `logs` and can point at another server by address.

// no console window behind the app on Windows release builds
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod credential;
mod sidecar;

use tauri::{Manager, RunEvent, State};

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
            let sidecar = Sidecar::new(dir);
            sidecar.launch();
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
            use_local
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
