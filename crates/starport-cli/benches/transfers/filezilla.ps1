# Has FileZilla work off its queue, on a desktop of its own so that no windows get in the way.
# Prints "started" and "exited" as that happens.
param([string]$Program, [string]$Queue, [string]$Statements)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

public static class FileZilla
{
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct StartupInfo
    {
        public int Size;
        public string Reserved, Desktop, Title;
        public int X, Y, Width, Height, Columns, Rows, Fill, Flags;
        public short Show, ReservedSize;
        public IntPtr ReservedData, Input, Output, Error;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct ProcessInfo { public IntPtr Process, Thread; public int ProcessId, ThreadId; }

    delegate bool Visit(IntPtr window, IntPtr data);

    const uint AllAccess = 0x10000000, ByPosition = 0x400, Command = 0x111, KillOnClose = 0x2000;

    [DllImport("user32", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern IntPtr CreateDesktopW(string name, IntPtr device, IntPtr mode, int flags, uint access, IntPtr security);
    [DllImport("kernel32", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool CreateProcessW(string program, StringBuilder command, IntPtr process, IntPtr thread,
        bool inherit, int flags, IntPtr environment, string folder, ref StartupInfo startup, out ProcessInfo info);
    [DllImport("kernel32", SetLastError = true)]
    static extern IntPtr CreateJobObjectW(IntPtr security, IntPtr name);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool SetInformationJobObject(IntPtr job, int what, byte[] info, int size);
    [DllImport("kernel32", SetLastError = true)]
    static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
    [DllImport("kernel32")] static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
    [DllImport("kernel32")] static extern bool GetExitCodeProcess(IntPtr process, out int code);
    [DllImport("user32")] static extern uint WaitForInputIdle(IntPtr process, uint milliseconds);
    [DllImport("user32")] static extern bool EnumDesktopWindows(IntPtr desktop, Visit visit, IntPtr data);
    [DllImport("user32")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32", CharSet = CharSet.Unicode)]
    static extern int GetWindowTextW(IntPtr window, StringBuilder text, int size);
    [DllImport("user32")] static extern IntPtr GetMenu(IntPtr window);
    [DllImport("user32")] static extern IntPtr GetSubMenu(IntPtr menu, int position);
    [DllImport("user32")] static extern int GetMenuItemCount(IntPtr menu);
    [DllImport("user32")] static extern uint GetMenuItemID(IntPtr menu, int position);
    [DllImport("user32", CharSet = CharSet.Unicode)]
    static extern int GetMenuStringW(IntPtr menu, uint item, StringBuilder text, int size, uint flags);
    [DllImport("user32", SetLastError = true)]
    static extern bool PostMessageW(IntPtr window, uint message, IntPtr first, IntPtr second);

    [DllImport("winsqlite3", CharSet = CharSet.Unicode)]
    static extern int sqlite3_open16(string file, out IntPtr database);
    [DllImport("winsqlite3")]
    static extern int sqlite3_exec(IntPtr database, byte[] statements, IntPtr call, IntPtr data, IntPtr error);
    [DllImport("winsqlite3")] static extern IntPtr sqlite3_errmsg16(IntPtr database);
    [DllImport("winsqlite3")] static extern int sqlite3_close(IntPtr database);

    static void Check(bool ok) { if (!ok) throw new Win32Exception(); }

    public static void Fill(string queue, string statements)
    {
        IntPtr database;
        var result = sqlite3_open16(queue, out database);
        if (result == 0)
            result = sqlite3_exec(database, Encoding.UTF8.GetBytes(statements + "\0"), IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
        var message = Marshal.PtrToStringUni(sqlite3_errmsg16(database));
        sqlite3_close(database);
        if (result != 0) throw new Exception("cannot fill the queue: " + message);
    }

    /// The menu item with this shortcut, which is the same in all languages.
    static uint Find(IntPtr menu, string shortcut)
    {
        for (var i = 0; i < GetMenuItemCount(menu); i++)
        {
            var text = new StringBuilder(256);
            GetMenuStringW(menu, (uint)i, text, text.Capacity, ByPosition);
            var submenu = GetSubMenu(menu, i);
            var found = submenu != IntPtr.Zero ? Find(submenu, shortcut)
                : text.ToString().EndsWith("\t" + shortcut) ? GetMenuItemID(menu, i) : 0;
            if (found != 0) return found;
        }
        return 0;
    }

    public static void Run(string program)
    {
        var name = "starport-bench-" + Guid.NewGuid().ToString("N");
        var desktop = CreateDesktopW(name, IntPtr.Zero, IntPtr.Zero, 0, AllAccess, IntPtr.Zero);
        Check(desktop != IntPtr.Zero);
        // Nobody could close FileZilla there if this script were interrupted.
        var job = CreateJobObjectW(IntPtr.Zero, IntPtr.Zero);
        var limits = new byte[IntPtr.Size == 8 ? 144 : 112];
        BitConverter.GetBytes(KillOnClose).CopyTo(limits, 16);
        Check(SetInformationJobObject(job, 9, limits, limits.Length));
        var startup = new StartupInfo { Desktop = name };
        startup.Size = Marshal.SizeOf(startup);
        ProcessInfo info;
        Console.WriteLine("started");
        Check(CreateProcessW(program, new StringBuilder("\"" + program + "\""), IntPtr.Zero, IntPtr.Zero, false, 0,
            IntPtr.Zero, null, ref startup, out info));
        Check(AssignProcessToJobObject(job, info.Process));
        WaitForInputIdle(info.Process, 30000);
        var posted = false;
        for (var i = 0; i < 3000 && !posted; i++)
        {
            EnumDesktopWindows(desktop, (window, data) =>
            {
                var menu = IsWindowVisible(window) ? GetMenu(window) : IntPtr.Zero;
                var item = menu == IntPtr.Zero ? 0 : Find(menu, "Ctrl+P");
                if (item != 0) posted = PostMessageW(window, Command, (IntPtr)(item & 0xffff), IntPtr.Zero);
                return !posted;
            }, IntPtr.Zero);
            if (!posted) Thread.Sleep(10);
        }
        if (!posted) throw new Exception("FileZilla has no command to process the queue");
        // It never closes while it asks something, or when something failed.
        if (WaitForSingleObject(info.Process, 300000) != 0)
        {
            var titles = "";
            EnumDesktopWindows(desktop, (window, data) =>
            {
                var text = new StringBuilder(256);
                GetWindowTextW(window, text, text.Capacity);
                if (IsWindowVisible(window)) titles += " [" + text + "]";
                return true;
            }, IntPtr.Zero);
            throw new Exception("FileZilla did not finish. Its windows:" + titles);
        }
        Console.WriteLine("exited");
        int code;
        GetExitCodeProcess(info.Process, out code);
        if (code != 0) throw new Exception("FileZilla failed: " + code);
    }
}
'@
[FileZilla]::Fill($Queue, [IO.File]::ReadAllText($Statements))
[FileZilla]::Run($Program)
