namespace Starport;

/// <summary>What a server can look like in the sidebar, if the user prefers something else than the usual icon.</summary>
/// <param name="Id">What it is saved as, in all apps. Nothing for the usual one.</param>
/// <param name="Glyph">In Segoe Fluent Icons, and also in Segoe MDL2 Assets, which Windows 10 has instead.</param>
public sealed record ServerIcon(string? Id, string Title, string Glyph)
{
    /// <summary>All that there are to choose from. The first is the usual one.</summary>
    public static IReadOnlyList<ServerIcon> All { get; } =
    [
        new(null, Say("Automatic"), ""),
        new("server", Say("Server"), "\uE968"),
        new("desktop", Say("Desktop computer"), "\uE977"),
        new("laptop", Say("Laptop"), "\uE7F8"),
        new("drive", Say("Hard drive"), "\uEDA2"),
        new("database", Say("Database"), "\uE965"),
        new("bucket", Say("Bucket"), "\uE719"),
        new("cloud", Say("Cloud"), "\uE753"),
        new("globe", Say("Globe"), "\uE774"),
        new("network", Say("Network"), "\uEC27"),
        new("home", Say("Home"), "\uE80F"),
        new("office", Say("Office"), "\uEC06"),
        new("work", Say("Briefcase"), "\uE821"),
        new("terminal", Say("Terminal"), "\uE756"),
        new("code", Say("Code"), "\uE943"),
        new("package", Say("Package"), "\uE7B8"),
        new("lock", Say("Lock"), "\uE72E"),
        new("photos", Say("Photos"), "\uE8B9"),
        new("movies", Say("Movies"), "\uE8B2"),
        new("music", Say("Music"), "\uEC4F"),
        new("books", Say("Books"), "\uE8F1"),
        new("games", Say("Games"), "\uE7FC"),
        new("star", Say("Star"), "\uE734"),
    ];

    /// <summary>The usual one stands in for those that only a newer version knows.</summary>
    public static ServerIcon Of(SavedServer server) => All.FirstOrDefault(icon => icon.Id == server.Icon) ?? All[0];

    /// <summary>For screen readers.</summary>
    public override string ToString() => Title;
}
