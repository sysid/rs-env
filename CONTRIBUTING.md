# Contributing to rsenv

Bug fixes and improvements are welcome. For a significant change, open an
[issue](https://github.com/sysid/rs-env/issues) first so we can agree on the approach. Please be
respectful to other contributors and users.

## Setup

You need stable Rust. Tests use a fake `sops`, so no encryption key is needed.

```bash
git clone https://github.com/<your-account>/rs-env.git   # your fork
cd rs-env
cargo build --manifest-path rsenv/Cargo.toml              # the crate is in rsenv/, not the root
make test                                                 # single-threaded, see below
```

Tests must run with `--test-threads=1` (`make test` does this): they change real temporary
directories and per-process state, so parallel runs fail at random.

## Making a change

1. Branch from `main`, e.g. `feat/<name>` or `fix/<name>`.
2. Write a failing test first, then the code. Tests run against real temporary directories; only
   the interactive selector and editor are mocked.
3. Before opening the pull request, run:

   ```bash
   make format
   make lint
   make test
   ```

   CI runs `make test` on Linux and macOS, plus `cargo fmt --check` and
   `cargo clippy --all-targets -- -D warnings`.
4. Update the README and [wiki](https://github.com/sysid/rs-env/wiki) if behaviour changes.
5. In the pull request, describe the change and link related issues.

## Where things go

The code uses a layered architecture. Dependencies point inward:

| Directory (`rsenv/src/`) | Holds | May depend on |
|---|---|---|
| `domain` | Env-file hierarchy, entities | nothing |
| `application` | Services: vault, guard, swap, sops, worktree, vault commit | `domain`, the I/O traits |
| `infrastructure` | I/O traits (`FileSystem`, `CommandRunner`, `Selector`, `Editor`) and their implementations | |
| `cli` | Arguments, output, editor and pager glue | `application` services |

Services get their I/O through those traits and must not call `std::fs` or `std::process`
directly. The binding rules are under "Architectural Invariants" in [AGENTS.md](AGENTS.md).

## Releases (maintainers)

Versions follow [Semantic Versioning](https://semver.org/). To release, run one of:

```bash
make bump-patch   # or bump-minor, bump-major
```

This runs immediately and is visible to everyone: it bumps `VERSION`, `.bumpversion.toml`,
`rsenv/Cargo.toml` and `rsenv/Cargo.lock` in one commit, tags it, pushes, and creates a GitHub
release with generated notes, which updates the Homebrew tap. It needs `bump-my-version`, `gh`
and `GITHUB_TOKEN`. Pull first: a bump on a branch that is behind its remote fails at the push
and leaves a local commit and tag behind. `make upload` publishes to crates.io.

To try a version before Homebrew picks it up, release a candidate first: `make rc-patch` (or
`rc-minor`, `rc-major`) creates `X.Y.Z-rc.1` as a GitHub pre-release, `make bump-rc` the next
candidate, `make release` the final version. The release targets are tested by
`make test-release` (bats).
