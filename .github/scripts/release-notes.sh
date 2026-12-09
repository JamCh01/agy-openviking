#!/bin/sh
# Prints the CHANGELOG.md notes for one version: the lines under its
# `## [X.Y.Z] - YYYY-MM-DD` heading, up to the next version or the link list.
# Fails when the version has no dated section, more than one, or an empty one, so
# CI catches a version bump without notes and a release never ships without them.
set -eu

version=${1:?usage: release-notes.sh X.Y.Z}
changelog=${2:-CHANGELOG.md}

sections=$(awk -v heading="## [$version] - " 'index($0, heading) == 1 { n++ } END { print n + 0 }' "$changelog")
if [ "$sections" -gt 1 ]; then
    echo "$changelog has $sections sections for $version; merge them into one" >&2
    exit 1
fi

notes=$(awk -v heading="## [$version] - " '
    index($0, heading) == 1 && $0 ~ /- [0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]$/ {
        found = 1
        next
    }
    found && (/^## \[/ || /^\[.+\]: /) { exit }
    found { print }
' "$changelog")

if ! printf '%s\n' "$notes" | grep -q '[^[:space:]]'; then
    echo "$changelog has no notes under '## [$version] - YYYY-MM-DD'" >&2
    exit 1
fi
# The command substitution already dropped trailing newlines; drop leading blank lines too.
printf '%s\n' "$notes" | sed -e '/[^[:space:]]/,$!d'
