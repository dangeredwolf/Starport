using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Security.Principal;

namespace Starport.Tests;

/// <summary>
/// Starts programs where nothing they do can be seen, as Windows does with services. The SSH server
/// starts others that would open a terminal for every connection otherwise.
///
/// Consoles look for a terminal app to show them wherever they are, but only programs that count as
/// interactive may start one. So these do not.
/// </summary>
internal static unsafe partial class OutOfSight
{
    private static readonly string desktop = MakeDesktop();
    private static readonly nint token = MakeToken();

    private static string MakeDesktop()
    {
        const uint all = 0x10000000;
        var own = GetProcessWindowStation();
        // These have to stay open for as long as anybody is there, which is until the tests are over.
        var station = CreateWindowStationW(null, 0, all, 0);
        if (station == 0 || SetProcessWindowStation(station) == 0) throw new Win32Exception();
        var place = CreateDesktopW("Default", 0, 0, 0, all, 0);
        var error = Marshal.GetLastPInvokeError();
        _ = SetProcessWindowStation(own);
        if (place == 0) throw new Win32Exception(error);
        const int name = 2;
        var text = stackalloc char[256];
        if (GetUserObjectInformationW(station, name, text, 256 * sizeof(char), out _) == 0) throw new Win32Exception();
        return $@"{new string(text)}\Default";
    }

    private static nint MakeToken()
    {
        const uint all = 0xF01FF;
        if (OpenProcessToken(-1, all, out var own) == 0) throw new Win32Exception();
        try
        {
            var interactive = new SecurityIdentifier(WellKnownSidType.InteractiveSid, null);
            var bytes = new byte[interactive.BinaryLength];
            interactive.GetBinaryForm(bytes, 0);
            fixed (byte* sid = bytes)
            {
                var group = new Group { Sid = sid };
                if (CreateRestrictedToken(own, 0, 1, &group, 0, 0, 0, 0, out var result) == 0) throw new Win32Exception();
                return result;
            }
        }
        finally { CloseHandle(own); }
    }

    public static Process Start(string program, params string[] arguments)
    {
        const uint noWindow = 0x08000000;
        var line = string.Join(' ', arguments.Prepend(program).Select(argument => $"\"{argument}\"")) + "\0";
        fixed (char* text = line, place = desktop)
        {
            var start = new StartupInfo { Size = (uint)sizeof(StartupInfo), Desktop = place };
            ProcessInformation info;
            if (CreateProcessAsUserW(token, null, text, 0, 0, 0, noWindow, 0, null, &start, &info) == 0) throw new Win32Exception();
            var process = Process.GetProcessById((int)info.ProcessId);
            // Opened before the last handle is closed, so that the number cannot go to somebody else.
            _ = process.SafeHandle;
            CloseHandle(info.Process);
            CloseHandle(info.Thread);
            return process;
        }
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct StartupInfo
    {
        public uint Size;
        public nint Reserved;
        public char* Desktop;
        public nint Title;
        public uint X, Y, Width, Height, Columns, Rows, Fill, Flags;
        public ushort Show, Reserved2Size;
        public nint Reserved2, Input, Output, Error;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct ProcessInformation
    {
        public nint Process, Thread;
        public uint ProcessId, ThreadId;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Group
    {
        public byte* Sid;
        public uint Attributes;
    }

    [LibraryImport("advapi32", SetLastError = true)]
    private static partial int OpenProcessToken(nint process, uint access, out nint token);

    /// <summary>Groups that are disabled can only be used to deny something.</summary>
    [LibraryImport("advapi32", SetLastError = true)]
    private static partial int CreateRestrictedToken(
        nint token, uint flags, uint disabledCount, Group* disabled, uint privilegeCount, nint privileges,
        uint restrictedCount, nint restricted, out nint result);

    [LibraryImport("user32")] private static partial nint GetProcessWindowStation();
    [LibraryImport("user32", SetLastError = true)] private static partial int SetProcessWindowStation(nint station);

    [LibraryImport("user32", SetLastError = true, StringMarshalling = StringMarshalling.Utf16)]
    private static partial nint CreateWindowStationW(string? name, uint flags, uint access, nint security);

    [LibraryImport("user32", SetLastError = true, StringMarshalling = StringMarshalling.Utf16)]
    private static partial nint CreateDesktopW(string name, nint device, nint mode, uint flags, uint access, nint security);

    [LibraryImport("user32", SetLastError = true)]
    private static partial int GetUserObjectInformationW(nint handle, int what, char* result, uint size, out uint needed);

    [LibraryImport("advapi32", SetLastError = true, StringMarshalling = StringMarshalling.Utf16)]
    private static partial int CreateProcessAsUserW(
        nint token, string? program, char* line, nint process, nint thread, int inherit, uint flags, nint environment, string? folder,
        StartupInfo* start, ProcessInformation* result);

    [LibraryImport("kernel32")] private static partial int CloseHandle(nint handle);
}
