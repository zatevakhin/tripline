# Tripline

Tripline brings human decisions into the Rust compiler's feedback loop. Mark a
few tests, interfaces or implementations that need deliberate review. When a
developer or coding agent changes a protected item, the next build that compiles
it fails and shows the reason you supplied.

Suppose a refactor moves user files under `users/{id}/`. Uploads and downloads
both use the same helper, so a test that uploads a new avatar and reads it back
still passes. But what happens to avatars uploaded before the refactor?

```rust
#[tripline::locked(
    reason = "Existing avatars are stored under these keys. Changing the format requires a migration.",
    see = "docs/storage.md",
)]
pub fn avatar_key(user_id: u64) -> String {
    format!("avatars/{user_id}.png")
}
```

Changing this helper to return `users/{user_id}/avatar.png` now triggers a
compiler error with the migration reminder. The developer can keep the old keys
or plan how to move existing files before switching to the new format.

## Set up a lock

Install the CLI (Rust 1.95 or later; the `tripline` crate itself needs Rust 1.85):

```sh
cargo install cargo-tripline --locked
```

Add `tripline` as a dependency in the crate that uses it (a dev-dependency is
enough if the locks are used only in tests):

```sh
cargo add tripline
```

From a checkout: `cargo install --locked --path cargo-tripline`, `cargo add --path /path/to/tripline/tripline`.

`tripline` brings in `tripline-core`, which holds the code both the macros and
the CLI use to compute lock keys. Don't depend on `tripline-core` directly.

Both attributes require a nonblank `reason = "..."`. Explain why the decision
matters, especially when an alternative looks simpler. Optionally add `see` to
point to a design document. Use the CLI and macros from the same checkout.

For the example in a package named `storage`, preview the changes, review the
helper and record its fingerprint:

```sh
cargo tripline update
cargo tripline update storage::avatar_key --human-confirmed
cargo test --workspace
```

Commit the workspace's `tripline.lock` alongside the annotations. Ordinary builds
use the macros and lockfile, not the CLI. Run `cargo check --all-targets` or
`cargo test` early: a plain `cargo check` may not compile test-only locks.

## Choosing what to protect

Start with two changes: one that should require review and one that should
remain easy. For example, changing where existing avatars are stored needs a
migration plan. Rewriting the helper to produce the same keys might not. If
both changes trip your lock, consider protecting the test instead.

**Behavior.** Lock a regression test when the implementation is free to change.
Use a known key from an earlier release, not an expected value computed by the
same helper you're testing.

```rust
#[tripline::locked(reason = "Readers must still find avatars uploaded before the migration")]
#[test]
fn reads_existing_avatars() {
    assert_eq!(avatar_key(42), "avatars/42.png");
}
```

**An interface.** `locked_signature` leaves the body editable. You can change
how URLs are built without changing the function callers use.

```rust
#[tripline::locked_signature(reason = "Client libraries call this function with a numeric user ID")]
pub fn avatar_url(user_id: u64) -> String {
    format!("/files/{}", avatar_key(user_id))
}
```

**A data structure or constant.** Sometimes the other end of a contract is
outside the Rust workspace, such as a plugin or an existing browser session.

```rust
#[tripline::locked(reason = "The image plugin expects these fields in this order")]
#[repr(C)]
pub struct ImageSize {
    pub width: u32,
    pub height: u32,
}

#[tripline::locked(reason = "Renaming this cookie signs out existing users")]
pub const SESSION_COOKIE: &str = "session_id";
```

### When the decision spans several functions

A lock on `is_retryable` won't catch a decoder that reclassifies a permanent
error as transient before the retry policy sees it. Instead of locking every
caller, test the path from the original error to the retry decision. Include a
case where the message sounds temporary but the error must stay permanent.
Lock that test if changing the expectation needs review, and run it in CI.

Write the reason in terms of the outcome. "Don't edit `is_retryable`" says
nothing about the decoder. "Untyped errors must stay permanent even if the
message says 'try again'; repeating the request can bill the customer twice"
explains both the rule and what goes wrong.

Keep an implementation lock alongside the test only if editing the implementation
itself needs review. For each additional lock, ask **what change would go
unnoticed without it?** If there's no example, leave the item editable.

### Getting advice on locks

Use the optional [Tripline skill](https://github.com/zatevakhin/tripline/blob/main/skills/tripline/SKILL.md) to decide whether
and where a lock would help. For example:

> We need to keep existing avatars readable while we reorganize uploads.
> Would you lock the helper, the regression test, or neither? Why?

The skill gives advice by default. It only applies locks on request. Suggestions
about new locks shouldn't interrupt other work.

For agents that use `.agents/skills/`, copy the `skills/tripline/` directory
there in the project you want to protect. Contributors don't need the skill
for compiler diagnostics.

## When a lock trips

Read the reason, compare the edit with the original decision and look for a
solution that preserves it. The diagnostic quotes the **current source**, so
check the diff if the explanation itself changed. For coding agents, a general
refactoring request doesn't authorize changing a protected decision. If the user
or approved specification explicitly calls for that change, update just those
locks. Otherwise keep the contract intact or ask for clarification.

```sh
# Preview new, modified and removed locks without writing tripline.lock.
cargo tripline update

# Accept two reviewed changes, including a signature.
cargo tripline update storage::avatar_key 'storage::avatar_url#sig' --human-confirmed
```

Use exact keys: the Cargo package name, `::`, the item name and, for signature
locks, `#sig`. The enclosing type and module aren't part of the key. If
`Reader::new` and `Writer::new` collide, leave one alone and add
`id = "Writer::new"` to the other. The ID replaces the inferred item name.
You also need an ID for an unnamed item such as an `impl` block.

`update` checks all workspace targets against a temporary candidate before
replacing the workspace lockfile. It never rewrites Rust source. Selecting a
removed key drops its entry; for a rename select both old and new keys. Unknown
keys, selected source locks that didn't compile, and unrelated build errors leave
the lockfile untouched. Warnings are fine.

A scoped update can succeed with **pending** changes. Unselected additions,
edits and removals are listed but not accepted. Builds can still fail until you
resolve them. Without keys, `update` only previews changes, even with
`--human-confirmed`. There is no blanket approval.

Locks behind features or platforms keep their entries when a build doesn't
compile them, and are checked in every build that does. To record or update
their fingerprints, pass Cargo arguments after `--`:

```sh
cargo tripline update storage::fast_path --human-confirmed -- --features fast
```

`update` and `verify` warn about locks that have no entry yet because no update
compiled them, such as a Windows-only lock on Linux.

## What a lock covers

A fingerprint covers the item's tokens and the attribute's `id`, `reason` and
`see`, so editing a reason also needs a reviewed update. It doesn't follow links
or resolve types. Renaming a parameter can trip a signature lock, while changing
a type alias elsewhere can change the API without tripping it. Ordinary comments
and line breaks don't matter, but doc comments become attributes and punctuation
spacing can matter: `> >` and `>>` differ. Run rustfmt before `update`.

`locked_signature` ignores the function body and works on free functions and
methods with bodies. Use `locked` on a test, function, type, trait, module,
`impl` block, constant or static, including associated constants. To lock a
declaration without a body, lock the enclosing trait or `extern` block; to lock
an associated type, lock the enclosing `impl` block.

A crate built from a package, such as one from a registry or `cargo vendor`,
skips its locks unless the package includes its `tripline.lock`. Its authors
already checked them, and a workspace lockfile isn't part of a member's package.

## Verify in CI

Use two different checks for two different questions:

```sh
# Required consistency check on a clean checkout of the proposed commit.
cargo tripline verify HEAD
cargo test --workspace

# Separate review signal: did the PR change the accepted baseline?
cargo tripline verify main
```

`HEAD` can't tell you who approved a committed change. For example, assign
`tripline.lock` and relevant Cargo manifests to reviewers in `CODEOWNERS` and
require owner approval in branch protection. Use a PR base revision available
in CI instead of `main` if needed. Comparing with the base exits nonzero
**even for an intentional, approved update**, so don't make that comparison an
unconditional merge requirement if changes are allowed.

`verify` fails if:

- `tripline.lock` differs from the one at the given Git revision (default:
  `HEAD`). It lists added, removed and changed entries. It reads the
  repository with gix, so it doesn't need a `git` executable.
- `cargo check --workspace --all-targets` fails, which includes changes to
  compiled locks. A build failure leaves verification incomplete.
- The source scan finds duplicate keys or cannot read or parse a source file.
- An entry in `tripline.lock` has no lock in the source anymore: its
  attribute, item or file was removed, or no `mod` declaration or target
  includes its file. Plain `cargo test` can still pass in these cases.

After a successful build, `verify` distinguishes verified fingerprints, entries
present but not compiled, and missing locks. It follows `mod` declarations from
target roots regardless of `cfg`, including conditional `path` alternatives.
Presence alone does **not** check a fingerprint. Repeat verification with the
relevant features and targets, e.g. `cargo tripline verify HEAD -- --features fast`.

When a lock is missing, whether it is no longer in the source or its entry was
removed from `tripline.lock`, `verify` finds it in the base revision's source
and says what is there now:

```
tripline.lock: `demo::rejects_garbage` is no longer in the source
  main:src/lib.rs:6: was #[tripline::locked] on `fn rejects_garbage`
  src/lib.rs:7: `fn rejects_garbage` has no lock attribute now
```

It parses the Rust files and computes each lock's key as the macros do, so it
finds the right item even if the key is an `id` or another item has the same
name. Locks generated by macros, `include!` or build scripts aren't in the
source: they count only when a build compiles them, and for those `verify`
only names the key.

Tripline is a review guardrail, not an authorization or tamper-proof mechanism.
The confirmation flag is an acknowledgment, not proof of human approval.
The scanner recognizes paths ending in `locked` or `locked_signature`, including
renamed dependencies and direct imports. It doesn't resolve aliases or decide
whether a `cfg` can ever be true. A disabled test can remain present but
uncompiled. Verification doesn't run tests or check that a harness runs them.

## Development

Just develop it!

## License

MIT, see [LICENSE](https://github.com/zatevakhin/tripline/blob/main/LICENSE).
