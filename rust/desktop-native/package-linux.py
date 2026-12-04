#!/usr/bin/env python3
"""Assemble the Linux x64 desktop development archive from a built T3 checkout."""
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
NATIVE = ROOT / "rust/desktop-native"
STEM = "t3-desktop-native-linux-x64"
NODE_VERSION = "26.13.1"
NODE = f"node-v{NODE_VERSION}-linux-x64"
# https://nodejs.org/dist/v26.13.1/SHASUMS256.txt
NODE_ARCHIVE_HASH = "5c063e46bab0fbc1c17cc445d7ff129cbdcd0471be6ed83b6ab864f8143bc864"
NOTICE = re.compile(r"^(LICENSE|LICENCE|COPYING|COPYRIGHT|NOTICE|UNLICENSE|OFL|UFL|PATENTS|THIRD[-_]PARTY)([._ -]|$)", re.I)
DIST = ROOT / "apps/server/dist"


def run(*args, cwd=ROOT, env=None, capture=False):
    return subprocess.run(args, cwd=cwd, env=env, check=True, text=True,
                          stdout=subprocess.PIPE if capture else None).stdout


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def read_json(path):
    return json.loads(path.read_text())


def copy(source, target):
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, target)


def official_node(cache, work):
    name = NODE + ".tar.xz"
    archive = cache / name
    if not archive.exists():
        download = work / name
        run("curl", "--fail", "--location", "--silent", "--show-error", "--retry", "2",
            f"https://nodejs.org/dist/v{NODE_VERSION}/{name}", "-o", download)
        if sha256(download) != NODE_ARCHIVE_HASH:
            raise ValueError("Downloaded Node archive does not match the official SHA-256.")
        download.replace(archive)
    elif sha256(archive) != NODE_ARCHIVE_HASH:
        raise ValueError(f"Cached archive checksum mismatch: {archive}")
    run("tar", "-xJf", archive, "-C", work)
    node = work / NODE
    version = run(node / "bin/node", "-p", "process.version+' '+process.platform+' '+process.arch", capture=True)
    if version.strip() != f"v{NODE_VERSION} linux x64":
        raise ValueError("Unexpected Node target.")
    return node


def build_environment(cache, work, node):
    env = dict(os.environ)
    env.update(PATH=f"{node}/bin:{env['PATH']}", CARGO_BUILD_JOBS="1", npm_config_cache=str(cache / "npm"))
    env.setdefault("CARGO_TARGET_DIR", str(cache / "cargo-target"))
    versions = {
        "pnpm": read_json(ROOT / "package.json")["packageManager"].removeprefix("pnpm@"),
        "vite-plus": read_json(ROOT / "node_modules/vite-plus/package.json")["version"],
        "esbuild": read_json(ROOT / "scripts/node_modules/esbuild/package.json")["version"],
    }
    tools = cache / ("build-tools-" + "-".join(versions.values()))
    if not tools.is_dir():
        prefix = work / "tools"
        run(node / "bin/npm", "install", "--prefix", prefix, "--ignore-scripts", "--no-fund", "--no-audit",
            *[f"{name}@{version}" for name, version in versions.items()], cwd=work, env=env)
        prefix.rename(tools)
    binaries = tools / "node_modules/.bin"
    # pnpm's npm fallback is a shebangless shell program. Vite+ uses exec directly to check its version.
    shim = work / "pnpm"
    shim.write_text('#!/bin/sh\nexec ' + shlex.quote(str(binaries / "pnpm")) + ' "$@"\n')
    shim.chmod(0o755)
    env["PATH"] = f"{work}:{node}/bin:{binaries}:{os.environ['PATH']}"
    for binary, package in [("pnpm", "pnpm"), ("esbuild", "esbuild")]:
        if run(binary, "--version", cwd=work, env=env, capture=True).strip() != versions[package]:
            raise ValueError(f"Unexpected {binary} version")
    return env


def release(work, env):
    manifest = ["--locked", "--features", "bundled-runtime", "--manifest-path", str(NATIVE / "Cargo.toml")]
    events = work / "cargo-release.jsonl"
    with events.open("w") as stream:
        subprocess.run(["cargo", "build", "--release", "--jobs", "1", *manifest, "--message-format=json-render-diagnostics"],
                       cwd=ROOT, env=env, stdout=stream, check=True)
    compiled = set()
    binary = None
    for line in events.read_text().splitlines():
        event = json.loads(line)
        if event["reason"] == "compiler-artifact":
            compiled.add(event["package_id"])
            if event["target"]["name"] == "t3-desktop-native" and event.get("executable"):
                binary = Path(event["executable"])
    if not binary:
        raise ValueError("Cargo did not report a bundled desktop executable.")
    check_elf(binary)
    metadata = json.loads(run("cargo", "metadata", *manifest, "--format-version", "1", "--filter-platform",
                              "x86_64-unknown-linux-gnu", env=env, capture=True))
    packages = [p for p in metadata["packages"] if p["id"] in compiled and p["id"] != metadata["resolve"]["root"]]
    return binary, packages


def check_elf(binary):
    with binary.open("rb") as stream:
        header = stream.read(20)
    if header[:6] != b"\x7fELF\x02\x01" or header[18:20] != b"\x3e\x00":
        raise ValueError(f"Expected x86-64 ELF executable: {binary}")


def notices(directory):
    return sorted(p for p in directory.iterdir() if p.is_file() and NOTICE.match(p.name))


def rust_notices(packages, licenses):
    inventory, identifiers = [], set()
    for package in sorted(packages, key=lambda p: (p["name"], p["version"])):
        name = package["name"]
        dirname = f"{name}-{package['version']}"
        document = package.get("license") or package.get("license_file") or "see source notices"
        inventory.append(f"{dirname}  {document}")
        identifiers.update(re.findall(r"[A-Za-z0-9][A-Za-z0-9.\-+]*", package.get("license") or ""))
        folder = Path(package["manifest_path"]).parent
        output = licenses / dirname
        for notice in notices(folder):
            copy(notice, output / notice.name)
        if package.get("license_file"):
            notice = folder / package["license_file"]
            copy(notice, output / notice.name)
        if (package.get("source") or "").startswith("git+"):
            repo = next((p for p in [folder, *folder.parents] if (p / ".git").exists()), None)
            if repo and repo != folder:
                for notice in notices(repo):
                    copy(notice, output / ("repository-" + notice.name))
        if name == "epaint_default_fonts":
            for notice in (folder / "fonts").glob("*.txt"):
                copy(notice, output / "fonts" / notice.name)
        if name == "craft-ui-contract":
            copy(folder / "fonts/inter/OFL.txt", output / "fonts/Inter-OFL.txt")
            copy(folder / "icons/ATTRIBUTION.md", output / "icons/ATTRIBUTION.md")
            for icon in ["carbon", "lucide", "phosphor", "tabler"]:
                copy(folder / "icons" / icon / "LICENSE", output / "icons" / (icon + "-LICENSE"))
    (licenses / "dependencies.txt").write_text("\n".join(inventory) + "\n")
    for identifier in sorted(identifiers):
        template = ROOT / "third-party-licenses/spdx/v3.28.0" / (identifier + ".json")
        if template.is_file():
            target = licenses / "spdx" / (identifier + ".txt")
            target.parent.mkdir(exist_ok=True)
            target.write_text(read_json(template)["licenseText"] + "\n")


def bundle_bridge(runtime, licenses, work, env):
    metadata = work / "bridge.json"
    run("esbuild", NATIVE / "backend.mjs", "--platform=node", "--format=esm", "--bundle", "--minify",
        "--legal-comments=inline", f"--metafile={metadata}", f"--outfile={runtime / 'backend.mjs'}", env=env)
    packages = set()
    for source in read_json(metadata)["inputs"]:
        match = re.match(r"^(.*node_modules/(?:@[^/]+/)?[^/]+)/", source)
        if match:
            packages.add(ROOT / match[1])
    for directory in sorted(packages):
        package = read_json(directory / "package.json")
        for notice in notices(directory):
            copy(notice, licenses / "node" / package["name"] / package["version"] / notice.name)


def verify(archive, work, interpreter_hash):
    extracted = work / "extracted"
    extracted.mkdir()
    run("tar", "-xzf", archive, "-C", extracted)
    app = extracted / STEM
    runtime = app / "desktop-runtime"
    check_elf(app / "t3-desktop-native")
    node = runtime / "node"
    if not os.access(app / "t3-desktop-native", os.X_OK) or sha256(node) != interpreter_hash:
        raise ValueError("Extracted executables did not validate.")
    for item in ["LICENSE", f"licenses/node-runtime/{NODE_VERSION}/LICENSE", "licenses/dependencies.txt",
                 "licenses/spdx/MIT.txt", "desktop-runtime/server/apps/server/dist/bin.mjs",
                 "desktop-runtime/server/apps/server/dist/client/third-party-licenses.json"]:
        if not (app / item).stat().st_size:
            raise ValueError(f"Missing archive content: {item}")
    for pattern in ["craft-ui-contract-*/fonts/Inter-OFL.txt", "craft-ui-contract-*/icons/lucide-LICENSE",
                    "epaint_default_fonts-*/fonts/*.txt", "node/*/*/LICENSE*"]:
        if not next((app / "licenses").glob(pattern), None):
            raise ValueError(f"Missing archive notices: {pattern}")
    run(node, "--check", runtime / "backend.mjs")
    run(node, "-e", 'const p=require("node-pty").spawn("/bin/sh",["-c","printf native-pty-ok"]);'
        'let s="";p.onData(c=>s+=c);p.onExit(({exitCode})=>{process.exitCode=exitCode||Number(s!=="native-pty-ok")})',
        cwd=runtime / "server")


def main():
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        raise ValueError("Build this development package on Linux x86_64.")
    for item in ["bin.mjs", "client/index.html", "client/third-party-licenses.json"]:
        if not (DIST / item).is_file():
            raise ValueError("Missing compiled server assets. Run pnpm run build:desktop first.")
    cache = Path(os.environ.get("T3_NATIVE_PACKAGE_CACHE", f"/var/tmp/t3-desktop-native-{os.getuid()}")).resolve()
    cache.mkdir(mode=0o700, parents=True, exist_ok=True)
    info = cache.stat()
    if info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) & 0o022:
        raise ValueError("Use a private build cache owned by the current user.")
    output = ROOT / ".t3"
    output.mkdir(exist_ok=True)
    with (cache / "package.lock").open("a") as lock, tempfile.TemporaryDirectory(dir=cache) as folder:
        fcntl.flock(lock, fcntl.LOCK_EX)
        work = Path(folder)
        node = official_node(cache, work)
        env = build_environment(cache, work, node)
        result = work / "server-path"
        run(node / "bin/node", ROOT / "scripts/stage-desktop-native-server.mjs", result, cache, env=env)
        dependencies = Path(result.read_text()) / "node_modules"
        binary, packages = release(work, env)
        app = work / STEM
        runtime = app / "desktop-runtime"
        licenses = app / "licenses"
        copy(binary, app / "t3-desktop-native")
        copy(ROOT / "LICENSE", app / "LICENSE")
        copy(node / "bin/node", runtime / "node")
        copy(node / "LICENSE", licenses / "node-runtime" / NODE_VERSION / "LICENSE")
        bundle_bridge(runtime, licenses, work, env)
        copy(ROOT / "apps/server/package.json", runtime / "server/apps/server/package.json")
        for source, target in [(DIST, "server/apps/server/dist"), (dependencies, "server/node_modules")]:
            shutil.copytree(source, runtime / target, ignore=shutil.ignore_patterns("*.map"))
        rust_notices(packages, licenses)
        # Stage the final archive beside its destination for atomic publication across filesystems.
        with tempfile.TemporaryDirectory(dir=output) as pending:
            archive = Path(pending) / (STEM + ".tar.gz")
            run("tar", "--sort=name", "--hard-dereference", "--numeric-owner", "--owner=0", "--group=0",
                "--mtime=@0", "--use-compress-program=gzip -n", "-cf", archive, "-C", work, STEM)
            verify(archive, work, sha256(node / "bin/node"))
            destination = output / archive.name
            archive.replace(destination)
        print(f"{sha256(destination)}  {destination}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
