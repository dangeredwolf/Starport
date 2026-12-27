using System.Runtime.InteropServices;

namespace Starport;

/// <summary>What there is no other way to than asking Windows directly.</summary>
internal static unsafe partial class NativeMethods
{
    [LibraryImport("shlwapi", StringMarshalling = StringMarshalling.Utf16)]
    public static partial int StrCmpLogicalW(string a, string b);

    public const int RoundToNearest = 1;

    [LibraryImport("shlwapi")]
    public static partial int StrFormatByteSizeEx(ulong size, int flags, char* text, uint length);

    public const uint FileAttributeDirectory = 0x10, FileAttributeNormal = 0x80;
    public const uint UseFileAttributes = 0x10, TypeName = 0x400;

    [StructLayout(LayoutKind.Sequential)]
    public struct FileInfo
    {
        public nint Icon;
        public int IconIndex;
        public uint Attributes;
        public fixed char DisplayName[260];
        public fixed char TypeName[80];
    }

    [LibraryImport("shell32", StringMarshalling = StringMarshalling.Utf16)]
    public static partial nint SHGetFileInfoW(string path, uint attributes, FileInfo* info, uint size, uint flags);

    [LibraryImport("shell32")]
    public static partial int SHGetKnownFolderPath(in Guid id, uint flags, nint token, out nint path);

    [StructLayout(LayoutKind.Sequential)]
    public struct FileOperation
    {
        public nint Window;
        public uint Function;
        public char* From;
        public char* To;
        public ushort Flags;
        public int WasAborted;
        public nint NameMappings;
        public char* ProgressTitle;
    }

    [LibraryImport("shell32")]
    public static partial int SHFileOperationW(FileOperation* operation);

    [StructLayout(LayoutKind.Sequential)]
    public struct FileInformation
    {
        public uint Attributes;
        public System.Runtime.InteropServices.ComTypes.FILETIME Created, Accessed, Written;
        public uint Volume, SizeHigh, SizeLow, Links, IndexHigh, IndexLow;
    }

    [LibraryImport("kernel32", StringMarshalling = StringMarshalling.Utf16, SetLastError = true)]
    public static partial Microsoft.Win32.SafeHandles.SafeFileHandle CreateFileW(
        string name, uint access, FileShare share, nint security, FileMode mode, uint flags, nint template);

    [LibraryImport("kernel32", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static partial bool GetFileInformationByHandle(
        Microsoft.Win32.SafeHandles.SafeFileHandle file, out FileInformation information);

    public const uint CredentialGeneric = 1, PersistLocalMachine = 2;
    public const int NotFound = 1168;

    [StructLayout(LayoutKind.Sequential)]
    public struct Credential
    {
        public uint Flags;
        public uint Type;
        public char* TargetName;
        public char* Comment;
        public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten;
        public uint BlobSize;
        public byte* Blob;
        public uint Persist;
        public uint AttributeCount;
        public nint Attributes;
        public char* TargetAlias;
        public char* UserName;
    }

    [LibraryImport("advapi32", StringMarshalling = StringMarshalling.Utf16, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static partial bool CredReadW(string target, uint type, uint flags, out Credential* credential);

    [LibraryImport("advapi32", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static partial bool CredWriteW(Credential* credential, uint flags);

    [LibraryImport("advapi32")]
    public static partial void CredFree(Credential* credential);

    public const uint StayAwake = 0x8000_0001, MayRest = 0x8000_0000;

    [LibraryImport("kernel32")]
    public static partial uint SetThreadExecutionState(uint flags);
}
