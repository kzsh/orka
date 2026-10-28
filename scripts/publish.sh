#!/usr/bin/env bash
#
# Publish dist/ artifacts to GitHub releases on kzsh/orka.
#
# Without --release: uploads unversioned artifacts to a rolling "latest"
# GitHub release.  No versioned release entity is created and no git tag
# is applied.  Useful for pushing an updated binary without bumping the
# version.
#
# With --release: creates (or recreates) a versioned GitHub release with
# both versioned and unversioned artifacts, and tags the current commit in
# the local repo.  If the release already exists on GitHub it is deleted
# and recreated, and the local git tag is force-updated.  Refuses to run
# unless the working tree is clean and HEAD is the commit that changed the
# version in Cargo.toml, so the tag lands on the bump commit.
#
# Prerequisites:
#   - gh (GitHub CLI): https://cli.github.com
#   - gh auth login
#   - dist/ populated by scripts/build.sh
#
# Usage:
#   ./scripts/publish.sh             # rolling latest
#   ./scripts/publish.sh --release   # versioned release + git tag

set -euo pipefail

REPO="kzsh/orka"
DIST="${DIST:-dist}"
DO_RELEASE=false

for arg in "$@"; do
    case "$arg" in
        --release) DO_RELEASE=true ;;
        *) echo "error: unknown argument: $arg"; exit 1 ;;
    esac
done

command -v gh &>/dev/null || {
    echo "error: gh not found. Install from https://cli.github.com"
    exit 1
}

# Reads stdin so the same parse serves the working tree and git revisions.
cargo_version() { grep '^version' | head -1 | sed 's/.*"\(.*\)"/\1/'; }

VERSION="$(cargo_version < Cargo.toml)"
VERSION_TAG="v$VERSION"

if [[ "$DO_RELEASE" == true ]]; then
    if [[ -n "$(git status --porcelain)" ]]; then
        echo "error: working tree has uncommitted changes; commit or stash before --release."
        exit 1
    fi
    # A root commit has no parent to compare against and counts as the bump.
    if git rev-parse -q --verify HEAD~1 >/dev/null; then
        PREV_VERSION="$(git show HEAD~1:Cargo.toml | cargo_version)"
        if [[ "$PREV_VERSION" == "$VERSION" ]]; then
            echo "error: HEAD does not change the version in Cargo.toml (still $VERSION);"
            echo "       --release must run on the version-bump commit."
            exit 1
        fi
    fi
fi

mapfile -t unversioned < <(find "$DIST" -maxdepth 1 -name "orka-*" -not -name "orka-$VERSION-*" -type f | sort)

if [[ ${#unversioned[@]} -eq 0 ]]; then
    echo "error: no artifacts found in $DIST/. Run scripts/build.sh first."
    exit 1
fi

if [[ "$DO_RELEASE" == true ]]; then
    TAG="$VERSION_TAG"
    versioned=()
    for f in "${unversioned[@]}"; do
        base="$(basename "$f")"
        dest="$DIST/orka-$VERSION-${base#orka-}"  # orka-x86_64-... -> orka-0.0.1-x86_64-...
        cp "$f" "$dest"
        versioned+=("$dest")
    done
    artifacts=("${versioned[@]}" "${unversioned[@]}")
else
    TAG="latest"
    artifacts=("${unversioned[@]}")
fi

# install.sh refuses any release without this file. Bare filenames, so the
# entries match asset names as uploaded.
(
    cd "$DIST"
    for f in "${artifacts[@]}"; do basename "$f"; done | xargs sha256sum
) > "$DIST/SHA256SUMS"
artifacts+=("$DIST/SHA256SUMS")

echo "Tag:        $TAG"
echo "Repo:       $REPO"
echo "Artifacts:"
for f in "${artifacts[@]}"; do
    printf "  %s\n" "$(basename "$f")"
done
echo ""

if gh release view "$TAG" --repo "$REPO" &>/dev/null; then
    if [[ "$DO_RELEASE" == true ]]; then
        echo "$TAG already exists on $REPO — deleting and re-releasing."
    fi
    gh release delete "$TAG" --repo "$REPO" --cleanup-tag --yes
fi

gh release create "$TAG" \
    --repo "$REPO" \
    --title "$TAG" \
    --notes '' \
    "${artifacts[@]}"

if [[ "$DO_RELEASE" == true ]]; then
    if git rev-parse "$TAG" &>/dev/null; then
        git tag -f "$TAG"
        echo "Re-tagged local commit $(git rev-parse --short HEAD) as $TAG"
    else
        git tag "$TAG"
        echo "Tagged local commit $(git rev-parse --short HEAD) as $TAG"
    fi
fi

echo "Published: https://github.com/$REPO/releases/tag/$TAG"
