import FileProvider
import StarportCore
import UniformTypeIdentifiers

/// Lets the Files app, and through it every other app, open files on a server and save them there.
///
/// The system keeps its own copies. It asks for files when somebody opens them, and hands them over
/// when somebody has changed them, also much later if there is no network. What was changed on the server
/// in the meantime is never overwritten; the core then keeps both.
nonisolated final class FileProvider: NSObject, NSFileProviderReplicatedExtension {
    private let server: Result<ProvidedServer, any Error>

    required init(domain: NSFileProviderDomain) {
        chooseLanguage()
        // Not said to be the main thread, but this takes no time, and everything else has to wait for it.
        nonisolated(unsafe) let domain = domain
        let make = { @MainActor @Sendable in Result { try ProvidedServer(domain) } }
        server = Thread.isMainThread ? MainActor.assumeIsolated(make) : DispatchQueue.main.sync(execute: make)
        super.init()
    }

    func invalidate() {
        let server = server
        Task { @MainActor in try? server.get().close() }
    }

    /// Does the work on the main thread, where most of it is waiting for the core, and reports back.
    private func perform(
        _ work: @escaping @MainActor (ProvidedServer, Progress) async throws -> Void,
        onError: @escaping @Sendable (any Error) -> Void
    ) -> Progress {
        let progress = Progress(totalUnitCount: 1000)
        let server = server
        let task = Task { @MainActor in
            let provided: ProvidedServer
            do { provided = try server.get() } catch { return onError(NSFileProviderError(.notAuthenticated)) }
            do {
                try await work(provided, progress)
                progress.completedUnitCount = progress.totalUnitCount
            } catch {
                onError(provided.explain(error))
            }
        }
        progress.cancellationHandler = { task.cancel() }
        return progress
    }

    /// Runs a job of the core, and tells the system how far along it is.
    @MainActor
    private static func run(_ job: Job, _ progress: Progress) async throws -> Outcome {
        let report = Task {
            while !Task.isCancelled {
                if let fraction = job.totals().progress.fraction {
                    progress.completedUnitCount = Int64(Double(progress.totalUnitCount - 1) * min(fraction, 1))
                }
                try? await Task.sleep(for: .milliseconds(250))
            }
        }
        defer { report.cancel() }
        return try await job.run()
    }

    // MARK: Looking

    func item(
        for identifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest,
        completionHandler: @escaping ((any NSFileProviderItem)?, (any Error)?) -> Void
    ) -> Progress {
        nonisolated(unsafe) let done = completionHandler
        return perform { server, _ in
            guard let id = ProvidedItem.id(identifier) else { throw NSFileProviderError(.noSuchItem) }
            done(server.provide(try server.mirror.item(id: id)), nil)
        } onError: {
            done(nil, $0)
        }
    }

    func fetchContents(
        for identifier: NSFileProviderItemIdentifier, version: NSFileProviderItemVersion?,
        request: NSFileProviderRequest, completionHandler: @escaping (URL?, (any NSFileProviderItem)?, (any Error)?) -> Void
    ) -> Progress {
        nonisolated(unsafe) let done = completionHandler
        return perform { server, progress in
            guard let id = ProvidedItem.id(identifier) else { throw NSFileProviderError(.noSuchItem) }
            let file = try server.temporaryFile()
            do {
                let job = server.mirror.fetch(session: try server.session(), id: id, local: file.path)
                let outcome = try await Self.run(job, progress)
                done(file, outcome.item.map(server.provide), nil)
            } catch {
                try? FileManager.default.removeItem(at: file)
                throw error
            }
        } onError: {
            done(nil, nil, $0)
        }
    }

    func enumerator(
        for identifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest
    ) throws -> any NSFileProviderEnumerator {
        guard identifier != .trashContainer else { throw CocoaError(.featureUnsupported) }
        guard case .success(let server) = server else { throw NSFileProviderError(.notAuthenticated) }
        if identifier == .workingSet { return Enumerator(of: .everything, on: server) }
        guard let id = ProvidedItem.id(identifier) else { throw NSFileProviderError(.noSuchItem) }
        return Enumerator(of: .item(id), on: server)
    }

    // MARK: Changing

    /// Names that Apple's systems use for themselves, and what servers have no use for.
    private static func isExcluded(_ item: any NSFileProviderItem) -> Bool {
        let name = item.filename
        return name == ".DS_Store" || name.hasPrefix("._") || name == ".Trash"
            || item.contentType?.conforms(to: .symbolicLink) == true
    }

    func createItem(
        basedOn template: any NSFileProviderItem, fields: NSFileProviderItemFields, contents: URL?,
        options: NSFileProviderCreateItemOptions, request: NSFileProviderRequest,
        completionHandler: @escaping ((any NSFileProviderItem)?, NSFileProviderItemFields, Bool, (any Error)?) -> Void
    ) -> Progress {
        nonisolated(unsafe) let done = completionHandler
        let name = template.filename
        let isFolder = template.contentType?.conforms(to: .directory) == true
        let isExcluded = Self.isExcluded(template)
        let folder = ProvidedItem.id(template.parentItemIdentifier)
        return perform { server, progress in
            guard !isExcluded else { throw NSFileProviderError(.excludedFromSync) }
            guard let folder else { throw NSFileProviderError(.noSuchItem) }
            let raw = Data(name.precomposedStringWithCanonicalMapping.utf8)
            let mayExist = options.contains(.mayAlreadyExist)
            do {
                if isFolder {
                    let session = try server.session()
                    let made = try await cancellable {
                        try await server.mirror.makeFolder(session: session, folder: folder, name: raw, cancellation: $0)
                    }
                    return done(server.provide(made), [], false, nil)
                }
                // Known to the system, but it does not have what is in it. If the server does not have the
                // file either, there is nothing to keep, and saying neither item nor error removes it.
                if contents == nil, mayExist {
                    let known = try await server.child(of: folder, named: name)
                    return done(known.map(server.provide), [], false, nil)
                }
                let file = try contents ?? {
                    let empty = try server.temporaryFile()
                    try Data().write(to: empty)
                    return empty
                }()
                defer { if contents == nil { try? FileManager.default.removeItem(at: file) } }
                let job = server.mirror.create(session: try server.session(), folder: folder, name: raw, local: file.path)
                let outcome = try await Self.run(job, progress)
                done(outcome.item.map(server.provide), [], false, nil)
            } catch let error as StarportError where error.kind == .alreadyExists {
                guard let known = try await server.child(of: folder, named: name, isFolder: isFolder) else { throw error }
                if isFolder, known.isFolder, mayExist { return done(server.provide(known), [], false, nil) }
                // The system then finds another name.
                throw NSError.fileProviderErrorForCollision(with: server.provide(known))
            }
        } onError: {
            done(nil, [], false, $0)
        }
    }

    func modifyItem(
        _ item: any NSFileProviderItem, baseVersion: NSFileProviderItemVersion,
        changedFields: NSFileProviderItemFields, contents: URL?, options: NSFileProviderModifyItemOptions,
        request: NSFileProviderRequest,
        completionHandler: @escaping ((any NSFileProviderItem)?, NSFileProviderItemFields, Bool, (any Error)?) -> Void
    ) -> Progress {
        nonisolated(unsafe) let done = completionHandler
        let name = item.filename
        let folder = ProvidedItem.id(item.parentItemIdentifier)
        let id = ProvidedItem.id(item.itemIdentifier)
        let base = baseVersion.base
        return perform { server, progress in
            guard let id else { throw NSFileProviderError(.noSuchItem) }
            var current = try server.mirror.item(id: id)
            let isMove = !changedFields.isDisjoint(with: [.filename, .parentItemIdentifier])
            let moveTarget: (folder: Int64, name: Data)?
            if isMove {
                guard let folder else { throw CocoaError(.featureUnsupported) }
                // A parent-only move must preserve even names that cannot be displayed as UTF-8.
                let bytes = changedFields.contains(.filename)
                    ? Data(name.precomposedStringWithCanonicalMapping.utf8) : current.name
                moveTarget = (folder, bytes)
            } else {
                moveTarget = nil
            }
            var isTheirs = false
            var isStored = false
            if changedFields.contains(.contents), let contents {
                let job = server.mirror.update(
                    session: try server.session(), id: id, local: contents.path, base: base,
                    copyFolder: moveTarget?.folder, copyName: moveTarget?.name)
                let outcome = try await Self.run(job, progress)
                if let updated = outcome.item { current = updated }
                isStored = true
                if outcome.keptAs != nil {
                    // The server had something else. That stays intact where it was, and the user's
                    // copy was stored at the requested destination (or next to it if taken).
                    isTheirs = true
                    server.announce()
                }
            }
            if let moveTarget, !isTheirs {
                do {
                    let session = try server.session()
                    current = try await cancellable {
                        try await server.mirror.rename(
                            session: session, id: id, folder: moveTarget.folder, name: moveTarget.name,
                            cancellation: $0)
                    }
                } catch where isStored {
                    // The system has to hear of the new version, or it would take the user's own upload for
                    // somebody else's when the file is saved again. It then asks for the move alone, and
                    // hears what is wrong with that if it still is.
                    NSLog("Stored a file, but cannot move it yet: %@", "\(error)")
                    let pending = changedFields.intersection([.filename, .parentItemIdentifier])
                    return done(server.provide(current), pending, false, nil)
                } catch let error as StarportError where error.kind == .alreadyExists {
                    guard let known = try await server.child(of: moveTarget.folder, named: name) else { throw error }
                    throw NSError.fileProviderErrorForCollision(with: server.provide(known))
                }
            }
            done(server.provide(current), [], isTheirs, nil)
        } onError: {
            done(nil, [], false, $0)
        }
    }

    func deleteItem(
        identifier: NSFileProviderItemIdentifier, baseVersion: NSFileProviderItemVersion,
        options: NSFileProviderDeleteItemOptions, request: NSFileProviderRequest,
        completionHandler: @escaping ((any Error)?) -> Void
    ) -> Progress {
        nonisolated(unsafe) let done = completionHandler
        let base = baseVersion.base
        return perform { server, progress in
            guard let id = ProvidedItem.id(identifier) else { return done(nil) }
            let isRecursive = options.contains(.recursive)
            do {
                let item = try server.mirror.item(id: id)
                let job = server.mirror.remove(
                    session: try server.session(), id: id, base: item.isFolder ? nil : base, recursive: isRecursive)
                _ = try await Self.run(job, progress)
                done(nil)
            } catch let error as StarportError where error.kind == .remoteChanged {
                // Somebody else has worked on it, and would like to keep that.
                server.announce()
                throw NSFileProviderError(.deletionRejected)
            } catch let error as StarportError where error.kind == .notEmpty {
                server.announce()
                throw NSFileProviderError(.directoryNotEmpty)
            } catch let error as StarportError where error.kind == .notFound {
                done(nil)
            }
        } onError: {
            done($0)
        }
    }
}
