"""Installs a packaged appz-code with this repository's installer, as a user would, starts the
installed server, loads the web app from it and uninstalls it.

Usage: try-appz-code-release.py <folder holding one release archive>
"""

import functools, hashlib, http.server, os, pathlib, shutil, socket, subprocess, sys
import tempfile, threading, time, urllib.request

repo = pathlib.Path(__file__).resolve().parent.parent
[archive] = pathlib.Path(sys.argv[1]).glob("appz-code-*")
version = archive.name.split("-")[2]
windows = os.name == "nt"


class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, format, *args):
        pass


def run(command, env):
    done = subprocess.run(command, env=env, capture_output=True, text=True, encoding="utf-8", errors="replace")
    if done.returncode != 0:
        raise SystemExit(f"{command} exited {done.returncode}:\n{done.stdout}{done.stderr}")
    return done.stdout


def load(url, server):
    deadline = time.monotonic() + 90
    while True:
        try:
            with urllib.request.urlopen(url, timeout=5) as response:
                return response.read().decode()
        except OSError:
            if server.poll() is not None:
                raise SystemExit(f"the installed server exited with {server.returncode}")
            if time.monotonic() > deadline:
                raise SystemExit("the installed server never answered")
            time.sleep(0.5)


with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as temp:
    work = pathlib.Path(temp).resolve()
    release = work / "site" / f"appz-code-v{version}"
    release.mkdir(parents=True)
    shutil.copy(archive, release)
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    (release / "SHA256SUMS").write_text(f"{digest}  {archive.name}\n", newline="\n")
    handler = functools.partial(Quiet, directory=str(work / "site"))
    site = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=site.serve_forever, daemon=True).start()

    env = {k: v for k, v in os.environ.items() if not k.startswith(("T3CODE_", "APPZ_", "VITE_"))}
    env.update(
        APPZ_CODE_RELEASE_BASE_URL=f"http://127.0.0.1:{site.server_port}",
        APPZ_CODE_VERSION=version,
        APPZ_CODE_BIN_DIR=str(work / "bin"),
        APPZ_CODE_NO_PATH="1",
        T3CODE_INSTALL_BIN_DIR=str(work / "bin"),
        T3CODE_HOME=str(work / "home"),
    )
    public = repo / "apps" / "web" / "public"
    run(["pwsh", "-NoProfile", "-File", str(public / "install.ps1")] if windows else ["sh", str(public / "install.sh")], env)

    command = work / "bin" / ("appz-code.cmd" if windows else "appz-code")
    reported = run([str(command), "--version"], env).strip()
    assert version in reported, reported

    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    # Through the installed command, except on Windows, where stopping cmd would leave the server.
    started = work / "home" / "runtime" / "standalone" / version / "appz-code.exe" if windows else command
    server = subprocess.Popen(
        [str(started), "serve", "--port", str(port), "--no-browser", "--base-dir", str(work / "home")],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, env=env,
    )
    try:
        page = load(f"http://127.0.0.1:{port}/", server)
        assert '<div id="root"' in page, f"the server did not serve the web app: {page[:200]}"
    finally:
        server.kill()
        server.wait(timeout=30)
        site.shutdown()

    run([str(command), "uninstall", "--yes"], env)
    assert not command.exists(), "uninstall left the command behind"
    print(f"ok: {archive.name} installs, serves the web app and uninstalls")
