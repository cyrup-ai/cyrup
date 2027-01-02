#!/usr/bin/env python3
"""Runs the test kit of the Agent Client Protocol against cyrup, with a pretend model.

    python3 .github/acp-kit/run.py --kit ACP_TCK_CHECKOUT --cyrup target/debug/cyrup [-- KIT_ARGS]

The kit is https://github.com/agentclientprotocol/acp-tck, and needs uv. Nothing leaves the computer
but the download of the kit's Python packages. Exits with the kit's own code: 0 when cyrup conforms.
"""

import argparse
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


class Model(BaseHTTPRequestHandler):
    """Answers as an OpenAI-compatible model does: it runs a command, writes a file, and says
    three words, or says many slow ones for a prompt that the kit wants to cancel."""

    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        asked = json.dumps([m for m in body["messages"] if m["role"] == "user"][-1:]).lower()
        slow = "explain" in asked or "detailed" in asked
        tools = not slow and body.get("tools") and body["messages"][-1]["role"] == "user"
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()
        try:
            if tools:
                calls = [
                    call(0, "bash", command="echo one; echo two >&2; exit 3"),
                    call(1, "write", path="kit.txt", content=f"{time.time()}\n"),
                ]
                self.event(choices=[choice({"role": "assistant", "tool_calls": calls})])
            for n in range(100 if slow else 0 if tools else 3):
                self.event(choices=[choice({"role": "assistant", "content": f"word{n} "})])
                time.sleep(0.1 if slow else 0.01)
            usage = {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
            self.event(choices=[choice({}, "tool_calls" if tools else "stop")])
            self.event(choices=[], usage=usage)
            self.wfile.write(b"data: [DONE]\n\n")
        except ConnectionError:
            pass  # The kit cancelled the prompt.

    def event(self, **fields):
        event = {"id": "x", "object": "chat.completion.chunk", "model": "m", **fields}
        self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
        self.wfile.flush()


def call(index, name, **arguments):
    """One call of a tool, with an ID that no other call has."""
    function = {"name": name, "arguments": json.dumps(arguments)}
    return {"index": index, "id": f"call_{time.time_ns()}_{index}", "type": "function", "function": function}


def choice(delta, finish=None):
    return {"index": 0, "delta": delta, "finish_reason": finish}


def main():
    args = argparse.ArgumentParser()
    args.add_argument("--kit", type=Path, required=True)
    args.add_argument("--cyrup", type=Path, required=True)
    args.add_argument("rest", nargs="*")
    args = args.parse_args()

    server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as scratch:
        home, project = Path(scratch, "home"), Path(scratch, "project")
        home.mkdir()
        project.mkdir()
        provider = {
            "name": "Pretend",
            "baseUrl": f"http://127.0.0.1:{server.server_port}/v1",
            "api": "openai-completions",
            "apiKey": "x",
            "models": [{"id": "m", "contextWindow": 100000, "input": ["text", "image"]}],
        }
        (home / "models.json").write_text(json.dumps({"providers": {"pretend": provider}}))
        settings = {"defaultProvider": "pretend", "defaultModel": "m"}
        (home / "settings.json").write_text(json.dumps(settings))
        env = {
            **os.environ,
            "CYRUP_AGENT_DIR": str(home),
            "CYRUP_CODING_AGENT_DIR": str(home),
            "CYRUP_TELEMETRY": "0",
            "CYRUP_SKIP_VERSION_CHECK": "1",
            "CYRUP_OFFLINE": "1",
            "NO_PROXY": "127.0.0.1,localhost",
            "no_proxy": "127.0.0.1,localhost",
        }
        kit = ["uv", "run", "--frozen", "--project", str(args.kit), "acp-tck"]
        agent = ["--agent-cwd", str(project), "--", str(args.cyrup.resolve()), "--acp"]
        sys.exit(subprocess.run([*kit, *args.rest, *agent], env=env).returncode)


if __name__ == "__main__":
    main()
