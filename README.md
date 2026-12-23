<p align="center">
  <img src="doc/logo.png" alt="rsenv logo" width="260">
</p>

<h3 align="center">Your private layer on top of any git repo</h3>

<p align="center">
  Your own version of committed files, your secrets and your env vars:<br>
  in place while you work, out of the project's history, encrypted and versioned in a repo of your own.
</p>

<p align="center">
  <a href="https://crates.io/crates/rsenv"><img src="https://img.shields.io/crates/v/rsenv.svg" alt="crates.io version"></a>
  <a href="https://github.com/sysid/rs-env/actions/workflows/test.yml"><img src="https://github.com/sysid/rs-env/actions/workflows/test.yml/badge.svg" alt="Test status"></a>
  <a href="https://opensource.org/licenses/BSD-3-Clause"><img src="https://img.shields.io/badge/License-BSD--3--Clause-blue.svg" alt="License: BSD-3-Clause"></a>
  <a href="https://this-week-in-rust.org/blog/2023/09/13/this-week-in-rust-512"><img src="https://img.shields.io/badge/This_Week_in_Rust-crate_of_the_week-orange.svg" alt="This Week in Rust: crate of the week"></a>
</p>

![Demo: swap in a personal compose.yml and notes, see the diff, swap out, git status is clean](doc/demo.gif)

## Sound familiar?

- You keep a patched `compose.yml` and hope you never commit it.
- Your notes, scripts and test data have no home, because the repo is not yours alone.
- Your `.env` files exist only on your laptop, in plaintext, without history or backup.

`rsenv` gives each project a **vault**: a private directory outside the repo that holds all of this
and lays it over your working directory when you need it.

![The working directory combines the team's files from the repo with your files from the vault](doc/diagrams/overview.svg)

## What it does for you

### Swap: your version in, the team's version back out

```bash
rsenv swap in compose.yml notes     # your files are in place, the originals are set aside
rsenv swap out                      # your edits are saved, the originals are back
```

Replace any committed file or directory with your own, or add ones the repo does not have. After
`swap out`, git sees the team's files exactly as they were.
[More on swap](https://github.com/sysid/rs-env/wiki/File-Swapping)

### Guard: secrets out of the repo, safe to back up

```bash
rsenv guard add .env                # moves to the vault, a symlink stays behind
rsenv vault commit -a --push        # encrypts, commits and pushes your vault
```

Your tools still find `.env` where they expect it. The vault goes to your own private git repo, with
the secrets encrypted by [SOPS](https://github.com/getsops/sops). If a guarded file would go in as
plaintext, the commit is refused. [More on guard](https://github.com/sysid/rs-env/wiki/Guarding-Secrets)

### Env: write each variable once

```bash
# rsenv: cloud.env
export LOG_LEVEL=error
```

With that first line, `prod.env` inherits everything from `cloud.env` and changes only what differs.
One command switches the project to another environment.
[More on env files](https://github.com/sysid/rs-env/wiki/Environment-Variables)

## Opinionated by design

`rsenv` is one way of working, not a toolbox. It fits if you are comfortable with these choices:

| Choice | What it means for you |
|---|---|
| **Built on [direnv](https://direnv.net)** | You `cd` into a project and its environment is loaded. The project's `.envrc` becomes a symlink into the vault, and everything connects through that link. |
| **One vault per project, outside the repo** | Your files live in `~/.rsenv`. Nobody else on the team needs `rsenv`. |
| **One private git repo for all vaults** | History, backup and moving to a new machine are plain git. |
| **Encryption with SOPS, using Age or GPG** | You bring your own key. No server, no account. |

It is **not** a fit if your team commits a shared `.envrc`, or if you cannot use direnv. It runs on
macOS and Linux.

## Try it in two minutes

```bash
brew install direnv sysid/rsenv/rsenv     # or install direnv, then: cargo install rsenv
```

[Hook direnv into your shell](https://direnv.net/docs/hook.html). Then take a project where you have
local changes in a committed file, here `compose.yml`:

```bash
rsenv vault init && direnv allow          # create the vault, link .envrc to it
echo .envrc >> .git/info/exclude          # hide the link from git, in this clone only

rsenv swap init compose.yml               # your version moves into the vault
git restore compose.yml                   # the team's version is back

rsenv swap in compose.yml                 # work with yours
rsenv swap out                            # back to the team's
```

Changed your mind? Swap out, then `rsenv vault reset` puts guarded files and a regular `.envrc` back.

**Next:** [Getting Started](https://github.com/sysid/rs-env/wiki/Getting-Started) takes the same project
through secrets, environments and an encrypted backup in ten minutes.

## Documentation

| | |
|---|---|
| **Learn** | [Getting Started](https://github.com/sysid/rs-env/wiki/Getting-Started) · [How It Works](https://github.com/sysid/rs-env/wiki/Core-Concepts) |
| **Use** | [Swap](https://github.com/sysid/rs-env/wiki/File-Swapping) · [Guard](https://github.com/sysid/rs-env/wiki/Guarding-Secrets) · [Env files](https://github.com/sysid/rs-env/wiki/Environment-Variables) · [Backup](https://github.com/sysid/rs-env/wiki/Backup-and-Recovery) |
| **Look up** | [Commands](https://github.com/sysid/rs-env/wiki/Command-Reference) · [Configuration](https://github.com/sysid/rs-env/wiki/Configuration) · [Troubleshooting](https://github.com/sysid/rs-env/wiki/Troubleshooting) |

Contributions are welcome, see [CONTRIBUTING.md](CONTRIBUTING.md). License: BSD-3-Clause.
