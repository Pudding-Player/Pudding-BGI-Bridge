//! pudding-bgi-provider：经 stdio 暴露 BetterGI 桥能力的独立 MCP 命令。
//!
//! 本进程做转发、契约校验与 BGI 自身桥的连接管理：不发现安装位置，只在用户主动要求时
//! 启动宿主，不读写 BetterGI 的 User/config 或 ScriptGroup，也不解析 BGI 游戏数据。
//! 连接管理在 connection_control，沿用原生桥的 bridge.config.json。

mod connection_control;
mod execution_guard;
mod groups;
mod recovery_control;
#[cfg(windows)]
mod tray_start;

use std::{collections::HashMap, path::PathBuf, sync::Mutex, time::Duration};
use tokio_util::sync::CancellationToken;

use reqwest::Url;
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, NotificationMetaObject, PaginatedRequestParams, ProgressNotificationParam,
        ProtocolVersion, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const CONFIG_FILE: &str = "bridge.config.json";
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const WRITE_EFFECTS: [&str; 3] = ["configurationWrite", "gameWrite", "hostCommand"];
/// 与桥 JobStore 的终态一致；cancelling 与 stoppingUnconfirmed 不是终态。
const TERMINAL_JOB_STATES: [&str; 4] = ["completed", "failed", "cancelled", "interrupted"];
const POLL_MIN_MS: u64 = 500;
const POLL_MAX_MS: u64 = 5_000;
/// 受理后连续查询失败的次数上限，超过即如实报错，不重新提交。
const POLL_FAILURE_LIMIT: u8 = 3;
const METHOD_RUN_SCRIPT_GROUPS: &str = "bgi.run_script_groups";
const METHOD_EXIT_GAME: &str = "bgi.exit_game";
const EXECUTION_PROTOCOL: &str = "io.pudding/execution";
const CANCEL_CALL: &str = "execution.cancel";

/// 与原生桥的 bridge.config.json 同一字段集里本进程用到的两项；其余字段原样保留。
#[derive(Deserialize)]
struct BridgeConfig {
    /// 监听地址，形如 "127.0.0.1:26101"。
    #[serde(default)]
    listen: String,
    #[serde(default)]
    token: Option<String>,
}

struct Connection {
    base: Url,
    token: Option<String>,
    timeout: Duration,
}

impl Connection {
    /// 建立连接阶段的握手时限，与主仓一致。
    const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

    /// 每次调用重新读取配置，配置缺失或无效都视为未连接。
    fn load() -> Result<Self, String> {
        let dir = std::env::var("PUDDING_PLUGIN_DATA_DIR")
            .map_err(|_| "无法找到 BetterGI 插件的数据目录。".to_string())?;
        let path: PathBuf = PathBuf::from(dir).join(CONFIG_FILE);
        let raw = std::fs::read_to_string(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                "打开 BetterGI 后，点击「连接」。".to_string()
            } else {
                format!("无法读取 BetterGI 的连接配置（{error}）。")
            }
        })?;
        let config: BridgeConfig = serde_json::from_str(&raw)
            .map_err(|e| format!("BetterGI 的连接配置有误（{e}），请重新连接。"))?;
        Self::from_listen(&config.listen, config.token)
    }

    /// 由原生桥配置的 listen 与 token 组成连接，仍只接受带端口的回环主机。
    fn from_listen(listen: &str, token: Option<String>) -> Result<Self, String> {
        let listen = listen.trim();
        if listen.is_empty() {
            return Err("BetterGI 的连接地址为空，请重新连接。".into());
        }
        let raw = if listen.contains("://") {
            listen.to_string()
        } else {
            format!("http://{listen}/")
        };
        let mut base = parse_base_url(&raw)?;
        if base.port().is_none() {
            return Err("listen 必须带端口，形如 127.0.0.1:26101".to_string());
        }
        // 桥把 localhost 解析为 127.0.0.1，这里保持一致。
        if base.host_str() == Some("localhost") {
            base.set_host(Some("127.0.0.1"))
                .map_err(|_| "listen 主机无效".to_string())?;
        }
        Ok(Self {
            base,
            token,
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
        })
    }

    fn listen_text(&self) -> String {
        format!(
            "{}:{}",
            self.base.host_str().unwrap_or_default(),
            self.base.port().unwrap_or_default()
        )
    }

    /// 只用于握手探测的短时限副本。
    fn probe(&self) -> Self {
        Self {
            base: self.base.clone(),
            token: self.token.clone(),
            timeout: Self::PROBE_TIMEOUT,
        }
    }

    fn client(&self) -> Result<reqwest::Client, Failure> {
        // 只允许直连回环主机：不走代理、不跟随重定向。
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.timeout)
            .build()
            .map_err(|e| Failure::business(format!("HTTP 客户端创建失败：{e}")))
    }

    fn redact(&self, text: String) -> String {
        match self.token.as_deref().filter(|t| !t.is_empty()) {
            Some(token) => text.replace(token, "***"),
            None => text,
        }
    }

    async fn send(&self, url: Url, body: Option<Value>) -> Result<(u16, Value), Failure> {
        let client = self.client()?;
        let mut request = match body {
            Some(body) => client.post(url).json(&body),
            None => client.get(url),
        };
        if let Some(token) = self.token.as_deref().filter(|t| !t.is_empty()) {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .await
            .map_err(|_| Failure::business("无法连接 BetterGI，请确认软件已打开后重试。"))?;
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|_| Failure::business("BetterGI 没有响应，请稍后重试。"))?;
        let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
        Ok((status, value))
    }
}

/// 只接受回环主机上的 http/https 地址，且不接受凭据、查询串和片段。
fn parse_base_url(raw: &str) -> Result<Url, String> {
    let mut url = Url::parse(raw).map_err(|_| "baseUrl 不是合法 URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("baseUrl 只允许 http 或 https".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("baseUrl 不能内嵌凭据".to_string());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("baseUrl 不能包含查询串或片段".to_string());
    }
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_matches(|c| c == '[' || c == ']');
    let loopback = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    };
    if !loopback {
        return Err("baseUrl 必须是回环主机".to_string());
    }
    // 补齐末尾斜杠，保证 join 语义稳定。
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

/// 拒绝会改变路径含义的段，避免目录穿越。
fn check_id(value: &str) -> Result<(), String> {
    let bad_char = value
        .chars()
        .any(|c| c.is_control() || c == '\\' || c == '?');
    let bad_segment = value
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == "..");
    if value.is_empty() || bad_char || bad_segment {
        return Err("标识包含不允许的字符".to_string());
    }
    Ok(())
}

fn endpoint(base: &Url, prefix: &[&str], segments: &[String]) -> Result<Url, Failure> {
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|_| Failure::business("baseUrl 路径无法追加".to_string()))?
        .pop_if_empty()
        .extend(prefix.iter().copied())
        .extend(segments.iter().map(String::as_str));
    Ok(url)
}

fn id_segments(id: &str) -> Result<Vec<String>, Failure> {
    check_id(id).map_err(|m| Failure::usage(format!("id 无效：{m}")))?;
    Ok(id.split('/').map(str::to_string).collect())
}

/// 把桥响应原样放进结构化结果，只补充 HTTP 状态码。
fn envelope(status: u16, body: Value) -> Value {
    match body {
        Value::Object(map) => {
            let mut merged = Map::new();
            merged.insert("httpStatus".to_string(), json!(status));
            merged.extend(map);
            Value::Object(merged)
        }
        other => json!({ "httpStatus": status, "body": other }),
    }
}

fn body_text(body: &Value) -> String {
    match body {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn arg_str(args: &Map<String, Value>, key: &str) -> Result<Option<String>, Failure> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(Failure::usage(format!("参数 {key} 必须是字符串"))),
    }
}

fn arg_u64(args: &Map<String, Value>, key: &str) -> Result<Option<u64>, Failure> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| Failure::usage(format!("参数 {key} 必须是非负整数"))),
    }
}

fn arg_object(args: &Map<String, Value>, key: &str) -> Result<Value, Failure> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(json!({})),
        Some(v @ Value::Object(_)) => Ok(v.clone()),
        Some(_) => Err(Failure::usage(format!("参数 {key} 必须是对象"))),
    }
}

fn arg_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, Failure> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(Failure::usage(format!("参数 {key} 必须是布尔值"))),
    }
}

fn required(value: Option<String>, key: &str) -> Result<String, Failure> {
    value.ok_or_else(|| Failure::usage(format!("缺少必填参数 {key}")))
}

/// 区分调用方用法错误（MCP 协议错误）与桥侧业务失败（isError 结果）。
struct Failure {
    usage: bool,
    not_submitted: bool,
    validation: Option<Value>,
    message: String,
}

impl Failure {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            usage: true,
            not_submitted: false,
            validation: None,
            message: message.into(),
        }
    }

    fn business(message: impl Into<String>) -> Self {
        Self {
            usage: false,
            not_submitted: false,
            validation: None,
            message: message.into(),
        }
    }

    fn invalid_call(mut self, read_key: Option<String>) -> Self {
        self.validation = Some(json!({"stage":"toolInput","readKey":read_key}));
        self.before_dispatch()
    }

    fn before_dispatch(mut self) -> Self {
        self.not_submitted = true;
        self
    }
}

fn rejected(conn: &Connection, action: &str, status: u16, body: Value) -> Failure {
    let text = conn.redact(body_text(&body));
    Failure::business(format!("{action}被插件拒绝（HTTP {status}）：{text}"))
}

fn is_success(status: u16) -> bool {
    (200..300).contains(&status)
}

fn submit_rejected_before_dispatch(status: u16, body: &Value) -> bool {
    if body.get("jobId").is_some() || body.get("accepted") == Some(&Value::Bool(true)) {
        return false;
    }
    matches!(
        (status, body.get("code").and_then(Value::as_str)),
        (400, Some("INVALID_ARGUMENT"))
            | (401, Some("UNAUTHORIZED"))
            | (
                409,
                Some("INSTANCE_MISMATCH" | "CATALOG_MISMATCH" | "NOT_CALLABLE")
            )
    ) || (matches!(status, 400 | 403 | 409 | 429) && body["submissionStatus"] == "notSubmitted")
}

#[cfg(test)]
mod submission_tests {
    use super::{
        cancellation_receipt, json, submit_rejected_before_dispatch, unconfirmed_execution,
    };

    #[test]
    fn cancellation_reports_the_control_result_and_preserves_the_target_job() {
        let target = json!({"jobId":"task","state":"cancelled","verification":{"status":"failed"}});
        let receipt = cancellation_receipt("task", target.clone());
        assert_eq!(receipt["state"], "completed");
        assert_eq!(receipt["verification"]["status"], "succeeded");
        assert_eq!(receipt["targetJob"], target);
        assert!(receipt.get("jobId").is_none());
        for state in ["completed", "failed", "interrupted"] {
            let target = json!({"jobId":"task","state":state});
            assert_eq!(
                cancellation_receipt("task", target)["verification"]["status"],
                "failed"
            );
        }
        for target in [
            json!({"jobId":"other","state":"cancelled"}),
            json!({"jobId":"task","state":"cancelling","cancellationRequested":true}),
            unconfirmed_execution(Some("task"), "待核对".into()),
        ] {
            let receipt = cancellation_receipt("task", target);
            assert_eq!(receipt["verification"]["status"], "unknown");
            assert_eq!(receipt["termination"], "unconfirmed");
        }
    }

    #[test]
    fn only_definite_rejections_clear_submission_state() {
        assert!(submit_rejected_before_dispatch(
            409,
            &json!({"code":"CATALOG_MISMATCH","message":"目录已变化"})
        ));
        assert!(submit_rejected_before_dispatch(
            409,
            &json!({"code":"INVALID_STATE","submissionStatus":"notSubmitted"})
        ));
        assert!(!submit_rejected_before_dispatch(
            503,
            &json!({"submissionStatus":"notSubmitted"})
        ));
        assert!(!submit_rejected_before_dispatch(
            409,
            &json!({"code":"INSTANCE_MISMATCH","jobId":"accepted-job"})
        ));
        assert!(!submit_rejected_before_dispatch(
            409,
            &json!({"code":"INVALID_STATE"})
        ));
    }

    #[test]
    fn missing_job_or_failed_lookup_preserves_unconfirmed_execution() {
        for job in [None, Some("accepted-job")] {
            let receipt = unconfirmed_execution(job, "终态待核对".into());
            assert_eq!(receipt["termination"], "unconfirmed");
            assert_eq!(receipt["verification"]["status"], "unknown");
            assert_eq!(receipt.get("jobId").and_then(|id| id.as_str()), job);
        }
    }
}

fn job_state(job: &Value) -> Option<&str> {
    job.get("state").and_then(Value::as_str)
}

fn is_terminal(job: &Value) -> bool {
    job_state(job).is_some_and(|state| TERMINAL_JOB_STATES.contains(&state))
}

fn unconfirmed_execution(job_id: Option<&str>, reason: String) -> Value {
    let mut receipt = json!({
        "state": "unknown",
        "termination": "unconfirmed",
        "verification": { "status": "unknown", "scope": "submission", "reason": reason },
    });
    if let Some(id) = job_id {
        receipt["jobId"] = json!(id);
    }
    receipt
}

/// 独立的取消命令核验的是目标是否已取消。等待中按停仍交回原任务本身。
fn cancellation_receipt(job_id: &str, target: Value) -> Value {
    let (state, status, reason) = match job_state(&target) {
        _ if target["jobId"] != job_id || target["termination"] == "unconfirmed" => (
            "unknown",
            "unknown",
            "未能确认目标作业的取消结果，请查询原作业。",
        ),
        Some("cancelled") => ("completed", "succeeded", "目标作业已确认取消。"),
        Some("completed" | "failed" | "interrupted") => {
            ("failed", "failed", "目标作业已结束，未核验到取消状态。")
        }
        _ => ("unknown", "unknown", "目标作业尚未确认取消，请查询原作业。"),
    };
    let mut receipt = json!({
        "state": state, "targetJobId": job_id, "targetJob": target,
        "verification": {"status": status, "scope": "jobCancellation", "reason": reason}
    });
    if status == "unknown" {
        receipt["termination"] = json!("unconfirmed");
    }
    receipt
}

fn tool(name: &str, title: &str, description: &str, schema: Value) -> Result<Tool, ErrorData> {
    serde_json::from_value(json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": schema,
    }))
    .map_err(|e| ErrorData::internal_error(format!("工具 {name} 定义无效：{e}"), None))
}

fn tools() -> Result<Vec<Tool>, ErrorData> {
    let id_schema = json!({
        "type": "object",
        "properties": { "methodId": { "type": "string", "description": "目录中的方法 ID" } },
        "required": ["methodId"]
    });
    Ok(vec![
        tool(
            "groups.list",
            "读取本地配置组",
            "列出当前连接实例的调度组和组内项目，包含是否启用、脚本或路线名称与顺序。可按配置组名过滤。",
            json!({"type":"object","properties":{
                "query":{"type":"string"},"offset":{"type":"integer","minimum":0},
                "limit":{"type":"integer","minimum":1,"maximum":50}
            },"additionalProperties":false}),
        )?,
        tool(
            "connection.status",
            "连接状态",
            "检查 BetterGI 是否已连接。\
             未连接时只返回状态和原因，不启动软件。",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        )?,
        tool(
            "connection.connect",
            "连接 BetterGI",
            "连接 BetterGI。默认连接已经打开的 BetterGI，已有连接时直接复用，\
             断开过的只重新打开开关。只有用户主动要求启动时才传 startIfNotRunning，并传 bettergiPath \
             或沿用本插件此前记住的、仍存在的 BetterGI.exe。",
            json!({
                "type": "object",
                "properties": {
                    "bettergiPath": {
                        "type": "string",
                        "description": "BetterGI 安装目录或 BetterGI.exe 的绝对路径；省略时沿用本插件记住的路径，没有则不启动软件。"
                    },
                    "launchSilently": {
                        "type": "boolean",
                        "default": connection_control::previous_silent_launch(),
                        "description": "由插件启动 BetterGI 时不显示主窗口。不会隐藏已打开的窗口。"
                    },
                    "startIfNotRunning": {
                        "type": "boolean",
                        "default": false,
                        "description": "仅当用户明确要求启动 BetterGI 时为 true。"
                    }
                },
                "additionalProperties": false
            }),
        )?,
        tool(
            "connection.disconnect",
            "断开 BetterGI",
            "断开与 BetterGI 的连接，保留已打开的软件。",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        )?,
        tool(
            "api.search",
            "搜索接口目录",
            "按关键字和分组搜索当前 BetterGI 的运行状态、设置、配置组、仓库资源、错误日志、页面与任务方法。返回目录摘要和调用条件。",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "关键字" },
                    "group": { "type": "string", "description": "分组名" },
                    "offset": { "type": "integer", "minimum": 0, "description": "分页偏移" },
                    "limit": { "type": "integer", "minimum": 0, "description": "分页大小" }
                }
            }),
        )?,
        tool(
            "api.describe",
            "查看方法契约",
            "返回指定方法的 effect、callable、instanceId、catalogVersion 和 inputSchema。",
            id_schema.clone(),
        )?,
        tool(
            "api.read",
            "只读调用",
            "读取运行状态、设置、日志或资源。effect=readOnly 的方法都用此入口，包括设置变更和恢复的预览（bgi.preview_settings、bgi.preview_setting_restore）。",
            json!({
                "type": "object",
                "properties": {
                    "methodId": { "type": "string", "description": "目录中的方法 ID" },
                    "arguments": { "type": "object", "description": "原样传给方法的参数" }
                },
                "required": ["methodId"]
            }),
        )?,
        tool(
            "api.invoke",
            "写入调用",
            "只调用 configurationWrite、gameWrite 或 hostCommand 方法。预览等只读方法用 api.read。\
             只提交一次，等待并返回插件的 Job 终态，不用再用 job.get 查询。state 为 completed 只表示调用正常结束，\
             业务是否达成看 Job 里的 verification；启动原生子任务的核验只代表已交接，不代表该任务跑完。\
             用户只要求启动或交接配置组时，用此工具调用 bgi.run_script_group 或 bgi.run_script_groups，\
             按描述组织参数并保持 waitForCompletion=false。\
             等待失败或被取消时用返回的 jobId 查询终态。同一计划禁止改用其他入口、等待方式或收尾选项重跑。确认游戏已关闭后不要重新启动。",
            json!({
                "type": "object",
                "properties": {
                    "methodId": { "type": "string", "description": "目录中的方法 ID" },
                    "arguments": { "type": "object", "description": "原样传给方法的参数" }
                },
                "required": ["methodId"]
            }),
        )?,
        tool(
            "job.get",
            "查询任务",
            "按任务 ID 查询写入调用的状态与最终结果。",
            json!({
                "type": "object",
                "properties": { "jobId": { "type": "string", "description": "受理回执中的任务 ID" } },
                "required": ["jobId"]
            }),
        )?,
        tool(
            "job.cancel",
            "取消任务",
            "按 jobId 取消指定作业。verification 描述取消是否成功，targetJob 是目标作业原始回执。",
            json!({
                "type": "object",
                "properties": { "jobId": { "type": "string", "description": "受理回执中的任务 ID" } },
                "required": ["jobId"]
            }),
        )?,
        tool(
            "run_script_groups",
            "按顺序运行配置组并等待",
            "只用于用户明确要求等待结果或定时任务绑定。把多个已存在的 BetterGI 配置组按顺序\
             合成一份统一进度计划执行，等待插件返回任务终态。仅要求启动或提交计划时，用 api.invoke \
             调用 bgi.run_script_groups 并保持 waitForCompletion=false。\
             waitForCompletion 由本工具固定为 true。返回的是插件的 Job 结果：state 为 completed \
             只表示调用正常结束，业务是否达成看 verification。",
            json!({
                "type": "object",
                "properties": {
                    "groupNames": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 32,
                        "items": { "type": "string", "minLength": 1, "maxLength": 256 },
                        "description": "按执行顺序排列的配置组精确 name，均来自 User/ScriptGroup；允许重复。"
                    },
                    "closeGameAfter": {
                        "type": "boolean",
                        "default": false,
                        "description": "调度进度全部成功核验且未手动取消时才关闭游戏；缺证不关。"
                    }
                },
                "required": ["groupNames"],
                "additionalProperties": false
            }),
        )?,
        tool(
            "close_game",
            "退出原神",
            "结束原神游戏进程：先请求正常关闭，5 秒未退再结束进程。BetterGI 本身继续运行。\
             等待插件返回任务终态，返回的是插件的 Job 结果。",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        )?,
        tool(
            "close_tool",
            "关闭 BetterGI",
            "定时收尾用：关闭当前已连接的 BetterGI 本身。不接受参数；目标只取自已验证连接的 /info，\
             核对进程是官方 BetterGI.exe 后只向它的窗口请求关闭，并等到该进程确实退出才返回 \
             closed=true。不能确认退出、权限不足或来源不可信时返回失败，不强制结束进程。",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        )?,
        tool(
            "recovery.list",
            "列出可恢复的配置记录",
            "列出本机 BetterGI 配置的变更记录，供 preview 与 restore 选取 changeId 与 recordVersion。\
             同一配置文件与快照的备份只列最早一条；statusKey 原样交给 recovery.status 查询，\
             preRestore 表示它是恢复操作留下的记录。BetterGI 未连接时也可使用。",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        )?,
        tool(
            "recovery.status",
            "查看恢复状态",
            "按恢复目标查看当前是否有进行中的恢复，以及最近一次恢复的结果。BetterGI 未连接时也可使用。",
            json!({
                "type": "object",
                "properties": {
                    "targets": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "恢复目标标识列表"
                    }
                },
                "additionalProperties": false
            }),
        )?,
        tool(
            "recovery.preview",
            "预览恢复内容",
            "按 changeId 与 recordVersion 预览恢复会改动的配置路径和差异，不写入任何文件。\
             返回里的 restoreArguments 是 recovery.restore 的参数：在线只有 planId，\
             离线是 changeId、recordVersion、currentVersion、mode、paths。BetterGI 未连接时也可使用。",
            json!({
                "type": "object",
                "properties": {
                    "changeId": { "type": "string", "description": "变更记录 ID" },
                    "recordVersion": { "type": "string", "description": "变更记录版本" },
                    "mode": { "type": "string", "description": "恢复模式" },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "只预览这些配置路径"
                    }
                },
                "additionalProperties": false
            }),
        )?,
        tool(
            "recovery.restore",
            "恢复配置",
            "把配置恢复到指定变更记录：按 planId 执行已预览的恢复计划，或按 changeId 与 \
             recordVersion 直接恢复。返回插件的处理结果。",
            json!({
                "type": "object",
                "properties": {
                    "online": { "type": "boolean", "description": "是否在线恢复" },
                    "planId": { "type": "string", "description": "preview 生成的恢复计划 ID" },
                    "changeId": { "type": "string", "description": "变更记录 ID" },
                    "recordVersion": { "type": "string", "description": "变更记录版本" },
                    "currentVersion": { "type": "string", "description": "配置当前版本，用于确认恢复对象未变" },
                    "mode": { "type": "string", "description": "恢复模式" },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "只恢复这些配置路径"
                    }
                },
                "additionalProperties": false
            }),
        )?,
    ])
}

#[derive(Default)]
struct BgiProvider {
    active: Mutex<HashMap<uuid::Uuid, CancellationToken>>,
}

/// 操作契约从当前桥的描述取得。未知的宿主动作默认不授予启动权限。
fn can_prepare(description: &Value) -> bool {
    match description["effect"].as_str() {
        Some("configurationWrite" | "readOnly") => true,
        Some("hostCommand") => description["allowedDuringPreparation"] == true,
        _ => false,
    }
}

impl BgiProvider {
    /// 只读调用按原语义返回插件的同步结果或受理回执，不等待 Job。
    async fn invoke(
        &self,
        conn: &Connection,
        id: &str,
        arguments: Value,
    ) -> Result<Value, Failure> {
        let key = execution_guard::method_read(id, &arguments);
        let (status, response) = self.submit(conn, id, false, arguments).await?;
        let mut read = envelope(status, response);
        read.as_object_mut().unwrap().remove("executionGuard");
        let result = &read["result"];
        if status == 200
            && read["methodId"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(id))
            && read["error"].is_null()
            && read["jobId"].is_null()
            && result.as_object().is_some_and(|v| !v.is_empty())
            && result["found"] != false
            && result["error"].is_null()
            && result["verified"] != false
            && result["accepted"] != true
            && !matches!(result["status"].as_str(), Some("unknown" | "failed"))
            && result
                .get("items")
                .is_none_or(|items| items.as_array().is_some_and(|a| !a.is_empty()))
        {
            read["executionGuard"] = json!({"readKey":key});
        }
        Ok(read)
    }

    /// 写入调用：提交一次，回执带 jobId 时等到桥的 Job 终态并附上本次执行标记。
    /// 返回的是插件的 Job，不重新提交，也不把受理或其中的核验说成任务完成。
    async fn invoke_write(
        &self,
        conn: &Connection,
        context: &RequestContext<RoleServer>,
        id: &str,
        arguments: Value,
    ) -> Result<Value, Failure> {
        let (status, accepted) = self
            .submit_scoped(conn, id, true, arguments, Some(context))
            .await?;
        Ok(self
            .settle(conn, context, id, status, &accepted)
            .await?
            .unwrap_or_else(|| envelope(status, accepted)))
    }

    /// 先读取方法描述并核对 effect，再调用 /invoke，返回原始的受理回执。
    async fn submit(
        &self,
        conn: &Connection,
        id: &str,
        write: bool,
        arguments: Value,
    ) -> Result<(u16, Value), Failure> {
        self.submit_scoped(conn, id, write, arguments, None).await
    }

    async fn submit_scoped(
        &self,
        conn: &Connection,
        id: &str,
        write: bool,
        arguments: Value,
        context: Option<&RequestContext<RoleServer>>,
    ) -> Result<(u16, Value), Failure> {
        let segments = id_segments(id).map_err(Failure::before_dispatch)?;
        let describe_url = endpoint(&conn.base, &["bridge", "v1", "catalog"], &segments)
            .map_err(Failure::before_dispatch)?;
        let (status, described) = conn
            .send(describe_url, None)
            .await
            .map_err(Failure::before_dispatch)?;
        if !is_success(status) {
            let missing = status == 404
                && described["code"] == "NOT_FOUND"
                && described.get("jobId").is_none()
                && described["accepted"] != true;
            let error = rejected(conn, "读取方法描述", status, described);
            if missing {
                // 只有能辨认出的只读入口才声明等价纠正。不存在的普通方法仍无法核对。
                let key = execution_guard::catalog_input(id, &arguments);
                return Err(error.invalid_call(key));
            }
            return Err(error.before_dispatch());
        }
        let callable = described.get("callable").and_then(Value::as_bool) == Some(true);
        let effect = described
            .get("effect")
            .and_then(Value::as_str)
            .unwrap_or("");
        let allowed = if write {
            WRITE_EFFECTS.contains(&effect)
        } else {
            effect == "readOnly"
        };
        if let Some(context) = context {
            if context.ct.is_cancelled() {
                return Err(Failure::business("操作已取消，尚未派发。").before_dispatch());
            }
            if context
                .meta
                .get(EXECUTION_PROTOCOL)
                .is_some_and(|scope| scope["preparationOnly"] == true)
                && !can_prepare(&described)
            {
                return Err(
                    Failure::business("仅允许准备配置，未向外部软件派发运行操作。")
                        .before_dispatch(),
                );
            }
        }
        if !callable || !allowed {
            if write
                && callable
                && effect == "readOnly"
                && described["methodId"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(id))
            {
                return Err(Failure::business(format!(
                    "方法 {id} 是只读方法，未派发。请用 api.read 和相同参数读取。"
                ))
                .invalid_call(Some(execution_guard::method_read(id, &arguments))));
            }
            return Err(Failure::business(format!(
                "方法 {id} 不能按{}契约调用（callable={callable}，effect={effect}）",
                if write { "写入" } else { "只读" }
            ))
            .before_dispatch());
        }

        let canonical = described["methodId"].as_str().unwrap_or(id);
        if !canonical.eq_ignore_ascii_case(id) {
            return Err(
                Failure::business("当前方法描述与请求标识不一致，未派发。").before_dispatch()
            );
        }
        let guard = if write {
            Some(execution_guard::prepare(
                canonical,
                &arguments,
                !can_prepare(&described),
                context.and_then(|ctx| ctx.meta.get(EXECUTION_PROTOCOL)),
            )?)
        } else {
            None
        };
        // 实例与目录版本以描述返回的为准，插件配置不保存实例。
        let instance_id = described
            .get("instanceId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let catalog_version = described.get("catalogVersion").cloned();

        let mut body = Map::new();
        body.insert("methodId".to_string(), json!(id));
        body.insert("arguments".to_string(), arguments);
        if let Some(instance_id) = instance_id {
            body.insert("instanceId".to_string(), json!(instance_id));
        }
        if let Some(v) = catalog_version {
            body.insert("catalogVersion".to_string(), v);
        }
        let request_id = context
            .and_then(|ctx| ctx.meta.get(EXECUTION_PROTOCOL))
            .filter(|meta| meta["reportAcceptance"] == true)
            .and_then(|meta| meta["callId"].as_str())
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .unwrap_or_else(uuid::Uuid::new_v4);
        body.insert("requestId".to_string(), json!(request_id.to_string()));

        let url = endpoint(&conn.base, &["bridge", "v1", "invoke"], &[])
            .map_err(Failure::before_dispatch)?;
        let (status, mut response) = conn.send(url, Some(Value::Object(body))).await?;
        if !is_success(status) {
            let not_submitted = submit_rejected_before_dispatch(status, &response);
            let error = rejected(conn, "调用", status, response);
            return Err(if not_submitted {
                error.before_dispatch()
            } else {
                error
            });
        }
        if let Some(guard) = guard {
            if !response.is_object() {
                response = json!({"body": response});
            }
            response["executionGuard"] = guard;
        }
        Ok((status, response))
    }

    /// 专用动作：提交一次后等到桥给出 Job 终态，返回真实的 Job 结果。
    /// 调用方取消时先请求桥取消当前任务。
    async fn action(
        &self,
        conn: &Connection,
        context: &RequestContext<RoleServer>,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, Failure> {
        let (id, arguments) = match name {
            "run_script_groups" => {
                let mut arguments = Map::new();
                let names = match args.get("groupNames") {
                    Some(Value::Array(names)) if !names.is_empty() => {
                        if names
                            .iter()
                            .any(|n| !matches!(n, Value::String(s) if !s.is_empty()))
                        {
                            return Err(Failure::usage("参数 groupNames 的每一项必须是非空字符串"));
                        }
                        names.clone()
                    }
                    Some(_) | None => {
                        return Err(Failure::usage("缺少必填参数 groupNames，或它不是非空数组"));
                    }
                };
                arguments.insert("groupNames".to_string(), Value::Array(names));
                // 这个工具自身声明等待到完成，由 provider 保证，不接受调用方改写。
                arguments.insert("waitForCompletion".to_string(), json!(true));
                if let Some(v) = arg_bool(args, "closeGameAfter")? {
                    arguments.insert("closeGameAfter".to_string(), json!(v));
                }
                // 宿主契约不接受其他字段；waitForCompletion 由本工具固定。
                if args.keys().any(|k| {
                    !matches!(
                        k.as_str(),
                        "groupNames" | "closeGameAfter" | "waitForCompletion"
                    )
                }) {
                    return Err(Failure::usage(
                        "run_script_groups 只接受 groupNames、closeGameAfter；waitForCompletion 固定为 true",
                    ));
                }
                (METHOD_RUN_SCRIPT_GROUPS, Value::Object(arguments))
            }
            "close_game" => {
                if !args.is_empty() {
                    return Err(Failure::usage("close_game 不接受参数"));
                }
                (METHOD_EXIT_GAME, json!({}))
            }
            _ => return Err(Failure::usage(format!("未知工具：{name}"))),
        };
        // 只提交一次；等待失败也不重新提交。
        let (status, accepted) = self
            .submit_scoped(conn, id, true, arguments, Some(context))
            .await?;
        match self.settle(conn, context, id, status, &accepted).await? {
            Some(job) => Ok(job),
            // 这个工具声明等待到完成，没有 jobId 就等不到，不能把受理当结果。
            None => Err(Failure::business(format!(
                "插件已受理 {id}，但受理回执没有 jobId，无法等待终态"
            ))),
        }
    }

    /// 回执带 jobId 就等到桥的 Job 终态，沿用受理时生成的执行标记；
    /// 不带 jobId 时返回 None，由调用方决定如何处理回执。
    async fn settle(
        &self,
        conn: &Connection,
        context: &RequestContext<RoleServer>,
        id: &str,
        status: u16,
        accepted: &Value,
    ) -> Result<Option<Value>, Failure> {
        let job_id = accepted
            .get("jobId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut job = match job_id {
            Some(job_id) => self
                .wait_job(conn, context, &job_id, accepted["instanceId"].as_str())
                .await
                .map(Some),
            None if status == 202 => Ok(Some(unconfirmed_execution(
                None,
                format!("插件已受理 {id}，但回执缺少 jobId，执行终态仍待核对。请勿重复提交。"),
            ))),
            // 非受理状态的同步成功结果由调用方按原契约处理。
            None if is_success(status) => Ok(None),
            None => Err(Failure::business(format!(
                "插件对 {id} 的回执没有 jobId（HTTP {status}）：{}",
                conn.redact(body_text(accepted))
            ))),
        }?;
        if let Some(receipt) = &mut job {
            execution_guard::attach(receipt, id, &accepted["executionGuard"]);
        }
        Ok(job)
    }

    async fn wait_job(
        &self,
        conn: &Connection,
        context: &RequestContext<RoleServer>,
        job_id: &str,
        instance: Option<&str>,
    ) -> Result<Value, Failure> {
        // 先把受理标识交给调用方保存，再继续等终态。旧客户端仍只收到最终响应。
        if let Some(meta) = context.meta.get(EXECUTION_PROTOCOL)
            && meta["reportAcceptance"] == true
            && let Some(call_id) = meta["callId"].as_str()
            && let Some(token) = context.meta.get_progress_token()
        {
            let mut progress = ProgressNotificationParam::new(token, 1.0);
            let mut fields = NotificationMetaObject::default();
            fields.insert(
                EXECUTION_PROTOCOL.into(),
                json!({"callId":call_id, "jobId":job_id, "instanceId":instance, "accepted":true}),
            );
            progress.meta = Some(fields);
            let _ = context.peer.notify_progress(progress).await;
        }
        let mut receipt = self.poll_job(conn, context, job_id, instance).await?;
        // 早期桥两种回执都不含实例。新桥要求受理与终态对应，不能拿重连后的结果代替。
        if receipt["termination"] != "unconfirmed"
            && (receipt["jobId"] != job_id || receipt["instanceId"].as_str() != instance)
        {
            receipt = unconfirmed_execution(
                Some(job_id),
                "任务或实例标识与受理记录不一致，请核对原任务。".into(),
            );
        }
        if let Some(id) = instance {
            receipt["instanceId"] = json!(id);
        }
        Ok(receipt)
    }

    async fn poll_job(
        &self,
        conn: &Connection,
        context: &RequestContext<RoleServer>,
        job_id: &str,
        instance: Option<&str>,
    ) -> Result<Value, Failure> {
        let mut interval = POLL_MIN_MS;
        let mut failures = 0u8;
        loop {
            tokio::select! {
                _ = context.ct.cancelled() => return self.cancel_wait(conn, job_id, instance).await,
                result = self.job(conn, job_id, false) => match result {
                    Ok(job) => {
                        failures = 0;
                        if is_terminal(&job) {
                            return Ok(job);
                        }
                    }
                    Err(e) => {
                        failures += 1;
                        if failures >= POLL_FAILURE_LIMIT {
                            return Ok(unconfirmed_execution(
                                Some(job_id),
                                format!(
                                    "任务 {job_id} 已受理，但连续 {failures} 次查询不到状态：{}。\
                                     请勿重复提交，稍后用 job.get 查询终态。",
                                    conn.redact(e.message)
                                ),
                            ));
                        }
                    }
                },
            }
            tokio::select! {
                _ = context.ct.cancelled() => return self.cancel_wait(conn, job_id, instance).await,
                _ = tokio::time::sleep(Duration::from_millis(interval)) => {}
            }
            interval = (interval * 2).min(POLL_MAX_MS);
        }
    }

    /// 调用方取消：任务已到终态就原样返回；否则请求桥取消，不把未确认的取消说成已取消。
    async fn cancel_wait(
        &self,
        conn: &Connection,
        job_id: &str,
        instance: Option<&str>,
    ) -> Result<Value, Failure> {
        let before = self.job(conn, job_id, false).await;
        if instance.is_some()
            && !before
                .as_ref()
                .is_ok_and(|job| job["jobId"] == job_id && job["instanceId"].as_str() == instance)
        {
            return Ok(unconfirmed_execution(
                Some(job_id),
                "未确认原实例与作业身份，未向其他实例发送停止指令。".into(),
            ));
        }
        let last_state = before
            .as_ref()
            .ok()
            .and_then(job_state)
            .unwrap_or("未知")
            .to_string();
        if let Ok(job) = before
            && is_terminal(&job)
        {
            return Ok(job);
        }
        let cancel = self.job(conn, job_id, true).await;
        let cancel_note = match &cancel {
            Ok(response) => match response
                .get("cancellationRequested")
                .and_then(Value::as_bool)
            {
                Some(true) => "插件已受理取消请求".to_string(),
                _ => format!(
                    "插件的取消回执未确认：{}",
                    conn.redact(response.to_string())
                ),
            },
            Err(e) => format!("取消请求失败：{}", conn.redact(e.message.clone())),
        };
        tokio::time::sleep(Duration::from_millis(POLL_MIN_MS)).await;
        let after = self.job(conn, job_id, false).await;
        if let Ok(job) = after
            && is_terminal(&job)
        {
            return Ok(job);
        }
        Ok(unconfirmed_execution(
            Some(job_id),
            format!(
                "已取消等待。任务 {job_id} 尚未到终态（最后状态 {last_state}），{cancel_note}。\
                 已开始的软件操作可能继续运行，请用 job.get 查询终态，勿重复提交。"
            ),
        ))
    }

    async fn job(&self, conn: &Connection, job_id: &str, cancel: bool) -> Result<Value, Failure> {
        let segments = id_segments(job_id)?;
        let mut prefix = vec!["bridge", "v1", "jobs"];
        if cancel {
            prefix.push("cancel");
        }
        let path = if cancel {
            // 取消端点形如 /jobs/{id}/cancel，任务 ID 夹在中间。
            let mut url = endpoint(&conn.base, &["bridge", "v1", "jobs"], &segments)?;
            {
                let mut builder = url
                    .path_segments_mut()
                    .map_err(|_| Failure::business("baseUrl 路径无法追加".to_string()))?;
                builder.pop_if_empty().push("cancel");
            }
            url
        } else {
            endpoint(&conn.base, &prefix, &segments)?
        };
        let (status, body) = conn
            .send(path, if cancel { Some(json!({})) } else { None })
            .await?;
        if !is_success(status) {
            let action = if cancel {
                "取消任务"
            } else {
                "查询任务"
            };
            return Err(rejected(conn, action, status, body));
        }
        Ok(envelope(status, body))
    }

    /// 连接控制、关闭工具、离线恢复和直接取消不走 /invoke，使用同一套回执守护。
    async fn guarded_dispatch(
        &self,
        context: &RequestContext<RoleServer>,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, Failure> {
        let local = match name {
            "connection.connect" | "connection.disconnect" | "close_tool" | "job.cancel" => true,
            "recovery.restore" => !args.contains_key("planId"),
            _ => false,
        };
        if !local {
            return self.dispatch(context, name, args).await;
        }
        let guard = execution_guard::prepare(
            name,
            &Value::Object(args.clone()),
            false,
            context.meta.get(EXECUTION_PROTOCOL),
        )?;
        let mut result = self.dispatch(context, name, args).await?;
        if let Some(object) = result.as_object_mut() {
            object.insert("executionGuard".to_string(), guard);
        }
        Ok(result)
    }

    async fn dispatch(
        &self,
        context: &RequestContext<RoleServer>,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, Failure> {
        if name == "connection.status" {
            return Ok(connection_control::status().await);
        }
        if name == "connection.connect" {
            return connection_control::connect(args).await;
        }
        if name == "connection.disconnect" {
            return connection_control::disconnect().await;
        }
        if name == "close_tool" {
            return connection_control::close_tool(args).await;
        }
        // 恢复操作在 BetterGI 离线时也要可用，不经过必需连接的检查；模块自行决定何时需要连接。
        if name.starts_with("recovery.") {
            return recovery_control::dispatch(self, context, Connection::load().ok(), name, args)
                .await;
        }
        let conn = Connection::load().map_err(|message| {
            let error = Failure::business(message);
            if matches!(
                name,
                "api.invoke" | "run_script_groups" | "close_game" | "job.cancel"
            ) {
                error.before_dispatch()
            } else {
                error
            }
        })?;
        match name {
            "groups.list" => groups::list(&conn, args).await,
            "api.search" => {
                let mut query = Vec::new();
                // 公开参数名沿用旧绑定使用的 query，桥的 HTTP 目录接口仍叫 q。
                if let Some(v) = arg_str(args, "query")? {
                    query.push(("q".to_string(), v));
                }
                if let Some(v) = arg_str(args, "group")? {
                    query.push(("group".to_string(), v));
                }
                if let Some(v) = arg_u64(args, "offset")? {
                    query.push(("offset".to_string(), v.to_string()));
                }
                if let Some(v) = arg_u64(args, "limit")? {
                    query.push(("limit".to_string(), v.to_string()));
                }
                let mut url = endpoint(&conn.base, &["bridge", "v1", "catalog"], &[])?;
                url.query_pairs_mut().extend_pairs(query);
                let (status, body) = conn.send(url, None).await?;
                if !is_success(status) {
                    return Err(rejected(&conn, "搜索目录", status, body));
                }
                let mut read = envelope(status, body);
                read.as_object_mut().unwrap().remove("executionGuard");
                if status == 200
                    && read["error"].is_null()
                    && read["items"].as_array().is_some_and(|items| {
                        !items.is_empty() && read["total"].as_u64() == Some(items.len() as u64)
                    })
                    && let Some(key) = execution_guard::catalog_read(&Value::Object(args.clone()))
                {
                    read["executionGuard"] = json!({"readKey":key});
                }
                Ok(read)
            }
            "api.describe" => {
                let id = required(arg_str(args, "methodId")?, "methodId")?;
                let url = endpoint(&conn.base, &["bridge", "v1", "catalog"], &id_segments(&id)?)?;
                let (status, body) = conn.send(url, None).await?;
                if !is_success(status) {
                    return Err(rejected(&conn, "读取方法描述", status, body));
                }
                Ok(envelope(status, body))
            }
            "api.read" => {
                let id = required(arg_str(args, "methodId")?, "methodId")?;
                let arguments = arg_object(args, "arguments")?;
                self.invoke(&conn, &id, arguments).await
            }
            "api.invoke" => {
                let id = required(arg_str(args, "methodId")?, "methodId")?;
                let arguments = arg_object(args, "arguments")?;
                self.invoke_write(&conn, context, &id, arguments).await
            }
            "job.get" | "job.cancel" => {
                let job_id = required(arg_str(args, "jobId")?, "jobId")?;
                if name == "job.cancel" {
                    let target = self.cancel_wait(&conn, &job_id, None).await?;
                    Ok(cancellation_receipt(&job_id, target))
                } else {
                    self.job(&conn, &job_id, false).await
                }
            }
            "run_script_groups" | "close_game" => self.action(&conn, context, name, args).await,
            _ => Err(Failure::usage(format!("未知工具：{name}"))),
        }
    }
}

impl ServerHandler for BgiProvider {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::builder().enable_tools().build();
        capabilities.experimental = Some(
            [(
                EXECUTION_PROTOCOL.to_string(),
                Map::from_iter([
                    ("preparationOnly".to_string(), json!(true)),
                    ("previous".to_string(), json!(true)),
                    ("cancelTool".to_string(), json!(CANCEL_CALL)),
                    ("jobReader".to_string(), json!("job.get")),
                ]),
            )]
            .into(),
        );
        ServerConfig::new(capabilities)
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new(
                "pudding-bgi-provider",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "从当前实例的能力目录获取可用方法和参数。配置组摘要来自本地调度器，脚本仓库记录与本地安装记录分开。\
                 只读问题不改变设置或启动任务。仅需交接时保留后台执行语义，明确要求等待再核对终态。\
                 完成范围以 verification 为准，不能从无关日志推断当前作业结果。状态未知时保留作业标识并报告证据，避免重复提交。",
            )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()?))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools().ok()?.into_iter().find(|t| t.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name;
        let args = request.arguments.unwrap_or_default();
        if name == CANCEL_CALL {
            let key = args
                .get("callId")
                .and_then(Value::as_str)
                .and_then(|s| uuid::Uuid::parse_str(s).ok())
                .ok_or_else(|| ErrorData::invalid_params("缺少有效的调用标识", None))?;
            let active = self.active.lock().unwrap().get(&key).cloned();
            if let Some(token) = &active {
                token.cancel();
            }
            return Ok(CallToolResult::structured(json!({"requested":active.is_some()})).into());
        }
        let key = _context
            .meta
            .get(EXECUTION_PROTOCOL)
            .and_then(|scope| scope["callId"].as_str())
            .and_then(|s| uuid::Uuid::parse_str(s).ok());
        if let Some(key) = key {
            let mut active = self.active.lock().unwrap();
            if active.contains_key(&key) {
                return Err(ErrorData::invalid_params("调用标识重复", None));
            }
            active.insert(key, _context.ct.clone());
        }
        let response = self.guarded_dispatch(&_context, &name, &args).await;
        if let Some(key) = key {
            self.active.lock().unwrap().remove(&key);
        }
        match response {
            Ok(value) => Ok(CallToolResult::structured(value).into()),
            Err(e) if e.not_submitted => {
                let mut receipt = json!({
                    "submissionStatus":"notSubmitted", "executed":false,
                    "error":{"message":e.message},
                });
                if let Some(validation) = e.validation {
                    receipt["validation"] = validation;
                }
                Ok(CallToolResult::structured_error(receipt).into())
            }
            // 用法错误作为 MCP 协议错误返回。
            Err(e) if e.usage => Err(ErrorData::invalid_params(e.message, None)),
            // 桥侧业务失败保留安全文字，以 isError 结果返回。
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e.message)]).into()),
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let service = BgiProvider::default()
        .serve(rmcp::transport::stdio())
        .await?;
    let reason = service.waiting().await?;
    eprintln!("pudding-bgi-provider 已停止：{reason:?}");
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("pudding-bgi-provider 异常退出：{e}");
    }
}
