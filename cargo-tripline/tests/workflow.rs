use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;
use tempfile::tempdir;

fn run(command: &mut Command) -> Output {
    command
        .output()
        .unwrap_or_else(|error| panic!("{command:?}: {error}"))
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[track_caller]
fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        stdout(output),
        stderr(output)
    );
}

/// Asserts that the command failed and returns its stderr.
#[track_caller]
fn assert_failure(output: &Output) -> String {
    assert!(
        !output.status.success(),
        "{}\n{}",
        stdout(output),
        stderr(output)
    );
    stderr(output)
}

/// Asserts that `output` contains `lines` in order, one after another.
#[track_caller]
fn assert_lines(output: &str, lines: &[&str]) {
    let expected = lines.join("\n");
    assert!(
        output.contains(&expected),
        "expected:\n{expected}\n\nin:\n{output}"
    );
}

fn cargo() -> OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

/// Fixtures share a target directory, separate from the one running these tests.
fn fixture_command(program: impl AsRef<OsStr>, dir: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(dir)
        .env("CARGO_NET_OFFLINE", "true")
        .env(
            "CARGO_TARGET_DIR",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("fixtures"),
        )
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env_remove("TRIPLINE_CANDIDATE")
        .env_remove("TRIPLINE_LOCKFILE")
        .env_remove("TRIPLINE_REPORT_DIR");
    command
}

fn cli(dir: &Path, args: &[&str]) -> Output {
    run(fixture_command(env!("CARGO_BIN_EXE_cargo-tripline"), dir)
        .arg("tripline")
        .args(args))
}

fn cargo_in(dir: &Path, subcommand: &str) -> Output {
    run(fixture_command(cargo(), dir).args([subcommand, "--quiet"]))
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// Returns the `tripline` dependency path as a TOML string.
fn tripline_path() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tripline");
    serde_json::to_string(path.to_str().unwrap()).unwrap()
}

fn package(dir: &Path, name: &str, manifest: &str) {
    write(
        &dir.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{manifest}"
        ),
    );
}

fn locks(lockfile: &Path) -> BTreeMap<String, String> {
    toml::from_str(&fs::read_to_string(lockfile).unwrap()).unwrap()
}

fn write_tree(repo: &gix::Repository, mut entries: Vec<gix::objs::tree::Entry>) -> gix::ObjectId {
    entries.sort();
    repo.write_object(&gix::objs::Tree { entries })
        .unwrap()
        .detach()
}

/// Writes a tree with `files` at its root.
fn tree_of_files(repo: &gix::Repository, files: &[(&str, &str)]) -> gix::ObjectId {
    let entries = files
        .iter()
        .map(|(name, contents)| gix::objs::tree::Entry {
            mode: gix::objs::tree::EntryKind::Blob.into(),
            filename: (*name).into(),
            oid: repo.write_blob(contents).unwrap().detach(),
        })
        .collect();
    write_tree(repo, entries)
}

/// Writes a tree of everything in `dir`, like `git add --all`.
fn tree_of_dir(repo: &gix::Repository, dir: &Path) -> gix::ObjectId {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if name == ".git" {
            continue;
        }
        let (kind, oid) = if path.is_dir() {
            (gix::objs::tree::EntryKind::Tree, tree_of_dir(repo, &path))
        } else {
            let blob = repo.write_blob(fs::read(&path).unwrap()).unwrap();
            (gix::objs::tree::EntryKind::Blob, blob.detach())
        };
        entries.push(gix::objs::tree::Entry {
            mode: kind.into(),
            filename: name.into(),
            oid,
        });
    }
    write_tree(repo, entries)
}

/// Commits `tree` after the current `HEAD`, if any.
fn commit(repo: &gix::Repository, tree: gix::ObjectId, message: &str) {
    let parents: Vec<_> = repo
        .head_id()
        .ok()
        .map(|id| id.detach())
        .into_iter()
        .collect();
    let signature = gix::actor::SignatureRef {
        name: "Tripline Tests".into(),
        email: "test@example.invalid".into(),
        time: "1700000000 +0000",
    };
    repo.commit_as(signature, signature, "HEAD", message, tree, parents)
        .unwrap();
}

#[test]
fn cargo_plugin_invocation_works() {
    let binary = Path::new(env!("CARGO_BIN_EXE_cargo-tripline"));
    let mut paths = vec![binary.parent().unwrap().to_path_buf()];
    if let Some(path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path));
    }
    let output = run(Command::new(cargo())
        .env("PATH", std::env::join_paths(paths).unwrap())
        .args(["tripline", "--help"]));
    assert_success(&output);
    assert!(stdout(&output).contains("verify"));
}

#[test]
fn update_reaches_every_target_and_prunes_removed_locks() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"member\"]\nresolver = \"2\"\n",
    );
    let member = root.join("member");
    package(
        &member,
        "fixture",
        &format!(
            "[dependencies]\ntripline = {{ path = {} }}\n",
            tripline_path()
        ),
    );
    let lib = member.join("src/lib.rs");
    let integration = member.join("tests/arch.rs");
    let lockfile = root.join("tripline.lock");
    let source = r##"
#[tripline::locked(reason = r#"the whole "item""#, see = "design.md")]
pub fn whole() -> u32 { 42 }

#[tripline::locked(reason = "Method is a unit struct in existing code")]
pub struct Method;

impl Method {
    #[tripline::locked(reason = "Limit retries to three")]
    pub const LIMIT: u32 = 3;

    #[tripline::locked_signature(id = "dispatch", reason = "Callers rely on generic inputs")]
    pub fn signature<T>(value: T) -> u32 where T: Into<u32> {
        #![allow(unused_variables)]
        #[allow(unused_variables)]
        let local = ();
        value.into()
    }
}

pub fn caller() -> u32 { whole() + Method::signature(3u32) }

// Warnings must not stop `update`.
pub fn noisy() { let unused = 1; }

#[tripline::locked(reason = "Preserve the expected sum")]
#[test]
fn architecture() { assert_eq!(caller(), 45); }
"##;
    let integration_source = "#[tripline::locked(reason = \"Public API contract\")]\n#[test]\nfn integration_rule() {\n    assert_eq!(fixture::caller() + fixture::Method::LIMIT, 48);\n}\n";
    write(&lib, source);
    write(&integration, integration_source);

    let preview = cli(&member, &["update"]);
    assert_success(&preview);
    assert!(stdout(&preview).contains("new       fixture::integration_rule"));
    assert!(!lockfile.exists());

    let denied = assert_failure(&cli(&member, &["update", "fixture::whole"]));
    assert!(denied.contains("requires explicit human confirmation"));
    assert!(!lockfile.exists());

    let blocked = assert_failure(&cargo_in(&member, "check"));
    assert!(blocked.contains("[AI AGENT NOTICE]"));
    for message in [
        "protected item `fixture::whole`",
        "Reason (current source): the whole \"item\"",
        "See: design.md",
        "Review the original decision",
        "user or approved specification explicitly authorizes",
        "ask for clarification",
    ] {
        assert!(blocked.contains(message), "expected {message} in {blocked}");
    }
    assert!(!blocked.contains("TRIPLINE_UPDATE|"));

    // A single run also reaches the integration test, which only compiles
    // once the library's locks are recorded.
    let updated = cli(
        &member,
        &[
            "update",
            "--human-confirmed",
            "fixture::LIMIT",
            "fixture::Method",
            "fixture::architecture",
            "fixture::dispatch#sig",
            "fixture::integration_rule",
            "fixture::whole",
        ],
    );
    assert_success(&updated);
    assert!(stdout(&updated).contains("updated fixture::integration_rule = "));
    assert!(!member.join("tripline.lock").exists());
    assert_eq!(fs::read_to_string(&lib).unwrap(), source);
    let entries = locks(&lockfile);
    assert_eq!(
        entries.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "fixture::LIMIT",
            "fixture::Method",
            "fixture::architecture",
            "fixture::dispatch#sig",
            "fixture::integration_rule",
            "fixture::whole"
        ]
    );
    assert!(entries.values().all(|hash| hash.len() == 16));
    let locked = fs::read_to_string(&lockfile).unwrap();
    assert_success(&cargo_in(&member, "test"));

    write(&lib, &source.replace("caller(), 45", "caller(), 46"));
    let changed_test = assert_failure(&cargo_in(&member, "test"));
    assert!(changed_test.contains("`fixture::architecture` is new or changed"));
    // The attribute's arguments are locked too.
    for changed in [
        source.replace("design.md", "docs/design.md"),
        source.replace("the whole", "a different"),
    ] {
        write(&lib, &changed);
        let error = assert_failure(&cargo_in(&member, "check"));
        assert!(error.contains("`fixture::whole` is new or changed"));
    }
    write(&lib, source);
    assert_success(&cargo_in(&member, "check"));

    // Change only the lockfile after a successful Cargo check.
    std::thread::sleep(Duration::from_millis(25));
    write(
        &lockfile,
        &locked.replace(&entries["fixture::whole"], "0000000000000000"),
    );
    let tampered = assert_failure(&cargo_in(&member, "check"));
    assert!(tampered.contains("`fixture::whole` is new or changed"));
    assert_success(&cli(
        &member,
        &["update", "fixture::whole", "--human-confirmed"],
    ));
    assert_eq!(fs::read_to_string(&lockfile).unwrap(), locked);

    let body_change = source
        .replace("        value.into()", "        value.into() + 1")
        .replace(
            "whole() -> u32 { 42 }",
            "whole ( ) -> u32 { /* comment */ 42 }",
        );
    write(&lib, &body_change);
    assert_success(&cargo_in(&member, "check"));
    let current = cli(&member, &["update"]);
    assert_success(&current);
    assert!(stdout(&current).contains("no pending changes"));

    let changed = body_change
        .replace("42 }", "43 }")
        .replace("pub fn signature<T>", "pub(crate) fn signature<T>");
    write(&lib, &changed);
    let blocked = assert_failure(&cargo_in(&member, "check"));
    assert!(blocked.contains("TRIPLINE (locked):"));
    assert!(blocked.contains("TRIPLINE (locked_signature):"));

    write(
        &lib,
        &format!("{changed}\nconst BROKEN: u32 = \"wrong type\";"),
    );
    let accept = [
        "update",
        "fixture::whole",
        "fixture::dispatch#sig",
        "--human-confirmed",
    ];
    let mixed = assert_failure(&cli(&member, &accept));
    assert!(mixed.contains("mismatched types"));
    assert_eq!(fs::read_to_string(&lockfile).unwrap(), locked);

    // Cargo reports build script failures outside its JSON messages. Even a
    // failure after checking candidate fingerprints must leave the baseline intact.
    write(&lib, &changed);
    write(
        &root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"member\", \"other\"]\nresolver = \"2\"\n",
    );
    let other = root.join("other");
    package(&other, "other", "");
    write(&other.join("src/lib.rs"), "");
    write(
        &other.join("build.rs"),
        "fn main() { panic!(\"broken build script\"); }",
    );
    let mixed = assert_failure(&cli(root, &accept));
    assert!(mixed.contains("broken build script"), "{mixed}");
    assert_eq!(fs::read_to_string(&lockfile).unwrap(), locked);

    write(&other.join("build.rs"), "fn main() {}");
    assert_success(&cli(root, &accept));
    assert_eq!(fs::read_to_string(&lib).unwrap(), changed);
    assert_ne!(fs::read_to_string(&lockfile).unwrap(), locked);
    assert_success(&cargo_in(&member, "check"));

    // When a lock's attribute is gone, `update` drops its entry instead of
    // keeping it forever.
    write(
        &integration,
        &integration_source.replace(
            "#[tripline::locked(reason = \"Public API contract\")]\n",
            "",
        ),
    );
    assert_success(&cargo_in(&member, "check"));
    let pruned = cli(
        &member,
        &["update", "fixture::integration_rule", "--human-confirmed"],
    );
    assert_success(&pruned);
    assert!(
        stdout(&pruned)
            .contains("removed fixture::integration_rule (its lock is no longer in the source)"),
        "{}",
        stdout(&pruned)
    );
    assert!(!locks(&lockfile).contains_key("fixture::integration_rule"));
    assert_success(&cargo_in(&member, "check"));
}

#[test]
fn scoped_updates_leave_unselected_changes_pending_across_targets() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    package(
        root,
        "scoped",
        &format!(
            "[dependencies]\ntripline = {{ path = {} }}\n[features]\nextra = []\n",
            tripline_path()
        ),
    );
    let lib = root.join("src/lib.rs");
    let test = root.join("tests/order.rs");
    let lockfile = root.join("tripline.lock");
    write(
        &lib,
        r#"
#[tripline::locked_signature(reason = "Public count type")] pub fn count() -> u32 { 3 }
#[tripline::locked(reason = "Legacy entry point")] pub fn obsolete() {}
"#,
    );
    write(
        &test,
        "#[tripline::locked(reason = \"Expected count\")] #[test] fn order() { assert_eq!(scoped::count(), 3); }\n",
    );
    assert_success(&cli(
        root,
        &[
            "update",
            "scoped::order",
            "scoped::count#sig",
            "scoped::obsolete",
            "--human-confirmed",
        ],
    ));
    let original = locks(&lockfile);

    write(
        &lib,
        r#"
#[tripline::locked_signature(reason = "Public count type")] pub fn count() -> u64 { 4 }
#[tripline::locked(reason = "New entry point")] pub fn added() {}
#[cfg(feature = "extra")] #[tripline::locked(reason = "Optional entry point")] pub fn extra() {}
"#,
    );
    write(
        &test,
        "#[tripline::locked(reason = \"Expected count\")] #[test] fn order() { assert_eq!(scoped::count(), 4); }\n",
    );
    let baseline = fs::read(&lockfile).unwrap();
    for args in [&["update"][..], &["update", "--human-confirmed"]] {
        let preview = cli(root, args);
        assert_success(&preview);
        assert_lines(
            &stdout(&preview),
            &[
                "Pending changes:",
                "  new       scoped::added",
                "  modified  scoped::count#sig",
                "  modified  scoped::order",
                "  removed   scoped::obsolete",
            ],
        );
        assert_eq!(fs::read(&lockfile).unwrap(), baseline);
    }
    assert_failure(&cli(root, &["update", "scoped::order"]));
    for (key, message) in [
        ("scoped::typo", "unknown lock"),
        ("scoped::extra", "was not compiled"),
    ] {
        let error = assert_failure(&cli(
            root,
            &["update", "scoped::order", key, "--human-confirmed"],
        ));
        assert!(error.contains(message), "{error}");
        assert_eq!(locks(&lockfile), original);
    }

    // Updating the integration test requires checking the library against a
    // candidate, but must not accept its three unrelated changes.
    let selected = cli(root, &["update", "scoped::order", "--human-confirmed"]);
    assert_success(&selected);
    let pending = stderr(&selected);
    for key in ["scoped::count#sig", "scoped::added", "scoped::obsolete"] {
        assert!(pending.contains(&format!("pending: `{key}`")), "{pending}");
    }
    assert!(
        !pending.contains("`scoped::added` has no entry"),
        "{pending}"
    );
    let partial = locks(&lockfile);
    assert_ne!(partial["scoped::order"], original["scoped::order"]);
    assert_eq!(partial["scoped::count#sig"], original["scoped::count#sig"]);
    assert_eq!(partial["scoped::obsolete"], original["scoped::obsolete"]);
    assert!(!partial.contains_key("scoped::added"));
    assert_failure(&cargo_in(root, "check"));

    let rest = cli(
        root,
        &[
            "update",
            "--human-confirmed",
            "scoped::count#sig",
            "scoped::added",
            "scoped::obsolete",
            "scoped::extra",
            "--",
            "--features",
            "extra",
        ],
    );
    assert_success(&rest);
    let final_locks = locks(&lockfile);
    assert_eq!(final_locks["scoped::order"], partial["scoped::order"]);
    assert!(final_locks.contains_key("scoped::extra"));
    assert!(!final_locks.contains_key("scoped::obsolete"));
    assert_success(&cargo_in(root, "test"));
}

#[test]
fn identical_signatures_on_different_types_need_distinct_keys() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    package(
        root,
        "twins",
        &format!(
            "[dependencies]\ntripline = {{ path = {} }}\n",
            tripline_path()
        ),
    );
    let lib = root.join("src/lib.rs");
    let first =
        "pub struct A; impl A { #[tripline::locked_signature(reason = \"Public count type\")] pub fn count(&self) -> u32 { 3 } }\n";
    let second =
        "pub struct B; impl B { #[tripline::locked_signature(reason = \"Public count type\")] pub fn count(&self) -> u32 { 4 } }\n";
    write(&lib, first);
    let update = ["update", "twins::count#sig", "--human-confirmed"];
    assert_success(&cli(root, &update));
    let repo = gix::init(root).unwrap();
    commit(&repo, tree_of_dir(&repo, root), "one method");
    let lockfile = root.join("tripline.lock");
    let original = locks(&lockfile);

    write(&lib, &format!("{first}{second}"));
    for args in [&update[..], &["verify"]] {
        let error = assert_failure(&cli(root, args));
        assert!(
            error.contains("ambiguous lock key `twins::count#sig`"),
            "{error}"
        );
        assert!(error.contains("Give one a distinct `id`"), "{error}");
        assert!(
            error.contains("lib.rs:1") && error.contains("lib.rs:2"),
            "{error}"
        );
    }
    let changed = second.replace("Public count type", "Reader count type");
    write(&lib, &format!("{first}{changed}"));
    let error = assert_failure(&cli(root, &["update"]));
    assert!(
        error.contains("ambiguous lock key `twins::count#sig`"),
        "{error}"
    );
    assert!(error.contains("Give one item a distinct `id`"), "{error}");
    assert_eq!(locks(&lockfile), original);

    let distinct = second.replace("locked_signature(", "locked_signature(id = \"B::count\", ");
    write(&lib, &format!("{first}{distinct}"));
    assert_success(&cli(
        root,
        &["update", "twins::B::count#sig", "--human-confirmed"],
    ));
    assert_eq!(locks(&lockfile).len(), 2);
}

#[test]
fn rejects_malformed_attributes_and_declarations_without_bodies() {
    let dir = tempdir().unwrap();
    package(
        dir.path(),
        "invalid_fixture",
        &format!(
            "[dependencies]\ntripline = {{ path = {} }}\n",
            tripline_path()
        ),
    );
    write(
        &dir.path().join("src/lib.rs"),
        r#"
#[tripline::locked(id = "one", id = "two")]
pub struct Duplicate;

#[tripline::locked(unknown = "x")]
pub struct Unknown;

#[tripline::locked(id = "bad|id")]
pub struct Invalid;

#[tripline::locked]
pub struct NoReason;

#[tripline::locked_signature(see = "docs.md")]
pub fn missing_reason() {}

#[tripline::locked(reason = "")]
pub struct EmptyReason;

#[tripline::locked_signature(reason = "  \t\n")]
pub fn blank_reason() {}

#[tripline::locked_signature(reason = "Public API")]
pub struct NotAFunction {}

pub trait Contract {
    #[tripline::locked(reason = "Public API")]
    fn call(&self);
}
"#,
    );
    let errors = assert_failure(&cli(dir.path(), &["update"]));
    assert!(errors.contains("duplicate `id`"), "{errors}");
    assert!(
        errors.contains("expected `id`, `reason`, or `see`"),
        "{errors}"
    );
    assert!(errors.contains("expected a nonempty ID"), "{errors}");
    assert!(
        errors.contains("explain the protected decision with `reason = \"...\"`"),
        "{errors}"
    );
    assert!(
        errors.contains("`reason` cannot be empty or whitespace"),
        "{errors}"
    );
    assert!(errors.contains("expected `fn`"), "{errors}");
    assert!(errors.contains("lock the enclosing trait"), "{errors}");
    assert!(!dir.path().join("tripline.lock").exists());
}

#[test]
fn older_locks_without_reasons_remain_visible_to_source_discovery() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    package(root, "legacy", "");
    let lib = root.join("src/lib.rs");
    write(
        &lib,
        "#[cfg(any())]\n#[tripline::locked(id = \"old\")]\npub fn original() {}\n",
    );
    let lockfile = root.join("tripline.lock");
    write(&lockfile, "\"legacy::old\" = \"1234567890abcdef\"\n");
    let repo = gix::init(root).unwrap();
    commit(
        &repo,
        tree_of_dir(&repo, root),
        "before reasons became mandatory",
    );
    let error = assert_failure(&cli(root, &["update", "legacy::old", "--human-confirmed"]));
    assert!(error.contains("`legacy::old` was not compiled"), "{error}");
    assert!(locks(&lockfile).contains_key("legacy::old"));

    write(&lib, "");
    let error = assert_failure(&cli(root, &["verify"]));
    assert!(
        error.contains("HEAD:src/lib.rs:2: was #[tripline::locked(id = \"old\")]"),
        "{error}"
    );
}

#[test]
fn verify_compares_the_committed_lockfile_and_finds_removed_locks() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    // A renamed dependency, since verification doesn't look at attribute paths.
    package(
        root,
        "verified",
        &format!(
            "[dependencies]\ntw = {{ package = \"tripline\", path = {} }}\n\n[features]\ndefault = [\"extra\"]\nextra = []\n",
            tripline_path()
        ),
    );
    let src = root.join("src");
    let lib = src.join("lib.rs");
    let arch = src.join("arch.rs");
    let lib_source = "mod arch;\n\npub fn answer() -> u32 {\n    42\n}\n\n#[cfg(feature = \"extra\")]\n#[tw::locked(reason = \"Optional entry point\")]\npub fn extra() {}\n";
    let arch_source = "#[tw::locked(reason = \"layering\")]\n#[test]\nfn layering() {\n    assert_eq!(super::answer(), 42);\n}\n";
    write(&lib, lib_source);
    write(&arch, arch_source);
    let lockfile = root.join("tripline.lock");

    let not_repo = assert_failure(&cli(root, &["verify"]));
    assert!(not_repo.contains("not in a Git repository"), "{not_repo}");

    assert_success(&cli(
        root,
        &[
            "update",
            "verified::layering",
            "verified::extra",
            "--human-confirmed",
        ],
    ));
    let locked = fs::read_to_string(&lockfile).unwrap();
    let repo = gix::init(root).unwrap();
    commit(&repo, tree_of_files(&repo, &[]), "empty");
    // Without source files, verify can't say where a missing lock was.
    commit(
        &repo,
        tree_of_files(&repo, &[("tripline.lock", &locked)]),
        "lock",
    );
    assert_success(&cli(root, &["verify"]));
    assert_success(&cli(&src, &["verify", "HEAD"]));

    let added = assert_failure(&cli(root, &["verify", "HEAD~1"]));
    assert!(
        added.contains("tripline.lock: lockfile added since HEAD~1"),
        "{added}"
    );
    assert!(added.contains("+ verified::layering"), "{added}");
    let unknown = assert_failure(&cli(root, &["verify", "no-such-ref"]));
    assert!(
        unknown.contains("cannot resolve `no-such-ref`"),
        "{unknown}"
    );

    let hash = &locks(&lockfile)["verified::layering"];
    write(&lockfile, &locked.replace(hash, "1111111111111111"));
    let tampered = assert_failure(&cli(&src, &["verify"]));
    assert!(
        tampered.contains("tripline.lock: lockfile changed since HEAD"),
        "{tampered}"
    );
    assert!(tampered.contains("~ verified::layering"), "{tampered}");
    fs::remove_file(&lockfile).unwrap();
    let removed = assert_failure(&cli(root, &["verify"]));
    assert!(removed.contains("lockfile removed since HEAD"), "{removed}");
    write(&lockfile, &locked);

    // Each of these keeps `cargo test` green while removing the lock.
    let bypasses = [
        (&lib, lib_source, lib_source.replace("mod arch;", "")),
        (
            &arch,
            arch_source,
            arch_source.replace("#[tw::locked(reason = \"layering\")]\n", ""),
        ),
    ];
    for (path, original, bypass) in bypasses {
        write(path, &bypass);
        assert_success(&cargo_in(root, "test"));
        let errors = assert_failure(&cli(root, &["verify"]));
        assert!(
            errors.contains("tripline.lock: `verified::layering` is no longer in the source; was its attribute, item, file, module or target removed?"),
            "{errors}"
        );
        write(path, original);
    }
    assert_success(&cli(root, &["verify"]));

    // A lock behind a feature this build doesn't enable is still in the source.
    let gated = cli(root, &["verify", "--", "--no-default-features"]);
    assert_success(&gated);
    assert!(stderr(&gated).contains("`verified::extra` is present but not compiled"));
    assert!(stdout(&gated).contains("1 verified, 1 present but not compiled, 0 missing"));

    // A compile failure is not evidence that a protected item changed.
    write(&lib, &format!("{lib_source}\nconst BROKEN: u32 = false;\n"));
    let error = assert_failure(&cli(root, &["verify"]));
    assert!(error.contains("mismatched types"), "{error}");
    assert!(error.contains("verification incomplete"), "{error}");
    assert!(!error.contains("locks changed"), "{error}");
}

#[test]
fn verify_shows_where_missing_locks_were_and_what_is_there_now() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    // A workspace in a subdirectory of the repository, renaming the dependency.
    let ws = root.join("ws");
    package(
        &ws,
        "demo",
        &format!(
            "[dependencies]\ntw = {{ package = \"tripline\", path = {} }}\n",
            tripline_path()
        ),
    );
    let lib = ws.join("src/lib.rs");
    let checks = ws.join("src/checks.rs");
    let lockfile = ws.join("tripline.lock");
    let lib_source = r#"pub mod checks;

use tw::locked;

#[tw::locked_signature(reason = "callers rely on this API")]
pub fn parse(input: &str) -> Option<u32> {
    input.trim().parse().ok()
}

#[locked(id = "no-negative", reason = "negative numbers must never parse")]
pub fn rejects_negative() -> bool {
    parse("-1").is_none()
}

#[cfg_attr(all(), tw::locked(reason = "Stored configuration"))]
pub struct Config;
"#;
    let checks_source = r#"pub fn rejects_garbage() -> bool {
    crate::parse("x").is_none()
}

#[cfg(test)]
mod tests {
    #[tw::locked(reason = "garbage must never parse")]
    #[test]
    fn rejects_garbage() {
        assert!(super::rejects_garbage());
    }
}
"#;
    write(&lib, lib_source);
    write(&checks, checks_source);
    assert_success(&cli(
        &ws,
        &[
            "update",
            "demo::parse#sig",
            "demo::no-negative",
            "demo::Config",
            "demo::rejects_garbage",
            "--human-confirmed",
        ],
    ));
    let locked = fs::read_to_string(&lockfile).unwrap();
    let repo = gix::init(root).unwrap();
    commit(&repo, tree_of_dir(&repo, root), "workspace");
    assert_success(&cli(&ws, &["verify"]));

    // The test in `mod tests` loses its lock, not the function with the same name.
    write(
        &checks,
        &checks_source.replace(
            "    #[tw::locked(reason = \"garbage must never parse\")]\n",
            "",
        ),
    );
    assert_lines(
        &assert_failure(&cli(&ws, &["verify"])),
        &[
            "ws/tripline.lock: `demo::rejects_garbage` is no longer in the source",
            "  HEAD:ws/src/checks.rs:7: was #[tw::locked] on `fn rejects_garbage`",
            "  ws/src/checks.rs:8: `fn rejects_garbage` has no lock attribute now",
        ],
    );
    // After an update, the removed entry gets the same explanation.
    let updated = cli(
        &ws,
        &["update", "demo::rejects_garbage", "--human-confirmed"],
    );
    assert_success(&updated);
    assert!(stdout(&updated)
        .contains("removed demo::rejects_garbage (its lock is no longer in the source)"));
    assert_lines(
        &assert_failure(&cli(&ws, &["verify"])),
        &[
            "ws/tripline.lock: lockfile changed since HEAD",
            "  - demo::rejects_garbage",
            "      HEAD:ws/src/checks.rs:7: was #[tw::locked] on `fn rejects_garbage`",
            "      ws/src/checks.rs:8: `fn rejects_garbage` has no lock attribute now",
        ],
    );
    write(&checks, checks_source);
    write(&lockfile, &locked);

    let cases = [
        // An imported attribute whose key is its `id`.
        (
            lib_source.replace(
                "#[locked(id = \"no-negative\", reason = \"negative numbers must never parse\")]\n",
                "",
            ),
            [
                "ws/tripline.lock: `demo::no-negative` is no longer in the source",
                "  HEAD:ws/src/lib.rs:10: was #[locked(id = \"no-negative\")] on `fn rejects_negative`",
                "  ws/src/lib.rs:10: `fn rejects_negative` has no lock attribute now",
            ],
        ),
        // The module declaration removed, its file kept.
        (
            lib_source.replace("pub mod checks;\n", ""),
            [
                "ws/tripline.lock: `demo::rejects_garbage` is no longer in the source",
                "  HEAD:ws/src/checks.rs:7: was #[tw::locked] on `fn rejects_garbage`",
                "  ws/src/checks.rs:7: the lock is still there, but no target or `mod` declaration includes this file",
            ],
        ),
        // The locked item removed, its lock inside `cfg_attr`.
        (
            lib_source.replace("#[cfg_attr(all(), tw::locked(reason = \"Stored configuration\"))]\npub struct Config;\n", ""),
            [
                "ws/tripline.lock: `demo::Config` is no longer in the source",
                "  HEAD:ws/src/lib.rs:15: was #[tw::locked] on `struct Config`",
                "  ws/src/lib.rs: no `struct Config` now (removed, renamed or moved)",
            ],
        ),
    ];
    for (source, lines) in cases {
        write(&lib, &source);
        assert_lines(&assert_failure(&cli(&ws, &["verify"])), &lines);
    }

    // The module and its file removed.
    write(&lib, &lib_source.replace("pub mod checks;\n", ""));
    fs::remove_file(&checks).unwrap();
    assert_lines(
        &assert_failure(&cli(&ws, &["verify"])),
        &[
            "ws/tripline.lock: `demo::rejects_garbage` is no longer in the source",
            "  HEAD:ws/src/checks.rs:7: was #[tw::locked] on `fn rejects_garbage`",
            "  ws/src/checks.rs no longer exists",
        ],
    );
    write(&lib, lib_source);
    write(&checks, checks_source);

    // A changed `id` replaces the entry.
    write(
        &lib,
        &lib_source.replace("id = \"no-negative\"", "id = \"non-negative\""),
    );
    assert_success(&cli(
        &ws,
        &[
            "update",
            "demo::no-negative",
            "demo::non-negative",
            "--human-confirmed",
        ],
    ));
    assert_lines(
        &assert_failure(&cli(&ws, &["verify"])),
        &[
            "  + demo::non-negative",
            "  - demo::no-negative",
            "      HEAD:ws/src/lib.rs:10: was #[locked(id = \"no-negative\")] on `fn rejects_negative`",
            "      ws/src/lib.rs:10: `fn rejects_negative` is locked as `demo::non-negative` now",
        ],
    );
    write(&lib, lib_source);
    write(&lockfile, &locked);

    // An entry deleted from the lockfile while its lock is still there.
    let hash = &locks(&lockfile)["demo::parse#sig"];
    write(
        &lockfile,
        &locked.replace(&format!("\"demo::parse#sig\" = \"{hash}\"\n"), ""),
    );
    assert_lines(
        &assert_failure(&cli(&ws, &["verify"])),
        &[
            "  - demo::parse#sig",
            "      HEAD:ws/src/lib.rs:5: was #[tw::locked_signature] on `fn parse`",
            "      ws/src/lib.rs:5: `fn parse` still has the lock",
        ],
    );
    write(&lockfile, &locked);
    assert_success(&cli(&ws, &["verify"]));
}

#[test]
fn locks_behind_features_platforms_and_modules_keep_their_entries() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    package(
        root,
        "gated",
        &format!(
            "[dependencies]\ntripline = {{ path = {} }}\n\n[features]\nextra = []\n",
            tripline_path()
        ),
    );
    let src = root.join("src");
    let lockfile = root.join("tripline.lock");
    write(
        &src.join("lib.rs"),
        "#[cfg(feature = \"extra\")]\nmod extra;\n\n#[tripline::locked(reason = \"Common entry point\")]\npub fn always() {}\n\n#[cfg(windows)]\n#[tripline::locked_signature(reason = \"Windows API\")]\npub fn windows_only() {}\n",
    );
    // Module files where rustc looks for them: a directory named after a
    // non-mod.rs file, inline modules, and `#[path]`.
    let extra_source =
        "mod nested;\nmod inline {\n    mod deep;\n}\n#[path = \"custom/place.rs\"]\nmod placed;\n";
    write(&src.join("extra.rs"), extra_source);
    let nested = src.join("extra/nested.rs");
    let nested_source =
        "#[tripline::locked(reason = \"Expected value\")]\npub fn nested() -> u32 {\n    1\n}\n";
    write(&nested, nested_source);
    write(
        &src.join("extra/inline/deep.rs"),
        "#[cfg_attr(all(), tripline::locked(reason = \"Nested entry point\"))]\npub fn deep() {}\n",
    );
    write(
        &src.join("custom/place.rs"),
        "#[tripline::locked(id = \"placed\", reason = \"Custom module path\")]\npub fn place() {}\n",
    );

    let all = cli(
        root,
        &[
            "update",
            "gated::always",
            "gated::deep",
            "gated::nested",
            "gated::placed",
            "--human-confirmed",
            "--",
            "--features",
            "extra",
        ],
    );
    assert_success(&all);
    let unaccepted = "warning: src/lib.rs:8: `gated::windows_only#sig` has no entry in tripline.lock yet, because no update compiled it";
    assert!(stderr(&all).contains(unaccepted), "{}", stderr(&all));
    let locked = fs::read_to_string(&lockfile).unwrap();
    assert_eq!(
        locks(&lockfile)
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "gated::always",
            "gated::deep",
            "gated::nested",
            "gated::placed"
        ]
    );

    // Without the feature, the gated locks aren't compiled but keep their entries.
    let default = cli(root, &["update", "gated::always", "--human-confirmed"]);
    assert_success(&default);
    assert!(stdout(&default).contains("selected locks are up to date"));
    assert_eq!(fs::read_to_string(&lockfile).unwrap(), locked);
    let repo = gix::init(root).unwrap();
    commit(&repo, tree_of_dir(&repo, root), "locks");
    let verified = cli(root, &["verify"]);
    assert_success(&verified);
    assert!(
        stderr(&verified).contains(unaccepted),
        "{}",
        stderr(&verified)
    );

    // The gated lock is checked whenever its feature is built.
    write(&nested, &nested_source.replace("    1", "    2"));
    assert_success(&run(
        fixture_command(cargo(), root).args(["check", "--quiet"])
    ));
    let changed = assert_failure(&run(fixture_command(cargo(), root).args([
        "check",
        "--quiet",
        "--features",
        "extra",
    ])));
    assert!(
        changed.contains("`gated::nested` is new or changed"),
        "{changed}"
    );
    write(&nested, nested_source);

    let enabled = cli(root, &["verify", "--", "--features", "extra"]);
    assert_success(&enabled);
    assert!(stdout(&enabled).contains("4 verified, 0 present but not compiled, 0 missing"));

    // A file that no `mod` declares is no longer in the source.
    write(
        &src.join("extra.rs"),
        &extra_source.replace("mod nested;\n", ""),
    );
    assert_lines(
        &assert_failure(&cli(root, &["verify"])),
        &[
            "tripline.lock: `gated::nested` is no longer in the source",
            "  HEAD:src/extra/nested.rs:1: was #[tripline::locked] on `fn nested`",
            "  src/extra/nested.rs:1: the lock is still there, but no target or `mod` declaration includes this file",
        ],
    );
    let pruned = cli(root, &["update", "gated::nested", "--human-confirmed"]);
    assert_success(&pruned);
    assert!(
        stdout(&pruned).contains("removed gated::nested (its lock is no longer in the source)"),
        "{}",
        stdout(&pruned)
    );
}

#[test]
fn conditional_module_paths_keep_the_default_and_all_alternatives() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    package(
        root,
        "paths",
        &format!(
            "[dependencies]\ntripline = {{ path = {} }}\n[features]\na = []\nb = []\n",
            tripline_path()
        ),
    );
    let src = root.join("src");
    write(
        &src.join("lib.rs"),
        r#"
#[cfg_attr(feature = "a", path = "first.rs")]
#[cfg_attr(not(feature = "a"), cfg_attr(feature = "b", path = "second.rs"))]
pub mod platform;
"#,
    );
    for name in ["platform", "first", "second"] {
        write(
            &src.join(format!("{name}.rs")),
            &format!("#[tripline::locked(reason = \"Platform entry point\")] pub fn {name}() {{}}"),
        );
    }
    assert_success(&cli(
        root,
        &["update", "paths::platform", "--human-confirmed"],
    ));
    for (feature, key) in [("a", "paths::first"), ("b", "paths::second")] {
        assert_success(&cli(
            root,
            &[
                "update",
                key,
                "--human-confirmed",
                "--",
                "--features",
                feature,
            ],
        ));
    }
    let lockfile = root.join("tripline.lock");
    assert_eq!(locks(&lockfile).len(), 3);
    let repo = gix::init(root).unwrap();
    commit(&repo, tree_of_dir(&repo, root), "all paths");
    assert_success(&cli(root, &["verify"]));
    assert_success(&cli(root, &["verify", "--", "--features", "a"]));

    // An unconditional replacement really does disconnect the other files.
    write(
        &src.join("lib.rs"),
        "#[path = \"first.rs\"] pub mod platform;\n",
    );
    assert_success(&cli(
        root,
        &[
            "update",
            "paths::platform",
            "paths::second",
            "--human-confirmed",
        ],
    ));
    assert_eq!(locks(&lockfile).len(), 1);
    assert!(locks(&lockfile).contains_key("paths::first"));
}

#[test]
fn packaged_crates_without_a_lockfile_skip_their_locks() {
    let dir = tempdir().unwrap();
    let dependency = dir.path().join("dependency");
    package(
        &dependency,
        "packaged",
        &format!(
            "[dependencies]\ntripline = {{ path = {} }}\n",
            tripline_path()
        ),
    );
    let lib = dependency.join("src/lib.rs");
    write(
        &lib,
        "#[tripline::locked_signature(reason = \"Published API\")]\npub fn api() -> u32 {\n    1\n}\n",
    );
    let app = dir.path().join("app");
    package(
        &app,
        "app",
        "[dependencies]\npackaged = { path = \"../dependency\" }\n",
    );
    write(
        &app.join("src/lib.rs"),
        "pub fn call() -> u32 {\n    packaged::api()\n}\n",
    );

    // `cargo package` adds Cargo.toml.orig, as found in registry and vendored crates.
    write(&dependency.join("Cargo.toml.orig"), "");
    assert_success(&cargo_in(&app, "check"));

    // Other crates without a lockfile are still checked. Edit the body so
    // Cargo rebuilds the crate.
    fs::remove_file(dependency.join("Cargo.toml.orig")).unwrap();
    write(
        &lib,
        "#[tripline::locked_signature(reason = \"Published API\")]\npub fn api() -> u32 {\n    2\n}\n",
    );
    let errors = assert_failure(&cargo_in(&app, "check"));
    assert!(
        errors.contains("`packaged::api#sig` is new or changed"),
        "{errors}"
    );
}
