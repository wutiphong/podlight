#!/usr/bin/env bash
# Print a release's notes as Markdown: what each branch merged into main
# since the previous tag brought, grouped as features, fixes and the rest.
#
#   packaging/release-notes.sh v0.1.0-alpha.16 [v0.1.0-alpha.15]
#
# Changes are merged locally with `git merge --no-ff`, one merge commit per
# branch, so `git log --first-parent` reads one line per change. A merge's
# message says what it brought on its first line after the subject (for
# example `feat(prompt): autocomplete ... (#55)`), or as `- ` bullets for a
# batch, else after `:` in the subject (`Merge branch 'docs/x': README
# disclaimer`), else the branch name.
# Release merges are left out.
set -euo pipefail

tag=${1:?usage: release-notes.sh TAG [PREVIOUS_TAG]}
git rev-parse -q --verify "$tag^{commit}" >/dev/null || { echo "release-notes.sh: unknown ref $tag" >&2; exit 1; }
if [ -n "${2:-}" ]; then
  git rev-parse -q --verify "$2^{commit}" >/dev/null || { echo "release-notes.sh: unknown ref $2" >&2; exit 1; }
fi
# A stable release tag is compared with the previous stable one, so its notes
# cover every pre-release in between. Anything else (a pre-release tag, or
# `main` to preview the next release) with the nearest tag.
exclude=()
if git rev-parse -q --verify "refs/tags/$tag" >/dev/null && [[ $tag != *-* ]]; then
  exclude=(--exclude '*-*')
fi
prev=${2:-$(git describe --tags --abbrev=0 ${exclude[@]+"${exclude[@]}"} "$tag^" 2>/dev/null || true)}
repo=${GITHUB_REPOSITORY:-wutiphong/podlight}
range=${prev:+$prev..}$tag

features=() fixes=() other=()

# Where a line goes: by its conventional-commit type, else by the branch's.
file_line() {
  local line=$1 branch=$2
  if [[ $line =~ ^feat(\([^\)]*\))?!?: ]]; then
    features+=("$line")
  elif [[ $line =~ ^fix(\([^\)]*\))?!?: ]]; then
    fixes+=("$line")
  elif [[ $line =~ ^[a-z]+(\([^\)]*\))?!?: ]]; then
    other+=("$line")
  else
    case "$branch" in
      feat/*) features+=("$line") ;;
      fix/*) fixes+=("$line") ;;
      *) other+=("$line") ;;
    esac
  fi
}

while IFS=$'\t' read -r sha subject; do
  branch=$(sed -nE "s/^Merge branch '([^']+)'.*/\1/p" <<<"$subject")
  [[ $branch == release/* ]] && continue
  # Only the body's first paragraph says what the branch brought; later ones
  # (the edge cases left after review) and trailers are not release notes.
  para=$(git log -1 --format=%b "$sha" | grep -viE '^[A-Za-z-]+-by: ' | awk 'NF == 0 && seen { exit } NF { seen = 1; print }' || true)
  # A batch lists its changes as `- ` bullets, a wrapped one continuing on
  # the next lines (a line ending in `:`, such as `Fixes:`, is a heading);
  # otherwise the paragraph is one line.
  lines=()
  while IFS= read -r l; do
    [ -n "$l" ] && lines+=("$l")
  done < <(awk '
    /^- / { if (item != "") print item; item = substr($0, 3); next }
    /^[^ \t].*:$/ { if (item != "") print item; item = ""; next }
    { if (item != "") { sub(/^[ \t]+/, ""); item = item " " $0 } }
    END { if (item != "") print item }' <<<"$para")
  if [ ${#lines[@]} -eq 0 ]; then
    line=$(tr '\n' ' ' <<<"$para" | sed -E 's/ +$//')
    [ -n "$line" ] || line=$(sed -nE "s/^Merge branch '[^']+': (.+)/\1/p" <<<"$subject")
    [ -n "$line" ] || line=${branch:-$subject}
    lines=("$line")
  fi
  for line in "${lines[@]}"; do
    file_line "$line" "$branch"
  done
done < <(git log --first-parent --merges --reverse --format='%H%x09%s' "$range")

section() {
  local title=$1
  shift
  [ $# -eq 0 ] && return 0
  printf '### %s\n\n' "$title"
  # `#55` is a ROADMAP number; written so, GitHub would link issue 55.
  printf -- '- %s\n' "$@" | sed -E 's/(^- |[ (])#([0-9]+)/\1roadmap \2/g'
  printf '\n'
}

if [ ${#features[@]} -eq 0 ] && [ ${#fixes[@]} -eq 0 ] && [ ${#other[@]} -eq 0 ]; then
  printf 'No changes merged since %s.\n\n' "${prev:-the start}"
fi
section "New" "${features[@]+"${features[@]}"}"
section "Fixes" "${fixes[@]+"${fixes[@]}"}"
section "Other changes" "${other[@]+"${other[@]}"}"
printf 'Upgrade with `brew upgrade podlight`, or download an archive below.\n'
if [ -n "$prev" ]; then
  printf '\n**Full changelog**: https://github.com/%s/compare/%s...%s\n' "$repo" "$prev" "$tag"
fi
