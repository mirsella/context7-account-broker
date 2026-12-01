"""Verify that stock OpenCode V2 loads the packaged plugin and connects its MCP."""

import base64
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen


def smoke(tarball):
    with tempfile.TemporaryDirectory(prefix="context7-opencode-") as directory:
        root = Path(directory)
        project = root / "project"
        project.mkdir()
        env = {
            **{
                key: value
                for key, value in os.environ.items()
                if not key.startswith(("OPENCODE_", "GIT_"))
            },
            "HOME": str(root),
            **{
                f"XDG_{kind}_HOME": str(root / kind.lower())
                for kind in ("CACHE", "CONFIG", "DATA", "STATE")
            },
            "OPENCODE_DB": ":memory:",
        }
        password = secrets.token_hex(16)
        env.update(OPENCODE_PASSWORD=password, OPENCODE_SERVER_PASSWORD=password)
        auth = base64.b64encode(f"opencode:{password}".encode()).decode()
        subprocess.run(
            ["npm", "install", "--no-audit", "--no-fund", "--ignore-scripts", tarball],
            cwd=project,
            env=env,
            check=True,
            timeout=60,
        )
        plugin = project / "node_modules/@mirsella/context7-account-broker"
        (project / "opencode.json").write_text(json.dumps({"plugins": [str(plugin)]}))
        accounts = root / "config/context7-account-broker/accounts.json"
        accounts.parent.mkdir(mode=0o700, parents=True)
        # Discovery and tools/list are offline; no real API key is needed.
        accounts.write_text(
            '{"version":1,"accounts":[{"name":"smoke","apiKey":"ctx7sk-smoke"}]}'
        )
        accounts.chmod(0o600)
        with (
            (root / "broker.log").open("w+") as broker_log,
            (root / "opencode.log").open("w+") as opencode_log,
            # Keep ownership of the shared broker so it cannot outlive this test.
            subprocess.Popen(
                [plugin / "vendor/context7-account-broker", "__serve"],
                cwd=project,
                env=env,
                stderr=broker_log,
            ) as broker,
            subprocess.Popen(
                [
                    "opencode",
                    "--print-logs",
                    "serve",
                    "--hostname",
                    "127.0.0.1",
                    "--port",
                    "0",
                ],
                cwd=project,
                env=env,
                stdout=subprocess.PIPE,
                stderr=opencode_log,
                text=True,
            ) as opencode,
        ):
            try:
                # The CI step has an outer timeout in case the server never produces a URL.
                for line in opencode.stdout:
                    if "http://127.0.0.1:" in line:
                        url = line.split()[-1]
                        break
                else:
                    raise RuntimeError("OpenCode exited before listening")

                query = urlencode({"location[directory]": project})

                def api(path):
                    request = Request(
                        f"{url}{path}?{query}",
                        headers={"Authorization": f"Basic {auth}"},
                    )
                    try:
                        with urlopen(request, timeout=20) as response:
                            return json.load(response)
                    except HTTPError as error:
                        raise RuntimeError(
                            f"{path}: HTTP {error.code}: {error.read().decode(errors='replace')}"
                        ) from error

                # Resolve the location and start its services without changing the repo.
                api("/api/vcs")
                deadline = time.monotonic() + 30
                while True:
                    plugins = api("/api/plugin")["data"]
                    servers = api("/api/mcp")["data"]
                    plugin_state = next(
                        (
                            item["state"]
                            for item in plugins
                            if item.get("id") == "@mirsella/context7-account-broker"
                        ),
                        {},
                    )
                    mcp_state = next(
                        (
                            item["status"]
                            for item in servers
                            if item["name"] == "context7-broker"
                        ),
                        {},
                    )
                    if (
                        plugin_state.get("status") == "active"
                        and mcp_state.get("status") == "connected"
                    ):
                        print(
                            "Packed Context7 plugin is active and its MCP is connected in OpenCode V2."
                        )
                        break
                    if (
                        time.monotonic() >= deadline
                        or mcp_state.get("status") == "failed"
                    ):
                        raise RuntimeError(
                            f"Context7 plugin: {plugin_state!r}; MCP: {mcp_state!r}"
                        )
                    time.sleep(0.25)
            except Exception:
                for log in (opencode_log, broker_log):
                    log.seek(0)
                    print(log.read(), file=sys.stderr)
                raise
            finally:
                for process in (opencode, broker):
                    if process.poll() is None:
                        process.terminate()
                        try:
                            process.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            process.kill()
                            process.wait()


if __name__ == "__main__":
    smoke(str(Path(sys.argv[1]).resolve(strict=True)))
