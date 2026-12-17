#!/usr/bin/env bats
# Black-box tests of the Makefile release targets.
#
# Each test runs `make <target>` in a throwaway repo built from the working-tree copies of the
# release files, with a local bare `origin` and fakes for `gh` and `cargo` first on PATH, so no
# test can push, release or publish for real.

bats_require_minimum_version 1.5.0

REPO_ROOT="$(cd "$BATS_TEST_DIRNAME/../.." && pwd)"

setup() {
    command -v bump-my-version >/dev/null || skip "bump-my-version not installed"

    WORK="$BATS_TEST_TMPDIR/work"
    ORIGIN="$BATS_TEST_TMPDIR/origin.git"
    CALLS="$BATS_TEST_TMPDIR/calls.log"
    FAKES="$BATS_TEST_TMPDIR/bin"
    : >"$CALLS"

    mkdir -p "$FAKES"
    for tool in gh cargo; do
        printf '#!/usr/bin/env bash\necho "%s $*" >>"%s"\n' "$tool" "$CALLS" >"$FAKES/$tool"
        chmod +x "$FAKES/$tool"
    done
    export PATH="$FAKES:$PATH"
    export GITHUB_TOKEN=dummy CARGO_REGISTRY_TOKEN=dummy

    git init -q --bare -b main "$ORIGIN"
    mkdir -p "$WORK/rsenv"
    cp "$REPO_ROOT/Makefile" "$REPO_ROOT/.bumpversion.toml" "$REPO_ROOT/VERSION" "$WORK/"
    cp "$REPO_ROOT/rsenv/Cargo.toml" "$REPO_ROOT/rsenv/Cargo.lock" "$WORK/rsenv/"
    cd "$WORK" || return
    # No template: nothing lands in .git/hooks (sandboxes may deny writing there).
    git init -q --template= -b main
    git config user.name test
    git config user.email test@example.invalid
    git config commit.gpgSign false
    git config tag.gpgSign false
    git config core.hooksPath "$BATS_TEST_TMPDIR/no-hooks"
    git remote add origin "$ORIGIN"
}

# Rewrite the copied version files from the working tree's version to $1, commit, push.
start_at() {
    local current
    current="$(cat VERSION)"
    echo "$1" >VERSION
    perl -pi -e "s/^current_version = \"\\Q$current\\E\"/current_version = \"$1\"/" .bumpversion.toml
    perl -pi -e "s/^version = \"\\Q$current\\E\"/version = \"$1\"/" rsenv/Cargo.toml
    perl -0pi -e "s/name = \"rsenv\"\nversion = \"\\Q$current\\E\"/name = \"rsenv\"\nversion = \"$1\"/" \
        rsenv/Cargo.lock
    git add -A .
    git commit -q -m start
    git push -q -u origin main 2>/dev/null
    START_HEAD="$(git rev-parse HEAD)"
}

assert_version_everywhere() {
    [ "$(cat VERSION)" = "$1" ]
    grep -qx "current_version = \"$1\"" .bumpversion.toml
    grep -qx "version = \"$1\"" rsenv/Cargo.toml
    grep -A1 -x 'name = "rsenv"' rsenv/Cargo.lock | grep -qx "version = \"$1\""
}

assert_one_bump_commit_and_tag_pushed() {
    [ "$(git rev-list --count "$START_HEAD"..HEAD)" -eq 1 ]
    [ "$(git ls-remote "$ORIGIN" refs/heads/main | cut -f1)" = "$(git rev-parse HEAD)" ]
    git ls-remote --tags "$ORIGIN" | grep -q "refs/tags/v$1$"
}

assert_nothing_changed() {
    [ "$(cat VERSION)" = "$1" ]
    [ "$(git rev-parse HEAD)" = "$START_HEAD" ]
    [ -z "$(git tag)" ]
    [ -z "$(git ls-remote --tags "$ORIGIN")" ]
    [ ! -s "$CALLS" ]
    git diff --quiet
}

# --- harness -----------------------------------------------------------------------------------

@test "harness: gh and cargo resolve to the fakes, origin is the local bare repo" {
    [ "$(command -v gh)" = "$FAKES/gh" ]
    [ "$(command -v cargo)" = "$FAKES/cargo" ]
    [ "$(git remote get-url origin)" = "$ORIGIN" ]
}

# --- final releases ----------------------------------------------------------------------------

@test "bump-patch: 7.1.1 becomes 7.1.2, released as latest" {
    start_at 7.1.1
    run make -s bump-patch
    [ "$status" -eq 0 ]
    assert_version_everywhere 7.1.2
    assert_one_bump_commit_and_tag_pushed 7.1.2
    grep -qx "gh release create v7.1.2 --generate-notes --latest" "$CALLS"
}

@test "bump-minor: 7.1.1 becomes 7.2.0, released as latest" {
    start_at 7.1.1
    run make -s bump-minor
    [ "$status" -eq 0 ]
    assert_version_everywhere 7.2.0
    assert_one_bump_commit_and_tag_pushed 7.2.0
    grep -qx "gh release create v7.2.0 --generate-notes --latest" "$CALLS"
}

@test "bump-major: 7.1.1 becomes 8.0.0, released as latest" {
    start_at 7.1.1
    run make -s bump-major
    [ "$status" -eq 0 ]
    assert_version_everywhere 8.0.0
    assert_one_bump_commit_and_tag_pushed 8.0.0
    grep -qx "gh release create v8.0.0 --generate-notes --latest" "$CALLS"
}

# --- release candidates ------------------------------------------------------------------------

@test "rc-patch: 7.1.1 becomes 7.1.2-rc.1, released as pre-release" {
    start_at 7.1.1
    run make -s rc-patch
    [ "$status" -eq 0 ]
    assert_version_everywhere 7.1.2-rc.1
    assert_one_bump_commit_and_tag_pushed 7.1.2-rc.1
    grep -qx "gh release create v7.1.2-rc.1 --generate-notes --prerelease" "$CALLS"
}

@test "rc-minor: 7.1.1 becomes 7.2.0-rc.1, released as pre-release" {
    start_at 7.1.1
    run make -s rc-minor
    [ "$status" -eq 0 ]
    assert_version_everywhere 7.2.0-rc.1
    assert_one_bump_commit_and_tag_pushed 7.2.0-rc.1
    grep -qx "gh release create v7.2.0-rc.1 --generate-notes --prerelease" "$CALLS"
}

@test "rc-major: 7.1.1 becomes 8.0.0-rc.1, released as pre-release" {
    start_at 7.1.1
    run make -s rc-major
    [ "$status" -eq 0 ]
    assert_version_everywhere 8.0.0-rc.1
    assert_one_bump_commit_and_tag_pushed 8.0.0-rc.1
    grep -qx "gh release create v8.0.0-rc.1 --generate-notes --prerelease" "$CALLS"
}

@test "bump-rc: 7.2.0-rc.1 becomes 7.2.0-rc.2, released as pre-release" {
    start_at 7.2.0-rc.1
    run make -s bump-rc
    [ "$status" -eq 0 ]
    assert_version_everywhere 7.2.0-rc.2
    assert_one_bump_commit_and_tag_pushed 7.2.0-rc.2
    grep -qx "gh release create v7.2.0-rc.2 --generate-notes --prerelease" "$CALLS"
}

@test "release: 7.2.0-rc.2 becomes 7.2.0, released as latest" {
    start_at 7.2.0-rc.2
    run make -s release
    [ "$status" -eq 0 ]
    assert_version_everywhere 7.2.0
    assert_one_bump_commit_and_tag_pushed 7.2.0
    grep -qx "gh release create v7.2.0 --generate-notes --latest" "$CALLS"
}

# --- create-release: the pre-release flag is what keeps the Homebrew tap on the last final -----

@test "create-release: an RC is created as pre-release and never marked latest" {
    start_at 7.2.0-rc.1
    run make -s create-release
    [ "$status" -eq 0 ]
    grep -qx "gh release create v7.2.0-rc.1 --generate-notes --prerelease" "$CALLS"
    run grep -q -- --latest "$CALLS"
    [ "$status" -ne 0 ]
}

@test "create-release: a final version is marked latest and not pre-release" {
    start_at 7.2.0
    run make -s create-release
    [ "$status" -eq 0 ]
    grep -qx "gh release create v7.2.0 --generate-notes --latest" "$CALLS"
    run grep -q -- --prerelease "$CALLS"
    [ "$status" -ne 0 ]
}

# --- guards: a refused target changes nothing --------------------------------------------------

@test "bump-patch|minor|major and rc-patch|minor|major refuse an RC and point to bump-rc and release" {
    start_at 7.2.0-rc.1
    for target in bump-patch bump-minor bump-major rc-patch rc-minor rc-major; do
        run --separate-stderr make -s "$target"
        [ "$status" -ne 0 ]
        [[ "$stderr" == *"make bump-rc"* ]]
        [[ "$stderr" == *"make release"* ]]
        assert_nothing_changed 7.2.0-rc.1
    done
}

@test "bump-rc refuses a final version and points to rc-patch|minor|major" {
    start_at 7.1.1
    run --separate-stderr make -s bump-rc
    [ "$status" -ne 0 ]
    [[ "$stderr" == *"make rc-patch|minor|major"* ]]
    assert_nothing_changed 7.1.1
}

@test "release refuses a final version and points to bump-patch|minor|major" {
    start_at 7.1.1
    run --separate-stderr make -s release
    [ "$status" -ne 0 ]
    [[ "$stderr" == *"make bump-patch|minor|major"* ]]
    assert_nothing_changed 7.1.1
}

# --- crates.io: a published version is permanent, so RCs never go there ------------------------

@test "upload refuses an RC before cargo runs" {
    start_at 7.2.0-rc.1
    run --separate-stderr make -s upload
    [ "$status" -ne 0 ]
    [[ "$stderr" == *"not published to crates.io"* ]]
    [ ! -s "$CALLS" ]
}

@test "upload publishes a final version" {
    start_at 7.2.0
    run make -s upload
    [ "$status" -eq 0 ]
    grep -qx "cargo publish" "$CALLS"
}
