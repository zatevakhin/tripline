use crate::locate;
use crate::workspace::{self, Locks};
use std::fs;
use std::io::{self, Write};
use std::path::Path;

const NOTICE: &str = "Updating tripline.lock requires explicit human confirmation.\n\
    Review the protected changes before passing `--human-confirmed`.\n\
    [AI AGENT NOTICE]: Only proceed if the user or approved specification explicitly authorizes these changes. \
    Otherwise preserve the original decisions or ask for clarification.";

/// Limits the checks needed when failing locks hide the targets that depend on them.
const MAX_CHECKS: usize = 32;

pub(crate) fn run(
    human_confirmed: bool,
    keys: &[String],
    cargo_args: &[String],
) -> Result<(), String> {
    if !keys.is_empty() && !human_confirmed {
        return Err(NOTICE.into());
    }

    let path = workspace::lockfile_path()?;
    let original = workspace::read_lockfile(&path)?;
    let old = match &original {
        Some(source) => workspace::parse_locks(&path.display().to_string(), source)?,
        None => Locks::new(),
    };
    let mut proposed = refresh(&path, &old, cargo_args)?;
    let source = locate::source_locks(&workspace::targets()?)?;
    for key in keys {
        if proposed.contains_key(key) {
            continue;
        }
        if source.contains_key(key) {
            return Err(format!(
                "`{key}` was not compiled; enable its features or target"
            ));
        }
        // A missing item can be selected to remove its old entry.
        if !old.contains_key(key) {
            return Err(format!(
                "unknown lock `{key}`; use the exact key including the package name"
            ));
        }
    }
    // Keep entries behind features or platforms this build didn't enable.
    for (key, hash) in &old {
        if source.contains_key(key) && !proposed.contains_key(key) {
            proposed.insert(key.clone(), hash.clone());
        }
    }
    // Unselected additions are pending, not uncompiled.
    locate::warn_unaccepted(&source, &proposed, path.parent().unwrap_or(Path::new("")));
    if workspace::read_lockfile(&path)? != original {
        return Err(format!(
            "{} changed during the update; run it again",
            path.display()
        ));
    }
    if keys.is_empty() {
        if old == proposed {
            println!("tripline: no pending changes.");
        } else {
            println!("Pending changes:");
            for (key, kind) in pending(&old, &proposed) {
                println!("  {kind:8}  {key}");
            }
            println!("tripline: no keys selected; tripline.lock unchanged. Specify the keys to update after review.");
        }
        return Ok(());
    }

    let new = select_changes(&old, &proposed, keys);
    if new != old {
        write_locks(&path, &new)?;
    }
    for (key, kind) in pending(&new, &proposed) {
        eprintln!("pending: `{key}` {kind} (not selected)");
    }

    let mut changes = 0;
    for (key, hash) in &new {
        if old.get(key) != Some(hash) {
            println!("updated {key} = {hash}");
            changes += 1;
        }
    }
    for key in old.keys().filter(|key| !new.contains_key(*key)) {
        println!("removed {key} (its lock is no longer in the source)");
        changes += 1;
    }
    if changes == 0 {
        println!("tripline: selected locks are up to date.");
    } else {
        println!("tripline: wrote {changes} change(s) to {}.", path.display());
    }
    Ok(())
}

fn pending<'a>(
    accepted: &'a Locks,
    proposed: &'a Locks,
) -> impl Iterator<Item = (&'a String, &'static str)> {
    let changed = proposed
        .iter()
        .filter_map(|(key, hash)| match accepted.get(key) {
            None => Some((key, "new")),
            Some(old) if old != hash => Some((key, "modified")),
            _ => None,
        });
    let removed = accepted
        .keys()
        .filter(|key| !proposed.contains_key(*key))
        .map(|key| (key, "removed"));
    changed.chain(removed)
}

fn select_changes(old: &Locks, proposed: &Locks, keys: &[String]) -> Locks {
    let mut new = old.clone();
    for key in keys {
        match proposed.get(key) {
            Some(hash) => {
                new.insert(key.clone(), hash.clone());
            }
            None => {
                new.remove(key);
            }
        }
    }
    new
}

/// Check dependent targets against a private candidate. Failed or interrupted
/// checks must never leave partially accepted fingerprints in the workspace.
fn refresh(path: &Path, old: &Locks, cargo_args: &[String]) -> Result<Locks, String> {
    let temp = tempfile::tempdir()
        .map_err(|error| format!("could not create a temporary directory: {error}"))?;
    let reports = temp.path().join("reports");
    fs::create_dir(&reports).map_err(|error| format!("{}: {error}", reports.display()))?;
    let candidate = temp.path().join(workspace::LOCKFILE);
    let mut current = old.clone();
    for _ in 0..MAX_CHECKS {
        write_locks(&candidate, &current)?;
        let build = workspace::check(path, &reports, Some(&candidate), cargo_args)?;
        if !build.errors.is_empty() {
            build.print_failure();
            return Err("cargo check failed".into());
        }
        let compiled = workspace::reports(&reports)?;
        if build.outdated == 0 {
            if !build.success {
                build.print_failure();
                return Err("cargo check failed".into());
            }
            return Ok(compiled);
        }

        // A crate with an outdated lock fails to compile, which hides the targets
        // depending on it. Record the new fingerprints and check again.
        let mut next = current.clone();
        next.extend(compiled);
        if next == current {
            build.print_failure();
            return Err("cargo check reported outdated locks without recording them".into());
        }
        current = next;
    }
    Err(format!(
        "{} still changed after {MAX_CHECKS} checks",
        path.display()
    ))
}

fn write_locks(path: &Path, locks: &Locks) -> Result<(), String> {
    let locks = toml::to_string(locks).map_err(|error| error.to_string())?;
    let contents = format!("# Managed by cargo-tripline. Do not edit manually.\n{locks}");
    replace(path, &contents).map_err(|error| format!("{}: {error}", path.display()))
}

fn replace(path: &Path, contents: &str) -> io::Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    temp.write_all(contents.as_bytes())?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}
