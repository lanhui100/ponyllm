#!/usr/bin/env python3
"""Acceptance tests for skills/ponyllm-gateway-ops/scripts/gateway_ops.py."""

from __future__ import annotations

import http.server
import json
import os
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "skills" / "ponyllm-gateway-ops" / "scripts" / "gateway_ops.py"


class MockGatewayState:
    def __init__(self) -> None:
        self.config_version = 10
        self.providers: list[dict] = []
        self.models: list[dict] = []
        self.aggregate_models: list[dict] = [
            {
                "name": "smart-free",
                "chain": ["opencode-zen/m1", "opencode-zen/m2"],
                "cooldown_secs": 180,
            }
        ]
        self.poll_count = 0
        self.last_session_id = "sess123456"
        self.last_poll_secret = "secretabcdef"
        self.issued_key = "sk-pony-admin-mockskillkey1234567890"


def make_handler(state: MockGatewayState):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args) -> None:  # noqa: A002
            return

        def _read_json(self):
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length > 0 else b"{}"
            return json.loads(raw.decode("utf-8"))

        def _send_json(self, code: int, body) -> None:
            raw = json.dumps(body).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self) -> None:
            if self.path == "/api/admin/overview":
                self._send_json(200, {"config_version": state.config_version})
                return
            if self.path == "/api/admin/aggregate-models":
                self._send_json(
                    200,
                    {
                        "aggregate_models": state.aggregate_models,
                        "config_version": state.config_version,
                    },
                )
                return
            if self.path == "/api/admin/providers":
                self._send_json(200, state.providers)
                return
            if self.path == "/api/admin/models":
                self._send_json(200, state.models)
                return
            self._send_json(404, {"error": {"message": "not found"}})

        def do_POST(self) -> None:
            body = self._read_json()
            if self.path == "/api/skill-auth/sessions":
                self._send_json(
                    201,
                    {
                        "session_id": state.last_session_id,
                        "poll_secret": state.last_poll_secret,
                        "auth_path": f"/skill-auth?session={state.last_session_id}",
                        "skill_name": body["skill_name"],
                        "scopes": body["scopes"],
                        "ttl_secs": body.get("ttl_secs", 3600),
                        "expires_in": 600,
                        "expires_at": 1_800_000_000,
                    },
                )
                return
            if self.path == f"/api/skill-auth/sessions/{state.last_session_id}/poll":
                if body.get("poll_secret") != state.last_poll_secret:
                    self._send_json(401, {"error": {"message": "bad secret"}})
                    return
                state.poll_count += 1
                if state.poll_count == 1:
                    self._send_json(200, {"status": "pending"})
                else:
                    self._send_json(
                        200,
                        {
                            "status": "approved",
                            "api_key": state.issued_key,
                            "key_id": "skill-ponyllm-gateway-ops-1234abcd",
                            "scopes": ["aggregate_models:write", "providers:write", "models:write"],
                            "expires_at": 1_800_600_000,
                        },
                    )
                return
            if self.path == "/api/admin/providers":
                if self.headers.get("If-Match") != str(state.config_version):
                    self._send_json(412, {"error": {"code": "precondition_failed", "message": "stale"}})
                    return
                if body.get("billing_mode") not in {"metered", "plan", "free"}:
                    self._send_json(400, {"error": {"code": "invalid_provider_fields", "message": "invalid billing_mode"}})
                    return
                state.config_version += 1
                state.providers.append(body)
                self._send_json(201, {"name": body["name"], "config_version": state.config_version})
                return
            if self.path == "/api/admin/models":
                if self.headers.get("If-Match") != str(state.config_version):
                    self._send_json(412, {"error": {"code": "precondition_failed", "message": "stale"}})
                    return
                state.config_version += 1
                state.models.append(body)
                self._send_json(201, {"name": body["name"], "config_version": state.config_version})
                return
            self._send_json(404, {"error": {"message": "not found"}})

        def do_PUT(self) -> None:
            body = self._read_json()
            if self.path == "/api/admin/aggregate-models":
                if self.headers.get("If-Match") != str(state.config_version):
                    self._send_json(412, {"error": {"code": "precondition_failed", "message": "stale"}})
                    return
                state.config_version += 1
                state.aggregate_models = body["aggregate_models"]
                self._send_json(
                    200,
                    {
                        "aggregate_models": state.aggregate_models,
                        "config_version": state.config_version,
                    },
                )
                return
            self._send_json(404, {"error": {"message": "not found"}})

    return Handler


class GatewayOpsSkillTest(unittest.TestCase):
    def setUp(self) -> None:
        self.state = MockGatewayState()
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), make_handler(self.state))
        port = self.server.server_address[1]
        self.gw = f"http://127.0.0.1:{port}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.tmpdir = tempfile.TemporaryDirectory()
        self.token_file = Path(self.tmpdir.name) / "skill-token.json"

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.tmpdir.cleanup()

    def run_cli(self, *args: str) -> subprocess.CompletedProcess:
        cmd = [
            sys.executable,
            str(SCRIPT),
            "--gw",
            self.gw,
            "--token-file",
            str(self.token_file),
            "--json",
            *args,
        ]
        return subprocess.run(cmd, capture_output=True, text=True, check=False)

    def test_full_auth_and_gateway_ops_workflow(self) -> None:
        # 1. Auth link flow polls until approved, writes 0600 token file, never prints raw key
        res = self.run_cli("auth", "--poll-interval", "0.2", "--timeout", "10")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertNotIn(self.state.issued_key, res.stdout)
        self.assertNotIn(self.state.issued_key, res.stderr)
        auth_out = json.loads(res.stdout)
        self.assertEqual(auth_out["status"], "approved")
        mode = stat.S_IMODE(os.stat(self.token_file).st_mode)
        self.assertEqual(mode, 0o600)

        # 2. Add provider
        res = self.run_cli(
            "provider",
            "add",
            "--name",
            "acme",
            "--base-url",
            "https://api.acme.example/v1",
            "--default-model",
            "acme-1",
            "--protocol",
            "chat",
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(len(self.state.providers), 1)

        # 3. Add model
        res = self.run_cli(
            "model",
            "add",
            "--provider",
            "acme",
            "--name",
            "acme-2",
            "--tier",
            "S",
            "--context-window",
            "128K",
            "--max-output",
            "16K",
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(len(self.state.models), 1)

        # 4. Add model to aggregate group at position 0
        res = self.run_cli(
            "aggregate",
            "add",
            "--group",
            "smart-free",
            "--target",
            "acme/acme-2",
            "--position",
            "0",
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(
            self.state.aggregate_models[0]["chain"],
            ["acme/acme-2", "opencode-zen/m1", "opencode-zen/m2"],
        )
        # Cooldown must be preserved when --cooldown is not passed
        self.assertEqual(self.state.aggregate_models[0]["cooldown_secs"], 180)

        # Negative position must be rejected with exit code 2
        neg_pos = self.run_cli(
            "aggregate", "add", "--group", "smart-free", "--target", "acme/acme-2", "--position", "-1"
        )
        self.assertEqual(neg_pos.returncode, 2)

        # 5. Reorder aggregate group
        res = self.run_cli(
            "aggregate",
            "reorder",
            "--group",
            "smart-free",
            "--order",
            "opencode-zen/m2,acme/acme-2,opencode-zen/m1",
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(
            self.state.aggregate_models[0]["chain"],
            ["opencode-zen/m2", "acme/acme-2", "opencode-zen/m1"],
        )

        # 6. Remove model from aggregate group
        res = self.run_cli(
            "aggregate",
            "remove",
            "--group",
            "smart-free",
            "--target",
            "opencode-zen/m1",
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(
            self.state.aggregate_models[0]["chain"],
            ["opencode-zen/m2", "acme/acme-2"],
        )

        # 7. Refuses non-permutation reorder
        bad_reorder = self.run_cli(
            "aggregate",
            "reorder",
            "--group",
            "smart-free",
            "--order",
            "opencode-zen/m2,nonexistent/x",
        )
        self.assertEqual(bad_reorder.returncode, 2)


if __name__ == "__main__":
    unittest.main()
