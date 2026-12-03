use crate::git::BaseRevision;
use crate::locate::{self, Locator, Missing};
use crate::workspace::{self, Locks, LOCKFILE};

pub(crate) fn run(revision: &str, cargo_args: &[String]) -> Result<(), String> {
    let path = workspace::lockfile_path()?;
    let base = BaseRevision::open(&path, revision)?;
    let relative = base.dir.join(LOCKFILE);
    let name = relative.display().to_string();
    let before = match base.read(&relative)? {
        Some(source) => {
            let origin = format!("{revision}:{name}");
            let source =
                std::str::from_utf8(&source).map_err(|error| format!("{origin}: {error}"))?;
            Some(workspace::parse_locks(&origin, source)?)
        }
        None => None,
    };
    let after = workspace::read_lockfile(&path)?
        .map(|source| workspace::parse_locks(&name, &source))
        .transpose()?;
    let mut locator = Locator::new(&base);
    let mut clean = compare(
        &name,
        revision,
        before.as_ref(),
        after.as_ref(),
        &mut locator,
    );

    let reports = tempfile::tempdir()
        .map_err(|error| format!("could not create a temporary directory: {error}"))?;
    let build = workspace::check(&path, reports.path(), false, cargo_args)?;
    if build.success && build.errors.is_empty() {
        // A lock exists if it compiled, or if it is in the source but behind
        // features or platforms this build didn't enable.
        let compiled = workspace::reports(reports.path())?;
        let source = locate::source_locks(&workspace::targets()?)?;
        for key in after
            .iter()
            .flat_map(|locks| locks.keys())
            .filter(|key| !compiled.contains_key(*key) && !source.contains_key(*key))
        {
            let lines = locator.describe(key, Missing::NotInSource);
            if lines.is_empty() {
                eprintln!("{name}: `{key}` is no longer in the source; was its attribute, item, file, module or target removed?");
            } else {
                eprintln!("{name}: `{key}` is no longer in the source");
                for line in lines {
                    eprintln!("  {line}");
                }
            }
            clean = false;
        }
        locate::warn_unaccepted(&source, &after.unwrap_or_default(), &base.workdir);
    } else {
        build.print_failure();
        eprintln!("tripline: cargo check failed");
        clean = false;
    }

    if !clean {
        return Err("[AI AGENT NOTICE]: Tripline locks changed. Human review is required.".into());
    }
    println!("tripline: verified cleanly against {revision}.");
    Ok(())
}

/// Reports differences between the committed and current lockfile.
fn compare(
    name: &str,
    revision: &str,
    before: Option<&Locks>,
    after: Option<&Locks>,
    locator: &mut Locator<'_>,
) -> bool {
    let change = match (before, after) {
        (None, None) => return true,
        (Some(before), Some(after)) if before == after => return true,
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        (Some(_), Some(_)) => "changed",
    };
    eprintln!("{name}: lockfile {change} since {revision}");
    let empty = Locks::new();
    let (before, after) = (before.unwrap_or(&empty), after.unwrap_or(&empty));
    for (key, hash) in after {
        match before.get(key) {
            None => eprintln!("  + {key}"),
            Some(previous) if previous != hash => eprintln!("  ~ {key}"),
            Some(_) => {}
        }
    }
    for key in before.keys().filter(|key| !after.contains_key(*key)) {
        eprintln!("  - {key}");
        for line in locator.describe(key, Missing::RemovedEntry) {
            eprintln!("      {line}");
        }
    }
    false
}
