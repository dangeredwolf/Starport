using System.Collections.Concurrent;
using System.Diagnostics;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Text.Json.Serialization.Metadata;

namespace Starport;

[JsonSourceGenerationOptions(
    PropertyNamingPolicy = JsonKnownNamingPolicy.CamelCase, WriteIndented = true,
    DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull)]
[JsonSerializable(typeof(List<SavedServer>))]
[JsonSerializable(typeof(Dictionary<string, HashSet<string>>))]
[JsonSerializable(typeof(PreferenceValues))]
[JsonSerializable(typeof(WorkingCopy))]
internal sealed partial class Json : JsonSerializerContext;

/// <summary>Files that are either written completely or not at all.</summary>
internal static class Storage
{
    /// <summary>There is something in these that nobody has seen, so it must not be overwritten.</summary>
    private static readonly ConcurrentDictionary<string, bool> unread = new();

    public static void Save<T>(string path, T value, JsonTypeInfo<T> type)
    {
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        var temporary = path + ".new";
        using (var file = File.Create(temporary))
        {
            JsonSerializer.Serialize(file, value, type);
            file.Flush(flushToDisk: true);
        }
        if (unread.ContainsKey(path)) SetAside(path);
        File.Move(temporary, path, overwrite: true);
    }

    private static void SetAside(string path)
    {
        if (File.Exists(path))
            File.Move(path, $"{Path.ChangeExtension(path, null)} (damaged){Path.GetExtension(path)}", overwrite: true);
        unread.TryRemove(path, out _);
    }

    public static T Load<T>(string path, JsonTypeInfo<T> type)
    {
        using var file = File.OpenRead(path);
        return JsonSerializer.Deserialize(file, type) ?? throw new JsonException("The file says null.");
    }

    /// <summary>
    /// What is in the file, if there is one. One that makes no sense is moved out of the way, so
    /// that the next save does not destroy what may be repairable. One that cannot be read stays until
    /// then, as the next time may be better.
    /// </summary>
    public static T? LoadIfPossible<T>(string path, JsonTypeInfo<T> type) where T : class
    {
        try
        {
            return Load(path, type);
        }
        catch (Exception error) when (error is FileNotFoundException or DirectoryNotFoundException)
        {
            return null;
        }
        catch (Exception error)
        {
            Trace.TraceError($"Cannot read {path}: {error}");
            unread[path] = true;
            if (error is IOException or UnauthorizedAccessException) return null;
            try { SetAside(path); }
            catch (Exception problem) when (problem is IOException or UnauthorizedAccessException)
            {
                Trace.TraceError($"Cannot move {path}: {problem}");
            }
            return null;
        }
    }

    /// <summary>Removes a folder and all that is in it. If that does not work, it stays.</summary>
    public static void Discard(string folder)
    {
        try { Directory.Delete(folder, recursive: true); }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            Trace.TraceError($"Cannot remove {folder}: {error}");
        }
    }
}
