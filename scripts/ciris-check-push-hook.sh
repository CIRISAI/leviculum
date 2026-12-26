#!/usr/bin/env bash
# Tries every rule of .githooks/ciris/pre-push in a repository made for it.
set -euo pipefail
hook="$(git rev-parse --show-toplevel)/.githooks/ciris/pre-push"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=a GIT_AUTHOR_EMAIL=a@example.org
export GIT_COMMITTER_NAME=a GIT_COMMITTER_EMAIL=a@example.org
git init -q -b main "$scratch"
cd "$scratch"

none=0000000000000000000000000000000000000000
unknown=1111111111111111111111111111111111111111
github=https://github.com/example/leviculum.git
fork=https://codeberg.org/example/leviculum.git
failed=0

# commit FILE MESSAGE: prints the new commit.
commit() {
    mkdir -p "$(dirname "$1")"
    echo "$2" >>"$1"
    git add -f "$1"
    git commit -qm "$2"
    git rev-parse HEAD
}

# try WHAT passes|refused REMOTE URL NEW OLD
try() {
    local got=passes
    "$hook" "$3" "$4" <<<"refs/heads/x $5 refs/heads/x $6" >/dev/null 2>&1 || got=refused
    if [ "$got" != "$2" ]; then
        echo "FAILED: $1 $got" >&2
        failed=1
    fi
}

base="$(commit a base)"
git update-ref refs/remotes/upstream/master "$base"
plain="$(commit a 'a change')"

for url in https://codeberg.org/Lew_Palm/leviculum.git git@codeberg.org:Lew_Palm/leviculum.git \
    ssh://git@codeberg.org:22/lew_palm/leviculum https://u:p@codeberg.org/Lew_Palm/leviculum; do
    try "a branch to $url" refused upstream "$url" "$plain" "$none"
    try "a deletion at $url" refused upstream "$url" "$none" "$plain"
done
for url in "$github" "$fork"; do
    try "a branch to $url" passes origin "$url" "$plain" "$none"
    try "an update of $url" passes origin "$url" "$plain" "$base"
    try "a deletion at $url" passes origin "$url" "$none" "$plain"
    try "an update nobody can judge at $url" refused origin "$url" "$plain" "$unknown"
done

for file in CLAUDE.md docs/CLAUDE.md.orig .claude/worktrees/x .mcp.json; do
    git checkout -q --detach "$plain"
    try "$file" refused origin "$github" "$(commit "$file" 'swept in')" "$plain"
    git rm -qf "$file"
    try "$file taken out again" refused origin "$github" "$(commit a 'taken out')" "$plain"
done
git checkout -q --detach "$plain"
try "a file that only names it" passes origin "$github" "$(commit src/claude.rs 'a client')" "$plain"

# What a merge adds of its own.
git checkout -q --detach "$base"
side="$(commit b 'a side')"
git checkout -q --detach "$plain"
git merge -q --no-commit "$side" &>/dev/null
merge="$(commit .claude/settings.json 'a merge')"
try "a merge with a Claude file" refused origin "$github" "$merge" "$plain"

git checkout -q --detach "$plain"
credit="$(commit a $'a fix\n\nCo-Authored-By: Claude <noreply@example.org>')"
try "an AI credit to GitHub" passes origin "$github" "$credit" "$plain"
git update-ref refs/remotes/origin/main "$credit"
try "an AI credit to Codeberg" refused fork "$fork" "$credit" "$none"
try "an AI credit under a clean commit" refused fork "$fork" "$(commit a clean)" "$none"
git checkout -q --detach "$plain"
try "a session line to Codeberg" refused fork "$fork" \
    "$(commit a $'a fix\n\nClaude-Session: https://example.org')" "$none"
git checkout -q --detach "$plain"
try "a credit that is quoted" passes fork "$fork" \
    "$(commit a $'a fix\n\n  Co-Authored-By: Claude <noreply@example.org>')" "$none"

[ "$failed" = 0 ] && echo "ok: the push hook does what it says"
exit "$failed"
