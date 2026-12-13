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

pub(crate) fn run(human_confirmed: bool, cargo_args: &[String]) -> Result<(), String> {
    if !human_confirmed {
        return Err(NOTICE.into());
    }

    let path = workspace::lockfile_path()?;
    let original = workspace::read_lockfile(&path)?;
    let old = match &original {
        Some(source) => workspace::parse_locks(&path.display().to_string(), source)?,
        None => Locks::new(),
    };
    let reports = tempfile::tempdir()
        .map_err(|error| format!("could not create a temporary directory: {error}"))?;
    let mut lockfile = Lockfile {
        path: &path,
        expected: original.clone(),
    };
    let result =
        refresh(&mut lockfile, &old, reports.path(), cargo_args).and_then(|(current, compiled)| {
            // Keep the entries of locks that weren't compiled but are still in
            // the source, such as locks behind other features or platforms.
            let source = locate::source_locks(&workspace::targets()?)?;
            let mut new = compiled;
            for (key, hash) in &current {
                if source.contains_key(key) && !new.contains_key(key) {
                    new.insert(key.clone(), hash.clone());
                }
            }
            if new != current {
                lockfile.write(&new)?;
            }
            Ok((new, source))
        });
    let (new, source) = match result {
        Ok(result) => result,
        Err(error) => {
            lockfile.restore(original.as_deref());
            return Err(error);
        }
    };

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
        println!("tripline: all locks are up to date.");
    } else {
        println!("tripline: wrote {changes} change(s) to {}.", path.display());
    }
    locate::warn_unaccepted(&source, &new, path.parent().unwrap_or(Path::new("")));
    Ok(())
}

/// Checks until every compiled lock is up to date. Returns the locks now in
/// the lockfile and the locks Cargo compiled.
fn refresh(
    lockfile: &mut Lockfile<'_>,
    old: &Locks,
    reports: &Path,
    cargo_args: &[String],
) -> Result<(Locks, Locks), String> {
    let mut current = old.clone();
    for _ in 0..MAX_CHECKS {
        let build = workspace::check(lockfile.path, reports, true, cargo_args)?;
        if !build.errors.is_empty() {
            build.print_failure();
            return Err("cargo check failed".into());
        }
        let compiled = workspace::reports(reports)?;
        if build.outdated == 0 {
            if !build.success {
                build.print_failure();
                return Err("cargo check failed".into());
            }
            return Ok((current, compiled));
        }

        // A crate with an outdated lock fails to compile, which hides the targets
        // depending on it. Record the new fingerprints and check again.
        let mut next = current.clone();
        next.extend(compiled);
        if next == current {
            build.print_failure();
            return Err("cargo check reported outdated locks without recording them".into());
        }
        lockfile.write(&next)?;
        current = next;
    }
    Err(format!(
        "{} still changed after {MAX_CHECKS} checks",
        lockfile.path.display()
    ))
}

/// Tracks what this run wrote, so that it never overwrites someone else's edit.
struct Lockfile<'a> {
    path: &'a Path,
    /// The contents this run expects on disk.
    expected: Option<String>,
}

impl Lockfile<'_> {
    fn write(&mut self, locks: &Locks) -> Result<(), String> {
        if workspace::read_lockfile(self.path)? != self.expected {
            return Err(format!(
                "{} changed during the update; run it again",
                self.path.display()
            ));
        }
        let locks = toml::to_string(locks).map_err(|error| error.to_string())?;
        let contents = format!("# Managed by cargo-tripline. Do not edit manually.\n{locks}");
        replace(self.path, Some(&contents))
            .map_err(|error| format!("{}: {error}", self.path.display()))?;
        self.expected = Some(contents);
        Ok(())
    }

    /// Undoes this run's writes after a failure.
    fn restore(&self, original: Option<&str>) {
        if self.expected.as_deref() == original {
            return;
        }
        match workspace::read_lockfile(self.path) {
            Ok(current) if current == self.expected => {
                if let Err(error) = replace(self.path, original) {
                    eprintln!(
                        "tripline: could not restore {}: {error}",
                        self.path.display()
                    );
                }
            }
            _ => eprintln!(
                "tripline: {} changed during the update, so it was not restored",
                self.path.display()
            ),
        }
    }
}

fn replace(path: &Path, contents: Option<&str>) -> io::Result<()> {
    let Some(contents) = contents else {
        return fs::remove_file(path);
    };
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    temp.write_all(contents.as_bytes())?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}
