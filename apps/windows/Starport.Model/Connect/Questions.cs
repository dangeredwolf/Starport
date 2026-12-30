using StarportCore;

namespace Starport;

/// <summary>
/// Answers the core's questions about one server, from the Credential Manager where possible and
/// otherwise by asking the user. The core knows when to do what, and cancels whatever is no longer of
/// interest.
/// </summary>
internal sealed class Questions(SavedServer server, SharedContext app) : IPrompter
{
    private readonly SynchronizationContext context = Threading.Context;
    /// <summary>Weak so the native session's prompter table cannot keep a closed connection alive.</summary>
    private WeakReference<Connection>? connection;

    public Connection? Connection
    {
        get => connection is not null && connection.TryGetTarget(out var target) ? target : null;
        set => connection = value is null ? null : new(value);
    }

    /// <summary>Its name may change while it is in use.</summary>
    private SavedServer Server => Connection?.Server ?? server;

    // The core calls these on threads of its own.

    public Task<Presence> ConfirmPresence(CancellationToken cancellation) =>
        context.Run(() => app.Interface.ConfirmPresence(
            Say($"Confirm that it is you to connect to “{Server.Title}”."), Connection, cancellation));

    public Task<string?> SavedSecret(SecretPurpose purpose, CancellationToken cancellation) =>
        context.Run(() => app.Secrets.Find(purpose));

    public Task SaveSecret(SecretPurpose purpose, string secret, CancellationToken cancellation) =>
        context.Run(async () =>
        {
            await app.Secrets.Store(secret, purpose);
            return true;
        });

    public Task<SecretAnswer?> Secret(SecretRequest request, string? jumpHost, CancellationToken cancellation) =>
        context.Run(async () =>
        {
            var answer = await Ask(QuestionFor(request, jumpHost), cancellation);
            return answer.Choice is null ? null : new SecretAnswer(answer.Text, answer.IsOptionOn);
        });

    public Task<bool> IsTrusted(TrustQuestion question, CancellationToken cancellation) => context.Run(() => Task.FromResult(
        question is TrustQuestion.Certificate it && app.Certificates.Contains(it.Fingerprint, it.Host)));

    public Task<TrustDecision> Trust(TrustQuestion question, string? jumpHost, CancellationToken cancellation) =>
        context.Run(() => Decide(question, jumpHost, cancellation));

    public Task Connected(CancellationToken cancellation) => context.Run(() => Connection?.Established());

    private async Task<Answer> Ask(Question question, CancellationToken cancellation) =>
        cancellation.IsCancellationRequested
            ? Answer.Cancelled : await app.Interface.Ask(question, Connection, cancellation);

    /// <summary>
    /// Who a question is about. That may be a server on the way, which goes by the name that the user has given it.
    /// </summary>
    private SavedServer Subject(string? jumpHost) => jumpHost is null ? Server : new() { Host = jumpHost };

    /// <summary>Also says that it is about a server on the way, if it is.</summary>
    private string Explain(string text, string? jumpHost)
    {
        if (jumpHost is null) return text;
        var note = Say($"This is the jump host on the way to “{Server.Title}”.");
        return text.Length == 0 ? note : $"{text}\n\n{note}";
    }

    internal Question QuestionFor(SecretRequest request, string? jumpHost = null)
    {
        var question = QuestionFor(request, Subject(jumpHost));
        return question with { Text = Explain(question.Text, jumpHost) };
    }

    private static Question QuestionFor(SecretRequest request, SavedServer server)
    {
        var remember = Say("Remember in Credential Manager");
        IReadOnlyList<Choice> connect = [new(Say("Connect"))];
        switch (request)
        {
            case SecretRequest.Password it:
                var isS3 = server.Kind.IsS3();
                List<string> lines = [];
                if (it.Retry)
                    lines.Add(isS3
                        ? Say($"Check the secret key for {it.User} on {it.Host} and try again.")
                        : Say($"Check the password for {it.User} on {it.Host} and try again."));
                if (it.Attempts.Length > 0)
                {
                    var attempts = string.Join("\n", it.Attempts.Select(attempt => "• " + attempt));
                    lines.Add(Say($"Starport tried these first:\n{attempts}"));
                }
                if (server.Kind.RevealsPassword())
                    lines.Add(Say("This connection is not encrypted. Others on the network can read the password."));
                return new(
                    (it.Retry, isS3) switch
                    {
                        (true, true) => Say("That secret key was not accepted"),
                        (true, false) => Say("That password was not accepted"),
                        (false, true) => Say($"Secret key for {it.User} on “{server.Title}”"),
                        (false, false) => Say($"Password for {it.User} on “{server.Title}”"),
                    },
                    string.Join("\n\n", lines))
                {
                    Choices = connect,
                    Field = new(isS3 ? Say("Secret key") : Say("Password"), IsSecret: true),
                    Option = remember,
                    IsOptionOn = true,
                };
            case SecretRequest.KeyPassphrase it:
                return new(
                    it.Retry ? Say("That passphrase was not correct") : Say("Passphrase for your SSH key"),
                    Say($"“{server.Title}” accepts the key {ShortPath(it.Path)}, which is locked with a passphrase."))
                {
                    Choices = connect,
                    Field = new(Say("Passphrase"), IsSecret: true),
                    Option = remember,
                    IsOptionOn = true,
                };
            case SecretRequest.Vault it:
                var vault = RemotePath.From(it.Folder);
                return new(
                    it.Retry ? Say("That password was not correct") : Say($"Password for the vault “{vault.DisplayName}”"),
                    Say($"The files in {it.Folder} on “{server.Title}” are encrypted with Cryptomator. They are " +
                        $"decrypted on this computer, and the server does not get to see the password."))
                {
                    Choices = [new(Say("Unlock"))],
                    Field = new(Say("Password"), IsSecret: true),
                    Option = remember,
                    IsOptionOn = true,
                };
            case SecretRequest.Challenge it:
                var label = it.Prompt.Trim(':', ' ', '\n', '\r');
                return new(
                    Say($"“{server.Title}” asks: {label}"),
                    it.Instructions.Length == 0 ? Say($"To log in to {it.Host}.") : it.Instructions)
                {
                    Choices = connect,
                    Field = new(label, IsSecret: !it.Echo),
                };
            default: throw new CoreFailure("An unknown kind of secret was asked for.");
        }
    }

    private static string ShortPath(string path)
    {
        var home = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
        return path.StartsWith(home + "\\", StringComparison.OrdinalIgnoreCase) ? "~" + path[home.Length..] : path;
    }

    private async Task<TrustDecision> Decide(TrustQuestion question, string? jumpHost, CancellationToken cancellation)
    {
        var server = Subject(jumpHost);
        switch (question)
        {
            case TrustQuestion.UnknownHost it:
                var name = it.Host == server.Title ? Format.Quoted(it.Host) : Say($"“{server.Title}” ({it.Host})");
                var algorithms = string.Join(", ", it.KnownAlgorithms);
                var isNew = it.KnownAlgorithms.Length == 0;
                var trust = await Ask(new(
                    isNew ? (jumpHost is null ? Say($"Trust the server {name}?") : Say($"Trust the jump host {name}?")) : Say($"{name} has a new type of key"),
                    Explain(isNew
                        ? Say("You have not connected to this server before. You can verify its fingerprint below.")
                        : Say($"Its key was previously of type {algorithms}. A " +
                          $"new type is normal after a server upgrade, but could also mean that someone is " +
                          $"impersonating the server."), jumpHost))
                {
                    Evidence = (it.Algorithm, it.Fingerprint),
                    Choices = [new(Say("Trust and connect"))],
                    IsRisky = !isNew,
                }, cancellation);
                return trust.Choice is null ? TrustDecision.Reject : TrustDecision.Always;

            case TrustQuestion.Certificate it:
                if (app.Certificates.Contains(it.Fingerprint, it.Host)) return TrustDecision.Always;
                var answer = await Ask(new(
                    Say($"The certificate of “{it.Host}” cannot be verified"),
                    server.Kind.IsS3()
                        ? Say($"Someone could be impersonating the server to get your files. The problem is: {it.Problem}")
                        : Say($"Someone could be impersonating the server to get your password. The problem is: {it.Problem}"))
                {
                    Evidence = (Say("Fingerprint"), it.Fingerprint),
                    Option = Say("Always trust this certificate"),
                    Choices = [new(Say("Connect anyway"))],
                    IsRisky = true,
                }, cancellation);
                if (answer.Choice is null) return TrustDecision.Reject;
                if (answer.IsOptionOn) app.Certificates.Trust(it.Fingerprint, it.Host);
                return TrustDecision.Once;

            case TrustQuestion.Command it:
                var run = await Ask(new(
                    Say($"Run this command to connect to “{server.Title}”?"),
                    Explain(
                        Say("Your SSH configuration uses it to reach the server. Only go on if you know what it does."),
                        jumpHost))
                {
                    Evidence = (Say("Command"), it.CommandLine),
                    Choices = [new(Say("Run and connect"))],
                    IsRisky = true,
                }, cancellation);
                return run.Choice is null ? TrustDecision.Reject : TrustDecision.Always;

            default: return TrustDecision.Reject;
        }
    }
}
