using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;

namespace Starport;

internal static class QuestionDialog
{
    private const double width = 420;

    public static async Task<Answer> Show(Question question, DialogQueue.Dialog show, CancellationToken cancellation)
    {
        var dialog = new ContentDialog
        {
            // Not wider than the rest, which would be centered below it otherwise.
            Title = new TextBlock { Text = question.Title, TextWrapping = TextWrapping.Wrap, MaxWidth = width },
            CloseButtonText = question.Cancel,
            DefaultButton = ContentDialogButton.Close,
        };
        var parts = new StackPanel { Spacing = 16, Width = width };
        int? chosen = null;
        if (question.Text.Length > 0)
            parts.Children.Add(new TextBlock
            {
                Text = question.Text, TextWrapping = TextWrapping.Wrap, IsTextSelectionEnabled = true,
            });
        if (question.Link is { } link)
            parts.Children.Add(new HyperlinkButton
            {
                Content = new TextBlock { Text = link.Title, TextWrapping = TextWrapping.Wrap },
                NavigateUri = new(link.Address), Padding = new(0),
            });
        if (question.Evidence is { } evidence) parts.Children.Add(Evidence(evidence.Title, evidence.Text));

        TextBox? text = null;
        PasswordBox? password = null;
        if (question.Field is { } field)
        {
            // What it is for has been said in the title.
            if (field.IsSecret) password = new() { Password = field.Text };
            else text = new() { Text = field.Text };
            Control box = password is null ? text! : password;
            AutomationProperties.SetName(box, field.Label);
            if (password is not null) password.PlaceholderText = field.Label;
            if (text is not null) text.PlaceholderText = field.Label;
            parts.Children.Add(box);
            box.Loaded += (_, _) => box.Focus(FocusState.Programmatic);
        }
        CheckBox? option = null;
        if (question.Option is not null)
            option = new() { Content = question.Option, IsChecked = question.IsOptionOn };

        if (question.Choices is [{ Detail: null } only])
        {
            dialog.PrimaryButtonText = only.Title;
            if (!question.IsRisky) dialog.DefaultButton = ContentDialogButton.Primary;
            if (option is not null) parts.Children.Add(option);
        }
        else if (question.Choices.Count > 0)
        {
            var choices = new StackPanel { Spacing = 4 };
            for (var i = 0; i < question.Choices.Count; i++)
            {
                var index = i;
                var button = ChoiceButton(question.Choices[i]);
                button.Click += (_, _) =>
                {
                    chosen = index;
                    dialog.Hide();
                };
                choices.Children.Add(button);
            }
            // To be decided before choosing, so not below.
            if (option is not null) parts.Children.Add(option);
            parts.Children.Add(choices);
        }
        dialog.Content = parts.Children.Count == 0 ? null : new ScrollViewer
        {
            Content = parts, HorizontalScrollMode = ScrollMode.Disabled,
            // The bar lies on top of what is there otherwise.
            Padding = new(0, 0, 4, 0),
        };

        if (cancellation.IsCancellationRequested) return Answer.Cancelled;
        var dispatcher = dialog.DispatcherQueue;
        var isOpen = true;
        using var registration = cancellation.Register(() => dispatcher.TryEnqueue(() =>
        {
            if (isOpen) dialog.Hide();
        }));
        ContentDialogResult result;
        try { result = await show(dialog); }
        finally { isOpen = false; }
        if (cancellation.IsCancellationRequested) return Answer.Cancelled;
        if (result == ContentDialogResult.Primary) chosen = 0;
        return new(chosen, password?.Password ?? text?.Text ?? "", option?.IsChecked == true);
    }

    private static Button ChoiceButton(Choice choice)
    {
        var content = new StackPanel { Spacing = 2 };
        content.Children.Add(new TextBlock { Text = choice.Title, FontWeight = FontWeights.SemiBold });
        if (choice.Detail is { } detail)
            content.Children.Add(new TextBlock
            {
                Text = detail, TextWrapping = TextWrapping.Wrap,
                Style = (Style)Application.Current.Resources["CaptionTextBlockStyle"], Opacity = 0.8,
            });
        var button = new Button
        {
            Content = content, Padding = new(12, 10, 12, 10), HorizontalAlignment = HorizontalAlignment.Stretch,
            HorizontalContentAlignment = HorizontalAlignment.Left,
        };
        AutomationProperties.SetName(button, choice.Title);
        if (choice.Detail is not null) AutomationProperties.SetHelpText(button, choice.Detail);
        return button;
    }

    private static StackPanel Evidence(string title, string text)
    {
        var parts = new StackPanel { Spacing = 4 };
        if (title.Length > 0)
            parts.Children.Add(new TextBlock
            {
                Text = title, Style = (Style)Application.Current.Resources["CaptionTextBlockStyle"], Opacity = 0.8,
            });
        var isList = text.Contains('\n');
        var box = new TextBox
        {
            Text = text, IsReadOnly = true, TextWrapping = TextWrapping.Wrap, AcceptsReturn = isList, MaxHeight = 280,
        };
        // Characters that look alike matter when comparing.
        if (!isList) box.FontFamily = new FontFamily("Cascadia Mono, Consolas");
        AutomationProperties.SetName(box, title.Length > 0 ? title : Say("Details"));
        parts.Children.Add(box);
        return parts;
    }
}
