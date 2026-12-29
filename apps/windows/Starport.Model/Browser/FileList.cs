using System.Text;
using StarportCore;

namespace Starport;

/// <summary>What is being dragged from a file list, for our own lists to accept.</summary>
public sealed record DraggedFiles(Connection Connection, RemotePath Folder, IReadOnlyList<FileItem> Items)
{
    /// <summary>Whether <paramref name="folder"/> is one of the dragged folders, or inside one.</summary>
    public bool Contains(Connection? connection, RemotePath folder) =>
        Connection.InCommon(connection) is not null
        && Items.Any(item => item.IsFolder && folder.IsInside(PathOf(item)));

    public RemotePath PathOf(FileItem item) => item.PathIn(Folder);

    /// <summary>Whether they can be moved to another server. Buckets and shares are not ours to delete.</summary>
    public bool CanLeave => !Items.Any(item => Connection.IsTopList(item.FolderIn(Folder)));

    /// <summary>Whether they can be moved to a folder on the same server.</summary>
    public bool CanMove(Connection? connection, RemotePath folder) =>
        Connection.InCommon(connection) is not null && Items.Any(item => item.FolderIn(Folder) != folder)
        && CanLeave && !Connection.IsTopList(folder)
        && !Contains(connection, folder);
}

/// <summary>How far a search is.</summary>
/// <param name="Missed">How many folders the server did not let us look into.</param>
/// <param name="WasDenied">Whether that was for lack of permission, at least for some.</param>
/// <param name="IsPartial">There is more than anybody wants to see, so it gave up.</param>
/// <param name="Problem">Why it ended early, unless the user wanted that.</param>
public sealed record SearchStatus(int Missed, bool WasDenied, bool IsRunning, bool IsPartial, string? Problem);

/// <summary>The files in a folder, or what was found in there and below, and what can be done with them.</summary>
public sealed class FileList : IDisposable
{
    private readonly SharedContext app;
    private readonly Subscriptions subscriptions = new();
    private readonly HashSet<CancellationTokenSource> work = [];
    private IReadOnlyList<FileItem> items = [];
    private FileOrder order;
    private string searchText = "";
    private Search? search;
    private CancellationTokenSource following = new();
    private bool searchesHidden;
    /// <summary>What was found, while searching.</summary>
    private IReadOnlyList<FileItem>? found;

    public Connection? Connection { get; private set; }
    public RemotePath? Folder { get; private set; }
    /// <summary>The whole folder, including hidden files that sync will also compare.</summary>
    internal IReadOnlyList<FileItem> Contents => items;
    /// <summary>In order, and without what is hidden.</summary>
    public IReadOnlyList<FileItem> Rows { get; private set; } = [];
    public IReadOnlyList<FileItem> Selection { get; private set; } = [];

    public event Action? RowsChanged;
    /// <summary>The selection changed, or whether something is going on.</summary>
    public event Action? StatusChanged;
    /// <summary>Asks to scroll to something, and perhaps to have its name edited.</summary>
    public event Action<FileItem, bool>? Revealed;
    public event Action<RemotePath>? FolderOpened;
    public event Action<RemotePath, byte[]?>? LocationRevealed;
    /// <summary>The search ended for another reason than that the user has deleted the text.</summary>
    public event Action? SearchEnded;

    public FileList(SharedContext app)
    {
        this.app = app;
        order = OrderIn(app.Preferences);
        subscriptions.Add(
            () => app.Preferences.Changed += PreferencesChanged, () => app.Preferences.Changed -= PreferencesChanged);
    }

    public void Dispose()
    {
        subscriptions.Dispose();
        Stop();
        LetGo();
    }

    private static FileOrder OrderIn(Preferences preferences) =>
        new(preferences.Values.SortKey, preferences.Values.SortsDescending, preferences.Settings.FoldersOnTop);

    private void PreferencesChanged()
    {
        if (IsSearching && searchesHidden != app.Preferences.Settings.ShowHiddenFiles) Look(isNew: false);
        var wanted = OrderIn(app.Preferences);
        if (order == wanted)
        {
            Update();
            return;
        }
        order = wanted;
        Rearrange().Forget();
    }

    private async Task Rearrange()
    {
        var (before, foundBefore, wanted) = (items, found, order);
        var sorted = await wanted.Sort(before);
        var foundSorted = foundBefore is null ? null : await wanted.Sort(foundBefore);
        // Changed while sorting.
        if (order != wanted) return;
        if (items == before) items = sorted;
        if (found == foundBefore) found = foundSorted;
        Update();
    }

    public void Clear()
    {
        EndSearch();
        (Connection, Folder, items) = (null, null, []);
        Update();
    }

    /// <summary>The same server as root. What is shown stays.</summary>
    internal void GoOn(Connection connection)
    {
        if (Folder is null) return;
        Connection = connection;
        // Only what was not permitted before is left to look into.
        search?.GoOn(connection.Session);
    }

    /// <summary>Shows a folder, or updates it if it is already shown.</summary>
    internal async Task Show(
        IReadOnlyList<FileItem> contents, RemotePath folder, Connection connection, byte[]? select,
        CancellationToken cancellation = default)
    {
        var sorted = await Sort(contents);
        cancellation.ThrowIfCancellationRequested();
        var (isElsewhere, isReconnected) = (Folder is not null && Folder != folder, Connection != connection);
        if (Folder != folder || isReconnected) Selection = [];
        if (isElsewhere) EndSearch();
        var isFirst = Folder is null;
        (Connection, Folder, items) = (connection, folder, sorted);
        // What was found before may be out of reach now.
        if (IsSearching && (isFirst || isReconnected)) Look(isNew: true);
        Update();
        if (select is not null) Reveal(select);
    }

    private async Task<IReadOnlyList<FileItem>> Sort(IReadOnlyList<FileItem> contents)
    {
        IReadOnlyList<FileItem> sorted;
        FileOrder used;
        do
        {
            used = order;
            sorted = await used.Sort(contents);
        } while (used != order);
        return sorted;
    }

    /// <summary>What to look for by name, in the folder that is shown and everywhere below it.</summary>
    public string SearchText
    {
        get => searchText;
        set
        {
            if (searchText == value) return;
            var isSame = searchText.Trim() == value.Trim();
            searchText = value;
            if (!isSame) Look(isNew: false);
        }
    }

    public bool IsSearching => searchText.Trim().Length > 0;

    /// <summary>Nothing when not searching.</summary>
    public SearchStatus? SearchStatus { get; private set; }

    public bool CanSearchWithSudo =>
        SearchStatus is { WasDenied: true, Problem: null } && Connection?.CanElevate == true;

    /// <summary>Starts over, as asked for by the user.</summary>
    public void SearchAgain()
    {
        if (IsSearching) Look(isNew: true);
    }

    private void EndSearch()
    {
        if (searchText.Length == 0) return;
        SearchText = "";
        SearchEnded?.Invoke();
    }

    /// <summary>Unless it <paramref name="isNew"/>, this makes use of what was found before.</summary>
    private void Look(bool isNew)
    {
        var previous = search;
        following.Cancel();
        search = null;
        if (IsSearching && Connection is { } connection && Folder is { } folder)
        {
            searchesHidden = app.Preferences.Settings.ShowHiddenFiles;
            search = connection.Session.Search(folder, searchText.Trim(), searchesHidden, isNew ? null : previous);
            following = new();
            Follow(search, following.Token);
        }
        else
        {
            (found, SearchStatus) = (null, null);
            Update();
        }
        previous?.End();
    }

    private void LetGo()
    {
        following.Cancel();
        search?.End();
        search = null;
    }

    private async void Follow(Search search, CancellationToken cancellation)
    {
        try
        {
            for (var state = search.State(); ; state = await search.Changed(state.Revision, cancellation))
            {
                var current = state;
                var sorted = await Sort(await Task.Run(() => Array.ConvertAll(current.Hits, FileItem.Found)));
                if (cancellation.IsCancellationRequested) return;
                found = sorted;
                SearchStatus = new(
                    (int)state.Missed, state.WasDenied, state.IsRunning, state.IsPartial,
                    state.Failure is { Kind: not ErrorKind.Cancelled } failure ? failure.Message : null);
                Update();
            }
        }
        catch (Exception error) when (error.IsCancellation()) { }
    }

    private void Update()
    {
        var showsHidden = app.Preferences.Settings.ShowHiddenFiles;
        var all = found ?? items;
        Rows = showsHidden ? all : [.. all.Where(item => !item.IsHidden)];
        if (Selection.Count > 0)
        {
            var selected = Selection.Select(item => item.Key).ToHashSet();
            Selection = [.. Rows.Where(item => selected.Contains(item.Key))];
        }
        RowsChanged?.Invoke();
        StatusChanged?.Invoke();
    }

    public void Select(IReadOnlyList<FileItem> selection)
    {
        Selection = selection;
        StatusChanged?.Invoke();
    }

    private bool Reveal(byte[] name, bool rename = false, bool? isFolder = null)
    {
        var item = isFolder is { } folder
            ? Rows.FirstOrDefault(row => row.Key == FileItem.KeyFor(name, folder))
            : Rows.FirstOrDefault(row => row.Key == FileItem.KeyFor(name, isFolder: true))
                ?? Rows.FirstOrDefault(row => row.Key == FileItem.KeyFor(name, isFolder: false));
        if (item is null) return false;
        Select([item]);
        Revealed?.Invoke(item, rename);
        return true;
    }

    public RemotePath PathOf(FileItem item) => item.PathIn(Folder!);

    /// <summary>The names of those that can be opened in an app.</summary>
    public IReadOnlyList<string> FilesToOpen =>
        [.. Selection.Where(item => item.Kind is EntryKind.File or EntryKind.Symlink).Select(item => item.Name)];

    /// <summary>Goes to a folder. Files are opened in an app, by default the one that suits them.</summary>
    public async Task Open(Opener? opener = null, bool downloads = false)
    {
        if (Connection is not { } connection || Folder is not { } folder) return;
        if (Selection is [{ IsFolder: true } only])
        {
            FolderOpened?.Invoke(PathOf(only));
            return;
        }
        var files = Selection.Where(item => !item.IsFolder).ToList();
        if (files.Count > 20 && !downloads)
        {
            var answer = await app.Interface.Ask(
                new(Say(files.Count, $"Open {files.Count} file at once?", $"Open {files.Count} files at once?")) { Choices = [new(Say("Open"))] }, connection);
            if (answer.Choice is null) return;
        }
        List<FileItem> toDownload = [];
        foreach (var item in files)
        {
            var path = item.PathIn(folder);
            var isLink = item.Kind == EntryKind.Symlink;
            // An app that was picked by hand is what the user wants, whatever the file is.
            var opens = !downloads && item.Kind != EntryKind.Other && (opener is not null || Editors.Opens(item.Name));
            if (!opens && !isLink)
            {
                toDownload.Add(item);
                continue;
            }
            Perform(Say($"Couldn't open “{item.Name}”"), async cancellation =>
            {
                await Change(connection, Say($"Opening “{path.Text}”"), async connection =>
                {
                    if (isLink && await connection.Session.IsFolder(path, cancellation))
                    {
                        if (files.Count == 1) FolderOpened?.Invoke(path);
                    }
                    else if (opens) await app.Edits.Open(path, item, connection, opener, cancellation);
                    else Download([item], null, connection, folder);
                });
            });
        }
        if (toDownload.Count > 0) Download(toDownload, null, connection, folder);
    }

    /// <summary>What a double click does, which is up to the user.</summary>
    public Task Activate() => Open(downloads: app.Preferences.Settings.DoubleClick == ClickAction.Download);

    /// <summary>Downloads the selected file, and then leaves opening it to somebody else.</summary>
    public void Prepare(Action<string> open)
    {
        if (Connection is not { } connection || Folder is not { } folder
            || Selection is not [{ Kind: EntryKind.File or EntryKind.Symlink } item]) return;
        var path = item.PathIn(folder);
        Perform(Say($"Couldn't open “{item.Name}”"), async cancellation =>
            await Change(connection, Say($"Opening “{path.Text}”"), async connection =>
                open(await app.Edits.Prepare(path, item, connection, cancellation))));
    }

    public bool IsWorking => work.Count > 0 || SearchStatus?.IsRunning == true;

    /// <summary>Runs something short on the server, and says so if it fails.</summary>
    private async void Perform(string failure, Func<CancellationToken, Task> action)
    {
        var connection = Connection;
        using var cancellation = new CancellationTokenSource();
        work.Add(cancellation);
        StatusChanged?.Invoke();
        await app.Interface.Try(failure, connection, () => action(cancellation.Token));
        work.Remove(cancellation);
        StatusChanged?.Invoke();
    }

    /// <summary>Gives up on whatever is being waited for.</summary>
    public void Stop()
    {
        foreach (var cancellation in work.ToList()) cancellation.Cancel();
        // What was found stays.
        search?.Stop();
    }

    /// <summary>Whether things can be put into this folder. While searching, they would not show up.</summary>
    public bool CanAdd => !IsSearching && Folder is not null && Connection is not null && !Connection.IsTopList(Folder);

    /// <summary>Whether what is selected can be renamed or deleted.</summary>
    public bool CanChange => Folder is { } folder && Connection is { } connection && Selection.Count > 0
        && !Selection.Any(item => connection.IsTopList(item.FolderIn(folder)));

    /// <summary>See <see cref="Browser.EnterSudo"/>.</summary>
    internal Func<Connection, string?, Task<Connection?>>? EnterSudo { get; set; }

    /// <summary>
    /// Does something, and once more in sudo mode if the server does not permit it and the user agrees to enter
    /// that. The task is what it is, such as “Deleting this”. Returns the connection to go on with.
    /// </summary>
    private async Task<Connection> Change(Connection connection, string task, Func<Connection, Task> action)
    {
        try { await action(connection); }
        catch (StarportException error) when (error.Kind == ErrorKind.PermissionDenied && connection.CanElevate
            && EnterSudo is not null && (Connection == connection || Connection?.Ordinary == connection))
        {
            // If they do not, there is nothing more to tell them.
            connection = await EnterSudo(connection, task) ?? throw new OperationCanceledException();
            await action(connection);
        }
        return connection;
    }

    public void NewFolder()
    {
        if (!CanAdd || Folder is not { } folder || Connection is not { } connection) return;
        var names = items.Select(item => item.Name).ToHashSet(StringComparer.OrdinalIgnoreCase);
        var first = Say("New folder");
        var name = first;
        for (var number = 2; names.Contains(name); number++) name = $"{first} ({number})";
        var raw = Encoding.UTF8.GetBytes(name);
        Perform(Say("Couldn't create folder"), async cancellation =>
        {
            var used = await Change(connection, Say($"Creating “{folder.Child(raw).Text}”"),
                connection => connection.Session.MakeFolder(folder.Child(raw), cancellation));
            if (await Reload(folder, used, cancellation)) Reveal(raw, rename: true, isFolder: true);
            used.Changed(folder);
        });
    }

    public bool CanCreateSymlink => CanAdd && Connection?.Session.SupportsSymlinks() == true;

    public bool CanShowOriginal =>
        Selection is [{ Kind: EntryKind.Symlink }] && Connection?.Session.SupportsSymlinks() == true;

    /// <summary>Whether a search has found what is selected.</summary>
    public bool CanShowInFolder => Selection is [{ Path: not null }];

    /// <summary>Leaves the search for the folder that something was found in.</summary>
    public void ShowInFolder()
    {
        if (Selection is not [{ Path: { } path }]) return;
        var (folder, name) = (path.Parent(), path.Name());
        if (folder == Folder)
        {
            EndSearch();
            if (name is not null && Reveal(name)) return;
        }
        LocationRevealed?.Invoke(folder, name);
    }

    public void ShowOriginal()
    {
        if (!CanShowOriginal || Folder is not { } start || Connection is not { } connection) return;
        var item = Selection[0];
        var path = item.PathIn(start);
        Perform(Say($"Couldn't show the original of “{item.Name}”"), async cancellation =>
        {
            var target = path;
            await Change(connection, Say($"Following “{item.Name}”"), async resolvedConnection =>
                target = await resolvedConnection.Session.Resolve(path, cancellation));
            if (Folder != start || (Connection != connection && Connection?.Ordinary != connection)) return;
            var folder = target.Parent();
            var select = target.Name();
            if (folder == start) EndSearch();
            if (folder == start && select is not null && Reveal(select)) return;
            LocationRevealed?.Invoke(folder, select);
        });
    }

    /// <summary>Whether there is a single file that others could get a link to.</summary>
    public bool CanCopyLink => Selection is [{ Kind: EntryKind.File }] && Connection?.Session.SupportsLinks() == true;

    /// <summary>Hands over an address where anyone can download the file for this many hours.</summary>
    public void CreateLink(int hours, Action<string> copy)
    {
        if (!CanCopyLink || Folder is not { } folder || Connection is not { } connection) return;
        var item = Selection[0];
        var path = folder.Child(item.RawName);
        Perform(Say($"Couldn't create a link to “{item.Name}”"), async cancellation =>
            copy(await connection.Session.Link(path, hours, cancellation)));
    }

    /// <summary>A link may lead to a file, which only shows once it is followed.</summary>
    public bool CanCalculateHashes =>
        Connection is not null && Selection.Count > 0
        && Selection.All(item => item.Kind is EntryKind.File or EntryKind.Symlink);

    public async Task CalculateHashes(HashAlgorithm chosen)
    {
        if (!CanCalculateHashes || Folder is null || Connection is not { } connection) return;
        var (algorithm, what) = (Functions.HashName(chosen), Format.NameOrCount(Selection, item => item.Name));
        var hashing = connection.Session.Hashing([.. Selection.Select(PathOf)], chosen);
        try { await app.Interface.ShowHashes(Say($"{algorithm} of {what}"), hashing, connection); }
        catch (Exception error) when (!error.IsCancellation())
        {
            app.Interface.Tell(Say($"Couldn't calculate the hash of {what}"), error.Message, connection);
        }
    }

    public static bool IsValidSymlink(string name, string target) =>
        name.Length > 0 && name is not "." and not ".." && !name.Contains('/') && target.Length > 0;

    public void NewSymlink(string name, string target)
    {
        if (!CanCreateSymlink || !IsValidSymlink(name, target)
            || Folder is not { } folder || Connection is not { } connection) return;
        var raw = Encoding.UTF8.GetBytes(name.Normalize(NormalizationForm.FormC));
        Perform(Say("Couldn't create the symbolic link"), async cancellation =>
        {
            var used = await Change(connection, Say($"Creating “{folder.Child(raw).Text}”"),
                connection => connection.Session.Symlink(folder.Child(raw), target, cancellation));
            if (await Reload(folder, used, cancellation)) Reveal(raw);
            used.Changed(folder);
        });
    }

    /// <summary>The folder of the vault that is shown, unless that is locked.</summary>
    public RemotePath? OpenVault => Folder is { } folder ? Connection?.Session.OpenVault(folder) : null;

    /// <summary>There cannot be one in another.</summary>
    public bool CanCreateVault => CanAdd && Connection is not null && OpenVault is null;

    public static bool IsValidVault(string name, string password, string again) =>
        name.Length > 0 && name is not "." and not ".." && !name.Contains('/')
        && password.EnumerateRunes().Count() >= 8 && password == again;

    public void NewVault(string name, string password, bool remember)
    {
        if (!CanCreateVault || !IsValidVault(name, password, password)
            || Folder is not { } folder || Connection is not { } connection) return;
        var raw = Encoding.UTF8.GetBytes(name.Normalize(NormalizationForm.FormC));
        Perform(Say("Couldn't create the vault"), async cancellation =>
        {
            var used = await Change(connection, Say($"Creating “{folder.Child(raw).Text}”"),
                connection => connection.Session.CreateVault(folder.Child(raw), password, remember, cancellation));
            if (await Reload(folder, used, cancellation)) Reveal(raw);
            used.Changed(folder);
        });
    }

    private async Task<bool> Reload(RemotePath folder, Connection connection, CancellationToken cancellation) =>
        await ApplyReload(await connection.Contents(folder, fresh: true, cancellation), folder, connection, cancellation);

    internal async Task<bool> ApplyReload(
        IReadOnlyList<FileItem> contents, RemotePath folder, Connection connection, CancellationToken cancellation)
    {
        // The user may be elsewhere by now.
        if (Folder != folder || Connection != connection) return false;
        var sorted = await Sort(contents);
        cancellation.ThrowIfCancellationRequested();
        if (Folder != folder || Connection != connection) return false;
        items = sorted;
        Update();
        return true;
    }

    /// <summary>Returns whether there is anything to do. Whether it worked shows later.</summary>
    public bool Rename(FileItem item, string name)
    {
        if (Folder is not { } shown || Connection is not { } connection || name == item.Name) return false;
        var folder = item.FolderIn(shown);
        if (connection.IsTopList(folder)) return false;
        var failure = Say($"Couldn't rename “{item.Name}”");
        if (name.Length == 0 || name is "." or ".." || name.Contains('/'))
        {
            app.Interface.Tell(failure, Say("A name cannot be empty or contain “/”."), connection);
            return false;
        }
        var from = folder.Child(item.RawName);
        var raw = Encoding.UTF8.GetBytes(name.Normalize(NormalizationForm.FormC));
        var to = folder.Child(raw);
        Perform(failure, async cancellation =>
        {
            var used = await Change(connection, Say($"Renaming “{from.Text}” to “{name}”"),
                connection => connection.Session.Rename(from, item.Kind, to, cancellation));
            used.Moved(from, to, item.IsFolder);
            // A search follows what has changed by itself.
            if (item.Path is null && await Reload(folder, used, cancellation)) Reveal(raw, isFolder: item.IsFolder);
            used.Changed(folder);
        });
        return true;
    }

    /// <summary>Not every server has them.</summary>
    public bool CanEditPermissions => Connection is not null && Connection.Server.Kind.HasPermissions();

    /// <summary>Shows what there is to know about the selection, where permissions can be changed as well.</summary>
    public void ShowProperties()
    {
        if (Selection.Count == 0 || Folder is not { } folder || Connection is not { } connection) return;
        var items = Selection;
        var what = Format.NameOrCount(items, item => item.Name);
        RemotePath[] paths = [.. items.Select(PathOf)];
        var folders = items.Select(item => item.FolderIn(folder)).ToHashSet();
        if (!CanEditPermissions)
        {
            Show(null, null).Forget();
            return;
        }
        Perform(Say($"Couldn't show the properties of {what}"), async cancellation =>
        {
            ModeEdit? modes = null;
            string? problem = null;
            try { modes = await connection.Session.Modes(paths, cancellation); }
            // Such as of a link that leads nowhere. There is more to see than that.
            catch (StarportException error) when (!error.IsTransient && !error.IsCancellation()) { problem = error.Message; }
            Show(modes, problem).Forget();
        });

        // Nobody is waiting for the server meanwhile, but for the user.
        async Task Show(ModeEdit? modes, string? problem)
        {
            using var properties = new FileProperties(items, folder, connection.Session, modes, problem);
            if (await app.Interface.ShowProperties(properties, connection) is not { } edit) return;
            Perform(Say($"Couldn't change the permissions of {what}"), async cancellation =>
            {
                // Those that were changed already stay as they are if it is done again.
                await Change(connection, Say($"Changing the permissions of {what}"), async connection =>
                {
                    try { await connection.Session.SetModes(paths, edit, cancellation); }
                    // Some may have changed even if others couldn't.
                    finally
                    {
                        foreach (var folder in folders) connection.Changed(folder);
                    }
                });
            });
        }
    }

    public async Task Delete()
    {
        if (!CanChange || Folder is not { } folder || Connection is not { } connection) return;
        var targets = FileItem.Separate(Selection);
        var title = connection.Server.Title;
        var what = Format.NameOrCount(targets, item => item.Name);
        var answer = await app.Interface.Ask(new(
            Say($"Delete {what} from “{title}”?"),
            targets.Any(item => item.IsFolder)
                ? Say("Folder contents will also be deleted. This cannot be undone.") : Say("This cannot be undone."))
        {
            Choices = [new(Say("Delete"))],
        }, connection);
        if (answer.Choice is null) return;
        var files = targets.Select(item => (Path: item.PathIn(folder), item)).ToList();
        // If the server does not permit it, sudo mode is offered as for every other transfer.
        app.Transfers.Delete(files, connection);
    }

    /// <summary>Moves things that are being dragged. Never replaces anything.</summary>
    public void Move(DraggedFiles dragged, RemotePath folder)
    {
        var connection = Connection?.InCommon(dragged.Connection) ?? dragged.Connection;
        var what = Format.NameOrCount(dragged.Items, item => dragged.PathOf(item).Text);
        // What was moved already is not there to be moved again.
        var left = new Queue<FileItem>(dragged.Items.Where(item => item.FolderIn(dragged.Folder) != folder));
        var folders = dragged.Items.Select(item => item.FolderIn(dragged.Folder)).Append(folder).ToHashSet();
        Perform(Say("Some files couldn't be moved"), async cancellation =>
            await Change(connection, Say($"Moving {what} to “{folder.Text}”"), async connection =>
            {
                try
                {
                    while (left.TryPeek(out var item))
                    {
                        var (from, to) = (dragged.PathOf(item), folder.Child(item.RawName));
                        await connection.Session.Rename(from, item.Kind, to, cancellation);
                        left.Dequeue();
                        connection.Moved(from, to, item.IsFolder);
                    }
                }
                finally
                {
                    foreach (var touched in folders) connection.Changed(touched);
                }
            }));
    }

    /// <summary>Takes things that are being dragged from another server to the one that is shown.</summary>
    public void Copy(DraggedFiles dragged, RemotePath folder, bool isMove)
    {
        if (Connection is not { } connection || connection.IsTopList(folder) || (isMove && !dragged.CanLeave)) return;
        app.Transfers.Copy(
            dragged.Items.Select(item => (dragged.PathOf(item), item)), dragged.Connection, folder,
            connection, isMove);
    }

    /// <summary>What dragging the selection would take along.</summary>
    public DraggedFiles? Drag() =>
        Connection is null || Folder is null || Selection.Count == 0 ? null
            : new(Connection, Folder, FileItem.Separate(Selection));

    /// <summary>Without a target, to where the user wants downloads to be.</summary>
    public void Download(string? target = null)
    {
        if (Connection is { } connection && Folder is { } folder && Selection.Count > 0)
            Download(FileItem.Separate(Selection), target, connection, folder);
    }

    private void Download(
        IReadOnlyList<FileItem> files, string? target, Connection connection, RemotePath folder) =>
        app.Transfers.Download(
            files.Select(item => (item.PathIn(folder), item)), connection, target ?? app.Preferences.Downloads,
            // Nobody wants to be asked about what is in Downloads already.
            target is null && app.Preferences.Settings.Conflicts == ConflictRule.Ask ? Existing.KeepBoth : Existing.Fail);

    /// <summary>To the folder that is shown, or another one on the same server.</summary>
    public void Upload(IReadOnlyList<string> files, RemotePath? folder = null, Connection? connection = null)
    {
        connection ??= Connection;
        folder ??= Folder;
        if (connection is null || folder is null || files.Count == 0 || !app.Connections.Has(connection))
            return;
        if (!connection.IsTopList(folder)) app.Transfers.Upload(files, folder, connection);
    }
}
