using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Automation.Peers;
using Microsoft.UI.Xaml.Controls;
using StarportCore;

namespace Starport;

/// <summary>Shows what there is to know about files and folders, and asks for permissions if they have any.</summary>
internal sealed class PropertiesDialog
{
    private const double width = 400;

    private readonly FileProperties properties;
    private readonly PermissionsEditor? permissions;
    private readonly Grid details = new() { ColumnSpacing = 16, Margin = new(0, -4, 0, -4) };
    private readonly TextBlock size = Value();
    private readonly TextBlock contains = Value();
    private readonly ProgressRing progress = new() { Width = 16, Height = 16, VerticalAlignment = VerticalAlignment.Center };
    private readonly TextBlock note = new() { TextWrapping = TextWrapping.Wrap, Opacity = 0.8 };
    private readonly List<(TextBlock Label, FrameworkElement Value)> measured = [];
    private readonly ContentDialog dialog;

    /// <summary>Returns the permissions to set, or <c>null</c> if they should stay as they are.</summary>
    public static async Task<ModeEdit?> Show(FileProperties properties, DialogQueue.Dialog show)
    {
        var shown = new PropertiesDialog(properties);
        properties.Changed += shown.ShowSize;
        try { return await show(shown.dialog) == ContentDialogResult.Primary ? shown.permissions?.Edit : null; }
        finally { properties.Changed -= shown.ShowSize; }
    }

    private PropertiesDialog(FileProperties properties)
    {
        this.properties = properties;
        details.ColumnDefinitions.Add(new() { Width = GridLength.Auto });
        details.ColumnDefinitions.Add(new() { Width = new(1, GridUnitType.Star) });
        AddText(Say("Type"), properties.Kind);
        AddText(Say("Location"), properties.Location);
        var sizeRow = new Grid { ColumnSpacing = 8 };
        sizeRow.ColumnDefinitions.Add(new() { Width = new(1, GridUnitType.Star) });
        sizeRow.ColumnDefinitions.Add(new() { Width = GridLength.Auto });
        Grid.SetColumn(progress, 1);
        sizeRow.Children.Add(size);
        sizeRow.Children.Add(progress);
        AutomationProperties.SetName(progress, Say("Calculating…"));
        measured.Add((Add(Say("Size"), sizeRow), sizeRow));
        measured.Add((Add(Say("Contains"), contains), contains));
        AddText(Say("Modified"), properties.Modified);
        // Whoever cannot see it change is told when something is missing.
        AutomationProperties.SetLiveSetting(note, AutomationLiveSetting.Polite);

        var parts = new StackPanel { Spacing = 16, Width = width };
        parts.Children.Add(details);
        parts.Children.Add(note);
        dialog = new()
        {
            Title = new TextBlock { Text = Say($"Properties of {properties.What}"), TextWrapping = TextWrapping.Wrap, MaxWidth = width },
            Content = new ScrollViewer { Content = parts, HorizontalScrollMode = ScrollMode.Disabled },
            CloseButtonText = Say("Close"), DefaultButton = ContentDialogButton.Close,
        };
        if (properties.Permissions is { } edit)
        {
            permissions = new PermissionsEditor(edit);
            permissions.ValidityChanged += isValid => dialog.IsPrimaryButtonEnabled = isValid;
            parts.Children.Add(Heading());
            parts.Children.Add(permissions.Content);
            (dialog.PrimaryButtonText, dialog.CloseButtonText) = (Say("Apply"), Say("Cancel"));
            dialog.DefaultButton = ContentDialogButton.Primary;
        }
        else if (properties.PermissionsProblem is { } problem)
        {
            parts.Children.Add(Heading());
            parts.Children.Add(new TextBlock { Text = problem, TextWrapping = TextWrapping.Wrap });
        }
        ShowSize();
    }

    private static TextBlock Heading()
    {
        var heading = new TextBlock
            { Text = Say("Permissions"), Style = (Style)Application.Current.Resources["BodyStrongTextBlockStyle"] };
        AutomationProperties.SetHeadingLevel(heading, AutomationHeadingLevel.Level2);
        return heading;
    }

    private static TextBlock Value(string text = "") =>
        new() { Text = text, TextWrapping = TextWrapping.Wrap, IsTextSelectionEnabled = true };

    private void AddText(string name, string? text)
    {
        if (text is not null) Add(name, Value(text));
    }

    private TextBlock Add(string name, FrameworkElement value)
    {
        var label = new TextBlock { Text = name, Opacity = 0.8 };
        var row = details.RowDefinitions.Count;
        details.RowDefinitions.Add(new() { Height = GridLength.Auto });
        // Unlike the spacing of rows, this goes away along with what is hidden.
        label.Margin = value.Margin = new(0, 4, 0, 4);
        Grid.SetRow(label, row);
        Grid.SetRow(value, row);
        Grid.SetColumn(value, 1);
        details.Children.Add(label);
        details.Children.Add(value);
        return label;
    }

    private void ShowSize()
    {
        string?[] texts = [properties.Size, properties.Contains];
        (size.Text, contains.Text) = (texts[0] ?? "", texts[1] ?? "");
        for (var i = 0; i < texts.Length; i++)
        {
            var visibility = texts[i] is null ? Visibility.Collapsed : Visibility.Visible;
            (measured[i].Label.Visibility, measured[i].Value.Visibility) = (visibility, visibility);
        }
        progress.IsActive = properties.Contents.IsRunning;
        note.Text = properties.Note ?? "";
        note.Visibility = properties.Note is null ? Visibility.Collapsed : Visibility.Visible;
    }
}
