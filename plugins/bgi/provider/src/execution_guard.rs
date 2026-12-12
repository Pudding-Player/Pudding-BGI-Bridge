//! 同轮去重只比较宿主在 MCP 元数据中回送的本插件回执，不从模型参数取历史。
//! 指纹只在同一版本的一轮请求内比较，不用作授权或跨版本的持久标识。
use super::{Failure, METHOD_EXIT_GAME, METHOD_RUN_SCRIPT_GROUPS};
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};

fn fingerprint(method: &str, target: &Value) -> String {
    let mut hasher = DefaultHasher::new();
    (method, target).hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

pub(super) fn method_read(id: &str, args: &Value) -> String {
    fingerprint("api.read", &json!([id.to_ascii_lowercase(), args]))
}

/// A capability name is not a method ID. Recognize only the catalog's own
/// declared names. No request is dispatched here.
pub(super) fn catalog_input(id: &str, args: &Value) -> Option<String> {
    const MANIFEST: &str = include_str!("../../.pudding-plugin/manifest.json");
    let manifest: Value = serde_json::from_str(MANIFEST).ok()?;
    let name = "api.search";
    let canonical = format!("plugin.{}.{name}", manifest["id"].as_str()?);
    let alias = manifest["entry"]["toolAliases"][name].as_str();
    if id == name || alias == Some(id) || id == canonical {
        catalog_read(args)
    } else {
        None
    }
}

/// 目录查询的数量上限不改变目标。保留查询词、分组、起点和其他所有参数。
pub(super) fn catalog_read(args: &Value) -> Option<String> {
    let mut target = args.as_object()?.clone();
    if target
        .remove("limit")
        .is_some_and(|limit| limit.as_u64().is_none())
        || !["query", "group"].iter().any(|k| {
            target
                .get(*k)
                .and_then(Value::as_str)
                .is_some_and(|v| !v.trim().is_empty())
        })
    {
        return None;
    }
    Some(fingerprint("api.search", &Value::Object(target)))
}

fn identity(id: &str, args: &Value) -> Value {
    let id = id.to_ascii_lowercase();
    let id = id.as_str();
    let normalize = |name: &Value| json!(name.as_str().map(|s| s.trim().to_uppercase()));
    let group = |name: &Value| fingerprint("group", &normalize(name));
    let key = match id {
        "bgi.run_script_group" | METHOD_RUN_SCRIPT_GROUPS => {
            // 单组、批量和专用工具共享目标。保留本次计划中的顺序和重复次数，
            // 但不允许把上次已派发的计划拆成单组、改等待方式或加收尾选项重跑。
            let groups: Vec<_> = if id == METHOD_RUN_SCRIPT_GROUPS {
                args["groupNames"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(group)
                    .collect()
            } else {
                vec![group(&args["groupName"])]
            };
            let key = fingerprint(METHOD_RUN_SCRIPT_GROUPS, &json!(groups));
            return json!({"key":key, "groups":groups, "gameClosed":false});
        }
        "bgi.run_one_dragon" => fingerprint(id, &normalize(&args["configName"])),
        "bgi.set_setting" => fingerprint(id, &json!([args["path"], args["value"]])),
        "job.cancel" => fingerprint(id, &args["jobId"]),
        _ => fingerprint(id, args),
    };
    json!({"key":key,"gameClosed":false})
}

pub(super) fn prepare(
    id: &str,
    args: &Value,
    requires_execution: bool,
    meta: Option<&Value>,
) -> Result<Value, Failure> {
    let current = identity(id, args);
    let previous = meta.and_then(|scope| scope["previous"].as_array());
    for entry in previous.into_iter().flatten() {
        if !matches!(
            entry["outcome"].as_str(),
            Some("verifiedSucceeded" | "verifiedFailed" | "completed")
        ) {
            continue;
        }
        let prior = &entry["guard"];
        let reference = entry["jobId"]
            .as_str()
            .map(|s| format!("（作业 {s}）"))
            .unwrap_or_default();
        if requires_execution
            && entry["outcome"] == "verifiedSucceeded"
            && prior["gameClosed"] == true
        {
            return Err(Failure::business(format!(
                "本轮已核验游戏退出{reference}，未重新启动或提交游戏操作。只能读取结果或调整配置。"
            ))
            .before_dispatch());
        }
        let repeats_group = current["groups"]
            .as_array()
            .zip(prior["groups"].as_array())
            .is_some_and(|(new, old)| new.iter().any(|item| old.contains(item)));
        if prior["key"] == current["key"]
            || prior["resolvedKey"] == current["key"]
            || prior["selectedKey"] == current["key"]
            || repeats_group
        {
            return Err(Failure::business(format!(
                "本轮同一操作已有回执{reference}，未重复派发。请依据原回执核对结果。"
            ))
            .before_dispatch());
        }
    }
    Ok(current)
}

pub(super) fn attach(job: &mut Value, id: &str, submitted: &Value) {
    let id = id.to_ascii_lowercase();
    let id = id.as_str();
    let mut guard = submitted.clone();
    let result = &job["result"];
    if id == "bgi.run_one_dragon" && result["configName"].is_string() {
        guard["resolvedKey"] = identity(id, result)["key"].clone();
        // 显式选中配置后，省略配置名也会运行这个目标。
        guard["selectedKey"] = identity(id, &json!({}))["key"].clone();
    }
    // 只有等待整份计划时，桥才会把退出进程的核验合并进 schedulerProgress。
    // 交接时即使请求过 closeGameAfter，也没有游戏已关闭的证据。
    let closed = match id {
        METHOD_EXIT_GAME => {
            result["closed"] == true && result["verificationScope"] == "processExit"
        }
        METHOD_RUN_SCRIPT_GROUPS => {
            result["closeGameAfter"] == true
                && result["executionMode"] == "completion"
                && result["verificationScope"] == "schedulerProgress"
                && result["verification"]["status"] == "succeeded"
                && result["manualStop"] == false
                && result["closeGame"].as_str().is_some_and(|s| !s.is_empty())
        }
        _ => false,
    };
    guard["gameClosed"] = json!(
        closed
            && result["verified"] == true
            && job["state"] == "completed"
            && job["verification"]["status"] == "succeeded"
            && job["verification"]["scope"] != "launch"
            && job["termination"] != "unconfirmed"
    );
    job["executionGuard"] = guard;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::can_prepare;

    #[test]
    fn corrected_reads_keep_the_same_target() {
        let query = json!({"query":"alpha","group":"resources"});
        let key = catalog_read(&query).unwrap();
        assert_eq!(catalog_input("api.search", &query), Some(key.clone()));
        assert_eq!(catalog_input("other.search", &query), None);
        assert_eq!(
            catalog_read(&json!({"query":"alpha","group":"resources","limit":4})),
            Some(key.clone())
        );
        for other in [
            json!({"query":"beta","group":"resources"}),
            json!({"query":"alpha","group":"files"}),
            json!({"query":"alpha","group":"resources","offset":1}),
        ] {
            assert_ne!(catalog_read(&other).unwrap(), key);
        }
        assert_ne!(method_read("list", &query), key);
        assert_ne!(
            method_read("list", &query),
            method_read("list", &json!({"query":"beta"}))
        );
    }

    fn previous(guard: &Value, outcome: &str) -> Value {
        json!({"previous":[{"jobId":"original","guard":guard,"outcome":outcome}]})
    }

    #[test]
    fn same_targets_are_blocked_across_endpoints_and_execution_modes() {
        let single = json!({"groupName":" Walk ", "waitForCompletion":false});
        let plan = json!({"groupNames":["walk"],"waitForCompletion":true,"closeGameAfter":true});
        let guard = identity("bgi.run_script_group", &single);
        assert_eq!(guard, identity(METHOD_RUN_SCRIPT_GROUPS, &plan));
        assert!(!guard.to_string().contains("Walk"));
        for outcome in ["verifiedSucceeded", "verifiedFailed", "completed"] {
            let scope = previous(&guard, outcome);
            let error = prepare(METHOD_RUN_SCRIPT_GROUPS, &plan, true, Some(&scope)).unwrap_err();
            assert!(error.not_submitted && error.message.contains("original"));
        }
        assert!(prepare(METHOD_RUN_SCRIPT_GROUPS, &plan, true, None).is_ok());
        assert!(
            prepare(
                METHOD_RUN_SCRIPT_GROUPS,
                &plan,
                true,
                Some(&previous(&guard, "notSubmitted"))
            )
            .is_ok()
        );
    }

    #[test]
    fn an_ordered_plan_can_repeat_targets_but_cannot_be_replayed_in_parts() {
        let plan = json!({"groupNames":["walk","fish","walk"]});
        let guard = identity(METHOD_RUN_SCRIPT_GROUPS, &plan);
        assert_eq!(guard["groups"].as_array().unwrap().len(), 3);
        assert_ne!(
            guard["key"],
            identity(
                METHOD_RUN_SCRIPT_GROUPS,
                &json!({"groupNames":["walk","fish"]})
            )["key"]
        );
        let scope = previous(&guard, "verifiedSucceeded");
        assert!(
            prepare(
                "BGI.run_script_group",
                &json!({"groupName":"Fish"}),
                true,
                Some(&scope)
            )
            .is_err()
        );
        assert!(
            prepare(
                "bgi.run_script_group",
                &json!({"groupName":"Swim"}),
                true,
                Some(&scope)
            )
            .is_ok()
        );
    }

    #[test]
    fn verified_exit_blocks_game_writes_and_launch_but_permits_settings() {
        let mut exit = json!({
            "state":"completed","verification":{"status":"succeeded","scope":"processExit"},
            "result":{"closed":true,"verified":true,"verificationScope":"processExit"}
        });
        attach(
            &mut exit,
            METHOD_EXIT_GAME,
            &identity(METHOD_EXIT_GAME, &json!({})),
        );
        let scope = previous(&exit["executionGuard"], "verifiedSucceeded");
        for (id, desc, allowed) in [
            ("bgi.start_game", json!({"effect":"hostCommand"}), false),
            ("bgi.run_one_dragon", json!({"effect":"gameWrite"}), false),
            (
                "bgi.set_game_resolution",
                json!({"effect":"hostCommand","allowedDuringPreparation":true}),
                true,
            ),
            (
                "bgi.commit_settings",
                json!({"effect":"configurationWrite"}),
                true,
            ),
        ] {
            assert_eq!(
                prepare(id, &json!({}), !can_prepare(&desc), Some(&scope)).is_ok(),
                allowed
            );
        }
        let unsuccessful = previous(&exit["executionGuard"], "verifiedFailed");
        assert!(prepare("bgi.start_game", &json!({}), true, Some(&unsuccessful)).is_ok());
    }

    #[test]
    fn plan_exit_requires_a_verified_completion() {
        let plan = json!({"groupNames":["walk"],"closeGameAfter":true});
        let guard = identity(METHOD_RUN_SCRIPT_GROUPS, &plan);
        let job = json!({
            "state":"completed","verification":{"status":"succeeded","scope":"schedulerProgress"},
            "result":{"executionMode":"completion","verified":true,"verificationScope":"schedulerProgress",
                "closeGameAfter":true,"closeGame":"退出已核验","manualStop":false,"verification":{"status":"succeeded"}}
        });
        let mut complete = job.clone();
        attach(&mut complete, METHOD_RUN_SCRIPT_GROUPS, &guard);
        assert_eq!(complete["executionGuard"]["gameClosed"], true);
        for (path, value) in [
            ("/state", json!("failed")),
            ("/verification/status", json!("unknown")),
            ("/result/executionMode", json!("launch")),
            ("/result/closeGame", Value::Null),
            ("/result/verification/status", json!("failed")),
            ("/result/manualStop", json!(true)),
        ] {
            let mut incomplete = job.clone();
            *incomplete.pointer_mut(path).unwrap() = value;
            attach(&mut incomplete, METHOD_RUN_SCRIPT_GROUPS, &guard);
            assert_eq!(incomplete["executionGuard"]["gameClosed"], false);
            assert_eq!(incomplete["executionGuard"]["key"], guard["key"]);
        }
    }

    #[test]
    fn selected_configuration_and_setting_values_define_targets() {
        let id = "bgi.run_one_dragon";
        let mut job = json!({"result":{"configName":"Morning"}});
        attach(&mut job, id, &identity(id, &json!({})));
        let scope = previous(&job["executionGuard"], "completed");
        assert!(
            prepare(
                id,
                &json!({"configName":"morning","waitForCompletion":true}),
                true,
                Some(&scope)
            )
            .is_err()
        );
        assert!(prepare(id, &json!({"configName":"Evening"}), true, Some(&scope)).is_ok());
        let setting = "bgi.set_setting";
        let guard = identity(
            setting,
            &json!({"path":"quality","value":1,"expectedVersion":"a"}),
        );
        let scope = previous(&guard, "verifiedSucceeded");
        for value in [1, 2] {
            let args = json!({"path":"quality","value":value,"expectedVersion":"b"});
            assert_eq!(
                prepare(setting, &args, false, Some(&scope)).is_ok(),
                value != 1
            );
        }
    }
}
