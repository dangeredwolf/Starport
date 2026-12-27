using System.Runtime.InteropServices;
using System.Runtime.InteropServices.Marshalling;

namespace Starport;

/// <summary>Parts of Windows that the frameworks leave out.</summary>
internal static unsafe partial class Interop
{
    [LibraryImport("shell32", StringMarshalling = StringMarshalling.Utf16)]
    public static partial char** CommandLineToArgvW(string commandLine, out int count);

    [LibraryImport("kernel32")]
    public static partial nint LocalFree(nint memory);

    [LibraryImport("user32")]
    public static partial int AllowSetForegroundWindow(uint process);

    [LibraryImport("user32")]
    public static partial int SetForegroundWindow(nint window);

    [LibraryImport("user32")]
    public static partial nint GetForegroundWindow();

    [LibraryImport("user32")]
    public static partial uint GetDpiForWindow(nint window);

    [LibraryImport("user32")]
    public static partial int GetSystemMetricsForDpi(int metric, uint dpi);

    [StructLayout(LayoutKind.Sequential)]
    public struct FlashInfo
    {
        public uint Size;
        public nint Window;
        public uint Flags, Count, Timeout;
    }

    [LibraryImport("user32")]
    private static partial int FlashWindowEx(FlashInfo* info);

    /// <summary>Has the taskbar button blink until the user looks.</summary>
    public static void Flash(nint window)
    {
        const uint taskbar = 2, untilForeground = 12;
        var info = new FlashInfo
        {
            Size = (uint)sizeof(FlashInfo), Window = window, Flags = taskbar | untilForeground, Count = 3,
        };
        FlashWindowEx(&info);
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct WindowClass
    {
        public uint Size, Style;
        public delegate* unmanaged<nint, uint, nint, nint, nint> Procedure;
        public int ClassExtra, WindowExtra;
        public nint Instance, Icon, Cursor, Background;
        public char* MenuName;
        public char* ClassName;
        public nint SmallIcon;
    }

    [LibraryImport("user32")]
    public static partial ushort RegisterClassExW(WindowClass* info);

    [LibraryImport("user32", StringMarshalling = StringMarshalling.Utf16)]
    public static partial nint CreateWindowExW(
        uint extendedStyle, string className, string? name, uint style, int x, int y, int width, int height,
        nint parent, nint menu, nint instance, nint parameter);

    [LibraryImport("user32")]
    public static partial int DestroyWindow(nint window);

    [LibraryImport("user32")]
    public static partial nint DefWindowProcW(nint window, uint message, nint wide, nint @long);

    [LibraryImport("user32", StringMarshalling = StringMarshalling.Utf16)]
    public static partial uint RegisterWindowMessageW(string name);

    [LibraryImport("kernel32")]
    public static partial nint GetModuleHandleW(nint name);

    [LibraryImport("user32", StringMarshalling = StringMarshalling.Utf16)]
    public static partial nint LoadImageW(nint instance, string name, uint type, int width, int height, uint flags);

    [StructLayout(LayoutKind.Sequential)]
    public struct NotifyIconData
    {
        public uint Size;
        public nint Window;
        public uint Id, Flags, CallbackMessage;
        public nint Icon;
        public fixed char Tip[128];
        public uint State, StateMask;
        public fixed char Info[256];
        public uint Version;
        public fixed char InfoTitle[64];
        public uint InfoFlags;
        public Guid Item;
        public nint BalloonIcon;
    }

    [LibraryImport("shell32")]
    public static partial int Shell_NotifyIconW(uint message, NotifyIconData* data);

    [LibraryImport("user32")]
    public static partial nint CreatePopupMenu();

    [LibraryImport("user32", StringMarshalling = StringMarshalling.Utf16)]
    public static partial int AppendMenuW(nint menu, uint flags, nuint id, string? text);

    [LibraryImport("user32")]
    public static partial int SetMenuDefaultItem(nint menu, uint item, uint byPosition);

    [LibraryImport("user32")]
    public static partial int TrackPopupMenuEx(nint menu, uint flags, int x, int y, nint window, nint parameters);

    [LibraryImport("user32")]
    public static partial int DestroyMenu(nint menu);

    [StructLayout(LayoutKind.Sequential)]
    public struct Point
    {
        public int X, Y;
    }

    [LibraryImport("user32")]
    public static partial int GetCursorPos(out Point point);

    [LibraryImport("ole32")]
    private static partial int CoCreateInstance(
        in Guid type, nint outer, uint context, in Guid id,
        [MarshalUsing(typeof(ComInterfaceMarshaller<ITaskbarList3>))] out ITaskbarList3? result);

    public static ITaskbarList3? CreateTaskbarList()
    {
        const uint inProcess = 1;
        var result = CoCreateInstance(
            new Guid("56FDF344-FD6D-11d0-958A-006097C9A090"), 0, inProcess, typeof(ITaskbarList3).GUID, out var list);
        return result >= 0 && list!.HrInit() >= 0 ? list : null;
    }
}

[GeneratedComInterface, Guid("ea1afb91-9e28-4b86-90e9-9e9f8a5eefaf")]
internal partial interface ITaskbarList3
{
    [PreserveSig] int HrInit();
    [PreserveSig] int AddTab(nint window);
    [PreserveSig] int DeleteTab(nint window);
    [PreserveSig] int ActivateTab(nint window);
    [PreserveSig] int SetActiveAlt(nint window);
    [PreserveSig] int MarkFullscreenWindow(nint window, int isFullScreen);
    [PreserveSig] int SetProgressValue(nint window, ulong completed, ulong total);
    [PreserveSig] int SetProgressState(nint window, int state);
}
