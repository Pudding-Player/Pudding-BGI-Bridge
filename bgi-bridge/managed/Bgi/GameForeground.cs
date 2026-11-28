using System.Diagnostics;
using System.Runtime.InteropServices;
using BgiBridge.Protocol;

namespace BgiBridge.Bgi;

internal static class GameForeground
{
    private const int Restore = 9;
    private const ushort Alt = 0x12;
    private const uint KeyUp = 2;
    private const uint Keyboard = 1;

    internal static bool HasFocus(long handle)
    {
        var window = (nint)handle;
        if (window == 0 || GetForegroundWindow() != window) return false;
        var info = new GuiThreadInfo { Size = (uint)Marshal.SizeOf<GuiThreadInfo>() };
        return GetGUIThreadInfo(0, ref info)
            && info.Active == window
            && (info.Focus == window || IsChild(window, info.Focus))
            && GetForegroundWindow() == window;
    }

    // 启动尚未挂上截图器时沿用 BetterGI 的游戏窗口发现逻辑。
    internal static long FindGameWindow()
    {
        var handle = Host.GameHandle;
        if (Host.CaptureReady && handle != 0 && IsWindow((nint)handle))
            return handle;
        var control = Reflect.FindType("BetterGenshinImpact.GameTask.SystemControl");
        return control is not null && Reflect.CallStatic(control, "FindGenshinImpactHandle") is nint window
            ? window.ToInt64() : 0;
    }

    internal static async Task<bool> FocusAsync(long handle, CancellationToken cancellation)
    {
        var window = (nint)handle;
        var thread = GetWindowThreadProcessId(window, out var process);
        if (thread == 0) return false;
        var watch = Stopwatch.StartNew();
        var restored = false;
        var sentAlt = false;
        do
        {
            cancellation.ThrowIfCancellationRequested();
            if (GetWindowThreadProcessId(window, out var currentProcess) != thread || currentProcess != process)
                return false;
            if (HasFocus(handle)) return true;
            if (IsIconic(window) && !restored)
            {
                ShowWindowAsync(window, Restore);
                restored = true;
            }
            SetForegroundWindow(window);
            if (!sentAlt && watch.ElapsedMilliseconds >= 300 && GetForegroundWindow() != window
                && (GetAsyncKeyState(Alt) & 0x8000) == 0)
            {
                sentAlt = true;
                var down = new Input { Type = Keyboard, Data = new InputData { Keyboard = new KeyboardInput { VirtualKey = Alt } } };
                var up = down;
                up.Data.Keyboard.Flags = KeyUp;
                if (SendInput(2, [down, up], Marshal.SizeOf<Input>()) == 1)
                    SendInput(1, [up], Marshal.SizeOf<Input>());
                SetForegroundWindow(window);
            }
            if (HasFocus(handle)) return true;
            await Task.Delay(100, cancellation).ConfigureAwait(false);
        } while (watch.Elapsed < TimeSpan.FromSeconds(5));
        return false;
    }

    internal static async Task RequireAsync(long handle, CancellationToken cancellation)
    {
        if (handle == 0 || Host.GameHandle != handle)
            throw BridgeException.GameNotReady("无法确认当前原神窗口，任务未运行。");
        if (!await FocusAsync(handle, cancellation).ConfigureAwait(true)
            || Host.GameHandle != handle || !HasFocus(handle))
            throw BridgeException.GameNotReady("原神窗口未取得前台键盘焦点，任务未运行。");
        cancellation.ThrowIfCancellationRequested();
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct GuiThreadInfo
    {
        public uint Size, Flags;
        public nint Active, Focus, Capture, MenuOwner, MoveSize, Caret;
        public int Left, Top, Right, Bottom;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Input
    {
        public uint Type;
        public InputData Data;
    }

    [StructLayout(LayoutKind.Explicit)]
    private struct InputData
    {
        [FieldOffset(0)] public KeyboardInput Keyboard;
        [FieldOffset(0)] public MouseInput Mouse;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct KeyboardInput
    {
        public ushort VirtualKey, ScanCode;
        public uint Flags, Time;
        public nuint ExtraInfo;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct MouseInput
    {
        public int X, Y;
        public uint Data, Flags, Time;
        public nuint ExtraInfo;
    }

    [DllImport("user32.dll")] private static extern nint GetForegroundWindow();
    [DllImport("user32.dll")] private static extern bool GetGUIThreadInfo(uint threadId, ref GuiThreadInfo info);
    [DllImport("user32.dll")] private static extern bool IsChild(nint parent, nint child);
    [DllImport("user32.dll")] private static extern bool IsWindow(nint window);
    [DllImport("user32.dll")] private static extern bool IsIconic(nint window);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(nint window, out uint processId);
    [DllImport("user32.dll")] private static extern bool ShowWindowAsync(nint window, int command);
    [DllImport("user32.dll")] private static extern bool SetForegroundWindow(nint window);
    [DllImport("user32.dll")] private static extern short GetAsyncKeyState(int key);
    [DllImport("user32.dll")] private static extern uint SendInput(uint count, Input[] inputs, int size);
}
