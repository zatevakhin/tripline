//! Runs Cargo for `update` and `verify` and collects the locks it compiles.

use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::{env, fs, io, process::Command};

pub(crate) const LOCKFILE: &str = "tripline.lock";

/// Lock keys and fingerprints, sorted like the lockfile.
pub(crate) type Locks = BTreeMap<String, String>;

fn cargo() -> OsString {
    env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

/// Returns the `tripline.lock` path at the root of the current Cargo workspace.
pub(crate) fn lockfile_path() -> Result<PathBuf, String> {
    let output = Command::new(cargo())
        .args(["locate-project", "--workspace", "--message-format=plain"])
        .output()
        .map_err(|error| format!("could not locate Cargo workspace: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "could not locate Cargo workspace: {}",
            String::from_utf8_lossy(&output.stderr).trim_end()
        ));
    }
    let manifest = std::str::from_utf8(&output.stdout).map_err(|error| error.to_string())?;
    Ok(PathBuf::from(manifest.trim_end_matches(['\r', '\n'])).with_file_name(LOCKFILE))
}

/// A target's root file, such as `src/lib.rs`, in a workspace member.
pub(crate) struct Target {
    pub(crate) package: String,
    pub(crate) root: PathBuf,
}

/// Returns every target of every workspace member, whatever its features or platform.
pub(crate) fn targets() -> Result<Vec<Target>, String> {
    let output = Command::new(cargo())
        .args(["metadata", "--no-deps", "--format-version=1"])
        .output()
        .map_err(|error| format!("could not run cargo metadata: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr).trim_end()
        ));
    }
    let metadata: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("cargo metadata: {error}"))?;
    let mut targets = Vec::new();
    for package in metadata["packages"].as_array().into_iter().flatten() {
        let name = package["name"].as_str().unwrap_or_default();
        for target in package["targets"].as_array().into_iter().flatten() {
            if let Some(root) = target["src_path"].as_str() {
                targets.push(Target {
                    package: name.to_owned(),
                    root: root.into(),
                });
            }
        }
    }
    Ok(targets)
}

pub(crate) fn read_lockfile(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(source) => Ok(Some(source)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

pub(crate) fn parse_locks(origin: &str, source: &str) -> Result<Locks, String> {
    toml::from_str(source).map_err(|error| format!("{origin}: {error}"))
}

pub(crate) struct Build {
    pub(crate) success: bool,
    /// Errors from locks that only need a new fingerprint (when disclosed).
    pub(crate) outdated: usize,
    /// Other compiler errors, rendered.
    pub(crate) errors: Vec<String>,
    pub(crate) stderr: String,
}

impl Build {
    pub(crate) fn print_failure(&self) {
        for error in &self.errors {
            eprintln!("{}", error.trim_end());
        }
        if !self.stderr.trim().is_empty() {
            eprintln!("{}", self.stderr.trim_end());
        }
    }
}

/// Checks every target in the workspace. Each lock that compiles against
/// `lockfile` is recorded in `reports`; see [`reports`].
pub(crate) fn check(
    lockfile: &Path,
    reports: &Path,
    candidate: Option<&Path>,
    cargo_args: &[String],
) -> Result<Build, String> {
    let mut command = Command::new(cargo());
    command
        .env("TRIPLINE_LOCKFILE", lockfile)
        .env("TRIPLINE_REPORT_DIR", reports)
        .args([
            "check",
            "--workspace",
            "--all-targets",
            "--keep-going",
            "--color=never",
            "--message-format=json",
        ])
        .args(cargo_args);
    if let Some(path) = candidate {
        command.env("TRIPLINE_CANDIDATE", path);
    } else {
        command.env_remove("TRIPLINE_CANDIDATE");
    }
    let output = command
        .output()
        .map_err(|error| format!("could not run cargo check: {error}"))?;

    let mut build = Build {
        success: output.status.success(),
        outdated: 0,
        errors: Vec::new(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let diagnostic = &value["message"];
        if value["reason"] != "compiler-message" || diagnostic["level"] != "error" {
            continue;
        }
        let message = diagnostic["message"].as_str().unwrap_or_default();
        if message.starts_with("aborting due to") {
            continue;
        }
        if candidate.is_some() && is_outdated_lock(message) {
            build.outdated += 1;
        } else {
            build.errors.push(
                diagnostic["rendered"]
                    .as_str()
                    .unwrap_or(message)
                    .to_owned(),
            );
        }
    }
    Ok(build)
}

fn is_outdated_lock(message: &str) -> bool {
    let fields = message
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("TRIPLINE_UPDATE|"))
        .and_then(|rest| rest.split_once('|'));
    fields.is_some_and(|(key, hash)| {
        key.split_once("::")
            .is_some_and(|(package, name)| !package.is_empty() && !name.is_empty())
            && is_fingerprint(hash)
    })
}

fn is_fingerprint(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Reads the locks recorded by [`check`]. The macros write one file per key
/// and fingerprint, named `<key hash>-<fingerprint>` and containing the key.
pub(crate) fn reports(dir: &Path) -> Result<Locks, String> {
    let mut locks = Locks::new();
    let entries = fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|error| format!("{}: {error}", dir.display()))?
            .path();
        let hash = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.split_once('-'))
            .map(|(_, hash)| hash)
            .filter(|hash| is_fingerprint(hash))
            .ok_or_else(|| format!("unexpected file {}", path.display()))?;
        let key =
            fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        if locks.insert(key.clone(), hash.to_owned()).is_some() {
            return Err(format!(
                "ambiguous lock key `{key}`: different fingerprints were compiled. Give one item a distinct `id`, e.g. `id = \"module::item\"`."
            ));
        }
    }
    Ok(locks)
}
