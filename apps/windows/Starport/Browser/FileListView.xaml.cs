using System.Collections.ObjectModel;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.WindowsRuntime;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Input;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Controls.Primitives;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using StarportCore;
using Windows.ApplicationModel.DataTransfer;
using Windows.Foundation;
using Windows.Graphics.Imaging;
using Windows.System;
using DispatcherQueueTimer = Microsoft.UI.Dispatching.DispatcherQueueTimer;
using DispatcherQueuePriority = Microsoft.UI.Dispatching.DispatcherQueuePriority;

namespace Starport;

/// <summary>Shows a <see cref="FileList"/>, and has it do what the mouse and the keyboard say.</summary>
public sealed partial class FileListView : UserControl
{
    private readonly ColumnLayout columns = App.Current.Columns;
    private readonly Preferences preferences = App.Current.Context.Preferences;
    private readonly BrowserView browser;
    private readonly FileList files;
    private ObservableCollection<FileRow> rows = [];
    private RemotePath? shown;
    private Connection? shownConnection;
    private ScrollViewer? scroller;
    /// <summary>The selection is being changed to what the file list says, and not by the user.</summary>
    private bool isUpdating;
    /// <summary>The last one that had the keyboard.</summary>
    private FileRow? focused;

    internal FileListView(BrowserView browser)
    {
        this.browser = browser;
        files = browser.Browser.Files;
        InitializeComponent();
        AutomationProperties.SetName(List, Say("Files"));
        List.ItemsSource = rows;
        List.ContainerContentChanging += (_, change) =>
        {
            if (change.ItemContainer.ContentTemplateRoot is not FileRowView view) return;
            if (change.InRecycleQueue)
            {
                view.EndEditing();
                view.IsHighlighted = false;
                return;
            }
            change.ItemContainer.Height = RowHeight;
            view.Show(((FileRow)change.Item).Item);
            AutomationProperties.SetName(change.ItemContainer, Describe(((FileRow)change.Item).Item));
            change.Handled = true;
        };
        List.SelectionChanged += (_, _) => SelectionChanged();
        // It has none until it is visible for the first time.
        List.SizeChanged += (_, _) => FindScroller();
        List.GotFocus += (_, focus) => focused = RowAt(focus.OriginalSource)?.Row ?? focused;
        List.CharacterReceived += (_, input) => TypeAhead(input.Character);
        List.PreviewKeyDown += (_, key) =>
        {
            // The list would take it for itself, but it can also be in the middle of a name.
            if (key.Key == VirtualKey.Space && IsTyping && Shortcut.CurrentModifiers == VirtualKeyModifiers.None)
            {
                TypeAhead(' ');
                key.Handled = true;
                return;
            }
            // From nothing the arrows go to where the keyboard is, and not to the one after that.
            if (key.Key is not (VirtualKey.Down or VirtualKey.Up) || files.Selection.Count > 0
                || Shortcut.CurrentModifiers != VirtualKeyModifiers.None || RowAt(key.OriginalSource) is not { } first) return;
            files.Select([first.Row.Item]);
            key.Handled = true;
        };
        List.ContextRequested += ShowMenu;
        HeaderFrame.SizeChanged += (_, size) =>
            HeaderFrame.Clip = new RectangleGeometry { Rect = new(0, 0, size.NewSize.Width, size.NewSize.Height) };
        BandFrame.SizeChanged += (_, size) =>
            BandFrame.Clip = new RectangleGeometry { Rect = new(0, 0, size.NewSize.Width, size.NewSize.Height) };
        Header.FitRequested += Fit;
        FollowMouse();
        AcceptDrops();

        files.RowsChanged += RowsChanged;
        files.StatusChanged += ShowSelection;
        files.Revealed += Reveal;
        columns.Changed += ColumnsChanged;
        preferences.Changed += PreferencesChanged;
        RowsChanged();
    }

    internal void Dispose()
    {
        columns.Changed -= ColumnsChanged;
        preferences.Changed -= PreferencesChanged;
    }

    private double RowHeight => preferences.Values.IsCompact ? 24 : 32;

    private static string Describe(FileItem item)
    {
        var parts = App.Current.Columns.Visible.Select(column => column.TextOf(item)).Append(item.Location ?? "")
            .Where(text => text.Length > 0);
        return string.Join(", ", parts);
    }

    private void FindScroller()
    {
        if (scroller is not null) return;
        scroller = VisualTree.Find<ScrollViewer>(List);
        if (scroller is not null)
            scroller.ViewChanged += (_, _) => Header.RenderTransform = new TranslateTransform { X = -scroller.HorizontalOffset };
    }

    private IEnumerable<(ListViewItem Container, FileRowView View)> VisibleRows()
    {
        if (List.ItemsPanelRoot is not { } panel) yield break;
        foreach (var child in panel.Children)
            if (child is ListViewItem { ContentTemplateRoot: FileRowView view } container) yield return (container, view);
    }

    private FileRowView? ViewOf(FileRow row) => (List.ContainerFromItem(row) as ListViewItem)?.ContentTemplateRoot as FileRowView;

    private void ColumnsChanged()
    {
        Header.Update();
        foreach (var (container, view) in VisibleRows())
        {
            view.ColumnsChanged();
            container.InvalidateMeasure();
        }
    }

    private void PreferencesChanged()
    {
        Header.Update();
        foreach (var (container, _) in VisibleRows()) container.Height = RowHeight;
    }

    private bool HasFocus => FocusManager.GetFocusedElement(XamlRoot) is DependencyObject element && IsInside(element, List);

    private static bool IsInside(DependencyObject? element, DependencyObject parent)
    {
        for (; element is not null; element = VisualTreeHelper.GetParent(element))
            if (element == parent) return true;
        return false;
    }

    private void RowsChanged()
    {
        var isSameFolder = files.Folder == shown && files.Connection == shownConnection;
        (shown, shownConnection) = (files.Folder, files.Connection);
        if (!isSameFolder)
        {
            press = null;
            if (IsSelecting)
            {
                if (hasMouse) List.ReleasePointerCaptures();
                EndBand();
            }
        }
        var hadFocus = XamlRoot is not null && HasFocus;
        isUpdating = true;
        var isReplaced = !isSameFolder || !Update(files.Rows);
        if (isReplaced)
        {
            var offset = isSameFolder ? scroller?.VerticalOffset ?? 0 : 0;
            rows = [.. files.Rows.Select(item => new FileRow(item))];
            focused = isSameFolder && focused is not null ? rows.FirstOrDefault(row => row.Item.Key == focused.Item.Key) : null;
            List.ItemsSource = rows;
            if (scroller is not null)
            {
                List.UpdateLayout();
                scroller.ChangeView(null, offset, null, disableAnimation: true);
            }
        }
        isUpdating = false;
        ShowSelection();
        List.IsTabStop = rows.Count == 0;
        if (hadFocus && (isReplaced || !HasFocus)) FocusList();
        Nothing.Text = files.SearchStatus switch
        {
            null => Say("This folder is empty"),
            { IsRunning: true } => Say("Searching…"),
            _ => Say("No results found"),
        };
        Nothing.Visibility = rows.Count == 0 && files.Folder is not null ? Visibility.Visible : Visibility.Collapsed;
    }

    /// <summary>
    /// Changes only what is different, so that everything else stays where it is. Gives up if that
    /// is most of it, as doing it one by one would take longer than starting over.
    /// </summary>
    private bool Update(IReadOnlyList<FileItem> wanted)
    {
        const int limit = 200;
        var keys = wanted.Select(item => item.Key).ToHashSet();
        if (keys.Count != wanted.Count) return false;
        var removed = new List<int>();
        for (var i = 0; i < rows.Count; i++)
            if (!keys.Contains(rows[i].Item.Key)) removed.Add(i);
        if (removed.Count + Math.Abs(wanted.Count - (rows.Count - removed.Count)) > limit) return false;
        for (var i = removed.Count - 1; i >= 0; i--) rows.RemoveAt(removed[i]);

        var changes = 0;
        var known = rows.Select(row => row.Item.Key).ToHashSet();
        for (var i = 0; i < wanted.Count; i++)
        {
            if (i < rows.Count && rows[i].Item.Key == wanted[i].Key)
            {
                rows[i].Item = wanted[i];
                continue;
            }
            if (++changes > limit) return false;
            if (!known.Contains(wanted[i].Key))
            {
                rows.Insert(i, new(wanted[i]));
                continue;
            }
            var from = i;
            while (rows[from].Item.Key != wanted[i].Key) from++;
            var row = rows[from];
            row.Item = wanted[i];
            rows.RemoveAt(from);
            rows.Insert(i, row);
        }
        foreach (var (container, view) in VisibleRows())
        {
            if (List.ItemFromContainer(container) is not FileRow row || view.Item == row.Item) continue;
            view.Show(row.Item);
            AutomationProperties.SetName(container, Describe(row.Item));
        }
        return true;
    }

    /// <summary>Makes a column as wide as the widest text in it.</summary>
    private void Fit(Column column)
    {
        // Texts with the most characters are not always the widest, but the widest is among them.
        var candidates = files.Rows.Select(column.TextOf).OrderByDescending(text => text.Length).Take(100);
        var measure = new TextBlock();
        if (column.Key != SortKey.Name) measure.Style = (Style)Application.Current.Resources["FileValueStyle"];
        var widest = 0.0;
        foreach (var text in candidates)
        {
            measure.Text = text;
            measure.Measure(new(double.PositiveInfinity, double.PositiveInfinity));
            widest = Math.Max(widest, measure.DesiredSize.Width);
        }
        const double aroundName = 46, aroundOthers = 18;
        columns.Resize(column, widest + (column.Key == SortKey.Name ? aroundName : aroundOthers));
        columns.Save();
    }

    private void SelectionChanged()
    {
        if (isUpdating) return;
        // Going through the items instead would take long when there are many.
        List<FileItem> selected = [];
        foreach (var range in List.SelectedRanges.OrderBy(range => range.FirstIndex))
            for (var i = range.FirstIndex; i <= range.LastIndex && i < rows.Count; i++) selected.Add(rows[i].Item);
        isUpdating = true;
        files.Select(selected);
        isUpdating = false;
    }

    private void ShowSelection()
    {
        if (isUpdating) return;
        isUpdating = true;
        var selected = files.Selection.Select(item => item.Key).ToHashSet();
        var ranges = List.SelectedRanges;
        var isSame = ranges.Sum(range => range.Length) == selected.Count && ranges.All(range =>
            Enumerable.Range(range.FirstIndex, (int)range.Length).All(i => i < rows.Count && selected.Contains(rows[i].Item.Key)));
        if (!isSame)
        {
            if (rows.Count > 0) List.DeselectRange(new(0, (uint)rows.Count));
            for (var i = 0; i < rows.Count && selected.Count > 0; i++)
            {
                if (!selected.Contains(rows[i].Item.Key)) continue;
                var first = i;
                while (i + 1 < rows.Count && selected.Contains(rows[i + 1].Item.Key)) i++;
                List.SelectRange(new(first, (uint)(i - first + 1)));
            }
        }
        isUpdating = false;
    }

    internal void SelectAll()
    {
        if (rows.Count > 0) List.SelectRange(new(0, (uint)rows.Count));
    }

    internal void ClearSelection() => files.Select([]);

    internal void FocusList()
    {
        // Rows can have it only once they are there, and without any the list has to take it itself.
        List.IsTabStop = rows.Count == 0;
        List.UpdateLayout();
        // Where the user was, or else something that can be seen.
        var selected = files.Selection.Select(item => item.Key).ToHashSet();
        var container = rows.Where(row => selected.Contains(row.Item.Key)).Append(focused).OfType<FileRow>()
            .Select(List.ContainerFromItem).OfType<ListViewItem>().FirstOrDefault();
        if (container is null && scroller is not null && rows.Count > 0)
        {
            var first = Math.Clamp((int)Math.Ceiling((scroller.VerticalOffset - List.Padding.Top) / RowHeight), 0, rows.Count - 1);
            container = List.ContainerFromIndex(first) as ListViewItem;
        }
        if (container?.Focus(FocusState.Programmatic) != true) List.Focus(FocusState.Programmatic);
    }

    private void Reveal(FileItem item, bool rename)
    {
        if (rows.FirstOrDefault(row => row.Item.Key == item.Key) is not { } row) return;
        List.ScrollIntoView(row);
        // The list is not visible yet when a folder has just been opened.
        DispatcherQueue.TryEnqueue(DispatcherQueuePriority.Low, () =>
        {
            if (rename) Rename(row);
            else if (FocusManager.GetFocusedElement(XamlRoot) is not TextBox) FocusList();
        });
    }

    internal void Rename()
    {
        if (files.Selection is [var item] && rows.FirstOrDefault(row => row.Item.Key == item.Key) is { } row) Rename(row);
    }

    private void Rename(FileRow row)
    {
        if (!files.CanChange) return;
        List.ScrollIntoView(row);
        List.UpdateLayout();
        ViewOf(row)?.Edit(name =>
        {
            if (name is not null) files.Rename(row.Item, name);
            FocusList();
        });
    }

    private string typed = "";
    private long typedAt;

    private bool IsTyping
    {
        get
        {
            const int patience = 1000;
            return typed.Length > 0 && Environment.TickCount64 - typedAt <= patience
                && FocusManager.GetFocusedElement(XamlRoot) is not TextBox;
        }
    }

    /// <summary>Goes to the first file with a name that starts with what was typed.</summary>
    private void TypeAhead(char character)
    {
        if (char.IsControl(character) || FocusManager.GetFocusedElement(XamlRoot) is TextBox) return;
        if (!IsTyping) typed = "";
        // On its own it selects what has the focus.
        if (typed.Length == 0 && character == ' ') return;
        typedAt = Environment.TickCount64;
        typed += character;
        if (rows.Count == 0) return;
        // The same letter over and over goes through all that start with it.
        var isRepeated = typed.All(other => char.ToUpperInvariant(other) == char.ToUpperInvariant(typed[0]));
        var prefix = isRepeated ? typed[..1] : typed;
        var current = files.Selection is [var first, ..] ? rows.TakeWhile(row => row.Item.Key != first.Key).Count() : -1;
        var start = isRepeated ? current + 1 : Math.Max(current, 0);
        for (var i = 0; i < rows.Count; i++)
        {
            var row = rows[(start + i) % rows.Count];
            if (!row.Item.Name.StartsWith(prefix, StringComparison.CurrentCultureIgnoreCase)) continue;
            files.Select([row.Item]);
            List.ScrollIntoView(row);
            List.UpdateLayout();
            FocusList();
            return;
        }
    }

    private sealed record Press(Point Point, FileRow? Row, bool IsOnName, bool WasSelected);

    private Press? press;
    private Point bandStart;
    private bool hasMouse;
    private Point pointer;
    private HashSet<string> selectedBefore = [];
    private DispatcherQueueTimer? autoScroll;

    private (ListViewItem Container, FileRowView View, FileRow Row)? RowAt(object source)
    {
        for (var element = source as DependencyObject; element is not null && element != List;
             element = VisualTreeHelper.GetParent(element))
            if (element is ListViewItem { ContentTemplateRoot: FileRowView view } container
                && List.ItemFromContainer(container) is FileRow row) return (container, view, row);
        return null;
    }

    /// <summary>The number of the row at some height in the list. There may be none with that number.</summary>
    private int IndexAt(double y) => (int)Math.Floor((y + (scroller?.VerticalOffset ?? 0) - List.Padding.Top) / RowHeight);

    private static bool IsScrollBar(object source)
    {
        for (var element = source as DependencyObject; element is not null; element = VisualTreeHelper.GetParent(element))
            if (element is ScrollBar) return true;
        return false;
    }

    private void FollowMouse()
    {
        List.AddHandler(PointerPressedEvent, new PointerEventHandler(Pressed), handledEventsToo: true);
        List.AddHandler(PointerMovedEvent, new PointerEventHandler(MouseMoved), handledEventsToo: true);
        List.AddHandler(PointerReleasedEvent, new PointerEventHandler(Released), handledEventsToo: true);
        // To hear of it wherever it goes. Not before, as rows that are not told when it leaves them
        // look from then on as if it was still there.
        List.PointerExited += (_, exit) => hasMouse = hasMouse || IsSelecting && List.CapturePointer(exit.Pointer);
        List.PointerCaptureLost += (_, _) => EndBand();
        List.DoubleTapped += (_, tap) =>
        {
            if (RowAt(tap.OriginalSource) is not null && browser.IsPossible(Command.Open)) files.Activate().Forget();
        };
    }

    private void Pressed(object sender, PointerRoutedEventArgs press)
    {
        this.press = null;
        if (press.Pointer.PointerDeviceType != PointerDeviceType.Mouse || IsScrollBar(press.OriginalSource)) return;
        var point = press.GetCurrentPoint(List);
        var hit = RowAt(press.OriginalSource);
        if (hit is { View.IsEditing: true }) return;
        if (point.Properties.IsMiddleButtonPressed && hit is { Row.Item.IsFolder: true } folder)
        {
            browser.Window.OpenInNewTab(files.PathOf(folder.Row.Item));
            return;
        }
        if (!point.Properties.IsLeftButtonPressed) return;
        if (hit is null)
        {
            if (Shortcut.CurrentModifiers == VirtualKeyModifiers.None) ClearSelection();
            FocusList();
        }
        this.press = new(
            point.Position, hit?.Row, hit is { } on && on.View.IsOnName(press.GetCurrentPoint(on.View).Position),
            hit?.Container.IsSelected == true);
    }

    private void MouseMoved(object sender, PointerRoutedEventArgs move)
    {
        if (IsSelecting) MoveBand(move.GetCurrentPoint(List).Position);
        if (press is not { } from) return;
        var point = move.GetCurrentPoint(List);
        if (!point.Properties.IsLeftButtonPressed)
        {
            press = null;
            return;
        }
        const double threshold = 5;
        if (Math.Abs(point.Position.X - from.Point.X) < threshold && Math.Abs(point.Position.Y - from.Point.Y) < threshold) return;
        press = null;
        if (from.Row is not null && (from.IsOnName || from.WasSelected)) StartDrag(from.Row, move);
        else StartBand(from.Point, move);
    }

    private void Released(object sender, PointerRoutedEventArgs release)
    {
        press = null;
        if (!IsSelecting) return;
        // The row it started on takes this for a click if the mouse is still there.
        MoveBand(release.GetCurrentPoint(List).Position);
        if (hasMouse) List.ReleasePointerCapture(release.Pointer);
        else EndBand();
        release.Handled = true;
    }

    private bool IsSelecting => Band.Visibility == Visibility.Visible;

    /// <summary>Selects everything the mouse is drawn over.</summary>
    private void StartBand(Point from, PointerRoutedEventArgs move)
    {
        if (scroller is null) return;
        bandStart = new(from.X + scroller.HorizontalOffset, from.Y + scroller.VerticalOffset);
        selectedBefore = [];
        if (Shortcut.CurrentModifiers != VirtualKeyModifiers.None)
            foreach (var range in List.SelectedRanges)
                for (var i = range.FirstIndex; i <= range.LastIndex && i < rows.Count; i++)
                    selectedBefore.Add(rows[i].Item.Key);
        autoScroll ??= DispatcherQueue.CreateTimer();
        autoScroll.Interval = TimeSpan.FromMilliseconds(30);
        autoScroll.Tick -= ScrollAlong;
        autoScroll.Tick += ScrollAlong;
        autoScroll.Start();
        Band.Visibility = Visibility.Visible;
        MoveBand(move.GetCurrentPoint(List).Position);
    }

    private void ScrollAlong(DispatcherQueueTimer timer, object _)
    {
        var beyond = pointer.Y < 0 ? pointer.Y : Math.Max(0, pointer.Y - List.ActualHeight);
        if (beyond != 0 && scroller is not null)
            scroller.ChangeView(null, scroller.VerticalOffset + beyond, null, disableAnimation: true);
        MoveBand(pointer);
    }

    private void MoveBand(Point point)
    {
        if (scroller is null || !IsSelecting) return;
        pointer = point;
        var (x, y) = (point.X + scroller.HorizontalOffset, point.Y + scroller.VerticalOffset);
        var (left, top) = (Math.Min(x, bandStart.X), Math.Min(y, bandStart.Y));
        var (width, height) = (Math.Abs(x - bandStart.X), Math.Abs(y - bandStart.Y));
        Canvas.SetLeft(Band, left - scroller.HorizontalOffset);
        Canvas.SetTop(Band, top - scroller.VerticalOffset);
        (Band.Width, Band.Height) = (width, height);

        var isBeside = left > columns.Width;
        var first = Math.Max(0, IndexAt(top - scroller.VerticalOffset));
        var last = Math.Min(rows.Count - 1, IndexAt(top + height - scroller.VerticalOffset));
        List<FileItem> selected = [];
        if (selectedBefore.Count == 0)
        {
            if (!isBeside)
                for (var i = first; i <= last; i++) selected.Add(rows[i].Item);
        }
        else
        {
            for (var i = 0; i < rows.Count; i++)
                if (selectedBefore.Contains(rows[i].Item.Key) || !isBeside && i >= first && i <= last)
                    selected.Add(rows[i].Item);
        }
        files.Select(selected);
    }

    private void EndBand()
    {
        if (!IsSelecting) return;
        hasMouse = false;
        selectedBefore.Clear();
        autoScroll?.Stop();
        Band.Visibility = Visibility.Collapsed;
        FocusList();
    }

    private FileRow? dragged;

    private async void StartDrag(FileRow row, PointerRoutedEventArgs move)
    {
        if (!files.Selection.Any(item => item.Key == row.Item.Key)) files.Select([row.Item]);
        dragged = row;
        // It has seen the button go down, but is not going to see it come up.
        (List.ContainerFromItem(row) as ListViewItem)?.ReleasePointerCaptures();
        try { await Root.StartDragAsync(move.GetCurrentPoint(Root)); }
        // The button is up again already, or there is nothing to drag after all.
        catch (Exception error) when (error is COMException or OperationCanceledException) { }
        DragOut.End();
        EndDrop();
    }

    private async void PrepareDrag(UIElement sender, DragStartingEventArgs start)
    {
        if (dragged is not { } row || files.Drag() is not { } items)
        {
            start.Cancel = true;
            return;
        }
        var deferral = start.GetDeferral();
        try
        {
            start.AllowedOperations = DataPackageOperation.Copy;
            await DragOut.Start(items, App.Current.Context, start.Data);
        }
        catch (Exception error)
        {
            App.Current.Record(error);
            start.Cancel = true;
            deferral.Complete();
            return;
        }
        try
        {
            const int width = 48;
            var size = (int)(width * XamlRoot.RasterizationScale);
            if (await IconCache.Ask(() => Icons.For(row.Item, size)) is not { } picture) return;
            var bitmap = SoftwareBitmap.CreateCopyFromBuffer(
                picture.Pixels.AsBuffer(), BitmapPixelFormat.Bgra8, picture.Size, picture.Size, BitmapAlphaMode.Premultiplied);
            // Below the pointer, as there are words above it.
            start.DragUI.SetContentFromSoftwareBitmap(bitmap, new(width / 2, 4));
        }
        // It can be dragged without a picture as well.
        catch (Exception error) { App.Current.Record(error); }
        finally { deferral.Complete(); }
    }

    private FileRowView? highlighted;

    private void AcceptDrops()
    {
        Root.DragStarting += PrepareDrag;
        Root.DragEnter += (_, drag) => DraggedOver(drag);
        Root.DragOver += (_, drag) => DraggedOver(drag);
        Root.DragLeave += (_, _) => EndDrop();
        Root.Drop += (_, drop) => Dropped(drop);
    }

    private void DraggedOver(DragEventArgs drag)
    {
        var (folder, view) = Target(drag);
        var isAccepted = folder is not null && browser.Drops.Accept(drag, files.Connection, folder);
        Highlight(isAccepted ? view : null);
        DropFrame.Opacity = isAccepted && view is null ? 1 : 0;
        ScrollNear(drag.GetPosition(List));
    }

    private (RemotePath? Folder, FileRowView? View) Target(DragEventArgs drag)
    {
        // Events of drags only ever come from the whole list, and do not know about rows.
        var point = drag.GetPosition(List);
        var index = IndexAt(point.Y);
        if (point.Y >= 0 && point.X + (scroller?.HorizontalOffset ?? 0) <= columns.Width && index >= 0 && index < rows.Count
            && rows[index] is { Item.IsFolder: true } row
            && files.Folder is not null && files.PathOf(row.Item) is { } target
            // Nothing can go into itself.
            && (DragOut.Current is not { } own || !own.Files.Contains(files.Connection, target)))
            return (target, ViewOf(row));
        // What was found is in many folders, so there is no telling which one is meant.
        return (files.IsSearching ? null : files.Folder, null);
    }

    private void Highlight(FileRowView? view)
    {
        if (highlighted == view) return;
        if (highlighted is not null) highlighted.IsHighlighted = false;
        highlighted = view;
        if (view is not null) view.IsHighlighted = true;
    }

    private void ScrollNear(Point point)
    {
        const double edge = 28, step = 14;
        var direction = point.Y < edge ? -1 : point.Y > List.ActualHeight - edge ? 1 : 0;
        if (direction != 0) scroller?.ChangeView(null, scroller.VerticalOffset + direction * step, null, disableAnimation: true);
    }

    private void EndDrop()
    {
        Highlight(null);
        DropFrame.Opacity = 0;
    }

    private async void Dropped(DragEventArgs drop)
    {
        var (folder, _) = Target(drop);
        EndDrop();
        if (folder is not null) await browser.Drops.Take(drop, files, folder);
    }

    private void ShowMenu(UIElement sender, ContextRequestedEventArgs request)
    {
        // Text has its own.
        if (request.OriginalSource is TextBox) return;
        request.Handled = true;
        var hit = RowAt(request.OriginalSource);
        if (hit is { } on && !on.Container.IsSelected) files.Select([on.Row.Item]);
        if (hit is null && request.TryGetPosition(List, out _)) ClearSelection();
        var menu = files.Selection.Count > 0 ? Menus.ForSelection(browser.Window, files) : Menus.ForFolder(browser.Window);
        var options = new FlyoutShowOptions { ShowMode = FlyoutShowMode.Standard };
        if (request.TryGetPosition(List, out var point)) options.Position = point;
        FrameworkElement target = List;
        if (options.Position is null && FocusManager.GetFocusedElement(XamlRoot) is ListViewItem focused) target = focused;
        menu.ShowAt(target, options);
    }
}
