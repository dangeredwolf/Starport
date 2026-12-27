using System.Globalization;

namespace Starport;

/// <summary>Numbers as Windows writes them.</summary>
public static class Format
{
    public static unsafe string Size(ulong bytes)
    {
        const int length = 32;
        var text = stackalloc char[length];
        return NativeMethods.StrFormatByteSizeEx(bytes, NativeMethods.RoundToNearest, text, length) >= 0
            ? new string(text) : Bytes(bytes);
    }

    /// <summary>How much of it is done, in bytes.</summary>
    public static string Part(ulong bytesDone, ulong bytes)
    {
        var (done, all) = (Size(bytesDone), Size(bytes));
        return Say($"{done} of {all}");
    }

    public static string Count(ulong count) => count.ToString("N0", CultureInfo.CurrentCulture);

    private static string Bytes(ulong bytes)
    {
        var count = Count(bytes);
        return Say(bytes, $"{count} byte", $"{count} bytes");
    }

    public static string Items(int items)
    {
        var count = Count((ulong)items);
        return Say(items, $"{count} item", $"{count} items");
    }

    public static string Quoted(string name) => Say($"“{name}”");

    /// <summary>The name if it is only one, or how many there are.</summary>
    public static string NameOrCount<T>(IReadOnlyList<T> all, Func<T, string> name) =>
        all is [var only] ? Quoted(name(only)) : Items(all.Count);

    public static string Date(DateTimeOffset date) => date.LocalDateTime.ToString("g", CultureInfo.CurrentCulture);

    public static string Time(DateTimeOffset date) => date.LocalDateTime.ToString("t", CultureInfo.CurrentCulture);

    /// <summary>With only the largest unit, as this is a guess anyway.</summary>
    public static string TimeLeft(TimeSpan time)
    {
        var (seconds, minutes, hours) = (Math.Round(time.TotalSeconds), Math.Round(time.TotalMinutes), Math.Round(time.TotalHours));
        return time switch
        {
            { TotalMinutes: < 1 } => Say($"{seconds} sec left"),
            { TotalHours: < 1 } => Say($"{minutes} min left"),
            _ => Say($"{hours} hr left"),
        };
    }

    public static string Capitalized(string text) =>
        text.Length == 0 ? text : char.ToUpper(text[0], CultureInfo.CurrentCulture) + text[1..];
}
