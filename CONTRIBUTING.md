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

Versions follow [Semantic Versioning](https://semver.org/). A release takes two commands with a
merge in between:

```text
make bump-patch   # or bump-minor, bump-major: opens the PR release/vX.Y.Z
  (merge the PR, wait for Test on main)
make release      # tags the merge commit and creates the GitHub release
make upload       # crates.io
```

- `make bump-*` updates `VERSION`, `.bumpversion.toml`, `rsenv/Cargo.toml` and `rsenv/Cargo.lock` in
  one commit on top of the current `main`. It creates no tag. The PR description lists the changes
  that the release will contain.
- `make release` is visible to everyone: the GitHub release updates the Homebrew tap. It therefore
  refuses unless Test is green on the merge commit. **Never push a `v*` tag by hand:** the release
  would use that tag instead of the merge commit.
- `make upload` publishes only the tagged commit. If `main` is already ahead, it says how to get
  there. A crates.io version is permanent.

### When Test is not green

GitHub often has no free macOS runner. Test is then red although the code is fine; the run says
"The job was not acquired by Runner". Look at the run that `make release` prints, then either re-run
it or release anyway:

```bash
gh run rerun <run-id> --failed
make release SKIP_CHECK=1
```

Before you skip the check, run what CI could not, on the merge commit and on a Mac: `make test`.

### Setup

You need `bump-my-version`, `gh` and, for crates.io, Cargo's keychain login. No token has to be
exported; the Makefile ignores `GITHUB_TOKEN`, `GH_TOKEN` and `CARGO_REGISTRY_TOKEN`.

- GitHub: `gh auth login` stores its token in the system keychain.
- crates.io: add this to `~/.cargo/config.toml`, then run `cargo login` and paste the token at the
  prompt. On Linux, use `cargo:libsecret`.

  ```toml
  [registry]
  global-credential-providers = ["cargo:macos-keychain"]
  ```

  This applies to all your crates: Cargo then ignores an exported `CARGO_REGISTRY_TOKEN`. It stores
  one crates.io token, so a token limited to certain crates must include `rsenv`.

### Release candidates (optional)

To try a version before Homebrew picks it up, release a candidate `X.Y.Z-rc.N` first:

```text
make rc-minor     7.1.1      → 7.2.0-rc.1   or rc-patch, rc-major
  (merge, make release, try it; fix on main)
make bump-rc      7.2.0-rc.1 → 7.2.0-rc.2
  (merge, make release)
make bump-final   7.2.0-rc.2 → 7.2.0        the final version
  (merge, make release)
```

Each step is a release PR followed by `make release`, as above. A version containing `-` is
released as a GitHub pre-release, never as "Latest", so the Homebrew tap stays on the last final
version. `make upload` refuses candidates, so they never reach crates.io. Try one with
`cargo install --git https://github.com/sysid/rs-env --tag v7.2.0-rc.1 rsenv`.

The targets refuse what does not fit the current version: `bump-*` and `rc-*` on a candidate,
`bump-rc` and `bump-final` on a final version. The tests are in `scripts/test/release.bats`
(`make test-release`).
