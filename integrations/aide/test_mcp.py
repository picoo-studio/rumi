import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import mcp


SID = "SES_123456"


class AideTests(unittest.TestCase):
    def setUp(self):
        area = tempfile.TemporaryDirectory()
        self.addCleanup(area.cleanup)
        root = Path(area.name)
        self.workspace = root / "workspace"
        self.workspace.mkdir()
        self.data = root / "data"
        self.ledger = self.data / "log/task"
        self.ledger.mkdir(parents=True)
        bundle = self.data / "executors/aide"
        bundle.mkdir(parents=True)
        self.config = bundle / "config.json"
        self.config.write_text('{"key_file":"key.json"}')
        (bundle / "key.json").write_text("PRIVATE")
        self.binary = bundle / "transport"
        self.calls = bundle / "calls"
        self.binary.write_text(f"""#!{sys.executable}
import json
from pathlib import Path
import sys

config, mode = Path(sys.argv[1]), sys.argv[2]
assert mode == "call"
request = json.load(sys.stdin)
action = request["action"]
sid = "{SID}"
file_item = {{"type": "file", "path": "/mnt/nas/file.txt"}}
if action == "upload":
    request["local_content"] = Path(request["local_path"]).read_text()
with config.with_name("calls").open("a") as out:
    out.write(json.dumps(request) + "\\n")
if request.get("text") == "ambiguous":
    sys.stderr.write("PRIVATE_RAW_TRANSPORT_ERROR")
    sys.exit(1)
if request.get("title") == "malformed":
    print('{{"session_id":"{SID}"}}')
    sys.exit()
print(json.dumps({{
    "list": {{"total": 1, "sessions": [{{"session_id": sid, "title": "private", "open": "private"}}]}},
    "get": {{"session_id": sid, "effective_state": "IDLE", "last_seq": 42, "events": [],
             "last_ai_attachments": [file_item], "open": "private"}},
    "history": {{"messages": [{{"attachments": [file_item]}}], "total": 1}},
    "create": {{"session_id": sid, "stage": "created", "open": "private"}},
    "upload": {{"attachment": file_item, "bytes": 7}},
    "send": {{"session_id": sid, "sent": True}},
    "answer": {{"session_id": sid, "answered": True}},
    "stop": {{"session_id": sid, "stage": "stopped"}},
}}[action]))
""")
        self.binary.chmod(0o700)

    def write(self, action, args, **options):
        return mcp.write(self.binary, self.config, action, args, self.data,
                         workspace=self.workspace, **options)

    def requests(self):
        return [json.loads(line) for line in self.calls.read_text().splitlines()]

    def test_stdio_catalog_and_all_reads(self):
        requests = [
            {"id": 1, "method": "tools/list"},
            {"id": 2, "method": "tools/call", "params": {"name": "list_sessions"}},
            {"id": 3, "method": "tools/call", "params": {
                "name": "get_session", "arguments": {"session_id": SID, "since": 21}}},
            {"id": 4, "method": "tools/call", "params": {
                "name": "session_history", "arguments": {"session_id": SID, "page": 2}}},
            {"id": 5, "method": "tools/call", "params": {
                "name": "send", "arguments": {"session_id": SID, "text": "not permitted"}}},
        ]
        result = subprocess.run([sys.executable, "-B", mcp.__file__, self.binary, self.config],
                                input="".join(json.dumps(row) + "\n" for row in requests),
                                capture_output=True, text=True, check=True)
        catalog, listing, state, history, denied = map(json.loads, result.stdout.splitlines())
        self.assertEqual([tool["name"] for tool in catalog["result"]["tools"]],
                         ["list_sessions", "get_session", "session_history"])
        listing, state, history = [
            json.loads(row["result"]["content"][0]["text"]) for row in (listing, state, history)
        ]
        self.assertEqual(listing["sessions"], [{"session_id": SID}])
        self.assertNotIn("open", state)
        self.assertEqual(state["last_seq"], 42)
        self.assertEqual(state["last_ai_attachments"], history["messages"][0]["attachments"])
        self.assertIn("error", denied)
        self.assertEqual(self.requests(), [
            {"action": "list", "page": 1, "size": 10},
            {"action": "get", "session_id": SID, "since": 21},
            {"action": "history", "session_id": SID, "page": 2, "size": 50},
        ])

    def test_manual_writes_preserve_attachment_and_receipts(self):
        with self.assertRaisesRegex(mcp.AideError, "--confirm"):
            self.write("create", {"title": "test"})
        self.assertFalse(self.calls.exists())
        self.assertEqual(self.write("create", {"title": "test"}, confirmed=True),
                         {"session_id": SID, "stage": "created"})
        (self.workspace / "file.txt").write_text("fixture")
        item = self.write("upload", {"local_path": "file.txt"}, confirmed=True)["attachment"]
        self.assertEqual(self.write("send", {"session_id": SID, "attachments": [item]},
                                    confirmed=True)["stage"], "sent")
        self.assertEqual(self.write("answer", {"session_id": SID, "text": "是"},
                                    confirmed=True)["stage"], "answered")
        self.assertEqual(self.write("stop", {"session_id": SID}, confirmed=True)["stage"], "stopped")
        requests = self.requests()
        self.assertEqual([row["action"] for row in requests], ["create", "upload", "send", "answer", "stop"])
        self.assertEqual(requests[1]["local_content"], "fixture")
        self.assertEqual(requests[2]["attachments"], [item])
        self.assertEqual(list(self.ledger.iterdir()), [])

    def test_terminal_requires_confirmation(self):
        argv = [sys.executable, "-B", mcp.__file__, "--data-dir", self.data, "--call", "create"]
        options = {"input": '{"title":"fixture"}', "capture_output": True, "text": True}
        denied = subprocess.run(argv, **options)
        self.assertNotEqual(denied.returncode, 0)
        self.assertIn("--confirm", denied.stderr)
        self.assertFalse(self.calls.exists())
        accepted = subprocess.run([*argv, "--confirm"], check=True, **options)
        self.assertEqual(json.loads(accepted.stdout), {"session_id": SID, "stage": "created"})

    def test_legacy_task_binding_and_invalid_paths_fail_before_transport(self):
        task = self.ledger / "old.json"
        task.write_text(json.dumps({"id": "old", "aide_sessions": [{"session_id": SID}]}))
        with self.assertRaisesRegex(mcp.AideError, "原 Rumi 任务"):
            self.write("stop", {"session_id": SID}, confirmed=True)
        task.write_text("invalid json")
        with self.assertRaisesRegex(mcp.AideError, "无法核对"):
            self.write("stop", {"session_id": SID}, confirmed=True)
        (self.workspace / "link").symlink_to(self.config)
        for value in ("../data/executors/aide/config.json", "/etc/passwd", ".env", "link"):
            with self.subTest(value=value), self.assertRaises(mcp.AideError):
                self.write("upload", {"local_path": value}, confirmed=True)
        self.assertFalse(self.calls.exists())

    def test_unknown_write_outcome_is_not_retried_or_disclosed(self):
        with self.assertRaisesRegex(mcp.AideError, "勿重试") as error:
            self.write("send", {"session_id": SID, "text": "ambiguous"}, confirmed=True)
        self.assertNotIn("PRIVATE", str(error.exception))
        with self.assertRaisesRegex(mcp.AideError, "回执无效"):
            self.write("create", {"title": "malformed"}, confirmed=True)
        self.assertEqual([row["action"] for row in self.requests()], ["send", "create"])
