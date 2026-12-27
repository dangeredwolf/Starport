using StarportCore;

namespace Starport;

public abstract record DriveStatus(ServerDrive Drive)
{
    public sealed record Failure(ServerDrive Drive, Exception Error) : DriveStatus(Drive);
    /// <summary>All that will still happen by itself.</summary>
    public sealed record Uploads(ServerDrive Drive) : DriveStatus(Drive);
    public sealed record Stuck(ServerDrive Drive, DriveFile File) : DriveStatus(Drive);
    public sealed record KeptBoth(ServerDrive Drive, RemotePath File, RemotePath Copy) : DriveStatus(Drive);
    /// <summary>The user has disconnected before everything was uploaded.</summary>
    public sealed record LeftBehind(ServerDrive Drive) : DriveStatus(Drive);

    internal static IEnumerable<DriveStatus> Of(ServerDrive drive)
    {
        if (drive.IsDisconnected)
        {
            if (drive.Report.Files.Length > 0) yield return new LeftBehind(drive);
            yield break;
        }
        foreach (var file in drive.Stuck) yield return new Stuck(drive, file);
        if (drive.State is DriveState.Failed failed) yield return new Failure(drive, failed.Error);
        if (drive.IsUploading) yield return new Uploads(drive);
        foreach (var (file, copy) in drive.KeptBoth) yield return new KeptBoth(drive, file, copy);
    }

    /// <summary>
    /// The same for as long as it is about the same thing. Windows takes no more than 64 characters for a notification.
    /// </summary>
    public string Id => this switch
    {
        Stuck it => $"{Drive.Connection.Server.Id}-{it.File.Id:x}-{it.File.Path.GetHashCode():x}",
        KeptBoth it => $"{Drive.Connection.Server.Id}-{it.Copy.GetHashCode():x}",
        _ => $"{Drive.Connection.Server.Id}-{GetType().Name}",
    };

    public (string Title, string Detail) Describe()
    {
        var server = Format.Quoted(Drive.Connection.Server.Title);
        switch (this)
        {
            case Failure it:
                return (Say($"{server} couldn't be shown in File Explorer"), Format.Capitalized(it.Error.Message));
            case Uploads:
                DriveFile[] files = [.. Drive.Report.Files.Where(file => !file.IsStuck)];
                var problem = files.Any(file => file.IsUploading)
                    ? null : files.Select(file => file.Problem).FirstOrDefault(problem => problem is not null);
                if (problem is not null) return (NotYet(files), Format.Capitalized(problem));
                var what = Format.NameOrCount(files, file => file.Path.DisplayName);
                var (done, all) = (Drive.Report.BytesDone, Drive.Report.Bytes);
                return (Say($"Uploading {what} to {server}"), all == 0 ? Say("Waiting…") : Format.Part(done, all));
            case Stuck { File: var file }:
                var name = file.Path.DisplayName;
                return (
                    Say($"“{name}” couldn't be saved to the server"),
                    Format.Capitalized(Functions.WithoutPath(file.Problem ?? "", file.Path.DisplayName)));
            case KeptBoth it:
                var (original, copy) = (it.File.DisplayName, it.Copy.DisplayName);
                return (Say($"“{original}” was changed on the server as well"), Say($"Yours is next to it as “{copy}”."));
            default:
                return (NotYet(Drive.Report.Files), Say("Uploads resume when you next connect."));
        }

        string NotYet(DriveFile[] files)
        {
            if (files is [var only])
            {
                var file = Format.Quoted(only.Path.DisplayName);
                return Say($"{file} is not on {server} yet");
            }
            var count = Format.Count((ulong)files.Length);
            return Say(files.Length, $"{count} item is not on {server} yet", $"{count} items are not on {server} yet");
        }
    }

    /// <summary>While something is going on.</summary>
    internal Totals? Totals => this is not Uploads ? null : new(
        (ulong)Drive.Report.Files.Count(file => !file.IsStuck), 0, Drive.Report.Bytes, Drive.Report.BytesDone, true);

    internal bool IsProblem => this is Failure or Stuck;

    /// <summary>Lets the user decide what is to become of a file that the server does not want.</summary>
    internal async Task Ask(IUserInterface ui)
    {
        if (this is not Stuck { File: var file }) return;
        var (title, detail) = Describe();
        var connection = Drive.Connection;
        var answer = await ui.Ask(new(title, detail + "\n\n" + Say("Your version stays on this PC until it can be saved."))
        {
            Choices =
            [
                new(Say("Try again")),
                new(Say("Save a copy…"), Say("Puts your version somewhere else on this PC.")),
                new(Say("Discard mine"), Say("Your version goes to the Recycle Bin.")),
            ],
            Cancel = Say("Decide later"),
        }, connection);
        await ui.Try(Say($"That didn't work for “{file.Path.DisplayName}”"), connection, async () =>
        {
            switch (answer.Choice)
            {
                case 0: Drive.TryAgain(evenStuck: true); break;
                case 1:
                    var name = Functions.LocalName(file.Path.Name() ?? []);
                    if (await ui.AskWhereToSave(name, connection) is { } target) await Drive.Save(file, target);
                    break;
                case 2: await Drive.Discard(file); break;
            }
        });
    }
}
