using StarportCore;

namespace Starport;

/// <summary>One of several things to do. The detail says what comes of it, where that is not obvious.</summary>
public sealed record Choice(string Title, string? Detail = null);

public sealed record QuestionField(string Label, bool IsSecret, string Text = "");

public sealed record Question(string Title, string Text = "")
{
    /// <summary>Without any, there is only something to read.</summary>
    public IReadOnlyList<Choice> Choices { get; init; } = [];
    /// <summary>What it says on the button for doing nothing.</summary>
    public string Cancel { get; init; } = Say("Cancel");
    /// <summary>Doing nothing is the better choice for whoever is not sure.</summary>
    public bool IsRisky { get; init; }
    public QuestionField? Field { get; init; }
    /// <summary>To be ticked, or not.</summary>
    public string? Option { get; init; }
    public bool IsOptionOn { get; init; }
    /// <summary>Where to read more, and what to call that.</summary>
    public (string Title, string Address)? Link { get; init; }
    /// <summary>Something to compare character by character, or many lines, and what that is.</summary>
    public (string Title, string Text)? Evidence { get; init; }
}

/// <summary>Which choice it was, counted from 0, or none if the user cancelled.</summary>
public sealed record Answer(int? Choice, string Text = "", bool IsOptionOn = false)
{
    public static readonly Answer Cancelled = new((int?)null);
}

public interface IUserInterface
{
    /// <summary>
    /// Asks in a window that has to do with <paramref name="connection"/>. If the reason for asking
    /// goes away, then so does the question.
    /// </summary>
    Task<Answer> Ask(Question question, Connection? connection, CancellationToken cancellation = default);

    /// <summary>
    /// Has Windows make sure that it is the owner of the account who is using it, and tell them the reason.
    /// </summary>
    Task<Presence> ConfirmPresence(string reason, Connection? connection, CancellationToken cancellation = default);

    /// <summary>
    /// Shows what there is to know about files, until the user has seen it. Returns which permissions they
    /// should have, or <c>null</c> if those should stay as they are.
    /// </summary>
    Task<ModeEdit?> ShowProperties(FileProperties properties, Connection? connection);

    /// <summary>
    /// Calculates hashes and shows them until the user has seen enough. Fails if there are none.
    /// </summary>
    Task ShowHashes(string title, Hashing hashing, Connection? connection);

    /// <summary>Where to save something. Asks whether to replace what is there.</summary>
    Task<string?> AskWhereToSave(string name, Connection? connection);

    /// <summary>
    /// Asks to enter sudo mode in a tab that shows the server, which that then stays in, and returns the
    /// connection of that. Does not ask if that was done already. There is none if the user does not want to, or
    /// if there is no such tab, unless it may be opened. The task is what the user has no permission for, such as
    /// “Deleting this”.
    /// </summary>
    Task<Connection?> EnterSudo(Connection ordinary, string task, bool opensTab = false);
}

public static class UserInterfaceExtensions
{
    /// <summary>Says something without waiting until it has been read.</summary>
    public static void Tell(this IUserInterface ui, string title, string text, Connection? connection) =>
        ui.Ask(new(title, text) { Cancel = Say("OK") }, connection).Forget();

    /// <summary>Does something, and says so if it fails. Not if it was cancelled, as whoever did that knows.</summary>
    public static async Task Try(this IUserInterface ui, string title, Connection? connection, Func<Task> action)
    {
        try
        {
            await action();
        }
        catch (Exception error)
        {
            if (!error.IsCancellation()) ui.Tell(title, error.Message, connection);
        }
    }
}
