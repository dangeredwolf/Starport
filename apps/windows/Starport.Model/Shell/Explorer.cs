using System.Diagnostics;
using System.Runtime.InteropServices;

namespace Starport;

public static class Explorer
{
    /// <summary>Shows files in the folders they are in.</summary>
    public static unsafe void Reveal(IEnumerable<string> files)
    {
        foreach (var group in files.GroupBy(file => Path.GetDirectoryName(file)))
        {
            if (group.Key is null || Parse(group.Key) is not (not 0 and var folder)) continue;
            // They may have been moved since.
            var items = group.Select(Parse).Where(item => item != 0).ToArray();
            fixed (nint* first = items)
                NativeMethods.SHOpenFolderAndSelectItems(folder, (uint)items.Length, first, 0);
            foreach (var item in items) Marshal.FreeCoTaskMem(item);
            Marshal.FreeCoTaskMem(folder);
        }
    }

    /// <summary>Shows files in a folder, or only the folder if there are none.</summary>
    public static Task Show(string folder, IReadOnlyList<string> files)
    {
        // Explorer has a look at them first, for which our own drives need to ask the server.
        var result = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var thread = new Thread(() =>
        {
            try
            {
                if (files.Count > 0) Reveal(files);
                else Process.Start(new ProcessStartInfo(folder) { UseShellExecute = true })?.Dispose();
                result.SetResult();
            }
            catch (Exception error) { result.SetException(error); }
        }) { IsBackground = true };
        thread.SetApartmentState(ApartmentState.STA);
        thread.Start();
        return result.Task;
    }

    private static nint Parse(string path) =>
        NativeMethods.SHParseDisplayName(path, 0, out var item, 0, out _) >= 0 ? item : 0;
}
