.DEFAULT_GOAL := help

# Configuration
PREFIX ?= /usr/local
BINPREFIX ?= $(PREFIX)/bin
SHELL = bash
.ONESHELL:
# With .ONESHELL (GNU make >= 3.82, e.g. on CI) a recipe is one bash script: without -e a
# failed line does not stop it, e.g. a rejected push would still create the release.
# make 3.81 (macOS) ignores both .ONESHELL and .SHELLFLAGS and stops after a failed line anyway.
.SHELLFLAGS := -e -o pipefail -c

VERSION       = $(shell cat VERSION)

# Paths
app_root := $(CURDIR)
pkg_src = $(app_root)/rsenv
BINARY = rsenv

################################################################################
# Development                                                                  #
################################################################################

.PHONY: test
test:  ## Run all tests (single-threaded, required; reports every failing suite)
	cd $(pkg_src) && cargo test --locked --no-fail-fast -- --test-threads=1

.PHONY: test-release
test-release:  ## Test the release targets (bats; fake gh/cargo, local origin)
	bats scripts/test/release.bats

.PHONY: test-verbose
test-verbose:  ## Run tests with debug logging
	cd $(pkg_src) && RUST_LOG=DEBUG cargo test -- --test-threads=1 --nocapture

# NOTE: recipes must be single logical lines (\-continued). The .ONESHELL above is
# silently ignored by the GNU make 3.81 that macOS ships (needs >= 3.82).
#
# Not covered by `make test`: skim drives the terminal directly, so the selector has
# no automated test. Run this after touching SkimSelector or bumping the skim crate.
.PHONY: test-skim
test-skim: build-debug  ## Interactive smoke test of the skim selector (needs a TTY)
	@test -t 0 || { echo "-E- test-skim is interactive: run it from a terminal, not a pipe or CI."; exit 1; }
	@d=$$(mktemp -d); \
	trap 'rm -rf "$$d"' EXIT; \
	printf '# rsenv:\nexport BASE=1\n'              > "$$d/base.env"; \
	printf '# rsenv: base.env\nexport STAGE=dev\n'  > "$$d/dev.env"; \
	printf '# rsenv: base.env\nexport STAGE=prod\n' > "$$d/prod.env"; \
	echo "-M- Fixture: $$d  (dev.env and prod.env both inherit base.env)"; \
	echo "-M- Expect a 3-entry picker. Type to filter, Enter to pick, Esc to abort."; \
	echo "-M-   pick dev.env -> prints BASE=1 and STAGE=dev"; \
	echo "-M-   Esc          -> no output, exit 0"; \
	echo; \
	$(pkg_src)/target/debug/$(BINARY) env select "$$d"

# The sources live in thoughts/, which is not part of the public repo: only the GIFs are.
# A GIF reaches doc/ only if its transcript names neither this user nor this machine.
DEMOS ?= demo demo-details demo-secrets demo-env
demo_src = thoughts/docs/demo

.PHONY: demo
demo: build  ## Record the demos (vhs), check them for leaks, copy the GIFs to doc/
	@for d in $(DEMOS); do \
		vhs $(demo_src)/$$d.tape || exit 1; \
		test -s $(demo_src)/$$d.txt || { echo "-E- no transcript for $$d, cannot check for leaks"; exit 1; }; \
		if grep -n -i -F -e "$$(id -un)" -e "$$(hostname -s)" -e /Users/ $(demo_src)/$$d.txt; then \
			echo "-E- $$d shows local data, GIF not copied"; exit 1; \
		fi; \
		cp $(demo_src)/$$d.gif doc/$$d.gif || exit 1; \
		echo "-M- doc/$$d.gif"; \
	done

.PHONY: watch
watch:  ## Run tests on file changes (requires cargo-watch)
	cd $(pkg_src) && cargo watch -x 'test -- --test-threads=1'

.PHONY: format
format:  ## Format code
	cd $(pkg_src) && cargo fmt

.PHONY: lint
lint:  ## Lint and auto-fix
	cd $(pkg_src) && cargo clippy --fix --allow-dirty --allow-staged
	cd $(pkg_src) && cargo fix --lib -p rsenv --tests --allow-dirty --allow-staged

.PHONY: check
check:  ## Quick compile check (no codegen)
	cd $(pkg_src) && cargo check

.PHONY: doc
doc:  ## Generate and open documentation
	cd $(pkg_src) && cargo doc --open

################################################################################
# Building                                                                     #
################################################################################

.PHONY: build
build:  ## Build release version
	cd $(pkg_src) && cargo build --release

.PHONY: build-debug
build-debug:  ## Build debug version
	cd $(pkg_src) && cargo build

.PHONY: all
all: clean build install  ## Clean, build release, and install

.PHONY: all-debug
all-debug: clean build-debug install-debug  ## Clean, build debug, and install

################################################################################
# Installation                                                                 #
################################################################################

# macOS requires re-signing after copy (adhoc signature becomes invalid)
define install_binary
	@echo "-M- Installing $(BINARY) v$(VERSION) from $(1)"
	cp -f $(1) ~/bin/$(BINARY)$(VERSION)
	codesign --force --sign - ~/bin/$(BINARY)$(VERSION)
	ln -sf ~/bin/$(BINARY)$(VERSION) ~/bin/$(BINARY)
	~/bin/$(BINARY) completion bash > ~/.bash_completions/$(BINARY) 2>/dev/null || true
endef

.PHONY: install
install: uninstall  ## Install release binary to ~/bin
	$(call install_binary,$(pkg_src)/target/release/$(BINARY))

.PHONY: install-debug
install-debug: uninstall  ## Install debug binary to ~/bin
	$(call install_binary,$(pkg_src)/target/debug/$(BINARY))

.PHONY: uninstall
uninstall:  ## Remove installed binary
	@rm -f ~/bin/$(BINARY) ~/bin/$(BINARY)[0-9]* ~/.bash_completions/$(BINARY)

################################################################################
# Release                                                                      #
################################################################################

# Versions are X.Y.Z or X.Y.Z-rc.N. One rule decides "RC or final": VERSION contains "-".
# An RC's GitHub release is a pre-release; homebrew.yml skips pre-releases, so the tap stays on
# the last final. The RC path is opt-in. Each target below opens a release PR; make release
# publishes it after the merge.
#
#   make bump-patch|minor|major   7.1.1      -> 7.1.2
#   make rc-patch|minor|major     7.1.1      -> 7.1.2-rc.1
#   make bump-rc                  7.1.2-rc.1 -> 7.1.2-rc.2
#   make bump-final               7.1.2-rc.2 -> 7.1.2
#
# Same process as in bkmr. Tests: scripts/test/release.bats (make test-release).
IS_RC = $(findstring -,$(VERSION))

# gh and cargo read their tokens from the keychain. An exported token would take precedence (gh)
# and is readable by every process started from that shell, so it is not passed on.
unexport GITHUB_TOKEN GH_TOKEN CARGO_REGISTRY_TOKEN

# The version each target moves to. "=": evaluated after update-main has pulled VERSION.
bump-major bump-minor bump-patch: NEW = $(shell bump-my-version show --increment $(@:bump-%=%) new_version)
rc-major rc-minor rc-patch:       NEW = $(shell bump-my-version show --increment $(@:rc-%=%) new_version)-rc.1
bump-rc:                          NEW = $(shell bump-my-version show --increment rc new_version)
bump-final:                       NEW = $(firstword $(subst -, ,$(VERSION)))

.PHONY: bump-major bump-minor bump-patch rc-major rc-minor rc-patch bump-rc bump-final
bump-major:  ## open a release PR for X+1.0.0
bump-minor:  ## open a release PR for X.Y+1.0
bump-patch:  ## open a release PR for X.Y.Z+1
rc-major:  ## open a release PR for candidate X+1.0.0-rc.1
rc-minor:  ## open a release PR for candidate X.Y+1.0-rc.1
rc-patch:  ## open a release PR for candidate X.Y.Z+1-rc.1
bump-rc:  ## open a release PR for the next candidate X.Y.Z-rc.N+1
bump-final:  ## open a release PR that turns candidate X.Y.Z-rc.N into X.Y.Z

bump-major bump-minor bump-patch rc-major rc-minor rc-patch: update-main require-final
bump-rc bump-final: update-main require-rc
bump-rc: final_hint = start a release candidate with 'make rc-patch|rc-minor|rc-major'.
bump-final: final_hint = no candidate to finish; use 'make bump-patch|bump-minor|bump-major'.

# Never push a tag here: the version is not merged yet. make release tags it after the merge.
# The PR description is the release notes GitHub would generate now, to show what is about to ship.
# The bump commit itself has no body, and the diff shows only the version.
bump-major bump-minor bump-patch rc-major rc-minor rc-patch bump-rc bump-final:
	git switch -c "release/v$(NEW)"
	bump-my-version bump --commit --no-tag --new-version "$(NEW)"
	git push -u origin HEAD
	notes="$$(gh api "repos/{owner}/{repo}/releases/generate-notes" \
		-f tag_name="v$(NEW)" -f target_commitish=main --jq .body)" && \
	gh pr create --base main --fill --body "$$notes"

.PHONY: update-main
update-main:
	@git diff --quiet HEAD || { echo "commit or stash your changes first" >&2; exit 1; }
	git switch main
	git pull --ff-only

# Tag the merge commit of the release PR, not HEAD: another PR may have been merged after the
# bump, and its changes belong in the next release.
# Tag only after a green Test run: the GitHub release moves the Homebrew tap, and users who have
# upgraded by then cannot be called back.
# SKIP_CHECK=1 is for a red or waiting run that says nothing about the code, e.g. GitHub had no
# macOS runner. The merged PR stays mandatory.
.PHONY: release
release: update-main  ## after the merge: tag the PR's merge commit (SKIP_CHECK=1: even if Test is not green)
	@v="v$(VERSION)"; \
	sha="$$(gh pr view "release/$$v" --json mergeCommit --jq '.mergeCommit.oid // empty')"; \
	test -n "$$sha" || { echo "release/$$v is not merged" >&2; exit 1; }; \
	run="$$(gh run list --workflow test.yml --commit "$$sha" --event push --limit 1 \
		--json conclusion,url \
		--jq '.[] | (if .conclusion == "" then "pending" else .conclusion end) + " " + .url')"; \
	if test "$${run%% *}" != success; then \
		echo "Test on $$sha is not green: $${run:-no run found}" >&2; \
		test "$(SKIP_CHECK)" = 1 || { \
			echo "no macOS runner? re-run it, or: make release SKIP_CHECK=1" >&2; exit 1; }; \
		echo "SKIP_CHECK=1: releasing $$v anyway" >&2; \
	fi; \
	gh release create "$$v" --target "$$sha" --generate-notes $(if $(IS_RC),--prerelease,--latest)

# Guards, as prerequisites so they stop make before anything changes. A bump-* on an RC would
# silently abandon it (7.2.0-rc.1 -> 7.2.1); bump-rc on a final version would make 7.1.1-rc.1.
# rc_hint and final_hint say what to do instead. upload, bump-rc and bump-final set their own as
# target-specific variables, which the guard inherits as their prerequisite.
rc_hint = use 'make bump-rc' for the next candidate or 'make bump-final' to finish it.

.PHONY: require-final
require-final:
	@if [ -n "$(IS_RC)" ]; then \
		echo "VERSION $(VERSION) is a release candidate: $(rc_hint)" >&2; \
		exit 1; \
	fi

.PHONY: require-rc
require-rc:
	@if [ -z "$(IS_RC)" ]; then \
		echo "VERSION $(VERSION) is final: $(final_hint)" >&2; \
		exit 1; \
	fi

.PHONY: upload
# A crates.io version is permanent (yank only), so release candidates stay off it, and only the
# tagged commit is published: main may be ahead of it.
upload: rc_hint = release candidates are not published to crates.io; upload the final version after 'make bump-final'.
upload: require-final  ## Publish to crates.io
	git fetch --tags origin
	@test "$$(git rev-parse HEAD)" = "$$(git rev-parse "v$(VERSION)^{commit}")" || { \
		echo "HEAD is not v$(VERSION): git switch --detach v$(VERSION)" >&2; exit 1; }
	cd $(pkg_src) && cargo publish --locked

################################################################################
# Clean                                                                        #
################################################################################

.PHONY: clean
clean:  ## Clean build artifacts
	cd $(pkg_src) && cargo clean

################################################################################
# Help                                                                         #
################################################################################

define PRINT_HELP_PYSCRIPT
import re, sys

for line in sys.stdin:
	match = re.match(r'^([%a-zA-Z0-9_-]+):.*?## (.*)$$', line)
	if match:
		target, help = match.groups()
		if target != "dummy":
			print("\033[36m%-20s\033[0m %s" % (target, help))
endef
export PRINT_HELP_PYSCRIPT

.PHONY: help
help:
	@python -c "$$PRINT_HELP_PYSCRIPT" < $(MAKEFILE_LIST)


.PHONY: debug
debug:  ## Show Makefile variables
	@echo "VERSION:  $(VERSION)"
	@echo "app_root: $(app_root)"
	@echo "pkg_src:  $(pkg_src)"
	@echo "BINARY:   $(BINARY)"
