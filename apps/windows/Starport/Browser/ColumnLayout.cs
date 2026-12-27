namespace Starport;

internal sealed class Column(SortKey key, string title, double width, double narrowest = 60)
{
    public SortKey Key { get; } = key;
    public string Title { get; } = title;
    public double Width { get; set; } = width;
    public bool IsVisible { get; set; } = true;
    public double Narrowest { get; } = narrowest;
    /// <summary>Numbers are easier to compare when they end at the same place.</summary>
    public bool IsNumber => Key == SortKey.Size;

    public string TextOf(FileItem item) => Key switch
    {
        SortKey.Modified => item.Modified is { } date ? Format.Date(date) : "",
        SortKey.Kind => FileKinds.Describe(item),
        SortKey.Size => item is { IsFolder: false, Size: { } size } ? Format.Size(size) : "",
        SortKey.Permissions => item.Permissions ?? "",
        _ => item.Name,
    };
}

/// <summary>The columns of file lists, the same in every window.</summary>
internal sealed class ColumnLayout
{
    private const double widest = 1200;
    private readonly Preferences preferences;

    public IReadOnlyList<Column> All { get; } =
    [
        new(SortKey.Name, Say("Name"), 320, 120),
        new(SortKey.Modified, Say("Date modified"), 150),
        new(SortKey.Kind, Say("Type"), 170),
        new(SortKey.Size, Say("Size"), 90),
        new(SortKey.Permissions, Say("Permissions"), 100) { IsVisible = false },
    ];

    public IEnumerable<Column> Visible => All.Where(column => column.IsVisible);
    public double Width => Visible.Sum(column => column.Width);

    public event Action? Changed;

    public ColumnLayout(Preferences preferences)
    {
        this.preferences = preferences;
        foreach (var saved in preferences.Values.Columns ?? [])
        {
            if (All.FirstOrDefault(column => column.Key == saved.Key) is not { } column) continue;
            column.Width = Math.Clamp(saved.Width, column.Narrowest, widest);
            column.IsVisible = saved.IsVisible || column.Key == SortKey.Name;
        }
    }

    public void Resize(Column column, double width)
    {
        column.Width = Math.Clamp(Math.Round(width), column.Narrowest, widest);
        Changed?.Invoke();
    }

    public void Toggle(Column column)
    {
        column.IsVisible = !column.IsVisible;
        Changed?.Invoke();
        Save();
    }

    public void Save() => preferences.Values = preferences.Values with
    {
        Columns = [.. All.Select(column => new ColumnPreference(column.Key, column.Width, column.IsVisible))],
    };
}
