using Microsoft.UI;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using StarportCore;
using Windows.System;

namespace Starport;

/// <summary>Sets up what to synchronize, and then shows what is going to happen, how far along it is, and how it went.</summary>
public sealed partial class SyncDialog : ContentDialog
{
    private readonly FolderSync sync;
    private readonly WindowId window;
    /// <summary>While we change what is shown, and not the user.</summary>
    private bool isFilling;

    internal SyncDialog(FolderSync sync, WindowId window)
    {
        (this.sync, this.window) = (sync, window);
        InitializeComponent();
        Title = Say("Synchronize");
        PlaceText.Text = sync.Place.Title;
        With.Header = Say("With");
        With.ItemsSource = new[] { Say("This computer") }.Concat(sync.Others.Select(other => other.Title)).ToList();
        With.SelectedIndex = 0;
        FolderBox.Header = Say("Folder");
        FolderBox.PlaceholderText = Say("Not chosen yet");
        Choose.Content = Say("Choose…");
        Mode.Header = Say("What to do");
        Conflicts.Header = Say("If both were changed");
        Conflicts.ItemsSource = new[] { Say("Ask me"), Say("Keep the newer one") };
        Conflicts.SelectedIndex = 0;
        Excludes.Header = Say("Leave out");
        TrustsSize.Content = Say("Compare by size only");
        ToolTipService.SetToolTip(
            TrustsSize, Say("Faster the first time, but does not notice files that differ and are of the same size."));
        Promise.Text = Say("You will see what is going to happen before anything does.");
        AutomationProperties.SetName(Lines, Say("Changes"));
        Drastic.Message = Say("This deletes all files in this folder, or most of them. Is the folder on the other side the " +
            "right one, and is everything there that should be?");
        MayDelete.Content = Say("Delete them");
        Held.Message = Say("Stop synchronizing before you close this window.");

        With.SelectionChanged += (_, _) =>
        {
            sync.Other = With.SelectedIndex > 0 ? sync.Others[With.SelectedIndex - 1] : null;
            ShowSetup();
        };
        Mode.SelectionChanged += (_, _) =>
        {
            if (isFilling) return;
            sync.Mode = FolderSync.Modes[Math.Max(Mode.SelectedIndex, 0)];
            ShowSetup();
        };
        Choose.Click += async (_, _) =>
        {
            if (await Pickers.Folder(window, Say("Choose")) is not { } folder) return;
            sync.Folder = folder;
            ShowSetup();
        };
        MayDelete.Checked += (_, _) => ShowButtons();
        MayDelete.Unchecked += (_, _) => ShowButtons();
        Lines.ContainerContentChanging += (_, change) =>
        {
            if (change.ItemContainer.ContentTemplateRoot is not SyncLineView view || change.InRecycleQueue) return;
            view.Show(sync, ((SyncRow)change.Item).Index);
            change.Handled = true;
        };
        // Buttons lead to what comes next, and mostly not out of here.
        PrimaryButtonClick += (_, click) =>
        {
            click.Cancel = sync.Stage != SyncStage.Done;
            GoOn();
        };
        CloseButtonClick += (_, click) =>
        {
            click.Cancel = sync.Stage is not (SyncStage.Setup or SyncStage.Done);
            if (sync.Stage == SyncStage.Working) sync.Stop();
            else sync.GoBack();
        };
        // It would stop without a question.
        PreviewKeyDown += (_, key) => key.Handled = key.Key == VirtualKey.Escape && sync.Stage == SyncStage.Working;
    }

    internal async Task Show(DialogQueue.Dialog show)
    {
        sync.Changed += ShowStage;
        sync.Progressed += ShowProgress;
        ShowStage();
        sync.SuggestFolder().Forget();
        try { await show(this); }
        finally
        {
            sync.Changed -= ShowStage;
            sync.Progressed -= ShowProgress;
            // The window may be gone.
            sync.Stop();
        }
    }

    /// <summary>Whether files are on their way. If so, says that this has to end before the window can close.</summary>
    internal bool HoldsWindow() => Held.IsOpen = sync.Stage == SyncStage.Working;

    private async void GoOn()
    {
        switch (sync.Stage)
        {
            case SyncStage.Setup:
                (sync.KeepsNewer, sync.Excludes) = (Conflicts.SelectedIndex == 1, Excludes.Text);
                sync.TrustsSize = TrustsSize.IsChecked == true;
                await sync.Compare();
                break;
            case SyncStage.Review: await sync.Synchronize(); break;
        }
    }

    private void ShowSetup()
    {
        FolderRow.Visibility = sync.Other is null ? Visibility.Visible : Visibility.Collapsed;
        FolderBox.Text = sync.Folder ?? "";
        isFilling = true;
        Mode.ItemsSource = FolderSync.Modes.Select(sync.TitleOf).ToList();
        Mode.SelectedIndex = Math.Max(FolderSync.Modes.ToList().IndexOf(sync.Mode), 0);
        isFilling = false;
        Explanation.Text = sync.Explanation;
        Conflicts.Visibility = sync.CanConflict ? Visibility.Visible : Visibility.Collapsed;
        ShowButtons();
    }

    private void ShowStage()
    {
        var stage = sync.Stage;
        var isBusy = stage is SyncStage.Comparing or SyncStage.Working;
        Setup.Visibility = stage == SyncStage.Setup ? Visibility.Visible : Visibility.Collapsed;
        Status.Visibility = stage == SyncStage.Setup ? Visibility.Collapsed : Visibility.Visible;
        Heading.Text = sync.Title;
        Symbol.Visibility = stage == SyncStage.Done ? Visibility.Visible : Visibility.Collapsed;
        Symbol.Glyph = sync.Outcome switch
        {
            SyncOutcome.Success => "\uE73E", SyncOutcome.Incomplete => "\uE7BA", SyncOutcome.Stopped => "\uE71A", _ => "\uE783",
        };
        Progress.Visibility = isBusy ? Visibility.Visible : Visibility.Collapsed;
        ShowProgress();
        ShowLines();
        var drastic = sync.DrasticSide;
        Drastic.IsOpen = drastic is not null;
        if (drastic is { } place) Drastic.Title = Say($"Delete most files on {place}?");
        else MayDelete.IsChecked = false;
        if (stage != SyncStage.Working) Held.IsOpen = false;
        if (stage == SyncStage.Setup) ShowSetup();
        else ShowButtons();
    }

    private void ShowProgress()
    {
        Detail.Text = sync.Detail;
        Detail.Visibility = sync.Detail.Length > 0 ? Visibility.Visible : Visibility.Collapsed;
        Progress.IsIndeterminate = sync.Fraction is null;
        Progress.Value = sync.Fraction ?? 0;
    }

    /// <summary>Keeps the rows that are there, and with them what has the keyboard.</summary>
    private void ShowLines()
    {
        var isList = sync.Stage is SyncStage.Review or SyncStage.Done && sync.LineCount > 0;
        Lines.Visibility = isList ? Visibility.Visible : Visibility.Collapsed;
        if (!isList)
        {
            Lines.ItemsSource = null;
            return;
        }
        if (sync.Stage != SyncStage.Review || Lines.Items.Count != sync.LineCount)
        {
            Lines.ItemsSource = Enumerable.Range(0, sync.LineCount).Select(index => new SyncRow(index)).ToList();
            return;
        }
        if (Lines.ItemsPanelRoot is not ItemsStackPanel { FirstCacheIndex: >= 0 } panel) return;
        for (var index = panel.FirstCacheIndex; index <= panel.LastCacheIndex; index++)
            if (Lines.ContainerFromIndex(index) is ListViewItem { ContentTemplateRoot: SyncLineView view }) view.Show(sync, index);
    }

    private void ShowButtons()
    {
        (PrimaryButtonText, CloseButtonText) = sync.Stage switch
        {
            SyncStage.Setup => (Say("Compare"), Say("Cancel")),
            SyncStage.Comparing => ("", Say("Cancel")),
            SyncStage.Review => (Say("Synchronize"), Say("Back")),
            SyncStage.Working => ("", Say("Stop")),
            _ => (Say("Done"), ""),
        };
        IsPrimaryButtonEnabled = sync.Stage switch
        {
            SyncStage.Setup => sync.CanCompare,
            SyncStage.Review => !Drastic.IsOpen || MayDelete.IsChecked == true,
            _ => true,
        };
    }
}

/// <summary>Stands for a line, which may say something else after every change.</summary>
public sealed partial class SyncRow
{
    internal int Index { get; }
    internal SyncRow(int index) => Index = index;
}

/// <summary>Something that is going to happen, to be left out or decided about.</summary>
public sealed partial class SyncLineView : Grid
{
    private readonly CheckBox box = new() { MinWidth = 0, VerticalAlignment = VerticalAlignment.Center };
    private readonly TextBlock name = new() { TextTrimming = TextTrimming.CharacterEllipsis };
    private readonly TextBlock detail = new()
    {
        TextTrimming = TextTrimming.CharacterEllipsis, Style = (Style)Application.Current.Resources["CaptionTextBlockStyle"],
    };
    private readonly ComboBox keep = new() { VerticalAlignment = VerticalAlignment.Center, MaxWidth = 190 };
    private FolderSync? sync;
    private int index;
    private bool isFilling;

    public SyncLineView()
    {
        ColumnSpacing = 8;
        ColumnDefinitions.Add(new() { Width = GridLength.Auto });
        ColumnDefinitions.Add(new());
        ColumnDefinitions.Add(new() { Width = GridLength.Auto });
        var texts = new StackPanel { VerticalAlignment = VerticalAlignment.Center };
        texts.Children.Add(name);
        texts.Children.Add(detail);
        SetColumn(texts, 1);
        SetColumn(keep, 2);
        Children.Add(box);
        Children.Add(texts);
        Children.Add(keep);
        box.Click += (_, _) => sync?.Set(index, box.IsChecked == true);
        keep.SelectionChanged += (_, _) =>
        {
            if (isFilling) return;
            sync?.Keep(index, keep.SelectedIndex switch { 1 => SyncEnd.First, 2 => SyncEnd.Second, _ => null });
        };
    }

    internal void Show(FolderSync sync, int index)
    {
        (this.sync, this.index) = (sync, index);
        var line = sync.Line(index);
        (name.Text, detail.Text) = (line.Name, line.Detail);
        if (line.IsRemoval) detail.Foreground = (Brush)Application.Current.Resources["SystemFillColorCriticalBrush"];
        else detail.ClearValue(TextBlock.ForegroundProperty);
        detail.Opacity = line.IsRemoval ? 1 : 0.8;
        ToolTipService.SetToolTip(this, $"{line.Name}\n{line.Detail}");
        box.Visibility = line.IsOn is null ? Visibility.Collapsed : Visibility.Visible;
        box.IsChecked = line.IsOn == true;
        keep.Visibility = line.IsConflict ? Visibility.Visible : Visibility.Collapsed;
        foreach (var control in new Control[] { box, keep })
        {
            AutomationProperties.SetName(control, line.Name);
            AutomationProperties.SetHelpText(control, line.Detail);
        }
        if (!line.IsConflict) return;
        isFilling = true;
        if (keep.Items.Count == 0) foreach (var title in sync.KeepTitles) keep.Items.Add(title);
        keep.SelectedIndex = line.Kept switch { null => 0, SyncEnd.First => 1, _ => 2 };
        isFilling = false;
    }
}
