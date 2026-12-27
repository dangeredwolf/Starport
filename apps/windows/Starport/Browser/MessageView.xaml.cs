using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;

namespace Starport;

/// <summary>Says why there are no files to see, and offers to do something about it.</summary>
public sealed partial class MessageView : UserControl
{
    internal event Action? ActionChosen;

    public MessageView()
    {
        InitializeComponent();
        Action.Click += (_, _) => ActionChosen?.Invoke();
    }

    internal void Show(Message message)
    {
        var isLoading = message.Kind == MessageKind.Loading;
        Icon.Glyph = message.Kind switch
        {
            MessageKind.Server => "\uE968",
            MessageKind.Stopped => "\uEA39",
            MessageKind.Untrusted => "\uE83D",
            _ => "\uE7BA",
        };
        Icon.Visibility = isLoading ? Visibility.Collapsed : Visibility.Visible;
        Ring.Visibility = isLoading ? Visibility.Visible : Visibility.Collapsed;
        Ring.IsActive = isLoading;
        Title.Text = message.Title;
        Detail.Text = message.Detail;
        Detail.Visibility = message.Detail.Length > 0 ? Visibility.Visible : Visibility.Collapsed;
        // Lists of failed login attempts are easier to read lined up.
        Detail.HorizontalTextAlignment = message.Detail.Contains('\n') ? TextAlignment.Left : TextAlignment.Center;
        Action.Content = message.Action;
        Action.Style = message.Kind == MessageKind.Server
            ? (Style)Application.Current.Resources["AccentButtonStyle"] : (Style)Application.Current.Resources["DefaultButtonStyle"];
    }
}
