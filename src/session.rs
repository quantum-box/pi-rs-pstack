//! Native hooks run in fresh processes. Keep only routing metadata here.
//! Prompts, results and authentication material never go in this file.
use crate::child::Model;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufRead};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub fn profile() -> PathBuf {
    std::env::var_os("PI_RS_HOME")
        .or_else(|| std::env::var_os("PI_CODING_AGENT_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::home_dir().unwrap_or_default().join(".pi-rs"))
}

fn private_root() -> io::Result<PathBuf> {
    // Use a short path to fit sockaddr_un even with a long macOS TMPDIR.
    let uid = unsafe { libc::geteuid() };
    let dir = PathBuf::from(format!("/tmp/pi-rs-pstack-{uid}"));
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let m = fs::symlink_metadata(&dir)?;
    if !m.is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "pstack requires a private runtime directory",
        ));
    }
    Ok(dir)
}

pub fn owner() -> i32 {
    unsafe { libc::getppid() }
}

pub fn alive(pid: i32) -> bool {
    pid > 1
        && (unsafe { libc::kill(pid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

fn host_path(pid: i32) -> io::Result<PathBuf> {
    Ok(private_root()?.join(format!("{pid}.json")))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Session {
    pub generation: Uuid,
    pub id: Option<Uuid>,
    pub cwd: PathBuf,
    pub model: String,
    pub selected: Option<(String, String)>,
    pub thinking: Option<String>,
    pub tools: Vec<String>,
}

impl Session {
    pub fn fresh() -> io::Result<Self> {
        // SIGKILL before the first Task leaves no worker to clean up. Only
        // reap our private session records for owners that no longer exist.
        if let Ok(entries) = fs::read_dir(private_root()?) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if let Some(pid) = name
                    .to_str()
                    .and_then(|s| s.strip_suffix(".json"))
                    .and_then(|s| s.parse::<i32>().ok())
                    && pid > 1
                    && !alive(pid)
                    && let Ok(old) = Self::load(pid)
                {
                    Self::remove(pid, old.generation);
                    if let Ok(path) = old.socket() {
                        let _ = fs::remove_file(path);
                    }
                }
            }
        }
        Ok(Self {
            generation: Uuid::new_v4(),
            id: None,
            cwd: std::env::current_dir()?,
            model: String::new(),
            selected: None,
            thinking: None,
            tools: Vec::new(),
        })
    }

    pub fn load(pid: i32) -> io::Result<Self> {
        Ok(serde_json::from_slice(&fs::read(host_path(pid)?)?)?)
    }

    pub fn current() -> io::Result<Self> {
        Self::load(owner())
    }

    pub fn update(change: impl FnOnce(&mut Self)) -> io::Result<()> {
        let mut state = match Self::current() {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::fresh()?,
            Err(e) => return Err(e),
        };
        change(&mut state);
        state.save()
    }

    pub fn save(&self) -> io::Result<()> {
        let file = tempfile::NamedTempFile::new_in(private_root()?)?;
        serde_json::to_writer(file.as_file(), self)?;
        file.persist(host_path(owner())?)?;
        Ok(())
    }

    pub fn remove(pid: i32, generation: Uuid) {
        if Self::load(pid).is_ok_and(|s| s.generation == generation)
            && let Ok(file) = host_path(pid)
        {
            let _ = fs::remove_file(file);
        }
    }

    pub fn socket(&self) -> io::Result<PathBuf> {
        Ok(private_root()?.join(self.generation.simple().to_string()))
    }

    pub fn parent_model(&self, catalog: &BTreeSet<(String, String)>) -> Model {
        let id = &self.model;
        let selected = self
            .selected
            .as_ref()
            .filter(|(_, m)| m == id)
            .map(|(p, _)| p.clone());
        let provider = selected
            .or_else(|| {
                std::env::var_os("PI_SESSION_FILE")
                    .and_then(|file| recorded_provider(Path::new(&file), id))
            })
            .or_else(|| {
                let mut matching = catalog.iter().filter(|(_, m)| m == id);
                let first = matching.next()?;
                matching.next().is_none().then(|| first.0.clone())
            })
            .or_else(|| {
                let settings = read_config("settings.json");
                let provider = settings["defaultProvider"].as_str()?;
                (settings["defaultModel"] == *id
                    || catalog.contains(&(provider.to_owned(), id.clone())))
                .then(|| provider.to_owned())
            })
            .unwrap_or_default();
        Model {
            provider,
            id: id.clone(),
            thinking: self.thinking.clone(),
        }
    }
}

fn read_config(file: &str) -> Value {
    fs::read(profile().join(file))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn catalog() -> BTreeSet<(String, String)> {
    let config = read_config("models.json");
    let mut result = BTreeSet::new();
    if let Some(providers) = config["providers"].as_object() {
        for (p, info) in providers {
            if let Some(models) = info["models"].as_array() {
                for id in models.iter().filter_map(|m| m["id"].as_str()) {
                    result.insert((p.clone(), id.to_owned()));
                }
            }
            if let Some(overrides) = info["modelOverrides"].as_object() {
                result.extend(overrides.keys().map(|id| (p.clone(), id.to_owned())));
            }
        }
    }
    result
}

// A fresh invocation may not have emitted model_select. Read only explicit
// selections in Pi's active journal and match the running model ID.
fn recorded_provider(path: &Path, id: &str) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut found = None;
    for line in io::BufReader::new(file).lines().map_while(Result::ok) {
        if !line.contains("model_selected") {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let e = &record["event"];
        if matches!(
            e["type"].as_str(),
            Some("model_selected" | "branch_model_selected")
        ) && e["model"] == id
        {
            found = e["provider"].as_str().map(str::to_owned);
        }
    }
    found
}

#[cfg(target_os = "macos")]
fn executable(pid: i32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: path is writable for exactly the length passed to libproc.
    let n = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    if n <= 0 {
        return None;
    }
    path.truncate(n as usize);
    Some(std::ffi::OsString::from_vec(path).into())
}

#[cfg(not(target_os = "macos"))]
fn executable(pid: i32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe")).ok()
}

pub fn program(pid: i32) -> io::Result<PathBuf> {
    let path = std::env::var_os("PSTACK_PI_BIN")
        .map(PathBuf::from)
        .or_else(|| executable(pid))
        .ok_or_else(|| {
            io::Error::other("Could not locate Pi. Set PSTACK_PI_BIN to its absolute path.")
        })?;
    if !path.is_absolute() || !path.is_file() {
        return Err(io::Error::other(
            "PSTACK_PI_BIN must point to the Pi executable",
        ));
    }
    Ok(path)
}
