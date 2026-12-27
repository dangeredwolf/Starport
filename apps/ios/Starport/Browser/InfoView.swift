import StarportCore
import SwiftUI

struct InfoView: View {
    let item: FileItem
    let path: RemotePath
    let server: SavedServer
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    VStack(spacing: 10) {
                        let symbol = FileKinds.symbol(for: item)
                        Image(systemName: symbol.name).font(.system(size: 52)).foregroundStyle(Color(symbol.color))
                        Text(item.name).font(.headline).multilineTextAlignment(.center).textSelection(.enabled)
                    }
                    .frame(maxWidth: .infinity)
                }
                .listRowBackground(Color.clear)
                Section {
                    LabeledContent("Kind", value: FileKinds.description(of: item))
                    if item.kind == .file, let size = item.size {
                        LabeledContent("Size") {
                            VStack(alignment: .trailing) {
                                Text(Int64(clamping: size).formatted(.byteCount(style: .file)))
                                if size >= 1000 { Text("\(size.formatted()) bytes").font(.caption) }
                            }
                        }
                    }
                    if let modified = item.modified {
                        LabeledContent("Modified", value: modified.formatted(date: .long, time: .standard))
                    }
                    if let permissions = item.permissions {
                        LabeledContent("Permissions") { Text(permissions).monospaced() }
                    }
                    LabeledContent("Server", value: server.title)
                }
                Section("Path") {
                    Text(path.text).font(.callout.monospaced()).textSelection(.enabled)
                    Button("Copy Path", systemImage: "doc.on.doc") { UIPasteboard.general.string = path.text }
                    Button("Copy Address", systemImage: "link") {
                        UIPasteboard.general.string = server.address(of: path)
                    }
                }
            }
            .navigationTitle("Info")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
        }
    }
}
