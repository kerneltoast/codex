#!/usr/bin/env python3
"""Build the native release CLI and its helpers without running tests.

Requires Python 3.11+.
"""

import argparse
from collections import defaultdict
from collections.abc import Iterator
from contextlib import ExitStack, contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
from typing import BinaryIO, NamedTuple
from urllib.request import urlopen

sys.path.insert(0, str(Path(__file__).resolve().parent))
from local_codex_package import BINARIES, BUILD_RECORD, record_build


CACHE_OWNER = b"build-sultan-codex.py v1\n"
DIRECTORY_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
UNIT = re.compile(r"[\w-]+-([0-9a-f]{16})")
INCREMENTAL = re.compile(r"(\w+)-[0-9a-z]{13}")


@contextmanager
def build_lock(path: Path | str, *, wait: bool, dir_fd: int | None = None) -> Iterator[int]:
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=dir_fd)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | (0 if wait else fcntl.LOCK_NB))
        yield fd
    finally:
        # An orphaned Cargo process may still hold a copy of the descriptor
        os.close(fd)


def owns_cache(cache: Path, owner: bytes = CACHE_OWNER) -> bool:
    marker = cache / ".owner"
    return (
        not cache.is_symlink()
        and not marker.is_symlink()
        and marker.is_file()
        and marker.stat().st_size == len(owner)
        and marker.read_bytes() == owner
    )


def cache_owner(path: Path, *, staging: bool) -> bytes:
    if not staging:
        return CACHE_OWNER
    info = path.lstat()
    return f"build-sultan-codex.py stage {info.st_dev}:{info.st_ino}\n".encode()


def managed_directory(path: Path, *, staging: bool) -> bytes:
    # Publish the marker with the directory. A failed setup can leave at most an
    # empty directory and a marker, never an unmarked build tree.
    if not path.exists() and not path.is_symlink():
        with tempfile.TemporaryDirectory(dir=path.parent, prefix=".sultan-init-") as tmp:
            root = Path(tmp) / "new"
            root.mkdir(mode=0o700)
            (root / ".owner").write_bytes(cache_owner(root, staging=staging))
            root.rename(path)
    stamp = cache_owner(path, staging=staging)
    if not owns_cache(path, stamp):
        kind = "staging" if staging else "build"
        raise SystemExit(f"Refusing to manage unrecognized {kind} directory: {path}")
    return stamp


@contextmanager
def stage_build(path: Path) -> Iterator[str]:
    # Cargo hard-links the executables into its private target. A killed wrapper
    # can pin them past the cache limit. The next holder of the target lock can
    # reclaim this stage once Cargo releases its copy. Keep the marker outside
    # the disposable tree so even an interrupted cleanup leaves enough
    # information to finish the job.
    stamp = managed_directory(path, staging=True)
    target = path / "target"
    if target.exists() or target.is_symlink():
        shutil.rmtree(target)
    target.mkdir(mode=0o700)
    try:
        yield str(target)
    finally:
        if owns_cache(path, stamp) and cache_owner(path, staging=True) == stamp:
            shutil.rmtree(target)


def build_output(workspace: Path, env: dict[str, str]) -> Path:
    path = env["CARGO_BUILD_BUILD_DIR"]
    if "{" in path:
        # Cargo expands templates before creating the build directory. Exclude
        # that directory, not the literal template, from Git's list of untracked
        # source files.
        metadata = subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version=1", "--frozen"],
            env=env, cwd=workspace, stdout=subprocess.PIPE, check=True,
        )
        path = json.loads(metadata.stdout)["build_directory"]
    return (workspace / path).resolve()


def release_cache(target: Path, env: dict[str, str]) -> Path | None:
    if "CARGO_BUILD_BUILD_DIR" in env:
        print("Leaving CARGO_BUILD_BUILD_DIR unmanaged", file=sys.stderr)
        return None

    # Don't adopt an existing Cargo tree. It can contain unrelated builds,
    # including binaries and downloads that aren't safe to discard.
    cache = target / ".sultan-build"
    managed_directory(cache, staging=False)
    env["CARGO_BUILD_BUILD_DIR"] = str(cache)
    return cache


def used_artifacts(messages: BinaryIO) -> tuple[set[str], set[str]]:
    # Cargo reports fresh dependencies too, even when it doesn't update their
    # timestamps. Include the build scripts and their output trees.
    units = set()
    crates = set()
    finished = 0
    messages.seek(0)
    for line in messages:
        record = json.loads(line)
        if record["reason"] == "compiler-artifact":
            crates.add(record["target"]["name"].replace("-", "_"))
            paths = record["filenames"]
        elif record["reason"] == "build-script-executed":
            paths = [record["out_dir"]]
        else:
            if record["reason"] == "build-finished" and record["success"]:
                finished += 1
            continue
        for name in paths:
            path = Path(name)
            for part in (path.stem, path.parent.name):
                if match := UNIT.fullmatch(part):
                    units.add(match[1])
    if finished != 1 + sum(bool(entry.rustc_flags) for entry in BINARIES):
        raise ValueError("incomplete Cargo build reports")
    return units, crates


@contextmanager
def open_directory(path: Path | str, parent: int | None = None) -> Iterator[int]:
    fd = os.open(path, DIRECTORY_FLAGS, dir_fd=parent)
    try:
        yield fd
    finally:
        os.close(fd)


class CacheEntry(NamedTuple):
    path: Path
    parent: int
    info: os.stat_result


def cache_entries(folder: Path, fd: int) -> Iterator[CacheEntry]:
    for name in os.listdir(fd):
        info = os.stat(name, dir_fd=fd, follow_symlinks=False)
        yield CacheEntry(folder / name, fd, info)


def cache_groups(
    profile: Path, fd: int, handles: ExitStack, units: set[str], crates: set[str]
) -> Iterator[tuple[int, int, list[CacheEntry]]]:
    # A Cargo unit's outputs, dep-info, and fingerprint share a hash. Remove
    # the fingerprint first so Cargo reruns the build script even if pruning
    # is interrupted halfway through deleting its outputs.
    groups = defaultdict(list)
    for name in (".fingerprint", "deps", "build", "incremental"):
        try:
            parent = handles.enter_context(open_directory(name, fd))
        except (FileNotFoundError, NotADirectoryError):
            continue
        for entry in cache_entries(profile / name, parent):
            path, _, info = entry
            if name == "deps":
                if not stat.S_ISREG(info.st_mode):
                    continue
            elif not stat.S_ISDIR(info.st_mode):
                continue
            if name == "incremental":
                if match := INCREMENTAL.fullmatch(path.name):
                    yield int(match[1] in crates), info.st_mtime_ns, [entry]
            elif match := UNIT.fullmatch(path.stem if name == "deps" else path.name):
                # Cargo reports the final executable, not its link in deps
                if name == "deps" and info.st_nlink > 1 and info.st_mode & 0o111:
                    units.add(match[1])
                    continue
                groups[match[1]].append(entry)
    for unit, entries in groups.items():
        yield 2 if unit in units else 0, max(e.info.st_mtime_ns for e in entries), entries


def allocated_blocks(entry: CacheEntry, blocks: dict[tuple[int, int], int]) -> None:
    path, parent, info = entry
    blocks[info.st_dev, info.st_ino] = info.st_blocks
    if stat.S_ISDIR(info.st_mode):
        with open_directory(path.name, parent) as fd:
            for child in cache_entries(path, fd):
                allocated_blocks(child, blocks)


def remove_artifact(entry: CacheEntry, lock: int) -> None:
    path, parent, info = entry
    lock_path = path.parent.parent / ".cargo-build-lock"
    if not os.path.samestat(os.fstat(lock), lock_path.lstat()):
        raise ValueError(f"Cargo lock changed while pruning {path}")
    if not os.path.samestat(info, path.lstat()):
        raise ValueError(f"artifact changed while pruning {path}")
    if stat.S_ISDIR(info.st_mode):
        shutil.rmtree(path.name, dir_fd=parent)
    else:
        os.unlink(path.name, dir_fd=parent)


def prune_cache(cache: Path, messages: BinaryIO, limit: int, expected: os.stat_result) -> None:
    units, crates = used_artifacts(messages)
    groups = []
    locks = {}
    with ExitStack() as handles:
        fd = handles.enter_context(open_directory(cache))
        if not os.path.samestat(expected, os.fstat(fd)) or not owns_cache(cache):
            raise ValueError("release cache changed during compilation")

        # Direct Cargo invocations only take the profile locks. Keep the
        # directories open from locking through removal. Reopening a path
        # after a rename could pair our lock with another build's files.
        roots = [cache]
        roots.extend(e.path for e in cache_entries(cache, fd) if stat.S_ISDIR(e.info.st_mode))
        for root in roots:
            try:
                base = fd if root == cache else handles.enter_context(open_directory(root.name, fd))
                profile = handles.enter_context(open_directory("release", base))
                lock = handles.enter_context(
                    build_lock(".cargo-build-lock", wait=False, dir_fd=profile)
                )
            except (FileNotFoundError, NotADirectoryError):
                continue
            if not stat.S_ISREG(os.fstat(lock).st_mode):
                raise ValueError(f"invalid Cargo build lock in {root / 'release'}")
            locks[root / "release"] = lock
            groups.extend(cache_groups(root / "release", profile, handles, units, crates))

        # Keep the current dependency graph first, then incremental state,
        # then unused units. Use age only to break ties within a class.
        kept = set()
        size = removed = 0
        for _, _, entries in sorted(groups, reverse=True):
            blocks = {}
            for entry in entries:
                allocated_blocks(entry, blocks)
            # rustc hard-links work products across incremental sessions
            cost = 512 * sum(n for inode, n in blocks.items() if inode not in kept)
            if size + cost <= limit:
                kept.update(blocks)
                size += cost
                continue
            for entry in entries:
                remove_artifact(entry, locks[entry.path.parent.parent])
            removed += 1
        if removed:
            noun = "entry" if removed == 1 else "entries"
            print(f"Pruned {removed} release cache {noun}; retained {size / 2**30:.2f} GiB")


def source_fingerprint(root: Path, *outputs: Path) -> str:
    """Identify tracked and untracked source inputs, including a dirty checkout."""
    # Cargo writes into caller-selected directories too. An in-tree target
    # needn't be ignored by Git, and hashing it would make the build invalidate
    # itself. Git's excludes never suppress tracked files.
    excludes = []
    for output in outputs:
        if output != root and output.is_relative_to(root):
            pattern = re.sub(r"([\\*?\[\]])", r"\\\1", str(output.relative_to(root)))
            excludes.append(f"--exclude=/{pattern}/")
    names = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", *excludes],
        cwd=root, capture_output=True, check=True,
    ).stdout.split(b"\0")
    digest = hashlib.sha256()
    for name in sorted(set(names) - {b""}):
        path = root / os.fsdecode(name)
        digest.update(len(name).to_bytes(8, "big"))
        digest.update(name)
        if path.is_symlink():
            data = os.fsencode(os.readlink(path))
            digest.update(b"symlink\0" + len(data).to_bytes(8, "big") + data)
        elif path.is_file():
            stat = path.stat()
            executable = bool(stat.st_mode & 0o111)
            digest.update(b"file\0" + bytes([executable]) + stat.st_size.to_bytes(8, "big"))
            with path.open("rb") as source:
                while data := source.read(1024 * 1024):
                    digest.update(data)
        else:
            digest.update(b"absent\0")
    return digest.hexdigest()


def v8_source_config(workspace: Path, manifest: dict, cache: Path) -> list[str]:
    dependency = manifest["patch"]["crates-io"]["v8"]
    revision = dependency["rev"]
    vendor = cache / f"rusty-v8-{revision}"
    crate = vendor / f"rusty_v8-{revision}"
    if not (crate / ".cargo-checksum.json").is_file():
        module = (workspace.parent / "MODULE.bazel").read_text()
        checksum = re.search(
            r'sha256 = "([0-9a-f]{64})",\s+strip_prefix = "rusty_v8-'
            + re.escape(revision) + '"',
            module,
        )
        if checksum is None:
            raise RuntimeError("No pinned checksum for the V8 crate archive")
        cache.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=cache) as temporary:
            archive = Path(temporary) / "v8.tar.gz"
            url = f"{dependency['git'].removesuffix('.git')}/archive/{revision}.tar.gz"
            print("Downloading V8 Rust crate without source submodules", flush=True)
            with urlopen(url, timeout=120) as response:
                archive.write_bytes(response.read())
            if hashlib.sha256(archive.read_bytes()).hexdigest() != checksum[1]:
                raise RuntimeError("V8 crate archive checksum mismatch")
            staging = Path(temporary) / "vendor"
            with tarfile.open(archive) as source:
                source.extractall(staging, filter="data")
            extracted = staging / crate.name
            (extracted / ".cargo-checksum.json").write_text(
                json.dumps({"files": {}, "package": None})
            )
            staging.rename(vendor)

    # Directory source replacement keeps Cargo from fetching Git submodules
    settings = {
        "source.sultan-v8.git": dependency["git"],
        "source.sultan-v8.rev": revision,
        "source.sultan-v8.replace-with": "sultan-v8-vendored",
        "source.sultan-v8-vendored.directory": str(vendor),
    }
    return [
        arg
        for key, value in settings.items()
        for arg in ("--config", f"{key}={json.dumps(value)}")
    ]


def v8_artifacts(workspace: Path, cache: Path, env: dict[str, str]) -> dict[str, str]:
    if env.get("RUSTY_V8_SKIP_DOWNLOAD") in {"true", "1", "yes"}:
        raise RuntimeError("Unset RUSTY_V8_SKIP_DOWNLOAD to link the V8 archive")
    archive = env.get("RUSTY_V8_ARCHIVE")
    binding = env.get("RUSTY_V8_SRC_BINDING_PATH")
    if bool(archive) != bool(binding):
        raise RuntimeError("Set RUSTY_V8_ARCHIVE and RUSTY_V8_SRC_BINDING_PATH together")
    if archive:
        return {}

    # Use the same sandboxed pair as the release workflow. The package
    # builder now builds V8 from source with Bazel by default.
    lock = tomllib.loads((workspace / "Cargo.lock").read_text())
    (version,) = {p["version"] for p in lock["package"] if p["name"] == "v8"}
    target = env.get("CARGO_BUILD_TARGET") or f"{platform.machine()}-unknown-linux-gnu"
    profile = f"ptrcomp_sandbox_release_{target}"
    archive = (
        f"rusty_v8_{profile}.lib.gz"
        if target.endswith("-windows-msvc")
        else f"librusty_v8_{profile}.a.gz"
    )
    binding = f"src_binding_{profile}.rs"
    pins = workspace.parent / "third_party/v8" / f"rusty_v8_{version.replace('.', '_')}.sha256"
    checksums = {name: digest for digest, name in map(str.split, pins.read_text().splitlines())}
    if archive not in checksums or binding not in checksums:
        raise RuntimeError(f"No pinned sandboxed V8 pair for {target}")
    digest = checksums[archive]
    expected = env.get("RUSTY_V8_ARCHIVE_SHA256")
    if expected and expected.lower() != digest:
        raise RuntimeError("RUSTY_V8_ARCHIVE_SHA256 doesn't match the pinned V8 archive")

    directory = cache / f"rusty-v8-{version}-{target}"
    directory.mkdir(parents=True, exist_ok=True)
    release = f"https://github.com/openai/codex/releases/download/rusty-v8-v{version}"
    for name in (archive, binding):
        path = directory / name
        if path.is_file() and not path.is_symlink():
            with path.open("rb") as src:
                if hashlib.file_digest(src, "sha256").hexdigest() == checksums[name]:
                    continue
        # A cached GitHub redirect can point to an expired download URL
        url = f"{release}/{name}?cache_bust={time.time_ns()}"
        with tempfile.TemporaryDirectory(dir=directory) as temporary:
            staged = Path(temporary) / name
            with urlopen(url, timeout=120) as response, staged.open("wb") as dst:
                shutil.copyfileobj(response, dst)
            with staged.open("rb") as src:
                if hashlib.file_digest(src, "sha256").hexdigest() != checksums[name]:
                    raise RuntimeError(f"V8 checksum mismatch for {name}")
            staged.replace(path)

    return {
        "RUSTY_V8_ARCHIVE": str(directory / archive),
        "RUSTY_V8_SRC_BINDING_PATH": str(directory / binding),
        "RUSTY_V8_ARCHIVE_SHA256": digest,
    }


def publish(staging: Path, output: Path) -> None:
    # The private Cargo target keeps ordinary Cargo builds out of this set. Take
    # Cargo's output lock only to publish the binaries, then replace the receipt
    # last. An installer racing either writer still has to match the hashes of
    # its own staged copies.
    output.mkdir(parents=True, exist_ok=True)
    if output.is_symlink():
        raise SystemExit(f"Refusing to publish through a symlink: {output}")
    lock_path = output / ".cargo-lock"
    fd = os.open(lock_path, os.O_CREAT | os.O_WRONLY | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    with os.fdopen(fd, "wb") as handle:
        if not stat.S_ISREG(os.fstat(handle.fileno()).st_mode):
            raise SystemExit(f"Invalid Cargo output lock: {lock_path}")
        fcntl.flock(handle, fcntl.LOCK_EX)
        for entry in BINARIES:
            os.replace(staging / entry.binary, output / entry.binary)
        os.replace(staging / BUILD_RECORD, output / BUILD_RECORD)


def head(workspace: Path) -> str:
    return subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=workspace, capture_output=True, text=True, check=True,
    ).stdout.strip()


def main() -> int:
    workspace = Path(__file__).resolve().parents[1] / "codex-rs"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "-j",
        "--jobs",
        type=int,
        default=os.cpu_count(),
        help="parallel build jobs (default: nproc)",
    )
    parser.add_argument(
        "--target-dir",
        type=Path,
        default=Path(os.environ.get("CARGO_TARGET_DIR", workspace / "target")),
        help="Cargo build directory (default: CARGO_TARGET_DIR or codex-rs/target)",
    )
    parser.add_argument(
        "--cache-limit-gib",
        type=int,
        default=50,
        help="GiB of release intermediates to keep after successful builds (default: %(default)s). "
        "Unused artifacts go first. Small limits can force recompilation. "
        "The limit excludes final executables, V8 downloads, unrecognized files, "
        "and an explicit CARGO_BUILD_BUILD_DIR.",
    )
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    if args.cache_limit_gib < 1:
        parser.error("--cache-limit-gib must be positive")
    target_dir = args.target_dir.resolve()
    target_dir.mkdir(parents=True, exist_ok=True)
    with build_lock(target_dir, wait=True) as lock:
        return build(workspace, args, target_dir, lock)


def build(workspace: Path, args: argparse.Namespace, target_dir: Path, lock: int) -> int:
    env = os.environ.copy()
    target = env.get("CARGO_BUILD_TARGET")
    if target and not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]*", target):
        raise SystemExit(f"Expected a target triple, got {target!r}")
    output_dir = target_dir / (target or "") / "release"
    if output_dir.parent.is_symlink() or output_dir.is_symlink():
        raise SystemExit(f"Refusing to publish through a symlink: {output_dir}")
    build_dir = release_cache(target_dir, env)
    cache = target_dir / "v8"

    # A queued builder can wake up in a different checkout. Read both identities
    # before the manifests and verify them again at publication.
    use_head = "STABLE_GIT_COMMIT" not in env
    if use_head:
        env["STABLE_GIT_COMMIT"] = head(workspace)
    toolchain = tomllib.loads((workspace / "rust-toolchain.toml").read_text())
    env["RUSTUP_TOOLCHAIN"] = toolchain["toolchain"]["channel"]
    stage = target_dir / ".sultan-stage"
    intermediate = build_output(workspace, env)
    if intermediate.is_relative_to(stage):
        raise SystemExit(f"Keep CARGO_BUILD_BUILD_DIR outside the private target: {stage}")
    outputs = (target_dir, intermediate)
    env["CODEX_HARNESS_SOURCE_ID"] = source_fingerprint(workspace.parent, *outputs)
    env.setdefault("CARGO_PROFILE_RELEASE_DEBUG", "0")

    manifest = tomllib.loads((workspace / "Cargo.toml").read_text())
    version = manifest["workspace"]["package"]["version"]
    members = set(manifest["workspace"]["members"])
    members.update(
        dependency["path"]
        for dependency in manifest["workspace"]["dependencies"].values()
        if isinstance(dependency, dict) and "path" in dependency
    )
    inherited_packages = set()
    for member in members:
        for path in workspace.glob(f"{member}/Cargo.toml"):
            package = tomllib.loads(path.read_text()).get("package", {})
            if package.get("version") == {"workspace": True}:
                inherited_packages.add(package["name"])

    lock_path = workspace / "Cargo.lock"
    backup_path = workspace / "Cargo.lock.sultan-build-backup"
    if backup_path.exists():
        raise SystemExit(
            f"found {backup_path} from an older release build. "
            "If a previous build was interrupted, restore this backup to Cargo.lock "
            "before removing it."
        )
    sections = lock_path.read_bytes().split(b"[[package]]\n")
    for index in range(1, len(sections)):
        package = tomllib.loads(sections[index].decode())
        # Release tags can leave workspace packages at 0.0.0 in the lockfile
        if (
            "source" not in package
            and package["name"] in inherited_packages
            and package["version"] == "0.0.0"
        ):
            sections[index] = sections[index].replace(
                b'version = "0.0.0"', f'version = "{version}"'.encode(), 1
            )
    cargo_args = [
        "--release",
        "--locked",
        "--jobs",
        str(args.jobs),
    ]
    ordinary = [entry for entry in BINARIES if not entry.rustc_flags]
    packages = [arg for entry in ordinary for arg in ("-p", entry.package)]
    binaries = [arg for entry in ordinary for arg in ("--bin", entry.binary)]
    with (
        stage_build(stage) as temporary,
        tempfile.TemporaryFile() as messages,
    ):
        # Only the final links need a private target. Both stages and later
        # invocations still share the Cargo build directory and its cache.
        staging = Path(temporary) / (target or "") / "release"
        cargo_args.extend(("--target-dir", temporary))
        if build_dir:
            cache_info = build_dir.lstat()
            cargo_args.append("--message-format=json-render-diagnostics")
        v8_config = v8_source_config(workspace, manifest, cache)
        env["V8_FROM_SOURCE"] = "0"
        env.update(v8_artifacts(workspace, cache, env))
        release_lock = Path(temporary) / "Cargo.lock"
        release_lock.write_bytes(b"[[package]]\n".join(sections))
        cargo_config = [
            *v8_config,
            "--config",
            f"resolver.lockfile-path={json.dumps(str(release_lock))}",
        ]
        # Cargo's job count doesn't lift the release profile's four-unit cap
        # within each crate. Limit incremental codegen to the large local
        # crates to reuse work across edits without caching the whole graph.
        if args.jobs > 4:
            overrides = []
            if "CARGO_PROFILE_RELEASE_CODEGEN_UNITS" not in env:
                overrides.append(f"codegen-units={min(args.jobs, 16)}")
            if "CARGO_INCREMENTAL" not in env and "CARGO_PROFILE_RELEASE_INCREMENTAL" not in env:
                overrides.append("incremental=true")
            for package in ("codex-core", "codex-app-server", "codex-exec", "codex-tui", "codex-cli"):
                for option in overrides:
                    cargo_config.extend(("--config", f"profile.release.package.{package}.{option}"))

        def cargo(command: str, *options: str) -> None:
            subprocess.run(
                ["cargo", *cargo_config, command, *cargo_args, *options],
                cwd=workspace,
                env=env,
                check=True,
                pass_fds=(lock,),
                stdout=messages if build_dir else None,
            )

        # Don't certify an old build if either of the new stages fails
        (output_dir / BUILD_RECORD).unlink(missing_ok=True)
        cargo("build", *packages, *binaries)
        # Per-binary linker flags avoid rebuilding the other binaries. The voice
        # host uses the GStreamer runtime shipped beside it in the package.
        for entry in BINARIES:
            if not entry.rustc_flags:
                continue
            cargo("rustc", "-p", entry.package, "--bin", entry.binary, "--", *entry.rustc_flags)

        # A native build.target in Cargo's config also adds a triple to the
        # output path. Keep the public path in sync with the installer even when
        # the caller didn't set CARGO_BUILD_TARGET.
        triple = target or f"{platform.machine()}-unknown-linux-gnu"
        if not target and (Path(temporary) / triple / "release/codex").is_file():
            staging = Path(temporary) / triple / "release"
        record_build(
            staging, version, triple,
            env["STABLE_GIT_COMMIT"], env["CODEX_HARNESS_SOURCE_ID"],
        )
        if source_fingerprint(workspace.parent, *outputs) != env["CODEX_HARNESS_SOURCE_ID"] or (
            use_head and head(workspace) != env["STABLE_GIT_COMMIT"]
        ):
            raise SystemExit("Sources changed during the build. Rebuild before installing.")
        publish(staging, output_dir)
        if build_dir:
            try:
                prune_cache(build_dir, messages, args.cache_limit_gib * 2**30, cache_info)
            except BlockingIOError:
                print(f"Skipping cleanup while Cargo is using {build_dir}", file=sys.stderr)
            except (OSError, ValueError, KeyError, TypeError) as error:
                print(f"Warning: couldn't prune {build_dir}: {error}", file=sys.stderr)

    print(f"Built Codex {version} ({env['STABLE_GIT_COMMIT']}) in {output_dir}:")
    print(f"Source identity: {env['CODEX_HARNESS_SOURCE_ID']}")
    for entry in BINARIES:
        print(f"  {output_dir / entry.binary}", flush=True)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except subprocess.CalledProcessError as error:
        raise SystemExit(error.returncode)
    except KeyboardInterrupt:
        raise SystemExit(130)
