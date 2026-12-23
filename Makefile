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

.PHONY: check-github-token
check-github-token:
	@test -n "$$GITHUB_TOKEN" || { echo "Error: GITHUB_TOKEN not set"; exit 1; }
	@echo "GITHUB_TOKEN is set"

# Versions are X.Y.Z or X.Y.Z-rc.N. One rule decides "RC or final": VERSION contains "-".
# An RC's GitHub release is a pre-release; homebrew.yml skips pre-releases, so the tap stays on
# the last final. The RC path is opt-in: without it a release is one bump-* call, as before.
#
#   make bump-patch|minor|major   7.1.1      -> 7.1.2        latest
#   make rc-patch|minor|major     7.1.1      -> 7.1.2-rc.1   pre-release
#   make bump-rc                  7.1.2-rc.1 -> 7.1.2-rc.2   pre-release
#   make release                  7.1.2-rc.2 -> 7.1.2        latest
#
# Tests: scripts/test/release.bats (make test-release).
IS_RC = $(findstring -,$(VERSION))

# Guards run before bump-my-version, so a refusal changes nothing. $(1): hint on stderr.
define require_final
	@test -z "$(IS_RC)" || { echo "Error: $(VERSION) is a release candidate: $(1)" >&2; exit 1; }
endef

define require_rc
	@test -n "$(IS_RC)" || { echo "Error: $(VERSION) is final: $(1)" >&2; exit 1; }
endef

# One bump commit and tag, push, GitHub release. $(1): bump-my-version arguments.
define bump_and_release
	bump-my-version bump --commit --tag $(1)
	git push && git push --tags
	@$(MAKE) create-release
endef

NOT_ON_RC = use 'make bump-rc' or 'make release'

# Next final version for increment $(1), plus -rc.1.
rc_version = $$(bump-my-version show --increment $(1) new_version)-rc.1

.PHONY: bump-major
bump-major: check-github-token  ## Bump major version (7.1.1 -> 8.0.0), tag, push, release as latest
	$(call require_final,$(NOT_ON_RC))
	$(call bump_and_release,major)

.PHONY: bump-minor
bump-minor: check-github-token  ## Bump minor version (7.1.1 -> 7.2.0), tag, push, release as latest
	$(call require_final,$(NOT_ON_RC))
	$(call bump_and_release,minor)

.PHONY: bump-patch
bump-patch: check-github-token  ## Bump patch version (7.1.1 -> 7.1.2), tag, push, release as latest
	$(call require_final,$(NOT_ON_RC))
	$(call bump_and_release,patch)

.PHONY: rc-major
rc-major: check-github-token  ## Start a major RC (7.1.1 -> 8.0.0-rc.1), pre-release
	$(call require_final,$(NOT_ON_RC))
	$(call bump_and_release,--new-version $(call rc_version,major))

.PHONY: rc-minor
rc-minor: check-github-token  ## Start a minor RC (7.1.1 -> 7.2.0-rc.1), pre-release
	$(call require_final,$(NOT_ON_RC))
	$(call bump_and_release,--new-version $(call rc_version,minor))

.PHONY: rc-patch
rc-patch: check-github-token  ## Start a patch RC (7.1.1 -> 7.1.2-rc.1), pre-release
	$(call require_final,$(NOT_ON_RC))
	$(call bump_and_release,--new-version $(call rc_version,patch))

.PHONY: bump-rc
bump-rc: check-github-token  ## Next RC (7.1.2-rc.1 -> 7.1.2-rc.2), pre-release
	$(call require_rc,use 'make rc-patch|minor|major' to start a release candidate)
	$(call bump_and_release,rc)

.PHONY: release
release: check-github-token  ## Release the RC as final (7.1.2-rc.2 -> 7.1.2), latest
	$(call require_rc,use 'make bump-patch|minor|major' for a release without RC)
	$(call bump_and_release,--new-version $(firstword $(subst -, ,$(VERSION))))

.PHONY: create-release
create-release: check-github-token  ## Create GitHub release: pre-release for an RC, else latest
	@command -v gh >/dev/null || { echo "gh CLI not installed"; exit 1; }
	@gh release create "v$(VERSION)" --generate-notes $(if $(IS_RC),--prerelease,--latest)

.PHONY: upload
upload:  ## Publish to crates.io (final versions only)
	$(call require_final,RCs are not published to crates.io)
	@test -n "$$CARGO_REGISTRY_TOKEN" || { echo "Error: CARGO_REGISTRY_TOKEN not set"; exit 1; }
	cd $(pkg_src) && cargo publish

.PHONY: fix-version
fix-version: check-github-token  ## fix-version of Cargo.toml, re-connect with HEAD
	git add rsenv/Cargo.lock
	git commit --amend --no-edit
	git tag -f "v$(VERSION)"
	git push --force-with-lease
	git push --tags --force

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
