import Darwin
import Foundation
import StarportCore

@testable import Starport

// What the tests of both apps need. Each has a `TestServer` and a `TestApp` of its own, see its Support.swift.

/// Instead of the Keychain.
actor MemorySecrets: SecretStore {
    private(set) var secrets: [SecretPurpose: String] = [:]

    func secret(for purpose: SecretPurpose) -> String? { secrets[purpose] }
    func store(_ secret: String, for purpose: SecretPurpose) { secrets[purpose] = secret }
}

struct Timeout: Error, CustomStringConvertible {
    let description: String
}

/// Waits until `condition` holds, while the app keeps running.
func eventually(
    _ what: String, within limit: Duration = .seconds(10), _ condition: () async throws -> Bool
) async throws {
    let deadline = ContinuousClock.now + limit
    while try await !condition() {
        guard .now < deadline else { throw Timeout(description: "Waited in vain until \(what)") }
        try await Task.sleep(for: .milliseconds(20))
    }
}

/// What is in the folder `files`.
extension TestServer {
    func add(_ name: String, _ contents: String = "") throws {
        let file = files.appending(path: name)
        try FileManager.default.createDirectory(
            at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
        try contents.write(to: file, atomically: true, encoding: .utf8)
    }

    func read(_ name: String) throws -> String {
        try String(contentsOf: files.appending(path: name), encoding: .utf8)
    }

    func mode(_ name: String) throws -> Int? {
        let attributes = try FileManager.default.attributesOfItem(atPath: files.appending(path: name).path)
        return attributes[.posixPermissions] as? Int
    }

    func allow(_ mode: Int, _ name: String) throws {
        try FileManager.default.setAttributes(
            [.posixPermissions: mode], ofItemAtPath: files.appending(path: name).path)
    }

    func exists(_ name: String) -> Bool {
        FileManager.default.fileExists(atPath: files.appending(path: name).path)
    }

    /// Whether something on this computer listens there.
    nonisolated static func accepts(_ port: UInt16) -> Bool {
        let descriptor = socket(AF_INET, SOCK_STREAM, 0)
        defer { close(descriptor) }
        var address = sockaddr_in()
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = port.bigEndian
        address.sin_addr.s_addr = inet_addr("127.0.0.1")
        return withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                connect(descriptor, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) == 0
            }
        }
    }
}

extension TestApp {
    func transfersEnd() async throws {
        try await eventually("the transfers end", within: .seconds(30)) {
            !context.transfers.transfers.isEmpty && context.transfers.active.isEmpty
        }
    }
}
