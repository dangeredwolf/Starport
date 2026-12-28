using Microsoft.UI.Input;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Windows.System;
using Windows.UI.Core;

namespace Starport;

/// <summary>Everything that can be done from a menu, a button or the keyboard.</summary>
internal enum Command
{
    Back, Forward, Up, Home, Refresh, Stop, EditAddress, Search,
    Open, OpenInNewTab, OpenInEditor, ShowOriginal, ShowInFolder, Download, DownloadTo, Rename, Delete, CopyPath, Properties,
    NewFolder, NewSymlink, NewVault, LockVault, Upload, UploadFolder, Paste, SelectAll,
    Connect, ImportBookmarks, NewTunnel, Disconnect, Synchronize, ShowInExplorer, OpenShell, Pin, Transfers, Sidebar,
    HiddenFiles, FoldersOnTop, Compact,
    NewTab, NewWindow, CloseTab, NextTab, PreviousTab, Settings, CheckForUpdates, About,
}

/// <param name="IsGlobal">Works wherever the focus is, even in a text box.</param>
internal sealed record Shortcut(VirtualKey Key, VirtualKeyModifiers Modifiers = VirtualKeyModifiers.None, bool IsGlobal = true)
{
    /// <summary>It has no name there. This is the key that has it on every keyboard, whatever else is on it.</summary>
    public const VirtualKey Comma = (VirtualKey)0xBC;

    public string Text
    {
        get
        {
            var text = "";
            if (Modifiers.HasFlag(VirtualKeyModifiers.Control)) text += Say("Ctrl+");
            if (Modifiers.HasFlag(VirtualKeyModifiers.Menu)) text += Say("Alt+");
            if (Modifiers.HasFlag(VirtualKeyModifiers.Shift)) text += Say("Shift+");
            return text + Key switch
            {
                VirtualKey.Back => Say("Backspace"),
                VirtualKey.Delete => Say("Del"),
                VirtualKey.Escape => Say("Esc"),
                VirtualKey.Left => Say("Left arrow"),
                VirtualKey.Right => Say("Right arrow"),
                VirtualKey.Up => Say("Up arrow"),
                Comma => ",",
                _ => Key.ToString(),
            };
        }
    }

    public static VirtualKeyModifiers CurrentModifiers
    {
        get
        {
            var modifiers = VirtualKeyModifiers.None;
            if (IsDown(VirtualKey.Control)) modifiers |= VirtualKeyModifiers.Control;
            if (IsDown(VirtualKey.Menu)) modifiers |= VirtualKeyModifiers.Menu;
            if (IsDown(VirtualKey.Shift)) modifiers |= VirtualKeyModifiers.Shift;
            return modifiers;
        }
    }

    public static bool IsDown(VirtualKey key) =>
        InputKeyboardSource.GetKeyStateForCurrentThread(key).HasFlag(CoreVirtualKeyStates.Down);
}

/// <param name="Shortcuts">The first is the one that is shown.</param>
internal sealed record CommandInfo(string Title, string? Glyph, params Shortcut[] Shortcuts)
{
    public string ToolTip => Shortcuts is [var first, ..] ? $"{Title.TrimEnd('…')} ({first.Text})" : Title.TrimEnd('…');
}

internal static class Commands
{
    private const VirtualKeyModifiers ctrl = VirtualKeyModifiers.Control;
    private const VirtualKeyModifiers alt = VirtualKeyModifiers.Menu;
    private const VirtualKeyModifiers shift = VirtualKeyModifiers.Shift;

    private static readonly Dictionary<Command, CommandInfo> all = new()
    {
        [Command.Back] = new(Say("Back"), "\uE72B", new(VirtualKey.Left, alt), new(VirtualKey.Back, IsGlobal: false), new(VirtualKey.GoBack)),
        [Command.Forward] = new(Say("Forward"), "\uE72A", new(VirtualKey.Right, alt), new(VirtualKey.GoForward)),
        [Command.Up] = new(Say("Up one level"), "\uE74A", new Shortcut(VirtualKey.Up, alt)),
        [Command.Home] = new(Say("Home folder"), "\uE80F", new Shortcut(VirtualKey.Home, alt)),
        [Command.Refresh] = new(Say("Refresh"), "\uE72C", new(VirtualKey.F5), new(VirtualKey.R, ctrl)),
        [Command.Stop] = new(Say("Stop"), "\uE711", new Shortcut(VirtualKey.Escape, IsGlobal: false)),
        [Command.EditAddress] = new(Say("Edit address"), null, new(VirtualKey.L, ctrl), new(VirtualKey.D, alt), new(VirtualKey.F4)),
        [Command.Search] = new(Say("Search"), "\uE721", new(VirtualKey.F, ctrl), new(VirtualKey.F3)),

        [Command.Open] = new(Say("Open"), "\uE8E5", new Shortcut(VirtualKey.Enter, IsGlobal: false)),
        [Command.OpenInNewTab] = new(Say("Open in new tab"), null, new Shortcut(VirtualKey.Enter, ctrl, false)),
        [Command.OpenInEditor] = new(Say("Open in editor"), "\uE943", new Shortcut(VirtualKey.O, ctrl | shift)),
        [Command.ShowOriginal] = new(Say("Show original"), "\uE8AD"),
        [Command.ShowInFolder] = new(Say("Open file location"), "\uE838"),
        [Command.Download] = new(Say("Download"), "\uE896", new Shortcut(VirtualKey.D, ctrl)),
        [Command.DownloadTo] = new(Say("Download to…"), "\uE838", new Shortcut(VirtualKey.D, ctrl | shift)),
        [Command.Rename] = new(Say("Rename"), "\uE8AC", new Shortcut(VirtualKey.F2, IsGlobal: false)),
        [Command.Delete] = new(Say("Delete"), "\uE74D", new Shortcut(VirtualKey.Delete, IsGlobal: false)),
        [Command.CopyPath] = new(Say("Copy path"), "\uE8C8", new Shortcut(VirtualKey.C, ctrl | shift, false)),

        [Command.Properties] = new(Say("Properties"), "\uE946", new Shortcut(VirtualKey.Enter, alt, false)),

        [Command.NewSymlink] = new(Say("New symbolic link…"), "\uE71B"),
        [Command.NewVault] = new(Say("New vault…"), "\uE72E"),
        [Command.LockVault] = new(Say("Lock vault"), "\uE72E"),
        [Command.NewFolder] = new(Say("New folder"), "\uE8F4", new Shortcut(VirtualKey.N, ctrl | shift)),
        [Command.Upload] = new(Say("Upload files…"), "\uE898", new Shortcut(VirtualKey.U, ctrl)),
        [Command.UploadFolder] = new(Say("Upload folder…"), "\uE8B7", new Shortcut(VirtualKey.U, ctrl | shift)),
        [Command.Paste] = new(Say("Paste"), "\uE77F", new Shortcut(VirtualKey.V, ctrl, false)),
        [Command.SelectAll] = new(Say("Select all"), "\uE8B3", new Shortcut(VirtualKey.A, ctrl, false)),

        [Command.Connect] = new(Say("Connect to a server…"), "\uE710", new Shortcut(VirtualKey.K, ctrl)),
        [Command.ImportBookmarks] = new(Say("Import bookmarks…"), "\uE8B5"),
        [Command.NewTunnel] = new(Say("New SSH tunnel…"), "\uE71B"),
        [Command.Disconnect] = new(Say("Disconnect"), "\uE8CD"),
        [Command.Synchronize] = new(Say("Synchronize…"), "\uE895"),
        [Command.ShowInExplorer] = new(Say("Show in File Explorer"), "\uEC50"),
        [Command.OpenShell] = new(Say("Open SSH session"), "\uE756"),
        [Command.Pin] = new(Say("Pin to sidebar"), "\uE718"),
        [Command.Transfers] = new(Say("Transfers"), "\uE8CB", new Shortcut(VirtualKey.J, ctrl)),
        [Command.Sidebar] = new(Say("Show servers"), "\uE700", new Shortcut(VirtualKey.B, ctrl)),

        [Command.HiddenFiles] = new(Say("Show hidden files"), null, new Shortcut(VirtualKey.H, ctrl)),
        [Command.FoldersOnTop] = new(Say("Keep folders on top"), null),
        [Command.Compact] = new(Say("Compact view"), null),

        [Command.NewTab] = new(Say("New tab"), "\uE710", new Shortcut(VirtualKey.T, ctrl)),
        [Command.NewWindow] = new(Say("New window"), "\uE78B", new Shortcut(VirtualKey.N, ctrl)),
        [Command.CloseTab] = new(Say("Close tab"), "\uE711", new(VirtualKey.W, ctrl), new(VirtualKey.F4, ctrl)),
        [Command.NextTab] = new(Say("Next tab"), null, new(VirtualKey.Tab, ctrl), new(VirtualKey.PageDown, ctrl)),
        [Command.PreviousTab] = new(Say("Previous tab"), null, new(VirtualKey.Tab, ctrl | shift), new(VirtualKey.PageUp, ctrl)),
        [Command.Settings] = new(Say("Settings"), "\uE713", new Shortcut(Shortcut.Comma, ctrl)),
        [Command.CheckForUpdates] = new(Say("Check for updates…"), "\uE895"),
        [Command.About] = new(Say("About Starport"), "\uE946"),
    };

    public static CommandInfo Info(this Command command) => all[command];

    /// <summary>What a key stands for right now.</summary>
    public static Command? For(VirtualKey key, bool isGlobal)
    {
        var modifiers = Shortcut.CurrentModifiers;
        foreach (var (command, info) in all)
            foreach (var shortcut in info.Shortcuts)
                if (shortcut.Key == key && shortcut.Modifiers == modifiers && shortcut.IsGlobal == isGlobal) return command;
        return null;
    }

    public static MenuFlyoutItem MenuItem(this Command command, MainWindow window, string? title = null)
    {
        var info = command.Info();
        var item = new MenuFlyoutItem { Text = title ?? info.Title, IsEnabled = window.IsPossible(command) };
        if (info.Glyph is { } glyph) item.Icon = new FontIcon { Glyph = glyph };
        // Only shown. Who listens to them is up to the window, where text boxes come first.
        if (info.Shortcuts is [var first, ..]) item.KeyboardAcceleratorTextOverride = first.Text;
        item.Click += (_, _) => window.Run(command);
        return item;
    }

    public static ToggleMenuFlyoutItem ToggleItem(this Command command, MainWindow window, bool isOn)
    {
        var info = command.Info();
        var item = new ToggleMenuFlyoutItem { Text = info.Title, IsChecked = isOn, IsEnabled = window.IsPossible(command) };
        if (info.Shortcuts is [var first, ..]) item.KeyboardAcceleratorTextOverride = first.Text;
        item.Click += (_, _) => window.Run(command);
        return item;
    }

    public static void Describe(this Command command, FrameworkElement element)
    {
        var info = command.Info();
        ToolTipService.SetToolTip(element, info.ToolTip);
        AutomationProperties.SetName(element, info.Title.TrimEnd('…'));
        if (info.Shortcuts is [var first, ..]) AutomationProperties.SetAcceleratorKey(element, first.Text);
    }
}
