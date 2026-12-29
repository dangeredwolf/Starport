import StarportCore
import SwiftUI

/// Calculates hashes of files, and shows them. Closing it ends the calculation.
struct HashView: View {
    let title: String
    let hashing: Hashing
    @State private var hashes: Hashes?
    @State private var failure: String?
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            Form {
                if let hashes {
                    Section {
                        Text(hashes.text).font(.callout.monospaced()).textSelection(.enabled)
                        Button("Copy", systemImage: "doc.on.doc") { UIPasteboard.general.string = hashes.text }
                    } footer: {
                        Text(hashes.origin)
                    }
                } else if let failure {
                    Section { Label(failure, systemImage: "exclamationmark.triangle") }
                } else {
                    Section { TimelineView(.periodic(from: .now, by: 0.2)) { _ in status(hashing.progress()) } }
                }
            }
            .navigationTitle(title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Close") { dismiss() } }
            }
        }
        .task {
            do {
                hashes = try await hashing.calculate()
            } catch {
                if !error.isCancellation { failure = error.localizedDescription }
            }
        }
    }

    private func status(_ progress: HashProgress) -> some View {
        HStack(spacing: 12) {
            if let fraction = progress.fraction {
                VStack(alignment: .leading, spacing: 8) {
                    Text(progress.text)
                    ProgressView(value: fraction)
                }
            } else {
                ProgressView()
                Text(progress.text)
            }
        }
    }
}
