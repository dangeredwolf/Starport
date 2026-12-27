using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Windows.Foundation;

namespace Starport;

/// <summary>The titles above the columns. A click sorts by one, and the lines between them can be dragged.</summary>
public sealed partial class FileListHeader : Panel
{
    private sealed record Cell(Column Column, Button Button, FontIcon Arrow, Splitter Splitter);

    private const double splitterWidth = 9;
    private readonly ColumnLayout columns = App.Current.Columns;
    private readonly Preferences preferences = App.Current.Context.Preferences;
    private readonly List<Cell> cells = [];

    /// <summary>Asks to make a column as wide as what is in it.</summary>
    internal event Action<Column>? FitRequested;

    public FileListHeader()
    {
        foreach (var column in columns.All)
        {
            var arrow = new FontIcon { FontSize = 8, Margin = new(6, 2, 0, 0) };
            var content = new StackPanel { Orientation = Orientation.Horizontal };
            content.Children.Add(new TextBlock { Text = column.Title, Style = (Style)Application.Current.Resources["FileHeaderStyle"] });
            content.Children.Add(arrow);
            var button = new Button
            {
                Content = content, Style = (Style)Application.Current.Resources["QuietButton"],
                HorizontalAlignment = HorizontalAlignment.Stretch, VerticalAlignment = VerticalAlignment.Stretch,
                HorizontalContentAlignment = column.IsNumber ? HorizontalAlignment.Right : HorizontalAlignment.Left,
                VerticalContentAlignment = VerticalAlignment.Center, Padding = new(column.Key == SortKey.Name ? 12 : 8, 0, 8, 0),
                CornerRadius = new(0),
            };
            button.Click += (_, _) => SortBy(column);
            var splitter = new Splitter { Width = splitterWidth };
            splitter.Children.Add(new Border
            {
                Width = 1, Margin = new(0, 6, 0, 6), Style = (Style)Application.Current.Resources["FileHeaderLineStyle"],
            });
            var width = 0.0;
            splitter.Started += () => width = column.Width;
            splitter.Moved += distance => columns.Resize(column, width + distance);
            splitter.Ended += columns.Save;
            splitter.DoubleTapped += (_, _) => FitRequested?.Invoke(column);
            cells.Add(new(column, button, arrow, splitter));
        }
        foreach (var cell in cells) Children.Add(cell.Button);
        foreach (var cell in cells) Children.Add(cell.Splitter);
        ContextRequested += (_, request) =>
        {
            var menu = new MenuFlyout();
            foreach (var column in columns.All)
            {
                var item = new ToggleMenuFlyoutItem
                {
                    Text = column.Title, IsChecked = column.IsVisible, IsEnabled = column.Key != SortKey.Name,
                };
                item.Click += (_, _) => columns.Toggle(column);
                menu.Items.Add(item);
            }
            if (request.TryGetPosition(this, out var point)) menu.ShowAt(this, point);
            else menu.ShowAt(this);
            request.Handled = true;
        };
        Update();
    }

    internal void Update()
    {
        var (key, isDescending) = (preferences.Values.SortKey, preferences.Values.SortsDescending);
        foreach (var (column, button, arrow, splitter) in cells)
        {
            button.Visibility = splitter.Visibility = column.IsVisible ? Visibility.Visible : Visibility.Collapsed;
            arrow.Visibility = column.Key == key ? Visibility.Visible : Visibility.Collapsed;
            arrow.Glyph = isDescending ? "\uE70D" : "\uE70E";
            AutomationProperties.SetName(
                button,
                column.Key != key ? column.Title
                    : isDescending ? Say($"{column.Title}, descending") : Say($"{column.Title}, ascending"));
        }
        InvalidateMeasure();
    }

    private void SortBy(Column column)
    {
        var values = preferences.Values;
        // What is latest or largest is usually what somebody is looking for.
        var isDescending = values.SortKey == column.Key
            ? !values.SortsDescending : column.Key is SortKey.Modified or SortKey.Size;
        preferences.Values = values with { SortKey = column.Key, SortsDescending = isDescending };
    }

    protected override Size MeasureOverride(Size available)
    {
        foreach (var (column, button, _, splitter) in cells)
        {
            button.Measure(new(column.Width, available.Height));
            splitter.Measure(new(splitterWidth, available.Height));
        }
        return new(columns.Width + splitterWidth, available.Height);
    }

    protected override Size ArrangeOverride(Size final)
    {
        var x = 0.0;
        foreach (var (column, button, _, splitter) in cells)
        {
            if (!column.IsVisible) continue;
            button.Arrange(new(x, 0, column.Width, final.Height));
            x += column.Width;
            splitter.Arrange(new(x - (splitterWidth + 1) / 2, 0, splitterWidth, final.Height));
        }
        return final;
    }
}
