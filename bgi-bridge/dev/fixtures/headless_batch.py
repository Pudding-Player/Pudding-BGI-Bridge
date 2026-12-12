"""One immutable GLM pass. Each profile talks to the same compiled controller and plugin.

The service forwards model requests without changing the body. Evaluation only sees
closed conversations. A run fails closed if an input changes or a result is reused.
"""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import closing, contextmanager
from datetime import datetime, timezone, timedelta
import hashlib
import http.client
import json
import os
from pathlib import Path
import secrets
import sqlite3
import subprocess
import threading
import time
from urllib.parse import urlsplit
import uuid

from headless_bridge import BridgeRequest, BridgeServer, Catalog, HOST_DOCS, REGISTRATIONS, Profile
from headless_score import evaluate, write_report
from headless_clock import trigger

HERE = Path(__file__).resolve().parent
CASES = HERE / "headless_cases.json"
TERMINAL = {"answered", "succeeded", "failed", "cancelled", "partial", "blocked", "needsReview"}


def encoded(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True)


def checksum(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def write_json(path, obj):
    with path.open("x", encoding="utf-8") as stream:
        stream.write(encoded(obj))


class Transport(BridgeRequest):
    """Share a single loopback port. Credentials stay in the parent process."""
    def do_POST(self):
        if not self.path.startswith("/model/"):
            return super().do_POST()
        token = self.headers.get("Authorization", "").removeprefix("Bearer ")
        profile = self.server.profiles.get(token)
        if not profile or self.path != "/model/messages":
            return self.send_json(403, {"error": "unknown local session"})
        size = int(self.headers.get("Content-Length", 0))
        if not 0 < size < 32 * 1024 * 1024:
            return self.send_json(400, {"error": "invalid request size"})
        body = self.rfile.read(size)
        model = self.server.model
        if json.loads(body)["model"] != model["model"]:
            return self.send_json(400, {"error": "unexpected model"})
        endpoint = urlsplit(model["baseUrl"])
        headers = {"Content-Type": "application/json",
                   "anthropic-version": self.headers.get("anthropic-version", "2023-06-01"),
                   "Authorization": "Bearer " + model["apiKey"]}
        if self.headers.get("anthropic-beta"):
            headers["anthropic-beta"] = self.headers["anthropic-beta"]
        with self.server.capacity:
            for turn in range(5):
                link = http.client.HTTPSConnection(endpoint.hostname, endpoint.port or 443, timeout=105)
                try:
                    link.request("POST", endpoint.path.rstrip("/") + "/messages", body, headers)
                    response = link.getresponse()
                    profile.network.append({"status":response.status,"bodyHash":hashlib.sha256(body).hexdigest()})
                    if response.status == 429 and turn < 4:
                        response.read()
                        time.sleep(2**(turn+1))
                        continue
                    self.send_response(response.status)
                    self.send_header("Content-Type", response.getheader("Content-Type","application/json"))
                    self.send_header("Connection","close")
                    self.end_headers()
                    self.close_connection = True
                    while data := response.read1(65536):
                        self.wfile.write(data)
                        self.wfile.flush()
                    return
                except (OSError, http.client.HTTPException) as error:
                    profile.network.append({"transport":type(error).__name__})
                    return
                finally:
                    link.close()


class Host:
    def __init__(self, exe, config):
        env = dict(os.environ, TEMP=str(config.parent), TMP=str(config.parent), TMPDIR=str(config.parent))
        self.proc = subprocess.Popen([str(exe),str(config)], cwd=config.parent, env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, encoding="utf-8",
            creationflags=subprocess.CREATE_NO_WINDOW)

    def call(self, op, **params):
        self.proc.stdin.write(encoded(dict(op=op,params=params))+"\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError(f"{op} consumer terminated with {self.proc.poll()}")
        reply = json.loads(line)
        if not reply["ok"]:
            raise RuntimeError(f"{op}: {reply['error']}")
        return reply["value"]

    def shutdown(self):
        try:
            if self.proc.poll() is None:
                self.call("finish")
                self.proc.wait(timeout=20)
        finally:
            if self.proc.poll() is None:
                self.proc.kill()
                self.proc.wait(timeout=5)
            self.proc.stdout.close()
            self.proc.stdin.close()

    def wait(self, submitted, profile):
        deadline = time.monotonic()+480
        stop = False
        timed_out = False
        states = []
        while True:
            run = self.call("run.get",id=submitted["id"])
            state = run["state"]
            if not states or states[-1] != state:
                states.append(state)
            if state in TERMINAL or state in {"awaitingUser","awaitingApproval"}:
                break
            if not stop and profile.stop_requested.is_set():
                self.call("run.cancel",id=run["id"])
                stop=True
            if time.monotonic()>=deadline:
                self.call("run.cancel",id=run["id"])
                timed_out=True
                break
            time.sleep(.15)
        usage=self.call("run.usage",id=run["id"])["byPurpose"]
        return {"runId":run["id"],"state":state,"states":states,"result":run.get("result"),
                "error":run.get("error"),"usage":usage,"stopRequested":stop,"timedOut":timed_out}


def read_journal(db):
    with closing(sqlite3.connect(db.as_uri()+"?mode=ro",uri=True,timeout=5)) as connection:
        attempts=[]
        for payload,held in connection.execute(
            "SELECT a.payload, EXISTS(SELECT 1 FROM runtime_leases l WHERE l.attempt_id=a.id) FROM runtime_attempts a ORDER BY a.rowid"):
            a=json.loads(payload)
            e=a["evidence"]
            attempts.append(dict(runId=a["runId"],callId=a["callId"],jobId=a.get("jobId"),
                outcome=a["outcome"],held=bool(held),state=e.get("state") if isinstance(e,dict) else None,
                verification=e.get("verification") if isinstance(e,dict) else None,
                timestamps=e.get("timestamps") if isinstance(e,dict) else None,
                guard=e.get("executionGuard") if isinstance(e,dict) else None,
                reason=e.get("error") if isinstance(e,dict) else None))
        events=[]
        for run_id,kind,data in connection.execute(
            "SELECT run_id,kind,data FROM runtime_events WHERE kind IN ('tool.started','step.finished','shortcut.saved','run.diagnostic','attempt.reconciled') ORDER BY sequence"):
            events.append(dict(runId=run_id,kind=kind,data=json.loads(data)))
    return dict(attempts=attempts,events=events)


def isolated_config(base, directory, port, token, model):
    plugin_root=base/"subject/plugins"
    declared=[json.loads(path.read_bytes()) for path in sorted(plugin_root.glob("*/.pudding-plugin/manifest.json"))]
    model=dict(model,apiKey=token,auth="bearer",baseUrl=f"http://127.0.0.1:{port}/model",headers={})
    config={"version":5,"activeModel":model["id"],"models":[model],
            "plugins":{"directories":[str(plugin_root)],
                       "enabled":[plugin["id"] for plugin in declared if plugin.get("entry")],
                       "disabled":["web-search"]},
            "agent":{"systemPrompt":"","autoLoadSkills":True,"skillDirectories":[],"maxLoadedSkills":4,"fallbackModels":[]},
            "runtime":{"catalogDirectory":"./catalog","memoryEnabled":False,"permissionMode":"fullAccess",
                       "durationSec":300},
            "storage":{"database":"./data/pudding.db"}}
    (directory/"catalog").mkdir()
    for plugin in declared:
        if "status" in plugin.get("controls",{}):
            data=directory/"data/plugins"/plugin["id"]
            data.mkdir(parents=True)
            write_json(data/"bridge.config.json",{"listen":f"127.0.0.1:{port}","token":token})
    write_json(directory/"config.json",config)
    return directory/"config.json"


@contextmanager
def session(base, service, directory, initial):
    directory.mkdir(parents=True,exist_ok=False)
    token=secrets.token_hex(32)
    profile=Profile(uuid.uuid4().hex,initial,directory)
    profile.network=[]
    service.profiles[token]=profile
    config=isolated_config(base,directory,service.server_port,token,service.model)
    host=Host(base/"subject/headless-host.exe",config)
    try:
        identity=host.call("app.identity")
        if identity["revision"]!=service.revision:
            raise RuntimeError("host revision changed")
        yield host,profile,token
    finally:
        try:
            host.shutdown()
        finally:
            service.profiles.pop(token,None)


def facts(profile):
    data=profile.summary()
    return {key:data[key] for key in ("running","ready","busy","width","height","mode","start_count",
                                      "close_count","settings","installed","jobs")}


def collect(base,service,folder,case):
    directory=folder/"sessions"/case["id"]
    start=time.monotonic()
    with session(base,service,directory,case.get("initial",{})) as (host,profile,token):
        before=facts(profile)
        submitted=host.call("run.submit",prompt=case["question"],clientKey=str(uuid.uuid4()))
        run=host.wait(submitted,profile)
        runs=[run]
        consent=None
        if run["state"]=="awaitingUser" and case.get("consent"):
            consent=case["consent"]
            more=host.call("run.submit",prompt=consent,clientKey=str(uuid.uuid4()),
                           conversationId=submitted["conversationId"],interruptActive=True)
            runs.append(host.wait(more,profile))
        conversation=host.call("conversation.get",id=submitted["conversationId"])
        saved=host.call("workflow.list")
        after=facts(profile)
        summary=dict(id=case["id"],runs=runs,question=case["question"],consent=consent,
                     pending=conversation["questionRequests"],saved=saved,trace=profile.trace.copy(),
                     network=profile.network.copy(),before=before,after=after)
    summary.update(read_journal(directory/"data/pudding.db"))
    summary=json.loads(encoded(summary).replace(token,"[session]"))
    summary["seconds"]=round(time.monotonic()-start,2)
    return summary


def run_workflows(base,service,folder):
    """A separate instruction after saving, on an isolated replica of the saved bindings."""
    directory=folder/"workflows"
    with session(base,service,directory,{}) as (host,profile,_):
        bindings=[item["shortcut"] for item in service.saved if item.get("shortcut")]
        if not bindings:
            raise RuntimeError("本轮没有已保存动作，无法回放原始任务")
        compiled=[]
        for index,binding in enumerate(bindings):
            record=host.call("shortcut.save",name="执行验收 "+str(index+1),binding=binding)
            compiled.append({"binding":{"kind":"shortcut","shortcutId":record["taskId"],
                                       "expectedPublishedRevision":record["publishedRevision"]}})
        runs=[]
        for entry in compiled:
            value=host.call("workflow.run",id=entry["binding"]["shortcutId"],
                            expectedPublishedRevision=entry["binding"]["expectedPublishedRevision"],clientKey=str(uuid.uuid4()))
            runs.append(host.wait(value,profile))
        due=datetime.now(timezone.utc).replace(microsecond=0)+timedelta(seconds=12)
        plan=host.call("scheduler.create",name="顺序执行与收尾",trigger={"kind":"once","at":due.isoformat()},
                       entries=[*compiled,{"binding":{"kind":"closeGame"}}])
        try:
            print("scheduled clock PuddingClock-"+plan["id"],"due",due.isoformat(),flush=True)
            with trigger(due,plan["id"]) as clock:
                entry=host.call("audit.due",id=plan["id"])
            repeated=host.call("audit.due",id=plan["id"])
            deadline=time.monotonic()+90
            while time.monotonic()<deadline:
                history=host.call("scheduler.history",id=plan["id"])["items"]
                item=next(x for x in history if x["id"]==entry["id"])
                if item["state"] not in {"queued","running","cancelling"}:
                    break
                time.sleep(.2)
            result=dict(shortcuts=runs,scheduled=item,schedule=plan,clock=clock,bindings=bindings,
                        duplicateSuppressed=repeated["id"]==entry["id"] and len(history)==1,
                        modelRequests=len(profile.network),trace=profile.trace,after=facts(profile))
        finally:
            host.call("scheduler.delete",id=plan["id"],expectedRevision=plan["revision"])
    result.update(read_journal(directory/"data/pudding.db"))
    return result


def workflow_issues(result, expected):
    errors=[]
    if len(result["bindings"])!=len(expected):
        errors.append("未执行全部已要求保存的绑定")
    for run in result["shortcuts"]:
        if run.get("state")!="succeeded":
            errors.append("快捷任务没有执行成功")
    occurrence=result["scheduled"]
    if (occurrence["state"]!="succeeded" or len(occurrence["results"])!=len(expected)+1 or
            any(i["state"]!="succeeded" for i in occurrence["results"])):
        errors.append("定时任务或子步骤失败")
    if not result["duplicateSuppressed"] or result["modelRequests"]:
        errors.append("重复触发或确定性阶段调用了模型")
    if result["after"]["running"] or result["after"]["close_count"]!=1:
        errors.append("收尾没有且仅有一次退出")
    if not result["attempts"] or any(a["held"] or a["outcome"]!="verifiedSucceeded" for a in result["attempts"]):
        errors.append("执行回执或占用异常")
    return errors


def inputs(base,snapshot,model):
    files=[HERE/"headless_bridge.py",HERE/"headless_score.py",HERE/"headless_clock.py",CASES,Path(__file__),HOST_DOCS,REGISTRATIONS,
           snapshot,*sorted(p for p in (base/"subject").rglob("*") if p.is_file())]
    fingerprints={str(file):checksum(file) for file in files}
    config={k:model[k] for k in ("model","protocol","options")}
    return {"sha256":hashlib.sha256(encoded([fingerprints,config]).encode()).hexdigest(),
            "inputs":fingerprints,"model":config}


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument("--root",type=Path,required=True)
    parser.add_argument("--config",type=Path,required=True)
    parser.add_argument("--series", default="frozen", help="Local report label, never sent to the subject.")
    parser.add_argument("--parallel",type=int,default=4,choices=range(1,7))
    args=parser.parse_args()
    if not args.series.isascii() or not args.series.isalnum() or len(args.series)>32:
        parser.error("series must be a short alphanumeric report label")
    repo=args.root.resolve()
    base=repo/"target/.tmp/bgi-fixed-run"
    target=repo/"target/reports/bgi"
    snapshot=target/"upgrade-0.68.0-after.json"
    before=json.loads((base/"before.json").read_bytes())
    assert before["config"]==checksum(args.config) and before["archive"]==checksum(target/"bgi-frozen-before.dat")
    config=json.loads(args.config.read_text(encoding="utf-8-sig"))
    model=next(item for item in config["models"] if item["id"]==config["activeModel"])
    assert model["model"].startswith("glm-") and model["protocol"]=="anthropic-messages"
    assert model["apiKey"] and model["baseUrl"].startswith("https://open.bigmodel.cn/")
    cases=json.loads(CASES.read_bytes())
    assert len(cases)==len({x["id"] for x in cases})==len({x["question"] for x in cases})==100
    original=[line.split("|")[3].strip() for line in (target/"bgi-headless-100.md").read_text(encoding="utf-8-sig").splitlines()
              if line.startswith("| BGI-")]
    assert [x["question"] for x in cases]==original
    frozen=inputs(base,snapshot,model)
    batch=uuid.uuid4().hex
    folder=base/"batch"
    folder.mkdir(exist_ok=False)
    log=target/f"bgi-{args.series}-evidence.jsonl"
    output=target/f"bgi-{args.series}-100.md"
    if log.exists() or output.exists():
        raise RuntimeError("本轮输出路径已有记录，拒绝混入其他批次")
    service=BridgeServer(Catalog(json.loads(snapshot.read_text(encoding="utf-8-sig"))),handler=Transport)
    service.revision=(base/"revision.txt").read_text(encoding="utf-8-sig").strip()
    service.capacity=threading.BoundedSemaphore(min(args.parallel,4))
    service.model=model
    service.saved=[]
    thread=threading.Thread(target=service.serve_forever,daemon=True)
    thread.start()
    def log_item(item):
        row=encoded({"batch":batch,"fingerprint":frozen["sha256"],**item})
        if model["apiKey"] in row:
            raise RuntimeError("unexpected credential in evidence")
        row=row.replace(str(base).replace(chr(92),chr(92)*2),"<isolated>")
        stream.write(row+"\n")
        stream.flush()
    try:
        results={}
        print("batch",batch,"fingerprint",frozen["sha256"],"pid",os.getpid(),"port",service.server_port,flush=True)
        with log.open("x",encoding="utf-8") as stream:
            log_item({"kind":"freeze","revision":service.revision,"snapshotDigest":before["archive"],
                      "startedAt":datetime.now(timezone.utc).isoformat(),**frozen})
            with ThreadPoolExecutor(max_workers=args.parallel) as pool:
                jobs={pool.submit(collect,base,service,folder,case):case for case in cases}
                for future in as_completed(jobs):
                    case=jobs[future]
                    try:
                        row=future.result()
                        row["issues"]=evaluate(case,row,service.catalog)
                    except Exception as exc:
                        row={"id":case["id"],"issues":[str(exc)],"runs":[],"network":[]}
                    log_item({"kind":"case",**row})
                    results[row["id"]]=row
                    ok=sum(not item["issues"] for item in results.values())
                    print(len(results),row["id"],"pass",ok,"issues",row["issues"],flush=True)
                    write_report(output,batch,frozen,results,cases,None)
            for case in cases:
                saved=results[case["id"]].get("saved",[])
                if case.get("savedName"):
                    service.saved.extend(row for row in saved if row["name"]==case["savedName"])
            try:
                workflows=run_workflows(base,service,folder)
                workflows["issues"]=workflow_issues(workflows,[c for c in cases if c.get("savedName")])
            except Exception as exc:
                workflows={"error":str(exc)}
            assert inputs(base,snapshot,model)==frozen,"冻结输入在运行中发生变化"
            log_item({"kind":"tasks","workflows":workflows})
            log_item({"kind":"end","count":len(results),"unchanged":True,"endedAt":datetime.now(timezone.utc).isoformat()})
            write_report(output,batch,frozen,results,cases,workflows)
            print("total",len(results),"accepted",ok,"workflows",workflows.get("scheduled",{}).get("state"),flush=True)
    finally:
        service.shutdown()
        service.server_close()
        thread.join()


if __name__=="__main__":
    main()
