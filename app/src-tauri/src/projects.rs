//! Saved projects. A project is one server: "Local" (the bundled one,
//! always there, not stored) plus remote servers the user saved, kept in
//! `projects.json` in the app-data folder with mode 0600. A password is
//! saved only when the user asks for it.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::credential;

#[derive(Clone, Serialize, Deserialize)]
struct Project {
    id: String,
    name: String,
    addr: String,
    #[serde(default)]
    user: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    password: Option<String>,
}

/// What the window sees of a project: never the password.
#[derive(Serialize)]
pub struct ProjectView {
    pub id: String,
    pub name: String,
    pub addr: String,
    pub user: String,
    pub saved_password: bool,
}

#[derive(Clone)]
pub struct Projects {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl Projects {
    pub fn new(app_dir: &Path) -> Projects {
        Projects {
            path: app_dir.join("projects.json"),
            lock: Arc::new(Mutex::new(())),
        }
    }

    fn load(&self) -> io::Result<Vec<Project>> {
        match fs::read_to_string(&self.path) {
            Ok(t) => serde_json::from_str(&t).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Writes a private temp file and renames it over the list.
    fn store(&self, list: &[Project]) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("tmp");
        let _ = fs::remove_file(&tmp);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(serde_json::to_string_pretty(list)?.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &self.path)?;
        credential::make_private(&self.path)
    }

    pub fn list(&self) -> Result<Vec<ProjectView>, String> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let list = self.load().map_err(|e| self.err(e))?;
        Ok(list
            .into_iter()
            .map(|p| ProjectView {
                saved_password: p.password.is_some(),
                id: p.id,
                name: p.name,
                addr: p.addr,
                user: p.user,
            })
            .collect())
    }

    /// Adds a project, or updates the one with the same address and user.
    pub fn save(
        &self,
        name: &str,
        addr: &str,
        user: &str,
        password: Option<&str>,
    ) -> Result<String, String> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut list = self.load().map_err(|e| self.err(e))?;
        let name = if name.trim().is_empty() {
            addr.to_string()
        } else {
            name.trim().to_string()
        };
        let id = match list.iter_mut().find(|p| p.addr == addr && p.user == user) {
            Some(p) => {
                p.name = name;
                p.password = password.map(str::to_string);
                p.id.clone()
            }
            None => {
                let id = format!(
                    "p{:x}",
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_micros())
                        .unwrap_or(0)
                );
                list.push(Project {
                    id: id.clone(),
                    name,
                    addr: addr.to_string(),
                    user: user.to_string(),
                    password: password.map(str::to_string),
                });
                id
            }
        };
        self.store(&list).map_err(|e| self.err(e))?;
        Ok(id)
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut list = self.load().map_err(|e| self.err(e))?;
        list.retain(|p| p.id != id);
        self.store(&list).map_err(|e| self.err(e))
    }

    /// The address, user and saved password (if any) of a project.
    pub fn login(&self, id: &str) -> Result<(String, String, Option<String>), String> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let list = self.load().map_err(|e| self.err(e))?;
        list.into_iter()
            .find(|p| p.id == id)
            .map(|p| (p.addr, p.user, p.password))
            .ok_or_else(|| "that project is no longer saved".to_string())
    }

    fn err(&self, e: io::Error) -> String {
        format!("{}: {e}", self.path.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_list_login_remove() {
        let dir = std::env::temp_dir().join(format!("ydb-projects-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let p = Projects::new(&dir);
        assert!(p.list().unwrap().is_empty());

        let a = p.save("", "10.0.0.1:7878", "ann", None).unwrap();
        let b = p.save("staging", "10.0.0.2:7878", "", None).unwrap();
        // the same address and user updates the project, keeping its id
        let a2 = p.save("prod", "10.0.0.1:7878", "ann", Some("pw")).unwrap();
        assert_eq!(a, a2);

        let list = p.list().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "prod");
        assert!(list[0].saved_password);
        assert!(!list[1].saved_password);
        assert_eq!(
            p.login(&a).unwrap(),
            ("10.0.0.1:7878".into(), "ann".into(), Some("pw".into()))
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join("projects.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        p.remove(&b).unwrap();
        assert_eq!(p.list().unwrap().len(), 1);
        assert!(p.login(&b).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
