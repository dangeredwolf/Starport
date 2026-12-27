using System.Globalization;
using System.Runtime.CompilerServices;
using System.Text;
using StarportCore;

namespace Starport;

/// <summary>
/// What is said to the user, in their language. The English text is in the code, and is also what translations are
/// found by. They are in crates/starport-text/po, together with those of the core and the Linux app.
/// </summary>
public static class Localization
{
    /// <summary>Decides on the language of Windows, if we know it. Nothing may be said before this.</summary>
    public static void Start()
    {
        // The core decides, as it says things as well.
        var language = Functions.SetLanguages([.. Wanted(CultureInfo.CurrentUICulture)]);
        IsRightToLeft = CultureInfo.GetCultureInfo(language.Replace('_', '-')).TextInfo.IsRightToLeft;
    }

    /// <summary>Whether windows are the other way around in the language that Starport speaks.</summary>
    public static bool IsRightToLeft { get; private set; }

    /// <summary>A text without anything to fill in, such as <c>Say("Cancel")</c>.</summary>
    public static string Say(string text) => Functions.Localize(text);

    /// <summary>
    /// A text with values in it, such as <c>Say($"Couldn't open “{item.Name}”")</c>. Translators get to see
    /// “{name}”, which is the last name in the braces. So there must not be two that end the same.
    /// </summary>
    public static string Say(Phrase phrase) => phrase.Fill(Functions.Localize(phrase.Text));

    /// <summary>
    /// A text that depends on a number, such as <c>Say(files.Count, $"{files.Count} file", $"{files.Count} files")</c>.
    /// Languages have up to six forms, and some use the first one for more than 1. So the number has to be in both.
    /// </summary>
    public static string Say(ulong count, Phrase one, Phrase other) =>
        other.Fill(Functions.LocalizePlural(one.Text, other.Text, count));

    public static string Say(int count, Phrase one, Phrase other) => Say((ulong)count, one, other);

    /// <summary>First the culture itself, and then those that it is a special case of.</summary>
    private static IEnumerable<string> Wanted(CultureInfo culture)
    {
        for (; culture.Name.Length > 0; culture = culture.Parent) yield return culture.Name;
    }
}

/// <summary>The compiler makes these of interpolated strings. They remember what was in the braces.</summary>
[InterpolatedStringHandler]
public readonly struct Phrase(int literalLength, int formattedCount)
{
    private readonly StringBuilder text = new(literalLength + 8 * formattedCount);
    private readonly List<(string Name, string Value)> values = new(formattedCount);

    internal string Text => text.ToString();

    public void AppendLiteral(string part) => text.Append(part);

    public void AppendFormatted<T>(
        T value, string? format = null, [CallerArgumentExpression(nameof(value))] string expression = "")
    {
        var name = NameIn(expression);
        text.Append('{').Append(name).Append('}');
        values.Add((name, value is IFormattable number
            ? number.ToString(format, CultureInfo.CurrentCulture) : value?.ToString() ?? ""));
    }

    /// <summary>Puts the values where their names are, in one go, as they may look like names themselves.</summary>
    internal string Fill(string translation)
    {
        var filled = new StringBuilder(translation.Length + 16 * values.Count);
        for (var at = 0; at < translation.Length;)
        {
            var end = translation[at] == '{' ? translation.IndexOf('}', at) : -1;
            var found = end < 0 ? -1 : IndexOf(translation.AsSpan(at + 1, end - at - 1));
            filled.Append(found < 0 ? translation.AsSpan(at, 1) : values[found].Value);
            at = found < 0 ? at + 1 : end + 1;
        }
        return filled.ToString();
    }

    private int IndexOf(ReadOnlySpan<char> name)
    {
        for (var index = 0; index < values.Count; index++)
            if (name.SequenceEqual(values[index].Name)) return index;
        return -1;
    }

    /// <summary>
    /// The last name in an expression, the way it is written in Rust: <c>Format.Size(totals.BytesDone)</c> is
    /// “bytes_done”. The tests of starport-text do the same to collect all texts.
    /// </summary>
    internal static string NameIn(string expression)
    {
        var end = expression.Length;
        while (end > 0 && !IsPartOfName(expression[end - 1])) end--;
        var start = end;
        while (start > 0 && IsPartOfName(expression[start - 1])) start--;
        var name = new StringBuilder(end - start + 4);
        foreach (var letter in expression.AsSpan(start, end - start))
        {
            if (char.IsAsciiLetterUpper(letter) && name.Length > 0) name.Append('_');
            name.Append(char.ToLowerInvariant(letter));
        }
        return name.ToString();

        static bool IsPartOfName(char letter) => char.IsAsciiLetterOrDigit(letter) || letter == '_';
    }
}
