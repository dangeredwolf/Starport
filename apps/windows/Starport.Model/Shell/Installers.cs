using System.Diagnostics;

namespace Starport;

/// <summary>What an update comes in.</summary>
internal static class Installers
{
    /// <summary>
    /// Whether it says itself that it has a later version than this one. An old installer has a valid signature as
    /// well, and must not bring back what was fixed since.
    /// </summary>
    public static bool IsNewer(string path, Version current)
    {
        try
        {
            var found = FileVersionInfo.GetVersionInfo(path);
            return new Version(found.FileMajorPart, found.FileMinorPart, found.FileBuildPart)
                > new Version(current.Major, current.Minor, Math.Max(current.Build, 0));
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            Trace.TraceError($"Cannot look at the update: {error}");
            return false;
        }
    }
}
