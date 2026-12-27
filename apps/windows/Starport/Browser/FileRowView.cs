using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Controls.Primitives;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using Windows.Foundation;
using Windows.System;

namespace Starport;

/// <summary>A row that stays the same while what is known about the file changes.</summary>
public sealed partial class FileRow
{
    internal FileItem Item { get; set; }
    internal FileRow(FileItem item) => Item = item;
    public override string ToString() => Item.Name;
}

/// <summary>What a row looks like. Lines up with the columns of the header.</summary>
public sealed partial class FileRowView : Panel
{
    private const double margin = 12, iconSize = 16, iconGap = 8, locationGap = 12;

    private readonly Border highlight = new() { CornerRadius = new(4), Visibility = Visibility.Collapsed };
    private readonly Image icon = new() { Width = iconSize, Height = iconSize };
    private readonly TextBlock name = new() { TextTrimming = TextTrimming.CharacterEllipsis };
    /// <summary>Which folder it was found in.</summary>
    private readonly TextBlock location = new()
    {
        TextTrimming = TextTrimming.CharacterEllipsis, Style = (Style)Application.Current.Resources["FileValueStyle"],
    };
    private readonly Dictionary<SortKey, TextBlock> values = [];
    private readonly ColumnLayout columns = App.Current.Columns;
    private TextBox? editor;

    internal FileItem? Item { get; private set; }

    public FileRowView()
    {
        // So that the mouse is noticed between the texts as well.
        Background = new SolidColorBrush(Microsoft.UI.Colors.Transparent);
        highlight.Background = (Brush)Application.Current.Resources["AccentFillColorSelectedTextBackgroundBrush"];
        highlight.Opacity = 0.4;
        name.IsTextTrimmedChanged += (_, _) => ShowToolTip();
        location.IsTextTrimmedChanged += (_, _) => ShowToolTip();
        Children.Add(highlight);
        Children.Add(icon);
        Children.Add(name);
        Children.Add(location);
        foreach (var column in columns.All.Skip(1))
        {
            var text = new TextBlock
            {
                TextTrimming = TextTrimming.CharacterEllipsis,
                Style = (Style)Application.Current.Resources["FileValueStyle"],
            };
            if (column.IsNumber) text.TextAlignment = TextAlignment.Right;
            values[column.Key] = text;
            Children.Add(text);
        }
    }

    internal void Show(FileItem item)
    {
        if (Item?.Key != item.Key) EndEditing();
        Item = item;
        name.Text = item.Name;
        location.Text = item.Location ?? "";
        ShowToolTip();
        // Both have to fit.
        InvalidateMeasure();
        foreach (var column in columns.All.Skip(1))
            values[column.Key].Text = column.IsVisible ? column.TextOf(item) : "";
        icon.Opacity = item.IsHidden ? 0.5 : 1;
        ShowIcon(item);
        AutomationProperties.SetName(this, item.Name);
    }

    private void ShowToolTip() => ToolTipService.SetToolTip(this, !name.IsTextTrimmed && !location.IsTextTrimmed ? null
        : location.Text.Length > 0 ? $"{name.Text}\n{location.Text}" : name.Text);

    private async void ShowIcon(FileItem item)
    {
        var size = (int)Math.Round(iconSize * (XamlRoot?.RasterizationScale ?? 1));
        icon.Source = IconCache.Find(item, size);
        if (icon.Source is not null) return;
        var source = await IconCache.For(item, size);
        // The row may be showing something else by now.
        if (Item == item) icon.Source = source;
    }

    internal void ColumnsChanged()
    {
        if (Item is { } item) Show(item);
        InvalidateMeasure();
    }

    /// <summary>For something that is dragged over it.</summary>
    internal bool IsHighlighted
    {
        set => highlight.Visibility = value ? Visibility.Visible : Visibility.Collapsed;
    }

    /// <summary>Whether a point is on the icon or the name, and not in the space around them.</summary>
    internal bool IsOnName(Point point) =>
        point.X >= margin - 4 && point.X <= margin + iconSize + iconGap + name.ActualWidth + 4 && point.X <= columns.All[0].Width;

    internal bool IsEditing => editor is not null;

    /// <summary>Lets the user type another name. Calls back with it, unless they think better of it.</summary>
    internal void Edit(Action<string?> done)
    {
        if (Item is not { } item || editor is not null) return;
        var box = new TextBox
        {
            Text = item.Name, Padding = new(6, 2, 6, 2), MinHeight = 0, VerticalContentAlignment = VerticalAlignment.Center,
            IsSpellCheckEnabled = false, Tag = done,
        };
        AutomationProperties.SetName(box, Say("New name"));
        editor = box;
        name.Visibility = location.Visibility = Visibility.Collapsed;
        Children.Add(box);
        box.Loaded += (_, _) =>
        {
            // There is no need for a button to clear it, which only covers the name.
            if (VisualTree.Find<Button>(box, "DeleteButton") is { } clear) (clear.MinWidth, clear.MaxWidth) = (0, 0);
            box.Focus(FocusState.Programmatic);
            // Not the extension, which should stay.
            var length = item.IsFolder || item.Extension.Length == 0 ? item.Name.Length : item.Name.Length - item.Extension.Length - 1;
            box.Select(0, length);
        };
        box.KeyDown += (_, key) =>
        {
            // The list has other uses for most keys.
            key.Handled = true;
            if (key.Key == VirtualKey.Enter) Finish(box.Text);
            if (key.Key == VirtualKey.Escape) Finish(null);
        };
        box.LostFocus += (_, _) =>
        {
            // Its own context menu takes the focus away as well, but only for a while.
            if (FocusManager.GetFocusedElement(XamlRoot) is not (Popup or FlyoutPresenter or AppBarButton)) Finish(box.Text);
        };

        void Finish(string? text)
        {
            if (editor != box) return;
            EndEditing();
            done(text);
        }
    }

    internal void EndEditing()
    {
        if (editor is not { } box) return;
        editor = null;
        Children.Remove(box);
        name.Visibility = location.Visibility = Visibility.Visible;
    }

    protected override Size MeasureOverride(Size available)
    {
        var height = double.IsInfinity(available.Height) ? 32 : available.Height;
        highlight.Measure(new(columns.Width, height));
        icon.Measure(new(iconSize, iconSize));
        var width = Math.Max(0, columns.All[0].Width - margin - iconSize - iconGap - 8);
        name.Measure(new(location.Text.Length > 0 ? width * 0.65 : width, height));
        location.Measure(new(Math.Max(0, width - name.DesiredSize.Width - locationGap), height));
        editor?.Measure(new(Math.Max(0, columns.All[0].Width - margin - iconSize - 4), height));
        foreach (var column in columns.All.Skip(1))
        {
            if (column.IsVisible) values[column.Key].Measure(new(Math.Max(0, column.Width - 16), height));
            values[column.Key].Visibility = column.IsVisible ? Visibility.Visible : Visibility.Collapsed;
        }
        return new(columns.Width, height);
    }

    protected override Size ArrangeOverride(Size final)
    {
        highlight.Arrange(new(0, 0, final.Width, final.Height));
        icon.Arrange(new(margin, (final.Height - iconSize) / 2, iconSize, iconSize));
        var start = margin + iconSize + iconGap;
        var width = Math.Max(0, columns.All[0].Width - start - 8);
        name.Arrange(new(start, Middle(name), Math.Min(name.DesiredSize.Width, width), name.DesiredSize.Height));
        var end = Math.Min(name.DesiredSize.Width, width) + locationGap;
        location.Arrange(new(start + end, Middle(location), Math.Max(0, width - end), location.DesiredSize.Height));
        if (editor is { } box) box.Arrange(new(start - 7, Middle(box), Math.Max(0, columns.All[0].Width - start + 3), box.DesiredSize.Height));
        var x = columns.All[0].Width;
        foreach (var column in columns.Visible.Skip(1))
        {
            var text = values[column.Key];
            text.Arrange(new(x + 8, Middle(text), Math.Max(0, column.Width - 16), text.DesiredSize.Height));
            x += column.Width;
        }
        return final;

        double Middle(UIElement element) => Math.Round((final.Height - element.DesiredSize.Height) / 2);
    }
}
