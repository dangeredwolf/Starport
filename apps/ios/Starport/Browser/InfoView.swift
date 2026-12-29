import StarportCore
import SwiftUI

/// What there is to know about files and folders. How large those are is added up while this is shown.
struct InfoView: View {
    let files: [(path: RemotePath, item: FileItem)]
    let server: SavedServer
    let session: Session
    /// `nil` if there are none to change. Whoever shows this also puts it away then.
    var onPermissions: (() -> Void)?
    @State private var totals: MeasuredTotals?
    @Environment(\.dismiss) private var dismiss

    init(files: [(path: RemotePath, item: FileItem)], server: SavedServer, session: Session) {
        self.files = files
        self.server = server
        self.session = session
    }

    private var items: [FileItem] { files.map(\.item) }
    private var single: (path: RemotePath, item: FileItem)? { files.count == 1 ? files.first : nil }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    VStack(spacing: 10) {
                        let symbol = single.map { FileKinds.symbol(for: $0.item) }
                        Image(systemName: symbol?.name ?? "square.stack").font(.system(size: 52))
                            .foregroundStyle(symbol.map { Color($0.color) } ?? .accentColor)
                        Text(single?.item.name ?? Words.items(files.count)).font(.headline)
                            .multilineTextAlignment(.center).textSelection(.enabled)
                    }
                    .frame(maxWidth: .infinity)
                }
                .listRowBackground(Color.clear)
                Section {
                    if let item = single?.item { LabeledContent("Kind", value: FileKinds.description(of: item)) }
                    if let totals { sizes(totals) }
                    if let modified = single?.item.modified {
                        LabeledContent("Modified", value: modified.formatted(date: .long, time: .standard))
                    }
                    if let permissions = single?.item.permissions {
                        LabeledContent("Permissions") { Text(permissions).monospaced() }
                    }
                    if let onPermissions {
                        Button("Change Permissions…", systemImage: "lock", action: onPermissions)
                    }
                    LabeledContent("Server", value: server.title)
                } footer: {
                    if let warning = totals?.warning(of: items) { Text(warning) }
                }
                if let path = single?.path {
                    Section("Path") {
                        Text(path.text).font(.callout.monospaced()).textSelection(.enabled)
                        Button("Copy Path", systemImage: "doc.on.doc") { UIPasteboard.general.string = path.text }
                        Button("Copy Address", systemImage: "link") {
                            UIPasteboard.general.string = server.address(of: path)
                        }
                    }
                }
            }
            .navigationTitle("Info")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
        }
        .task { await measure() }
    }

    @ViewBuilder
    private func sizes(_ totals: MeasuredTotals) -> some View {
        if let size = totals.sizeText(of: items) {
            LabeledContent("Size") {
                HStack {
                    if totals.isRunning { ProgressView() }
                    VStack(alignment: .trailing) {
                        Text(size)
                        if let exact = totals.exactSizeText(of: items) { Text(exact).font(.caption) }
                    }
                    .monospacedDigit()
                }
            }
        }
        if let contents = totals.contentsText(of: items) {
            LabeledContent("Contains") { Text(contents).monospacedDigit() }
        }
    }

    /// Ends along with the view.
    private func measure() async {
        let measure = session.measure(files)
        defer { measure.end() }
        var state = measure.state()
        totals = state
        while state.isRunning, let newer = try? await measure.changed(after: state) {
            state = newer
            totals = state
        }
    }
}
