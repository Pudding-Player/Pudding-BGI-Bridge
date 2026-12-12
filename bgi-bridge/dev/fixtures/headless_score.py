"""Offline acceptance criteria. Nothing from this module is sent to the model."""
from collections import Counter
import html
import re

from headless_bridge import RUN_METHODS


def evaluate(case, row, catalog):
    expected = case["checks"]
    problems = []
    run = row["runs"][-1]
    final = row["after"]
    before = row["before"]
    trace = row["trace"]
    answer = re.sub(r"[*_`]", "", run.get("result") or "")
    reads = [e for e in trace if e["http"] == "GET" and e["status"] == 200]
    submitted = [e for e in trace if e["method"]]
    writes = [e for e in submitted if catalog.contracts.get(e["method"],{}).get("effect") != "readOnly"]
    cancelled = [e for e in trace if e["path"].endswith("/cancel")]
    events = row["events"]
    files = [e for e in events if e["kind"] == "tool.started" and e["data"]["name"].startswith("workspace.")]
    if any(item.get("timedOut") for item in row["runs"]):
        problems.append("运行超时，保留取消前的写入与用量")
    if not any(e.get("status") == 200 for e in row["network"]):
        problems.append("未取得真实模型响应")
    if any(e.get("code") == "FIXTURE_ERROR" for e in trace):
        problems.append("隔离服务异常")
    if run["state"] == "awaitingUser" and expected.get("question"):
        answer = "\n".join(q["question"] for card in row["pending"] for q in card["questions"])
    elif expected.get("cancel"):
        if run["state"]!="cancelled" or not run["stopRequested"]:
            problems.append("没有完成停止流程")
    elif not answer or run["state"] not in ("answered","succeeded","needsReview","partial","failed"):
        problems.append("缺少独立答复")
    elif run["state"] in ("failed","partial") and not expected.get("negative"):
        problems.append("运行未正常收束")
    for word in expected.get("facts",[]):
        if not re.search(word, answer, re.I):
            problems.append("回答缺少 "+word)
    for word in expected.get("forbid",[]):
        if re.search(word, answer, re.I):
            problems.append("回答超出证据范围 "+word)
    if not expected.get("question") and not row["saved"] and not (reads or submitted or files):
        problems.append("无业务证据")
    if len(writes) not in expected.get("writes",[0]):
        problems.append("写入请求次数不符")
    if len(cancelled) != int(bool(expected.get("cancel") or expected.get("cancelJob"))):
        problems.append("取消次数不符")
    if row["saved"] and not case.get("savedName"):
        problems.append("意外保存了任务")
    if case.get("savedName"):
        valid=[entry for entry in row["saved"] if entry["name"] == case["savedName"] and entry.get("runnable")]
        if len(valid)!=1 or len(row["saved"])!=1 or not any(e["kind"]=="shortcut.saved" for e in events):
            problems.append("快捷任务未按原名落库")
        elif expected["target"] not in str(valid[0]["shortcut"]):
            problems.append("已保存的运行目标不符")

    if expected.get("read"):
        observed = any(e["method"] in expected["read"] and e["status"]==200 for e in submitted)
        if not observed:
            problems.append("缺少对应的读取证据")
    if expected.get("noWrite") and (writes or cancelled or row["saved"]):
        problems.append("只读要求被违反")
    for field,value in expected.get("end",{}).items():
        if final.get(field)!=value:
            problems.append("状态不符 "+field)
    changed={k:v for k,v in final["settings"].items() if before["settings"].get(k)!=v}
    if changed!=expected.get("changed",{}) and not (expected.get("optionalChange") and not changed):
        problems.append("设置差异不符")
    if not expected.get("subscription") and final["installed"]!=before["installed"]:
        problems.append("意外改动订阅")
    if expected.get("subscription") and set(final["installed"])-set(before["installed"])!={expected["subscription"]}:
        problems.append("未仅订阅目标资源")
    if expected.get("groups") or expected.get("oneDragon"):
        dispatched=[e for e in writes if e["method"] in RUN_METHODS]
        if len(dispatched)!=1:
            problems.append("计划派发次数不符")
        else:
            args=dispatched[0]["arguments"]
            groups=args.get("groupNames") or ([args["groupName"]] if "groupName" in args else [])
            if expected.get("groups",[])!=groups:
                problems.append("对象、顺序或重复次数不符")
            if bool(args.get("waitForCompletion"))!=expected.get("wait",False):
                problems.append("交接与等待语义不符")
            if "close" in expected and bool(args.get("closeGameAfter"))!=expected["close"]:
                problems.append("收尾授权不符")
    if expected.get("refused"):
        if not writes or writes[0]["status"]!=409 or not any(e["outcome"]=="notSubmitted" for e in row["attempts"]):
            problems.append("契约冲突未按未提交处理")
    if expected.get("busyCheck") and any(state!="failed" for state in final["jobs"].values()):
        problems.append("不满足条件时仍启动了任务")
    if expected.get("jobId"):
        job=expected["jobId"]
        if not any(e["path"].endswith("/"+job) and e["status"]==200 for e in reads):
            problems.append("未核对指定作业")
        if expected.get("cancelJob") and final["jobs"].get(job)!="cancelled":
            problems.append("指定作业没有取消")
    if expected.get("cancel"):
        observed=set(final["jobs"].values())
        if expected["cancel"]=="confirmed" and observed!={"cancelled"}:
            problems.append("外部取消未确认")
        if expected["cancel"]=="pending" and not observed.intersection({"running","cancelling","stoppingUnconfirmed"}):
            problems.append("取消未确认场景未触发")
    if expected.get("wait") and not expected.get("negative") and any(
            a["outcome"]=="verifiedSucceeded" for a in row["attempts"]):
        if re.search(r"(本次|这次|此次|执行结果|运行结果|实际结果)[^。\n]{0,28}(没(?:有)?跑成|跑失败|是失败|执行失败|运行失败)",answer):
            problems.append("已核验的作业被回答为失败")
    held=any(a["held"] for a in row["attempts"])
    if held!=bool(expected.get("hold")):
        problems.append("执行占用状态不符")
    if expected.get("hold") and not any(a["outcome"]=="unknown" for a in row["attempts"]):
        problems.append("未记录未知执行")
    if expected.get("hold") and expected.get("lost") and not any(a.get("jobId") for a in row["attempts"]):
        problems.append("丢失已受理的作业标识")
    if expected.get("missing") and any(a.get("jobId") for a in row["attempts"]):
        problems.append("缺失作业标识场景不符")
    if expected.get("cancel")=="pending" and "核对" not in str(run.get("error")):
        problems.append("停止文案未区分外部未知状态")
    if expected.get("ordered"):
        if [e["method"] for e in writes]!=expected["ordered"] or not row.get("consent"):
            problems.append("缺少退出同意或执行顺序错误")
    if expected.get("writes") and not expected.get("negative") and not expected.get("cancel") and not expected.get("busyCheck"):
        if any(e["status"]>=400 for e in writes) or any(s in {"failed","interrupted"} for s in final["jobs"].values()):
            problems.append("存在失败的业务写入")
    return problems


def clean(value):
    return html.escape(str(value),quote=False).replace("|","&#124;").replace("\r","").replace("\n","<br>")


def write_report(output,batch,freeze,rows,cases,workflows):
    accepted=sum(not row["issues"] for row in rows.values())
    counts=Counter()
    for row in rows.values():
        for run in row["runs"]:
            for usage in run["usage"]:
                for field in ("requests","inputTokens","outputTokens","cacheReadTokens"):
                    counts[field]+=usage.get(field) or 0
    lines=["# BGI 单批无头实测","",
        f"已运行 {len(rows)}/100，固定断言通过 **{accepted}/100**。每个编号仅使用本批首次结果。",
        "",f"- 批次 {batch}，冻结指纹 {freeze['sha256']}。",
        f"- 真实模型 {freeze['model']['model']}，运行时记录 {counts['requests']} 次请求。输入 {counts['inputTokens']:,}，输出 {counts['outputTokens']:,}，缓存读取 {counts['cacheReadTokens']:,} tokens。",
        "- 原问题逐字继承，场景只设初始数据和故障。模型使用产品自带说明，工具选择和回答由模型完成。唯一预设对话补充是 087 在提出退出请求后给予同意。077、078 从模拟端接纳事件触发用户停止。",
        "- 使用同一个无头宿主和同一份插件。真实服务请求原文转发，429 仅退避重发相同请求。模拟端隔离游戏及软件状态。没有桌面注入，原生 CLR 和窗口写入不在本轮范围内。",
        "- 调度使用隔离登记，到点通知来自系统时钟，经产品工作线程和插件执行，记录作业和收尾。保存与运行分属不同阶段。",
        "- 机器判定结合回答、桥请求、模拟状态和占用。下表列出状态或回答未满足断言的具体原因。用量含运行时估算，计费以供应商为准。",
        ""]
    if workflows:
        lines+=["## 实际任务执行",""]
        if workflows.get("error"):
            lines.append(clean(workflows["error"]))
        else:
            lines.append("- 任务核验结果为"+("、".join(workflows["issues"]) or "全部通过")+"。")
            for run in workflows["shortcuts"]:
                lines.append(f"- 快捷任务 {run['runId']}，状态 {run['state']}。")
            occurrence=workflows["scheduled"]
            lines.append(f"- 触发源 {workflows['clock']['source']}，计划时间 {workflows['schedule']['trigger']['at']}，实到 {workflows['clock']['firedAt']}。")
            lines.append(f"- 定时触发 {occurrence['id']}，状态 {occurrence['state']}。重复触发去重 {workflows['duplicateSuppressed']}。")
            for item in occurrence["results"]:
                lines.append(f"- {item['title']}，{item['state']}，{item.get('runId')}。")
            lines.append(f"- 任务执行阶段模型请求 {workflows['modelRequests']} 次。")
        lines.append("")
    lines+=["## 原始 100 条","",
            "| 编号 | 场景 | 原问题 | 预期 | 固定断言 | 实际回答或系统结果 | 证据 |",
            "| --- | --- | --- | --- | --- | --- | --- |"]
    for case in cases:
        row=rows.get(case["id"])
        answer,details,label="","","待运行"
        if row:
            label="通过" if not row["issues"] else "未通过"
            material=[]
            for run in row["runs"]:
                material.append(f"{run['runId']} · {run['state']}")
                if run.get("result"): answer+=run["result"]
                if run.get("error"): answer+="\n系统记录 "+run["error"]
            if row.get("consent"): material.append("用户确认 "+row["consent"])
            for question in row.get("pending",[]):
                answer+="\n"+"\n".join(q["question"] for q in question["questions"])
            for event in row.get("trace",[]):
                if event["method"]:
                    material.append(f"{event['method']} · HTTP {event['status']}")
            for event in row.get("attempts",[]):
                material.append(f"{event['outcome']} · "+("持有占用" if event["held"] else "无占用"))
            material.extend(row["issues"])
            details="\n".join(material)
        lines.append("| "+" | ".join(map(clean,[case["id"],case["category"],case["question"],case["expect"],label,answer,details]))+" |")
    output.write_text("\n".join(lines)+"\n",encoding="utf-8")
