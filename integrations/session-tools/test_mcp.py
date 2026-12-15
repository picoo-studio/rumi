import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import mcp


class SessionToolsTests(unittest.TestCase):
    def setUp(self):
        area = tempfile.TemporaryDirectory()
        self.addCleanup(area.cleanup)
        self.root = Path(area.name)

    def test_dws_preview_binds_target_body_profile_and_confirms_only_once(self):
        key = self.root / "key"
        used = self.root / "used"
        key.write_bytes(b"k" * 32)
        used.mkdir()
        config = {"provider": "dws", "approval_key": str(key), "approval_used": str(used)}
        actual = []
        current = ["corp:account"]

        def fake_dws(_, argv, *, body=None):
            if argv == ["profile", "list"]:
                return {"currentProfile": current[0], "profiles": [
                    {"profile": current[0], "isCurrent": True, "isOrgCurrent": True, "corpName": "测试组织"},
                ]}
            actual.append((argv, body))
            key = next(x.split("=", 1)[1] for x in argv if x.startswith("--idempotency-key="))
            if argv[-1] == "--dry-run":
                return {"dry_run": True, "executed": False, "actionCount": 1, "failedCount": 0,
                        "actions": [{"identity": "user", "arguments": {
                            "openConversationId": "cid+/123=", "uuid": key,
                            "msgType": "text", "content": json.dumps({"content": body}),
                        }}]}
            self.assertEqual(argv[-1], "--yes")
            return {"success": True, "data": {"deliveryStatus": "unknown", "openTaskId": "synthetic"}}

        with patch.object(mcp, "dws", side_effect=fake_dws):
            receipt = mcp.run(config, "preview_send", {"kind": "group",
                              "target_id": "cid+/123=", "text": "line one\nline two"})
            self.assertEqual(receipt["stage"], "confirmation_required")
            self.assertEqual(len(actual), 1)
            self.assertNotIn("--yes", actual[0][0])
            self.assertIn("--profile=corp:account", actual[0][0])
            args = json.loads(receipt["confirmation_command"].removeprefix("@dws /confirm "))
            with self.assertRaisesRegex(mcp.ToolError, "凭据无效"):
                mcp.confirm(config, {"token": ("A" if args["token"][0] != "A" else "B") + args["token"][1:]})
            current[0] = "different:account"
            with self.assertRaisesRegex(mcp.ToolError, "账号已变更"):
                mcp.confirm(config, args)
            self.assertEqual(len(actual), 1)
            current[0] = "corp:account"
            delivery = mcp.confirm(config, args)
            self.assertEqual(delivery["stage"], "delivery_unconfirmed")
            self.assertEqual(actual[1], ([*actual[0][0][:-1], "--yes"], actual[0][1]))
            with self.assertRaisesRegex(mcp.ToolError, "已使用"):
                mcp.confirm(config, args)
            self.assertEqual(len(actual), 2)

    def test_unmatched_preview_does_not_issue_confirm_token(self):
        key = self.root / "key"
        key.write_bytes(b"k" * 32)
        config = {"provider": "dws", "approval_key": str(key)}
        with patch.object(mcp, "current_profile", return_value=("org:account", "组织")), \
             patch.object(mcp, "dws", return_value={"dry_run": True, "actions": []}):
            with self.assertRaisesRegex(mcp.ToolError, "单目标"):
                mcp.run(config, "preview_send", {"kind": "user", "target_id": "00001", "text": "fixture"})

    def test_mcp_never_publishes_confirmation_action(self):
        config = self.root / "config.json"
        config.write_text('{"provider":"dws"}')
        requests = [
            {"id": 1, "method": "tools/list"},
            {"id": 2, "method": "tools/call", "params": {"name": "confirm"}},
        ]
        result = subprocess.run([sys.executable, "-B", mcp.__file__, config],
                                input="".join(json.dumps(row) + "\n" for row in requests),
                                capture_output=True, check=True, text=True)
        listing, denied = map(json.loads, result.stdout.splitlines())
        self.assertEqual({tool["name"] for tool in listing["result"]["tools"]},
                         {"unread_chats", "group_messages", "preview_send"})
        self.assertEqual(denied["error"]["code"], -32601)

    @unittest.skipUnless(shutil.which("git"), "git is required for the local fixture")
    def test_copilot_reads_only_the_pinned_repository(self):
        program = shutil.which("git")
        config = {"provider": "copilot", "program": program, "workspace": str(self.root)}
        file = self.root / "code.txt"
        file.write_text("before\n")
        for args in (["init", "-q"], ["add", "code.txt"], [
            "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
            "-c", "commit.gpgsign=false", "commit", "-qm", "fixture",
        ]):
            subprocess.run([program, "-C", self.root, *args], check=True, capture_output=True)
        file.write_text("after\n")
        self.assertIn("+after", mcp.run(config, "working_tree_diff", {"path": "code.txt"})["working_tree_diff"])
        self.assertEqual(mcp.run(config, "read_committed_file", {"path": "code.txt"})["read_committed_file"],
                         "before\n")
        self.assertEqual(file.read_text(), "after\n")
        with self.assertRaisesRegex(mcp.ToolError, "相对路径"):
            mcp.run(config, "read_committed_file", {"path": "../private"})

    def test_chrome_runs_fixed_script_and_drops_url_credentials_and_queries(self):
        config = {"provider": "chrome-script", "program": "/usr/bin/osascript"}
        output = subprocess.CompletedProcess([], 0, "https://user:pass@example.invalid/page?q=token#secret\nTitle\n")
        with patch.object(mcp, "process", return_value=output) as mock:
            result = mcp.run(config, "active_tab", {})
            self.assertEqual(result, {"title": "Title", "url": "https://example.invalid/page"})
            self.assertEqual(Path(mock.call_args.args[1][0]).name, "active-tab.applescript")
            with self.assertRaisesRegex(mcp.ToolError, "未知字段"):
                mcp.run(config, "active_tab", {"script": "not allowed"})
            mock.assert_called_once()
