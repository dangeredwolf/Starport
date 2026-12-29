using System.Text;

// The generated declarations, made pleasant to use from C#.

namespace StarportCore
{
    public sealed partial class StarportException
    {
        public ErrorKind Kind => ((StarportError.Failed)Error).Kind;
        public override string Message => ((StarportError.Failed)Error).Message;

        /// <summary>The connection is at fault, so trying again may help.</summary>
        public bool IsTransient => Kind is ErrorKind.ConnectionLost or ErrorKind.TimedOut or ErrorKind.Unreachable;

        public StarportException(ErrorKind kind, string message) : this(new StarportError.Failed(kind, message)) { }
    }

    public sealed partial record RemotePath
    {
        public static readonly RemotePath Root = From("/");

        public static RemotePath From(string text) => new(Encoding.UTF8.GetBytes(text));

        /// <summary>For display only: names that are not UTF-8 do not survive this.</summary>
        public string Text => Encoding.UTF8.GetString(Bytes);

        public string DisplayName => Name() is { } name ? Encoding.UTF8.GetString(name) : "/";

        public bool IsRoot => this == Root;

        internal RemotePath WithoutTrailingSlashes()
        {
            var length = Bytes.AsSpan().TrimEnd((byte)'/').Length;
            return length == Bytes.Length ? this : length == 0 ? Root : new(Bytes[..length]);
        }

        // Arrays are only equal to themselves.
        public bool Equals(RemotePath? other) => other is not null && Bytes.AsSpan().SequenceEqual(other.Bytes);

        public override int GetHashCode()
        {
            HashCode hash = default;
            hash.AddBytes(Bytes);
            return hash.ToHashCode();
        }

        public override string ToString() => Text;
    }
}

namespace Starport
{
    using StarportCore;

    public static class CoreExtensions
    {
        public static bool IsCancellation(this Exception error) =>
            error is OperationCanceledException or StarportException { Kind: ErrorKind.Cancelled };

        /// <summary>Runs a call into the core so that a token of ours also stops the Rust side.</summary>
        private static async Task<T> Cancellable<T>(Func<Cancellation, Task<T>> call, CancellationToken token)
        {
            token.ThrowIfCancellationRequested();
            var cancellation = new Cancellation();
            using (token.UnsafeRegister(static c => ((Cancellation)c!).Cancel(), cancellation))
                return await call(cancellation).ConfigureAwait(false);
        }

        private static Task Cancellable(Func<Cancellation, Task> call, CancellationToken token) =>
            Cancellable(async cancellation =>
            {
                await call(cancellation).ConfigureAwait(false);
                return true;
            }, token);

        public static Task<RemotePath> StartFolder(this Session session, string folder, CancellationToken token) =>
            Cancellable(c => session.StartFolder(folder, c), token);

        public static Task<Listing> Contents(
            this Session session, RemotePath folder, bool fresh, CancellationToken token) =>
            Cancellable(c => session.Contents(folder, fresh, c), token);

        public static Task<bool> IsFolder(this Session session, RemotePath path, CancellationToken token) =>
            Cancellable(c => session.IsFolder(path, c), token);

        public static Task<RemotePath> Resolve(this Session session, RemotePath path, CancellationToken token) =>
            Cancellable(c => session.Resolve(path, c), token);

        public static Task<string> Version(this Session session, RemotePath path, CancellationToken token) =>
            Cancellable(c => session.Version(path, c), token);

        /// <summary>An address where anyone can download a file for this many hours.</summary>
        public static Task<string> Link(this Session session, RemotePath path, int hours, CancellationToken token) =>
            Cancellable(c => session.Link(path, (ulong)hours * 60 * 60, c), token);

        public static Task MakeFolder(this Session session, RemotePath path, CancellationToken token) =>
            Cancellable(c => session.MakeFolder(path, c), token);

        /// <summary>Creates a folder with a Cryptomator vault in it, which is open from then on.</summary>
        public static Task CreateVault(
            this Session session, RemotePath folder, string password, bool remember, CancellationToken token) =>
            Cancellable(c => session.CreateVault(folder, password, remember, c), token);

        public static Task Symlink(this Session session, RemotePath path, string target, CancellationToken token) =>
            Cancellable(c => session.Symlink(path, target, c), token);

        public static Task Rename(
            this Session session, RemotePath from, EntryKind kind, RemotePath to, CancellationToken token) =>
            Cancellable(c => session.Rename(from, kind, to, c), token);

        /// <summary>The permissions that files have, all in one.</summary>
        public static Task<ModeEdit> Modes(this Session session, RemotePath[] paths, CancellationToken token) =>
            Cancellable(c => session.Modes(paths, c), token);

        /// <summary>Goes on with the others if one of them cannot be changed.</summary>
        public static Task SetModes(
            this Session session, RemotePath[] paths, ModeEdit edit, CancellationToken token) =>
            Cancellable(c => session.SetModes(paths, edit, c), token);

        /// <summary>What the search has come up with once that is not the same as before.</summary>
        public static Task<SearchState> Changed(this Search search, ulong revision, CancellationToken token) =>
            Cancellable(c => search.Changed(revision, c), token);

        /// <summary>What was added up once that is not the same as before.</summary>
        public static Task<MeasuredTotals> Changed(this Measure measure, ulong revision, CancellationToken token) =>
            Cancellable(c => measure.Changed(revision, c), token);

        public static Task<Drive> StartDrive(
            this Session session, string start, string storage, IDriveObserver observer, CancellationToken token) =>
            Cancellable(c => session.StartDrive(start, storage, observer, c), token);

        public static Task<SyncPlan> Compare(this SyncPair pair, SyncOptions options, CancellationToken token) =>
            Cancellable(c => pair.Compare(options, c), token);

        public static Task<SyncReport> Apply(this SyncPlan plan, CancellationToken token) => Cancellable(plan.Apply, token);

        public static Task<Hashes> Calculate(this Hashing hashing, CancellationToken token) =>
            Cancellable(hashing.Calculate, token);

        public static Task<Outcome> Run(this Job job, CancellationToken token) => Cancellable(job.Run, token);
    }
}
