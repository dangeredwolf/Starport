import AppKit

let app = NSApplication.shared
let folder = URL.applicationSupportDirectory.appending(path: "AccessTest")
let upload = SandboxAccess.transfer(42, upload: true)

final class Delegate: NSObject, NSApplicationDelegate {
    func application(_ application: NSApplication, open urls: [URL]) {
        let access = SandboxAccess(folder: folder)
        if let url = urls.first, url.lastPathComponent == "ssh" {
            access.chooseSSHFolder(url)
        } else {
            access.remember(urls, for: urls.first?.lastPathComponent == "upload.txt" ? upload : SandboxAccess.downloads)
        }
        exit(0)
    }
}

if CommandLine.arguments.contains("--check") {
    let source = URL(filePath: CommandLine.arguments[2])
    let file = source.appending(path: "upload.txt")
    let target = source.appending(path: "download.txt")
    func read() -> String? { try? String(contentsOf: file, encoding: .utf8) }
    precondition(read() == nil)
    let access = SandboxAccess(folder: folder)
    if CommandLine.arguments[3] == "ssh" {
        precondition(access.sshDirectory?.path == source.path)
        let ssh = Process()
        ssh.executableURL = URL(filePath: "/usr/bin/ssh")
        ssh.arguments = ["-T", "-G", "-F", access.sshConfig!, "example"]
        let pipe = Pipe()
        ssh.standardOutput = pipe
        try ssh.run()
        let config = String(decoding: pipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        ssh.waitUntilExit()
        precondition(ssh.terminationStatus == 0 && config.contains("hostname example.invalid\n"))
        precondition(config.contains("userknownhostsfile " + NSHomeDirectory() + "/.ssh/known_hosts"))
        access.chooseSSHFolder(nil)
        precondition(!FileManager.default.isReadableFile(atPath: source.appending(path: "config").path))
        print("Passed SSH configuration")
        exit(0)
    }
    precondition(read() == "test\n")
    if CommandLine.arguments[3] == "upload" {
        precondition((try? FileHandle(forWritingTo: file)) == nil)
        access.retainTransfers([42])
        let (files, staging) = Staging.claimShared([file], from: [source])
        precondition(staging != nil && files[0] != file && read() != nil)
        staging?.remove()
    }
    let saved = (try? Data().write(to: target)) != nil
    precondition(saved == (CommandLine.arguments[3] == "download"))
    access.retainTransfers([])
    access.forget(SandboxAccess.downloads)
    precondition(read() == nil)
    print("Passed", CommandLine.arguments[3])
    exit(0)
}

let delegate = Delegate()
app.delegate = delegate
app.run()
