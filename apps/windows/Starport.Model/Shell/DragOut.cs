using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.Marshalling;
using System.Text;
using Windows.ApplicationModel.DataTransfer;
using WinRT;

namespace Starport;

/// <summary>
/// Files on their way from a server to wherever the user drops them. Other apps are told that they
/// are in a folder of ours, and only once they are dropped are they downloaded to there.
/// </summary>
public sealed class DragOut
{
    private readonly SharedContext app;
    private readonly SynchronizationContext context = Threading.Context;
    private readonly string folder;
    private readonly IReadOnlyList<(FileItem Item, string Local)> staged;
    private Task<IReadOnlyList<string>>? download;
    private FileDataObject? data;

    public DraggedFiles Files { get; }
    /// <summary>Where the files are going to be.</summary>
    internal IReadOnlyList<string> Paths { get; }

    /// <summary>What is being dragged right now, for our own windows to recognize.</summary>
    public static DragOut? Current { get; private set; }

    internal DragOut(DraggedFiles files, SharedContext app)
    {
        (Files, this.app) = (files, app);
        folder = Path.Combine(FolderOf(app), Guid.NewGuid().ToString("N"));
        staged = Allocate(files.Items, folder);
        Paths = [.. staged.Select(entry => entry.Local)];
    }

    internal static IReadOnlyList<(FileItem Item, string Local)> Allocate(IReadOnlyList<FileItem> items, string folder)
    {
        HashSet<string> taken = new(StringComparer.OrdinalIgnoreCase);
        List<(FileItem Item, string Local)> result = new(items.Count);
        foreach (var item in items)
        {
            var name = UniqueName(StarportCore.Functions.LocalName(item.RawName), item.IsFolder, taken);
            result.Add((item, Path.Combine(folder, name)));
        }
        return result;
    }

    private static string UniqueName(string name, bool isFolder, HashSet<string> taken)
    {
        if (taken.Add(name.Normalize(NormalizationForm.FormC))) return name;
        var dot = isFolder ? -1 : name.LastIndexOf('.');
        var (stem, extension) = dot > 0 ? (name[..dot], name[dot..]) : (name, "");
        for (var number = 2; ; number++)
        {
            var candidate = $"{stem} {number}{extension}";
            if (taken.Add(candidate.Normalize(NormalizationForm.FormC))) return candidate;
        }
    }

    private static string FolderOf(SharedContext app) => Path.Combine(app.Folder, "Dropped");

    /// <summary>Some apps go on using files that were dropped on them, so those stay for a while.</summary>
    public static void CleanUp(SharedContext app)
    {
        if (!Directory.Exists(FolderOf(app))) return;
        foreach (var old in new DirectoryInfo(FolderOf(app)).EnumerateDirectories())
            if (DateTime.UtcNow - old.LastWriteTimeUtc > TimeSpan.FromDays(1)) Storage.Discard(old.FullName);
    }

    /// <summary>
    /// Downloads the files, if that has not happened yet. Returns those that arrived. For the thread
    /// that everything else is on.
    /// </summary>
    public Task<IReadOnlyList<string>> Download()
    {
        return download ??= Start();

        async Task<IReadOnlyList<string>> Start()
        {
            Directory.CreateDirectory(folder);
            var files = Files;
            var transfer = app.Transfers.Download(
                staged.Select(entry => (files.PathOf(entry.Item), entry.Item, entry.Local)),
                files.Connection, StarportCore.Existing.Replace, Say("another app"), isForOtherApp: true);
            await transfer.End();
            return transfer.SavedFiles;
        }
    }

    /// <summary>Waits for the files. Not for the main thread, which has to go on working.</summary>
    internal IReadOnlyList<string> Fetch()
    {
        try { return context.Run(Download).GetAwaiter().GetResult(); }
        catch (Exception error)
        {
            Trace.TraceError($"Cannot get dropped files: {error}");
            return [];
        }
    }

    /// <summary>They were copied to where they belong.</summary>
    internal void Finished() => Storage.Discard(folder);

    /// <summary>Call when the user starts dragging, with what is going to be handed to other apps.</summary>
    public static async Task Start(DraggedFiles files, SharedContext app, DataPackage package)
    {
        var drag = new DragOut(files, app);
        Current = drag;
        // Whoever gets the files waits for them on a thread of ours. That must not be the main one,
        // so this is made where Windows is free to use any other.
        var stream = await Task.Run(() => Publish(drag.data = new(drag, () => !IsButtonDown)));
        Offer(stream, package);
    }

    /// <summary>Call when the user has let go of the files, wherever that was. They may still be on their way.</summary>
    public static void End()
    {
        if (Current?.data is { IsInOperation: false } data) data.Dispose();
        Current = null;
    }

    private static bool IsButtonDown
    {
        get
        {
            const int areSwapped = 23, left = 1, right = 2;
            return NativeMethods.GetAsyncKeyState(NativeMethods.GetSystemMetrics(areSwapped) != 0 ? right : left) < 0;
        }
    }

    private static unsafe nint Publish(FileDataObject data)
    {
        var pointer = new StrategyBasedComWrappers().GetOrCreateComInterfaceForObject(data, CreateComInterfaceFlags.None);
        nint stream;
        Marshal.ThrowExceptionForHR(
            NativeMethods.CoMarshalInterThreadInterfaceInStream(NativeMethods.DataObjectId, pointer, &stream));
        Marshal.Release(pointer);
        return stream;
    }

    private static unsafe void Offer(nint stream, DataPackage package)
    {
        nint data;
        Marshal.ThrowExceptionForHR(
            NativeMethods.CoGetInterfaceAndReleaseStream(stream, NativeMethods.DataObjectId, &data));
        try
        {
            var provider = (IDataObjectProvider)new StrategyBasedComWrappers().GetOrCreateObjectForComInstance(
                ((IWinRTObject)package).NativeObject.ThisPtr, CreateObjectFlags.UniqueInstance);
            Marshal.ThrowExceptionForHR(provider.SetDataObject(data));
        }
        finally { Marshal.Release(data); }
    }
}

/// <summary>What other apps get to see of a drag.</summary>
[GeneratedComClass]
internal sealed unsafe partial class FileDataObject(DragOut drag, Func<bool> isDropped)
    : IDataObject, IDataObjectAsyncCapability, IDisposable
{
    /// <summary>
    /// Things that Windows wants to be kept here, such as the picture next to the pointer. Locked, as
    /// calls come on any thread.
    /// </summary>
    private readonly List<(DataFormat Format, DataMedium Medium)> others = [];

    public bool IsInOperation { get; private set; }

    public void Dispose()
    {
        lock (others)
        {
            foreach (var (_, medium) in others)
            {
                var copy = medium;
                NativeMethods.ReleaseStgMedium(&copy);
            }
            others.Clear();
        }
    }

    private static bool IsFiles(DataFormat* format) =>
        format->Format == NativeMethods.FileDropFormat && (format->Medium & DataFormat.Global) != 0;

    private int Find(DataFormat* format)
    {
        var (wanted, aspect, medium) = (format->Format, format->Aspect, format->Medium);
        return others.FindIndex(other =>
            other.Format.Format == wanted && other.Format.Aspect == aspect && (other.Format.Medium & medium) != 0);
    }

    public int GetData(DataFormat* format, DataMedium* medium)
    {
        *medium = default;
        if (!IsFiles(format))
        {
            lock (others)
            {
                var index = Find(format);
                if (index < 0) return NativeMethods.WrongFormat;
                var stored = others[index].Medium;
                return NativeMethods.CopyStgMedium(&stored, medium);
            }
        }
        // Many ask while the files are still being dragged, just to know what they are called.
        var paths = IsInOperation || isDropped() ? drag.Fetch() : drag.Paths;
        if (paths.Count == 0) return NativeMethods.Cancelled;
        *medium = new() { Medium = DataFormat.Global, Handle = List(paths) };
        return 0;
    }

    /// <summary>In the form that Windows has been using for this since 1992.</summary>
    private static nint List(IReadOnlyList<string> paths)
    {
        const int header = 20;
        var text = string.Concat(paths.Select(path => path + "\0")) + "\0";
        const uint movable = 2, zeroed = 0x40;
        var handle = NativeMethods.GlobalAlloc(movable | zeroed, (nuint)(header + text.Length * sizeof(char)));
        var start = (byte*)NativeMethods.GlobalLock(handle);
        *(int*)start = header;
        // Two bytes per character.
        *(int*)(start + 16) = 1;
        text.CopyTo(new Span<char>(start + header, text.Length));
        _ = NativeMethods.GlobalUnlock(handle);
        return handle;
    }

    public int QueryGetData(DataFormat* format)
    {
        lock (others) return IsFiles(format) || Find(format) >= 0 ? 0 : NativeMethods.WrongFormat;
    }

    public int SetData(DataFormat* format, DataMedium* medium, int release)
    {
        var kept = *medium;
        if (release == 0)
        {
            var result = NativeMethods.CopyStgMedium(medium, &kept);
            if (result < 0) return result;
        }
        lock (others)
        {
            var index = Find(format);
            if (index >= 0)
            {
                var old = others[index].Medium;
                NativeMethods.ReleaseStgMedium(&old);
                others.RemoveAt(index);
            }
            others.Add((*format with { Device = 0 }, kept));
        }
        return 0;
    }

    public int EnumFormatEtc(uint direction, nint* result)
    {
        const uint get = 1;
        *result = 0;
        if (direction != get) return NativeMethods.NotSupported;
        DataFormat files = new()
        {
            Format = NativeMethods.FileDropFormat, Aspect = DataFormat.Content, Index = -1, Medium = DataFormat.Global,
        };
        DataFormat[] formats;
        lock (others) formats = [files, .. others.Select(other => other.Format)];
        fixed (DataFormat* first = formats)
            return NativeMethods.SHCreateStdEnumFmtEtc((uint)formats.Length, first, result);
    }

    public int GetDataHere(DataFormat* format, DataMedium* medium) => NativeMethods.NotSupported;
    public int DAdvise(DataFormat* format, uint flags, nint sink, uint* connection) => NativeMethods.NoAdvice;
    public int DUnadvise(uint connection) => NativeMethods.NoAdvice;
    public int EnumDAdvise(nint* result) => NativeMethods.NoAdvice;

    public int GetCanonicalFormatEtc(DataFormat* format, DataFormat* result)
    {
        *result = *format with { Device = 0 };
        const int same = 0x40130;
        return same;
    }

    // Lets Explorer go on working while it waits.

    public int SetAsyncMode(int isAsync) => 0;

    public int GetAsyncMode(int* isAsync)
    {
        *isAsync = 1;
        return 0;
    }

    public int StartOperation(nint reserved)
    {
        IsInOperation = true;
        return 0;
    }

    public int InOperation(int* isRunning)
    {
        *isRunning = IsInOperation ? 1 : 0;
        return 0;
    }

    public int EndOperation(int result, nint reserved, uint effects)
    {
        IsInOperation = false;
        if (result >= 0) drag.Finished();
        Dispose();
        return 0;
    }
}
