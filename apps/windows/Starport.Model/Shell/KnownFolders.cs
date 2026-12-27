using System.Runtime.InteropServices;

namespace Starport;

public static class KnownFolders
{
    private static readonly Guid downloads = new("374DE290-123F-4565-9164-39C4925E467B");

    /// <summary>People move it to other drives, so its name alone does not lead there.</summary>
    public static string Downloads
    {
        get
        {
            var result = NativeMethods.SHGetKnownFolderPath(downloads, 0, 0, out var path);
            try
            {
                if (result >= 0 && Marshal.PtrToStringUni(path) is { } folder) return folder;
            }
            finally { Marshal.FreeCoTaskMem(path); }
            return Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), "Downloads");
        }
    }
}
