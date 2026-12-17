# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - Unreleased

### Added

- `#[tripline::locked]` and `#[tripline::locked_signature]` compile-time fingerprints for Rust items and function signatures. Every lock requires a nonblank `reason`. Optional `see` and `id` arguments point at a document or disambiguate a key.
- `cargo tripline update` previews pending lockfile changes. With exact keys and `--human-confirmed`, it accepts only those changes, including removals and renames. Unselected changes stay pending. Cargo arguments after `--` compile locks behind features or targets.
- `cargo tripline verify [REV]` compares `tripline.lock` with a Git revision (default `HEAD`) and reports locks that were removed from the source, plus locks present but not compiled.
