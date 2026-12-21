<img src="doc/logo.png" alt="rsenv logo" width="240">

[![License: BSD-3-Clause](https://img.shields.io/badge/License-BSD--3--Clause-blue.svg)](https://opensource.org/licenses/BSD-3-Clause)

# rsenv: private workspace for every project

[Crate of the week 512](https://this-week-in-rust.org/blog/2023/09/13/this-week-in-rust-512)

> Very opinionated solution to a common developer challenge.

Some things belong to a project but must never be committed with it: E.g. env vars, secrets, 
bespoke `docker-compose.yml`, personal notes. `rsenv` keeps them in a **vault** outside the repo,
versioned and encrypted, and connects it to the project with a single symlink. Think
[chezmoi](https://www.chezmoi.io), but for each project's private files instead of your home
directory's dotfiles.

![Project and vault: .envrc is a symlink to the vault's dot.envrc](doc/diagrams/vault-link.svg)

`rsenv vault init` creates the vault and turns `.envrc` into a symlink to it. That symlink is
the only trace in your repo; [direnv](https://direnv.net) loads it and exports `RSENV_VAULT`.

## What you get

| Need | rsenv | Command |
|---|---|---|
| Env vars without copy-paste | **Env hierarchy**: `prod.env` inherits from `cloud.env` inherits from `base.env` | `rsenv env build prod.env` |
| Secrets the project needs on disk | **Guard**: the file moves into the vault, a symlink stays | `rsenv guard add .env` |
| Local versions of committed files | **Swap**: put your variant in, the original back out | `rsenv swap in config.yml` |
| Safe backup and sharing | **SOPS encryption** plus a git repo for all vaults | `rsenv vault commit` |
| `git worktree` for parallel work | **Worktrees** borrow main's vault files | `rsenv worktree attach DIR` |

### Env hierarchy

A `# rsenv: parent.env` line makes an env file inherit its parent; the child wins.

![rsenv env build prod.env merges prod, cloud and base; the child wins](doc/diagrams/env-merge.svg)

`rsenv env envrc $RSENV_VAULT/envs/prod.env` writes the merged result into `.envrc`.

### Guard

![rsenv guard add moves the secret into the vault and leaves a symlink](doc/diagrams/guard.svg)

Git sees a symlink, never the secret.

### Swap

![Demo: a dev docker-compose.yml swapped in and out](doc/demo.gif)

![Swap in and swap out](doc/diagrams/swap-states.svg)

`swap in` puts a copy of your vault variant in place and parks the original; `swap out` saves
your edits back to the vault and restores the original, so `git status` stays clean. `swap sync`
saves your edits without swapping out, `swap diff` shows what you changed meanwhile, and
`swap log` shows the variant's history in the vault repo.

### Encrypt and back up

Vault files are SOPS-encrypted (GPG or Age); the plaintext's hash in the file name tells rsenv
which ciphertexts are stale, without needing your key:

![Content-addressed encryption: the plaintext hash is part of the .enc name](doc/diagrams/sops-hash.svg)

All vaults live in one git repo (`~/.rsenv`). `rsenv vault commit` encrypts before it commits,
and refuses plaintext secrets:

```bash
rsenv vault commit -a       # sync swapped-in files, encrypt, commit this project's vault
rsenv vault commit --global -a   # every vault, one commit each
```

![rsenv vault commit: sync, encrypt, stage, check, commit](doc/diagrams/encrypt-commit.svg)

Encryption covers the files whose names match the configured patterns (default `*.env`,
`*.envrc`); rsenv also writes those patterns into the vault repo's `.gitignore`, so their
plaintext never reaches git. Any other file is committed as it is: give a guarded secret a
pattern before you commit. Details:
[SOPS Encryption](https://github.com/sysid/rs-env/wiki/SOPS-Encryption).

### Git worktrees

A linked worktree uses main's vault instead of getting its own: `rsenv worktree attach` links
its `.envrc` and borrowed files to main. Commands that would corrupt the vault refuse to run
in a worktree.

## Quick start

```bash
brew install sysid/rsenv/rsenv                  # or: cargo install rsenv

cd myproject
rsenv vault init                                # vault + .envrc symlink
direnv allow                                    # now $RSENV_VAULT is set
rsenv env envrc $RSENV_VAULT/envs/local.env     # write the local env into .envrc
direnv allow                                    # load it
rsenv guard add .env                            # move a secret into the vault
rsenv info                                      # what rsenv manages here
```

## Documentation

[Getting Started](https://github.com/sysid/rs-env/wiki/Getting-Started) ·
[Concepts](https://github.com/sysid/rs-env/wiki/Core-Concepts) ·
[Commands](https://github.com/sysid/rs-env/wiki/Command-Reference) ·
[all pages](https://github.com/sysid/rs-env/wiki)

`rsenv --help` and `rsenv <command> --help` are the complete reference.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

BSD-3-Clause
