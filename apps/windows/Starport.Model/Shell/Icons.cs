using System.Runtime.InteropServices;
using StarportCore;

namespace Starport;

/// <summary>Four bytes for each pixel: blue, green, red and alpha, which the others are multiplied with.</summary>
public sealed record Picture(int Size, byte[] Pixels);

/// <summary>
/// The icons Explorer has for files, going by their names. Finding them takes a moment, and Windows
/// gets confused if several threads do that at once.
/// </summary>
public static unsafe class Icons
{
    /// <summary>Everything that looks alike shares a key.</summary>
    public static string KeyFor(FileItem item) => item.Kind switch
    {
        EntryKind.Directory => "/folder",
        EntryKind.Symlink => "/link." + item.Extension,
        _ => item.Extension,
    };

    public static Picture? For(FileItem item, int size)
    {
        var icon = item.IsFolder ? ForFolder(size) : ForFile(item.Extension, size);
        return item.Kind == EntryKind.Symlink && icon is not null && Stock(link, size) is { } arrow
            ? Over(icon, arrow) : icon;
    }

    private const uint document = 0, folder = 3, link = 29;

    public static Picture? ForFolder(int size) => Stock(folder, size);

    private static Picture? ForFile(string extension, int size)
    {
        var location = extension.Length == 0 ? null : Opener.Ask(NativeMethods.DefaultIcon, extension);
        // The first is what everything gets that has no icon. There is a newer picture for that.
        if (location is null || location.EndsWith(@"\shell32.dll,0", StringComparison.OrdinalIgnoreCase))
            return Stock(document, size);
        // Those of apps from the Store are pictures, which are only turned into icons in the list below.
        if (!location.StartsWith('@'))
        {
            var comma = location.LastIndexOf(',');
            var hasIndex = int.TryParse(location.AsSpan(comma + 1), out var index) && comma >= 0;
            var file = (hasIndex ? location[..comma] : location).Trim('"');
            if (FromProgram(file, hasIndex ? index : 0, size) is { } exact) return exact;
        }
        return FromList(extension, size) ?? Stock(document, size);
    }

    private static Picture? FromList(string extension, int size)
    {
        NativeMethods.FileInfo info;
        const uint index = 0x4000;
        if (NativeMethods.SHGetFileInfoW(
                "file." + extension, NativeMethods.FileAttributeNormal, &info, (uint)sizeof(NativeMethods.FileInfo),
                NativeMethods.UseFileAttributes | index) == 0) return null;
        // Small, large, extra large and huge ones. How large that is depends on the screen.
        foreach (var list in (ReadOnlySpan<int>)[1, 0, 2, 4])
        {
            if (NativeMethods.SHGetImageList(list, NativeMethods.ImageListId, out var images) < 0) continue;
            try
            {
                NativeMethods.ImageList_GetIconSize(images, out var width, out _);
                if (width >= size) return Read(NativeMethods.ImageList_GetIcon(images, info.IconIndex, 0));
            }
            finally { Marshal.Release(images); }
        }
        return null;
    }

    public static Picture? FromProgram(string path, int index, int size) =>
        NativeMethods.SHDefExtractIconW(path, index, 0, out var icon, 0, (uint)size) == 0 ? Read(icon) : null;

    /// <summary>One that comes with Windows.</summary>
    private static Picture? Stock(uint id, int size)
    {
        var info = new NativeMethods.StockIcon { StructureSize = (uint)sizeof(NativeMethods.StockIcon) };
        return NativeMethods.SHGetStockIconInfo(id, 0, &info) >= 0 ? FromProgram(new(info.Path), info.IconIndex, size) : null;
    }

    private static Picture Over(Picture below, Picture above)
    {
        if (below.Size != above.Size) return below;
        var pixels = (byte[])below.Pixels.Clone();
        for (var i = 0; i < pixels.Length; i++)
        {
            var alpha = above.Pixels[i | 3];
            pixels[i] = (byte)(above.Pixels[i] + pixels[i] * (255 - alpha) / 255);
        }
        return below with { Pixels = pixels };
    }

    /// <summary>Also destroys the icon.</summary>
    private static Picture? Read(nint icon)
    {
        if (icon == 0) return null;
        NativeMethods.IconInfo info = default;
        var screen = NativeMethods.GetDC(0);
        try
        {
            if (NativeMethods.GetIconInfo(icon, &info) == 0 || info.Color == 0) return null;
            NativeMethods.Bitmap bitmap;
            if (NativeMethods.GetObjectW(info.Color, sizeof(NativeMethods.Bitmap), &bitmap) == 0) return null;
            var size = bitmap.Width;
            var pixels = ReadBits(screen, info.Color, size);
            var hasAlpha = false;
            for (var i = 3; i < pixels.Length && !hasAlpha; i += 4) hasAlpha = pixels[i] != 0;
            // Old icons say in another picture where they are transparent.
            var mask = hasAlpha ? null : ReadBits(screen, info.Mask, size);
            for (var i = 0; i < pixels.Length; i += 4)
            {
                var alpha = mask is null ? pixels[i + 3] : (byte)(mask[i] == 0 ? 255 : 0);
                for (var j = 0; j < 3; j++) pixels[i + j] = (byte)(pixels[i + j] * alpha / 255);
                pixels[i + 3] = alpha;
            }
            return new(size, pixels);
        }
        finally
        {
            _ = NativeMethods.ReleaseDC(0, screen);
            if (info.Color != 0) NativeMethods.DeleteObject(info.Color);
            if (info.Mask != 0) NativeMethods.DeleteObject(info.Mask);
            NativeMethods.DestroyIcon(icon);
        }
    }

    private static byte[] ReadBits(nint screen, nint bitmap, int size)
    {
        var pixels = new byte[size * size * 4];
        var header = NativeMethods.BitmapHeader.For(size);
        fixed (byte* first = pixels) NativeMethods.GetDIBits(screen, bitmap, 0, (uint)size, first, &header, 0);
        return pixels;
    }
}

internal static unsafe partial class NativeMethods
{
    public static readonly Guid ImageListId = new("46EB5926-582E-4017-9FDF-E8998DAA0950");

    [LibraryImport("shell32")]
    public static partial int SHGetImageList(int list, in Guid id, out nint images);

    [LibraryImport("comctl32")]
    public static partial nint ImageList_GetIcon(nint images, int index, uint flags);

    [LibraryImport("comctl32")]
    public static partial int ImageList_GetIconSize(nint images, out int width, out int height);

    [LibraryImport("shell32", StringMarshalling = StringMarshalling.Utf16)]
    public static partial int SHDefExtractIconW(
        string file, int index, uint flags, out nint large, nint small, uint sizes);

    [StructLayout(LayoutKind.Sequential)]
    public struct StockIcon
    {
        public uint StructureSize;
        public nint Icon;
        public int SystemIndex;
        public int IconIndex;
        public fixed char Path[260];
    }

    [LibraryImport("shell32")]
    public static partial int SHGetStockIconInfo(uint id, uint flags, StockIcon* info);

    [StructLayout(LayoutKind.Sequential)]
    public struct IconInfo
    {
        public int IsIcon;
        public uint X, Y;
        public nint Mask, Color;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct Bitmap
    {
        public int Type, Width, Height, WidthBytes;
        public ushort Planes, BitsPixel;
        public nint Bits;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct BitmapHeader
    {
        public uint Size;
        public int Width, Height;
        public ushort Planes, BitCount;
        public uint Compression, SizeImage;
        public int XPelsPerMeter, YPelsPerMeter;
        public uint ColorsUsed, ColorsImportant;
        // Room for a palette, which some functions write one color of.
        public uint Palette0, Palette1, Palette2;

        /// <summary>A square of 32 bits per pixel. The height is negative to have the top row first.</summary>
        public static BitmapHeader For(int size) =>
            new() { Size = 40, Width = size, Height = -size, Planes = 1, BitCount = 32 };
    }

    [LibraryImport("user32")] public static partial int GetIconInfo(nint icon, IconInfo* info);
    [LibraryImport("user32")] public static partial int DestroyIcon(nint icon);
    [LibraryImport("user32")] public static partial nint GetDC(nint window);
    [LibraryImport("user32")] public static partial int ReleaseDC(nint window, nint context);
    [LibraryImport("gdi32")] public static partial int GetObjectW(nint handle, int size, void* result);
    [LibraryImport("gdi32")] public static partial int DeleteObject(nint handle);

    [LibraryImport("gdi32")]
    public static partial int GetDIBits(
        nint context, nint bitmap, uint start, uint lines, byte* bits, BitmapHeader* header, uint usage);
}
