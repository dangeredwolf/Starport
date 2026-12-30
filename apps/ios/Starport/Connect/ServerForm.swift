import SwiftUI

/// Asks how to reach a server, to connect to a new one or change a saved one.
struct ServerForm: View {
    private enum Field { case host, port, user, folder, region, jumpHost, name }
    /// Looked up once, as it takes asking the system.
    private static let presenceMethod = PresenceCheck.method
    private enum KeyChoice: Hashable { case automatic, key(String), add }

    private let isNew: Bool
    private let isSaved: Bool
    private let store: KeyStore
    private let servers: ServerList
    /// The server, and whether to keep it in the list.
    private let onDone: (SavedServer, Bool) -> Void
    @State private var draft: ServerDraft
    @State private var isKept = true
    @State private var keys: [PrivateKey]
    @State private var isAddingKey = false
    /// Those there were before the user went to add one.
    @State private var knownKeys: Set<PrivateKey.ID> = []
    @FocusState private var focus: Field?
    @Environment(\.dismiss) private var dismiss

    init(
        _ server: SavedServer?, isNew: Bool, isSaved: Bool, keys store: KeyStore, servers: ServerList,
        onDone: @escaping (SavedServer, Bool) -> Void
    ) {
        self.isNew = isNew
        self.isSaved = isSaved
        self.store = store
        self.servers = servers
        self.onDone = onDone
        _draft = State(initialValue: ServerDraft(server ?? SavedServer(), in: servers))
        _keys = State(initialValue: store.keys)
    }

    /// Without any keys, there is nothing to say about which one is used.
    private var showsNote: Bool { draft.kind != .sftp || !keys.isEmpty || draft.sshKey != nil }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Picker("Protocol", selection: $draft.family) {
                        ForEach(ServerDraft.Family.allCases, id: \.self) { Text($0.title) }
                    }
                    if draft.family.kinds.count > 1 {
                        Picker("Encryption", selection: $draft.kind) {
                            ForEach(draft.family.kinds, id: \.self) { Text($0.encryption) }
                        }
                    }
                } footer: {
                    if showsNote {
                        Text(draft.note).foregroundStyle(draft.kind.isRisky ? AnyShapeStyle(.red) : AnyShapeStyle(.secondary))
                    }
                }
                Section {
                    field(hostTitle, $draft.host, .host, next: .user) {
                        draft.kind.isS3 ? SavedServer.amazon : "example.com"
                    }
                    .keyboardType(.URL)
                    .textContentType(.URL)
                    field(String(localized: "Port"), $draft.port, .port, next: .user) { String(draft.kind.defaultPort) }
                        .keyboardType(.numberPad)
                    field(userTitle, $draft.user, .user, next: .folder) { userHint }
                        .textContentType(.username)
                    if draft.kind == .sftp { keyPicker }
                }
                if draft.kind.canJump { way }
                Section {
                    field(folderTitle, $draft.folder, .folder, next: .name) { draft.folderHint }
                    if draft.kind.isS3 {
                        field(
                            String(localized: "Region"), $draft.region, .region, next: .name
                        ) { String(localized: "Automatic") }
                    }
                    field(String(localized: "Name"), $draft.name, .name, next: nil) { String(localized: "Optional") }
                        .textInputAutocapitalization(.words)
                    Picker("Icon", selection: $draft.icon) {
                        Text("Automatic").tag(ServerIcon?.none)
                        Divider()
                        ForEach(ServerIcon.allCases) { Label($0.title, systemImage: $0.symbol).tag(Optional($0)) }
                    }
                    Picker("Icon Color", selection: $draft.iconColor) {
                        Text("Automatic").tag(ServerColor?.none)
                        Divider()
                        ForEach(ServerColor.allCases) { color in
                            Label {
                                Text(color.title)
                            } icon: {
                                color.image().map(Image.init(uiImage:))
                            }
                            .tag(Optional(color))
                        }
                    }
                }
                if !isSaved, isNew {
                    Section { Toggle("Save Server", isOn: $isKept) }
                }
                // It goes by the servers in the list.
                if isSaved || !isNew || isKept {
                    Section {
                        Toggle("Require \(Self.presenceMethod)", isOn: $draft.isGuarded)
                    } footer: {
                        Text("Starport asks you to confirm that it’s you before it connects. This server won’t be available in the Files app.")
                    }
                }
            }
            .navigationTitle(isNew ? "Connect to Server" : isSaved ? "Edit Server" : "Save Server")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button(isNew ? "Connect" : "Save", action: finish).disabled(!draft.isComplete)
                }
            }
            .navigationDestination(isPresented: $isAddingKey) { KeysView(store: store) }
        }
        .onReceive(NotificationCenter.default.publisher(for: KeyStore.didChange)) { _ in keys = store.keys }
        .onChange(of: isAddingKey) { _, isAdding in
            // Whoever adds a key from here wants to use it for this server.
            if !isAdding, let added = store.keys.last(where: { !knownKeys.contains($0.id) }) {
                draft.sshKey = added.id.uuidString
            }
        }
        .onAppear { if isNew, draft.host.isEmpty { focus = .host } }
        // Swiping it away by accident would lose what was typed.
        .interactiveDismissDisabled(draft.isComplete)
    }

    private var hostTitle: String {
        draft.kind.isS3 ? String(localized: "Endpoint") : String(localized: "Server")
    }

    private var userTitle: String {
        if draft.kind.isS3 { return String(localized: "Access Key") }
        return draft.kind == .nfs ? String(localized: "User ID") : String(localized: "User")
    }

    private var userHint: String {
        if draft.needsUser { return String(localized: "Required") }
        if draft.kind.isSMB { return String(localized: "Guest") }
        return draft.kind == .nfs ? String(localized: "Nobody") : String(localized: "Anonymous")
    }

    private var folderTitle: String {
        if draft.kind.isS3 { return String(localized: "Bucket") }
        guard draft.kind.isSMB else { return String(localized: "Folder") }
        // Not to be confused with the button.
        return String(localized: "share.smb", defaultValue: "Share", comment: "A shared folder of an SMB server")
    }

    private var way: some View {
        Section {
            Picker("Connect Through", selection: $draft.jumps.selected) {
                // Two servers may have the same name.
                ForEach(Array(draft.jumps.titles.enumerated()), id: \.offset) { Text($0.element) }
            }
            if draft.jumps.isOther {
                field(String(localized: "Jump Host"), $draft.jumps.typed, .jumpHost, next: .folder) {
                    JumpDraft.typedHint
                }
                .keyboardType(.URL)
            }
        } footer: {
            if let route = servers.route(to: draft.server) {
                Text(route)
            } else if draft.jumps.isOther {
                Text("Separate several servers with commas.")
            }
        }
    }

    private var keyPicker: some View {
        Picker("SSH Key", selection: keyChoice) {
            Text("Automatic").tag(KeyChoice.automatic)
            ForEach(keys) { Text($0.name).tag(KeyChoice.key($0.id.uuidString)) }
            if let chosen = draft.sshKey, !keys.contains(where: { $0.id.uuidString == chosen }) {
                Text("Deleted Key").tag(KeyChoice.key(chosen))
            }
            Divider()
            Label("Add SSH Key…", systemImage: "plus").tag(KeyChoice.add)
        }
    }

    /// Adding a key is among the choices, but is never what is chosen.
    private var keyChoice: Binding<KeyChoice> {
        Binding {
            draft.sshKey.map { .key($0) } ?? .automatic
        } set: { choice in
            switch choice {
            case .automatic: draft.sshKey = nil
            case .key(let id): draft.sshKey = id
            case .add:
                focus = nil
                knownKeys = Set(store.keys.map(\.id))
                isAddingKey = true
            }
        }
    }

    private func finish() {
        guard draft.isComplete else { return }
        dismiss()
        let isKept = !isNew || isKept
        if !isKept { draft.isGuarded = false }
        onDone(draft.server, isKept)
    }

    private func field(
        _ title: String, _ text: Binding<String>, _ field: Field, next: Field?, hint: () -> String
    ) -> some View {
        LabeledContent(title) {
            TextField(title, text: text, prompt: Text(hint()))
                .multilineTextAlignment(.trailing)
                .focused($focus, equals: field)
                .submitLabel(next == nil ? .done : .next)
                .onSubmit { if let next { focus = next } else { finish() } }
        }
        .textInputAutocapitalization(.never)
        .autocorrectionDisabled()
    }
}
