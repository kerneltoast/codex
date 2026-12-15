#!/usr/bin/env bash
set -euo pipefail

usage() {
    printf 'Usage: %s [--keep-releases] [--link-home PATH]... [cargo-release-dir]\n' "$0"
    printf 'Install a local build as the selected standalone release in CODEX_HOME\n'
    printf '(default: ~/.codex) on Linux.\n'
    printf 'Takes codex and every helper built from this tree out of the cargo release\n'
    printf 'directory (default: codex-rs/target/release), as built by build-sultan-codex.py.\n'
    printf 'Set CARGO_TARGET_DIR or CARGO_BUILD_TARGET to match the native build environment.\n'
    printf 'The release is named after the version in codex-rs/Cargo.toml; set\n'
    printf 'CODEX_INSTALL_VERSION to override it for a build from another tree.\n'
    printf 'Prune unchanged local releases except the previous selection and releases\n'
    printf 'with running executables visible in /proc. Leave stock releases alone.\n'
    printf 'For shared stores or limited process visibility, use --keep-releases on\n'
    printf 'every install to skip pruning. All concurrent installers must use flock.\n'
    printf 'Use --link-home PATH for each additional Codex home whose daemon should\n'
    printf 'follow this install. The directory must exist. Managed packages are not relinked.\n'
    printf 'Existing daemon packages need the printed local-update command after active turns.\n'
}

die() {
    printf '%s\n' "$*" >&2
    exit 1
}

linked_homes=()
keep_releases=false
while (( $# )); do
    case "$1" in
        -h|--help) usage; exit 0 ;;
        --keep-releases) keep_releases=true; shift ;;
        --link-home)
            [[ -d ${2:-} ]] || die '--link-home requires an existing Codex home directory'
            linked_homes+=("$(realpath -e -- "$2")")
            shift 2
            ;;
        --) shift; break ;;
        -*) die "Unknown option: $1" ;;
        *) break ;;
    esac
done
if (( $# > 1 )); then
    usage >&2
    exit 1
fi

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
target_dir="${CARGO_TARGET_DIR:-$repo_root/codex-rs/target}"
build_dir="${1:-$target_dir/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}release}"
install_home="$(realpath -e -- "${CODEX_HOME:-$HOME/.codex}")"
for linked_home in "${linked_homes[@]}"; do
    [[ ! $linked_home -ef $install_home ]] || die '--link-home must name a different Codex home'
done
standalone="$install_home/packages/standalone"
releases="$standalone/releases"

# Use the same binary inventory as the builder. Third-party resources are
# copied from the active package. Command substitution propagates a loader
# failure before any installation or cleanup starts.
package_tool="$repo_root/scripts/local_codex_package.py"
built_file_lines="$(python3 -I "$package_tool")"
mapfile -t built_files <<< "$built_file_lines"

for entry in "${built_files[@]}"; do
    binary="$build_dir/${entry%%:*}"
    if [[ ! -f $binary || ! -x $binary ]]; then
        die "Built executable not found: $binary
Build everything with scripts/build-sultan-codex.py first."
    fi
done
[[ -d $standalone ]] || die "Standalone Codex installation not found: $standalone"
[[ ! -L $install_home/packages && ! -L $standalone && ! -L $standalone/install.lock ]] ||
    die "Refusing to install through a symlink: $standalone"
exec 9>> "$standalone/install.lock"
# A stock installer without flock uses a different lock. Refuse an existing
# directory lock; a later mkdir can't see our flock.
flock 9
[[ ! -e $standalone/install.lock.d && ! -L $standalone/install.lock.d ]] ||
    die "Another installer has a directory lock: $standalone/install.lock.d"

seed_release="$(readlink -e -- "$standalone/current" || true)"
if [[ -z $seed_release || ! -f $seed_release/codex-package.json ]]; then
    die "Standalone Codex installation not found: $standalone/current"
fi

version="${CODEX_INSTALL_VERSION:-$(sed -n '/^\[workspace\.package\]/,/^\[/ s/^version = "\(.*\)"$/\1/p' \
    "$repo_root/codex-rs/Cargo.toml")}"
if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
    die "Cannot determine a release version (got \"$version\")"
fi
target="${CARGO_BUILD_TARGET:-$(uname -m)-unknown-linux-gnu}"
[[ -d $releases && ! -L $releases ]] || die "Invalid release directory: $releases"
python3 -I "$package_tool" seed "$seed_release" "$target"
release_name="$version-sultan-$target"

tmp_paths=()
cleanup() {
    if [[ ${#tmp_paths[@]} -gt 0 ]]; then
        rm -rf -- "${tmp_paths[@]}"
    fi
}
trap cleanup EXIT

# Start with the selected package's resources, not an overlay on a previous
# build of the same version. Exclude the files we're replacing.
staging="$(mktemp -d -- "$releases/.$release_name.XXXXXX")"
tmp_paths+=("$staging")
# Keep helper paths stable for clients already running this version
release="$releases/$release_name.${staging##*.}"
[[ ! -e $release && ! -L $release ]] || die "Release already exists: $release"
excludes=(--exclude=./codex-package.json)
for entry in "${built_files[@]}"; do
    excludes+=("--exclude=./${entry#*:}")
done
# Seed the third-party resources from the active release
tar -C "$seed_release" "${excludes[@]}" -cf - . | tar -C "$staging" -xpf -
for entry in "${built_files[@]}"; do
    destination="$staging/${entry#*:}"
    mkdir -p -- "${destination%/*}"
    install -m 755 -- "$build_dir/${entry%%:*}" "$destination"
done
# Check the staged bytes, not the Cargo paths a concurrent build can replace
python3 -I "$package_tool" finalize "$staging" "$build_dir" "$version" "$target" "${release##*/}"
chmod 755 -- "$staging"
mv -T -- "$staging" "$release"

selection="$(mktemp -d -- "$standalone/.selection.XXXXXX")"
tmp_paths+=("$selection")
ln -sT -- "$release" "$selection/current"
mv -fT -- "$selection/current" "$standalone/current"
printf 'Installed %s\n' "$release"

if [[ $keep_releases == false ]]; then
    python3 -I "$package_tool" prune "$release" "$seed_release" ||
        printf 'Could not verify old releases were unused. Skipping remaining cleanup.\n' >&2
fi

canonical_bin="$standalone/current/bin/codex"
for codex_state_home in "${linked_homes[@]}"; do
    python3 -I "$package_tool" link "$codex_state_home" "$standalone/current" ||
        printf 'Standalone installed, but the daemon link in %s could not be updated.\n' "$codex_state_home" >&2
done

printf 'No running Codex session or daemon was restarted.\n'
printf 'After active turns finish, refresh each existing shared server with this local build:\n'
for codex_state_home in "$install_home" "${linked_homes[@]}"; do
    daemon_current="$codex_state_home/packages/app-server-daemon/current"
    if [[ ! -e $daemon_current && ! -L $daemon_current ]]; then
        if python3 -I "$package_tool" legacy "$codex_state_home"; then
            daemon_current="$codex_state_home/packages/standalone/current"
        elif [[ $? == 2 ]]; then
            printf 'Dedicated daemon package missing in %q. Check daemon status and stop it before repair:\n' "$codex_state_home"
        else
            continue
        fi
    fi
    daemon_bin="$daemon_current/bin/codex"
    if [[ ! -f $daemon_bin && -f $daemon_current/codex ]]; then
        daemon_bin="$daemon_current/codex"
    fi
    if [[ $(readlink -e -- "$daemon_bin" || true) == "$(readlink -e -- "$canonical_bin")" ]]; then
        state="$codex_state_home/app-server-daemon"
        [[ -f $state/daemon.pid || -f $state/app-server.pid ]] || continue
        printf '  CODEX_HOME=%q %q app-server daemon restart\n' "$codex_state_home" "$canonical_bin"
    else
        # Restart preserves an independently selected daemon package. Select the
        # new CLI's complete local package explicitly before restarting that server.
        printf '  CODEX_HOME=%q %q app-server daemon update --from-cli --yes\n' "$codex_state_home" "$canonical_bin"
    fi
done
printf 'Check daemon status first. Restart also starts a stopped daemon.\n'
printf 'The local update command restarts a running daemon; a stopped daemon stays stopped.\n'
