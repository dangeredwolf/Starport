using System.Collections.Concurrent;
using System.Diagnostics;
using System.Runtime.InteropServices.WindowsRuntime;
using Microsoft.UI.Xaml.Media.Imaging;

namespace Starport;

/// <summary>Icons of files as something that can be put on the screen. Asks Windows once for each kind.</summary>
internal static class IconCache
{
    private static readonly Dictionary<(string Key, int Size), Task<WriteableBitmap?>> icons = [];

    /// <summary>An icon that is there already, or nothing.</summary>
    public static WriteableBitmap? Find(FileItem item, int size) =>
        icons.TryGetValue((Icons.KeyFor(item), size), out var icon) && icon.IsCompletedSuccessfully ? icon.Result : null;

    /// <summary>The size is in pixels of the screen.</summary>
    public static Task<WriteableBitmap?> For(FileItem item, int size) =>
        Get(Icons.KeyFor(item), size, () => Icons.For(item, size));

    public static Task<WriteableBitmap?> ForFolder(int size) => Get("/folder", size, () => Icons.ForFolder(size));

    public static async Task<BitmapSource?> For(Opener opener, int size)
    {
        // Apps from the Store come with pictures instead.
        if (Path.GetExtension(opener.IconPath).Equals(".png", StringComparison.OrdinalIgnoreCase))
            return File.Exists(opener.IconPath)
                ? new BitmapImage(new Uri(opener.IconPath)) { DecodePixelWidth = size } : null;
        return await Get(
            $"{opener.IconPath}|{opener.IconIndex}", size,
            () => Icons.FromProgram(opener.IconPath, opener.IconIndex, size));
    }

    private static Task<WriteableBitmap?> Get(string key, int size, Func<Picture?> make)
    {
        // If there was none, perhaps there is more luck this time.
        if (icons.TryGetValue((key, size), out var known) && !(known.IsCompleted && known.Result is null)) return known;
        return icons[(key, size)] = Make();

        async Task<WriteableBitmap?> Make()
        {
            // Files can do without, so this never fails.
            try { return await Ask(make) is { } picture ? Convert(picture) : null; }
            catch (Exception error)
            {
                Trace.TraceError($"Cannot get the icon of {key}: {error}");
                return null;
            }
        }
    }

    private static readonly BlockingCollection<Action> questions = [];

    /// <summary>One after the other, on a thread that is only there for this.</summary>
    public static Task<Picture?> Ask(Func<Picture?> make)
    {
        if (worker is null)
        {
            worker = new Thread(() =>
            {
                foreach (var question in questions.GetConsumingEnumerable()) question();
            }) { IsBackground = true, Name = "Icons" };
            worker.SetApartmentState(ApartmentState.STA);
            worker.Start();
        }
        var answer = new TaskCompletionSource<Picture?>(TaskCreationOptions.RunContinuationsAsynchronously);
        questions.Add(() =>
        {
            try { answer.SetResult(make()); }
            catch (Exception error) { answer.SetException(error); }
        });
        return answer.Task;
    }

    private static Thread? worker;

    private static WriteableBitmap Convert(Picture picture)
    {
        var bitmap = new WriteableBitmap(picture.Size, picture.Size);
        picture.Pixels.CopyTo(bitmap.PixelBuffer);
        bitmap.Invalidate();
        return bitmap;
    }
}
