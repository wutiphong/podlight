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
prev=${2:-$(git describe --tags --abbrev=0 "$tag^" 2>/dev/null || true)}
repo=${GITHUB_REPOSITORY:-wutiphong/podlight}
range=${prev:+$prev..}$tag

features=() fixes=() other=()
while IFS=$'\t' read -r sha subject; do
  branch=$(sed -nE "s/^Merge branch '([^']+)'.*/\1/p" <<<"$subject")
  [[ $branch == release/* ]] && continue
  body=$(git log -1 --format=%b "$sha" | grep -v -e '^$' -e '^[A-Za-z-]*-By: ' || true)
  # A batch lists its changes as `- ` bullets; otherwise the body's first line.
  lines=()
  while IFS= read -r l; do lines+=("${l%,}"); done < <(sed -nE 's/^- (.+)/\1/p' <<<"$body")
  if [ ${#lines[@]} -eq 0 ]; then
    line=$(head -n 1 <<<"$body")
    [ -n "$line" ] || line=$(sed -nE "s/^Merge branch '[^']+': (.+)/\1/p" <<<"$subject")
    [ -n "$line" ] || line=${branch:-$subject}
    lines=("$line")
  fi
  for line in "${lines[@]}"; do
    case "$line" in
      feat*) features+=("$line") ;;
      fix*) fixes+=("$line") ;;
      *)
        case "$branch" in
          feat/*) features+=("$line") ;;
          fix/*) fixes+=("$line") ;;
          *) other+=("$line") ;;
        esac
        ;;
    esac
  done
done < <(git log --first-parent --merges --reverse --format='%H%x09%s' "$range")

section() {
  local title=$1
  shift
  [ $# -eq 0 ] && return 0
  printf '### %s\n\n' "$title"
  printf -- '- %s\n' "$@"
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
