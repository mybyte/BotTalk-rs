# Rust build artifacts

- Run Cargo from the workspace root. Reuse one repository-local `target/`
  directory across checks, builds and tests. Keep databases, model files and
  deliverables outside it.
- Prefer `cargo check` for compile feedback. For routine builds and tests, set
  `CARGO_INCREMENTAL=0`, `CARGO_PROFILE_DEV_DEBUG=0` and
  `CARGO_PROFILE_TEST_DEBUG=0` in the current shell. Enable debug info when
  debugging. Build release artifacts only when needed.
- Before cleaning, check `cargo metadata --format-version 1 --no-deps` for
  the target and build directories. Clean only disposable output inside this
  checkout when no other build or running program needs it. Leave shared
  directories, other workspaces and global Cargo and rustup caches alone.
- After the last build, check or test in a task, even if it failed, save any
  requested binaries outside `target/` and run `cargo clean`. During long
  sessions, also clean unused profiles between build batches, for example
  `cargo clean --release` after release checks. Verify the space reclaimed.
