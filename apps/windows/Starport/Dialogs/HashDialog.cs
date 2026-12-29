using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using StarportCore;

namespace Starport;

/// <summary>Calculates hashes of files, and shows them. Closing it ends the calculation.</summary>
internal sealed class HashDialog
{
    private const double width = 420;

    private readonly ContentDialog dialog;
    private readonly TextBlock status = new() { TextWrapping = TextWrapping.Wrap };
    private readonly ProgressBar bar = new() { Maximum = 1000, IsIndeterminate = true };
    private readonly StackPanel progress = new() { Spacing = 12 };
    private readonly TextBox text = new()
    {
        IsReadOnly = true, TextWrapping = TextWrapping.Wrap, AcceptsReturn = true, MaxHeight = 280,
        FontFamily = new FontFamily("Cascadia Mono, Consolas"), Visibility = Visibility.Collapsed,
    };
    private readonly TextBlock origin = new()
    {
        Style = (Style)Application.Current.Resources["CaptionTextBlockStyle"], Opacity = 0.8,
        Visibility = Visibility.Collapsed,
    };

    /// <summary>Fails if the calculation does, unless the user has closed the dialog before.</summary>
    public static async Task<bool> Show(string title, Hashing hashing, DialogQueue.Dialog show)
    {
        var hashes = new HashDialog(title);
        using var cancellation = new CancellationTokenSource();
        Task<Hashes>? work = null;
        // Not before, as it could not be closed yet.
        hashes.dialog.Opened += (_, _) => work = hashes.Follow(hashing, cancellation.Token);
        var result = await show(hashes.dialog);
        cancellation.Cancel();
        if (work is null) return false;
        try
        {
            var found = await work;
            if (result == ContentDialogResult.Primary) BrowserView.Copy(found.Text);
            return true;
        }
        catch (Exception error) when (error.IsCancellation()) { return false; }
    }

    private HashDialog(string title)
    {
        AutomationProperties.SetName(text, title);
        progress.Children.Add(status);
        progress.Children.Add(bar);
        var parts = new StackPanel { Spacing = 8, Width = width };
        parts.Children.Add(progress);
        parts.Children.Add(text);
        parts.Children.Add(origin);
        dialog = new()
        {
            Title = new TextBlock { Text = title, TextWrapping = TextWrapping.Wrap, MaxWidth = width },
            Content = parts, PrimaryButtonText = Say("Copy"), IsPrimaryButtonEnabled = false,
            CloseButtonText = Say("Cancel"), DefaultButton = ContentDialogButton.Primary,
        };
        ShowProgress(new(null, false));
    }

    private async Task<Hashes> Follow(Hashing hashing, CancellationToken cancellation)
    {
        try
        {
            var calculation = hashing.Calculate(cancellation);
            while (await Task.WhenAny(calculation, Task.Delay(200, CancellationToken.None)) != calculation)
                ShowProgress(hashing.Progress());
            var hashes = await calculation;
            ShowResult(hashes);
            return hashes;
        }
        catch
        {
            if (!cancellation.IsCancellationRequested) dialog.Hide();
            throw;
        }
    }

    private void ShowProgress(HashProgress now)
    {
        status.Text = now.IsDownloading ? Say("Downloading to calculate the hash…") : Say("Calculating…");
        bar.IsIndeterminate = now.Permille is null;
        if (now.Permille is { } permille) bar.Value = permille;
    }

    private void ShowResult(Hashes hashes)
    {
        text.Text = hashes.Text.TrimEnd();
        origin.Text = hashes.ByServer ? Say("Calculated on the server") : Say("Calculated after downloading");
        progress.Visibility = Visibility.Collapsed;
        text.Visibility = origin.Visibility = Visibility.Visible;
        dialog.IsPrimaryButtonEnabled = true;
        dialog.CloseButtonText = Say("Close");
    }
}
