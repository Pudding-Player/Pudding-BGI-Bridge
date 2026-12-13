using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Windows;
using System.Windows.Interop;
using System.Windows.Threading;

namespace BgiBridge.Bgi;

/// <summary>只消费 Pudding 为这次新启动的进程发出的托盘请求。</summary>
public static class StartupVisibility
{
    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool IsWindowVisible(IntPtr window);

    public static void Normalize()
    {
        var app = Application.Current;
        if (app is null) return;
        var name = $@"Local\Pudding.BetterGI.TrayStart.{Environment.ProcessId}";
        try
        {
            if (!EventWaitHandle.TryOpenExisting(name, out var request))
            {
                Diagnostics.Write($"连接进程 PID={Environment.ProcessId}，无后台启动请求，保持窗口原状。");
                return;
            }
            using (request)
            {
                if (!request.WaitOne(0)) return;
            }
        }
        catch (UnauthorizedAccessException error)
        {
            Diagnostics.Write("无法读取后台启动请求", error);
            return;
        }

        // 启动过程可能先创建临时窗口。只处理真正的主窗口，等待它完成 Loaded 和已排队的显示操作。
        var started = Stopwatch.StartNew();
        var timer = new DispatcherTimer(DispatcherPriority.Background, app.Dispatcher)
        {
            Interval = TimeSpan.FromMilliseconds(40)
        };
        void Finish(object? sender, EventArgs args)
        {
            if (!timer.IsEnabled) return;
            var window = app.MainWindow;
            if (window is not { IsLoaded: true } || window.GetType().FullName != "BetterGenshinImpact.View.MainWindow")
            {
                if (started.Elapsed < TimeSpan.FromSeconds(10)) return;
                timer.Stop();
                timer.Tick -= Finish;
                Diagnostics.Write("后台启动未找到已加载的 BetterGI 主窗口。");
                return;
            }
            timer.Stop();
            timer.Tick -= Finish;
            try
            {
                var handle = new WindowInteropHelper(window).Handle;
                bool Visible() => handle != IntPtr.Zero && IsWindowVisible(handle);
                var before = Visible();
                // 与托盘双击使用同一个 WPF 窗口，让可见性双向绑定也收到隐藏状态。
                if (window.Visibility == Visibility.Visible || before) window.Hide();
                Diagnostics.Write($"后台启动主窗口 PID={Environment.ProcessId}，收起前可见={before}，收起后可见={Visible()}，WPF={window.Visibility}");
            }
            catch (InvalidOperationException error)
            {
                Diagnostics.Write("后台启动收起主窗口失败", error);
            }
        }

        timer.Tick += Finish;
        timer.Start();
        app.Dispatcher.InvokeAsync(() => Finish(null, EventArgs.Empty), DispatcherPriority.ContextIdle);
    }
}
