using System.Runtime.InteropServices;
using System.Runtime.InteropServices.Marshalling;

namespace Starport;

[StructLayout(LayoutKind.Sequential)]
internal struct DataFormat
{
    public const uint Global = 1;
    public const uint Content = 1;

    public ushort Format;
    public nint Device;
    public uint Aspect;
    public int Index;
    public uint Medium;
}

[StructLayout(LayoutKind.Sequential)]
internal struct DataMedium
{
    public uint Medium;
    public nint Handle;
    public nint Owner;
}

[GeneratedComInterface, Guid("0000010e-0000-0000-C000-000000000046")]
internal unsafe partial interface IDataObject
{
    [PreserveSig] int GetData(DataFormat* format, DataMedium* medium);
    [PreserveSig] int GetDataHere(DataFormat* format, DataMedium* medium);
    [PreserveSig] int QueryGetData(DataFormat* format);
    [PreserveSig] int GetCanonicalFormatEtc(DataFormat* format, DataFormat* result);
    [PreserveSig] int SetData(DataFormat* format, DataMedium* medium, int release);
    [PreserveSig] int EnumFormatEtc(uint direction, nint* result);
    [PreserveSig] int DAdvise(DataFormat* format, uint flags, nint sink, uint* connection);
    [PreserveSig] int DUnadvise(uint connection);
    [PreserveSig] int EnumDAdvise(nint* result);
}

[GeneratedComInterface, Guid("3D8B0590-F691-11d2-8EA9-006097DF5BD4")]
internal unsafe partial interface IDataObjectAsyncCapability
{
    [PreserveSig] int SetAsyncMode(int isAsync);
    [PreserveSig] int GetAsyncMode(int* isAsync);
    [PreserveSig] int StartOperation(nint reserved);
    [PreserveSig] int InOperation(int* isRunning);
    [PreserveSig] int EndOperation(int result, nint reserved, uint effects);
}

/// <summary>Lets something of our own be what is in a <c>DataPackage</c>.</summary>
[GeneratedComInterface, Guid("3D25F6D6-4B2A-433C-9184-7C33AD35D001")]
internal unsafe partial interface IDataObjectProvider
{
    [PreserveSig] int GetDataObject(nint* data);
    [PreserveSig] int SetDataObject(nint data);
}

internal static unsafe partial class NativeMethods
{
    public const int NotSupported = unchecked((int)0x80004001), WrongFormat = unchecked((int)0x80040064);
    public const int NoAdvice = unchecked((int)0x80040003), Cancelled = unchecked((int)0x800704C7);
    public const ushort FileDropFormat = 15;

    [LibraryImport("ole32")]
    public static partial int CoMarshalInterThreadInterfaceInStream(in Guid id, nint source, nint* stream);

    [LibraryImport("ole32")]
    public static partial int CoGetInterfaceAndReleaseStream(nint stream, in Guid id, nint* result);

    [LibraryImport("ole32")] public static partial void ReleaseStgMedium(DataMedium* medium);
    [LibraryImport("urlmon")] public static partial int CopyStgMedium(DataMedium* source, DataMedium* target);

    [LibraryImport("shell32")]
    public static partial int SHCreateStdEnumFmtEtc(uint count, DataFormat* formats, nint* result);

    [LibraryImport("kernel32")] public static partial nint GlobalAlloc(uint flags, nuint size);
    [LibraryImport("kernel32")] public static partial nint GlobalLock(nint handle);
    [LibraryImport("kernel32")] public static partial int GlobalUnlock(nint handle);

    [LibraryImport("user32")] public static partial short GetAsyncKeyState(int key);
    [LibraryImport("user32")] public static partial int GetSystemMetrics(int index);
}
