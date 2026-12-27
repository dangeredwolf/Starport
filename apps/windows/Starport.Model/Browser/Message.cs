using StarportCore;

namespace Starport;

public enum MessageKind { Server, Loading, Stopped, Problem, Untrusted }

/// <summary>Says why there are no files to see, and what can be done about it.</summary>
public sealed record Message(MessageKind Kind, string Title, string Detail, string Action)
{
    /// <summary>Nothing if there are files to see.</summary>
    public static Message? For(Browser browser, bool hasServers = false)
    {
        var server = browser.Location?.Server;
        return browser.State switch
        {
            BrowserState.Empty => hasServers
                ? new(MessageKind.Server, Say("No server selected"), "", Say("Connect to a server"))
                : new(MessageKind.Server, Say("Welcome to Starport"), "", Say("Connect to a server")),
            BrowserState.Loading => new(
                MessageKind.Loading,
                browser.Connection?.IsEstablished == true || server is null
                    ? Say("Loading…") : Say($"Connecting to “{server.Title}”…"), "",
                Say("Cancel")),
            BrowserState.Failed failed => Failure(failed.Error, server is null ? Say("the server") : Format.Quoted(server.Title)) with
            {
                Action = browser.CanRetryWithSudo ? Say("Enter sudo mode…") : Say("Try again"),
            },
            _ => null,
        };
    }

    private static Message Failure(Exception error, string name)
    {
        if (error.IsCancellation()) return new(MessageKind.Stopped, Say("Stopped"), "", Say("Try again"));
        var kind = (error as StarportException)?.Kind;
        var title = kind switch
        {
            ErrorKind.Unreachable => Say($"Couldn't connect to {name}"),
            ErrorKind.AuthenticationFailed => Say($"Couldn't log in to {name}"),
            ErrorKind.Untrusted => Say($"The identity of {name} was not accepted"),
            ErrorKind.ConnectionLost or ErrorKind.TimedOut => Say($"Lost contact with {name}"),
            ErrorKind.NotFound => Say("This folder does not exist"),
            ErrorKind.PermissionDenied => Say("You may not open this folder"),
            _ => Say("Something went wrong"),
        };
        return new(
            kind == ErrorKind.Untrusted ? MessageKind.Untrusted : MessageKind.Problem, title, error.Message, Say("Try again"));
    }
}
