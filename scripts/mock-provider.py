#!/usr/bin/env python3
"""A deterministic OpenAI-shaped provider for live TUI tests.

The harness only talks to providers through its provider contract, and the
Command Code extension takes its base URL from `CMD_API_BASE`. Pointing that at
this server gives the real binary a provider whose answers are scripted, so
compaction can be exercised in a real terminal without a paid model and without
running out of a free quota.

Endpoints:
  GET  /provider/v1/models               catalog with one free model
  POST /provider/v1/chat/completions     SSE chat completions

Behaviour:
  * a request whose body mentions a compaction summary is answered with a
    structured summary (the actual title is copied from the focus line);
  * a request whose last user message contains `RUN-BASH: <command>` is answered
    with one `bash` tool call carrying that command, so a terminal test can prove
    where a tool runs; once the request carries the tool's result the next answer
    is ordinary text;
  * a request for an ordinary answer is answered with `MOCK-ANSWER`;
  * if `--overflow-file` exists, the next request fails with an HTTP 400 that
    reports a context overflow, then the file is removed (one-shot, so a test can
    prove the runtime compacts and retries exactly once);
  * every request is appended to `--log` as one JSON line, so a test can assert
    what the harness actually sent.

Usage:
  scripts/mock-provider.py --port 8917 --log /tmp/mock-requests.jsonl
"""

import argparse
import json
import os
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODEL_ID = "mock/free-model:free"
SUMMARY_MARKER = "You compact a coding-agent conversation"
TOOL_MARKER = "RUN-BASH: "


def tool_command(messages: list) -> str:
    """The command the last user message asks the model to run, if any."""
    for message in reversed(messages):
        if message.get("role") != "user":
            continue
        content = message.get("content", "")
        text = content if isinstance(content, str) else "".join(
            part.get("text", "") for part in content if isinstance(part, dict)
        )
        if TOOL_MARKER in text:
            return text.split(TOOL_MARKER, 1)[1].splitlines()[0].strip()
        return ""
    return ""


def has_tool_result(messages: list) -> bool:
    return any(message.get("role") == "tool" for message in messages)


def summary_text(body: str) -> str:
    focus = ""
    marker = "Focus requested by the user for this compaction: "
    if marker in body:
        focus = body.split(marker, 1)[1].splitlines()[0].strip()
    objective = f"Honour the focus: {focus}." if focus else "Continue the session."
    return (
        "## Objective\n"
        f"{objective}\n\n"
        "## Requirements and constraints\n"
        "Keep the markers the tests assert on: MOCK-MARKER-77.\n\n"
        "## Decisions\n"
        "The mock provider answered every ordinary request.\n\n"
        "## Work completed\n"
        "Earlier turns were summarized by this checkpoint.\n\n"
        "## Current state\n"
        "The summary replaces the covered messages in future requests.\n\n"
        "## Open tasks\n"
        "None.\n\n"
        "## By the way\n"
        "A section the template does not ask for, to prove validation is not a parser.\n"
    )


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):  # keep the test output quiet
        pass

    # ------------------------------------------------------------ catalog

    def do_GET(self):
        if not self.path.endswith("/models"):
            self.send_error(404)
            return
        catalog = {
            "object": "list",
            "data": [
                {
                    "id": MODEL_ID,
                    "name": "Mock Free",
                    "context_length": 8_000,
                    "supported_endpoints": ["/chat/completions"],
                }
            ],
        }
        body = json.dumps(catalog).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    # ---------------------------------------------------------- completion

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        raw = self.rfile.read(length).decode("utf-8", "replace")
        try:
            request = json.loads(raw)
        except json.JSONDecodeError:
            request = {}
        messages = request.get("messages", [])
        body = "\n".join(
            content.get("text", "")
            for message in messages
            for content in (
                message["content"]
                if isinstance(message.get("content"), list)
                else [{"text": message.get("content", "")}]
            )
            if isinstance(content, dict)
        )
        with self.server.log_lock:
            self.server.requests.append(
                {
                    "messages": len(messages),
                    "tools": len(request.get("tools") or []),
                    "summary": SUMMARY_MARKER in body,
                    "focus": self.server.focus_of(body),
                }
            )
            with open(self.server.log, "a", encoding="utf-8") as handle:
                handle.write(json.dumps(self.server.requests[-1]) + "\n")

        if self.server.overflow_file and os.path.exists(self.server.overflow_file):
            os.remove(self.server.overflow_file)
            payload = {
                "error": {
                    "message": "This model's maximum context length is 8000 tokens",
                    "type": "invalid_request_error",
                    "code": "context_length_exceeded",
                }
            }
            encoded = json.dumps(payload).encode()
            self.send_response(400)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)
            return

        command = tool_command(messages)
        if command and not has_tool_result(messages):
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("cache-control", "no-cache")
            self.send_header("connection", "close")
            self.end_headers()
            self.emit(
                {
                    "choices": [
                        {
                            "index": 0,
                            "delta": {
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": "call_mock_bash",
                                        "type": "function",
                                        "function": {
                                            "name": "bash",
                                            "arguments": json.dumps(
                                                {"command": command}
                                            ),
                                        },
                                    }
                                ]
                            },
                            "finish_reason": None,
                        }
                    ]
                }
            )
            self.emit(
                {
                    "choices": [
                        {"index": 0, "delta": {}, "finish_reason": "tool_calls"}
                    ],
                    "usage": {
                        "prompt_tokens": 100,
                        "completion_tokens": 20,
                        "total_tokens": 120,
                    },
                }
            )
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
            return

        text = summary_text(body) if SUMMARY_MARKER in body else "MOCK-ANSWER"
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.send_header("connection", "close")
        self.end_headers()
        # One reasoning delta, then the answer in three deltas and a terminal
        # chunk with usage, like the real gateway.
        self.emit(
            {
                "choices": [
                    {
                        "index": 0,
                        "delta": {"reasoning": "checking the request"},
                        "finish_reason": None,
                    }
                ]
            }
        )
        for chunk in (text[: len(text) // 3], text[len(text) // 3 : 2 * len(text) // 3], text[2 * len(text) // 3 :]):
            self.emit(
                {
                    "choices": [
                        {"index": 0, "delta": {"content": chunk}, "finish_reason": None}
                    ]
                }
            )
        self.emit(
            {
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                "usage": {
                    "prompt_tokens": 100,
                    "completion_tokens": 20,
                    "total_tokens": 120,
                },
            }
        )
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

    def emit(self, payload):
        self.wfile.write(f"data: {json.dumps(payload)}\n\n".encode())
        self.wfile.flush()


class Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def focus_of(self, body: str) -> str:
        marker = "Focus requested by the user for this compaction: "
        return body.split(marker, 1)[1].splitlines()[0].strip() if marker in body else ""


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=8917)
    parser.add_argument("--log", default="/tmp/mock-requests.jsonl")
    parser.add_argument("--overflow-file", default="")
    parser.add_argument("--ready-file", default="")
    args = parser.parse_args()

    open(args.log, "w", encoding="utf-8").close()
    server = Server(("127.0.0.1", args.port), Handler)
    server.log = args.log
    server.overflow_file = args.overflow_file
    server.requests = []
    server.log_lock = threading.Lock()
    if args.ready_file:
        with open(args.ready_file, "w", encoding="utf-8") as handle:
            handle.write(str(args.port))
    print(f"mock provider on http://127.0.0.1:{args.port}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
