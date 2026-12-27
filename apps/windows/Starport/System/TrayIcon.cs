using System.Runtime.InteropServices;
using Microsoft.Win32;

namespace Starport;

internal sealed record TrayItem(string Title, Action Run, bool IsChecked = false);

/// <summary>
/// The icon next to the clock. It is there if the user wants that, or while Starport has no windows but still
/// waits for files to be saved in other apps.
/// </summary>
internal sealed unsafe class TrayIcon : IDisposable
{
    private const uint callback = 0x8000 + 1;
    private const uint add = 0, modify = 1, delete = 2, setVersion = 4;
    /// <summary>What Windows calls the first one.</summary>
    private const uint first = 1;

    private static TrayIcon? current;
    private static readonly uint taskbarCreated = Interop.RegisterWindowMessageW("TaskbarCreated");
    private readonly nint window;
    /// <summary>Changes with the color of the taskbar.</summary>
    private nint icon;
    /// <summary>For what it says, which wants a larger one.</summary>
    private readonly nint largeIcon;
    private readonly SynchronizationContext context = Threading.Context;
    private readonly Func<IReadOnlyList<TrayItem?>> menu;

    public string Tip { get; }

    /// <param name="menu">Asked for whenever it opens. The first is what a click on the icon does. Nothing makes a line.</param>
    public TrayIcon(string tip, Func<IReadOnlyList<TrayItem?>> menu)
    {
        (Tip, this.menu) = (tip, menu);
        var instance = Interop.GetModuleHandleW(0);
        const string name = "Starport.TrayIcon";
        fixed (char* className = name)
        {
            var info = new Interop.WindowClass
            {
                Size = (uint)sizeof(Interop.WindowClass), Procedure = &Receive, Instance = instance, ClassName = className,
            };
            // Fails if there was one before, which does not matter.
            Interop.RegisterClassExW(&info);
        }
        window = Interop.CreateWindowExW(0, name, null, 0, 0, 0, 0, 0, 0, 0, instance, 0);
        const int iconWidth = 11;
        icon = LoadTrayIcon();
        largeIcon = Load(App.IconFile, NativeMethods.GetSystemMetrics(iconWidth));
        current = this;
        Show();
    }

    private static nint Load(string file, int size)
    {
        const uint isIcon = 1, fromFile = 0x10;
        return Interop.LoadImageW(0, file, isIcon, size, size, fromFile);
    }

    /// <summary>Windows does not recolor it, so this picks the one that shows on the taskbar as it is now.</summary>
    private nint LoadTrayIcon()
    {
        // Not AppsUseLightTheme, which is for windows. The taskbar can be dark while those are light.
        var light = Registry.GetValue(
            @"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "SystemUsesLightTheme", 0) is 1;
        const int smallIconWidth = 49;
        var size = Interop.GetSystemMetricsForDpi(smallIconWidth, Interop.GetDpiForWindow(window));
        return Load(Path.Combine(AppContext.BaseDirectory, "Assets", light ? "TrayLight.ico" : "TrayDark.ico"), size);
    }

    private void Recolor()
    {
        var old = icon;
        icon = LoadTrayIcon();
        const uint picture = 2;
        var data = Data();
        data.Flags = picture;
        data.Icon = icon;
        Interop.Shell_NotifyIconW(modify, &data);
        NativeMethods.DestroyIcon(old);
    }

    private void Show()
    {
        const uint message = 1, picture = 2, text = 4, showTip = 0x80;
        var data = Data();
        data.Flags = message | picture | text | showTip;
        data.CallbackMessage = callback;
        data.Icon = icon;
        Tip.AsSpan(0, Math.Min(Tip.Length, 127)).CopyTo(new Span<char>(data.Tip, 128));
        Interop.Shell_NotifyIconW(add, &data);
        data.Version = 4;
        Interop.Shell_NotifyIconW(setVersion, &data);
    }

    private Interop.NotifyIconData Data() =>
        new() { Size = (uint)sizeof(Interop.NotifyIconData), Window = window, Id = 1 };

    /// <summary>Says something in a corner of the screen.</summary>
    public void Say(string title, string text)
    {
        const uint info = 0x10, userIcon = 4, isLarge = 0x20;
        var data = Data();
        data.Flags = info;
        data.InfoFlags = userIcon | isLarge;
        data.BalloonIcon = largeIcon;
        title.AsSpan(0, Math.Min(title.Length, 63)).CopyTo(new Span<char>(data.InfoTitle, 64));
        text.AsSpan(0, Math.Min(text.Length, 255)).CopyTo(new Span<char>(data.Info, 256));
        Interop.Shell_NotifyIconW(modify, &data);
    }

    public void Dispose()
    {
        var data = Data();
        Interop.Shell_NotifyIconW(delete, &data);
        if (current == this) current = null;
        Interop.DestroyWindow(window);
        NativeMethods.DestroyIcon(icon);
        NativeMethods.DestroyIcon(largeIcon);
    }

    [UnmanagedCallersOnly]
    private static nint Receive(nint window, uint message, nint wide, nint @long)
    {
        // Windows cannot do anything with exceptions, so one that gets out of here ends the app right away.
        try
        {
            if (current is { } self && self.window == window)
            {
                // Explorer was restarted and knows nothing of us.
                if (message == taskbarCreated) self.Show();
                // The colors of Windows were changed.
                const uint settingChanged = 0x1A;
                if (message == settingChanged && Marshal.PtrToStringUni(@long) == "ImmersiveColorSet") self.Recolor();
                if (message == callback)
                {
                    const uint contextMenu = 0x7B, selected = 0x400, keySelected = 0x401, sayingClicked = 0x405;
                    switch ((uint)@long & 0xFFFF)
                    {
                        case selected or keySelected or sayingClicked: self.Run(self.menu()[0]); break;
                        case contextMenu: self.ShowMenu(); break;
                    }
                    return 0;
                }
            }
        }
        catch (Exception error)
        {
            App.Current.Record(error);
            return 0;
        }
        return Interop.DefWindowProcW(window, message, wide, @long);
    }

    /// <summary>Only once Windows is done with the message, as the icon and its window may be gone afterwards.</summary>
    private void Run(TrayItem? item) => context.Post(_ =>
    {
        try { item?.Run(); }
        catch (Exception error) { App.Current.Record(error); }
    }, null);

    private void ShowMenu()
    {
        const uint isChecked = 8, line = 0x800;
        var items = this.menu();
        var menu = Interop.CreatePopupMenu();
        for (var i = 0; i < items.Count; i++)
        {
            // Otherwise it would underline the letter after it.
            if (items[i] is { } item)
                Interop.AppendMenuW(menu, item.IsChecked ? isChecked : 0, first + (nuint)i, item.Title.Replace("&", "&&"));
            else Interop.AppendMenuW(menu, line, 0, null);
        }
        Interop.SetMenuDefaultItem(menu, first, 0);
        Interop.GetCursorPos(out var point);
        // Otherwise it stays open when the user clicks elsewhere.
        Interop.SetForegroundWindow(window);
        const uint returnCommand = 0x100, bottomAlign = 0x20;
        var chosen = Interop.TrackPopupMenuEx(menu, returnCommand | bottomAlign, point.X, point.Y, window, 0);
        Interop.DestroyMenu(menu);
        if (chosen >= first) Run(items[chosen - (int)first]);
    }
}
