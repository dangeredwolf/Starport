using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using StarportCore;
using Windows.System;

namespace Starport;

/// <summary>A folder on the way to the one that is shown.</summary>
public sealed partial record Crumb(string Title, RemotePath Path)
{
    /// <summary>What it is called for those who listen to it.</summary>
    public override string ToString() => Title;
}

/// <summary>Where the tab is, one folder after the other. Turns into a text box to go somewhere else.</summary>
public sealed partial class AddressBar : UserControl
{
    private BrowserView? view;
    private Location? shown;

    public AddressBar()
    {
        InitializeComponent();
        AutomationProperties.SetName(Crumbs, Say("Path"));
        AutomationProperties.SetName(Box, Say("Address"));
        Box.PlaceholderText = Say("Address, like sftp://user@example.com");
        Crumbs.ItemClicked += (_, click) => view?.Browser.Open(((Crumb)click.Item).Path);
        Frame.Tapped += (_, tap) =>
        {
            // The folders themselves are buttons.
            if (FindCrumb(tap.OriginalSource) is null) Edit();
        };
        Box.KeyDown += (_, key) =>
        {
            if (key.Key == VirtualKey.Enter) Go();
            else if (key.Key == VirtualKey.Escape) StopEditing();
            else return;
            key.Handled = true;
        };
        Box.LostFocus += (_, _) =>
        {
            if (shown is not null && FocusManager.GetFocusedElement(XamlRoot) is not (AppBarButton or FlyoutPresenter)) HideBox();
        };
        Crumbs.AllowDrop = true;
        Crumbs.DragOver += (_, drag) =>
        {
            if (view is not null && FindCrumb(drag.OriginalSource) is { } crumb)
                view.Drops.Accept(drag, view.Files.Connection, crumb.Path);
        };
        Crumbs.Drop += async (_, drop) =>
        {
            if (view is { } target && FindCrumb(drop.OriginalSource) is { } crumb)
                await target.Drops.Take(drop, target.Files, crumb.Path);
        };
    }

    private Crumb? FindCrumb(object source)
    {
        for (var element = source as DependencyObject; element is not null && element != Crumbs;
             element = VisualTreeHelper.GetParent(element))
        {
            if (element is TextBlock { Tag: Crumb crumb }) return crumb;
            if (element is BreadcrumbBarItem { Content: Crumb content }) return content;
        }
        return null;
    }

    internal void Show(BrowserView view)
    {
        var location = view.Browser.State is BrowserState.Empty ? null : view.Browser.Location;
        var isOther = this.view != view;
        if (!isOther && location == shown) return;
        (this.view, shown) = (view, location);
        var root = location?.Server.Title ?? "";
        Crumbs.ItemsSource = location is null ? null
            : location.Folder is null ? new List<Crumb> { new(root, RemotePath.Root) }
            : location.Folder.Ancestry().Select(folder => new Crumb(folder.IsRoot ? root : folder.DisplayName, folder)).ToList();
        if (location is null)
        {
            Box.Text = "";
            Box.Visibility = Visibility.Visible;
            Frame.Visibility = Visibility.Collapsed;
        }
        else HideBox();
    }

    internal void Edit()
    {
        if (view is null) return;
        if (shown is { } location) Box.Text = location.Folder?.Text ?? "";
        Box.Visibility = Visibility.Visible;
        Frame.Visibility = Visibility.Collapsed;
        Box.Focus(FocusState.Programmatic);
        Box.SelectAll();
    }

    private void HideBox()
    {
        Box.Visibility = Visibility.Collapsed;
        Frame.Visibility = Visibility.Visible;
    }

    private void StopEditing()
    {
        if (shown is null) Box.Text = "";
        else HideBox();
        view?.FocusContent();
    }

    private void Go()
    {
        if (view is not { } target) return;
        var text = Box.Text.Trim();
        // Without anything to be relative to, it can only be a server.
        if (shown is null && text.Length > 0 && !text.Contains("://") && !text.StartsWith(@"\\"))
            text = "sftp://" + text;
        var address = SavedServer.FromAddress(text);
        if (shown is null && address is null) return;
        StopEditing();
        if (address is not null)
        {
            if (!target.Browser.OpenAddress(address)) target.Window.Connect(address, target);
        }
        else target.Browser.Open(text);
    }
}
