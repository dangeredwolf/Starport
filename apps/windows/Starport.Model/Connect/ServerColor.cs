namespace Starport;

/// <summary>What color the icon of a server can have, if the user prefers something else than the usual one.</summary>
/// <param name="Id">What it is saved as, in all apps. Nothing for the usual one.</param>
public sealed record ServerColor(string? Id, string Title)
{
    /// <summary>All that there are to choose from. The first is the usual one.</summary>
    public static IReadOnlyList<ServerColor> All { get; } =
    [
        new(null, Say("Automatic")),
        new("red", Say("Red")),
        new("orange", Say("Orange")),
        new("yellow", Say("Yellow")),
        new("green", Say("Green")),
        new("teal", Say("Teal")),
        new("blue", Say("Blue")),
        new("purple", Say("Purple")),
        new("pink", Say("Pink")),
        new("gray", Say("Gray")),
    ];

    /// <summary>The usual one stands in for those that only a newer version knows.</summary>
    public static ServerColor Of(SavedServer server) => All.FirstOrDefault(color => color.Id == server.IconColor) ?? All[0];

    /// <summary>A dot in that color, to choose it by.</summary>
    public string Glyph => Id is null ? "" : "\uEA3B";

    /// <summary>The style in App.xaml that has the color for each theme. Empty for the usual one.</summary>
    public string Style => Id is null ? "" : $"Server{char.ToUpperInvariant(Id[0])}{Id[1..]}";

    /// <summary>For screen readers.</summary>
    public override string ToString() => Title;
}
