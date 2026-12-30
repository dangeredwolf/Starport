using Microsoft.UI.Xaml;
using StarportCore;
using Windows.ApplicationModel.DataTransfer;
using Windows.ApplicationModel.DataTransfer.DragDrop;
using Windows.Storage;

namespace Starport;

/// <summary>What happens to things that are dropped on a folder, or pasted into it.</summary>
internal sealed class Drops
{
    /// <summary>Says whether something could be dropped on a folder, and what would come of it.</summary>
    public bool Accept(DragEventArgs drag, Connection? connection, RemotePath folder)
    {
        drag.Handled = true;
        drag.AcceptedOperation = DataPackageOperation.None;
        if (connection is null || connection.IsTopList(folder)) return false;
        var place = folder.IsRoot ? connection.Server.Title : folder.DisplayName;
        var isMove = false;
        string caption;
        if (DragOut.Current is { } own)
        {
            var isWithin = own.Files.Connection.InCommon(connection) is not null;
            isMove = isWithin || IsMove(drag);
            if (isMove && !(isWithin ? own.Files.CanMove(connection, folder) : own.Files.CanLeave)) return false;
            caption = isMove ? Say($"Move to “{place}”") : Say($"Copy to “{place}”");
        }
        else if (drag.DataView.Contains(StandardDataFormats.StorageItems)) caption = Say($"Upload to “{place}”");
        else return false;
        // Files on their way out only ever claim to be copied, as nobody else should move them.
        drag.AcceptedOperation = DataPackageOperation.Copy;
        drag.DragUIOverride.Caption = caption;
        drag.DragUIOverride.IsGlyphVisible = !isMove;
        return true;
    }

    /// <summary>
    /// Like in File Explorer, where servers are like drives: things are copied to another one unless Shift is held.
    /// </summary>
    private static bool IsMove(DragEventArgs drag) => drag.Modifiers.HasFlag(DragDropModifiers.Shift);

    public async Task Take(DragEventArgs drop, FileList files, RemotePath folder)
    {
        drop.Handled = true;
        var connection = files.Connection;
        if (!Accept(drop, connection, folder)) return;
        if (DragOut.Current is { } own)
        {
            if (own.Files.Connection.InCommon(connection) is not null) files.Move(own.Files, folder);
            else files.Copy(own.Files, folder, IsMove(drop));
            return;
        }
        var deferral = drop.GetDeferral();
        try { await Upload(drop.DataView, files, folder, connection!); }
        finally { deferral.Complete(); }
    }

    /// <summary>Other apps may offer files and then not hand them over, such as those within a ZIP file.</summary>
    private static async Task Upload(DataPackageView data, FileList files, RemotePath folder, Connection connection)
    {
        IReadOnlyList<IStorageItem> items;
        try { items = await data.GetStorageItemsAsync(); }
        catch (Exception error)
        {
            if (!error.IsCancellation())
                App.Current.Tell(Say("Couldn't get the files from the other app"), error.Message, connection);
            return;
        }
        // Not everything that looks like a file is one that others can open.
        var missing = items.Where(item => item.Path.Length == 0).Select(item => item.Name).ToList();
        if (missing.Count < items.Count)
            files.Upload([.. items.Select(item => item.Path).Where(path => path.Length > 0)], folder, connection);
        if (missing.Count > 0)
            App.Current.Tell(Say("Some items can't be uploaded because they aren't files on this computer"),
                string.Join("\n", missing), connection);
    }

    public static bool CanPaste
    {
        get
        {
            try { return Clipboard.GetContent().Contains(StandardDataFormats.StorageItems); }
            // Another app is using it right now.
            catch (Exception) { return false; }
        }
    }

    public static async Task Paste(FileList files)
    {
        var (connection, folder) = (files.Connection, files.Folder);
        if (!CanPaste || connection is null || folder is null) return;
        await Upload(Clipboard.GetContent(), files, folder, connection);
    }
}
