using System.Diagnostics;
using System.Runtime.InteropServices;
using StarportCore;

namespace Starport;

public static class SecretPurposes
{
    /// <summary>
    /// What Windows lists it as. Includes how a password travels, so that encrypted and unencrypted
    /// connections do not share any.
    /// </summary>
    public static string Target(this SecretPurpose purpose) => purpose switch
    {
        SecretPurpose.Password it => $"Starport:{Name(it.Scheme)}://{it.User}@{it.Host}:{it.Port}",
        SecretPurpose.Sudo it => $"Starport:sudo://{it.User}@{it.Host}:{it.Port}",
        SecretPurpose.KeyFile it => $"Starport:key:{it.Path}",
        SecretPurpose.HeldKey it => $"Starport:held-key:{it.Id}",
        SecretPurpose.Vault it => $"Starport:vault:{it.Id}",
        _ => throw new CoreFailure("There is an unknown kind of secret."),
    };

    internal static string User(this SecretPurpose purpose) => purpose switch
    {
        SecretPurpose.Password it => it.User,
        SecretPurpose.Sudo it => it.User,
        SecretPurpose.KeyFile it => Path.GetFileName(it.Path),
        SecretPurpose.Vault => "Cryptomator",
        _ => "",
    };

    private static string Name(Scheme scheme) => scheme switch
    {
        Scheme.Sftp => "sftp",
        Scheme.FtpTls => "ftp-tls",
        Scheme.FtpImplicitTls => "ftp-implicit-tls",
        Scheme.FtpUnencrypted => "ftp-unencrypted",
        Scheme.S3 => "s3",
        Scheme.S3Unencrypted => "s3-unencrypted",
        // Older entries could be for either, and are safe to use with encryption.
        Scheme.Smb => "smb",
        // The password does not travel, but whoever records the login can try to guess it.
        Scheme.SmbUnencrypted => "smb-unencrypted",
        Scheme.Nfs => "nfs",
        Scheme.Webdav => "webdav",
        Scheme.WebdavUnencrypted => "webdav-unencrypted",
        _ => throw new CoreFailure("There is an unknown kind of connection."),
    };
}

public interface ISecretStore
{
    Task<string?> Find(SecretPurpose purpose);
    Task Store(string secret, SecretPurpose purpose);
}

/// <summary>Windows' own Credential Manager, where the user can look at them and delete them.</summary>
public sealed unsafe class CredentialManager : ISecretStore
{
    public Task<string?> Find(SecretPurpose purpose) => Task.Run(() =>
    {
        if (!NativeMethods.CredReadW(purpose.Target(), NativeMethods.CredentialGeneric, 0, out var credential))
        {
            var error = Marshal.GetLastPInvokeError();
            if (error != NativeMethods.NotFound)
                Trace.TraceError($"Cannot read from the Credential Manager: {error}");
            return null;
        }
        try
        {
            return new string((char*)credential->Blob, 0, (int)credential->BlobSize / sizeof(char));
        }
        finally { NativeMethods.CredFree(credential); }
    });

    public Task Store(string secret, SecretPurpose purpose) => Task.Run(() =>
    {
        fixed (char* target = purpose.Target(), user = purpose.User(), blob = secret)
        {
            var credential = new NativeMethods.Credential
            {
                Type = NativeMethods.CredentialGeneric,
                TargetName = target,
                UserName = user,
                Blob = (byte*)blob,
                BlobSize = (uint)(secret.Length * sizeof(char)),
                Persist = NativeMethods.PersistLocalMachine,
            };
            if (!NativeMethods.CredWriteW(&credential, 0))
                Trace.TraceError($"Cannot save to the Credential Manager: {Marshal.GetLastPInvokeError()}");
        }
    });
}

/// <summary>Certificates the user chose to trust although Windows does not.</summary>
public sealed class TrustedCertificates(string folder)
{
    private readonly string file = Path.Combine(folder, "Certificates.json");
    private readonly Dictionary<string, HashSet<string>> fingerprints =
        Storage.LoadIfPossible(
            Path.Combine(folder, "Certificates.json"), Json.Default.DictionaryStringHashSetString) ?? [];

    public bool Contains(string fingerprint, string host) =>
        fingerprints.TryGetValue(host, out var known) && known.Contains(fingerprint);

    public void Trust(string fingerprint, string host)
    {
        if (!fingerprints.TryGetValue(host, out var known)) fingerprints[host] = known = [];
        known.Add(fingerprint);
        try
        {
            Storage.Save(file, fingerprints, Json.Default.DictionaryStringHashSetString);
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            Trace.TraceError($"Cannot save {file}: {error}");
        }
    }
}
