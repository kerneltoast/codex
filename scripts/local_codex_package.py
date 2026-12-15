"""Binaries built together and installed together in a local Codex package."""

from contextlib import ExitStack
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
from typing import NamedTuple


class BuiltBinary(NamedTuple):
    package: str
    binary: str
    destination: str
    rustc_flags: tuple[str, ...] = ()


BINARIES = (
    BuiltBinary("codex-cli", "codex", "bin/codex"),
    BuiltBinary("codex-code-mode-host", "codex-code-mode-host", "bin/codex-code-mode-host"),
    BuiltBinary("codex-exec-server-cli", "codex-exec-server", "bin/codex-exec-server"),
    BuiltBinary("codex-bwrap", "bwrap", "codex-resources/bwrap"),
    BuiltBinary(
        "codex-voice-host",
        "codex-voice-host",
        "codex-resources/voice/bin/codex-voice-host",
        ("-C", "link-arg=-Wl,-rpath,$ORIGIN/../lib"),
    ),
)


BUILD_RECORD = ".sultan-build.json"
VOICE = "codex-resources/voice"
HOST = f"{VOICE}/bin/codex-voice-host"
PLUGINS = tuple(
    f"lib/gstreamer-1.0/libgst{name}.so"
    for name in ("app", "audioconvert", "audioresample", "coreelements", "opus", "rtp", "rtpmanager")
)
LAYOUT = {
    "layoutVersion": 1,
    "variant": "codex",
    "entrypoint": "bin/codex",
    "execServer": "bin/codex-exec-server",
    "resourcesDir": "codex-resources",
    "pathDir": "codex-path",
}


def digest(path: Path) -> str:
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def record_build(output: Path, version: str, target: str, commit: str, source: str) -> None:
    """Hash the five binaries before publishing any of them."""
    if any(not (output / entry.binary).is_file() for entry in BINARIES):
        raise SystemExit(
            f"Missing release binaries in {output}. Check the Cargo target or set CARGO_BUILD_TARGET."
        )
    record = dict(
        version=version, target=target, commit=commit, source=source,
        sha256={entry.destination: digest(output / entry.binary) for entry in BINARIES},
    )
    save_record(output / BUILD_RECORD, record)


def save_record(path: Path, record: dict) -> None:
    with tempfile.NamedTemporaryFile("w", dir=path.parent, delete=False) as file:
        json.dump(record, file)
    os.replace(file.name, path)


def require(valid: bool, message: str) -> None:
    if not valid:
        raise ValueError(message)


def check_seed(seed: Path, target: str) -> None:
    # An official musl package also uses the GNU voice host and runtime
    require(target == f"{platform.machine()}-unknown-linux-gnu", f"Not a native target: {target}")
    info = json.loads((seed / "codex-package.json").read_text())
    require(all(info.get(k) == v for k, v in LAYOUT.items()), "Unknown package layout")
    require(info.get("target") in (target, target.removesuffix("gnu") + "musl"), "Wrong seed target")
    for entry in BINARIES:
        parent = (seed / entry.destination).parent
        require(parent.resolve() == parent, f"Invalid binary directory: {parent}")
    voice = seed / VOICE / "manifest.json"
    require(voice.resolve() == voice and voice.is_file(), "Missing voice manifest")


def native_file(path: Path, *, executable: bool) -> None:
    require(path.is_file() and path.resolve() == path, f"Missing native file: {path}")
    if executable:
        require(os.access(path, os.X_OK), f"Not executable: {path}")
    with path.open("rb") as file:
        header = file.read(20)
    # Linux x86-64 and AArch64 packages use 64-bit little-endian ELF files
    machine = {"x86_64": 62, "aarch64": 183}.get(platform.machine())
    require(
        machine is not None and header[:7] == b"\x7fELF\x02\x01\x01"
        and int.from_bytes(header[18:20], "little") == machine,
        f"Wrong native architecture: {path}",
    )


def check_voice(stage: Path, manifest: dict, hashes: dict[str, str], target: str) -> None:
    require(manifest["schemaVersion"] == 1 and manifest["voiceTarget"] == target, "Wrong voice runtime")
    inventory = manifest["sha256"]
    required = {HOST, "bin/codex", f"{VOICE}/runtime.json", f"{VOICE}/sources.json"}
    require(required <= inventory.keys(), "Incomplete voice manifest")
    for name, expected in inventory.items():
        path = stage / name
        require(
            not Path(name).is_absolute() and path.resolve() == path and path.is_file(),
            f"Invalid resource: {name}",
        )
        if name in hashes:
            inventory[name] = hashes[name]
        else:
            require(digest(path) == expected, f"Resource checksum mismatch: {name}")

    # A stock package's libraries needn't come from the checkout we're building.
    # Check their receipt against the sources in that package.
    runtime = json.loads((stage / VOICE / "runtime.json").read_text())
    require(
        runtime["schemaVersion"] == 1 and runtime["target"] == target
        and runtime["sourceManifestSha256"] == inventory[f"{VOICE}/sources.json"]
        and sorted(runtime["plugins"]) == sorted(PLUGINS),
        "Incompatible voice runtime receipt",
    )
    libs = set()
    for entry in runtime["libraries"]:
        name = entry["path"]
        path = f"{VOICE}/{name}"
        require(
            re.fullmatch(r"lib/(?:gstreamer-1\.0/)?[A-Za-z0-9_+.-]+\.so(?:\.[0-9]+)*", name)
            and name not in libs and inventory[path] == entry["sha256"],
            f"Invalid runtime library: {name}",
        )
        native_file(stage / path, executable=False)
        libs.add(name)
    require({"lib/libgio-2.0.so.0", "lib/libgstreamer-1.0.so.0", *PLUGINS} <= libs, "Missing voice libraries")


def check_build(stage: Path, record: dict) -> None:
    host = stage / HOST
    dynamic = subprocess.check_output(["readelf", "-d", "--", host], text=True)
    require("[$ORIGIN/../lib]" in dynamic, "Missing voice host RUNPATH")
    commit, source, version = record["commit"], record["source"], record["version"]
    require(
        re.fullmatch(r"[0-9a-f]{40}", commit) and re.fullmatch(r"[0-9a-f]{64}", source),
        "Incomplete build identity",
    )
    # Even --version sets up CLI aliases. Don't touch the user's profile or
    # inherit library search paths from the build environment.
    with tempfile.TemporaryDirectory() as profile:
        def identify(binary: Path, flag: str) -> str:
            return subprocess.run(
                [binary, flag], env={"HOME": profile, "CODEX_HOME": profile, "PATH": os.defpath},
                cwd=profile, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                check=True, timeout=30,
            ).stdout.strip()

        require(identify(host, "--build-commit") == commit, "Voice host build commit mismatch")
        cli = identify(stage / "bin/codex", "--version")
        require(cli.splitlines() == [
            f"codex-cli {version}",
            f"Harness: {version}+sultan.{commit[:12]}.{source[:16]}",
            f"Source: {source}",
        ], "CLI build identity mismatch")


def finalize(stage: Path, output: Path, version: str, target: str, release_name: str) -> None:
    record = json.loads((output / BUILD_RECORD).read_text())
    require(record["version"] == version and record["target"] == target, "Build target or version changed")
    # The installer doesn't have to hold a Cargo lock or trust the age of any
    # single binary. All five copies must match the same successful build.
    for name in ["codex-path/rg", *(entry.destination for entry in BINARIES)]:
        native_file(stage / name, executable=True)
    hashes = {entry.destination: digest(stage / entry.destination) for entry in BINARIES}
    require(hashes == record["sha256"], "Incomplete build. Run build-sultan-codex.py again.")
    voice = stage / VOICE / "manifest.json"
    manifest = json.loads(voice.read_text())
    check_voice(stage, manifest, hashes, target)
    manifest.update(buildCommit=record["commit"], appVersion=version, appTarget=target)
    voice.write_text(json.dumps(manifest, indent=2) + "\n")
    package = stage / "codex-package.json"
    package.write_text(json.dumps(dict(LAYOUT, version=version, target=target), indent=2) + "\n")
    package.chmod(0o644)
    check_build(stage, record)

    # A busy machine can defer cleanup for several upgrades. Remember the
    # generation before publishing it, independently of any cleanup attempt.
    try:
        stamp = release_stamp(stage)
        if stamp is None:
            print(
                f"Can't verify ownership of {release_name}. Skipping automatic cleanup of this release.",
                file=sys.stderr,
            )
            return
        state = stage.parent.parent / HISTORY
        generations = load_history(state)
        generations[release_name] = stamp
        save_record(state, generations)
    except (OSError, ValueError) as error:
        # Cleanup is optional. Never replace an unreadable ownership record with
        # an empty one just to enroll the new generation.
        print(f"Can't record local release history: {error}. Keeping {release_name}.", file=sys.stderr)


HISTORY = ".sultan-generations.json"


def load_history(state: Path) -> dict:
    if not present(state):
        return {}
    require(stat.S_ISREG(state.lstat().st_mode), "Invalid local release history")
    try:
        generations = json.loads(state.read_text())
    except ValueError as error:
        raise ValueError(f"Invalid local release history: {state}") from error
    require(isinstance(generations, dict), "Invalid local release history")
    return generations


def present(path: Path) -> bool:
    try:
        path.lstat()
    except FileNotFoundError:
        return False
    return True


def dedicated_daemon(state: Path) -> bool:
    return present(state / "daemon.pid") or present(state / "daemon-updater.pid")


def legacy_daemon(home: Path) -> bool:
    # Match the daemon's package selection even for dangling marker links
    state = home / "app-server-daemon"
    return not dedicated_daemon(state) and (
        present(state / "app-server.pid") or present(state / "app-server-updater.pid")
        or (
            present(home / "packages/standalone/current")
            and not present(state / "daemon.stderr.log")
            and not present(state / "daemon-updater.stderr.log")
            and (present(state / "app-server.stderr.log") or present(state / "app-server-updater.stderr.log"))
        )
    )


def old_alias(current: Path, canonical: Path) -> bool:
    # Previous installers created two real directories around one link
    binary = current / "bin/codex"
    return (
        current.is_dir() and not current.is_symlink() and not binary.parent.is_symlink()
        and list(current.iterdir()) == [binary.parent] and binary.parent.is_dir()
        and list(binary.parent.iterdir()) == [binary]
        and binary.is_symlink() and binary.readlink() == canonical / "bin/codex"
    )


def link_home(home: Path, canonical: Path) -> None:
    state = home / "app-server-daemon"
    root = home / "packages/app-server-daemon"
    current = root / "current"

    def eligible() -> bool:
        if home.resolve() != home or any(p.is_symlink() for p in (state, root.parent, root)):
            return False
        if present(root / "install.lock.d"):
            return False
        if present(current):
            return old_alias(current, canonical)
        return not dedicated_daemon(state) and not legacy_daemon(home)

    if current.is_symlink() and current.readlink() == canonical:
        return
    if not eligible():
        print(f"Not relinking {home}: independent daemon selection", file=sys.stderr)
        return

    # Take the lifecycle and installation locks in the daemon's order. A
    # concurrent update can install a managed selection before we get here.
    with ExitStack() as stack:
        for path in (state / "daemon.lock", root / "install.lock"):
            path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
            fd = os.open(path, os.O_CREAT | os.O_WRONLY | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
            stack.callback(os.close, fd)
            require(stat.S_ISREG(os.fstat(fd).st_mode), f"Invalid lock: {path}")
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if not eligible():
            return
        # The daemon has to be able to replace current with a single rename
        if not present(current):
            current.symlink_to(canonical)
        else:
            # Never recursively remove a directory found at current. Only
            # discard the old alias if the exchange preserved its contents.
            temp = Path(tempfile.mkdtemp(dir=root))
            link = temp / "current"
            link.symlink_to(canonical)
            try:
                subprocess.run(["mv", "-T", "--exchange", "--no-copy", link, current], check=True)
            except subprocess.CalledProcessError as error:
                link.unlink()
                temp.rmdir()
                raise ValueError(f"Can't atomically upgrade the old daemon alias at {current}") from error
            require(old_alias(link, canonical), f"Unexpected contents preserved in {link}")
            (link / "bin/codex").unlink()
            (link / "bin").rmdir()
            link.rmdir()
            temp.rmdir()
        print(f"Pointed {current} at {canonical}")


def release_stamp(path: Path) -> str | None:
    # Don't infer ownership from a version or package manifest. Track the
    # original files and their change times outside the package so a daemon
    # copying this release doesn't inherit the installer's bookkeeping.
    fingerprint = hashlib.sha256()

    def visit(folder: Path) -> bool:
        for child in sorted(folder.iterdir()):
            info = child.lstat()
            if info.st_uid != os.getuid():
                return False
            if stat.S_ISDIR(info.st_mode):
                if not visit(child):
                    return False
            elif stat.S_ISLNK(info.st_mode):
                if child != path / "codex" or str(child.readlink()) != "bin/codex":
                    return False
            elif not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                return False
            fingerprint.update(os.fsencode(child.relative_to(path)) + b"\0")
            fingerprint.update(f"{info.st_dev}:{info.st_ino}:{info.st_ctime_ns};".encode())
        return True

    if not stat.S_ISDIR(path.lstat().st_mode) or not visit(path):
        return None
    return fingerprint.hexdigest()


def running_releases(releases: Path) -> set[Path]:
    running = set()
    for process in Path("/proc").iterdir():
        if not process.name.isdigit():
            continue
        try:
            try:
                exe = (process / "exe").readlink()
            except OSError:
                name = (process / "comm").read_bytes().rstrip()
                if name.startswith(b"codex") or name in (b"bwrap", b"rg"):
                    if b"State:\tZ" not in (process / "status").read_bytes():
                        raise ValueError(f"Cannot identify the executable of {process.name}")
                continue
        except FileNotFoundError:
            continue
        if exe.is_relative_to(releases):
            running.add(releases / exe.relative_to(releases).parts[0])
    return running


def prune(selected: Path, previous: Path) -> None:
    releases = selected.parent
    state = releases.parent / HISTORY
    generations = load_history(state)

    # A process on another machine or hidden from procfs can still need every
    # helper in the package. Skip cleanup if we can't check locally.
    fs = subprocess.run(["df", "-lP", releases], capture_output=True, check=True)
    mountinfo = Path("/proc/self/mountinfo").read_bytes()
    require(not fs.stderr and mountinfo and b"hidepid=" not in mountinfo, "Cannot check for running clients")
    mounts = [
        Path(os.fsdecode(re.sub(rb"\\([0-7]{3})", lambda m: bytes([int(m[1], 8)]), line.split()[4])))
        for line in mountinfo.splitlines()
    ]
    running = running_releases(releases)
    for name, stamp in list(generations.items()):
        path = releases / name
        if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+[-a-zA-Z0-9.]*-sultan-(x86_64|aarch64)-unknown-linux-gnu\.[a-zA-Z0-9]{6}", name):
            continue
        if path in (selected, previous) or path in running:
            continue
        if not present(path):
            del generations[name]
            continue
        if any(mount.is_relative_to(path) for mount in mounts):
            continue
        if not stamp or release_stamp(path) != stamp:
            continue
        # Move the release out of the launch path before the final check.
        # Restore its name on uncertainty, but not after deletion starts.
        container = Path(tempfile.mkdtemp(dir=releases, prefix=".retired-"))
        retired = container / "release"
        try:
            path.rename(retired)
            now = running_releases(releases)
            if path in now or container in now or release_stamp(retired) != stamp:
                retired.rename(path)
                container.rmdir()
                continue
        except BaseException:
            if present(retired):
                retired.rename(path)
            container.rmdir()
            raise
        shutil.rmtree(container)
        del generations[name]
        print(f"Removed {path}")
    save_record(state, generations)


def interrupt_cleanup(signum: int, _frame) -> None:
    raise InterruptedError(f"Cleanup interrupted by signal {signum}")


if __name__ == "__main__":
    try:
        match sys.argv[1:]:
            case []:
                for entry in BINARIES:
                    print(f"{entry.binary}:{entry.destination}")
            case ["seed", seed, target]:
                check_seed(Path(seed), target)
            case ["finalize", staging, output, version, target, name]:
                finalize(Path(staging).resolve(), Path(output), version, target, name)
            case ["prune", selected, previous]:
                for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
                    signal.signal(sig, interrupt_cleanup)
                prune(Path(selected).resolve(), Path(previous))
            case ["link", home, canonical]:
                link_home(Path(home), Path(canonical))
            case ["legacy", home]:
                if dedicated_daemon(Path(home) / "app-server-daemon"):
                    sys.exit(2)
                sys.exit(0 if legacy_daemon(Path(home)) else 1)
            case _:
                raise ValueError("Unknown local package operation")
    except (OSError, KeyError, ValueError, TypeError, subprocess.SubprocessError) as error:
        raise SystemExit(f"Local Codex package: {error}") from error
