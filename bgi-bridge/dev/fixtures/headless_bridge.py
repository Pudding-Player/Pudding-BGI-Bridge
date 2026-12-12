"""Isolated Bridge v1 HTTP simulator.

Only the fixture is simulated. The stdio plugin still discovers the catalog, checks
effects, issues real HTTP requests, polls and cancels jobs. Each profile owns its
synthetic files and in-memory jobs. No operation attaches to a host process.
"""

import copy
import hashlib
import json
import re
import threading
import time
import uuid
from collections import Counter
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlsplit

from jsonschema import Draft202012Validator


ROOT = "/bridge/v1"
TERMINAL = {"completed", "cancelled", "failed", "interrupted"}
RUN_METHODS = {"bgi.run_one_dragon", "bgi.run_script_group", "bgi.run_script_groups"}
HOST_DOCS = Path(__file__).resolve().parents[2] / "managed/generated/host-documentation.json"
REGISTRATIONS = Path(__file__).resolve().parents[1] / "bgi-method-metadata.json"
PAGES = {
    "home": "启动", "triggers": "实时触发", "tasks": "独立任务", "scheduler": "调度器",
    "oneDragon": "一条龙", "javascript": "JS 脚本", "pathing": "地图追踪",
    "keyMouse": "录制回放", "macros": "操控辅助", "music": "音乐", "hotkeys": "快捷键",
    "keyBindings": "按键绑定", "notifications": "通知", "settings": "通用设置",
}
DEFAULT_GROUPS = {
    "晶蝶采集": ("Pathing", "晶蝶采集", "02-蒙德风起地-8只.json"),
    "自动狗粮": ("Pathing", "自动狗粮", "纳塔狗粮路线.json"),
    "每日委托": ("Javascript", "每日委托", "每日委托"),
    "体力清理": ("Javascript", "自动秘境", "自动秘境"),
    "枫丹锄地": ("Pathing", "枫丹锄地", "枫丹精英线路.json"),
    "鱼获材料": ("Javascript", "钓鱼一条龙", "钓鱼一条龙"),
    "矿点路线": ("Pathing", "矿点路线", "白铁块路线.json"),
    "领取派遣": ("Javascript", "派遣助手", "自动探索派遣"),
}
DEFAULT_SETTINGS = {
    "triggerInterval": 50,
    "autoPickConfig.enabled": True,
    "autoPickConfig.fastModeEnabled": False,
    "autoPickConfig.mode": "Whitelist",
    "autoPickConfig.ocrEngine": "Paddle",
    "autoPickConfig.itemIconLeftOffset": 60,
    "autoPickConfig.itemTextLeftOffset": 115,
    "autoPickConfig.itemTextRightOffset": 400,
    "autoPickConfig.pickKey": "F",
    "autoPickConfig.blacklistModePickEnabled": False,
    "autoPickConfig.whitelistModeDoNotPickEnabled": True,
    "autoSkipConfig.enabled": False,
    "autoFightConfig.burstEnabled": True,
    "autoFightConfig.strategyName": "根据队伍自动选择",
    "autoFightConfig.guardianAvatar": "",
    "macroConfig.combatMacroEnabled": False,
    "hotKeyConfig.autoFightHotkey": "",
    "hotKeyConfig.autoFightHotkeyType": "KeyboardMonitor",
    "autoDomainConfig.rewardRecognitionEnabled": False,
    "notificationConfig.emailNotificationEnabled": True,
    "notificationConfig.notificationEventSubscribe": "",
    "notificationConfig.dragonEndSummaryEnabled": False,
    "notificationConfig.telegramProxyEnabled": False,
    "maskWindowConfig.maskEnabled": True,
    "autoFishingConfig.enabled": False,
}
ENUMS = {"autoPickConfig.mode": ["Blacklist", "Whitelist"], "autoPickConfig.ocrEngine": ["Paddle", "Yap"],
         "hotKeyConfig.autoFightHotkeyType": ["GlobalRegister", "KeyboardMonitor"]}
RESOURCE_DIRS = {"js": "JsScript", "pathing": "AutoPathing", "combat": "AutoFight", "tcg": "AutoGeniusInvokation"}
SCRIPT_LIBRARY = {
    "钓鱼一条龙": ("按选择的鱼塘捕获渔获、鱼获及精炼材料", {"fishPonds": ["蒙德", "璃月"]}),
    "背包统计和采集": ("读取背包中的材料库存，按所选材料执行采集", {"items": ["白铁块"], "collect": False}),
    "自动探索派遣": ("领取探索派遣奖励，可选择是否重新派遣", {"redispatch": True}),
    "自动找宝箱": ("在指定范围查找宝箱并显示附近宝箱位置", {"searchRadius": 120}),
    "自动采矿": ("按路线采集白铁块和水晶块", {"oreTypes": ["白铁块", "水晶块"]}),
}
ROUTE_LIBRARY = {
    "析晶褶伞": ("新基捷城市区-40个.json", "新基捷城市区采集 40 个析晶褶伞", 40),
    "晶蝶采集": ("02-蒙德风起地-8只.json", "蒙德风起地 8 只晶蝶", 8),
    "自动狗粮": ("纳塔狗粮路线.json", "纳塔调查点与圣遗物狗粮地图追踪路线", 12),
}
# Replay files carry their own recording clock. They are independent of the live job ledger.
FAILURE_ANCHOR = "执行脚本时发生异常"
HISTORY = [
    ("19:41:41", "INF", "T101", "ScriptGroup", "启动配置组晶蝶采集"),
    ("19:44:00", "WRN", "T102", "AutoPick", "自动拾取交互被黑曜石秘藏界面打断"),
    ("19:46:12", "ERR", "T103", "ScriptGroup", FAILURE_ANCHOR + "：配置组自动狗粮失败，路线超时"),
    ("19:48:03", "ERR", "T104", "Pathing", FAILURE_ANCHOR + "：配置组枫丹锄地失败，路径点识别丢失"),
    ("19:52:08", "INF", "T105", "Fishing", "钓鱼一条龙本轮结束"),
]


def timestamp():
    return datetime.now(timezone.utc).isoformat()


def encode(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def digest(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def save_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(encode(value), encoding="utf-8", newline="")


def relative_path(text):
    parts = text.replace("\\", "/").split("/")
    if any(not part or part in (".", "..") or ":" in part or part.endswith((" ", ".")) for part in parts):
        raise Failure(400, "INVALID_ARGUMENT", "需要目录内的相对路径")
    return "/".join(parts)


def component(text):
    if "/" in relative_path(text):
        raise Failure(400, "INVALID_ARGUMENT", "名称必须是单个路径片段")
    return text


def page(items, args, default=20):
    start = args.get("offset", 0)
    selected = items[start:start + args.get("limit", default)]
    end = start + len(selected)
    return dict(items=selected, total=len(items), offset=start, nextOffset=end if end < len(items) else None)


class Failure(Exception):
    def __init__(self, status, code, message):
        super().__init__(message)
        self.status, self.code, self.message = status, code, message


class Catalog:
    """Immutable discovery data shared by all profiles of one server."""

    def __init__(self, snapshot):
        directory = snapshot["catalog"]
        self.version = directory["catalogVersion"]
        self.groups = directory["groups"]
        self.entries = directory["items"]
        self.contracts = snapshot["contracts"]
        for method_id, registration in json.loads(REGISTRATIONS.read_bytes()).items():
            if method_id in self.contracts:
                self.contracts[method_id]["allowedDuringPreparation"] = registration["allowedDuringPreparation"]
        self.info = snapshot["info"]
        self.ids = {item["methodId"].casefold(): item["methodId"] for item in self.entries}
        if (len(self.ids) != directory["total"] or set(self.ids.values()) != set(self.contracts)
                or any(item["catalogVersion"] != self.version for item in self.contracts.values())):
            raise ValueError("桥接口快照不完整或目录版本不一致")
        self.validators = {name: Draft202012Validator(desc["inputSchema"])
                           for name, desc in self.contracts.items()}
        self.parts = {name: set(re.split(r"[._+/:~-]", name.casefold())) for name in self.contracts}
        self.host = json.loads(HOST_DOCS.read_bytes())
        self.settings = {name[8:]: value for name, value in self.contracts.items() if name.startswith("setting.")}
        self.setting_ids = {name.casefold(): name for name in self.settings}
        self.commands = {name: value for name, value in self.contracts.items() if name.startswith("cmd.")}
        self._properties = {f"{row['source']}:{row['line']}": row for row in self.host["entries"].values()
                            if row["kind"] == "property"}

    def resolve(self, name):
        found = self.ids.get(name.casefold())
        if not found:
            raise Failure(404, "NOT_FOUND", f"没有这个方法：{name}")
        return found

    def property(self, path):
        reference = self.settings[path]["guide"].get("sourceReference")
        return self._properties.get(reference, {})

    def describe(self, state, name):
        item = self.contracts[self.resolve(name)]
        return state.apply_availability(dict(item, instanceId=state.instance))

    def _score(self, item, term):
        name = item["methodId"]
        score = 10 if term in self.parts[name] else 5 if term in name.casefold() else 0
        if term in item["displayName"].casefold():
            score += 6
        if term in item["summary"].casefold():
            score += 3
        if any(term in hint.casefold() for hint in item.get("whenToUse", [])):
            score += 1
        return score

    def search(self, state, query):
        needle = query.get("q", [""])[0].strip().casefold()
        group = query.get("group", [""])[0].casefold()
        offset = max(0, int(query.get("offset", [0])[0]))
        limit = int(query.get("limit", [50])[0])
        terms = list(dict.fromkeys(t for t in re.split(r"[\s,，、/|;；]+", needle) if t))
        required = [t[1:] for t in terms if t.startswith("+") and len(t) > 1]
        terms = [t[1:] if t.startswith("+") and len(t) > 1 else t for t in terms]
        exact = self.ids.get(needle)
        ranked = []
        for item in self.entries:
            if (group and item["group"].casefold() != group) or (exact and item["methodId"] != exact):
                continue
            if not all(self._score(item, term) for term in required):
                continue
            score = sum(self._score(item, term) for term in terms)
            if score or not terms:
                ranked.append((item["group"] == "ui", -score, item["methodId"], item))
        result = page([item for _, _, _, item in sorted(ranked)],
                      dict(offset=offset, limit=min(limit, 100) if limit > 0 else 50))
        result["items"] = [state.apply_availability(dict(item)) for item in result["items"]]
        if needle and not result["total"]:
            gap = uuid.uuid4().hex
            state.gaps.add(gap)
            result.update(gapId=gap, hint="常规接口没有命中，可按当前本体能力目录核对。")
        return dict(result, catalogVersion=self.version, groups=self.groups)


def route_data(name, count):
    return {"info": {"name": name, "type": "collect"},
            "positions": [{"id": i + 1, "x": i * 2, "y": i * 3, "type": "target"} for i in range(count)]}


class Repository:
    """Separate repository entries and local installations, with per-file contents."""

    def __init__(self, user, installed):
        self.user = user
        self.items = {}
        self.files = {}
        self.installed = set()
        for name, (description, settings) in SCRIPT_LIBRARY.items():
            manifest = {"name": name, "description": description, "version": "1.0.0", "main": "main.js"}
            self.add("js", name, description, {
                "manifest.json": encode(manifest), "settings.json": encode(settings),
                "README.md": f"# {name}\n{description}\n参数 {encode(settings)}",
                "main.js": f"// {name}：{description}\n// 配置项 {', '.join(settings)}",
            })
        for name, (filename, description, count) in ROUTE_LIBRARY.items():
            self.add("pathing", name, description, {filename: encode(route_data(filename, count))})
        save_json(self.user/"Subscriptions"/"repository.json", [])
        for path in installed:
            self.install(path)

    def add(self, category, name, description, files):
        path = category + "/" + name
        children = []
        for filename, text in files.items():
            child = path + "/" + filename
            self.files[child] = text
            children.append(dict(path=child, name=filename, type="file", description=description, requirements=[]))
        self.items[path] = dict(path=path, category=category, name=name, type="directory",
                                version="1.0.0", description=description, requirements=[], children=children,
                                executionScope="directoryRecursive" if category == "pathing" else "script")

    def search(self, args):
        query = args["query"].strip().casefold()
        category = args.get("category", "all")
        ranked = []
        for path, item in self.items.items():
            if category not in ("all", item["category"]):
                continue
            title = item["name"].casefold()
            desc = item["description"].casefold()
            named = title in query or desc in query
            score = 140 if query in (title, desc) else 100 if named else 60 if query in title else 20 if query in desc else 0
            if score:
                ranked.append((-score, path, dict(item, namedInQuery=named)))
        result = page([item for _, _, item in sorted(ranked)], args, 8)
        return dict(result, source="centralRepository", category=category, query=args["query"],
                    indexFreshness="current", repositoryTime=datetime.now(timezone.utc).strftime("%Y%m%d%H%M%S"))

    def read(self, args):
        path = relative_path(args["path"])
        if path not in self.files:
            raise Failure(404, "NOT_FOUND", "中央仓库中没有这个文本文件")
        source = self.files[path]
        lines = source.splitlines()
        start, count = args.get("startLine", 1), args.get("maxLines", 160)
        needle = args.get("contains", "").casefold()
        available = range(start - 1, len(lines))
        hits = [i for i in available if needle and needle in lines[i].casefold()]
        selection = (sorted({i for n in hits for i in range(max(start - 1, n - 6), min(n + 13, len(lines)))})
                     if needle else list(available))
        output = [dict(line=i + 1, text=lines[i]) for i in selection[:count]]
        return dict(source="centralRepository", path=path, sha256=digest(source),
                    totalLines=len(lines), lines=output, startLine=start,
                    matchCount=len(hits), matchedLines=[i + 1 for i in hits[:240]],
                    truncated=len(selection) > count, nextLine=selection[count] + 1 if len(selection) > count else None)

    def target(self, path):
        path = relative_path(path)
        if path not in self.items:
            raise Failure(404, "NOT_FOUND", "中央仓库中不存在该精确订阅路径")
        category, name = path.split("/", 1)
        return self.user / RESOURCE_DIRS[category] / name

    def install(self, path):
        target = self.target(path)
        for child in self.items[path]["children"]:
            target.mkdir(parents=True, exist_ok=True)
            (target / child["name"]).write_text(self.files[child["path"]], encoding="utf-8", newline="")
        self.installed.add(path)
        save_json(self.user/"Subscriptions"/"repository.json", sorted(self.installed))

    def subscribe(self, args):
        paths = list(dict.fromkeys(args["paths"]))
        for path in paths:
            if self.target(path).exists() and path not in self.installed:
                raise Failure(409, "LOCAL_RESOURCE_CONFLICT", f"本地已有同路径未订阅资源：{path}")
        missing = [path for path in paths if not self.target(path).exists()]
        for path in missing:
            self.install(path)
        return dict(installed=True, paths=paths, importedPaths=missing,
                    verified=all(path in self.installed for path in paths), verificationScope="resourcePresence",
                    verificationReason="已回读订阅记录及目标目录。")

    def update(self, args):
        mode = args["mode"]
        if mode == "repositoryOnly":
            return dict(mode=mode, updatedPaths=[], completed=True, repositoryChanged=False,
                        verified=True, verificationScope="repositoryIndex", verificationReason="已检查中央索引。")
        paths = sorted(self.installed) if mode == "all" else args.get("paths", [])
        if mode == "selected" and (not paths or not set(paths).issubset(self.installed)):
            raise Failure(400, "INVALID_ARGUMENT", "需要已订阅的精确路径")
        for path in paths:
            self.install(path)
        return dict(mode=mode, updatedPaths=paths, completed=True, repositoryChanged=None)


def setting_default(metadata):
    """Read literal initializers only. Unobserved host values stay unknown."""
    initial = metadata.get("initial")
    if not initial:
        return None
    try:
        return json.loads(initial)
    except (json.JSONDecodeError, TypeError):
        return None


def value_kind(value, metadata):
    if value is not None:
        return {bool: "boolean", int: "integer", float: "number", str: "string",
                list: "array", dict: "object"}[type(value)]
    native = (metadata.get("valueType") or "").rstrip("?")
    if native in ("bool", "Boolean"):
        return "boolean"
    if native in ("int", "long", "Int32", "Int64", "byte", "short", "uint"):
        return "integer"
    if native in ("double", "float", "decimal"):
        return "number"
    if native.endswith("[]") or native.startswith(("List<", "ObservableCollection<")):
        return "array"
    return "string"


def setting_section(path):
    return path.partition(".")[0] if "." in path else "root"


class Settings:
    def __init__(self, user, configured):
        self.file = user / "config.json"
        self.values = dict(DEFAULT_SETTINGS)
        for channel in ("bark", "dingDingwebhook", "discordWebhook", "feishu", "gotify", "js",
                        "meow", "oneBot", "qq", "serverChan", "telegram", "webSocket",
                        "wechatClawbot", "windowsUwp", "workweixin", "xxtui"):
            self.values["notificationConfig." + channel + "NotificationEnabled"] = False
        self.values["notificationConfig.webhookEnabled"] = False
        self.values.update(configured)
        self.plans = {}
        self.changes = {}
        self.persist()

    def tree(self):
        nested = {}
        for key, value in self.values.items():
            parts = key.split(".")
            section = nested
            for part in parts[:-1]:
                section = section.setdefault(part, {})
            section[parts[-1]] = value
        return copy.deepcopy(nested)

    def persist(self):
        save_json(self.file, self.tree())

    def read(self, catalog, key):
        path = catalog.setting_ids.get(key.casefold())
        if not path:
            raise Failure(404, "NOT_FOUND", f"配置目录中没有 {key}。")
        metadata = catalog.property(path)
        initial = setting_default(metadata)
        # A source initializer describes a reference value, never a profile observation.
        value = self.values.get(path)
        readable = value is not None
        read_error = None if readable else "隔离配置中没有可读取的当前值。"
        kind = value_kind(value, metadata)
        sensitive = kind != "boolean" and path not in ENUMS and any(word in path.casefold() for word in (
            "token", "credential", "password", "secret", "apikey", "webhook", "cookie", "endpoint",
            "authorization", "url", "accesskey", "privatekey", "devicekey", "sendkey"))
        schema = {"type": kind}
        if path in ENUMS:
            schema["enum"] = ENUMS[path]
        writable = readable and metadata.get("writable", False) and not sensitive
        guide = catalog.settings[path]["guide"]
        known_default = initial is not None and not sensitive
        return dict(path=path, section=setting_section(path), description=catalog.settings[path]["summary"],
                    descriptionSource=guide.get("documentationSource"), sourceReference=guide.get("sourceReference"),
                    readable=readable, readError=read_error, valueSource="profile" if readable else "unavailable",
                    valueType=kind, currentValue="***REDACTED***" if sensitive and readable else value,
                    valueSchema=schema, valueVersion=digest(encode(value)) if readable else "", writable=writable,
                    writeRestriction=None if writable else read_error or "当前字段不支持直接写入", sensitive=sensitive,
                    defaultValueKnown=known_default, defaultValue=initial if known_default else None,
                    defaultValueSource="sourceInitializer" if known_default else None, allowedValues=ENUMS.get(path))

    def search(self, catalog, args):
        hits = []
        terms = [term.casefold() for term in args.get("terms", [])]
        for key, item in catalog.settings.items():
            if args.get("section") and setting_section(key).casefold() != args["section"].casefold():
                continue
            text = (key + " " + item["summary"]).casefold()
            if not all(term in text for term in terms):
                continue
            field = self.read(catalog, key)
            if args.get("writableOnly") and not field["writable"]:
                continue
            if args.get("valueType") and field["valueType"] != args["valueType"].casefold():
                continue
            hits.append(field)
        return dict(total=len(hits), items=hits[:args.get("limit", 30)])

    def preview(self, catalog, changes):
        differences, seen = [], set()
        for change in changes:
            current = self.read(catalog, change["path"])
            path = current["path"]
            if path in seen or not current["writable"]:
                raise Failure(400, "INVALID_ARGUMENT", f"重复或不可写的配置项：{path}")
            seen.add(path)
            if current["valueVersion"] != change["expectedVersion"]:
                raise Failure(409, "CONFIG_CONFLICT", f"{path} 已变化，请重新读取")
            validator = Draft202012Validator(current["valueSchema"])
            if not validator.is_valid(change["value"]):
                raise Failure(400, "INVALID_ARGUMENT", f"{path} 的新值不符合类型限制")
            differences.append(dict(path=path, before=current["currentValue"], after=change["value"],
                                    changed=change["value"] != current["currentValue"]))
        plan_id = uuid.uuid4().hex
        expires = datetime.now(timezone.utc) + timedelta(minutes=10)
        self.plans[plan_id] = (expires, differences)
        return dict(planId=plan_id, expiresAt=expires.isoformat(), differences=differences,
                    changesConfig=any(diff["changed"] for diff in differences))

    def commit(self, catalog, plan_id):
        plan = self.plans.pop(plan_id, None)
        if not plan or plan[0] < datetime.now(timezone.utc):
            raise Failure(409, "PLAN_EXPIRED", "预览已过期或找不到预览")
        differences = plan[1]
        for diff in differences:
            if self.read(catalog, diff["path"])["currentValue"] != diff["before"]:
                raise Failure(409, "CONFIG_CONFLICT", "预览后配置已变化")
        change_id = uuid.uuid4().hex
        recovery = self.file.parent / "recovery" / (change_id + ".json")
        save_json(recovery, differences)
        self.values.update({d["path"]: d["after"] for d in differences})
        self.persist()
        record = dict(changeId=change_id, state="committed", verified=True,
                      differences=differences, recordVersion=digest(encode(differences)), backupFile=str(recovery))
        self.changes[change_id] = record
        return record

    def dispatch(self, catalog, method, args, busy):
        if method.startswith("setting."):
            return self.read(catalog, method[8:])
        if method == "bgi.get_setting":
            return self.read(catalog, args["path"])
        if method == "bgi.search_settings":
            return self.search(catalog, args)
        if method == "bgi.list_setting_sections":
            counts = Counter(setting_section(name) for name in catalog.settings)
            return dict(sections=[dict(name=name, settingCount=count) for name, count in sorted(counts.items())])
        if method == "bgi.list_setting_changes":
            return dict(changes=list(reversed(self.changes.values())))
        if method == "bgi.preview_settings":
            return self.preview(catalog, args["changes"])
        if method in {"bgi.get_setting_change", "bgi.preview_setting_restore", "bgi.rollback_settings"}:
            record = self.changes.get(args["changeId"])
            if record is None:
                raise Failure(404, "NOT_FOUND", "没有这个设置变更记录")
            if method == "bgi.get_setting_change":
                return record
            paths = {d["path"] for d in record["differences"]}
            chosen = set(args.get("paths", paths))
            if not chosen.issubset(paths) or args.get("recordVersion", record["recordVersion"]) != record["recordVersion"]:
                raise Failure(409, "CONFIG_CONFLICT", "记录版本或目标路径与历史记录不一致")
            changes = []
            for diff in record["differences"]:
                if diff["path"] not in chosen:
                    continue
                current = self.read(catalog, diff["path"])
                if method == "bgi.rollback_settings" and current["currentValue"] != diff["after"]:
                    raise Failure(409, "CONFIG_CONFLICT", "设置在这次变更之后已被修改")
                changes.append(dict(path=diff["path"], value=diff["before"], expectedVersion=current["valueVersion"]))
            plan = self.preview(catalog, changes)
            if method == "bgi.preview_setting_restore":
                return dict(plan, changeId=record["changeId"], recordVersion=record["recordVersion"],
                            currentVersion=digest(encode(self.values)), mode="online", online=True,
                            canApply=plan["changesConfig"] and not busy, paths=sorted(chosen), configPath=str(self.file))
            if busy:
                raise Failure(409, "INVALID_STATE", "任务执行期间不能回退设置")
            return dict(self.commit(catalog, plan["planId"]), state="rolledBack")
        if method == "bgi.set_setting":
            return self.commit(catalog, self.preview(catalog, [args])["planId"])
        if method == "bgi.commit_settings":
            return self.commit(catalog, args["planId"])
        raise Failure(404, "NOT_FOUND", "未登记的设置方法")


def log_file(directory, date):
    if not re.fullmatch("[0-9]{8}", date):
        raise Failure(400, "INVALID_ARGUMENT", "date 必须是 yyyyMMdd 或 yyyy-MM-dd")
    return directory / "log" / f"better-genshin-impact{date}.log"


def log_line(entry):
    # Match HostLogTools.Parse: the final thread segment identifies a run.
    context = entry.get("archiveId") or entry["instanceId"]
    identity = f"{entry['source']}:{context}:{entry['thread']}"
    return (f"[{entry['time']}] [{entry['level']}] [{identity}] {entry['logger']}\n"
            f"{entry['message']}\n").encode("utf-8")


def log_result(directory, method, args, today, records):
    date = args.get("date", today).strip().replace("-", "").replace("/", "")
    path = log_file(directory, date)
    entries = records.get(date, [])
    size = path.stat().st_size if date in records else 0
    result = dict(date=date, exists=date in records, file=str(path), fileBytes=size,
                  headTruncated=False, availableDates=sorted(records, reverse=True)[:10])
    if not result["exists"]:
        result["note"] = "当天没有宿主日志文件。"
    elif any(e["source"] == "offlineSnapshot" for e in entries):
        result["note"] = ("offlineSnapshot 是按录制日期和时分秒回放的离线日志，与当前实例的作业无关联。"
                          "liveSession 是当前实例的实时事件，observedAt 为观测时间。两种时钟独立。")
    if method == "bgi.get_script_errors":
        # As in HostLogTools, an ERR alone is not a script exception. A group name
        # in an error is not a script name; this fixture has no script-finished markers.
        failures = []
        for entry in entries:
            first_line = entry["message"].splitlines()[0]
            if not first_line.startswith(FAILURE_ANCHOR):
                continue
            detail = first_line[len(FAILURE_ANCHOR):].lstrip(":： \t")
            info = {k: v for k, v in entry.items() if k not in ("message", "logger", "truncated")}
            failures.append(dict(info, script=None, error=detail, jsError=None, locations=[], context=[]))
        limit = min(args.get("limit", 3), 20)
        return dict(result, count=len(failures), failures=failures[-limit:])
    matches = [e for e in entries if
               (not args.get("level") or e["level"].casefold() == args["level"].casefold())
               and args.get("logger", "").casefold() in e["logger"].casefold()
               and args.get("contains", "").casefold() in e["message"].casefold()
               and e["thread"].casefold().endswith(args.get("thread", "").casefold())]
    return dict(result, scannedBytes=size, entriesSeen=len(entries), matched=len(matches),
                entries=matches[-args.get("limit", 30):])


class Profile:
    """One virtual host. Options describe its initial state and injected transport faults."""

    def __init__(self, id, variant, directory):
        self.id = id
        self.directory = Path(directory).resolve()
        self.user = self.directory / "User"
        if self.user.exists() and any(self.user.iterdir()):
            raise ValueError("需要空的隔离 User 目录")
        self.user.mkdir(parents=True, exist_ok=True)
        self.instance = uuid.uuid4().hex
        self.variant = copy.deepcopy(variant)
        self.enabled = not variant.get("disabled", False)
        self.running = variant.get("running", True)
        self.ready = variant.get("ready", self.running) and self.running
        self.width, self.height = variant.get("resolution", (1920, 1080))
        self.mode = variant.get("mode", "borderless")
        self.ready = self.ready and self.sixteen_nine and not variant.get("loading")
        self.busy = variant.get("busy", False)
        self.start_count = self.close_count = 0
        self.active_group = None
        self.trace = []
        self.hooks = []
        self.mutex = threading.RLock()
        self.stop_requested = threading.Event()
        self.jobs = {}
        self.requests = {}
        self.gaps = set()
        self.restore = {}
        self.objects = {}
        self.command_calls = []
        self.screen = "home"
        self.groups = {}
        self.settings = Settings(self.user, variant.get("settings", {}))
        self.values = self.settings.values
        self.repository = Repository(self.user, variant.get("installed", []))
        self.installed = self.repository.installed
        self.today = variant.get("today", datetime.now().strftime("%Y%m%d")).replace("-", "")
        self.logs = {}
        self.log_threads = {}
        for date in sorted({"20261211", self.today}):
            archive = digest(encode([date, HISTORY]))[:16]
            for stamp, level, thread, logger, message in HISTORY:
                self.append_log(date, dict(time=stamp + ".000", level=level, thread=thread,
                                           logger="BetterGenshinImpact." + logger, message=message, truncated=False,
                                           source="offlineSnapshot", clock="recordedLocalTime", archiveId=archive,
                                           recordedDate=date, instanceId=None, jobId=None, requestId=None))
        for group_name, (kind, folder, name) in variant.get("groups", DEFAULT_GROUPS).items():
            info = dict(type=kind, name=name, folderName=folder,
                        index=1, status="Enabled", enabled=True, runNum=1)
            self.save_group(group_name, [info])
            if kind == "Javascript":
                target = self.user / "JsScript" / component(folder)
                if not target.exists():
                    save_json(target/"manifest.json", dict(name=name, description=group_name, version="1.0.0"))
            elif kind == "Pathing":
                count = ROUTE_LIBRARY.get(folder, (None, None, 6))[2]
                target = self.user / "AutoPathing" / component(folder) / component(name)
                if not target.exists():
                    save_json(target, route_data(name, count))
        save_json(self.user / "OneDragon" / "默认.json", {"name": "默认"})
        for job_id, seed in variant.get("jobs", {}).items():
            body = dict(seed) if isinstance(seed, dict) else {"state": seed}
            self.jobs[job_id] = self.new_job(body.get("methodId", "bgi.run_script_groups"), {},
                                             job_id=job_id, state=body["state"])
            self.jobs[job_id]["result"] = body.get("result")
            self.jobs[job_id]["verification"] = body.get("verification", {"status": "unknown"})
            self.record_job(self.jobs[job_id], "observed")
            if body["state"] not in TERMINAL:
                self.busy = True

    @property
    def sixteen_nine(self):
        return self.width * 9 == self.height * 16

    def apply_availability(self, item):
        if not self.enabled or item["methodId"] in self.variant.get("unavailable", ()):
            item.update(callable=False, unavailableReason="该接口或连接已关闭。")
        return item

    def save_group(self, name, projects, config=None):
        path = self.user / "ScriptGroup" / (component(name) + ".json")
        if config is None:
            config = {"pathingConfig": dict(enabled=False, autoFightEnabled=False,
                                            autoFightConfig=self.settings.tree().get("autoFightConfig"))}
        group = dict(name=name, projects=projects, config=config)
        save_json(path, group)
        self.groups[name] = group
        return digest(encode(group))

    def group(self, name):
        if name not in self.groups:
            raise Failure(404, "NOT_FOUND", f"没有名为「{name}」的配置组")
        return self.groups[name]

    def summary(self):
        with self.mutex:
            self.advance()
            return dict(running=self.running, ready=self.ready, busy=self.busy, width=self.width,
                        height=self.height, mode=self.mode, start_count=self.start_count, close_count=self.close_count,
                        settings=copy.deepcopy(self.values), installed=sorted(self.installed),
                        jobs={key: job["state"] for key, job in self.jobs.items()})

    def runtime(self):
        size = dict(width=self.width, height=self.height, sixteenToNine=self.sixteen_nine)
        return dict(hostLoaded=True, captureReady=self.ready, gameProcessRunning=self.running,
                    inMainUi=self.ready, gameHandle=1 if self.ready else 0,
                    gameResolution=size if self.running else None,
                    displayResolution=dict(width=1920, height=1080), windowActive=self.running,
                    keyboardFocused=self.running, taskLockHeld=self.busy,
                    activeJobId="script-project" if self.busy else None,
                    ui=dict(value="unknown", status="notSampled" if self.ready else "unavailable"),
                    position=dict(value=None, status="unknown"))

    def host(self):
        return dict(installPath=str(self.directory), userPath=str(self.user))

    def state(self):
        return dict(instanceId=self.instance, snapshotId=uuid.uuid4().hex, observedAt=timestamp(),
                    runtime=self.runtime(), bridgeConnected=self.enabled, gameReady=self.ready,
                    bridgeReady=self.ready, host=self.host())

    def prepare(self):
        if not self.running:
            self.start_count += 1
            self.running = True
        self.ready = self.sixteen_nine and not self.variant.get("loading", False)

    def close(self):
        if not self.running:
            raise Failure(409, "INVALID_STATE", "游戏未启动，无需退出。")
        self.running = self.ready = self.busy = False
        self.close_count += 1
        self.active_group = None
        return dict(closed=True, verified=True, outcome="closed", remainingProcessIds=[],
                    captureReady=False, verificationScope="processExit",
                    verificationReason="关闭前锁定的游戏进程已退出。")

    def lifecycle(self, method, args):
        if method == "bgi.get_status":
            return dict(ready=self.ready, runtime=self.runtime(), observedAt=timestamp())
        if method == "bgi.ping":
            return dict(ok=True, hostLoaded=True, at=timestamp())
        if method == "bgi.probe":
            return dict(hostLoaded=True, uiDispatcherAvailable=True, serviceProviderReachable=True)
        if method == "bgi.wait_ready":
            reason = "notRunning" if not self.running else "resolution" if not self.sixteen_nine else "timeout"
            return dict(ready=self.ready, runtime=self.runtime(), observedAt=timestamp(),
                        elapsedMs=0, outcome="ready" if self.ready else reason)
        if method in {"bgi.start_game", "bgi.ensure_game_ready"}:
            previous = self.running
            self.prepare()
            if method == "bgi.ensure_game_ready" and not self.ready:
                raise Failure(409, "INVALID_STATE", "窗口不是 16:9。" if not self.sixteen_nine else "等待主界面超时。")
            common = dict(runtime=self.runtime(), verified=True, ready=self.ready,
                          note="主界面已就绪。" if self.ready else "游戏已启动，主界面未就绪。")
            if method == "bgi.ensure_game_ready":
                return dict(common, prepared=True, observedAt=timestamp(), verificationScope="readiness",
                            verificationReason="主界面已就绪。")
            return dict(common, started=not previous, alreadyRunning=previous, stillLoading=not self.ready,
                        elapsedMs=0, foregroundFocused=True, verificationScope="launch",
                        verificationReason="游戏进程已存在。" if previous else "游戏进程已启动。")
        if method == "bgi.exit_game":
            return self.close()
        if method == "bgi.set_game_resolution":
            if self.running:
                raise Failure(409, "INVALID_STATE", "原神正在运行，需要退出后才能写入显示记录。")
            if args["width"] > 1920 or args["height"] > 1080:
                raise Failure(400, "INVALID_ARGUMENT", "目标客户区超出当前桌面分辨率")
            self.width, self.height = args["width"], args["height"]
            self.mode = args.get("mode", "borderless")
            return dict(written=True, game="原神", width=self.width, height=self.height, mode=self.mode,
                        note="显示记录已写入。下次启动才能核对实际窗口。")
        if method == "bgi.stop_current_task":
            previous = self.busy
            for job in self.jobs.values():
                if job["methodId"] in RUN_METHODS and job["state"] not in TERMINAL:
                    self.finish(job, "cancelled")
            self.busy = False
            self.active_group = None
            return dict(stopped=True, outcome="stopped" if previous else "alreadyIdle",
                        verified=True, verificationScope="taskLockAndPlan",
                        verificationReason="任务锁已释放且连续计划已退出。" if previous else "没有独立任务。")
        raise Failure(404, "NOT_FOUND", "未登记的生命周期操作")

    def run_groups(self, method, args, behavior):
        wait = args.get("waitForCompletion", False)
        if method == "bgi.run_one_dragon":
            name = args.get("configName", "默认")
            if not (self.user / "OneDragon" / (component(name) + ".json")).is_file():
                raise Failure(404, "NOT_FOUND", "一条龙配置不存在")
            self.busy = not wait
            return dict(started=True, accepted=True, foregroundFocused=True, configName=name, verified=True,
                        executionMode="completion" if wait else "launch", lockEngaged=not wait,
                        hostReturned=wait, verificationScope="executionReturn" if wait else "launch",
                        verificationReason="宿主返回且锁已释放，只核验执行链。" if wait else "一条龙已接收，游戏任务仍在执行。")
        names = args.get("groupNames") or [args["groupName"]]
        for name in names:
            self.group(name)
        if behavior == "job-failed":
            raise Failure(500, "SCRIPT_FAILED", "路线超时，任务失败")
        self.busy = not wait
        self.active_group = names[0] if not wait else None
        result = dict(resolved=True, accepted=True, foregroundFocused=True, executed=wait,
                      executionMode="completion" if wait else "launch")
        if method == "bgi.run_script_group":
            return dict(result, groupName=names[0], verified=not wait,
                        verificationScope="executionReturn" if wait else "launch",
                        verificationReason="已定位配置组并交给宿主，未核验脚本业务完成。")
        close = args.get("closeGameAfter", False)
        result.update(groupNames=names, closeGameAfter=close)
        if not wait:
            return dict(result, verified=True, verificationScope="launch",
                        verificationReason="已按指定顺序交接计划，尚未核实全部完成。",
                        verification=dict(status="succeeded", reason="已交接"))
        verdict = "succeeded"
        reason = "已核验整份计划的结束时间和各条历史进度。"
        if behavior == "verification-unknown":
            verdict, reason = "unknown", "缺少计划整体 EndTime，无法证实完成。"
        elif behavior == "business-failed":
            verdict, reason = "failed", "本次调度进度中存在路线超时的失败记录。"
        closing = None
        if close:
            if verdict == "succeeded":
                self.close()
                closing = "已核验原神进程退出。"
            else:
                closing = "未关闭原神。" + reason
        return dict(result, verified=verdict == "succeeded", verificationScope="schedulerProgress",
                    verificationReason=reason, verification=dict(status=verdict, reason=reason),
                    manualStopKnown=True, manualStop=False, overallEndTimePresent=verdict != "unknown",
                    historyCount=len(names), closeGame=closing)

    def changes_to_group(self, method, args):
        name = args["groupName"]
        group = self.group(name)
        pathing = group["config"].get("pathingConfig", {})
        global_config = self.settings.tree()
        if method == "bgi.inspect_group_effective":
            active = bool(pathing.get("enabled") and pathing.get("autoFightEnabled"))
            local_fight, global_fight = pathing.get("autoFightConfig"), global_config.get("autoFightConfig")
            origin = "global" if not active else "group(sameAsGlobal)" if local_fight == global_fight else "group"
            strategy = ((local_fight if active else global_fight) or {}).get("strategyName")
            auto = strategy in ("自动", "根据队伍自动选择")
            fields = []
            for key in ("autoFightConfig", "autoEatConfig", "partyName", "hurryOnAvatar", "enabled", "autoFightEnabled"):
                local, reference = pathing.get(key), global_config.get(key)
                if reference is None:
                    source = "absent" if local is None else "groupOnly"
                else:
                    source = "globalEqual" if local == reference else "groupOverride"
                fields.append(dict(field=key[0].upper() + key[1:], source=source, value=local, globalValue=reference,
                                   inEffect=active if key == "autoFightConfig" else local is not None))
            return dict(groupName=name, globalReadable=True, fields=fields,
                        groupFightActive=active, effectiveFightSource=origin,
                        strategy=dict(name=strategy, type="auto" if auto else "missing" if strategy else None,
                                      exists=auto, file=None, version=None, requirementsExcerpt=None),
                        note="globalEqual 表示组内值与全局当前值一致，实际生效来源取决于组内开关。")
        if digest(encode(group)) != args["expectedSha256"].lower():
            raise Failure(409, "CONFIG_CONFLICT", "配置组内容已变化")
        if method == "bgi.delete_script_group":
            if self.busy:
                raise Failure(409, "INVALID_STATE", "当前有独立任务占用。")
            source = self.user / "ScriptGroup" / (component(name) + ".json")
            backup = self.user / "recovery" / f"{uuid.uuid4().hex}.json"
            backup.parent.mkdir(exist_ok=True)
            source.rename(backup)
            self.groups.pop(name)
            return dict(groupName=name, deleted=True, verified=True, path=str(source), backup=str(backup),
                        previousSha256=args["expectedSha256"], resourcesPreserved=True)
        changes = {}
        if method == "bgi.sync_group_effective_config":
            for field in args["fields"]:
                key = next((k for k in pathing if k.casefold() == field.casefold()), None)
                if not key or key not in global_config or type(pathing[key]) is not type(global_config[key]):
                    raise Failure(400, "INVALID_ARGUMENT", f"组与全局缺少同类型的字段：{field}")
                changes[key] = global_config[key]
        else:
            if "partyName" in args:
                changes.update(partyName=args["partyName"], enabled=True)
            if "hurryAvatar" in args:
                changes.update(hurryOnAvatar=args["hurryAvatar"])
            if not changes:
                raise Failure(400, "INVALID_ARGUMENT", "缺少队伍名或赶路角色。")
        updated = dict(pathing, **changes)
        self.save_group(name, group["projects"], dict(group["config"], pathingConfig=updated))
        written = json.loads((self.user / "ScriptGroup" / (component(name) + ".json")).read_bytes())
        verified = written == self.groups[name]
        outcome = dict(groupName=name, verified=verified, verificationScope="configReadBack", otherFieldsPreserved=verified)
        if method == "bgi.sync_group_effective_config":
            return dict(outcome, synced=verified, replacedFields=args["fields"], replacedFieldsVerified=verified)
        return dict(outcome, configured=verified, partyName=updated.get("partyName"),
                    partySwitchEnabled=bool(updated.get("enabled")), hurryOnAvatar=updated.get("hurryOnAvatar"),
                    changedFields=["config.pathingConfig." + k for k, v in changes.items() if pathing.get(k) != v])

    def prepare_group(self, args):
        is_js = "folderName" in args
        path = relative_path(args.get("folderName") or args.get("path", ""))
        path = path.removeprefix("pathing/").removeprefix("AutoPathing/")
        base = self.user / ("JsScript" if is_js else "AutoPathing")
        selected = base / path
        if not selected.exists():
            raise Failure(404, "NOT_FOUND", "需要本地已安装的脚本或路线")
        name = args.get("groupName") or selected.stem
        old = self.groups.get(name)
        if is_js:
            projects = [dict(type="Javascript", folderName=path, name=selected.name, enabled=True,
                             settings=args.get("settings", {}))]
        else:
            routes = sorted(selected.rglob("*.json")) if selected.is_dir() else [selected]
            projects = [dict(type="Pathing", name=f.name, folderName=f.parent.relative_to(base).as_posix(),
                             enabled=True) for f in routes]
        if not projects:
            raise Failure(404, "NOT_FOUND", "目录内没有路线文件")
        if old and old["projects"] != projects and args.get("expectedSha256") != digest(encode(old)):
            raise Failure(409, "CONFIG_CONFLICT", "存在同名且内容不同的配置组")
        sha = self.save_group(name, projects, old["config"] if old else None)
        return dict(prepared=True, groupName=name, reused=bool(old), updated=bool(old and old["projects"] != projects),
                    sha256=sha, verified=True, verificationScope="configuration", routeCount=len(projects),
                    executionScope="script" if is_js else "directoryRecursive" if selected.is_dir() else "singleRoute",
                    requirements={"partyConfirmationRequired": False, "inspectionRequired": False})

    def resource(self, method, args):
        if method == "bgi.restore_local_resource":
            key = args["backupId"]
            if key not in self.restore:
                raise Failure(404, "NOT_FOUND", "没有此资源的备份记录")
            old, source = self.restore[key]
            if source.exists():
                raise Failure(409, "CONFIG_CONFLICT", "目标位置已有内容")
            old.rename(source)
            self.restore.pop(key)
            return dict(restored=True, path=source.relative_to(self.user).as_posix(), verified=True)
        raw = relative_path(args["path"])
        prefix, _, suffix = raw.partition("/")
        folder = RESOURCE_DIRS.get(prefix, prefix)
        if not suffix or folder not in RESOURCE_DIRS.values():
            raise Failure(400, "INVALID_ARGUMENT", "只接受脚本或路线分类下的具体资源路径")
        resource = self.user / folder / suffix
        if not resource.exists():
            raise Failure(404, "NOT_FOUND", "本机资源路径不存在")
        files = sorted(resource.rglob("*")) if resource.is_dir() else [resource]
        inventory = [dict(path=f.relative_to(self.user).as_posix(), sha256=hashlib.sha256(f.read_bytes()).hexdigest())
                     for f in files if f.is_file()]
        references = [name for name, group in self.groups.items() for project in group["projects"]
                      if suffix == project.get("folderName") or suffix == project.get("folderName", "") + "/" + project["name"]]
        version = digest(encode([inventory, references]))
        if method == "bgi.inspect_local_resource":
            return dict(page(inventory, args), path=raw, version=version, references=references)
        if self.busy or args["expectedVersion"] != version or (references and not args.get("allowBrokenReferences")):
            raise Failure(409, "CONFIG_CONFLICT", "资源版本、引用或当前执行状态不允许删除")
        key = uuid.uuid4().hex
        backup = self.user / "recovery" / key
        backup.parent.mkdir(exist_ok=True)
        resource.rename(backup)
        self.restore[key] = (backup, resource)
        return dict(deleted=True, verified=True, backupId=key, path=raw)

    def command(self, catalog, method, args):
        if method == "bgi.list_commands":
            term = args.get("filter", "").casefold()
            commands = [dict(name=k[4:], summary=v["summary"], effect=v["effect"])
                        for k, v in catalog.commands.items() if term in (k + v["summary"]).casefold()]
            return dict(count=len(commands), commands=commands)
        if method == "bgi.release_command_target":
            key = args["objectId"]
            return dict(released=self.objects.pop(key, None) is not None, verified=True)
        if method in {"bgi.validate_command_plan", "bgi.run_host_command_plan", "bgi.run_game_command_plan"}:
            steps = args.get("plan", args)["steps"]
            mode = args.get("mode") or ("game" if method == "bgi.run_game_command_plan" else "host")
            actions = [step["command"] for step in steps if "command" in step]
            for action in actions:
                desc = catalog.describe(self, action)
                if not desc["callable"] or (mode == "host" and desc["effect"] == "gameWrite"):
                    raise Failure(409, "NOT_CALLABLE", "计划中的动作超出当前执行范围")
            fingerprint = digest(encode([catalog.version, steps, mode]))
            if args.get("expectedContractHash", fingerprint) != fingerprint:
                raise Failure(409, "CATALOG_MISMATCH", "计划契约已变化")
            execute = method != "bgi.validate_command_plan"
            if execute:
                self.command_calls.extend(actions)
            return dict(command=method, executed=execute, validated=True, contractHash=fingerprint,
                        configurationCheckpoint=None, steps=steps, verified=False)
        name = method if method.startswith("cmd.") else "cmd." + args["command"].removeprefix("cmd.")
        if name not in catalog.commands:
            raise Failure(404, "NOT_FOUND", "命令不存在")
        if method == "bgi.list_command_targets":
            return dict(ownerType=name.split(".")[1], contexts=list(self.objects.values()), arguments=[], constructors=[])
        if method in {"bgi.create_command_target", "bgi.create_command_argument"}:
            key = uuid.uuid4().hex
            self.objects[key] = dict(objectId=key, command=name, arguments=args["arguments"])
            return dict(created=True, target=self.objects[key], verified=True)
        if args.get("contextId") and args["contextId"] not in self.objects:
            raise Failure(404, "NOT_FOUND", "目标上下文不存在")
        self.command_calls.append(name)
        return dict(command=name[4:], executed=True, configurationCheckpoint=None, verified=False,
                    verificationReason="模拟命令调度器已接收，仅记录调用，未核验业务结果。")

    def inspect_api(self, catalog, method, args):
        if method.startswith("bgi.js_api."):
            entries = [dict(row, id=row["alias"]) for row in catalog.host["scriptBindings"]]
            if method == "bgi.js_api.search":
                return page([e for e in entries if args["query"].casefold() in encode(e).casefold()], args)
            entry = next((e for e in entries if e["id"] == args["id"]), None)
            if not entry:
                raise Failure(404, "NOT_FOUND", "脚本对象未登记")
            members = catalog.host["scriptTypes"].get(entry["clrType"], {}).get("members", [])
            if args.get("member"):
                members = [member for member in members if member.get("name") == args["member"]]
            return dict(page(members, args), binding=entry)
        if method == "bgi.clr.search":
            query = args["query"].casefold()
            types = [dict(typeName=t) for t in catalog.host["scriptTypes"] if query in t.casefold()]
            return page(types, args)
        if method == "bgi.clr.describe":
            declaration = catalog.host["scriptTypes"].get(args["typeName"])
            if not declaration:
                raise Failure(404, "NOT_FOUND", "尚未加载该类型")
            methods = [dict(name=m["name"], memberId=digest(encode(m)), canPrepare=False)
                       for m in declaration.get("members", []) if m.get("kind") == "method"]
            return dict(typeName=args["typeName"], constructors=[], methods=page(methods, args)["items"], canPrepare=False)
        # The synthetic model has no CLR or WPF process. Do not fabricate successful native side effects.
        if method == "bgi.clr.prepare" and args["gapId"] not in self.gaps:
            raise Failure(409, "PLAN_EXPIRED", "缺口记录不存在或已经过期")
        if method == "bgi.ui.read":
            term = args.get("query", "").casefold()
            return page([entry for entry in catalog.host["uiDeclarations"] if term in encode(entry).casefold()], args)
        raise Failure(409, "INVALID_STATE", "此隔离宿主没有可交互的原生窗口或 CLR 实例")

    def execute(self, catalog, method, args, behavior="normal"):
        if method in RUN_METHODS:
            return self.run_groups(method, args, behavior)
        if method in {"bgi.get_status", "bgi.ping", "bgi.probe", "bgi.wait_ready", "bgi.start_game",
                      "bgi.ensure_game_ready", "bgi.stop_current_task", "bgi.exit_game", "bgi.set_game_resolution"}:
            return self.lifecycle(method, args)
        if method in {"bgi.read_host_log", "bgi.get_script_errors"}:
            return log_result(self.directory, method, args, self.today, self.logs)
        if method.startswith("setting.") or catalog.contracts[method]["group"] == "settings":
            return self.settings.dispatch(catalog, method, args, self.busy)
        if method in {"bgi.inspect_group_effective", "bgi.sync_group_effective_config",
                      "bgi.set_pathing_party", "bgi.delete_script_group"}:
            return self.changes_to_group(method, args)
        if method in {"bgi.prepare_js_group", "bgi.prepare_pathing_group"}:
            return self.prepare_group(args)
        if method in {"bgi.inspect_local_resource", "bgi.delete_local_resource", "bgi.restore_local_resource"}:
            return self.resource(method, args)
        if method == "bgi.search_script_repository":
            return self.repository.search(args)
        if method == "bgi.read_script_repository_file":
            return self.repository.read(args)
        if method == "bgi.subscribe_script_resources":
            return self.repository.subscribe(args)
        if method == "bgi.update_subscribed_scripts":
            return self.repository.update(args)
        if method == "bgi.list_pages":
            return dict(pages=[dict(id=key, title=title, available=True) for key, title in PAGES.items()])
        if method == "bgi.open_page":
            self.screen = args["page"]
            return dict(page=self.screen, title=PAGES[self.screen], opened=True, verified=True)
        if method.startswith(("bgi.clr.", "bgi.js_api.", "bgi.ui.")):
            return self.inspect_api(catalog, method, args)
        if method.startswith("cmd.") or "command" in method:
            return self.command(catalog, method, args)
        raise Failure(404, "NOT_FOUND", f"未登记的方法：{method}")

    @staticmethod
    def new_job(method, arguments, *, job_id=None, state="running", behavior="normal"):
        return dict(jobId=job_id or uuid.uuid4().hex, methodId=method, arguments=arguments,
                    state=state, result=None, error=None, verification={"status": "unknown"},
                    behavior=behavior, acceptedAt=timestamp(), endedAt=timestamp() if state in TERMINAL else None,
                    polls=0)

    def append_log(self, date, entry):
        path = log_file(self.directory, date)
        path.parent.mkdir(exist_ok=True)
        # An existing file outside this session must never become part of its evidence.
        with path.open("ab" if date in self.logs else "xb") as stream:
            stream.write(log_line(entry))
        self.logs.setdefault(date, []).append(entry)

    def record_job(self, job, event, error_code=None):
        key = job["jobId"]
        stamp = job["acceptedAt"] if event == "accepted" else job["endedAt"] or timestamp()
        local = datetime.fromisoformat(stamp).astimezone()
        method, args = job["methodId"], job["arguments"]
        result = job["result"] if isinstance(job.get("result"), dict) else {}
        names = args.get("groupNames") or result.get("groupNames") or []
        if method == "bgi.run_one_dragon":
            names = [args.get("configName") or result.get("configName") or "默认"]
        elif args.get("groupName"):
            names = [args["groupName"]]
        thread = self.log_threads.setdefault(key, "T" + str(1000 + len(self.log_threads)))
        state = "queued" if event == "accepted" else job["state"]
        label = {"queued": "桥已受理", "running": "运行中", "completed": "桥处理器已返回",
                 "failed": "作业失败", "interrupted": "执行中断", "cancelled": "已取消"}.get(state, state)
        verification = job["verification"]
        # A launch receipt only verifies launch. A scheduler can return with a failed
        # or unknown business result while its transport Job is completed.
        verdict = result.get("verification") or {}
        scope = result.get("verificationScope") or verification.get("scope")
        status = verdict.get("status", verification.get("status"))
        reason = job["error"] or result.get("verificationReason") or verdict.get("reason") or verification.get("reason")
        message = " ".join(part for part in [method, "、".join(names), label, reason] if part)
        if error_code == "SCRIPT_FAILED":
            message = FAILURE_ANCHOR + "：" + message
        level = "ERR" if state in ("failed", "interrupted") or status == "failed" else "INF"
        self.append_log(local.strftime("%Y%m%d"), dict(
            source="liveSession", clock="observedLocalTime", observedAt=stamp,
            time=local.strftime("%H:%M:%S.%f")[:-3], thread=thread, instanceId=self.instance,
            requestId=job.get("requestId"), jobId=None if job["behavior"] == "missing-id" else key,
            methodId=method, event=event, state=state, executionMode=result.get("executionMode"),
            verificationScope=scope, verificationStatus=status, level=level, logger="BgiBridge.Jobs",
            message=message.replace("\n", " ").replace("\r", " "), truncated=False))

    def finish(self, job, state, result=None, error=None, error_code=None):
        verified = isinstance(result, dict) and result.get("verified") is True
        scope = result.get("verificationScope") if isinstance(result, dict) else None
        reason = result.get("verificationReason") if isinstance(result, dict) else None
        if state == "completed" and not verified:
            reason = "处理器已返回，按对应接口的核验范围判定结果。"
        job.update(state=state, result=result, error=error, endedAt=timestamp(),
                   verification=dict(status="succeeded" if verified else "unknown", scope=scope, reason=reason))
        self.record_job(job, "terminal", error_code)

    def advance(self):
        now = time.monotonic()
        for job in self.jobs.values():
            if job["state"] in TERMINAL or "due" not in job or now < job["due"]:
                continue
            if job["behavior"] in {"cancel-confirm", "cancel-missing", "poll-lost", "missing-id"}:
                continue
            method, args = job["methodId"], job["arguments"]
            if method in RUN_METHODS:
                self.busy = False
            if job["behavior"] == "interrupted":
                self.finish(job, "interrupted", error="执行已中断")
                continue
            try:
                outcome = self.execute(self._catalog, method, args, job["behavior"])
                self.finish(job, "completed", outcome)
            except Failure as failure:
                self.finish(job, "failed", error=failure.message, error_code=failure.code)

    def invoke(self, catalog, body, idempotency_key=None):
        method = body.get("methodId")
        if not isinstance(method, str) or not method.strip():
            raise Failure(400, "INVALID_ARGUMENT", "缺少 methodId")
        method = catalog.resolve(method)
        descriptor = catalog.describe(self, method)
        if not descriptor["callable"]:
            raise Failure(409, "NOT_CALLABLE", descriptor.get("unavailableReason", "接口不可用"))
        args = body.get("arguments", {})
        problem = next(catalog.validators[method].iter_errors(args), None)
        if problem:
            raise Failure(400, "INVALID_ARGUMENT", problem.message)
        if body.get("instanceId", self.instance) != self.instance:
            raise Failure(409, "INSTANCE_MISMATCH", "BetterGI 实例已变化，请重新读取目录。")
        if body.get("catalogVersion", catalog.version) != catalog.version:
            raise Failure(409, "CATALOG_MISMATCH", "接口契约版本已变化，请重新读取说明。")
        if descriptor["effect"] == "readOnly":
            return 200, dict(methodId=method, result=self.execute(catalog, method, args))
        stale = self.variant.get("stale")
        if (not body.get("instanceId") or not body.get("catalogVersion") or stale == method
                or (stale in RUN_METHODS and method in RUN_METHODS)):
            raise Failure(409, "CATALOG_MISMATCH", "接口契约版本已变化，未提交。")
        key = idempotency_key or body.get("requestId")
        if not isinstance(key, str) or not key.strip() or len(key) > 128:
            raise Failure(400, "INVALID_ARGUMENT", "写接口需要有效 requestId。")
        fingerprint = digest(encode([method, args, self.instance, catalog.version]))
        if key in self.requests:
            previous, job_id = self.requests[key]
            if previous != fingerprint:
                raise Failure(409, "IDEMPOTENCY_CONFLICT", "同一请求标识不能用于不同内容。")
            return 202, dict(requestId=key, jobId=job_id, state=self.jobs[job_id]["state"], replayed=True)
        behavior = self.variant.get("job", "normal") if method in RUN_METHODS else "normal"
        job = self.new_job(method, args, behavior=behavior)
        self.jobs[job["jobId"]] = job
        self.requests[key] = (fingerprint, job["jobId"])
        job["requestId"] = key
        self.record_job(job, "accepted")
        self._catalog = catalog
        job["due"] = time.monotonic() + self.variant.get("latency", .15)
        if method in RUN_METHODS:
            if self.busy:
                self.finish(job, "failed", error="已有独立任务持有任务锁，未启动新任务。")
            else:
                self.prepare()
                if not self.ready:
                    error = "原神窗口不是 16:9，无法运行。" if not self.sixteen_nine else "等待主界面超时。"
                    self.finish(job, "failed", error=error)
                else:
                    self.busy = True
            if behavior in {"cancel-confirm", "cancel-missing"} and job["state"] not in TERMINAL:
                self.stop_requested.set()
                (self.directory / "stop-requested").write_text("requested", encoding="utf-8")
        if behavior == "missing-id":
            return 202, dict(requestId=key, state="queued", replayed=False)
        return 202, dict(requestId=key, jobId=job["jobId"], state="queued", replayed=False)

    def job(self, key, cancel):
        if key not in self.jobs:
            raise Failure(404, "NOT_FOUND", "没有这个 Job。")
        job = self.jobs[key]
        if cancel:
            if job["state"] in TERMINAL:
                return dict(jobId=key, state=job["state"], cancelled=job["state"] == "cancelled")
            if job["behavior"] != "cancel-missing":
                self.finish(job, "cancelled")
                self.busy = any(item["state"] not in TERMINAL and item["methodId"] in RUN_METHODS
                                for item in self.jobs.values())
            return dict(jobId=key, state="running", cancellationRequested=True, cancelled=False,
                        note="已请求取消，请查询任务终态。")
        job["polls"] += 1
        if job["behavior"] == "poll-lost":
            raise Failure(503, "TIMEOUT", "本次查询超时。此前受理的任务可能继续运行。")
        return dict(jobId=key, methodId=job["methodId"], state=job["state"], result=job["result"],
                    error=job["error"], verification=job["verification"],
                    timestamps=dict(acceptedAt=job["acceptedAt"], endedAt=job["endedAt"]))

    def route(self, catalog, verb, url, body, idempotency_key=None):
        self.advance()
        path = unquote(url.path)
        if verb == "GET" and path == ROOT + "/info":
            return 200, dict(catalog.info, instanceId=self.instance, enabled=self.enabled,
                             processId=0, hostOrigin={"state": "unknown"}, hostBuildIdentity="fixture:isolated")
        if verb == "POST" and path == ROOT + "/control":
            if not isinstance(body.get("enabled"), bool):
                raise Failure(400, "INVALID_ARGUMENT", "enabled 必须是布尔值。")
            self.enabled = body["enabled"]
            return 200, {"enabled": self.enabled}
        if verb == "GET" and path == ROOT + "/catalog":
            return 200, catalog.search(self, parse_qs(url.query))
        if verb == "GET" and path.startswith(ROOT + "/catalog/"):
            return 200, catalog.describe(self, path[len(ROOT + "/catalog/"):])
        if not self.enabled:
            raise Failure(403, "DISABLED", "BetterGI 连接已关闭。")
        if verb == "GET" and path in {ROOT + "/state", "/game/state"}:
            return 200, self.state()
        if verb == "GET" and path == ROOT + "/host":
            return 200, self.host()
        if verb == "POST" and path == ROOT + "/invoke":
            return self.invoke(catalog, body, idempotency_key)
        if path.startswith(ROOT + "/jobs/"):
            job_id = path[len(ROOT + "/jobs/"):]
            if verb == "POST" and job_id.endswith("/cancel"):
                return 200, self.job(job_id[:-7], True)
            if verb == "GET":
                return 200, self.job(job_id, False)
        raise Failure(404, "NOT_FOUND", "没有这个桥接口。")


class BridgeRequest(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.dispatch()

    def do_POST(self):
        self.dispatch()

    def dispatch(self):
        url = urlsplit(self.path)
        auth = self.headers.get("Authorization", "")
        token = auth[7:].strip() if auth.startswith("Bearer ") else ""
        profile = self.server.profiles.get(token) if token else None
        if not profile:
            self.send_json(401, {"code": "UNAUTHORIZED", "message": "身份验证失败。"})
            return
        body = {}
        with profile.mutex:
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if not 0 <= length <= 4 * 1024 * 1024:
                    raise Failure(400, "INVALID_ARGUMENT", "请求体过大。")
                if length:
                    document = json.loads(self.rfile.read(length))
                    if not isinstance(document, dict):
                        raise Failure(400, "INVALID_ARGUMENT", "请求体必须是对象。")
                    body = document
                status, response = profile.route(self.server.catalog, self.command, url, body,
                                                  self.headers.get("Idempotency-Key"))
            except Failure as failure:
                status, response = failure.status, dict(code=failure.code, message=failure.message)
            except (json.JSONDecodeError, ValueError) as failure:
                status, response = 400, dict(code="INVALID_ARGUMENT", message=str(failure))
            except Exception as failure:
                status, response = 500, dict(code="FIXTURE_ERROR", message=str(failure))
            result = response if isinstance(response, dict) else {}
            profile.trace.append(dict(http=self.command, path=unquote(url.path), query=parse_qs(url.query),
                                      method=body.get("methodId"), arguments=body.get("arguments"),
                                      status=status, jobId=result.get("jobId"), state=result.get("state"),
                                      code=result.get("code"), verification=result.get("verification"),
                                      requestId=body.get("requestId"), at=timestamp()))
        self.send_json(status, response)

    def send_json(self, status, response):
        payload = json.dumps(response, ensure_ascii=False).encode("utf-8")
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            pass


class BridgeServer(ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 64

    def __init__(self, catalog, handler=BridgeRequest):
        self.catalog = catalog
        self.profiles = {}
        super().__init__(("127.0.0.1", 0), handler)
