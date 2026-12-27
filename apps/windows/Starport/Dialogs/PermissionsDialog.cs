using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using StarportCore;

namespace Starport;

/// <summary>Asks for permissions. They are there twice: as boxes to check, and as a number.</summary>
internal sealed class PermissionsDialog
{
    private const double width = 360;

    private readonly ContentDialog dialog;
    private readonly List<(uint Permission, CheckBox Box)> boxes = [];
    private readonly TextBox octal = new()
    {
        Header = Say("Octal"), PlaceholderText = Say("Mixed"), MaxLength = 4, Width = 120, HorizontalAlignment = HorizontalAlignment.Left,
    };
    private ModeEdit edit;

    /// <summary>Returns <c>null</c> if the user would rather not.</summary>
    public static async Task<ModeEdit?> Show(string title, ModeEdit edit, DialogQueue.Dialog show)
    {
        var permissions = new PermissionsDialog(title, edit);
        return await show(permissions.dialog) == ContentDialogResult.Primary ? permissions.edit : null;
    }

    private PermissionsDialog(string title, ModeEdit edit)
    {
        this.edit = edit;
        var parts = new StackPanel { Spacing = 16, Width = width };
        parts.Children.Add(Table());
        var special = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 16 };
        for (var i = 0; i < FilePermissions.Special.Count; i++)
            special.Children.Add(Box(FilePermissions.SpecialBit(i), FilePermissions.Special[i], isNamed: true));
        parts.Children.Add(special);
        parts.Children.Add(octal);
        dialog = new()
        {
            Title = new TextBlock { Text = title, TextWrapping = TextWrapping.Wrap, MaxWidth = width },
            Content = new ScrollViewer { Content = parts, HorizontalScrollMode = ScrollMode.Disabled },
            PrimaryButtonText = Say("Apply"), CloseButtonText = Say("Cancel"), DefaultButton = ContentDialogButton.Primary,
        };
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
            edit = edit.Toggling(permission);
            ShowBoxes();
            octal.Text = edit.Octal();
            dialog.IsPrimaryButtonEnabled = true;
        };
        boxes.Add((permission, box));
        return box;
    }

    /// <summary>Also comes, a little later, after the text was changed from here. That changes nothing.</summary>
    private void Typed()
    {
        var typed = edit.Typing(octal.Text);
        dialog.IsPrimaryButtonEnabled = typed is not null;
        if (typed is null) return;
        edit = typed;
        ShowBoxes();
    }

    private void ShowBoxes()
    {
        foreach (var (permission, box) in boxes) box.IsChecked = edit.IsOn(permission);
    }
}
