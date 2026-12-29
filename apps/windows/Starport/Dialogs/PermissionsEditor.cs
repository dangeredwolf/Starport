using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using StarportCore;

namespace Starport;

/// <summary>Permissions to change. They are there twice: as boxes to check, and as a number.</summary>
internal sealed class PermissionsEditor
{
    private readonly List<(uint Permission, CheckBox Box)> boxes = [];
    private readonly TextBox octal = new()
    {
        Header = Say("Octal"), PlaceholderText = Say("Mixed"), MaxLength = 4, Width = 120, HorizontalAlignment = HorizontalAlignment.Left,
    };

    public ModeEdit Edit { get; private set; }
    public StackPanel Content { get; } = new() { Spacing = 16 };

    /// <summary>Whether the number is one.</summary>
    public event Action<bool>? ValidityChanged;

    public PermissionsEditor(ModeEdit edit)
    {
        Edit = edit;
        Content.Children.Add(Table());
        var special = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 16 };
        for (var i = 0; i < FilePermissions.Special.Count; i++)
            special.Children.Add(Box(FilePermissions.SpecialBit(i), FilePermissions.Special[i], isNamed: true));
        Content.Children.Add(special);
        Content.Children.Add(octal);
        ShowBoxes();
        octal.Text = edit.Octal();
        octal.TextChanged += (_, _) => Typed();
    }

    private Grid Table()
    {
        var table = new Grid { ColumnSpacing = 8 };
        table.RowDefinitions.Add(new() { Height = GridLength.Auto });
        table.ColumnDefinitions.Add(new() { Width = new(1, GridUnitType.Star) });
        for (var column = 0; column < FilePermissions.Rights.Count; column++)
        {
            table.ColumnDefinitions.Add(new() { Width = new(1, GridUnitType.Star) });
            Place(Label(FilePermissions.Rights[column], HorizontalAlignment.Center), 0, column + 1);
        }
        for (var row = 0; row < FilePermissions.Classes.Count; row++)
        {
            table.RowDefinitions.Add(new() { Height = GridLength.Auto });
            Place(Label(FilePermissions.Classes[row], HorizontalAlignment.Left), row + 1, 0);
            for (var column = 0; column < FilePermissions.Rights.Count; column++)
            {
                var name = $"{FilePermissions.Classes[row]}: {FilePermissions.Rights[column]}";
                var box = Box(FilePermissions.Bit(row, column), name, isNamed: false);
                box.HorizontalAlignment = HorizontalAlignment.Center;
                Place(box, row + 1, column + 1);
            }
        }
        return table;

        void Place(FrameworkElement element, int row, int column)
        {
            Grid.SetRow(element, row);
            Grid.SetColumn(element, column);
            table.Children.Add(element);
        }
    }

    private static TextBlock Label(string text, HorizontalAlignment alignment) => new()
    {
        Text = text, HorizontalAlignment = alignment, VerticalAlignment = VerticalAlignment.Center, Opacity = 0.8,
    };

    private CheckBox Box(uint permission, string name, bool isNamed)
    {
        // They are as wide as if all of them had a text otherwise.
        var box = new CheckBox { MinWidth = 0, Padding = isNamed ? new(8, 5, 0, 0) : new(0) };
        if (isNamed) box.Content = name;
        else AutomationProperties.SetName(box, name);
        box.Click += (_, _) =>
        {
            // Whatever the box has made of the click itself.
            Edit = Edit.Toggling(permission);
            ShowBoxes();
            octal.Text = Edit.Octal();
            ValidityChanged?.Invoke(true);
        };
        boxes.Add((permission, box));
        return box;
    }

    /// <summary>Also comes, a little later, after the text was changed from here. That changes nothing.</summary>
    private void Typed()
    {
        var typed = Edit.Typing(octal.Text);
        ValidityChanged?.Invoke(typed is not null);
        if (typed is null) return;
        Edit = typed;
        ShowBoxes();
    }

    private void ShowBoxes()
    {
        foreach (var (permission, box) in boxes) box.IsChecked = Edit.IsOn(permission);
    }
}
