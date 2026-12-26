# rsenv
Rust CLI that unifies hierarchical env-var management, file guarding (symlink-to-vault), and file swap-in/out around a per-project "vault" stored outside the repo.

## Setup
- The Rust crate lives in `rsenv/`, not the repo root. ALL `cargo` invocations must `cd rsenv` first (the Makefile does this; raw `cargo` at repo root will not find the manifest).
- The repo's own `.envrc` is a symlink into a real rsenv vault under `~/.rsenv/vaults/`. Do NOT replace it with file content or `git add` through it.

## Commands
- Tests (mandatory flag): `cd rsenv && cargo test -- --test-threads=1`. Single test: append the test name before `--`.
- CI (`.github/workflows/test.yml`) runs `make test` on Linux and macOS, plus `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`; keep both clean. `make test-release` is not run in CI.
- Verbose tests with logs: `make test-verbose` (sets `RUST_LOG=DEBUG --nocapture`).
- Lint pipeline (auto-fixes): `make lint` runs `cargo clippy --fix` then `cargo fix --tests`. Use `make check` for a no-codegen compile check.
- Release (maintainer only, never run unasked: it pushes and publishes): `make bump-{patch,minor,major}`, `make rc-{patch,minor,major}` (`7.1.1 → 7.1.2-rc.1`), `make bump-rc` (`→ -rc.2`) and `make bump-final` (`→ 7.1.2`) push a branch `release/v<version>` and open a release PR, without a tag. After the merge, `make release` tags the PR's merge commit and creates the GitHub release, which updates the Homebrew tap; it refuses unless Test is green there (`SKIP_CHECK=1` overrides). `make upload` publishes the tagged commit to crates.io. Never push a `v*` tag by hand. `bump-my-version` rewrites `VERSION`, `.bumpversion.toml`, `rsenv/Cargo.toml` and the `rsenv` entry in `rsenv/Cargo.lock` in one commit. A version is an RC exactly when it contains `-`: its GitHub release is a pre-release, which `homebrew.yml` skips, and `make upload` refuses it (crates.io versions are permanent). Try an RC with `cargo install --git https://github.com/sysid/rs-env --tag v<rc> rsenv`. Tests: `make test-release`. Details: `CONTRIBUTING.md`.

## Architectural Invariants
- I/O traits live in `rsenv/src/infrastructure/traits.rs`: `FileSystem`, `CommandRunner`, `Selector`, `Editor`. Services (`application/services/`) are concrete structs that receive them as `Arc<dyn …>` and MUST NOT call `std::fs` / `std::process` for anything the traits cover. Exception: directory enumeration uses `walkdir` directly, because `FileSystem` has no `read_dir`. `main.rs` (CLI layer) is out of scope.
- Tests exercise `FileSystem` against a real `TempDir` with `RealFileSystem`; there is no mock filesystem, by choice. Only `Selector` and `Editor` are mocked (`tests/selector_test.rs`, `tests/editor_test.rs`), plus a test-local `FakeSops` `CommandRunner` in `tests/sops_service_test.rs`, because real sops needs a key the test environment does not have.
- Error layering is strict and one-way: `DomainError → ApplicationError → InfraError → CliError`. NEVER let a lower layer depend on a higher one.
- Services are constructed in the `main.rs` command handlers, which inject their dependencies. NEVER introduce globals, `lazy_static` services, or hand-rolled singletons.
- The `# rsenv: parent.env` directive at the top of env files is the v1 wire format. It is locked for backward compatibility — do NOT change its syntax or parsing semantics.

## Strict Antipatterns
- NEVER run `cargo test` without `--test-threads=1`. Tests mutate real tempdirs and rely on per-test process state; parallel runs flake non-deterministically.
- NEVER read a full-suite result without `--no-fail-fast`: `cargo test` stops at the first failing test binary and silently skips the rest, so one environment-specific failure (e.g. `hook_test` in a sandbox that denies `.git/hooks`) hides every later suite.
- NEVER hand-edit `VERSION` or the `version =` line in `rsenv/Cargo.toml`. Use `make bump-*`; the three files MUST stay in sync (`make test` runs `--locked`, so a stale lockfile fails).
- NEVER commit a plaintext file that lives inside a vault's `guarded/` tree — `rsenv guard add` does NOT gitignore them, and the gitignores only cover SOPS name patterns (`*.env`, `*.envrc`, configured file names), so any other guarded name is visible to `git add`.

## Gitignore tiers
- `<base_dir>/.gitignore` holds the global SOPS patterns; `<vault>/.gitignore` holds ONLY the vault `.rsenv.toml`'s own items (no defaults, no global copies), and git stacks the two. Vault `!x` MUST become a git un-ignore `!*.x`: omitting it would not lift the parent rule. Keep tier 2 a pure function of the vault file, so a global config change never fans out to every vault.
- Local config is read ONLY from a discovered vault, never from the cwd: `sops --dir X` must not change behaviour depending on where it runs.
- Both tiers are built from config FILES only (`Settings::load_global_only` plus the vault file), never from `RSENV__*` env overrides: an env override changes what is encrypted, not what is ignored.
- `--global` runs apply each vault's OWN config (`sops_scopes` in `main.rs`, `VaultCommitService::for_vault`), and the global config to the rest. NEVER pass them the settings of the vault they start in: the pre-commit hook would miss secrets that only a vault config names.
- A plain `--dir` repo (outside `<base_dir>`) has no parent `.gitignore`, so it gets ALL global patterns. `sops encrypt --dir` syncs it first only if an rsenv-managed section already exists (opt-in); never create or touch a foreign `.gitignore` otherwise.

## Gotchas
- Dotfiles inside the vault are renamed on entry: `.envrc → dot.envrc`, `.gitignore → dot.gitignore`. Code that walks the vault or constructs vault paths must use the renamed form.
- Swap lock (sentinel) filenames embed the current hostname: `<file>@@<hostname>@@rsenv_active` (note the `@@` separators, and that `<file>` is the NEUTRALIZED name, e.g. `dot.claude`). The file is a small `SwapLock` (format version + `tree_hash` of the vault copy), never a content copy. Every lock-named entry outside a locked vault copy counts as a lock: one that does not parse (merge conflict, rsenv 7 content-copy sentinel, a payload file of that name) is an error, never "not swapped in". Tests that fabricate swap state must compute the same hostname and write `SwapLock::render()`.
- Swap-in COPIES: the vault copy stays in place while swapped in and is what the vault repo commits; `swap sync`, `swap out` and `vault commit` mirror the project back into it and refuse when its hash no longer matches the lock. Walkers over `swap/` must not descend into a locked vault copy and must skip `*@@rsenv_sync_new` / `*@@rsenv_sync_old`. Nested entries are never swapped in together, and every command that writes into `swap/` (`init`, `delete`) must call `refuse_nested`: inside a swapped-in entry the vault path is content of its locked copy. `swap out` renames the project copy to `<name>.rsenv_removing` before deleting it, so a failed delete can never leave a partial tree that the just-re-recorded lock accepts.
- A vault copy's *contents* are neutralized; a `*.rsenv_original` backup's contents are NOT. Anything mapping vault paths back to project paths must use `restore_path` and only in that direction — `neutralize_name` is not injective (`.foo` and a literal `dot.foo` both map to `dot.foo`).
- Encrypted files are content-addressed: `<name>.<sha256-prefix>.enc`. Re-encryption produces a NEW filename; the old one becomes stale and must be removed.
- `swap_in`/`swap_out` bump the vault `dot.envrc`'s **mtime** on purpose (`SwapService::notify_direnv`) — that is the only way a swap in one shell refreshes `RSENV_SWAPPED` in another. Never write its *bytes*: the content hash is baked into the `.enc` filename and into `direnv allow`.
- The `target/` directory under `rsenv/` is the only build output; nothing is generated at repo root.

## Domain glossary
- **Vault** — sentinel-identified directory outside the project (default `~/.rsenv/vaults/<name>-<id>/`) that holds env files, guarded secrets, and swap state.
- **Guard** — permanently move a file into the vault and leave a symlink in the project (reversible only via `guard restore`; `guard delete` destroys vault copy and link).
- **Swap** — temporarily replace a project file with a copy of its vault version; the original is backed up to `vault/swap/<rel>.rsenv_original`, edits flow back via `swap sync`.
- **Stale** (SOPS) — the plaintext's current SHA-256 no longer matches the hash baked into the encrypted filename.

## When in doubt
- `README.md` is the landing page: one demo, one overview diagram, three features (swap, guard, env). Details and all other diagrams belong in the wiki.
- `doc/demo*.gif` are recorded with `make demo`: `demo.gif` for the landing page, `demo-details.gif`, `demo-secrets.gif` and `demo-env.gif` for the wiki. The tapes and their setup are maintainer-local (`thoughts/docs/demo`, see `README.vhs.md` there); do NOT add tapes or MP4s to `doc/`. Re-record when the output of the shown commands changes.
- The SVGs in `doc/diagrams/` are generated: edit `doc/diagrams/build.py` and run it, never the SVGs. The wiki embeds them via `raw.githubusercontent.com/.../main/`, so a new diagram shows there only after merge.
- `CLAUDE.md` carries the project-specific style and TDD rules and points at the Rust styleguide.
- Feature-level documentation lives in the GitHub wiki (`rs-env.wiki`).
