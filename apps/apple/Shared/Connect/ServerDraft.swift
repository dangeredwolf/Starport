import Foundation
import StarportCore

/// What a form about a server says, which may not be complete yet.
struct ServerDraft: Equatable {
    enum Family: CaseIterable {
        case sftp, ftp, s3, smb, webDAV, nfs

        var title: String {
            switch self {
            case .sftp: "SFTP (SSH)"
            case .ftp: "FTP"
            case .s3: String(localized: "S3/compatible")
            case .smb: "SMB (Windows)"
            case .webDAV: "WebDAV"
            case .nfs: "NFS"
            }
        }

        /// The first is the safest.
        var kinds: [SavedServer.Kind] {
            switch self {
            case .sftp: [.sftp]
            case .ftp: [.ftpTLS, .ftpImplicitTLS, .ftpUnencrypted]
            case .s3: [.s3, .s3Unencrypted]
            case .smb: [.smb, .smbUnencrypted]
            case .webDAV: [.webDAV, .webDAVUnencrypted]
            case .nfs: [.nfs]
            }
        }
    }

    private var original: SavedServer
    var kind: SavedServer.Kind
    var host: String { didSet { if host != oldValue { hostChanged() } } }
    var port: String
    var user: String
    var folder: String
    var region: String
    /// `nil` for all of them.
    var sshKey: String?
    var name: String
    /// `nil` for the usual one.
    var icon: ServerIcon? {
        get { original.chosenIcon }
        set { original.chosenIcon = newValue }
    }
    /// `nil` for the usual one.
    var iconColor: ServerColor? {
        get { original.chosenColor }
        set { original.chosenColor = newValue }
    }
    var isGuarded: Bool {
        get { original.isGuarded }
        set { original.isGuarded = newValue }
    }
    /// The way there.
    var jumps: JumpDraft

    /// Those in `list` can be chosen for the way there.
    init(_ server: SavedServer = SavedServer(), in list: ServerList? = nil) {
        self.init(
            server,
            jumps: JumpDraft(
                list?.jumpChoices(for: server)
                    ?? JumpChoices(id: nil, through: server.serverAddress.jumps, known: [], isOptional: true)))
    }

    private init(_ server: SavedServer, jumps: JumpDraft) {
        original = server
        kind = server.kind
        host = server.host
        port = server.port.map(String.init) ?? ""
        user = server.user
        folder = server.folder
        region = server.region ?? ""
        sshKey = server.sshKey
        name = server.name
        self.jumps = jumps
    }

    var family: Family {
        get { Family.allCases.first { $0.kinds.contains(kind) } ?? .sftp }
        set { if newValue != family { kind = newValue.kinds[0] } }
    }

    /// Someone may have pasted a whole address.
    private mutating func hostChanged() {
        guard let pasted = server.pasted(host) else { return }
        self = ServerDraft(pasted, jumps: jumps)
    }

    private static func trim(_ text: String) -> String { text.trimmingCharacters(in: .whitespaces) }

    var isComplete: Bool {
        let port = Self.trim(port)
        guard server.serverAddress.isComplete(), port.isEmpty || UInt16(port) != nil else { return false }
        // It must not look like a direct connection as long as it is not clear how to get there.
        if kind.canJump, (try? jumps.read()) == nil { return false }
        return !needsUser || !Self.trim(user).isEmpty
    }

    /// Without one, servers for SMB take us for a guest, and those cannot use encryption.
    var needsUser: Bool {
        #if os(iOS)
        // Nobody is logged in to a phone, so there is no name to fall back on.
        if kind == .sftp { return true }
        #endif
        return kind == .smb
    }

    var server: SavedServer {
        var server = original
        server.kind = kind
        server.host = Self.trim(host)
        if kind.isS3, server.host.isEmpty { server.host = SavedServer.amazon }
        server.port = UInt16(Self.trim(port))
        server.user = Self.trim(user)
        server.folder = Self.trim(folder)
        server.region = kind.isS3 && !Self.trim(region).isEmpty ? Self.trim(region) : nil
        server.sshKey = kind == .sftp ? sshKey : nil
        server.name = Self.trim(name)
        let through = kind.canJump ? (try? jumps.read()) ?? [] : []
        server.through = through.isEmpty ? nil : through.map(SavedJump.init)
        return server
    }

    var folderHint: String {
        if kind.isS3 { return String(localized: "All buckets") }
        if kind.isSMB { return String(localized: "All shares") }
        if kind == .nfs { return String(localized: "All shared folders") }
        return kind.isWebDAV ? String(localized: "From URL") : String(localized: "Home folder")
    }

    private var keysNote: String {
        String(localized: "Starport will use your default SSH key when connecting")
    }

    var note: String {
        switch kind {
        case .sftp where sshKey != nil:
            String(localized: "Starport will use this SSH key when connecting")
        case .sftp: keysNote
        case .ftpTLS:
            String(localized: "Recommended for most FTP servers. The server must support TLS.")
        case .ftpImplicitTLS:
            String(localized: "Only for older servers that require it, usually on port 990.")
        case .ftpUnencrypted, .webDAVUnencrypted:
            String(localized: "Others on this network can read your password and files.")
        case .s3:
            String(localized: "Leave the endpoint blank for Amazon S3. Starport will ask for the secret key when you connect.")
        case .webDAV:
            String(localized: "Paste a WebDAV URL or enter a Nextcloud or ownCloud hostname.")
        case .s3Unencrypted:
            String(localized: "Others on this network can read your files. Your secret key stays private.")
        case .smb:
            String(localized: "The server must support SMB 3 encryption.")
        case .smbUnencrypted:
            String(localized: "Others on this network can read your files. Guest access requires this option.")
        case .nfs:
            String(localized: "NFS does not support encryption in Starport. It should be used on trusted local networks or remote ones through a VPN.")
        }
    }
}

extension SavedServer.Kind {
    /// How connections are encrypted, in a few words.
    var encryption: String {
        switch self {
        case .sftp: "SSH"
        case .ftpTLS: String(localized: "Explicit TLS")
        case .ftpImplicitTLS: String(localized: "Implicit TLS (legacy)")
        case .s3, .webDAV: "HTTPS"
        case .smb: "SMB 3"
        case .ftpUnencrypted, .s3Unencrypted, .smbUnencrypted, .webDAVUnencrypted, .nfs:
            String(localized: "None (insecure)")
        }
    }
}
