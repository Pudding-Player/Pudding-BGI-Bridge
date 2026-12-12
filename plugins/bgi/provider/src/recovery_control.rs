//! BGI 插件自己的配置恢复，供桌面 control 的 recovery.* 使用；这些工具不进入模型工具表。
//!
//! - 离线部分只运行安装包里的 BgiBridge.Recovery.exe 及随它的库/manifest 文件（含 BgiBridge.dll）。它与桥组件同源，
//!   按桥自己的惯例复制到插件数据下的 recovery\ 再运行：它从自己所在目录读 bridge.config.json 的
//!   userDirectory，这里放上本插件那份配置，使它看到的改动记录与注入 BetterGI 的桥是同一份。
//! - 不读取 BetterGI 的 User/config，不替用户挑选目标或记录，不删除任何历史记录。
//! - 在线部分走桥已有的 bgi.preview_setting_restore / bgi.commit_settings 与 Job 核验；桥不支持、
//!   未连接或没有可信回执时如实说明。
//! - 恢复程序的输出只在解析成 ok/result/error 后进入结果，stderr 丢弃，错误文字不带凭据。
//! - 恢复配置与连接共用同一来源和同一 userDirectory。

use std::{
    collections::HashSet,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use rmcp::{RoleServer, service::RequestContext};
use serde_json::{Map, Value, json};

use super::{
    BgiProvider, CONFIG_FILE, Connection, Failure, arg_str, body_text,
    connection_control::{data_dir, read_settings, user_directory},
    job_state, required,
};

const RECOVERY_EXE: &str = "BgiBridge.Recovery.exe";
/// 恢复程序与它自带的库和 manifest；与原生桥放在同一目录。
const RECOVERY_FILES: [&str; 5] = [
    "BgiBridge.Recovery.exe",
    "BgiBridge.Recovery.dll",
    "BgiBridge.dll",
    "BgiBridge.Recovery.runtimeconfig.json",
    "BgiBridge.Recovery.deps.json",
];
/// 与 runtime\ 同级的固定工作目录。
const RECOVERY_DIR: &str = "recovery";
/// 恢复程序单次运行的上限；超时不算成功。
const HELPER_WAIT: Duration = Duration::from_secs(60);
/// 在线恢复等待桥给出 Job 终态的上限。
const ONLINE_WAIT: Duration = Duration::from_secs(30);
const MAX_ITEMS: usize = 256;
const METHOD_PREVIEW_RESTORE: &str = "bgi.preview_setting_restore";
const METHOD_COMMIT_SETTINGS: &str = "bgi.commit_settings";

fn non_empty(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// 原生桥文件所在的 bridge\：发布布局下与 provider 目录同级，开发布局下与 provider 同目录。
fn source_dir() -> Result<PathBuf, Failure> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .ok_or_else(|| Failure::business("无法定位本程序所在目录。"))?;
    for candidate in [exe_dir.join("bridge"), exe_dir] {
        if RECOVERY_FILES
            .iter()
            .all(|file| candidate.join(file).is_file())
        {
            return Ok(candidate);
        }
    }
    Err(Failure::business(
        "安装不完整，找不到完整的 BetterGI 配置恢复组件。请重新安装 Pudding。",
    ))
}

/// 写入或运行前核对 recovery\ 仍是插件数据目录下的普通目录，不是链接或重解析点。
fn work_dir(data: &Path) -> Result<PathBuf, Failure> {
    let work = data.join(RECOVERY_DIR);
    std::fs::create_dir_all(&work)
        .map_err(|e| Failure::business(format!("无法创建 {RECOVERY_DIR} 目录：{e}")))?;
    let root = std::fs::canonicalize(data)
        .map_err(|e| Failure::business(format!("无法解析插件数据目录：{e}")))?;
    let real = std::fs::canonicalize(&work)
        .map_err(|e| Failure::business(format!("无法解析 {RECOVERY_DIR} 目录：{e}")))?;
    let is_link = std::fs::symlink_metadata(&work)
        .map(|attributes| attributes.file_type().is_symlink())
        .unwrap_or(true);
    if !real.starts_with(&root) || is_link {
        return Err(Failure::business(
            "recovery 目录必须是插件数据目录下的普通目录，已停止 BetterGI 配置恢复。",
        ));
    }
    Ok(work)
}

/// 与连接同一来源的设置原样带给恢复程序；数据根沿用配置里的绝对路径，缺省与连接时一样是
/// 插件数据下的 user\。只写进 recovery\ 里的副本。
fn settings_for(data: &Path) -> Result<Value, Failure> {
    let mut settings = read_settings(data, &source_dir()?)?;
    settings["userDirectory"] = json!(user_directory(&settings, data).to_string_lossy());
    Ok(settings)
}

/// 准备 recovery\ 工作目录并返回它：按明确清单复制恢复组件，再带上本插件的桥配置。
fn prepare(data: &Path) -> Result<PathBuf, Failure> {
    let source = source_dir()?;
    let work = work_dir(data)?;
    for file in RECOVERY_FILES {
        let target = work.join(file);
        let incoming = work.join(format!("{file}.incoming"));
        // 先写临时名再替换，不会留下写了一半的目标文件。目标被占用换不掉时沿用现有文件，
        // 通常是并发的恢复程序正在使用它。
        let replaced = std::fs::copy(source.join(file), &incoming)
            .and_then(|_| std::fs::rename(&incoming, &target));
        if replaced.is_err() {
            let _ = std::fs::remove_file(&incoming);
            if !target.is_file() {
                return Err(Failure::business(format!(
                    "无法准备 BetterGI 配置恢复组件（{file}）。请稍后重试，仍不行请重新安装 Pudding。"
                )));
            }
        }
    }
    let mut text = serde_json::to_string_pretty(&settings_for(data)?)
        .map_err(|e| Failure::business(format!("{CONFIG_FILE} 无法序列化：{e}")))?;
    text.push('\n');
    let config = work.join(CONFIG_FILE);
    let temporary = work.join("bridge.config.incoming.json");
    std::fs::write(&temporary, text)
        .and_then(|_| std::fs::rename(&temporary, &config))
        .map_err(|e| {
            let _ = std::fs::remove_file(&temporary);
            Failure::business(format!("无法写入恢复组件的 {CONFIG_FILE}：{e}"))
        })?;
    Ok(work)
}

#[cfg(windows)]
fn hide_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;

    command.creation_flags(0x08000000);
}

#[cfg(not(windows))]
fn hide_console(_command: &mut Command) {}

/// 运行一次恢复程序并返回它的 result。参数逐个传入，不经 shell；stdout 只认单行 JSON。
async fn run_helper(
    dir: &Path,
    arguments: Vec<String>,
    destructive: bool,
) -> Result<Value, Failure> {
    let mut command = Command::new(dir.join(RECOVERY_EXE));
    command
        .args(arguments)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    hide_console(&mut command);
    let mut child = command.spawn().map_err(|e| {
        Failure::business(format!("无法启动 {RECOVERY_EXE}：{e}")).before_dispatch()
    })?;
    // 单独的线程持续读 stdout：输出撑满管道时恢复程序会卡住退不出来。
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut stdout) = stdout {
            let _ = stdout.read_to_end(&mut bytes);
        }
        bytes
    });
    let child = Arc::new(Mutex::new(child));
    let waiter = Arc::clone(&child);
    let waited = tokio::task::spawn_blocking(move || {
        loop {
            let polled = {
                let mut guard = waiter
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.try_wait()
            };
            match polled {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => break Err(e),
            }
        }
    });
    let status = match tokio::time::timeout(HELPER_WAIT, waited).await {
        Ok(Ok(status)) => status.map_err(|e| {
            Failure::business(format!("无法读取恢复程序退出状态：{e}；结果尚未确认。"))
        })?,
        Ok(Err(e)) => {
            return Err(Failure::business(format!(
                "无法获知恢复程序的状态：{e}；结果未确认，不要重复提交恢复。"
            )));
        }
        Err(_) => {
            if destructive {
                // 恢复写到一半时不打断它，由它自己收尾。
                return Err(Failure::business(
                    "恢复程序超过 60 秒仍在运行，恢复结果未确认；不要重复提交，稍后用 recovery.status 核对。",
                ));
            }
            let stopped = {
                let mut guard = child
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.kill().is_ok() && guard.wait().is_ok()
            };
            let _ = reader.join();
            return Err(Failure::business(if stopped {
                "恢复程序超过 60 秒没有返回，已终止，没有得到结果。"
            } else {
                "恢复程序超过 60 秒没有返回，且未能确认它已停止；请稍后重试。"
            }));
        }
    };
    drop(child);
    let stdout = reader.join().unwrap_or_default();
    decode(&stdout, &status)
}

fn unconfirmed(status: &ExitStatus) -> Failure {
    Failure::business(format!(
        "恢复程序没有给出可识别的结果（退出码 {}），结果未确认；不要重复提交恢复。",
        status
            .code()
            .map(|code| code.to_string())
            .unwrap_or_else(|| "未知".to_string())
    ))
}

fn decode(stdout: &[u8], status: &ExitStatus) -> Result<Value, Failure> {
    let text = String::from_utf8_lossy(stdout);
    let parsed = serde_json::from_str::<Value>(text.trim()).ok().or_else(|| {
        text.lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .and_then(|line| serde_json::from_str::<Value>(line).ok())
    });
    match parsed {
        Some(Value::Object(fields)) => {
            if fields.get("ok") == Some(&Value::Bool(true)) && status.code() == Some(0) {
                return fields
                    .get("result")
                    .cloned()
                    .ok_or_else(|| unconfirmed(status));
            }
            if fields.get("ok") == Some(&Value::Bool(false)) {
                let message = fields
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|message| !message.is_empty())
                    .unwrap_or("配置恢复失败，没有确认结果。");
                return Err(Failure::business(message.to_string()));
            }
            Err(unconfirmed(status))
        }
        _ => Err(unconfirmed(status)),
    }
}

/// 只接受列出的参数名，避免被忽略的参数让人误以为生效。
fn only_keys(args: &Map<String, Value>, tool: &str, keys: &[&str]) -> Result<(), Failure> {
    if args.keys().any(|key| !keys.contains(&key.as_str())) {
        return Err(Failure::usage(format!(
            "{tool} 只接受 {}",
            if keys.is_empty() {
                "无参数".to_string()
            } else {
                keys.join("、")
            }
        )));
    }
    Ok(())
}

fn text(value: &str, key: &str) -> Result<String, Failure> {
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_control) || value.len() > 256 {
        return Err(Failure::usage(format!(
            "参数 {key} 必须是不超过 256 字节的非空标识"
        )));
    }
    Ok(value.to_owned())
}

fn strings(args: &Map<String, Value>, key: &str) -> Result<Vec<String>, Failure> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) if items.len() <= MAX_ITEMS => items
            .iter()
            .map(|item| match item {
                Value::String(value)
                    if !value.is_empty()
                        && !value.chars().any(char::is_control)
                        && value.len() <= 32767 =>
                {
                    Ok(value.clone())
                }
                _ => Err(Failure::usage(format!(
                    "参数 {key} 的每一项必须是非空字符串"
                ))),
            })
            .collect(),
        Some(Value::Array(_)) => Err(Failure::usage(format!("参数 {key} 最多 {MAX_ITEMS} 项"))),
        Some(_) => Err(Failure::usage(format!("参数 {key} 必须是字符串数组"))),
    }
}

async fn helper(arguments: Vec<String>, destructive: bool) -> Result<Value, Failure> {
    let work = data_dir()
        .and_then(|dir| prepare(&dir))
        .map_err(Failure::before_dispatch)?;
    run_helper(&work, arguments, destructive).await
}

/// 列表的展示适配：同一 (configPath, snapshotDigest) 的快照只留首条，hostExecutable 改名
/// statusKey（recovery.status 仍按它查询），恢复留下的记录标 preRestore。
fn adapt_list(mut result: Value) -> Value {
    let Some(records) = result.get_mut("records").and_then(Value::as_array_mut) else {
        return result;
    };
    let mut seen = HashSet::new();
    records.retain_mut(|record| {
        if record.get("kind").and_then(Value::as_str) == Some("snapshot")
            && let (Some(config_path), Some(digest)) = (
                non_empty(&record["configPath"]),
                non_empty(&record["snapshotDigest"]),
            )
            && !seen.insert((config_path.to_owned(), digest.to_owned()))
        {
            return false;
        }
        let Some(fields) = record.as_object_mut() else {
            return true;
        };
        let is_restore = matches!(
            fields.get("operation").and_then(Value::as_str),
            Some("setting-restore" | "offline-restore")
        );
        fields.insert("preRestore".to_string(), json!(is_restore));
        if let Some(host) = fields.remove("hostExecutable") {
            fields.insert("statusKey".to_string(), host);
        }
        true
    });
    result
}

/// 离线恢复参数；currentVersion 是恢复前核对对象未变的字段，只在可应用时给出。
fn offline_arguments(
    result: &Value,
    id: &str,
    version: &str,
    mode: &str,
    paths: &[String],
) -> Option<Value> {
    if result.get("canApply") != Some(&Value::Bool(true)) {
        return None;
    }
    let current = non_empty(&result["currentVersion"])?;
    Some(json!({
        "changeId": id,
        "recordVersion": version,
        "currentVersion": current,
        "mode": mode,
        "paths": paths,
    }))
}

async fn preview(
    provider: &BgiProvider,
    conn: Option<&Connection>,
    args: &Map<String, Value>,
) -> Result<Value, Failure> {
    only_keys(
        args,
        "recovery.preview",
        &["changeId", "recordVersion", "mode", "paths"],
    )?;
    let id = text(
        &required(arg_str(args, "changeId")?, "changeId")?,
        "changeId",
    )?;
    let version = text(
        &required(arg_str(args, "recordVersion")?, "recordVersion")?,
        "recordVersion",
    )?;
    let mode = arg_str(args, "mode")?
        .map(|mode| text(&mode, "mode"))
        .transpose()?
        .unwrap_or_else(|| "fields".to_string());
    let paths = strings(args, "paths")?;
    let mut result = helper(
        vec![
            "preview".to_string(),
            id.clone(),
            version.clone(),
            mode.clone(),
            json!(paths).to_string(),
        ],
        false,
    )
    .await?;
    // 逐项预览且 BetterGI 在运行时，差异和计划由桥在线给出，这里才需要连接。
    if mode != "fields"
        || !result.is_object()
        || result.get("hostRunning") != Some(&Value::Bool(true))
    {
        let arguments = offline_arguments(&result, &id, &version, &mode, &paths);
        if let Some(fields) = result.as_object_mut() {
            fields.insert("online".to_string(), json!(false));
            if let Some(arguments) = arguments {
                fields.insert("restoreArguments".to_string(), arguments);
            }
        }
        return Ok(result);
    }
    let online = match conn {
        None => Err(Failure::business(
            "本插件未连接 BetterGI 桥，无法在线预览逐项恢复；可先连接，或退出 BetterGI 后离线恢复。",
        )),
        Some(conn) => {
            match provider
                .submit(
                    conn,
                    METHOD_PREVIEW_RESTORE,
                    false,
                    json!({ "changeId": id, "recordVersion": version, "paths": paths }),
                )
                .await
            {
                Ok((_, response)) => {
                    match response.get("result").filter(|result| result.is_object()) {
                        Some(result) => Ok(result.clone()),
                        None => Err(Failure::business(
                            "桥的在线预览没有返回结果，当前连接可能还不支持在线恢复。",
                        )),
                    }
                }
                Err(e) => Err(e),
            }
        }
    };
    match online {
        Ok(mut value) => {
            let plan = (value.get("canApply") == Some(&Value::Bool(true)))
                .then(|| non_empty(&value["planId"]).map(str::to_owned))
                .flatten();
            if let Some(fields) = value.as_object_mut() {
                fields.insert("online".to_string(), json!(true));
                if let Some(plan) = plan {
                    fields.insert("restoreArguments".to_string(), json!({ "planId": plan }));
                }
            }
            Ok(value)
        }
        Err(e) => {
            // 离线预览照常返回，只把在线部分标成不可用并说明原因。
            let message = match conn {
                Some(conn) => conn.redact(e.message),
                None => e.message,
            };
            result["canApply"] = json!(false);
            result["reason"] = json!(format!(
                "在线恢复未就绪：{message}。可重新连接 BetterGI，或退出它后离线恢复。"
            ));
            result["online"] = json!(false);
            Ok(result)
        }
    }
}

/// 在线恢复：提交桥的 commit_settings 计划，只认 Job 终态里的核验结果。
async fn restore_online(
    provider: &BgiProvider,
    context: &RequestContext<RoleServer>,
    conn: Option<&Connection>,
    plan: &str,
) -> Result<Value, Failure> {
    let Some(conn) = conn else {
        return Err(Failure::business(
            "本插件未连接 BetterGI 桥，无法在线恢复；可先连接，或退出 BetterGI 后离线恢复。",
        )
        .before_dispatch());
    };
    let (_, accepted) = provider
        .submit_scoped(
            conn,
            METHOD_COMMIT_SETTINGS,
            true,
            json!({ "planId": plan }),
            Some(context),
        )
        .await?;
    // 桥同步返回且自报已核验时按它的契约采信；否则必须有任务 ID 才能等终态。
    if accepted.get("verified") == Some(&Value::Bool(true))
        && accepted["changeId"]
            .as_str()
            .is_some_and(|change| !change.is_empty())
    {
        return Ok(json!({
            "restored": true,
            "online": true,
            "recoveryChangeId": accepted["changeId"],
            "executionGuard": accepted["executionGuard"],
            "result": accepted,
        }));
    }
    let Some(job_id) = accepted
        .get("jobId")
        .and_then(Value::as_str)
        .filter(|job| !job.is_empty())
        .map(str::to_owned)
    else {
        return Err(Failure::business(format!(
            "桥没有给出恢复任务，结果未确认：{}；不要重复提交，请重新预览。",
            conn.redact(body_text(&accepted))
        )));
    };
    let job = match tokio::time::timeout(
        ONLINE_WAIT,
        provider.wait_job(conn, context, &job_id, accepted["instanceId"].as_str()),
    )
    .await
    {
        Ok(Ok(job)) => job,
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            return Err(Failure::business(format!(
                "在线恢复仍在处理，30 秒内没有到终态（任务 {job_id}）；不要重复提交，稍后用 job.get 查询。"
            )));
        }
    };
    let state = job_state(&job).unwrap_or("未知");
    let verification = job["verification"]["status"].as_str().unwrap_or("未报告");
    match state {
        "completed" if verification == "succeeded" => Ok(json!({
            "restored": true,
            "online": true,
            "recoveryChangeId": job["result"]["changeId"],
            "executionGuard": accepted["executionGuard"],
            "jobId": job_id,
            "instanceId": job["instanceId"],
            "state": state,
            "verification": job["verification"],
            "job": job,
        })),
        "failed" => Err(Failure::business(format!(
            "在线恢复失败（任务 {job_id}）：{}；配置可能只恢复了一部分，请重新预览后再试。",
            conn.redact(
                job["error"]
                    .as_str()
                    .unwrap_or("桥没有给出原因")
                    .to_string()
            )
        ))),
        _ => Err(Failure::business(format!(
            "在线恢复结果未确认（任务 {job_id}，状态 {state}，核验 {verification}）；请刷新后核对，不要重复提交。"
        ))),
    }
}

async fn restore(
    provider: &BgiProvider,
    context: &RequestContext<RoleServer>,
    conn: Option<&Connection>,
    args: &Map<String, Value>,
) -> Result<Value, Failure> {
    // 带计划 ID 就走桥的在线恢复；否则由恢复程序离线完成，它自己核对版本。
    if let Some(plan) = arg_str(args, "planId")? {
        only_keys(args, "recovery.restore", &["planId"])?;
        let plan = text(&plan, "planId")?;
        return restore_online(provider, context, conn, &plan).await;
    }
    only_keys(
        args,
        "recovery.restore",
        &[
            "changeId",
            "recordVersion",
            "currentVersion",
            "mode",
            "paths",
        ],
    )?;
    let id = text(
        &required(arg_str(args, "changeId")?, "changeId")?,
        "changeId",
    )?;
    let version = text(
        &required(arg_str(args, "recordVersion")?, "recordVersion")?,
        "recordVersion",
    )?;
    let current = text(
        &required(arg_str(args, "currentVersion")?, "currentVersion")?,
        "currentVersion",
    )?;
    let mode = arg_str(args, "mode")?
        .map(|mode| text(&mode, "mode"))
        .transpose()?
        .unwrap_or_else(|| "full".to_string());
    let paths = strings(args, "paths")?;
    helper(
        vec![
            "restore".to_string(),
            id,
            version,
            current,
            mode,
            json!(paths).to_string(),
        ],
        true,
    )
    .await
}

/// conn 是本插件当前的桥连接；离线部分不依赖它，在线部分没有它就如实说明。
pub(crate) async fn dispatch(
    provider: &BgiProvider,
    context: &RequestContext<RoleServer>,
    conn: Option<Connection>,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value, Failure> {
    let conn = conn.as_ref();
    match name {
        "recovery.list" => {
            only_keys(args, name, &[])?;
            Ok(adapt_list(helper(vec!["list".to_string()], false).await?))
        }
        "recovery.status" => {
            only_keys(args, name, &["targets"])?;
            let targets = strings(args, "targets")?;
            helper(
                vec!["status".to_string(), json!(targets).to_string()],
                false,
            )
            .await
        }
        "recovery.preview" => preview(provider, conn, args).await,
        "recovery.restore" => restore(provider, context, conn, args).await,
        _ => Err(Failure::usage(format!("未知工具：{name}"))),
    }
}
