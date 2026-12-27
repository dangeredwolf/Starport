using System.Diagnostics;
using System.Runtime.InteropServices;
using StarportCore;

namespace Starport;

public abstract record EditState
{
    /// <summary>Being looked up on the server or, given a job, downloaded.</summary>
    public sealed record Opening(Job? Job) : EditState;
    /// <summary>The server has what is in the file.</summary>
    public sealed record Settled : EditState;
    /// <summary>The file was written to. Finding out whether that made a difference.</summary>
    public sealed record Checking : EditState;
    public sealed record Uploading(Job Job) : EditState;
    /// <summary>It did not work, for reasons that tend to go away by themselves.</summary>
    public sealed record Waiting(string Reason) : EditState;
    /// <summary>The server has something else than what was opened, or nothing at all.</summary>
    public sealed record Conflict(string? Theirs) : EditState;
    public sealed record Refused(Exception Error) : EditState;
}

/// <summary>A file from a server that was opened in another app. Whenever that app saves it, it is uploaded.</summary>
public sealed class Edit
{
    /// <summary>Apps may take a moment to write a file. This long without a change means that they are done.</summary>
    internal static TimeSpan Quiet { get; set; } = TimeSpan.FromMilliseconds(400);
    internal static TimeSpan FirstRetry { get; set; } = TimeSpan.FromSeconds(10);

    private readonly EditCenter center;
    private EditState state = new EditState.Settled();
    private CancellationTokenSource? question;

    /// <summary>Knows what of the file is on the server, and what to do if it does not get there.</summary>
    private readonly EditTracker tracker = new();
    private (Task Task, CancellationTokenSource Cancellation)? opening;
    private (Task Task, CancellationTokenSource Cancellation)? worker;
    private CancellationTokenSource? retry;
    /// <summary>What the current upload or download goes over.</summary>
    private Connection? connection;
    private Connection? sudoConnection;
    /// <summary>The sudo mode of the tab that this goes through, for as long as that is on.</summary>
    internal Connection? SudoConnection
    {
        get => sudoConnection is { IsClosed: false } ? sudoConnection : null;
        set => sudoConnection = value;
    }

    public WorkingCopy Copy { get; private set; }
    public string Folder { get; }
    /// <summary>When this last arrived on the server, since Starport was started.</summary>
    public DateTimeOffset? Uploaded { get; private set; }
    /// <summary>In a row, and since the user was told.</summary>
    public int Failures => (int)tracker.Failures();
    /// <summary>Whether it was opened since Starport was started, so that it is likely to be saved again.</summary>
    public bool IsInUse { get; private set; }

    internal Edit(WorkingCopy copy, string folder, EditCenter center)
    {
        Copy = copy;
        Folder = folder;
        this.center = center;
    }

    public EditState State
    {
        get => state;
        private set
        {
            state = value;
            // Nobody should have to answer a question that has settled itself.
            if (!NeedsDecision) question?.Cancel();
            center.OnChanged(this);
        }
    }

    public string File => Path.Combine(Folder, Copy.File);
    private string Outgoing => Path.Combine(Folder, "outgoing");
    private string Incoming => Path.Combine(Folder, "incoming");

    public RemotePath RemotePath => new(Copy.Path);
    public string Name => RemotePath.DisplayName;

    /// <summary>Whether quitting now would leave the server without the latest changes.</summary>
    public bool IsUnsent => state switch
    {
        EditState.Opening or EditState.Settled => Copy.Digest is not null && tracker.Settled() is not null && IsTouched,
        _ => true,
    };

    /// <summary>Whether the file was written to since it was the same as on the server.</summary>
    private bool IsTouched => tracker.IsTouched(Stamp.Of(File));

    /// <summary>What is going on right now, for as long as there is progress to report.</summary>
    public Job? Job => state switch
    {
        EditState.Opening opening => opening.Job,
        EditState.Uploading uploading => uploading.Job,
        _ => null,
    };

    /// <summary>Something that was saved is not on the server, and will not be there any moment.</summary>
    public bool NeedsAttention => state switch
    {
        EditState.Waiting or EditState.Conflict or EditState.Refused => true,
        // Another try is not yet a success.
        EditState.Checking or EditState.Uploading => Failures > 0,
        _ => false,
    };

    /// <summary>Waiting does not help.</summary>
    public bool NeedsDecision => state is EditState.Conflict or EditState.Refused;

    /// <summary>Merely having been opened is not news.</summary>
    public bool IsNoteworthy => Job is not null || NeedsAttention || Uploaded is not null;

    /// <summary>Makes sure that the file is what the server has, unless there are changes to it here.</summary>
    internal async Task Prepare(CancellationToken cancellation)
    {
        Copy = Copy with { Used = DateTimeOffset.Now };
        IsInUse = true;
        if (Copy.Digest is not null) Copy.Save(Folder);
        if (state is EditState.Checking && worker is { } working) await working.Task;
        if (opening is null && state is EditState.Settled && (!IsTouched || Copy.Digest is null))
        {
            var stop = new CancellationTokenSource();
            opening = (Task.CompletedTask, stop);
            opening = (Download(stop.Token), stop);
        }
        if (opening is not { } going) return;
        using (cancellation.Register(going.Cancellation.Cancel)) await going.Task;
    }

    private async Task Download(CancellationToken cancellation)
    {
        State = new EditState.Opening(null);
        try
        {
            // So that the caller knows about this before it can be over.
            await Task.Yield();
            var connection = Connect();
            if (Copy.Version is { } version && tracker.Settled() is not null && Stamp.Of(File) is not null
                && await connection.Session.Version(RemotePath, cancellation) == version) return;
            await Fetch(connection, tracker.Settled(), cancellation);
        }
        finally
        {
            opening = null;
            if (state is EditState.Opening) State = new EditState.Settled();
        }
    }

    private Connection Connect() => connection = SudoConnection ?? center.ConnectionTo(Copy.Server);

    /// <summary>Replaces the file with what the server has, unless it is written to in the meantime.</summary>
    private async Task Fetch(Connection connection, FileStamp? expected, CancellationToken cancellation)
    {
        var job = connection.Session.Fetch(RemotePath, Incoming, null);
        State = new EditState.Opening(job);
        var version = (await job.Run(cancellation)).Version;
        var digest = await WorkingCopy.DigestOf(Incoming, cancellation);
        // If it was, the next upload will notice the conflict.
        var now = Stamp.Of(File);
        if (now is not null && now != expected) return;
        Directory.CreateDirectory(Path.GetDirectoryName(File)!);
        try
        {
            // In one step, so that an app that has the file open never sees half of it.
            System.IO.File.Move(Incoming, File, overwrite: true);
        }
        catch (Exception error) when (now is not null && error is IOException or UnauthorizedAccessException)
        {
            throw new IOException(
                Say("The server has a newer version, but an app that has the file open keeps it from being " +
                "replaced. Close it there first."), error);
        }
        tracker.Settle(Stamp.Of(File));
        var updated = Copy with { Version = version, Digest = digest };
        // Without the record, later changes would be lost if Starport quit.
        updated.Save(Folder);
        Copy = updated;
    }

    /// <summary>Something happened near the file. Uploads it if it was changed.</summary>
    internal void Look()
    {
        if (worker is not null || Copy.Digest is null || state is EditState.Conflict) return;
        if (tracker.IsNew(Stamp.Of(File))) Start();
    }

    private void Start()
    {
        retry?.Cancel();
        retry = null;
        State = new EditState.Checking();
        var stop = new CancellationTokenSource();
        worker = (Task.CompletedTask, stop);
        worker = (WorkUntilDone(stop.Token), stop);
    }

    private async Task WorkUntilDone(CancellationToken cancellation)
    {
        await Task.Yield();
        try { await Work(cancellation); }
        finally { worker = null; }
        // It may have been saved again just now, when nobody was looking.
        if (state is EditState.Settled) Look();
    }

    private async Task Work(CancellationToken cancellation)
    {
        do
        {
            if (await Rest(cancellation) is not { } stamp) break;
            tracker.Attempt(stamp);
            try
            {
                var digest = await WorkingCopy.Copy(File, Outgoing, cancellation);
                if (Stamp.Of(File) != stamp) continue;
                if (tracker.NeedsUpload(digest == Copy.Digest)) await Upload(digest, cancellation);
                tracker.Settle(stamp);
            }
            catch (Exception error)
            {
                await Handle(error, cancellation);
                return;
            }
        } while (IsTouched && !cancellation.IsCancellationRequested);
        try { System.IO.File.Delete(Outgoing); }
        catch (IOException) { }
        State = cancellation.IsCancellationRequested && IsTouched
            ? new EditState.Waiting(Say("Stopped.")) : new EditState.Settled();
    }

    /// <summary>Waits until nobody is writing to the file.</summary>
    private async Task<FileStamp?> Rest(CancellationToken cancellation)
    {
        var last = Stamp.Of(File);
        while (!cancellation.IsCancellationRequested)
        {
            await Task.Delay(Quiet, CancellationToken.None);
            var now = Stamp.Of(File);
            if (now == last) return now;
            last = now;
        }
        return null;
    }

    private async Task Upload(string digest, CancellationToken cancellation)
    {
        var connection = Connect();
        var job = tracker.KeepsBoth()
            ? connection.Session.StoreCopy(Outgoing, RemotePath)
            : connection.Session.Store(Outgoing, RemotePath, Copy.Version);
        State = new EditState.Uploading(job);
        var outcome = await job.Run(cancellation);
        Copy = Copy with
        {
            Path = outcome.Remote?.Bytes ?? Copy.Path,
            Version = outcome.Version,
            Digest = digest,
            Used = DateTimeOffset.Now,
        };
        tracker.Uploaded();
        Uploaded = DateTimeOffset.Now;
        // If this fails, the next start finds that the server has the same content already.
        try { Copy.Save(Folder); }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException) { }
        connection.Changed(RemotePath.Parent());
    }

    private async Task Handle(Exception error, CancellationToken cancellation)
    {
        var problem = error as StarportException;
        // Also if the user did not want to enter a password. They know that this stops it.
        EditFailure failure = cancellation.IsCancellationRequested || error.IsCancellation() ? new EditFailure.Stopped()
            : problem is not null ? new EditFailure.Failed(problem.Kind)
            : IsLocked(error) ? new EditFailure.Locked()
            : new EditFailure.Other();
        switch (tracker.Failed(failure, (ulong)FirstRetry.TotalMilliseconds))
        {
            case EditStep.Stop:
                State = new EditState.Waiting(Say("Stopped."));
                break;
            case EditStep.Compare:
                string? theirs;
                try
                {
                    theirs = await VersionOnServer(cancellation);
                }
                catch (Exception another)
                {
                    await Handle(another, cancellation);
                    return;
                }
                State = new EditState.Conflict(theirs);
                center.Complain(this);
                break;
            case EditStep.Wait wait:
                State = new EditState.Waiting(problem?.Message ?? Say("Another app is using the file."));
                if (wait.Tell) center.Complain(this);
                RetryAfter(TimeSpan.FromMilliseconds(wait.Milliseconds)).Forget();
                break;
            case EditStep.Refuse:
                State = new EditState.Refused(error);
                center.Complain(this);
                break;
        }
    }

    private static bool IsLocked(Exception error)
    {
        const int sharingViolation = 32, lockViolation = 33;
        return error is IOException && Marshal.GetHRForException(error) is var result
            && (result & 0xFFFF) is sharingViolation or lockViolation;
    }

    private async Task RetryAfter(TimeSpan pause)
    {
        var stop = retry = new();
        await Task.Delay(pause, stop.Token);
        TryAgain();
    }

    private async Task<string?> VersionOnServer(CancellationToken cancellation)
    {
        try
        {
            return await Connect().Session.Version(RemotePath, cancellation);
        }
        catch (StarportException error) when (error.Kind == ErrorKind.NotFound)
        {
            return null;
        }
    }

    public void TryAgain()
    {
        if (worker is not null || !IsUnsent || state is EditState.Conflict) return;
        tracker.Retry();
        Start();
    }

    /// <summary>Does nothing to what is waiting for the user.</summary>
    internal void TryAgainIfWaiting()
    {
        if (state is EditState.Waiting) TryAgain();
    }

    public void Stop()
    {
        opening?.Cancellation.Cancel();
        worker?.Cancellation.Cancel();
        retry?.Cancel();
        retry = null;
    }

    internal void Disconnected(Connection connection)
    {
        if (this.connection != connection) return;
        this.connection = null;
        opening?.Cancellation.Cancel();
        if (state is EditState.Uploading) worker?.Cancellation.Cancel();
    }

    internal void Moved(RemotePath from, RemotePath to, bool isFolder)
    {
        if (!RemotePath.IsInside(from)) return;
        // On S3, a folder may have the same name as this file, and is something else.
        if (Copy.Server.Kind.IsS3() && isFolder == (RemotePath == from)) return;
        Copy = Copy with { Path = [.. to.Bytes, .. Copy.Path.AsSpan(from.Bytes.Length)] };
        try { Copy.Save(Folder); }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            Trace.TraceError($"Cannot save where {Folder} is now: {error}");
        }
        center.OnChanged(this);
    }

    internal void ForgetUpload() => Uploaded = null;

    /// <summary>Uploads this version in place of what is there now, but not of anything that comes later.</summary>
    public void ReplaceTheirs()
    {
        if (state is not EditState.Conflict conflict || worker is not null) return;
        Copy = Copy with { Version = conflict.Theirs };
        Start();
    }

    public void KeepBoth()
    {
        if (state is not EditState.Conflict || worker is not null) return;
        tracker.KeepBoth();
        Start();
    }

    /// <summary>What was changed here goes to the Recycle Bin.</summary>
    public async Task UseTheirs()
    {
        if (state is not EditState.Conflict || worker is not null || opening is not null) return;
        var stop = new CancellationTokenSource();
        opening = (Task.CompletedTask, stop);
        var task = ReplaceWithTheirs(stop.Token);
        opening = (task, stop);
        await task;
    }

    private async Task ReplaceWithTheirs(CancellationToken cancellation)
    {
        var before = state;
        try
        {
            // So that the caller registers this before it can be over or cancelled.
            await Task.Yield();
            var mine = Stamp.Of(File);
            await TrashChanges(cancellation);
            cancellation.ThrowIfCancellationRequested();
            await Fetch(Connect(), mine, cancellation);
            if (state is EditState.Opening) State = new EditState.Settled();
        }
        catch
        {
            State = before;
            throw;
        }
        finally
        {
            opening = null;
        }
        Look();
    }

    /// <summary>A copy of them, as the app that has the file open may not let go of it.</summary>
    internal async Task TrashChanges(CancellationToken cancellation = default)
    {
        if (Stamp.Of(File) is null) return;
        var discarded = Path.Combine(Folder, "discarded");
        if (Directory.Exists(discarded)) Directory.Delete(discarded, recursive: true);
        Directory.CreateDirectory(discarded);
        try
        {
            var copy = Path.Combine(discarded, Path.GetFileName(File));
            await WorkingCopy.Copy(File, copy, cancellation);
            cancellation.ThrowIfCancellationRequested();
            center.Trash(copy);
        }
        finally
        {
            if (Directory.Exists(discarded)) Directory.Delete(discarded, recursive: true);
        }
    }

    public (string Title, string Detail) Describe()
    {
        var name = Format.Quoted(Name);
        return state switch
        {
            EditState.Opening it => (Say($"Opening {name}"), it.Job?.Totals().Progress().Text() ?? Say("Waiting…")),
            EditState.Uploading when Failures > 0 => (Say($"{name} is not on the server yet"), Say("Trying again…")),
            EditState.Uploading it => (Say($"Saving {name}"), it.Job.Totals().Progress().Text()),
            EditState.Waiting it => (Say($"{name} is not on the server yet"), it.Reason),
            EditState.Conflict it => (
                it.Theirs is null ? Say($"{name} was deleted on the server") : Say($"{name} was changed on the server"),
                Say("Your changes haven’t uploaded.")),
            EditState.Refused it => (
                Say($"{name} couldn't be saved to the server"), Format.Capitalized(Functions.WithoutPath(it.Error.Message, Name))),
            _ => (Say($"Saved {name}"), Uploaded is { } time ? Where(Format.Time(time)) : ""),
        };

        string Where(string time)
        {
            var (folder, server) = (RemotePath.Parent().DisplayName, Copy.Server.Title);
            return Say($"To “{folder}” on “{server}” at {time}");
        }
    }

    /// <summary>Lets the user decide what is to become of changes that did not make it to the server.</summary>
    public async Task Ask()
    {
        if (!NeedsDecision || question is not null) return;
        var (title, detail) = Describe();
        var stays = Say("Until you decide, your version stays on this PC.");
        var staysUntilSaved = detail + "\n\n" + Say("Your version stays on this PC until it can be saved.");
        var (text, choices) = state switch
        {
            EditState.Conflict { Theirs: not null } => (stays,
                new (Choice Choice, Func<Task> Act)[]
                {
                    (new(Say("Keep both"), Say("Saves your version under another name.")), Do(KeepBoth)),
                    (new(Say("Replace theirs"), Say("Overwrites the server copy.")), Do(ReplaceTheirs)),
                    (new(Say("Use theirs"), Say("Your version goes to the Recycle Bin.")), UseTheirs),
                }),
            EditState.Conflict => (stays,
                [
                    (new(Say("Save again"), Say("Restores the file on the server.")), Do(ReplaceTheirs)),
                    (new(Say("Discard mine"), Say("Your version goes to the Recycle Bin.")), Discard),
                ]),
            EditState.Refused { Error: StarportException { Kind: ErrorKind.PermissionDenied } }
                when Copy.Server.Kind == ServerKind.Sftp && SudoConnection is null =>
                (staysUntilSaved,
                [
                    (new(Say("Try again")), Do(TryAgain)),
                    (new(Say("Enter sudo mode")), EnterSudo),
                    (new(Say("Save a copy…")), Export),
                    (new(Say("Discard mine"), Say("Your version goes to the Recycle Bin.")), Discard),
                ]),
            _ => (staysUntilSaved,
                [
                    (new(Say("Try again")), Do(TryAgain)),
                    (new(Say("Save a copy…")), Export),
                    (new(Say("Discard mine"), Say("Your version goes to the Recycle Bin.")), Discard),
                ]),
        };
        question = new();
        Answer answer;
        try
        {
            answer = await center.Interface.Ask(
                new(title, text) { Choices = [.. choices.Select(c => c.Choice)], Cancel = Say("Decide later") },
                center.ConnectionFor(this), question.Token);
        }
        finally { question = null; }
        if (answer.Choice is not { } index) return;
        try
        {
            await choices[index].Act();
        }
        catch (Exception error)
        {
            if (!error.IsCancellation())
                center.Interface.Tell(Say($"That didn't work for “{Name}”"), error.Message, center.ConnectionFor(this));
        }

        static Func<Task> Do(Action action) => () =>
        {
            action();
            return Task.CompletedTask;
        };
    }

    /// <summary>Saves what the server did not permit, in a tab that then stays in sudo mode.</summary>
    private async Task EnterSudo()
    {
        var elevated = await center.Interface.EnterSudo(
            center.ConnectionTo(Copy.Server), Say($"Saving “{RemotePath.Text}”"), opensTab: true);
        if (elevated is null || state is not EditState.Refused) return;
        SudoConnection = elevated;
        TryAgain();
    }

    private Task Discard() => center.Remove(this, discardingChanges: true);

    private async Task Export()
    {
        var target = await center.Interface.AskWhereToSave(Path.GetFileName(File), center.ConnectionFor(this));
        if (target is not null) await WorkingCopy.Copy(File, target, CancellationToken.None);
    }
}
