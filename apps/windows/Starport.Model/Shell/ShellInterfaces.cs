using System.Runtime.InteropServices;
using System.Runtime.InteropServices.Marshalling;

namespace Starport;

[GeneratedComInterface, Guid("973810ae-9599-4b88-9e4d-6ee98c9552da")]
internal partial interface IEnumAssocHandlers
{
    [PreserveSig] int Next(uint count, out IAssocHandler? handler, out uint fetched);
}

[GeneratedComInterface(StringMarshalling = StringMarshalling.Utf16), Guid("F04061AC-1659-4a3f-A954-775AA57FC083")]
internal partial interface IAssocHandler
{
    [PreserveSig] int GetName(out string? name);
    [PreserveSig] int GetUIName(out string? name);
    [PreserveSig] int GetIconLocation(out string? path, out int index);
    [PreserveSig] int IsRecommended();
    void MakeDefault(string description);
    void Invoke(nint dataObject);
}

[GeneratedComInterface(StringMarshalling = StringMarshalling.Utf16), Guid("43826d1e-e718-42ee-bc55-a1e261c37bfe")]
internal partial interface IShellItem
{
    void BindToHandler(nint context, in Guid handler, in Guid id, out nint result);
}

internal static unsafe partial class NativeMethods
{
    public static readonly Guid DataObjectHandler = new("B8C0BD9F-ED24-455c-83E6-D5390C4FE8C4");
    public static readonly Guid DataObjectId = new("0000010e-0000-0000-C000-000000000046");

    public const int OnlyRecommended = 1;

    [LibraryImport("shell32", StringMarshalling = StringMarshalling.Utf16)]
    public static partial int SHAssocEnumHandlers(string extension, int filter, out IEnumAssocHandlers? handlers);

    [LibraryImport("shell32", StringMarshalling = StringMarshalling.Utf16)]
    public static partial int SHAssocEnumHandlersForProtocolByApplication(
        string protocol, in Guid id, out IEnumAssocHandlers? handlers);

    [LibraryImport("shell32", StringMarshalling = StringMarshalling.Utf16)]
    public static partial int SHCreateItemFromParsingName(
        string path, nint context, in Guid id, out IShellItem? item);

    public const int AssociatedProgram = 2, FriendlyAppName = 4, DefaultIcon = 15;

    [LibraryImport("shlwapi", StringMarshalling = StringMarshalling.Utf16)]
    public static partial int AssocQueryStringW(
        int flags, int what, string association, string? verb, char* result, ref uint length);

    [LibraryImport("shlwapi", StringMarshalling = StringMarshalling.Utf16)]
    public static partial int AssocGetPerceivedType(string extension, out int type, out int flags, nint text);

    [LibraryImport("shlwapi", StringMarshalling = StringMarshalling.Utf16)]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static partial bool AssocIsDangerous(string extension);

    [StructLayout(LayoutKind.Sequential)]
    public struct OpenAsInfo
    {
        public char* File;
        public char* Class;
        public int Flags;
    }

    [LibraryImport("shell32")]
    public static partial int SHOpenWithDialog(nint window, OpenAsInfo* info);

    [LibraryImport("shell32", StringMarshalling = StringMarshalling.Utf16)]
    public static partial int SHParseDisplayName(string name, nint context, out nint item, uint wanted, out uint attributes);

    [LibraryImport("shell32")]
    public static partial int SHOpenFolderAndSelectItems(nint folder, uint count, nint* items, uint flags);
}
