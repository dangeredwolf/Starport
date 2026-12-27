# What it takes to publish any of the apps. For their release.sh, which says what $repo, $bucket, $version and
# $notes are.

fail() {
    echo "error: $*" >&2
    exit 1
}

step() { echo "==> $*"; }

# Whether everybody can see what was built from the commit $1, and we can upload it.
check_access() {
    git fetch -q origin
    git merge-base --is-ancestor "$1" origin/main || fail "push what you have built to main first"
    # Better now than when half of it is done.
    wrangler r2 bucket domain list "$bucket" >/dev/null ||
        fail "wrangler cannot get at $bucket. Run “wrangler login”, or set CLOUDFLARE_ACCOUNT_ID if you have several"
}

# Makes sure that GitHub has a release for the commit $1, and puts the names of the files in it into $existing.
open_release() {
    # The other apps may have been there first, or this did not get to the end the last time.
    if gh release view "v$version" -R "$repo" >/dev/null 2>&1; then
        existing=$(gh release view "v$version" -R "$repo" --json assets --jq '.assets[].name')
    else
        gh release create "v$version" -R "$repo" --target "$1" --title "Starport $version" --notes-file "$notes"
    fi
}
