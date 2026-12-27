import Testing

@testable import Starport

struct ServerDraftTests {
    @Test func pastedAddressesFillInEverything() {
        var draft = ServerDraft()
        draft.name = "Web"
        draft.host = "sftp://ann@example.com:2222/var/www"
        #expect(draft.host == "example.com")
        #expect(draft.user == "ann")
        #expect(draft.port == "2222")
        #expect(draft.folder == "/var/www")
        #expect(draft.name == "Web")
    }

    @Test func endpointsMayBeWebAddresses() {
        var draft = ServerDraft()
        draft.family = .s3
        draft.user = "KEY"
        draft.host = "https://minio.example.com:9000"
        #expect(draft.host == "minio.example.com")
        #expect(draft.user == "KEY")
        #expect(draft.kind == .s3)
        draft.family = .webDAV
        draft.host = "http://nas:5005/files"
        #expect(draft.kind == .webDAVUnencrypted && draft.kind.isRisky)
        #expect(draft.host == "nas" && draft.port == "5005" && draft.folder == "/files")
        draft.family = .sftp
        draft.host = "https://example.com"
        #expect(draft.host == "https://example.com")
        #expect(!draft.isComplete)
    }

    @Test func aKeyCanBeChosen() {
        var draft = ServerDraft(SavedServer(host: "example.com", user: "ann"))
        #expect(draft.server.sshKey == nil)
        draft.sshKey = "KEY-1"
        draft.host = "sftp://ann@example.org"
        #expect(draft.host == "example.org" && draft.server.sshKey == "KEY-1")
        #expect(draft.note.contains("will use this SSH key"))
        draft.family = .ftp
        #expect(draft.server.sshKey == nil)
    }

    @Test func someThingsHaveToBeKnown() {
        var draft = ServerDraft()
        draft.host = "example.com"
        #if os(iOS)
        // There is no user name to fall back on here.
        #expect(!draft.isComplete)
        #else
        #expect(draft.isComplete)
        #endif
        draft.user = "ann"
        #expect(draft.isComplete)
        for port in ["0", "x", "70000"] {
            draft.port = port
            #expect(!draft.isComplete)
        }
        draft.port = ""
        draft.family = .ftp
        draft.user = ""
        #expect(draft.isComplete)
        #expect(draft.kind == .ftpTLS)
        draft.family = .s3
        draft.host = ""
        #expect(draft.isComplete)
        #expect(draft.server.host == "s3.amazonaws.com")
        draft.family = .smb
        draft.host = #"\\nas\files\photos"#
        #expect(draft.host == "nas" && draft.folder == "files/photos")
        // Guests cannot use encryption.
        #expect(draft.kind == .smb && !draft.isComplete)
        draft.kind = .smbUnencrypted
        #expect(draft.isComplete)
        draft.family = .nfs
        draft.host = "nas"
        #expect(draft.isComplete, "everybody else is nobody")
        #expect(draft.kind.isRisky)
        draft.host = "nfs://1000:100@nas/volume1/photo"
        #expect(draft.user == "1000:100")
        #expect(draft.folder == "/volume1/photo")
    }
}
