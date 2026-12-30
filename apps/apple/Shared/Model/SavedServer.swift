import Foundation
import StarportCore

/// An SSH server on the way to another: one of those that are saved, or how to reach it.
nonisolated struct SavedJump: Codable, Hashable, Sendable {
    var server: UUID?
    var host: String?
    var port: UInt16?
    var user: String?
    var sshKey: String?

    init(_ jump: Jump) {
        server = jump.server.flatMap(UUID.init)
        host = jump.host.isEmpty ? nil : jump.host
        port = jump.port
        user = jump.user.isEmpty ? nil : jump.user
        sshKey = jump.sshKey
    }

    var jump: Jump {
        Jump(server: server?.uuidString, host: host ?? "", port: port, user: user ?? "", sshKey: sshKey)
    }
}

/// How to reach a server, as entered by the user. Never contains secrets.
nonisolated struct SavedServer: Codable, Hashable, Identifiable, Sendable {
    enum Kind: String, Codable, Sendable {
        case sftp
        case ftpTLS = "ftp-tls"
        case ftpImplicitTLS = "ftp-implicit-tls"
        case ftpUnencrypted = "ftp-unencrypted"
        /// Amazon S3 and everything that works like it.
        case s3
        case s3Unencrypted = "s3-unencrypted"
        /// Windows file sharing.
        case smb
        case smbUnencrypted = "smb-unencrypted"
        case nfs
        case webDAV = "webdav"
        case webDAVUnencrypted = "webdav-unencrypted"

        init(_ scheme: Scheme) {
            self = switch scheme {
            case .sftp: .sftp
            case .ftpTls: .ftpTLS
            case .ftpImplicitTls: .ftpImplicitTLS
            case .ftpUnencrypted: .ftpUnencrypted
            case .s3: .s3
            case .s3Unencrypted: .s3Unencrypted
            case .smb: .smb
            case .smbUnencrypted: .smbUnencrypted
            case .nfs: .nfs
            case .webdav: .webDAV
            case .webdavUnencrypted: .webDAVUnencrypted
            }
        }

        var scheme: Scheme {
            switch self {
            case .sftp: .sftp
            case .ftpTLS: .ftpTls
            case .ftpImplicitTLS: .ftpImplicitTls
            case .ftpUnencrypted: .ftpUnencrypted
            case .s3: .s3
            case .s3Unencrypted: .s3Unencrypted
            case .smb: .smb
            case .smbUnencrypted: .smbUnencrypted
            case .nfs: .nfs
            case .webDAV: .webdav
            case .webDAVUnencrypted: .webdavUnencrypted
            }
        }

        var defaultPort: UInt16 { StarportCore.defaultPort(scheme: scheme) }

        var isS3: Bool { self == .s3 || self == .s3Unencrypted }

        var isSMB: Bool { self == .smb || self == .smbUnencrypted }

        var isWebDAV: Bool { self == .webDAV || self == .webDAVUnencrypted }

        /// Whether it can be reached through SSH servers.
        var canJump: Bool { StarportCore.canJump(scheme: scheme) }

        /// The folders at the top are buckets or shares, and that is where everything starts.
        var hasTopList: Bool { isS3 || isSMB }

        /// Files have the permissions of Unix there, and those can be changed.
        var hasPermissions: Bool { !isS3 && !isSMB && !isWebDAV }

        /// Others on the network can read along.
        var isRisky: Bool {
            self == .ftpUnencrypted || self == .s3Unencrypted || self == .smbUnencrypted || self == .nfs
                || self == .webDAVUnencrypted
        }

        /// Others on the network may even learn the password.
        var revealsPassword: Bool { isRisky && !isS3 }

        var symbol: String { isS3 ? "tray.full" : "server.rack" }
    }

    var id = UUID()
    /// Shown instead of the host.
    var name = ""
    var kind = Kind.sftp
    var host = ""
    var port: UInt16?
    /// For S3, the access key. For NFS, the number of a user.
    var user = ""
    /// Where to start. Empty for the home folder, which for S3 is the list of buckets, and for SMB that of
    /// shares. For NFS where the shares are. For WebDAV, the path in the address of the server.
    var folder = ""
    /// Only for S3, and rarely needed there.
    var region: String?
    /// Only for SFTP: the one key to log in with, instead of whatever would be tried otherwise. A file on
    /// the Mac, and the identity of a `PrivateKey` on iOS.
    var sshKey: String?
    /// The SSH servers to go through. Without any, that is up to the SSH configuration.
    var through: [SavedJump]?
    /// The `ServerIcon` that the user has chosen. Just its name, as a newer version may know others, which
    /// must not keep this one from reading the list.
    var icon: String?
    /// The `ServerColor` of the icon, in the same way.
    var iconColor: String?
    /// The user has to confirm that it is them before anything connects to it. Never `false`, but absent, as it
    /// is for servers that were saved before there was such a thing.
    private(set) var requiresPresence: Bool?

    var isGuarded: Bool {
        get { requiresPresence ?? false }
        set { requiresPresence = newValue ? true : nil }
    }

    /// Nothing for the usual one.
    var chosenIcon: ServerIcon? {
        get { icon.flatMap(ServerIcon.init) }
        set { icon = newValue?.rawValue }
    }

    /// Nothing for the usual one.
    var chosenColor: ServerColor? {
        get { iconColor.flatMap(ServerColor.init) }
        set { iconColor = newValue?.rawValue }
    }

    var symbol: String { chosenIcon?.symbol ?? kind.symbol }

    var title: String { name.isEmpty ? host : name }

    var subtitle: String {
        let address = user.isEmpty ? host : "\(user)@\(host)"
        return port.map { "\(address):\($0)" } ?? address
    }

    /// What the core needs to know. It also has the rules for all of this.
    var serverAddress: ServerAddress {
        ServerAddress(
            scheme: kind.scheme, host: host, port: port, user: user, region: region, folder: folder, sshKey: sshKey,
            // It may have been another kind of server before.
            jumps: kind.canJump ? through?.map(\.jump) ?? [] : [])
    }

    /// Whether both lead to the same place, whatever they are called and wherever they start.
    func isSameConnection(as other: SavedServer) -> Bool {
        serverAddress.isSameConnection(other: other.serverAddress)
    }

    /// Whether anybody could connect without confirming that it is them if this was replaced, or removed if there
    /// is nothing to replace it with.
    func losesGuard(to replacement: SavedServer?) -> Bool {
        guard isGuarded else { return false }
        guard let replacement else { return true }
        return !replacement.isGuarded || !replacement.isSameConnection(as: self)
    }

    static let amazon = "s3.amazonaws.com"
}

nonisolated extension SavedServer {
    /// From an address like `sftp://user@example.com:2222/var/www`, see `parseAddress`.
    init?(url: URL) {
        guard let address = parseAddress(text: url.absoluteString) else { return nil }
        self = SavedServer().at(address)
    }

    /// One that was never saved, as a transfer remembers it.
    init(_ server: TransferServer) {
        self = SavedServer(name: server.name).at(server.address)
    }

    /// The same, but somewhere else.
    func at(_ address: ServerAddress) -> SavedServer {
        SavedServer(
            id: id, name: name, kind: Kind(address.scheme), host: address.host, port: address.port,
            user: address.user, folder: address.folder, region: address.region, sshKey: address.sshKey,
            through: address.jumps.isEmpty ? nil : address.jumps.map(SavedJump.init), icon: icon,
            iconColor: iconColor, requiresPresence: requiresPresence)
    }

    /// What a form that says this should say after somebody has put `text` where the host goes, if that
    /// is a whole address.
    func pasted(_ text: String) -> SavedServer? {
        serverAddress.pasted(text: text).map(at)
    }

    /// To be used in other apps, or given to somebody.
    func address(of path: RemotePath? = nil) -> String {
        path.map { serverAddress.textFor(path: $0) } ?? serverAddress.text()
    }
}
