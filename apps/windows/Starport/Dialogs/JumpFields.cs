using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using StarportCore;

namespace Starport;

/// <summary>Asks which SSH servers to go through: a choice, and somewhere to type if it takes that.</summary>
internal sealed class JumpFields
{
    private readonly JumpChoices choices;
    private readonly ComboBox choice = new() { HorizontalAlignment = HorizontalAlignment.Stretch };
    private readonly TextBox other = new() { IsSpellCheckEnabled = false, PlaceholderText = "user@host:port" };
    private readonly TextBlock route = new()
    {
        TextWrapping = TextWrapping.Wrap, Opacity = 0.8, Visibility = Visibility.Collapsed,
        Style = (Style)Application.Current.Resources["CaptionTextBlockStyle"],
    };

    public StackPanel Panel { get; } = new() { Spacing = 8 };

    public event Action? Changed;

    /// <param name="otherTitle">What to call a server that is not in the list.</param>
    public JumpFields(string title, string otherTitle, JumpChoices choices)
    {
        this.choices = choices;
        choice.Header = title;
        other.Header = otherTitle;
        ToolTipService.SetToolTip(other, Say("Separate several servers with commas. SSH aliases work as well."));
        choice.ItemsSource = choices.Titles();
        choice.SelectedIndex = (int)choices.Selected();
        other.Text = choices.Typed();
        AutomationProperties.SetLiveSetting(route, Microsoft.UI.Xaml.Automation.Peers.AutomationLiveSetting.Polite);
        Panel.Children.Add(choice);
        Panel.Children.Add(other);
        Panel.Children.Add(route);
        ShowOther();
        choice.SelectionChanged += (_, _) =>
        {
            ShowOther();
            if (IsOther) other.Focus(FocusState.Programmatic);
            Changed?.Invoke();
        };
        other.TextChanged += (_, _) => Changed?.Invoke();
    }

    private bool IsOther => choice.SelectedIndex == choice.Items.Count - 1;

    private void ShowOther() => other.Visibility = IsOther ? Visibility.Visible : Visibility.Collapsed;

    /// <summary>Fails if something was typed that makes no sense, or nothing at all.</summary>
    public Jump[] Read() => choices.Through((uint)Math.Max(choice.SelectedIndex, 0), other.Text);

    /// <summary>The same, but nothing in that case.</summary>
    public Jump[]? Entered
    {
        get
        {
            try { return Read(); }
            catch (StarportException) { return null; }
        }
    }

    /// <summary>Where it all leads, if that is not obvious.</summary>
    public void ShowRoute(string? text)
    {
        route.Text = text ?? "";
        route.Visibility = text is null ? Visibility.Collapsed : Visibility.Visible;
    }
}
