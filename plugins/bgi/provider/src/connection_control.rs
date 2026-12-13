//! BGI 插件自己的连接管理，供 connection.connect / connection.disconnect / connection.status 使用。
//!
//! 现行约束：
//! - 只有本模块决定如何连接 BGI 自身的桥；不读写 BetterGI 的 User/config 或 ScriptGroup，
//!   不解析任何 BGI 游戏数据。
//! - 配置就是原生桥的 bridge.config.json，字段与 bgi-bridge/managed/BridgeConfig.cs 一致，由本插件
//!   拥有并放在 PUDDING_PLUGIN_DATA_DIR 下；不维护第二套格式，不改 Pudding 根配置。
//! - 自身配置不存在时，起始设置依次取同一安装根内的旧桥配置（安装根\bridge\ 与安装根平铺）、
//!   再取安装包模板；旧文件只读，其中合法的绝对 userDirectory 沿用为数据根。
//! - 自身配置记住用户给出过、或由已认证 /info 与进程映像核实过的 BetterGI.exe，只在用户要求
//!   启动而宿主未运行时复用。
//! - 注入只用安装包内的 BgiBridge.Injector.exe，目标固定为 BetterGI.exe，不引入别的注入手段，
//!   也不调用任意进程。注入器的输出不进 MCP，错误文字不带 token。
//! - 只在用户主动要求启动、宿主未运行且有可用的 BetterGI.exe 时才启动宿主；不扫描目录找安装位置。
//! - 桥加载进 BetterGI 后 DLL 被锁到进程退出，所以按桥自己的惯例把明确清单复制到插件数据下的
//!   runtime\ 再注入；不用系统 Temp。

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};

use super::{CONFIG_FILE, Connection, Failure, arg_bool, arg_str, is_success, rejected};

const CONFIG_TEMPLATE: &str = "bridge.config.example.json";
/// 与原生桥 BridgeConfig.Listen 的缺省值一致。
const DEFAULT_LISTEN: &str = "127.0.0.1:26101";
const PORT_SPAN: u16 = 64;
const HOST_PROCESS: &str = "BetterGI.exe";
const INJECTOR: &str = "BgiBridge.Injector.exe";
/// 注入所需的明确清单：注入器加四个原生桥文件。
const RUNTIME_FILES: [&str; 5] = [
    "BgiBridge.Injector.exe",
    "BgiBridge.Bootstrap.dll",
    "BgiBridge.dll",
    "BgiBridge.runtimeconfig.json",
    "BgiBridge.deps.json",
];
/// 自身配置里记住的 BetterGI.exe；原生桥忽略它。
const HOST_PATH_KEY: &str = "bettergiPath";
/// 旧桥配置的大小上限，超出的不当配置读。
const LEGACY_FILE_LIMIT: usize = 2 * 1024 * 1024;
/// 注入器自身等待加载的上限是 60 秒。
const INJECTOR_WAIT: Duration = Duration::from_secs(65);
const LIST_WAIT: Duration = Duration::from_secs(10);
const HOST_START_WAIT: Duration = Duration::from_secs(30);
const INFO_WAIT: Duration = Duration::from_secs(20);
const INFO_POLL: Duration = Duration::from_millis(300);

pub(crate) fn data_dir() -> Result<PathBuf, Failure> {
    let raw = std::env::var("PUDDING_PLUGIN_DATA_DIR")
        .map_err(|_| Failure::business("未设置插件数据目录，无法连接 BetterGI。"))?;
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(Failure::business(
            "插件数据目录需要使用绝对路径，无法连接 BetterGI。",
        ));
    }
    Ok(path)
}

fn exe_dir() -> Result<PathBuf, Failure> {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .ok_or_else(|| Failure::business("无法定位本程序所在目录。"))
}

/// 原生桥文件所在的 bridge\：发布布局下与 provider 目录同级，开发布局下与 provider 同目录。
fn bridge_dir() -> Result<PathBuf, Failure> {
    let exe_dir = exe_dir()?;
    for candidate in [exe_dir.join("bridge"), exe_dir] {
        if RUNTIME_FILES
            .iter()
            .all(|file| candidate.join(file).is_file())
        {
            return Ok(candidate);
        }
    }
    Err(Failure::business("BetterGI 插件不完整，请重新安装插件。"))
}

/// 读取桥的 /info 并认协议：protocolVersion 为 "1" 且带 instanceId 才算可用的 BetterGI 桥。
async fn live_info(conn: &Connection) -> Result<Value, Failure> {
    let url = super::endpoint(&conn.base, &["bridge", "v1", "info"], &[])?;
    let (status, body) = conn.send(url, None).await?;
    if !is_success(status) {
        return Err(rejected(conn, "读取 BetterGI 连接信息", status, body));
    }
    if body.get("protocolVersion").and_then(Value::as_str) != Some("1")
        || body
            .get("instanceId")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Err(Failure::business(
            "无法确认当前地址上的 BetterGI 实例，请检查连接设置。",
        ));
    }
    Ok(body)
}

fn is_disabled(info: &Value) -> bool {
    info.get("enabled") == Some(&Value::Bool(false))
}

fn supports_control(info: &Value) -> bool {
    info.get("features")
        .and_then(Value::as_array)
        .is_some_and(|features| features.iter().any(|feature| feature == "control"))
}

/// 走原生 POST /bridge/v1/control，并核对回执里的 enabled 与请求一致。
async fn set_enabled(conn: &Connection, info: &Value, enabled: bool) -> Result<(), Failure> {
    if !supports_control(info) {
        return Err(Failure::business(
            "当前插件不支持断开后直接重连，请重启 BetterGI 后再连接。",
        ));
    }
    let url = super::endpoint(&conn.base, &["bridge", "v1", "control"], &[])?;
    let (status, body) = conn.send(url, Some(json!({ "enabled": enabled }))).await?;
    if !is_success(status) {
        return Err(rejected(conn, "切换连接开关", status, body));
    }
    if body.get("enabled") != Some(&Value::Bool(enabled)) {
        return Err(Failure::business(format!(
            "无法确认 BetterGI 的连接状态（{}）。",
            conn.redact(super::body_text(&body))
        )));
    }
    Ok(())
}

pub(crate) async fn status() -> Value {
    let conn = match Connection::load() {
        Ok(conn) => conn,
        Err(reason) => return json!({ "connected": false, "reason": reason }),
    };
    match live_info(&conn.probe()).await {
        Ok(info) if is_disabled(&info) => json!({
            "connected": false,
            "enabled": false,
            "instanceId": info["instanceId"],
            "reason": "已与 BetterGI 断开连接，点击「连接」即可恢复。",
        }),
        Ok(info) => {
            // 只认桥 /info 自己报的顶层字段；缺失或空串就不报，不另行推测。
            let non_empty = |key: &str| {
                info.get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
            };
            json!({
                "connected": true,
                "buildIdentity": non_empty("hostBuildIdentity"),
                "version": non_empty("hostVersion"),
                "endpoint": conn.listen_text(),
                "info": info,
            })
        }
        Err(e) => json!({ "connected": false, "reason": e.message }),
    }
}

pub(crate) async fn disconnect() -> Result<Value, Failure> {
    let conn = match Connection::load() {
        Ok(conn) => conn,
        // 没有配置就没有可断开的连接，如实返回而不是报错。
        Err(reason) => {
            return Ok(json!({ "connected": false, "changed": false, "reason": reason }));
        }
    };
    let info = match live_info(&conn.probe()).await {
        Ok(info) => info,
        Err(e) => {
            return Ok(json!({
                "connected": false,
                "changed": false,
                "reason": format!("BetterGI 未响应（{}）。", e.message),
            }));
        }
    };
    set_enabled(&conn, &info, false).await?;
    Ok(json!({
        "connected": false,
        "changed": true,
        "enabled": false,
        "instanceId": info["instanceId"],
        // 桥仍驻留在 BetterGI 进程里；完全卸下需要退出 BetterGI。
        "note": "已断开连接。",
    }))
}

/// 等待 BetterGI 在关闭请求后自行退出的上限；超时不强制结束。
const CLOSE_WAIT: Duration = Duration::from_secs(15);

/// 通用 closeToolSoftware 的收尾动作：关闭当前已连接的 BetterGI。
///
/// 不接受 PID、路径等任何参数。目标只取自已认证回环桥的 /info：先拿到它自报的 processId，
/// 打开并持有该进程的句柄，核对映像是 BetterGI.exe 且宿主来源为官方，再取一次 /info 确认
/// 实例与 PID 没变，才只给这个 PID 的窗口发 WM_CLOSE，并等到持有的进程句柄退出才报成功。
/// 任何一步无法确认都返回失败，不结束进程，也不碰别的进程。
pub(crate) async fn close_tool(args: &Map<String, Value>) -> Result<Value, Failure> {
    let (closer, instance_id, pid) = prepare_close(args)
        .await
        .map_err(Failure::before_dispatch)?;
    tokio::task::spawn_blocking(move || closer.close())
        .await
        .map_err(|e| Failure::business(format!("关闭 BetterGI 失败：{e}")))??;
    Ok(json!({
        "closed": true,
        "instanceId": instance_id,
        "processId": pid,
        "verification": { "status": "succeeded", "scope": "processExit" },
    }))
}

async fn prepare_close(args: &Map<String, Value>) -> Result<(HostProcess, String, u32), Failure> {
    if !args.is_empty() {
        return Err(Failure::usage(
            "close_tool 不接受参数；它只关闭当前已连接的 BetterGI",
        ));
    }
    let conn = Connection::load().map_err(Failure::business)?;
    let first = live_info(&conn).await?;
    let (instance_id, pid) = close_target(&first)?;
    // 官方来源只认桥在宿主进程内对自身程序集的 SourceLink 证明；别的状态一律视为不可信。
    if first["hostOrigin"]["state"].as_str() != Some("official") {
        return Err(Failure::business(
            "无法确认这个 BetterGI 是官方版本，拒绝关闭；没有发送关闭请求。",
        ));
    }
    let closer = tokio::task::spawn_blocking(move || open_host(pid))
        .await
        .map_err(|e| Failure::business(format!("核对 BetterGI 进程失败：{e}")))??;

    // 句柄已经握住目标；再取一次 /info，确认桥仍报同一个实例、同一个 PID。
    let second = live_info(&conn).await?;
    let (instance_again, pid_again) = close_target(&second)?;
    if instance_again != instance_id
        || pid_again != pid
        || second["hostOrigin"]["state"].as_str() != Some("official")
    {
        return Err(Failure::business(
            "BetterGI 的实例或进程在核对期间发生了变化，没有发送关闭请求；请重试。",
        ));
    }

    Ok((closer, instance_id, pid))
}

/// /info 自报的实例与进程；缺失或无效时不猜。
fn close_target(info: &Value) -> Result<(String, u32), Failure> {
    let instance_id = info
        .get("instanceId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Failure::business("无法确认要关闭的 BetterGI，请手动退出。"))?;
    let pid = info
        .get("processId")
        .and_then(Value::as_u64)
        .filter(|pid| *pid > 0 && *pid <= u64::from(u32::MAX))
        .map(|pid| pid as u32)
        .ok_or_else(|| Failure::business("无法确认要关闭的 BetterGI，请手动退出。"))?;
    Ok((instance_id.to_owned(), pid))
}

/// 已打开并核对过的 BetterGI 进程句柄与它的顶层窗口；句柄随值释放。
/// 窗口以不透明整数保存，用的时候再转回 HWND，这样整个值可以跨 spawn_blocking 传递。
#[cfg(windows)]
struct HostProcess {
    handle: std::os::windows::io::OwnedHandle,
    windows: Vec<isize>,
}

#[cfg(windows)]
fn close_os_error(what: &str) -> Failure {
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(5) {
        return Failure::business(format!(
            "权限不足，无法{what}：请以管理员身份运行 Pudding 桌面端后重试。"
        ));
    }
    Failure::business(format!("{what}失败：{error}"))
}

/// 打开桥自报的进程并核对映像是 BetterGI.exe，返回持有的句柄与映像路径。
/// 句柄由调用方握住：握住期间该 PID 不会被别的进程复用。
#[cfg(windows)]
fn host_image(pid: u32) -> Result<(std::os::windows::io::OwnedHandle, PathBuf), Failure> {
    use std::os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        QueryFullProcessImageNameW,
    };

    // 进程退出后 PID 会被系统复用；句柄一旦打开就固定指向这个进程。
    let opened = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if opened.is_null() {
        return Err(close_os_error("打开 BetterGI 进程"));
    }
    // opened 上面已确认非空，由 OwnedHandle 独占并在 Drop 时关闭。
    let handle = unsafe { OwnedHandle::from_raw_handle(opened) };

    let mut buffer = vec![0u16; 32768];
    // 入参是缓冲区容量，返回时改写为实际写入的字符数。
    let mut length = buffer.len() as u32;
    let queried = unsafe {
        QueryFullProcessImageNameW(handle.as_raw_handle(), 0, buffer.as_mut_ptr(), &mut length)
    };
    if queried == 0 {
        return Err(close_os_error("读取 BetterGI 进程的映像路径"));
    }
    let image = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length as usize]));
    let is_host = image
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(HOST_PROCESS));
    if !is_host {
        return Err(Failure::business(
            "当前连接的程序不是 BetterGI，已取消关闭。",
        ));
    }
    Ok((handle, image))
}

#[cfg(not(windows))]
fn host_image(_pid: u32) -> Result<(PathBuf, PathBuf), Failure> {
    Err(Failure::business("BetterGI 连接目前仅支持 Windows。"))
}

/// 当前已连接的 BetterGI 的映像路径：/info 须自报官方来源，握住该进程句柄核对映像，
/// 期间再取一次 /info 确认实例与 PID 不变；任何一步不成立都不给出路径。
async fn verified_host_path(conn: &Connection, first: &Value) -> Result<PathBuf, Failure> {
    let (instance_id, pid) = close_target(first)?;
    let is_official = |info: &Value| info["hostOrigin"]["state"].as_str() == Some("official");
    if !is_official(first) {
        return Err(Failure::business(
            "这个 BetterGI 不是官方版本，不记它的路径。",
        ));
    }
    let opened = tokio::task::spawn_blocking(move || host_image(pid))
        .await
        .map_err(|e| Failure::business(format!("核对 BetterGI 进程失败：{e}")))??;
    let second = live_info(conn).await?;
    let (instance_again, pid_again) = close_target(&second)?;
    if instance_again != instance_id || pid_again != pid || !is_official(&second) {
        return Err(Failure::business(
            "BetterGI 的实例或进程在核对期间发生了变化，不记它的路径。",
        ));
    }
    Ok(opened.1)
}

/// 写进自身配置的 BetterGI 路径：用户这次给出的优先，其次取当前已连接实例的映像。
async fn host_path_to_remember(
    executable: Option<&Path>,
    conn: &Connection,
    info: &Value,
) -> Option<PathBuf> {
    match executable {
        Some(path) => Some(path.to_path_buf()),
        None => verified_host_path(conn, info).await.ok(),
    }
}

#[cfg(windows)]
fn open_host(pid: u32) -> Result<HostProcess, Failure> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId};

    let (handle, _) = host_image(pid)?;
    // 句柄交给 HostProcess 持有：下面任何一步失败，都随它一起释放。
    let mut host = HostProcess {
        handle,
        windows: Vec::new(),
    };

    struct Collector {
        pid: u32,
        windows: Vec<isize>,
    }
    unsafe extern "system" fn collect(window: HWND, lens: LPARAM) -> i32 {
        let collector = unsafe { &mut *(lens as *mut Collector) };
        let mut owner = 0u32;
        unsafe { GetWindowThreadProcessId(window, &mut owner) };
        if owner == collector.pid {
            collector.windows.push(window as isize);
        }
        1
    }
    let mut collector = Collector {
        pid,
        windows: Vec::new(),
    };
    unsafe { EnumWindows(Some(collect), &mut collector as *mut Collector as LPARAM) };
    host.windows = collector.windows;
    if host.windows.is_empty() {
        return Err(Failure::business(
            "没有找到属于该 BetterGI 进程的窗口，无法请求它关闭；没有发送关闭请求。",
        ));
    }
    Ok(host)
}

#[cfg(windows)]
impl HostProcess {
    /// 只给记下的窗口发 WM_CLOSE，然后等持有的进程句柄报告退出。
    fn close(self) -> Result<(), Failure> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{HWND, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

        const WM_CLOSE: u32 = 0x0010;
        for window in &self.windows {
            unsafe { PostMessageW(*window as HWND, WM_CLOSE, 0, 0) };
        }
        let waited = unsafe {
            WaitForSingleObject(self.handle.as_raw_handle(), CLOSE_WAIT.as_millis() as u32)
        };
        if waited == WAIT_OBJECT_0 {
            return Ok(());
        }
        Err(Failure::business(format!(
            "已请求 BetterGI 关闭，但 {} 秒内没有确认它退出（可能停在确认对话框）；\
             没有强制结束，请手动退出。",
            CLOSE_WAIT.as_secs()
        )))
    }
}

/// 用户给出的 BetterGI 安装目录或 BetterGI.exe；只认明确存在的那一个入口。
fn host_executable(raw: &str) -> Result<PathBuf, Failure> {
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(Failure::usage("请选择 BetterGI 的安装目录。"));
    }
    let is_exe = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(HOST_PROCESS));
    let executable = if is_exe {
        path
    } else {
        path.join(HOST_PROCESS)
    };
    let attributes = std::fs::symlink_metadata(&executable).map_err(|_| {
        Failure::usage(format!(
            "在所选目录未找到 {}，请检查安装位置。",
            HOST_PROCESS
        ))
    })?;
    if !attributes.is_file() || attributes.file_type().is_symlink() {
        return Err(Failure::usage("请重新选择 BetterGI 的安装目录。"));
    }
    Ok(executable)
}

/// 旧版的后台启动开关只作为这个插件的缺省值。限定到同一安装和用户目录，
/// 只反序列化该布尔值，不传递或改写用户配置的其他内容。
pub(crate) fn previous_silent_launch() -> bool {
    #[derive(serde::Deserialize)]
    struct Previous {
        bridge: Option<Startup>,
    }
    #[derive(serde::Deserialize)]
    struct Startup {
        #[serde(rename = "launchSilently")]
        silent: bool,
    }
    fn read() -> Option<bool> {
        let root = legacy_root()?;
        let user = root.join("user");
        let data = data_dir().ok()?;
        let expected = user.join("data/plugins/bgi");
        if data != expected && data.canonicalize().ok()? != expected.canonicalize().ok()? {
            return None;
        }
        let path = user.join("config.json");
        let attr = std::fs::symlink_metadata(&path).ok()?;
        if !attr.is_file()
            || attr.len() > LEGACY_FILE_LIMIT as u64
            || path.canonicalize().ok()? != root.canonicalize().ok()?.join("user/config.json")
        {
            return None;
        }
        let file = std::io::BufReader::new(std::fs::File::open(path).ok()?);
        Some(
            serde_json::from_reader::<_, Previous>(file)
                .ok()?
                .bridge?
                .silent,
        )
    }
    static PREVIOUS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PREVIOUS.get_or_init(|| read().unwrap_or(false))
}

pub(crate) async fn connect(args: &Map<String, Value>) -> Result<Value, Failure> {
    let bettergi_path = arg_str(args, "bettergiPath")?;
    let start_requested = arg_bool(args, "startIfNotRunning")?.unwrap_or(false);
    let silent = arg_bool(args, "launchSilently")?.unwrap_or_else(previous_silent_launch);
    if args.keys().any(|key| {
        !matches!(
            key.as_str(),
            "bettergiPath" | "startIfNotRunning" | "launchSilently"
        )
    }) {
        return Err(Failure::usage("连接选项有误，请更新插件后重试。"));
    }
    let supplied = match &bettergi_path {
        Some(raw) => Some(host_executable(raw)?),
        None => None,
    };

    // 首个显式 connect 才生成本插件数据。
    let data = data_dir()?;
    std::fs::create_dir_all(&data)
        .map_err(|e| Failure::business(format!("无法创建本插件数据目录：{e}")))?;
    let source = bridge_dir()?;
    let mut settings = read_settings(&data, &source)?;
    let executable = supplied.or_else(|| remembered_host(&settings));
    let preferred = settings["listen"]
        .as_str()
        .filter(|listen| !listen.trim().is_empty())
        .unwrap_or(DEFAULT_LISTEN)
        .to_string();
    let mut conn =
        Connection::from_listen(&preferred, current_token(&settings)).map_err(Failure::business)?;
    let user_dir = user_directory(&settings, &data);

    // 桥已经在监听：复用实况，最多把断开的开关重新打开，不重新注入。
    let probe = conn.probe();
    if let Ok(info) = live_info(&probe).await {
        let re_enabled = if is_disabled(&info) {
            set_enabled(&probe, &info, true).await?;
            true
        } else {
            false
        };
        // 握手成立后自身配置必须已经存在，后续 status 与调用都读它。
        let remembered = host_path_to_remember(executable.as_deref(), &conn, &info).await;
        settings["enabled"] = json!(true);
        settings["listen"] = json!(conn.listen_text());
        settings["token"] = json!(conn.token);
        settings["userDirectory"] = json!(user_dir.to_string_lossy());
        if let Some(path) = remembered {
            settings[HOST_PATH_KEY] = json!(path.to_string_lossy());
        }
        write_settings(&data.join(CONFIG_FILE), &settings)?;
        return Ok(json!({
            "connected": true,
            "enabled": true,
            "alreadyRunning": true,
            "reEnabled": re_enabled,
            "listen": conn.listen_text(),
            "instanceId": info["instanceId"],
            "info": info,
        }));
    }

    let port = conn.base.port().unwrap_or_default();
    let mut listen_changed = false;
    if !port_free(port) {
        // 端口被别的程序或旧桥占着：宿主在运行才换端口，否则注入了也监听不上。
        if !start_requested && !host_running(&source, &user_dir).await? {
            return Err(Failure::business(format!(
                "监听端口 {port} 已被占用，且没有检测到正在运行的 BetterGI。\
                 请先启动 BetterGI，或关闭占用该端口的程序后重试。"
            )));
        }
        let listen = allocate_listen(port.saturating_add(1))?;
        conn = Connection::from_listen(&listen, conn.token.clone()).map_err(Failure::business)?;
        listen_changed = true;
    }

    // 默认连接已运行的实例；只有用户主动要求且宿主未运行时才启动它。
    let launched = if start_requested {
        if host_running(&source, &user_dir).await? {
            false
        } else {
            let executable = executable.as_deref().ok_or_else(|| {
                Failure::usage("还没有可用的启动路径。请先打开 BetterGI，再点击“连接”。")
            })?;
            launch_host(executable, &source, &user_dir, silent).await?;
            true
        }
    } else {
        false
    };

    let listen = conn.listen_text();
    settings["enabled"] = json!(true);
    settings["listen"] = json!(listen);
    settings["token"] = json!(conn.token);
    // 桥的日志与改动记录落在 userDirectory 指向的数据根，不写回安装目录。
    settings["userDirectory"] = json!(user_dir.to_string_lossy());
    if let Some(path) = executable.as_deref() {
        settings[HOST_PATH_KEY] = json!(path.to_string_lossy());
    }
    write_settings(&data.join(CONFIG_FILE), &settings)?;

    let runtime = runtime_copy(&source, &data, &settings)?;
    inject(&runtime, &user_dir).await?;

    // 注入器退出只表示加载线程结束；桥是否就绪由 /info 确认。
    let started = Instant::now();
    let info = loop {
        if let Ok(info) = live_info(&conn.probe()).await {
            break Some(info);
        }
        if started.elapsed() >= INFO_WAIT {
            break None;
        }
        tokio::time::sleep(INFO_POLL).await;
    };
    let Some(info) = info else {
        return Err(Failure::business(
            "BetterGI 未响应，请重启 BetterGI 后重新连接。",
        ));
    };
    set_enabled(&conn, &info, true).await?;
    if let Some(path) = host_path_to_remember(executable.as_deref(), &conn, &info).await
        && settings[HOST_PATH_KEY].as_str().map(PathBuf::from) != Some(path.clone())
    {
        settings[HOST_PATH_KEY] = json!(path.to_string_lossy());
        write_settings(&data.join(CONFIG_FILE), &settings)?;
    }
    Ok(json!({
        "connected": true,
        "enabled": true,
        "alreadyRunning": false,
        "launched": launched,
        "listenChanged": listen_changed,
        "listen": listen,
        "instanceId": info["instanceId"],
        "info": info,
    }))
}

fn port_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

fn allocate_listen(start: u16) -> Result<String, Failure> {
    for offset in 0..PORT_SPAN {
        if let Some(port) = start.checked_add(offset)
            && port_free(port)
        {
            return Ok(format!("127.0.0.1:{port}"));
        }
    }
    Err(Failure::business(
        "127.0.0.1 附近的本地端口已被占满。请关掉占用 26101 附近端口的程序后重试。",
    ))
}

/// 起始设置：插件数据里的 bridge.config.json；没有时依次取同一安装根内的旧桥配置，
/// 再取安装包里的模板，都没有就是空对象。
pub(crate) fn read_settings(data: &Path, source: &Path) -> Result<Value, Failure> {
    let own = data.join(CONFIG_FILE);
    if own.is_file() {
        return parse_settings(
            &std::fs::read_to_string(&own)
                .map_err(|_| Failure::business("无法读取 BetterGI 的连接设置，请检查文件权限。"))?,
        );
    }
    for legacy in legacy_configs() {
        // 旧文件读不了、过大或损坏时当作没有，仍按模板和缺省值开始。
        let raw = std::fs::read(&legacy)
            .ok()
            .filter(|bytes| bytes.len() <= LEGACY_FILE_LIMIT)
            .and_then(|bytes| String::from_utf8(bytes).ok());
        if let Some(raw) = raw
            && let Ok(settings) = parse_settings(&raw)
        {
            return Ok(settings);
        }
    }
    let template = source.join(CONFIG_TEMPLATE);
    if template.is_file() {
        return parse_settings(
            &std::fs::read_to_string(&template)
                .map_err(|_| Failure::business("无法读取插件的默认设置，请重新安装插件。"))?,
        );
    }
    Ok(json!({}))
}

fn parse_settings(raw: &str) -> Result<Value, Failure> {
    let mut value: Value = serde_json::from_str(raw)
        .map_err(|_| Failure::business("BetterGI 的连接设置已损坏，请检查设置后重新连接。"))?;
    if !value.is_object() {
        return Err(Failure::business(
            "BetterGI 的连接设置无效，请检查设置后重新连接。",
        ));
    }
    // 说明键不带回写到数据目录。
    value
        .as_object_mut()
        .expect("上面已确认是对象")
        .retain(|key, _| !key.starts_with("//"));
    Ok(value)
}

/// 本插件所在的 <安装根>\plugins\bgi\；其他布局里没有已知的旧桥配置。
fn legacy_root() -> Option<PathBuf> {
    let exe_dir = exe_dir().ok()?;
    let is_layout = exe_dir.file_name()?.to_str()?.eq_ignore_ascii_case("bgi")
        && exe_dir
            .parent()?
            .file_name()?
            .to_str()?
            .eq_ignore_ascii_case("plugins");
    if !is_layout {
        return None;
    }
    Some(exe_dir.parent()?.parent()?.to_path_buf())
}

/// 安装根内两个已知位置的旧桥配置，先 bridge\ 后平铺：只认普通文件、
/// 解析后仍直接位于安装根内对应目录的文件。
fn legacy_configs() -> Vec<PathBuf> {
    let Some(root) = legacy_root() else {
        return Vec::new();
    };
    let Ok(real_root) = std::fs::canonicalize(&root) else {
        return Vec::new();
    };
    [
        root.join("bridge").join(CONFIG_FILE),
        root.join(CONFIG_FILE),
    ]
    .into_iter()
    .filter(|path| {
        let ordinary = std::fs::symlink_metadata(path)
            .is_ok_and(|attributes| attributes.is_file() && !attributes.file_type().is_symlink());
        let parent = path
            .parent()
            .and_then(|parent| std::fs::canonicalize(parent).ok());
        let inside = match (parent, std::fs::canonicalize(path).ok()) {
            (Some(parent), Some(real)) => {
                parent.starts_with(&real_root) && real.parent() == Some(parent.as_path())
            }
            _ => false,
        };
        ordinary && inside
    })
    .collect()
}

/// 数据根：沿用配置里的绝对 userDirectory，否则是插件数据下的 user\。
pub(crate) fn user_directory(settings: &Value, data: &Path) -> PathBuf {
    settings["userDirectory"]
        .as_str()
        .map(str::trim)
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| data.join("user"))
}

/// 自身配置里记住的 BetterGI.exe：仍在且是普通文件才可复用。
fn remembered_host(settings: &Value) -> Option<PathBuf> {
    host_executable(settings[HOST_PATH_KEY].as_str()?).ok()
}

/// 复用非空 token，缺则生成。
fn current_token(settings: &Value) -> Option<String> {
    Some(
        settings["token"]
            .as_str()
            .filter(|token| !token.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "{}{}",
                    uuid::Uuid::new_v4().simple(),
                    uuid::Uuid::new_v4().simple()
                )
            }),
    )
}

fn write_settings(path: &Path, settings: &Value) -> Result<(), Failure> {
    let mut text = serde_json::to_string_pretty(settings)
        .map_err(|_| Failure::business("无法保存 BetterGI 的连接设置。"))?;
    text.push('\n');
    let temporary = path.with_extension("json.tmp");
    let write = (|| -> std::io::Result<()> {
        std::fs::write(&temporary, text)?;
        std::fs::rename(&temporary, path)
    })();
    if let Err(e) = write {
        let _ = std::fs::remove_file(&temporary);
        return Err(Failure::business(format!("无法保存连接设置：{e}")));
    }
    Ok(())
}

/// 写入或清理前核对 runtime\ 仍是插件数据目录下的普通目录，不是链接或重解析点。
fn runtime_dir(data: &Path) -> Result<PathBuf, Failure> {
    let runtime = data.join("runtime");
    std::fs::create_dir_all(&runtime)
        .map_err(|e| Failure::business(format!("无法创建 runtime 目录：{e}")))?;
    let root = std::fs::canonicalize(data)
        .map_err(|e| Failure::business(format!("无法解析插件数据目录：{e}")))?;
    let real = std::fs::canonicalize(&runtime)
        .map_err(|e| Failure::business(format!("无法解析 runtime 目录：{e}")))?;
    let is_link = std::fs::symlink_metadata(&runtime)
        .map(|attributes| attributes.file_type().is_symlink())
        .unwrap_or(true);
    if !real.starts_with(&root) || is_link {
        return Err(Failure::business(
            "runtime 目录必须是插件数据目录下的普通目录，已停止准备 BetterGI 连接。",
        ));
    }
    Ok(runtime)
}

fn mix(mut hash: u64, bytes: &[u8]) -> u64 {
    // FNV-1a：只为区分不同版本的桥文件，不作安全用途。
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn fingerprint_name(source: &Path) -> Result<String, Failure> {
    let mut hash = 0xcbf29ce484222325u64;
    for file in RUNTIME_FILES {
        hash = mix(hash, file.as_bytes());
        let bytes = std::fs::read(source.join(file))
            .map_err(|e| Failure::business(format!("无法读取 BetterGI 插件文件 {file}：{e}")))?;
        hash = mix(hash, &bytes);
    }
    Ok(format!("{hash:016x}"))
}

fn is_fingerprint(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// 注入用的工作副本：runtime/<内容指纹>/，按明确清单复制，再带上最新的桥配置。
fn runtime_copy(source: &Path, data: &Path, settings: &Value) -> Result<PathBuf, Failure> {
    let runtime = runtime_dir(data)?;
    let target = runtime.join(fingerprint_name(source)?);
    let complete = |dir: &Path| RUNTIME_FILES.iter().all(|file| dir.join(file).is_file());
    if !complete(&target) {
        let staging = runtime.join(format!(".staging-{}", std::process::id()));
        let prepared = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(&staging)?;
            for file in RUNTIME_FILES {
                std::fs::copy(source.join(file), staging.join(file))?;
            }
            std::fs::rename(&staging, &target)
        })();
        if let Err(e) = prepared {
            // 撞上并发建好的同指纹副本就用现成的；别的失败才是真失败。
            let _ = std::fs::remove_dir_all(&staging);
            if !complete(&target) {
                return Err(Failure::business(format!(
                    "无法准备 BetterGI 连接的工作副本：{e}"
                )));
            }
        }
    }
    // 配置不参与指纹：token 与监听地址每次注入都带最新的。
    let mut text = serde_json::to_string_pretty(settings).unwrap_or_default();
    text.push('\n');
    std::fs::write(target.join(CONFIG_FILE), text)
        .map_err(|e| Failure::business(format!("无法写入工作副本的 {CONFIG_FILE}：{e}")))?;
    // 清掉不再使用的旧指纹副本；仍被 BetterGI 加载的删不掉，下次再清。
    if let Ok(entries) = std::fs::read_dir(&runtime) {
        for entry in entries.flatten() {
            let path = entry.path();
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if path == target || !is_fingerprint(name) {
                continue;
            }
            let is_link = std::fs::symlink_metadata(&path)
                .map(|attributes| attributes.file_type().is_symlink())
                .unwrap_or(true);
            if !is_link {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
    Ok(target)
}

/// 运行安装包内的注入器，返回退出码与它列出的目标进程行数；输出不外传。
#[cfg(windows)]
async fn run_injector(
    dir: &Path,
    user_dir: &Path,
    list_only: bool,
) -> Result<(Option<i32>, usize), Failure> {
    use std::os::windows::process::CommandExt;

    let mut command = std::process::Command::new(dir.join(INJECTOR));
    command
        .arg("--process")
        .arg(HOST_PROCESS)
        .arg("--bridge")
        .arg(dir)
        .arg("--user")
        .arg(user_dir);
    if list_only {
        command.arg("--list");
    }
    command
        .current_dir(dir)
        .creation_flags(0x08000000)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|_| Failure::business("无法启动 BetterGI 插件，请检查插件是否完整。"))?;
    let limit = if list_only { LIST_WAIT } else { INJECTOR_WAIT };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Failure::business(format!("无法确认连接状态：{e}")));
            }
        }
        if started.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| Failure::business(format!("无法确认连接结果：{e}")))?;
    let output_exited = output.status.code();
    // 列表行形如 "  PID 1234  [已提权]"：只认行首的 ASCII 部分，不依赖控制台代码页。
    let listed = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.trim_start().starts_with("PID "))
        .count();
    Ok((output_exited, listed))
}

#[cfg(not(windows))]
async fn run_injector(
    _dir: &Path,
    _user_dir: &Path,
    _list_only: bool,
) -> Result<(Option<i32>, usize), Failure> {
    Err(Failure::business("BetterGI 连接目前仅支持 Windows。"))
}

/// BetterGI.exe 是否在运行：只用注入器自带的 --list（不注入）。
async fn host_running(source: &Path, user_dir: &Path) -> Result<bool, Failure> {
    let (code, listed) = run_injector(source, user_dir, true).await?;
    match code {
        Some(0) => Ok(listed > 0),
        Some(_) => Err(Failure::business(
            "无法确认 BetterGI 是否在运行，请稍后重试。",
        )),
        None => Err(Failure::business("检测 BetterGI 进程超时，请稍后重试。")),
    }
}

/// 仅设置本次新窗口的初始显示方式，不接触用户已有的窗口。
fn start_application(executable: &Path, directory: &Path, silent: bool) -> std::io::Result<()> {
    #[cfg(windows)]
    if silent {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::Threading::{
                CreateProcessW, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW,
            },
            UI::WindowsAndMessaging::SW_HIDE,
        };
        let exe: Vec<_> = executable.as_os_str().encode_wide().chain([0]).collect();
        let dir: Vec<_> = directory.as_os_str().encode_wide().chain([0]).collect();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: SW_HIDE as u16,
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        // 启动路径在连接前已校验。不给子进程传递命令行、可继承句柄或插件的标准流。
        unsafe {
            if CreateProcessW(
                exe.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                0,
                std::ptr::null(),
                dir.as_ptr(),
                &startup,
                &mut process,
            ) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            CloseHandle(process.hThread);
            CloseHandle(process.hProcess);
        }
        return Ok(());
    }
    #[cfg(not(windows))]
    let _ = silent;
    std::process::Command::new(executable)
        .current_dir(directory)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// 显式启动用户给出的 BetterGI.exe，并等它的进程出现。
async fn launch_host(
    executable: &Path,
    source: &Path,
    user_dir: &Path,
    silent: bool,
) -> Result<(), Failure> {
    let directory = executable
        .parent()
        .ok_or_else(|| Failure::usage("BetterGI 安装位置无效，请重新选择。"))?;
    start_application(executable, directory, silent)
        .map_err(|e| Failure::business(format!("启动 BetterGI 失败：{e}")))?;
    let started = Instant::now();
    while !host_running(source, user_dir).await? {
        if started.elapsed() >= HOST_START_WAIT {
            return Err(Failure::business(
                "已尝试启动 BetterGI，但 30 秒内没有检测到它的进程。请手动启动后重试。",
            ));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

/// 用工作副本里的注入器连接正在运行的 BetterGI；退出码按注入器自己的定义转成提示。
async fn inject(dir: &Path, user_dir: &Path) -> Result<(), Failure> {
    let (code, _) = run_injector(dir, user_dir, false).await?;
    match code {
        Some(0) => Ok(()),
        None => Err(Failure::business("连接超时，请重启 BetterGI 后再试。")),
        Some(code) => Err(Failure::business(match code {
            1 => "连接设置无效，请更新 BetterGI 插件后重试。",
            2 => "需要管理员权限才能连接：请以管理员身份运行 Pudding 桌面端。",
            3 | 4 => "BetterGI 插件不完整，请重新安装插件。",
            5 => "请先打开 BetterGI，并确保只打开了一个窗口。",
            6..=9 => "无法连接 BetterGI，请以管理员身份运行 Pudding 后重试。",
            10 => "连接超时。请重启 BetterGI 后再试。",
            11 => "BetterGI 没有响应，请重启 BetterGI 后再连接。",
            12 => "请使用 64 位的 BetterGI。",
            _ => "没能连上 BetterGI。请确认 BetterGI 已启动，然后重试。",
        })),
    }
}
