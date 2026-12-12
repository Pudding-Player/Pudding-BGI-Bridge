//! 通过当前连接取得宿主目录。只返回编排摘要，不对外开放任意文件读取。
use super::{Connection, Failure, arg_str, arg_u64, endpoint, is_success, rejected};
use serde_json::{Map, Value, json};
use std::{fs, path::Path};

pub(super) async fn list(conn: &Connection, args: &Map<String, Value>) -> Result<Value, Failure> {
    let url = endpoint(&conn.base, &["bridge", "v1", "host"], &[])?;
    let (status, host) = conn.send(url, None).await?;
    if !is_success(status) {
        return Err(rejected(conn, "定位配置组", status, host));
    }
    let user = host["userPath"]
        .as_str()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| Failure::business("无法确认当前实例的用户目录"))?;
    let query = arg_str(args, "query")?.unwrap_or_default().to_lowercase();
    let offset = arg_u64(args, "offset")?.unwrap_or(0) as usize;
    let limit = arg_u64(args, "limit")?.unwrap_or(20).clamp(1, 50) as usize;
    let directory = user.join("ScriptGroup");
    tokio::task::spawn_blocking(move || read(&directory, &query, offset, limit))
        .await
        .map_err(|_| Failure::business("无法读取配置组目录"))?
}

fn read(directory: &Path, query: &str, offset: usize, limit: usize) -> Result<Value, Failure> {
    let entries = match fs::read_dir(directory) {
        Ok(items) => items,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"total":0,"items":[]}));
        }
        Err(_) => return Err(Failure::business("无法访问当前实例的配置组目录")),
    };
    let mut items = Vec::new();
    let mut unreadable = 0;
    for result in entries {
        let Ok(entry) = result else {
            unreadable += 1;
            continue;
        };
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("json"))
            || !entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        let Some(group) = entry
            .metadata()
            .ok()
            .filter(|meta| meta.len() <= 8 * 1024 * 1024)
            .and_then(|_| fs::read_to_string(&path).ok())
            .and_then(|text| {
                serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok()
            })
            .filter(|value| value["name"].is_string() && value["projects"].is_array())
        else {
            unreadable += 1;
            continue;
        };
        let name = group["name"].as_str().unwrap_or_default();
        if !name.to_lowercase().contains(query) {
            continue;
        }
        let projects = group["projects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                let mut description = Map::new();
                for field in [
                    "name",
                    "type",
                    "folderName",
                    "index",
                    "status",
                    "enabled",
                    "runNum",
                ] {
                    if let Some(value) = item
                        .get(field)
                        .filter(|value| !value.is_object() && !value.is_array())
                    {
                        description.insert(field.to_owned(), value.clone());
                    }
                }
                description
            })
            .collect::<Vec<_>>();
        items.push(json!({"name":name,"projects":projects}));
    }
    items.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let total = items.len();
    let next = offset.saturating_add(limit);
    Ok(
        json!({"total":total,"unreadable":unreadable,"offset":offset,
              "items":items.into_iter().skip(offset).take(limit).collect::<Vec<_>>(),
              "nextOffset":(next<total).then_some(next)}),
    )
}
