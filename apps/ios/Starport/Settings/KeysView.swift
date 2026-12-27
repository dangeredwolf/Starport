import StarportCore
import SwiftUI
import UniformTypeIdentifiers

struct KeysView: View {
    let store: KeyStore
    @State private var keys: [PrivateKey] = []
    @State private var isNaming = false
    @State private var isImporting = false
    @State private var opened: PrivateKey?
    @State private var problem: String?

    var body: some View {
        List {
            Section {
                ForEach(keys) { key in
                    // Not by value: whoever shows this list does not push it by value, and SwiftUI
                    // would then push the list again on top of the key.
                    NavigationLink {
                        KeyView(store: store, id: key.id)
                    } label: {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(key.name)
                            Text(KeyFacts(key).kind).font(.subheadline).foregroundStyle(.secondary)
                        }
                    }
                }
            } footer: {
                if !keys.isEmpty {
                    Text("Starport tries keys in order unless you select one for a server. Private keys stay on this device.")
                }
            }
        }
        .overlay {
            if keys.isEmpty {
                ContentUnavailableView {
                    Label("No SSH Keys", systemImage: "key")
                } description: {
                    Text("Tap + to import an existing key.")
                } actions: {
                    Button("Generate Key") { generate() }.buttonStyle(.borderedProminent)
                }
            }
        }
        .navigationTitle("SSH Keys")
        .navigationDestination(item: $opened) { KeyView(store: store, id: $0.id) }
        .toolbar {
            Menu("Add", systemImage: "plus") {
                Button("Generate Key…", systemImage: "wand.and.sparkles") { generate() }
                Button("Import from Files…", systemImage: "folder") { isImporting = true }
                Button("Paste Private Key", systemImage: "doc.on.clipboard") {
                    add(UIPasteboard.general.string ?? "", name: String(localized: "Pasted Key"))
                }
            }
        }
        .sheet(isPresented: $isNaming) {
            NewKeyView { name, kind in attempt { opened = try store.generate(name: name, kind: kind) } }
        }
        .alert("Couldn't add the key", isPresented: .constant(problem != nil), presenting: problem) { _ in
            Button("OK") { problem = nil }
        } message: {
            Text($0)
        }
        .fileImporter(isPresented: $isImporting, allowedContentTypes: [.data]) { result in
            attempt {
                let file = try result.get()
                let isOutside = file.startAccessingSecurityScopedResource()
                defer { if isOutside { file.stopAccessingSecurityScopedResource() } }
                // Nobody has a key that is this large, but large files are easily picked by accident.
                let size = try file.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
                guard size < 100_000 else { throw CocoaError(.fileReadCorruptFile) }
                add(try String(contentsOf: file, encoding: .utf8), name: file.lastPathComponent)
            }
        }
        .onAppear { keys = store.keys }
        .onReceive(NotificationCenter.default.publisher(for: KeyStore.didChange)) { _ in keys = store.keys }
    }

    private func generate() { isNaming = true }

    private func add(_ text: String, name: String) {
        attempt { opened = try store.add(text, name: name) }
    }

    private func attempt(_ work: () throws -> Void) {
        do { try work() } catch {
            if !error.isCancellation { problem = error.localizedDescription }
        }
    }
}

/// What to call a new key, and which kind it is to be.
private struct NewKeyView: View {
    let onDone: (String, SshKeyKind) -> Void
    @State private var name = String(localized: "Starport on \(UIDevice.current.localizedModel)")
    @State private var kind = SshKeyKind.ed25519
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("Name", text: $name)
                } footer: {
                    Text("The public key includes this name.")
                }
                Section {
                    Picker("Type", selection: $kind) {
                        Text(verbatim: "Ed25519").tag(SshKeyKind.ed25519)
                        Text(verbatim: "ML-DSA").tag(SshKeyKind.mlDsa)
                    }
                } footer: {
                    switch kind {
                    case .ed25519: Text("Ed25519 keys work with almost every server.")
                    case .mlDsa:
                        Text("ML-DSA keys also withstand quantum computers, but servers need OpenSSH 10.6 or later.")
                    }
                }
            }
            .navigationTitle("New SSH Key")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Generate") {
                        dismiss()
                        onDone(name, kind)
                    }
                }
            }
        }
        .presentationDetents([.medium, .large])
    }
}

/// What can be said about a key without unlocking it.
struct KeyFacts {
    let info: SshKeyInfo?

    init(_ key: PrivateKey) { info = try? describeSshKey(text: key.text) }

    var kind: String {
        [info?.public?.algorithm, info?.isLocked == true ? String(localized: "locked with a passphrase") : nil]
            .compactMap(\.self).joined(separator: ", ")
    }
}

/// One key, and what a server needs to know to accept it.
private struct KeyView: View {
    let store: KeyStore
    let id: UUID
    @State private var name = ""
    @State private var isDeleting = false
    @State private var isCopied = false
    @State private var problem: String?
    @Environment(\.dismiss) private var dismiss

    private var key: PrivateKey? { store.keys.first { $0.id == id } }

    var body: some View {
        Form {
            if let key {
                let facts = KeyFacts(key)
                Section {
                    LabeledContent("Name") {
                        TextField("Name", text: $name).multilineTextAlignment(.trailing).onSubmit(rename)
                    }
                    if !facts.kind.isEmpty { LabeledContent("Type", value: facts.kind) }
                    LabeledContent("Added", value: key.created.formatted(date: .abbreviated, time: .omitted))
                }
                if let half = facts.info?.public {
                    Section {
                        Text(half.line).font(.footnote.monospaced()).textSelection(.enabled)
                        Button(isCopied ? "Copied" : "Copy Public Key", systemImage: isCopied ? "checkmark" : "doc.on.doc") {
                            UIPasteboard.general.string = half.line
                            isCopied = true
                        }
                        ShareLink("Share Public Key…", item: half.line)
                    } header: {
                        Text("Public Key")
                    } footer: {
                        Text("Add this key to ~/.ssh/authorized_keys on the server or to your provider’s SSH settings.")
                    }
                    Section("Fingerprint") {
                        Text(half.fingerprint).font(.footnote.monospaced()).textSelection(.enabled)
                    }
                } else {
                    Section {
                        Text("Unlock this key to view its public key.")
                            .foregroundStyle(.secondary)
                    }
                }
                Section {
                    Button("Delete Key…", role: .destructive) { isDeleting = true }
                        .confirmationDialog(
                            "Delete “\(key.name)”?", isPresented: $isDeleting, titleVisibility: .visible
                        ) {
                            Button("Delete Key", role: .destructive, action: delete)
                        } message: {
                            Text("Deleting this key may lock you out of servers that require it. This cannot be undone.")
                        }
                }
            }
        }
        .navigationTitle(key?.name ?? "")
        .navigationBarTitleDisplayMode(.inline)
        .alert("Couldn't change the key", isPresented: .constant(problem != nil), presenting: problem) { _ in
            Button("OK") { problem = nil }
        } message: {
            Text($0)
        }
        .onAppear { name = key?.name ?? "" }
        .onDisappear(perform: rename)
    }

    private func rename() {
        guard let key else { return }
        do {
            try store.rename(key, to: name)
            name = self.key?.name ?? name
        } catch { problem = error.localizedDescription }
    }

    private func delete() {
        guard let key else { return }
        do {
            try store.remove(key)
            dismiss()
        } catch { problem = error.localizedDescription }
    }
}
