"""Scoped Rumi session tools. No tool accepts executable code or arbitrary argv."""

import base64
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
from urllib.parse import urlsplit, urlunsplit
from uuid import uuid4


LIMIT = 256 * 1024
VERSIONS = {"2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"}
STRING = {"type": "string", "minLength": 1}
COUNT = {"type": "integer", "minimum": 1, "maximum": 30}
TOOLS = {
    "dws": {
        "unread_chats": ("读取当前钉钉组织的未读会话", {"count": COUNT}, ()),
        "group_messages": ("按明确群名或会话 ID 读取钉钉群最近消息，不下载附件",
                           {"group": STRING, "count": COUNT}, ("group",)),
        "preview_send": ("只预览发送钉钉文本，不发送。kind=group 使用群 openConversationId；"
                         "kind=user 使用单聊 userId。必须由用户亲自执行回执中的确认命令",
                         {"kind": {"type": "string", "enum": ["group", "user"]},
                          "target_id": STRING, "text": STRING}, ("kind", "target_id", "text")),
    },
    "copilot": {
        "working_tree_status": ("查看绑定仓库的 Git 分支及工作区状态，不改文件", {}, ()),
        "working_tree_diff": ("查看绑定仓库相对 HEAD 的已跟踪改动，包含已暂存和未暂存改动；"
                              "不修改文件，可指定仓库相对路径", {"path": STRING}, ()),
        "read_committed_file": ("读取绑定仓库 HEAD 中的文本文件，传非隐藏仓库相对路径；"
                                "不读取未跟踪文件或工作区外文件", {"path": STRING}, ("path",)),
    },
    "chrome-script": {
        "active_tab": ("读取已经打开的 Chrome 活动标签页标题和安全 URL；"
                       "不启动浏览器、不执行页面脚本、不修改页面", {}, ()),
    },
}


class ToolError(Exception):
    """Public diagnostics. Never forward raw stderr."""


def catalog(provider):
    return [
        {"name": name, "description": desc,
         "inputSchema": {"type": "object", "properties": props, "required": list(required),
                         "additionalProperties": False},
         "annotations": {"readOnlyHint": True, "destructiveHint": False,
                         "openWorldHint": provider == "dws"}}
        for name, (desc, props, required) in TOOLS[provider].items()
    ]


def arguments(args, props, required):
    if not isinstance(args, dict) or args.keys() - props.keys() or not set(required) <= args.keys():
        raise ToolError("参数缺失或含未知字段；未执行")
    for key, value in args.items():
        rule = props[key]
        if rule["type"] == "integer":
            valid = type(value) is int and rule["minimum"] <= value <= rule["maximum"]
        else:
            valid = (isinstance(value, str) and bool(value.strip()) and len(value) <= 8192
                     and "\0" not in value and ("enum" not in rule or value in rule["enum"]))
        if not valid:
            raise ToolError(f"参数 {key} 无效；未执行")


def process(config, flags, *, body=None, git=False):
    program = config["program"]
    if not Path(program).is_absolute():
        raise ToolError("工具程序必须为固定绝对路径")
    env = os.environ.copy()
    env.setdefault("HOME", str(Path.home()))
    if git:
        env = {key: value for key, value in env.items() if not key.startswith("GIT_")}
        env.update(GIT_OPTIONAL_LOCKS="0", GIT_LITERAL_PATHSPECS="1")
    try:
        output = subprocess.run(
            [program, *flags], input=body if body is not None else "", env=env,
            capture_output=True, timeout=30, encoding="utf-8", errors="replace", check=False,
        )
    except subprocess.TimeoutExpired:
        raise ToolError("外部工具等待超时") from None
    except OSError as error:
        raise ToolError(f"外部工具启动失败（errno {error.errno}）") from None
    if len(output.stdout.encode()) > LIMIT:
        raise ToolError("回执超过 256 KiB；请缩小查询范围")
    return output


def dws(config, flags, *, body=None):
    output = process(config, [*flags, "--format", "json"], body=body)
    try:
        reply = json.loads(output.stdout)
    except ValueError:
        raise ToolError("DWS 未返回可读 JSON 回执") from None
    if not isinstance(reply, dict):
        raise ToolError("DWS 回执不是 JSON 对象")
    error = reply.get("error")
    if output.returncode or reply.get("ok") is False or reply.get("success") is False or error:
        reason = error.get("reason") if isinstance(error, dict) else None
        if isinstance(reason, str) and re.fullmatch(r"[a-z0-9_]{1,60}", reason):
            raise ToolError(f"DWS 未成功：{reason}")
        raise ToolError("DWS 未返回成功回执")
    return reply


def current_profile(config):
    data = dws(config, ["profile", "list"])
    profiles = data.get("profiles")
    current = data.get("currentProfile")
    if not isinstance(current, str) or not isinstance(profiles, list):
        raise ToolError("无法核对当前钉钉组织及账号")
    matches = [
        item for item in profiles
        if isinstance(item, dict) and item.get("isCurrent") is True
        and item.get("isOrgCurrent") is True and item.get("profile") == current
    ]
    if len(matches) != 1 or not current or "\0" in current:
        raise ToolError("未找到唯一当前钉钉组织账号，停止发送")
    return current, matches[0].get("corpName")


def send_flags(draft):
    return [
        "chat", "+messages-send", "--as", "user", f"--profile={draft['profile']}",
        f"--{draft['kind']}={draft['target_id']}", "--text=-", "--body-stdin",
        f"--idempotency-key={draft['id']}", "--wait-delivery",
    ]


def signing_key(config):
    try:
        key = Path(config["approval_key"]).read_bytes()
    except OSError:
        raise ToolError("钉钉确认密钥不可用；未发送") from None
    if len(key) != 32:
        raise ToolError("钉钉确认密钥无效；未发送")
    return key


def b64(data):
    return base64.urlsafe_b64encode(data).decode("ascii").rstrip("=")


def make_token(key, draft):
    data = json.dumps(draft, separators=(",", ":"), ensure_ascii=False).encode()
    return f"{b64(data)}.{b64(hmac.digest(key, data, hashlib.sha256))}"


def read_token(key, token):
    try:
        if not re.fullmatch(r"[A-Za-z0-9_-]{1,48000}\.[A-Za-z0-9_-]{43}", token):
            raise ValueError
        encoded, signature = token.split(".")
        data = base64.urlsafe_b64decode(encoded + "=" * (-len(encoded) % 4))
        if not hmac.compare_digest(signature, b64(hmac.digest(key, data, hashlib.sha256))):
            raise ValueError
        draft = json.loads(data)
        if draft["expires"] < time.time():
            raise ToolError("预览已过期；未发送")
        return draft
    except (ValueError, KeyError, TypeError):
        raise ToolError("钉钉确认凭据无效；未发送") from None


def preview(config, args):
    if not re.fullmatch(r"[-A-Za-z0-9_=./+]{1,256}", args["target_id"]):
        raise ToolError("请输入真实的单聊 userId 或群 openConversationId，不用姓名猜测")
    if len(args["text"].encode()) > 2048:
        raise ToolError("会话发送预览只接受 2 KiB 以内的正文；未发送")
    key = signing_key(config)
    profile, organization = current_profile(config)
    draft = {**args, "profile": profile, "id": str(uuid4()), "expires": int(time.time()) + 600}
    plan = dws(config, [*send_flags(draft), "--dry-run"], body=draft["text"])
    try:
        changes = plan["actions"]
        action, = changes
        params = action["arguments"]
        target_field = "openConversationId" if draft["kind"] == "group" else "receiverUserId"
        verified = (
            plan.get("dry_run") is True and plan.get("executed") is False
            and plan.get("actionCount") == 1 and plan.get("failedCount") == 0
            and action["identity"] == "user" and params[target_field] == draft["target_id"]
            and params["uuid"] == draft["id"] and params["msgType"] == "text"
            and json.loads(params["content"])["content"] == draft["text"]
        )
    except (KeyError, ValueError, TypeError):
        verified = False
    if not verified:
        raise ToolError("未取得匹配的单目标 DWS 预览；未发送")
    token = make_token(key, draft)
    return {
        "stage": "confirmation_required", "organization": organization, "kind": draft["kind"],
        "target_id": draft["target_id"], "text": draft["text"], "expires_in_seconds": 600,
        "confirmation_command": "@dws /confirm " + json.dumps({"token": token}),
    }


def confirm(config, args):
    if not isinstance(args, dict) or set(args) != {"token"} or not isinstance(args["token"], str):
        raise ToolError("确认只接受预览提供的 token；未发送")
    draft = read_token(signing_key(config), args["token"])
    profile, _ = current_profile(config)
    if profile != draft["profile"]:
        raise ToolError("当前组织或账号已变更；请重新预览，未发送")
    claim = Path(config["approval_used"]) / draft["id"]
    try:
        with claim.open("x"):
            pass
    except FileExistsError:
        raise ToolError("该预览已使用；请核对投递状态，勿重发") from None
    except OSError:
        raise ToolError("无法登记确认防重；未发送") from None
    try:
        receipt = dws(config, [*send_flags(draft), "--yes"], body=draft["text"])
    except ToolError as error:
        raise ToolError(f"{error}；先查原投递，勿重发") from None
    data = receipt.get("data", receipt)
    if not isinstance(data, dict):
        data = {}
    status = data.get("deliveryStatus")
    stage = "delivery_unconfirmed"
    if status == "delivered" and (data.get("openMessageId") or data.get("messageId")):
        stage = "delivered"
    elif status in ("failed", "rejected"):
        stage = "delivery_failed"
    return {"stage": stage, "target_id": draft["target_id"],
            "idempotency_key": draft["id"], "receipt": receipt}


def repo_path(value):
    path = Path(value)
    if path.is_absolute() or not path.parts or any(part.startswith(".") for part in path.parts):
        raise ToolError("只允许仓库内非隐藏相对路径")
    return str(path)


def run(config, name, args):
    provider = config["provider"]
    _, props, required = TOOLS[provider][name]
    arguments(args, props, required)
    if provider == "dws":
        if name == "preview_send":
            return preview(config, args)
        profile, _ = current_profile(config)
        size = args.get("count", 10)
        if name == "unread_chats":
            return dws(config, ["chat", "+unread-chats", f"--profile={profile}", f"--count={size}"])
        return dws(config, ["chat", "+chat-messages", f"--group={args['group']}",
                            f"--profile={profile}", f"--limit={size}", "--no-reactions"])
    if provider == "copilot":
        root = Path(config["workspace"])
        if not root.is_absolute() or not root.is_dir():
            raise ToolError("未配置有效的 Copilot 工作区")
        flags = ["--no-pager", "-C", str(root), "-c", "core.fsmonitor=false"]
        if name == "working_tree_status":
            flags += ["status", "--short", "--branch"]
        elif name == "read_committed_file":
            flags += ["cat-file", "blob", f"HEAD:{repo_path(args['path'])}"]
        else:
            flags += ["diff", "--no-ext-diff", "--no-textconv", "--no-color", "HEAD", "--"]
            if "path" in args:
                flags.append(repo_path(args["path"]))
        output = process(config, flags, git=True)
        if output.returncode:
            raise ToolError("Git 未返回有效工作区回执")
        if name == "read_committed_file" and "\0" in output.stdout:
            raise ToolError("该文件不是可显示的文本")
        return {"workspace": str(root), name: output.stdout}
    output = process(config, [str(Path(__file__).with_name("active-tab.applescript"))])
    if output.returncode:
        raise ToolError("Chrome 未打开可读的标签页，或本机未授权 Chrome 自动化")
    address, separator, title = output.stdout.partition("\n")
    try:
        url = urlsplit(address)
        if not separator or url.scheme not in ("http", "https") or not url.hostname:
            raise ValueError
        host = f"[{url.hostname}]" if ":" in url.hostname else url.hostname
        if url.port is not None:
            host += f":{url.port}"
    except ValueError:
        raise ToolError("当前 Chrome 标签页不是可显示的 HTTP(S) 页面") from None
    return {"title": title.rstrip("\r\n"), "url": urlunsplit((url.scheme, host, url.path, "", ""))}


def serve(config):
    provider = config["provider"]
    tools = catalog(provider)
    for line in sys.stdin:
        try:
            req = json.loads(line)
        except ValueError:
            print('{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Invalid JSON"}}',
                  flush=True)
            continue
        if not isinstance(req, dict) or "id" not in req:
            continue
        response = {"jsonrpc": "2.0", "id": req["id"]}
        method, params = req.get("method"), req.get("params", {})
        if not isinstance(params, dict):
            response["error"] = {"code": -32602, "message": "Invalid params"}
        elif method == "initialize":
            version = params.get("protocolVersion")
            response["result"] = {
                "protocolVersion": version if isinstance(version, str) and version in VERSIONS else "2025-03-26",
                "capabilities": {"tools": {}}, "serverInfo": {"name": provider, "version": "1.0.0"},
            }
        elif method == "ping":
            response["result"] = {}
        elif method == "tools/list":
            response["result"] = {"tools": tools}
        elif method == "tools/call" and isinstance(params.get("name"), str) and params["name"] in TOOLS[provider]:
            try:
                result = run(config, params["name"], params.get("arguments", {}))
                response["result"] = {"content": [{"type": "text", "text": json.dumps(result, ensure_ascii=False)}]}
            except ToolError as error:
                response["result"] = {"content": [{"type": "text", "text": str(error)}], "isError": True}
        else:
            response["error"] = {"code": -32601, "message": "Method or tool unavailable"}
        print(json.dumps(response, ensure_ascii=False), flush=True)


def main(argv):
    if len(argv) not in (1, 2):
        print("用法：mcp.py CONFIG [confirm]", file=sys.stderr)
        return 2
    try:
        config = json.loads(Path(argv[0]).read_bytes())
        if not isinstance(config, dict) or config.get("provider") not in TOOLS:
            raise ToolError("会话工具配置无效")
        if len(argv) == 1:
            serve(config)
        elif argv[1] == "confirm" and config["provider"] == "dws":
            request = sys.stdin.buffer.read(LIMIT + 1)
            if len(request) > LIMIT:
                raise ToolError("确认参数过大；未发送")
            print(json.dumps(confirm(config, json.loads(request)), ensure_ascii=False))
        else:
            raise ToolError("未登记该写操作")
    except (ToolError, ValueError, KeyError, OSError) as error:
        message = str(error) if isinstance(error, ToolError) else "会话工具配置或参数无效"
        if argv[1:] == ["confirm"]:
            print(json.dumps({"error": message}, ensure_ascii=False))
        else:
            print(message, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
