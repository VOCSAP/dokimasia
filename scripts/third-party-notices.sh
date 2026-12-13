#!/usr/bin/env bash
# Writes the license notices of the crates linked into the Windows x64 release binary.
set -euo pipefail

usage='usage: third-party-notices.sh <output-file> [manifest-path]'
output=${1:?$usage}
manifest=${2:-$(dirname "$0")/../Cargo.toml}
# Some crates publish no license text: theirs is read from <owner>/<repository> under here,
# where COMMIT holds the upstream commit the text was copied from.
texts=$(dirname "$0")/licenses
allowed='["MIT","Apache-2.0","BSD-2-Clause","BSD-3-Clause","ISC","Zlib","Unicode-3.0","0BSD","MPL-2.0"]'

# Normal dependencies only. A proc-macro runs in the compiler, so neither it nor what it
# depends on is linked.
program='
def permitted:
  gsub("/"; " OR ") | gsub("(?<p>[()])"; " \(.p) ") | [splits(" +") | select(. != "")]
  | def either:
      def atom:
        if .[0] == "(" then (.[1:] | either) as [$value, $rest] | [$value, $rest[1:]]
        else [(.[0] | IN($allowed[])), .[1:]] end;
      def both:
        atom as [$value, $rest]
        | if $rest[0] == "AND" then ($rest[1:] | both) as [$next, $tail] | [$value and $next, $tail]
          else [$value, $rest] end;
      both as [$value, $rest]
      | if $rest[0] == "OR" then ($rest[1:] | either) as [$next, $tail] | [$value or $next, $tail]
        else [$value, $rest] end;
    either as [$value, $rest] | $value and ($rest | length == 0);

(.packages | map({key: .id, value: .}) | from_entries) as $package
| (.resolve.nodes | map({key: .id, value: .}) | from_entries) as $node
| .resolve.root as $root
| def linked($queue; $seen):
    if ($queue | length) == 0 then $seen
    else $queue[0] as $id
    | if ($seen | has($id)) or any($package[$id].targets[].kind[]; . == "proc-macro")
      then linked($queue[1:]; $seen)
      else linked(
        $queue[1:] + [$node[$id].deps[] | select(any(.dep_kinds[]; .kind == null)) | .pkg];
        $seen + {($id): true})
      end
    end;
  linked([$root]; {}) | keys[] | select(. != $root) | $package[.]
| (.license // "NONE") as $license
| [.name, .version, $license, (.repository // "none"), (.manifest_path | gsub("\\\\"; "/") | sub("/[^/]*$"; "")),
   (if ($license | permitted) then "permitted" else "refused" end)]
| @tsv
'

metadata=$(cargo metadata --manifest-path "$manifest" --locked --format-version 1 \
  --filter-platform x86_64-pc-windows-msvc)
# jq on Windows ends its lines with CRLF.
packages=$(jq -r --argjson allowed "$allowed" "$program" <<<"$metadata" | tr -d '\r' | LC_ALL=C sort)

shopt -s nullglob nocaseglob
partial="$output.partial"
trap 'rm -f "$partial"' EXIT
# Sets `files` to the license and notice files of a directory.
collect() {
  local file
  files=()
  for file in "$1"/LICENSE* "$1"/COPYING* "$1"/NOTICE*; do
    if [[ -f "$file" ]]; then files+=("$file"); fi
  done
}
refused=0
count=0
rule=$(printf '%.0s=' {1..80})
printf 'Third-party software notices for dokimasia.\n\n%s\n%s\n' \
  'The release binary includes the crates below. Each is listed with its license' \
  'expression, followed by its license and notice files.' >"$partial"

while IFS=$'\t' read -r name version license repository directory verdict; do
  [[ -n "$name" ]] || continue
  collect "$directory"
  kept=
  if ((${#files[@]} == 0)) && [[ "$repository" == https://github.com/* ]]; then
    upstream=${repository#https://github.com/}
    kept="$texts/${upstream%.git}"
    collect "$kept"
  fi
  if [[ "$verdict" != "permitted" ]]; then
    printf 'refused: %s %s: license not allowed: %s\n' "$name" "$version" "$license" >&2
    refused=$((refused + 1))
    continue
  fi
  if ((${#files[@]} == 0)); then
    printf 'refused: %s %s: no license file in %s\n' "$name" "$version" "$directory" >&2
    refused=$((refused + 1))
    continue
  fi
  if [[ -n "$kept" ]]; then
    published=
    if [[ -f "$directory/.cargo_vcs_info.json" ]]; then
      published=$(jq -r '.git.sha1 // empty' "$directory/.cargo_vcs_info.json" | tr -d '\r')
    fi
    recorded=
    if [[ -f "$kept/COMMIT" ]]; then recorded=$(tr -d '[:space:]' <"$kept/COMMIT"); fi
    if [[ -z "$published" ]]; then
      printf 'refused: %s %s: the crate records no commit, so the text in %s cannot be checked\n' \
        "$name" "$version" "$kept" >&2
      refused=$((refused + 1))
      continue
    fi
    if [[ "$published" != "$recorded" ]]; then
      printf 'refused: %s %s: published from commit %s, the text in %s is from %s: check the upstream license at the published commit, then update LICENSE and COMMIT\n' \
        "$name" "$version" "$published" "$kept" "${recorded:-no recorded commit}" >&2
      refused=$((refused + 1))
      continue
    fi
  fi
  if [[ "$license" == *MPL-2.0* ]]; then
    printf 'warning: %s %s is under MPL-2.0: %s\n' "$name" "$version" "$license" >&2
  fi
  count=$((count + 1))
  printf '%s %s: %s\n' "$name" "$version" "$license"
  {
    printf '\n%s\n%s %s\nLicense: %s\n' "$rule" "$name" "$version" "$license"
    for file in "${files[@]}"; do
      printf '\n--- %s ---\n\n' "${file##*/}"
      tr -d '\r' <"$file"
    done
  } >>"$partial"
done <<<"$packages"

if ((refused > 0 || count == 0)); then
  printf 'no notices written: %d packages refused, %d accepted\n' "$refused" "$count" >&2
  exit 1
fi
mv -f "$partial" "$output"
printf '%d packages written to %s\n' "$count" "$output"
