"""AIDE session tools; manual writes and read-only stdio MCP share one transport."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
from urllib.parse import urlsplit


SESSION_ID = re.compile(r"SES_[0-9]{6,}")
MAX_JSON = 1024 * 1024
MAX_UPLOAD = 20 * 1024 * 1024
VERSIONS = {"2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"}


class AideError(Exception):
    """Public diagnostic; never include raw transport output."""


def integer(default, maximum, minimum=1):
    return {"type": "integer", "minimum": minimum, "maximum": maximum, "default": default}


TEXT = {"type": "string", "minLength": 1}
ID = {**TEXT, "pattern": SESSION_ID.pattern + "$"}
PAGING = {"page": integer(1, 2**32 - 1)}
READS = {
    "list_sessions": ("list", "列举当前 AIDE 工作区会话及状态，不读取正文",
                      {**PAGING, "size": integer(10, 30),
                       "include_titles": {"type": "boolean", "default": False}}, ()),
    "get_session": ("get", "读取 AIDE 会话状态、待答问题、事件及最终回复；since 是事件时间戳",
                    {"session_id": ID, "since": integer(0, 2**64 - 1, 0)}, ("session_id",)),
    "session_history": ("history", "分页读取 AIDE 会话历史（越大越早）及附件",
                        {"session_id": ID, **PAGING, "size": integer(50, 200)}, ("session_id",)),
}
WRITES = {
    "create": ({"title": TEXT}, ("title",)),
    "upload": ({"local_path": TEXT}, ("local_path",)),
    "send": ({"session_id": ID, "text": {"type": "string"}, "attachments": {"type": "array"}},
             ("session_id",)),
    "answer": ({"session_id": ID, "text": TEXT}, ("session_id", "text")),
    "stop": ({"session_id": ID}, ("session_id",)),
}


def tools():
    return [
        {"name": name, "description": description + "。直接调用，不要建 Rumi 任务卡。",
         "inputSchema": {"type": "object", "properties": properties, "required": list(required),
                         "additionalProperties": False},
         "annotations": {"readOnlyHint": True, "destructiveHint": False, "openWorldHint": True}}
        for name, (_, description, properties, required) in READS.items()
    ]


def arguments(args, properties, required):
    if not isinstance(args, dict) or args.keys() - properties.keys() or not set(required) <= args.keys():
        raise AideError("AIDE 参数缺失或含未知字段；未发送")
    values = {}
    for key, schema in properties.items():
        if key not in args and "default" not in schema:
            continue
        value = args.get(key, schema.get("default"))
        valid = type(value) is {
            "integer": int, "boolean": bool, "string": str, "array": list,
        }[schema["type"]]
        if valid and schema["type"] == "integer":
            valid = schema["minimum"] <= value <= schema["maximum"]
        if valid and schema["type"] == "string":
            valid = "\0" not in value and (not schema.get("minLength") or bool(value.strip()))
            if schema.get("pattern"):
                valid = valid and SESSION_ID.fullmatch(value) is not None
        if not valid:
            raise AideError(f"AIDE 参数 {key} 无效；未发送")
        values[key] = value
    return values


def session_id(value):
    return isinstance(value, str) and SESSION_ID.fullmatch(value) is not None


def attachment(value):
    if not isinstance(value, dict) or value.get("type") not in ("file", "image"):
        return False
    field = "path" if value["type"] == "file" else "url"
    if value.keys() - {"type", field, "name"}:
        return False
    target = value.get(field)
    if not clean_text(target) or ("name" in value and not clean_text(value["name"])):
        return False
    if field == "path":
        return "://" not in target and not target.endswith("/")
    try:
        url = urlsplit(target)
        return url.scheme == "https" and bool(url.hostname) and url.username is None
    except ValueError:
        return False


def clean_text(value):
    return isinstance(value, str) and bool(value.strip()) and not any(
        ord(char) < 32 or ord(char) == 127 for char in value
    )


def key_path(config):
    try:
        spec = json.loads(config.read_bytes())
        key = spec.get("key_file") if isinstance(spec, dict) else None
        if not clean_text(key):
            raise ValueError
        with (config.parent / key).open("rb") as file:
            return Path(file.name).resolve(strict=True)
    except FileNotFoundError:
        raise AideError("AIDE 配置或凭据文件不存在；未发送") from None
    except (OSError, ValueError, UnicodeError, RuntimeError):
        raise AideError("AIDE 配置或凭据文件不可用；未发送") from None


def transport(binary, config, action, values, cwd=None):
    request = json.dumps({"action": action, **values}, ensure_ascii=True).encode()
    if len(request) > MAX_JSON:
        raise AideError("AIDE 请求超过 1 MiB；未发送")
    uncertain = "；结果未确认，请核对原会话（无会话号则核对工作区），勿重试" if action in WRITES else ""
    timeout = 32 if action not in WRITES else 180
    try:
        result = subprocess.run([binary, config, "call"], input=request, cwd=cwd,
                                capture_output=True, timeout=timeout, check=True)
    except subprocess.TimeoutExpired:
        raise AideError(f"AIDE 传输超时（{timeout} 秒）{uncertain}") from None
    except subprocess.CalledProcessError as error:
        raise AideError(f"AIDE 传输退出（状态码 {error.returncode}）{uncertain}") from None
    except OSError as error:
        raise AideError(f"AIDE 传输无法启动（errno {error.errno}）；未发送") from None
    try:
        if len(result.stdout) > MAX_JSON:
            raise ValueError
        payload = json.loads(result.stdout)
        if not isinstance(payload, dict) or payload.get("ok") is False or payload.get("error"):
            raise ValueError
    except (ValueError, UnicodeError):
        raise AideError(f"AIDE 回执无效{uncertain}") from None
    return payload


def object_rows(value):
    return isinstance(value, list) and all(isinstance(row, dict) for row in value)


def read(binary, config, name, args):
    action, _, properties, required = READS[name]
    values = arguments(args, properties, required)
    titles = values.pop("include_titles", False)
    key_path(config)
    payload = transport(binary, config, action, values)
    if action == "list" and object_rows(payload.get("sessions")):
        total = payload.get("total")
        if type(total) is int and total >= 0:
            fields = ("session_id", "status", "lastActiveTime", "updatedAt")
            if titles:
                fields += ("title",)
            return {**values, "total": total, "sessions": [
                {key: row[key] for key in fields if key in row} for row in payload["sessions"]
            ]}
    if (action == "get" and payload.get("session_id") == values["session_id"]
            and isinstance(payload.get("effective_state"), str) and object_rows(payload.get("events"))):
        return {key: payload[key] for key in (
            "session_id", "title", "effective_state", "last_state", "history_pending",
            "last_ai_message", "last_ai_attachments", "limit_reached", "events",
            "events_omitted", "events_from_seq", "events_note", "last_seq",
            "pending_question", "attachments", "stage",
        ) if key in payload}
    if action == "history" and object_rows(payload.get("messages")):
        return {key: payload[key] for key in (
            "messages", "total", "shown", "omitted", "line_max_chars", "truncated",
            "note", "attachments", "has_more",
        ) if key in payload} | values
    raise AideError("AIDE 查询回执结构无效")


def check_binding(data, session):
    token = re.compile(rf"(?<![A-Za-z0-9_]){re.escape(session)}(?![A-Za-z0-9_])")
    try:
        ledger = data / "log/task"
        for path in ledger.iterdir():
            if path.suffix != ".json" or path.name.startswith("."):
                continue
            row = json.loads(path.read_bytes())
            if not isinstance(row, dict) or row.get("id") != path.stem:
                raise ValueError
            direct = row.get("aide_sessions", [])
            links = row.get("external_links", [])
            if not object_rows(direct) or not object_rows(links):
                raise ValueError
            related = [row.get(key) for key in ("checkpoint", "events", "result", "steps")]
            related.extend(link for link in links if link.get("kind") == "aide")
            if any(item.get("session_id") == session for item in direct) or token.search(
                json.dumps(related, ensure_ascii=False)
            ):
                raise AideError("AIDE 会话与原 Rumi 任务关联，请在原任务中操作；未发送")
    except (OSError, ValueError, UnicodeError):
        raise AideError("无法核对原 Rumi 任务关联；未发送") from None


def upload(binary, config, values, workspace, data, key):
    path = Path(values["local_path"])
    if workspace is None or path.is_absolute() or not path.parts or any(
        part.startswith(".") or not clean_text(part) for part in path.parts
    ):
        raise AideError("上传需要 --workspace 与该目录内非隐藏相对路径；未发送")
    try:
        root = workspace.resolve(strict=True)
        target = root.joinpath(path)
        if target.is_relative_to(data.resolve(strict=True)):
            raise AideError("附件不能是 Rumi 私有文件；未发送")
        # Walk from an already opened directory; don't follow a substituted symlink or block on a FIFO.
        with ExitStack() as opened:
            flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
            directory = os.open(root, flags)
            opened.callback(os.close, directory)
            for part in path.parts[:-1]:
                directory = os.open(part, flags, dir_fd=directory)
                opened.callback(os.close, directory)
            fd = os.open(path.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
            source = opened.enter_context(os.fdopen(fd, "rb"))
            info = os.fstat(source.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_size > MAX_UPLOAD:
                raise AideError("附件必须为不超过 20 MiB 的普通文件；未发送")
            if os.path.samestat(info, key.stat()):
                raise AideError("不能上传 AIDE 凭据；未发送")
            content = source.read(MAX_UPLOAD + 1)
            if len(content) > MAX_UPLOAD:
                raise AideError("附件超过 20 MiB；未发送")
    except (OSError, RuntimeError):
        raise AideError("附件不可安全读取；未发送") from None
    sent = False
    try:
        with tempfile.TemporaryDirectory(prefix="rumi-aide-upload-") as directory:
            staging = Path(directory)
            (staging / path.name).write_bytes(content)
            sent = True
            return transport(binary, config, "upload", {"local_path": path.name}, cwd=staging)
    except OSError:
        if sent:
            raise AideError("附件暂存清理失败；请核对 AIDE 工作区，勿重试") from None
        raise AideError("无法安全暂存附件；未发送") from None


def write(binary, config, action, args, data, *, confirmed=False, workspace=None):
    if not confirmed:
        raise AideError("写操作需要人工核对参数并确认（--confirm）；未发送")
    values = arguments(args, *WRITES[action])
    if action == "send":
        files = values.get("attachments", [])
        if not all(attachment(value) for value in files) or not (files or values.get("text", "").strip()):
            raise AideError("发送需要正文或有效的 file / HTTPS image 附件；未发送")
    if "session_id" in values:
        check_binding(data, values["session_id"])
    key = key_path(config)
    if action == "upload":
        receipt = upload(binary, config, values, workspace, data, key)
        item = receipt.get("attachment")
        if attachment(item) and item["type"] == "file":
            return {k: receipt[k] for k in ("attachment", "file_id", "bytes") if k in receipt}
    else:
        receipt = transport(binary, config, action, values)
        sid = receipt.get("session_id")
        accepted = {"create": "created", "send": "sent", "answer": "answered", "stop": "stopped"}[action]
        if session_id(sid) and sid == values.get("session_id", sid) and (
            receipt.get("stage") == accepted or receipt.get(accepted) is True
        ):
            return {"session_id": sid, "stage": accepted}
    raise AideError("AIDE 写入回执无效；请核对原会话或工作区，勿重试")


def serve(binary, config):
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except ValueError:
            print('{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Invalid JSON"}}',
                  flush=True)
            continue
        if not isinstance(msg, dict) or "id" not in msg:
            continue
        response = {"jsonrpc": "2.0", "id": msg["id"]}
        method, params = msg.get("method"), msg.get("params", {})
        if not isinstance(params, dict):
            response["error"] = {"code": -32602, "message": "Invalid params"}
        elif method == "initialize":
            version = params.get("protocolVersion")
            response["result"] = {
                "protocolVersion": version if isinstance(version, str) and version in VERSIONS else "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "aide", "version": "1.1.0"},
            }
        elif method == "ping":
            response["result"] = {}
        elif method == "tools/list":
            response["result"] = {"tools": tools()}
        elif method == "tools/call" and isinstance(params.get("name"), str) and params["name"] in READS:
            try:
                body = json.dumps(read(binary, config, params["name"], params.get("arguments", {})),
                                  ensure_ascii=False)
                response["result"] = {"content": [{"type": "text", "text": body}]}
            except AideError as error:
                response["result"] = {"content": [{"type": "text", "text": str(error)}], "isError": True}
        else:
            response["error"] = {"code": -32601, "message": "Method or tool unavailable"}
        print(json.dumps(response, ensure_ascii=False), flush=True)


def main(argv):
    if len(argv) == 2 and not argv[0].startswith("-"):
        serve(*(Path(value).absolute() for value in argv))
        return 0
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--call", required=True, choices=[
        *(entry[0] for entry in READS.values()), *WRITES,
    ])
    parser.add_argument("--data-dir", type=Path, required=True)
    parser.add_argument("--workspace", type=Path)
    parser.add_argument("--confirm", action="store_true")
    options = parser.parse_args(argv)
    data = options.data_dir.absolute()
    bundle = data / "executors/aide"
    binary, config = bundle / "transport", bundle / "config.json"
    try:
        raw = sys.stdin.buffer.read(MAX_JSON + 1)
        if len(raw) > MAX_JSON:
            raise AideError("AIDE 请求超过 1 MiB；未发送")
        args = json.loads(raw)
        if options.call in WRITES:
            receipt = write(binary, config, options.call, args, data,
                            confirmed=options.confirm, workspace=options.workspace)
        else:
            name = next(name for name, entry in READS.items() if entry[0] == options.call)
            receipt = read(binary, config, name, args)
    except (ValueError, UnicodeError):
        print("AIDE 参数不是有效 JSON；未发送", file=sys.stderr)
        return 1
    except AideError as error:
        print(error, file=sys.stderr)
        return 1
    print(json.dumps(receipt, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
