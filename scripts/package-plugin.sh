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
package_version=$(cargo metadata --manifest-path "$repo_root/Cargo.toml" --no-deps --format-version 1 | jq -r '.packages[0].version')
plugin_version=$(jq -r '.version' "$repo_root/plugin/.claude-plugin/plugin.json")
release_dir="$output_root/$package_version"
stage_dir="$release_dir/stage"
if [[ "$plugin_version" != "$package_version" ]]; then
  printf 'plugin version %s does not match Cargo version %s\n' "$plugin_version" "$package_version" >&2
  exit 1
fi
if [[ -e "$release_dir" ]]; then
  printf 'release directory already exists: %s\n' "$release_dir" >&2
  exit 1
fi

if [[ ! -x "$binary" ]]; then
  printf 'release executable missing: %s\n' "$binary" >&2
  exit 1
fi
if ! "$binary" hook PreToolUse </dev/null; then
  printf 'release executable does not support hook PreToolUse\n' >&2
  exit 1
fi

claude plugin validate --strict "$repo_root/plugin"
mkdir -p "$stage_dir/plugin/bin"
cp -R "$repo_root/plugin/." "$stage_dir/plugin"
cp "$binary" "$stage_dir/plugin/bin/dokimasia.exe"
archive_name="dokimasia-$package_version-$target.zip"
archive_path="$release_dir/$archive_name"
plugin_name="dokimasia-$target"
powershell.exe -NoProfile -NonInteractive -Command "Compress-Archive -LiteralPath '$stage_dir/plugin' -DestinationPath '$archive_path' -CompressionLevel Optimal"
sha256=$(sha256sum "$archive_path" | cut -d ' ' -f 1)
printf '%s  %s\n' "$sha256" "$archive_name" >"$archive_path.sha256"
mkdir -p "$release_dir/.claude-plugin"
printf '{\n  "name": "dokimasia",\n  "description": "Dokimasia release marketplace",\n  "owner": { "name": "Dokimasia contributors" },\n  "plugins": [\n    {\n      "name": "%s",\n      "version": "%s",\n      "description": "Deterministic verification runs for coding agents.",\n      "source": {\n        "source": "archive",\n        "url": "%s/%s",\n        "sha256": "%s"\n      }\n    }\n  ]\n}\n' "$plugin_name" "$package_version" "${archive_base_url%/}" "$archive_name" "$sha256" >"$release_dir/.claude-plugin/marketplace.json"
claude plugin validate --strict "$release_dir"
