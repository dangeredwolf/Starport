using Microsoft.UI.Xaml.Controls;
using StarportCore;

namespace Starport;

/// <summary>What opens when something is clicked with the right mouse button.</summary>
internal static class Menus
{
    public static MenuFlyout ForSelection(MainWindow window, FileList files)
    {
        var menu = new MenuFlyout();
        menu.Items.Add(Command.Open.MenuItem(window));
        if (files.Selection is [{ IsFolder: true }]) menu.Items.Add(Command.OpenInNewTab.MenuItem(window));
        if (files.FilesToOpen is { Count: > 0 } names) AddApps(menu, window, files, names);
        if (files.Selection.All(item => item.IsFolder)) AddFolderEditor(menu, window);
        if (window.IsPossible(Command.ShowInFolder)) menu.Items.Add(Command.ShowInFolder.MenuItem(window));
        if (window.IsPossible(Command.ShowOriginal)) menu.Items.Add(Command.ShowOriginal.MenuItem(window));
        menu.Items.Add(new MenuFlyoutSeparator());
        menu.Items.Add(Command.Rename.MenuItem(window));
        menu.Items.Add(new MenuFlyoutSeparator());
        menu.Items.Add(Command.Download.MenuItem(window));
        menu.Items.Add(Command.DownloadTo.MenuItem(window));
        menu.Items.Add(new MenuFlyoutSeparator());
        menu.Items.Add(Command.Delete.MenuItem(window));
        menu.Items.Add(new MenuFlyoutSeparator());
        menu.Items.Add(Command.CopyPath.MenuItem(window));
        if (files.CanCopyLink) AddLinks(menu, files);
        if (files.CanCalculateHashes) AddHashes(menu, files);
        menu.Items.Add(Command.ShowInExplorer.MenuItem(window));
        if (files.Selection.All(item => item.IsFolder))
        {
            menu.Items.Add(new MenuFlyoutSeparator());
            AddPin(menu, window);
        }
        menu.Items.Add(new MenuFlyoutSeparator());
        menu.Items.Add(Command.Properties.MenuItem(window));
        return menu;
    }

    public static MenuFlyout ForFolder(MainWindow window)
    {
        var menu = new MenuFlyout();
        menu.Items.Add(Command.Refresh.MenuItem(window));
        menu.Items.Add(new MenuFlyoutSeparator());
        menu.Items.Add(Command.NewFolder.MenuItem(window));
        if (window.IsPossible(Command.NewSymlink)) menu.Items.Add(Command.NewSymlink.MenuItem(window));
        if (window.IsPossible(Command.NewVault)) menu.Items.Add(Command.NewVault.MenuItem(window));
        if (window.IsPossible(Command.LockVault)) menu.Items.Add(Command.LockVault.MenuItem(window));
        menu.Items.Add(new MenuFlyoutSeparator());
        menu.Items.Add(Command.Upload.MenuItem(window));
        menu.Items.Add(Command.UploadFolder.MenuItem(window));
        menu.Items.Add(Command.Paste.MenuItem(window));
        menu.Items.Add(Command.Synchronize.MenuItem(window));
        menu.Items.Add(new MenuFlyoutSeparator());
        AddFolderEditor(menu, window);
        menu.Items.Add(Command.ShowInExplorer.MenuItem(window));
        AddPin(menu, window);
        menu.Items.Add(new MenuFlyoutSeparator());
        var view = new MenuFlyoutSubItem { Text = Say("View"), Icon = new FontIcon { Glyph = "\uE890" } };
        AddView(view.Items, window);
        menu.Items.Add(view);
        var sort = new MenuFlyoutSubItem { Text = Say("Sort by"), Icon = new FontIcon { Glyph = "\uE8CB" } };
        AddSorting(sort.Items);
        menu.Items.Add(sort);
        return menu;
    }

    private static void AddLinks(MenuFlyout menu, FileList files)
    {
        var links = new MenuFlyoutSubItem { Text = Say("Copy link"), Icon = new FontIcon { Glyph = "\uE71B" } };
        foreach (var (title, hours) in new[]
            { (Say("Valid for 1 hour"), 1), (Say("Valid for 1 day"), 24), (Say("Valid for 7 days"), 7 * 24) })
        {
            var item = new MenuFlyoutItem { Text = title };
            item.Click += (_, _) => files.CreateLink(hours, BrowserView.Copy);
            links.Items.Add(item);
        }
        menu.Items.Add(links);
    }

    private static void AddHashes(MenuFlyout menu, FileList files)
    {
        var hashes = new MenuFlyoutSubItem { Text = Say("Calculate hash"), Icon = new FontIcon { Glyph = "\uE8EF" } };
        foreach (var algorithm in Functions.HashAlgorithms())
        {
            var item = new MenuFlyoutItem { Text = Functions.HashName(algorithm) };
            item.Click += (_, _) => files.CalculateHashes(algorithm).Forget();
            hashes.Items.Add(item);
        }
        menu.Items.Add(hashes);
    }

    private static void AddPin(MenuFlyout menu, MainWindow window)
    {
        var isPinned = window.Selected?.ArePinned == true;
        var item = Command.Pin.MenuItem(window, isPinned ? Say("Unpin from sidebar") : null);
        if (isPinned) item.Icon = new FontIcon { Glyph = "\uE77A" };
        menu.Items.Add(item);
    }

    /// <summary>Whoever has none does not need to know that there could be one.</summary>
    private static void AddFolderEditor(MenuFlyout menu, MainWindow window)
    {
        if (Editors.FolderEditor(App.Current.Context.Preferences) is not { } editor) return;
        var item = Command.OpenInEditor.MenuItem(window, Say($"Open in {editor.Name}"));
        ShowIcon(item, editor, window);
        menu.Items.Add(item);
    }

    public static void AddView(IList<MenuFlyoutItemBase> items, MainWindow window)
    {
        var preferences = App.Current.Context.Preferences;
        items.Add(Command.HiddenFiles.ToggleItem(window, preferences.Settings.ShowHiddenFiles));
        items.Add(Command.FoldersOnTop.ToggleItem(window, preferences.Settings.FoldersOnTop));
        items.Add(Command.Compact.ToggleItem(window, preferences.Values.IsCompact));
    }

    public static void AddSorting(IList<MenuFlyoutItemBase> items)
    {
        var preferences = App.Current.Context.Preferences;
        foreach (var column in App.Current.Columns.All)
        {
            var item = new RadioMenuFlyoutItem
            {
                Text = column.Title, GroupName = "Key", IsChecked = preferences.Values.SortKey == column.Key,
            };
            item.Click += (_, _) => preferences.Values = preferences.Values with { SortKey = column.Key };
            items.Add(item);
        }
        items.Add(new MenuFlyoutSeparator());
        foreach (var isDescending in new[] { false, true })
        {
            var item = new RadioMenuFlyoutItem
            {
                Text = isDescending ? Say("Descending") : Say("Ascending"), GroupName = "Direction",
                IsChecked = preferences.Values.SortsDescending == isDescending,
            };
            item.Click += (_, _) => preferences.Values = preferences.Values with { SortsDescending = isDescending };
            items.Add(item);
        }
    }

    private static void AddApps(MenuFlyout menu, MainWindow window, FileList files, IReadOnlyList<string> names)
    {
        var preferences = App.Current.Context.Preferences;
        // Those that can open all of them.
        var openers = names.Select(FileItem.ExtensionOf).Distinct().Take(10)
            .Select(extension => Editors.All("file" + (extension.Length > 0 ? "." + extension : "")))
            .Aggregate((all, others) => [.. all.Where(others.Contains)]);

        var with = new MenuFlyoutSubItem { Text = Say("Open with"), Icon = new FontIcon { Glyph = "\uE7AC" } };
        foreach (var opener in openers)
        {
            var item = new MenuFlyoutItem { Text = opener.Name };
            ShowIcon(item, opener, window);
            item.Click += (_, _) => files.Open(opener).Forget();
            with.Items.Add(item);
        }
        if (with.Items.Count > 0) with.Items.Add(new MenuFlyoutSeparator());
        var other = new MenuFlyoutItem { Text = Say("Choose another app…"), IsEnabled = names.Count == 1 };
        other.Click += (_, _) => files.Prepare(file => Opener.Ask(file, window.Handle));
        with.Items.Add(other);
        menu.Items.Add(with);

        var always = new MenuFlyoutSubItem { Text = Say("Always open with") };
        var chosen = names.Select(name => Editors.Chosen(name, preferences)).ToList();
        always.Items.Add(Choice(Say("What suits the file"), null, chosen.TrueForAll(opener => opener is null)));
        foreach (var opener in openers.Union(chosen.OfType<Opener>()))
            always.Items.Add(Choice(opener.Name, opener, chosen.TrueForAll(opener.Equals)));
        always.Items.Add(new MenuFlyoutSeparator());
        var browse = new MenuFlyoutItem { Text = Say("Choose an app on this PC…") };
        browse.Click += async (_, _) =>
        {
            if (await Pickers.Program(window.AppWindow.Id) is { } program) AlwaysOpen(new(program));
        };
        always.Items.Add(browse);
        menu.Items.Add(always);

        MenuFlyoutItemBase Choice(string title, Opener? opener, bool isChecked)
        {
            var item = new RadioMenuFlyoutItem { Text = title, GroupName = "Always", IsChecked = isChecked };
            item.Click += (_, _) => AlwaysOpen(opener);
            return item;
        }

        void AlwaysOpen(Opener? opener)
        {
            Editors.Choose(opener, names, preferences);
            files.Open(opener).Forget();
        }
    }

    private static async void ShowIcon(MenuFlyoutItem item, Opener opener, MainWindow window)
    {
        var size = (int)(16 * (window.Content.XamlRoot?.RasterizationScale ?? 1));
        if (await IconCache.For(opener, size) is { } icon) item.Icon = new ImageIcon { Source = icon };
    }
}
