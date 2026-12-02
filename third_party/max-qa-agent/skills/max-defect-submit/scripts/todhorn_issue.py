#!/usr/bin/env python3
"""提报腾黄 Issue 的轻量命令行工具。

用法见 SKILL.md。凭据从沙箱 /env 读取，不打印 token。
"""

import argparse
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request

DEFAULT_BASE = "https://api.maxiot.com/v3/max/todhorn/public"
PUBLIC_OSS = "sunmi-todhorn.oss-cn-hangzhou.aliyuncs.com"
INTERNAL_OSS = "sunmi-todhorn.oss-cn-hangzhou-internal.aliyuncs.com"

PROJECT_PRESETS = {
    "restaurant": {
        "tenant": "TNT2507318t916e5ft3qqqugb8yjjgg9i3",
        "portfolio": "POC2603042z9e92z8syxuaz75azv166hif",
        "prefix": "F38R-",
    },
    "gpos": {
        "tenant": "TNT221031vlpmjl9c7vmj0afql3d6ri6f9",
        "portfolio": "POC250807z54j6ukn9c7rkqmrijtgzlyl0",
        "prefix": "S02R-",
    },
}

PORTFOLIO_TO_TENANT = {
    preset["portfolio"]: preset["tenant"] for preset in PROJECT_PRESETS.values()
}


class ApiError(RuntimeError):
    pass


def _read_local_credentials_token():
    repo_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))
    cred_file = os.path.join(repo_root, ".local-credentials.json")
    if os.path.isfile(cred_file):
        try:
            with open(cred_file, encoding="utf-8") as fh:
                data = json.load(fh)
            tok = (data.get("todhornToken") or "").strip()
            if tok:
                return tok
        except Exception:  # noqa: BLE001
            pass
    env_sh = os.path.expanduser("~/.agent-fleet/cred/todhorn-env.sh")
    if os.path.isfile(env_sh):
        try:
            with open(env_sh, encoding="utf-8") as fh:
                for line in fh:
                    m = re.match(r'^\s*(?:export\s+)?TODHORN_TOKEN=["\']?([^"\'#\s]+)', line)
                    if m:
                        return m.group(1).strip()
        except Exception:  # noqa: BLE001
            pass
    return ""


def read_env(project=None, portfolio_code=None, tenant_code=None):
    preset = PROJECT_PRESETS.get((project or "").strip().lower()) or {}
    token = (os.environ.get("TODHORN_TOKEN") or "").strip() or _read_local_credentials_token()
    tenant = (
        (tenant_code or "").strip()
        or preset.get("tenant", "")
        or PORTFOLIO_TO_TENANT.get((portfolio_code or "").strip(), "")
        or (os.environ.get("TODHORN_TENANT") or "").strip()
    )
    if token and tenant:
        return token, tenant
    addr = (os.environ.get("SANDKING_HTTP_ADDR") or "127.0.0.1:10000").strip().rstrip("/")
    if addr.startswith(":"):
        addr = "http://127.0.0.1" + addr
    elif not addr.startswith(("http://", "https://")):
        addr = "http://" + addr
    try:
        with urllib.request.urlopen(addr + "/env", timeout=10) as resp:
            data = json.loads(resp.read().decode("utf-8"))
    except Exception as exc:  # noqa: BLE001
        raise ApiError(
            "缺少腾黄凭据或租户编码：请在工作台「初始化配置 → 腾黄缺陷提报」中填入个人 Token，"
            "并在命令中指定 --project restaurant|gpos 或 --portfolio-code（底层原因：%s）"
            % type(exc).__name__
        ) from exc
    token = token or (data.get("USER_TOKEN") or "").strip()
    tenant = tenant or (data.get("TENANT_CODE") or "").strip()
    if not token or not tenant:
        raise ApiError("缺少腾黄 Token 或租户编码（请在工作台初始化向导中配置）")
    return token, tenant


def base_url():
    return (os.environ.get("TODHORN_BASE_URL") or DEFAULT_BASE).rstrip("/")


def call(facade, method, request, token, tenant, timeout=40):
    body = json.dumps(
        {"request": request, "context": {"tenantCode": tenant}},
        ensure_ascii=False,
    ).encode("utf-8")
    req = urllib.request.Request(
        "%s/%s/%s" % (base_url(), facade, method),
        data=body,
        method="POST",
        headers={"Content-Type": "application/json", "X-Token": token},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            envelope = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        raise ApiError("%s/%s http %s" % (facade, method, exc.code)) from exc
    except Exception as exc:  # noqa: BLE001
        raise ApiError("%s/%s 请求失败：%s" % (facade, method, type(exc).__name__)) from exc
    if not envelope.get("success"):
        raise ApiError("%s/%s 被拒绝：%s" % (facade, method, envelope.get("msg") or "unknown"))
    return envelope.get("data")


def default_portfolio_version_code():
    """从当前会话上下文取解决方案版本，避免 Issue 的“解决方案版本”为空。"""
    try:
        out = subprocess.run(
            ["max-solution", "context"],
            capture_output=True,
            text=True,
            timeout=15,
        )
        if out.returncode == 0:
            data = json.loads(out.stdout)
            return (data.get("context") or {}).get("portfolioVersionCode") or ""
    except Exception:  # noqa: BLE001
        pass
    return ""


def compact_html(html):
    """压掉描述里的换行/空行：腾黄会把换行渲染成额外空行，用 <br> 控制换行。"""
    if not isinstance(html, str):
        return html
    return re.sub(r"[ \t]*\r?\n[ \t]*", "", html).strip()


PREFIX_RE = re.compile(r"^(【[^】]*】)+")
VERSION_RE = re.compile(r"^V\d+(\.\d+){1,2}$")
CLOSED_TAGS = {"待确认", "web-test", "台式", "历史遗留", "需求文档"}
END_TAGS = {"配置端", "展示端", "TV端", "web端", "收银端"}


def validate_title(title):
    """按 1.8.5 标题规范体检，返回错误列表（空表示通过）。"""
    errors = []
    if not title:
        return ["标题为空"]
    m = PREFIX_RE.match(title)
    segs = re.findall(r"【([^】]*)】", m.group(0)) if m else []
    if not segs:
        return ["缺少前缀段，应为 【需求名·模块】【V版本】"]
    if len(segs) > 3:
        errors.append("前缀段数 %d 超过上限 3：%s" % (len(segs), "".join("【%s】" % s for s in segs)))
    if "showcase" in segs and segs[0] != "showcase":
        errors.append("【showcase】必须固定在第 1 位")
    for s in segs:
        if s in CLOSED_TAGS:
            if s == "待确认":
                errors.append("【待确认】不再作前缀，改为标题末尾（待确认）")
            elif s == "需求文档":
                errors.append("【需求文档】并入模块段，写成 【需求名·需求文档】")
            else:
                errors.append("【%s】属于环境/来源备注，写入扩展字段或描述，不作前缀" % s)
    body = segs[1:] if segs and segs[0] == "showcase" else segs
    if not body or not VERSION_RE.match(body[-1]):
        if body and re.match(r"^V?\d+(\.\d+){1,2}$", body[-1]) and not body[-1].startswith("V"):
            errors.append("版本段必须带 V：应为 【V%s】" % body[-1])
        else:
            errors.append("最后一段必须是版本，如 【V2.16.1】")
    for s in body:
        if s in END_TAGS:
            errors.append("端标签【%s】不写进标题，写入扩展字段「影响端」" % s)
    if len(body) >= 2:
        module = body[0]
        rest = "".join(body[1:])
        if ("展示端" in module and "配置端" in rest) or ("配置端" in module and "展示端" in rest):
            errors.append("模块段与端标签矛盾：模块端与后面的端标签指向不同端")
    # 跨段重复词：后段词被前段包含（报表·营业概览 / 报表；TV配置端 / 配置端）
    tokens = [[t for t in re.split(r"[·・/\-\s]+", s) if t] for s in body]
    for i in range(len(tokens)):
        for j in range(i + 1, len(tokens)):
            for a in tokens[i]:
                for b in tokens[j]:
                    if a == b or (len(b) >= 2 and b in a):
                        errors.append("前缀重复词：「%s」与「%s」表达同一维度" % (a, b))
    return errors


def check_titles(items):
    bad = 0
    for index, item in enumerate(items, 1):
        errs = validate_title(item.get("title", ""))
        if errs:
            bad += 1
            print("✗ #%d %s" % (index, item.get("title", "")))
            for e in errs:
                print("   - %s" % e)
    print("体检完成：%d 条，%d 条不通过" % (len(items), bad), flush=True)
    return bad


def cmd_check_titles(args):
    items = json.load(open(args.input, encoding="utf-8"))
    if not isinstance(items, list):
        raise ApiError("输入文件必须是数组")
    return 1 if check_titles(items) else 0


def get_issue(code, portfolio, token, tenant):
    return call(
        "IssueQueryFacade",
        "getIssue",
        {"issueCode": code, "portfolioCode": portfolio},
        token,
        tenant,
    )


def update_fields(code, portfolio, fields, token, tenant, delay=1.5, retries=4):
    last = None
    for _ in range(retries):
        issue = get_issue(code, portfolio, token, tenant)
        if not issue:
            time.sleep(max(delay, 3))
            continue
        try:
            return call(
                "IssueCommandFacade",
                "updateIssueFields",
                {
                    "issueCode": code,
                    "portfolioCode": portfolio,
                    "expectedVersion": issue.get("version", 0),
                    "fields": fields,
                },
                token,
                tenant,
            )
        except ApiError as exc:
            last = exc
            time.sleep(max(delay, 2))
    raise last or ApiError("%s 更新失败" % code)


def load_extend_config(path):
    """读取 MCP issue_get_extension_configuration 的 data，建立名称到 ID 的映射。"""
    with open(path, "r", encoding="utf-8") as handle:
        raw = json.load(handle)
    if isinstance(raw, dict) and isinstance(raw.get("data"), dict):
        raw = raw["data"]
    if not isinstance(raw, dict):
        raise ApiError("扩展字段配置格式不正确")
    fields = {}
    for field in raw.get("fields") or []:
        if not field.get("active", True):
            continue
        name = field.get("nameZh") or field.get("nameEn")
        if not name or not field.get("fieldId"):
            continue
        fields[name] = {
            "fieldId": field["fieldId"],
            "fieldType": field.get("fieldType", "SINGLE"),
            "options": {
                opt["name"]: opt["optionId"]
                for opt in field.get("options") or []
                if opt.get("active", True) and opt.get("optionId")
            },
        }
    if not fields:
        raise ApiError("扩展字段配置为空")
    return {"configVersion": raw.get("configVersion", 0), "fields": fields}


def resolve_extend(config, values):
    """把 {"发现阶段": "模块测试", "影响端": ["手持端"]} 解析成 extendFields。"""
    if not isinstance(values, dict) or not values:
        return []
    resolved = []
    for name, value in values.items():
        field = config["fields"].get(name)
        if not field:
            raise ApiError("扩展字段不存在或未启用：%s" % name)
        names = value if isinstance(value, list) else [value]
        option_ids = []
        for option_name in names:
            if option_name in (None, ""):
                continue
            option_id = field["options"].get(option_name)
            if not option_id:
                raise ApiError("扩展字段 %s 无此选项：%s" % (name, option_name))
            option_ids.append(option_id)
        if not option_ids:
            continue
        if field["fieldType"] == "SINGLE" and len(option_ids) > 1:
            raise ApiError("扩展字段 %s 是单选，只能填一个选项" % name)
        resolved.append({"fieldId": field["fieldId"], "optionIds": option_ids})
    return resolved


def get_issue_extend_fields(code, portfolio, title, token, tenant):
    """getIssue 不返回扩展字段，按标题到 pageIssues 精确匹配 issueCode 后取回。"""
    if not title:
        return []
    page = call(
        "IssueQueryFacade",
        "pageIssues",
        {
            "portfolioCode": portfolio,
            "pageNum": 1,
            "pageSize": 20,
            "title": title,
            "includeExtendFields": True,
        },
        token,
        tenant,
    )
    for row in (page or {}).get("list") or []:
        if row.get("issueCode") == code:
            return row.get("extendFields") or []
    return []


def decode_extend(config, extend_fields):
    """把接口返回的 extendFields 还原成选项名，便于回读核对。"""
    decoded = []
    for item in extend_fields or []:
        selected = item.get("selectedOptions") or []
        selected_ids = [s.get("optionId") if isinstance(s, dict) else s for s in selected]
        field = next(
            ((name, spec) for name, spec in config["fields"].items() if spec["fieldId"] == item.get("fieldId")),
            None,
        )
        if not field:
            decoded.append({"fieldId": item.get("fieldId"), "value": selected_ids})
            continue
        name, spec = field
        values = [option_name for option_name, option_id in spec["options"].items() if option_id in selected_ids]
        decoded.append({"field": name, "value": values})
    return decoded


def cmd_create(args, token, tenant):
    items = json.load(open(args.input, encoding="utf-8"))
    if not isinstance(items, list):
        raise ApiError("输入文件必须是数组")
    if check_titles(items):
        raise ApiError("标题体检未通过，已中止建单；修正后重跑，或按需调整 issues.json")
    config = load_extend_config(args.extend_config) if args.extend_config else None
    version_code = args.portfolio_version_code or default_portfolio_version_code()
    if not version_code:
        sys.stderr.write("warn: 未取到 portfolioVersionCode，解决方案版本将为空\n")
    created = []
    for index, item in enumerate(items, 1):
        req = dict(item)
        req["portfolioCode"] = args.portfolio_code
        if version_code:
            req.setdefault("portfolioVersionCode", version_code)
        req.setdefault("issueCategory", "FUNCTION")
        if "description" in req:
            req["description"] = compact_html(req["description"])
        extend = req.pop("extend", None)
        if extend:
            if not config:
                raise ApiError("使用 extend 时必须提供 --extend-config")
            req["extendFields"] = resolve_extend(config, extend)
            req["configVersion"] = config["configVersion"]
        elif "extendFields" in req and "configVersion" not in req:
            if not config:
                raise ApiError("提交 extendFields 时必须提供 configVersion 或 --extend-config")
            req["configVersion"] = config["configVersion"]
        data = call("IssueCommandFacade", "createIssue", req, token, tenant)
        created.append({"issueCode": data.get("issueCode"), "title": data.get("title")})
        print("OK %s %s" % (data.get("issueCode"), data.get("title")), flush=True)
        if index < len(items):
            time.sleep(args.delay)
    print(json.dumps(created, ensure_ascii=False, indent=2))


def cmd_update_fields(args, token, tenant):
    fields = []
    for pair in args.set:
        key, _, value = pair.partition("=")
        if not key:
            raise ApiError("字段格式应为 key=value")
        fields.append({"key": key, "value": value})
    for pair in args.set_file:
        key, _, path = pair.partition("=")
        if not key or not path:
            raise ApiError("文件字段格式应为 key=path")
        with open(path, "r", encoding="utf-8") as handle:
            fields.append({"key": key, "value": handle.read()})
    for field in fields:
        if field["key"] == "description":
            field["value"] = compact_html(field["value"])
    data = update_fields(args.issue, args.portfolio_code, fields, token, tenant, args.delay)
    print(json.dumps({"issueCode": data.get("issueCode"), "title": data.get("title")}, ensure_ascii=False, indent=2))


def cmd_upload(args, token, tenant):
    path = args.file
    name = args.name or os.path.basename(path)
    with open(path, "rb") as handle:
        payload = handle.read()
    prepared = call(
        "IssueCommandFacade",
        "prepareIssueAttachmentUpload",
        {
            "issueCode": args.issue,
            "portfolioCode": args.portfolio_code,
            "fileName": name,
            "fileSize": len(payload),
        },
        token,
        tenant,
    )
    put_url = prepared["putUrl"]
    # 预签名 putUrl 是公网域名，本机办公网可直连；只有云端 AIDE 容器走内网更快，
    # 用 TODHORN_OSS_INTERNAL=1 显式开启，避免宿主机上无条件改内网导致 PUT 超时。
    if os.environ.get("TODHORN_OSS_INTERNAL") == "1" and PUBLIC_OSS in put_url:
        put_url = put_url.replace(PUBLIC_OSS, INTERNAL_OSS)
    put_req = urllib.request.Request(
        put_url,
        data=payload,
        method="PUT",
        headers={"Content-Type": prepared.get("contentType") or "application/octet-stream"},
    )
    with urllib.request.urlopen(put_req, timeout=120) as resp:
        if resp.status not in (200, 201, 204):
            raise ApiError("OSS 上传失败：HTTP %s" % resp.status)
    call(
        "IssueCommandFacade",
        "confirmIssueAttachmentUpload",
        {
            "issueCode": args.issue,
            "portfolioCode": args.portfolio_code,
            "objectKey": prepared["objectKey"],
            "fileName": name,
            "fileSize": len(payload),
        },
        token,
        tenant,
    )
    print(json.dumps({"issueCode": args.issue, "fileName": name, "fileSize": len(payload)}, ensure_ascii=False))


def cmd_assign(args, token, tenant):
    for index, code in enumerate(args.issues.split(",")):
        code = code.strip()
        if not code:
            continue
        update_fields(code, args.portfolio_code, [{"key": "executorId", "value": args.user_id}], token, tenant, args.delay)
        print("OK %s executorId=%s" % (code, args.user_id), flush=True)
        if index + 1 < len(args.issues.split(",")):
            time.sleep(args.delay)


def cmd_verify(args, token, tenant):
    config = load_extend_config(args.extend_config) if args.extend_config else None
    for index, code in enumerate(args.issues.split(",")):
        code = code.strip()
        if not code:
            continue
        issue = get_issue(code, args.portfolio_code, token, tenant) or {}
        extend_fields = get_issue_extend_fields(code, args.portfolio_code, issue.get("title"), token, tenant)
        record = {
            "issueCode": issue.get("issueCode"),
            "status": issue.get("status"),
            "priority": issue.get("priority"),
            "severity": issue.get("severity"),
            "issueCategory": issue.get("issueCategory"),
            "portfolioVersionCode": issue.get("portfolioVersionCode"),
            "portfolioVersionName": issue.get("portfolioVersionName"),
            "projectCode": issue.get("projectCode"),
            "iterationCode": issue.get("iterationCode"),
            "executorId": issue.get("executorId"),
            "title": issue.get("title"),
            "extendFields": decode_extend(config, extend_fields) if config else extend_fields,
        }
        print(json.dumps(record, ensure_ascii=False))
        time.sleep(args.delay)


def cmd_search(args, token, tenant):
    req = {
        "portfolioCode": args.portfolio_code,
        "pageNum": args.page_num,
        "pageSize": args.page_size,
        "includeExtendFields": True,
    }
    if args.keyword:
        req["title"] = args.keyword
    data = call("IssueQueryFacade", "pageIssues", req, token, tenant) or {}
    items = data.get("list") or []
    summary = {
        "total": data.get("total", len(items)),
        "pageNum": args.page_num,
        "pageSize": args.page_size,
        "items": [
            {
                "issueCode": it.get("issueCode"),
                "title": it.get("title"),
                "status": it.get("status"),
                "priority": it.get("priority"),
                "severity": it.get("severity"),
                "projectCode": it.get("projectCode"),
            }
            for it in items
        ],
    }
    print(json.dumps(summary, ensure_ascii=False, indent=2))


def cmd_get(args, token, tenant):
    issue = call(
        "IssueQueryFacade",
        "getIssue",
        {"portfolioCode": args.portfolio_code, "issueCode": args.issue},
        token,
        tenant,
    )
    attachments = call(
        "IssueQueryFacade",
        "listIssueAttachments",
        {"portfolioCode": args.portfolio_code, "issueCode": args.issue},
        token,
        tenant,
    )
    print(json.dumps({"issue": issue, "attachments": attachments or []}, ensure_ascii=False, indent=2))


def main():
    parser = argparse.ArgumentParser(description="提报腾黄 Issue")
    parser.add_argument(
        "--project",
        choices=sorted(PROJECT_PRESETS.keys()),
        default="",
        help="内置项目预设（restaurant=全球主线 F38R-*，gpos=泰国 GPOS S02R-*），自动匹配租户与方案编码",
    )
    parser.add_argument("--tenant-code", default="", help="显式租户编码（TNT 前缀，可选）")
    parser.add_argument("--portfolio-code", required=False, default="", help="方案根编码（POC 前缀；传 --project 时自动填充）")
    parser.add_argument("--portfolio-version-code", default="", help="解决方案版本（PVC 前缀）；缺省取当前会话版本")
    parser.add_argument("--delay", type=float, default=1.5, help="请求间隔秒数")
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("check-titles")
    p.add_argument("--input", required=True)
    p.set_defaults(func=cmd_check_titles)

    p = sub.add_parser("search", help="按标题关键词分页查重（pageIssues）")
    p.add_argument("--keyword", default="", help="标题检索词")
    p.add_argument("--page-num", type=int, default=1)
    p.add_argument("--page-size", type=int, default=50)
    p.set_defaults(func=cmd_search)

    p = sub.add_parser("get", help="读取单条 Issue 详情及附件列表")
    p.add_argument("--issue", required=True)
    p.set_defaults(func=cmd_get)

    p = sub.add_parser("create")
    p.add_argument("--input", required=True)
    p.add_argument("--extend-config", default="", help="MCP issue_get_extension_configuration 返回的 data JSON")
    p.set_defaults(func=cmd_create)

    p = sub.add_parser("update-fields")
    p.add_argument("--issue", required=True)
    p.add_argument("--set", action="append", default=[])
    p.add_argument("--set-file", action="append", default=[], help="key=path，从 UTF-8 文件读取长文本")
    p.set_defaults(func=cmd_update_fields)

    p = sub.add_parser("upload")
    p.add_argument("--issue", required=True)
    p.add_argument("--file", required=True)
    p.add_argument("--name", default="")
    p.set_defaults(func=cmd_upload)

    p = sub.add_parser("assign")
    p.add_argument("--issues", required=True)
    p.add_argument("--user-id", required=True)
    p.set_defaults(func=cmd_assign)

    p = sub.add_parser("verify")
    p.add_argument("--issues", required=True)
    p.add_argument("--extend-config", default="", help="用于把扩展字段还原成选项名")
    p.set_defaults(func=cmd_verify)

    args = parser.parse_args()
    if args.command == "check-titles":
        try:
            return args.func(args)
        except ApiError as exc:
            sys.stderr.write("todhorn error: %s\n" % exc)
            return 1
    if not args.portfolio_code and args.project in PROJECT_PRESETS:
        args.portfolio_code = PROJECT_PRESETS[args.project]["portfolio"]
    if not args.portfolio_code:
        parser.error("请通过 --project restaurant|gpos 或 --portfolio-code 指定目标方案")
    try:
        token, tenant = read_env(args.project, args.portfolio_code, args.tenant_code)
        args.func(args, token, tenant)
    except ApiError as exc:
        sys.stderr.write("todhorn error: %s\n" % exc)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())