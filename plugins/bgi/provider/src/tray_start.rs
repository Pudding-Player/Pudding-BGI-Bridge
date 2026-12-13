//! 仅处理本次由插件启动的 BetterGI 主窗口。首次收起后立即结束，托盘操作交还给软件。
use std::{
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        CreateEventW, CreateProcessW, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW,
        WaitForInputIdle, WaitForSingleObject,
    },
    UI::WindowsAndMessaging::{
        EnumThreadWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetForegroundWindow,
        GetWindow, GetWindowLongW, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible,
        SW_HIDE, SetForegroundWindow, ShowWindowAsync, WS_EX_TOOLWINDOW, WS_MINIMIZEBOX,
    },
};

pub(super) fn start(executable: &Path, directory: &Path) -> io::Result<OwnedHandle> {
    let exe: Vec<_> = executable.as_os_str().encode_wide().chain([0]).collect();
    let dir: Vec<_> = directory.as_os_str().encode_wide().chain([0]).collect();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_HIDE as u16,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    let mut previous = unsafe { GetForegroundWindow() };
    // 不继承插件的句柄或标准流。保留新进程和主线程的句柄，避免在启动过程中误认其他实例。
    let (child, _thread) = unsafe {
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
            return Err(io::Error::last_os_error());
        }
        (
            OwnedHandle::from_raw_handle(process.hProcess),
            OwnedHandle::from_raw_handle(process.hThread),
        )
    };

    // 本次启动意愿交给同一会话、同一新进程的 WPF 主窗口消费。连接完成或失败即释放，
    // 不写入配置，也不在以后连接已运行实例时重新发送。
    let name: Vec<_> = format!(r"Local\Pudding.BetterGI.TrayStart.{}", process.dwProcessId)
        .encode_utf16()
        .chain([0])
        .collect();
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 1, name.as_ptr()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    let request = unsafe { OwnedHandle::from_raw_handle(event) };

    // 先尽快收起首次显示的窗口。最终状态由 WPF 在启动完成时确认。
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut hidden_since = None;
    while Instant::now() < deadline {
        match unsafe { WaitForSingleObject(child.as_raw_handle(), 10) } {
            WAIT_OBJECT_0 => return Err(io::Error::other("BetterGI 在启动期间退出了。")),
            WAIT_TIMEOUT => {}
            _ => return Err(io::Error::last_os_error()),
        }
        let active = unsafe { GetForegroundWindow() };
        if !active.is_null() && window_process(active) != process.dwProcessId {
            previous = active;
        }
        let mut window: HWND = std::ptr::null_mut();
        unsafe {
            EnumThreadWindows(
                process.dwThreadId,
                Some(find_main),
                (&mut window as *mut HWND) as LPARAM,
            );
        }
        if window.is_null() || window_process(window) != process.dwProcessId {
            hidden_since = None;
            continue;
        }
        if unsafe { IsWindowVisible(window) } == 0 {
            // 已按启动参数保持隐藏时，不能把用户稍后的第一次托盘操作误当作启动弹窗。
            let first = hidden_since.get_or_insert_with(Instant::now);
            if first.elapsed() >= Duration::from_millis(250)
                && unsafe { WaitForInputIdle(child.as_raw_handle(), 0) } == WAIT_OBJECT_0
                && unsafe { IsWindowVisible(window) } == 0
            {
                return Ok(request);
            }
            continue;
        }
        if unsafe { ShowWindowAsync(window, SW_HIDE) } == 0 {
            break;
        }
        if !previous.is_null() && unsafe { GetForegroundWindow() } == window {
            unsafe { SetForegroundWindow(previous) };
        }
        let hide_deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < hide_deadline {
            if unsafe { IsWindowVisible(window) } == 0 {
                return Ok(request);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        break;
    }
    // 首窗可能由其他 UI 线程创建，仍让 WPF 按实际 MainWindow 完成本次请求。
    Ok(request)
}

fn window_process(window: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    pid
}

// 主窗是带标题和最小化按钮的无属主 WPF 窗口。跳过托盘辅助窗口、弹窗和工具窗口。
unsafe extern "system" fn find_main(hwnd: HWND, output: LPARAM) -> i32 {
    if unsafe {
        !GetWindow(hwnd, GW_OWNER).is_null()
            || GetWindowTextLengthW(hwnd) == 0
            || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0
            || GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_MINIMIZEBOX == 0
    } {
        return 1;
    }
    let mut class = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
    if len > 0 && String::from_utf16_lossy(&class[..len as usize]).starts_with("HwndWrapper[") {
        unsafe { *(output as *mut HWND) = hwnd };
        return 0;
    }
    1
}
