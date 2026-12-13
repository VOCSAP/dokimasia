#!/usr/bin/env bash
set -euo pipefail

script_dir=$(dirname "$0")
repo_root=$(git -C "$script_dir/.." rev-parse --show-toplevel)
output_root=${1:?usage: package-plugin.sh <output-root> <archive-base-url> <target> <release-binary>}
archive_base_url=${2:?usage: package-plugin.sh <output-root> <archive-base-url> <target> <release-binary>}
target=${3:?usage: package-plugin.sh <output-root> <archive-base-url> <target> <release-binary>}
binary=${4:?usage: package-plugin.sh <output-root> <archive-base-url> <target> <release-binary>}
if [[ "$target" != "windows-x64" ]]; then
  printf 'unsupported target: %s\n' "$target" >&2
  exit 1
fi
case "$archive_base_url" in
  https://*) ;;
  *) printf 'archive base URL must use https://\n' >&2; exit 1 ;;
esac
# MSYS hands a POSIX path holding an apostrophe to native programs unconverted.
output_root=$(cygpath -m "$output_root")
package_version=$(cargo metadata --manifest-path "$repo_root/Cargo.toml" --no-deps --format-version 1 | jq -r '.packages[0].version')
plugin_version=$(jq -r '.version' "$repo_root/plugin/.claude-plugin/plugin.json")
release_dir="$output_root/$package_version"
stage_dir="$release_dir/stage"
if [[ "$plugin_version" != "$package_version" ]]; then
  printf 'plugin version %s does not match Cargo version %s\n' "$plugin_version" "$package_version" >&2
  exit 1
fi
if [[ ! -x "$binary" ]]; then
  printf 'release executable missing: %s\n' "$binary" >&2
  exit 1
fi
if ! version_line=$("$binary" --version </dev/null) || [[ "$version_line" != "dokimasia $package_version" ]]; then
  printf 'release executable is not dokimasia %s\n' "$package_version" >&2
  exit 1
fi
# The status is appended to the output: a silent success is exactly ":0", blank lines included.
if [[ $("$binary" hook PreToolUse </dev/null 2>&1; printf ':%s' "$?") != ":0" ]]; then
  printf 'release executable does not run hook PreToolUse silently\n' >&2
  exit 1
fi

claude plugin validate --strict "$repo_root/plugin"
mkdir -p "$output_root"
if ! mkdir "$release_dir"; then
  printf 'release directory already exists: %s\n' "$release_dir" >&2
  exit 1
fi
trap 'if (($?)); then printf "packaging failed: remove %s before retrying\n" "$release_dir" >&2; fi' EXIT
mkdir -p "$stage_dir/plugin/bin"
cp -R "$repo_root/plugin/." "$stage_dir/plugin"
cp "$repo_root/LICENSE-MIT" "$repo_root/LICENSE-APACHE" "$stage_dir/plugin"
bash "$repo_root/scripts/third-party-notices.sh" "$stage_dir/plugin/THIRD-PARTY-NOTICES" "$repo_root/Cargo.toml"
cp "$binary" "$stage_dir/plugin/bin/dokimasia.exe"
archive_name="dokimasia-$package_version-$target.zip"
archive_path="$release_dir/$archive_name"
plugin_name="dokimasia-$target"
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$repo_root/scripts/compress-plugin.ps1" -Source "$stage_dir/plugin" -Destination "$archive_path"
sha256=$(sha256sum "$archive_path" | cut -d ' ' -f 1)
printf '%s  %s\n' "$sha256" "$archive_name" >"$archive_path.sha256"
mkdir -p "$release_dir/.claude-plugin"
jq -n \
  --arg name "$plugin_name" \
  --arg version "$package_version" \
  --arg url "${archive_base_url%/}/$archive_name" \
  --arg sha256 "$sha256" \
  '{
    name: "dokimasia",
    description: "Dokimasia release marketplace",
    owner: { name: "Dokimasia contributors" },
    plugins: [
      {
        name: $name,
        version: $version,
        description: "Deterministic verification runs for coding agents.",
        source: { source: "archive", url: $url, sha256: $sha256 }
      }
    ]
  }' >"$release_dir/.claude-plugin/marketplace.json"
claude plugin validate --strict "$release_dir"
