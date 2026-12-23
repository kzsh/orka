#!/usr/bin/env bash
#
# Publish dist/ artifacts as a versioned GitHub release on kzsh/orka, with
# the version taken from Cargo.toml.
#
# Each release carries every binary under a versioned and an unversioned
# name, plus SHA256SUMS; install.sh and the README fetch the unversioned
# names through GitHub's releases/latest/download redirect.  The release is
# marked Latest only when its version is the highest stable one published,
# so a patch to an older line does not take over default installs.
# Versions with a pre-release suffix (0.2.0-rc1) are published as GitHub
# pre-releases and never marked Latest.
#
# Stable releases are immutable: if the release already exists the script
# exits without uploading.  Pre-releases (a '-suffix' version, e.g.
# 0.4.0-rc1) are replaceable: re-running the script re-uploads the assets
# to the existing release and moves its tag to HEAD, so an rc can be
# iterated without a version bump.  The script refuses to run unless the
# working tree is clean; for a new version, the version must have been
# introduced somewhere in the branch's history.  It tags HEAD locally and
# on GitHub, so HEAD must already be pushed.
#
# Prerequisites:
#   - gh (GitHub CLI): https://cli.github.com
#   - gh auth login
#   - dist/ populated by scripts/build.sh
#
# Usage:
#   ./scripts/publish.sh

set -euo pipefail

REPO="kzsh/orka"
DIST="${DIST:-dist}"

if [[ $# -gt 0 ]]; then
    echo "error: unknown argument: $1"
    exit 1
fi

command -v gh &>/dev/null || {
    echo "error: gh not found. Install from https://cli.github.com"
    exit 1
}

# Reads stdin so the same parse serves the working tree and git revisions.
cargo_version() { grep '^version' | head -1 | sed 's/.*"\(.*\)"/\1/'; }

VERSION="$(cargo_version < Cargo.toml)"
TAG="v$VERSION"

# Pre-releases are replaceable; stable releases are immutable.
if [[ "$VERSION" == *-* ]]; then
    replace=1
else
    replace=0
fi

if [[ -n "$(git status --porcelain)" ]]; then
    echo "error: working tree has uncommitted changes; commit or stash before publishing."
    exit 1
fi

release_exists=0
if gh release view "$TAG" --repo "$REPO" &>/dev/null; then
    release_exists=1
fi

if [[ $replace -eq 1 && $release_exists -eq 1 ]]; then
    # Replace mode: re-uploading an existing pre-release.  The version is
    # unchanged by design, so the bump check below does not apply.
    :
elif [[ $replace -eq 0 && $release_exists -eq 1 ]]; then
    echo "$TAG already exists on $REPO; bump the version to publish. Nothing uploaded."
    exit 0
else
    # The version must have been introduced somewhere in this branch's
    # history.  Publishing immediately after the bump commit is the
    # convention, but tooling or doc commits between bump and publish are
    # harmless: the artifacts still carry this version.
    if git rev-parse -q --verify HEAD~1 >/dev/null; then
        introduced=0
        for c in $(git rev-list HEAD -- Cargo.toml); do
            if [[ "$(git show "$c:Cargo.toml" | cargo_version)" != "$VERSION" ]]; then
                introduced=1
                break
            fi
        done
        if [[ $introduced -eq 0 ]]; then
            echo "error: no commit in this branch's history introduced version $VERSION;"
            echo "       bump Cargo.toml and commit before publishing."
            exit 1
        fi
    fi
    # Checked before upload so a stale local tag cannot leave a published
    # release with no matching tag.
    if git rev-parse -q --verify "refs/tags/$TAG" >/dev/null &&
        [[ "$(git rev-parse "$TAG^{commit}")" != "$(git rev-parse HEAD)" ]]; then
        echo "error: local tag $TAG exists on another commit; delete it or bump the version."
        exit 1
    fi
fi

mapfile -t unversioned < <(find "$DIST" -maxdepth 1 -name "orka-*" -not -name "orka-$VERSION-*" -type f | sort)

if [[ ${#unversioned[@]} -eq 0 ]]; then
    echo "error: no artifacts found in $DIST/. Run scripts/build.sh first."
    exit 1
fi

versioned=()
for f in "${unversioned[@]}"; do
    base="$(basename "$f")"
    dest="$DIST/orka-$VERSION-${base#orka-}"  # orka-x86_64-... -> orka-0.0.1-x86_64-...
    cp "$f" "$dest"
    versioned+=("$dest")
done
artifacts=("${versioned[@]}" "${unversioned[@]}")

# install.sh refuses any release without this file. Bare filenames, so the
# entries match asset names as uploaded.
(
    cd "$DIST"
    for f in "${artifacts[@]}"; do basename "$f"; done | xargs sha256sum
) > "$DIST/SHA256SUMS"
artifacts+=("$DIST/SHA256SUMS")

# GitHub marks the newest release Latest by default, whatever its version.
# sort -V orders x.y.z correctly but places 1.0.0-rc1 after 1.0.0, so only
# suffix-free versions take part in the comparison.
if [[ "$VERSION" == *-* ]]; then
    release_flags=(--prerelease --latest=false)
else
    highest="$(
        {
            gh release list --repo "$REPO" --limit 1000 \
                --exclude-drafts --exclude-pre-releases \
                --json tagName -q '.[].tagName'
            echo "$TAG"
        } | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | sort -V | tail -1
    )"
    if [[ "$highest" == "$TAG" ]]; then
        release_flags=(--latest)
    else
        release_flags=(--latest=false)
    fi
fi

echo "Tag:        $TAG"
echo "Repo:       $REPO"
echo "Flags:      ${release_flags[*]}"
echo "Artifacts:"
for f in "${artifacts[@]}"; do
    printf "  %s\n" "$(basename "$f")"
done
echo ""

HEAD_SHA="$(git rev-parse HEAD)"

if [[ $replace -eq 1 && $release_exists -eq 1 ]]; then
    # Replace mode: overwrite the existing pre-release's assets.  SHA256SUMS
    # is part of the artifact list, so sums and binaries stay consistent.
    gh release upload "$TAG" --repo "$REPO" --clobber "${artifacts[@]}"

    # Move the tag to HEAD when the republish carries new commits.  A
    # lightweight tag on GitHub is a ref straight to the commit; the PATCH
    # fails if HEAD is not pushed, the same precondition as the first
    # publish.
    remote_sha="$(gh api "repos/$REPO/git/ref/tags/$TAG" --jq .object.sha 2>/dev/null || true)"
    if [[ -n "$remote_sha" && "$remote_sha" != "$HEAD_SHA" ]]; then
        gh api -X PATCH "repos/$REPO/git/ref/tags/$TAG" -f sha="$HEAD_SHA" >/dev/null
        gh release edit "$TAG" --repo "$REPO" --target "$HEAD_SHA" >/dev/null
    fi

    git tag -f "$TAG" >/dev/null
    echo "Replaced assets of pre-release $TAG on $REPO"
else
    # Without --target, gh creates a missing tag from the default branch tip
    # instead of HEAD.
    gh release create "$TAG" \
        --repo "$REPO" \
        --target "$HEAD_SHA" \
        --title "$TAG" \
        --notes '' \
        "${release_flags[@]}" \
        "${artifacts[@]}"

    if ! git rev-parse -q --verify "refs/tags/$TAG" >/dev/null; then
        git tag "$TAG"
    fi
    echo "Tagged local commit $(git rev-parse --short HEAD) as $TAG"
fi

echo "Published: https://github.com/$REPO/releases/tag/$TAG"
