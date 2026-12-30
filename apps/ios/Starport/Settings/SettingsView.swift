import StarportCore
import SwiftUI

struct SettingsView: View {
    let app: AppContext
    @State private var settings = Preferences.settings
    @State private var isTurnedOff = false
    @State private var isSynced = CloudSync.isOn
    @State private var syncsPasswords = CloudSync.syncsPasswords
    @State private var needsAccount = false
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var phase
    @Environment(\.openURL) private var openURL

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    NavigationLink {
                        KeysView(store: app.keys)
                    } label: {
                        Label("SSH Keys", systemImage: "key")
                    }
                }
                if CloudSync.container != nil {
                    Section {
                        Toggle(isOn: Binding { isSynced } set: { CloudSync.isOn = $0 }) {
                            Label("Sync with iCloud", systemImage: "icloud")
                        }
                        Toggle(isOn: Binding { syncsPasswords } set: { CloudSync.syncsPasswords = $0 }) {
                            Label("Sync passwords with iCloud Keychain", systemImage: "key.fill")
                        }
                        if needsAccount {
                            Label {
                                Text("Sign in to iCloud in the Settings app to start syncing.")
                            } icon: {
                                Image(systemName: "exclamationmark.triangle").foregroundStyle(.orange)
                            }
                        }
                    } footer: {
                        Text(
                            "iCloud syncs servers and pinned folders. Password sync requires iCloud Keychain and includes S3 secret keys. SSH keys, passphrases, sudo and vault passwords stay on this device."
                        )
                    }
                }
                Section {
                    Toggle(isOn: setting(\.showInFiles) { .showInFiles(value: $0) }) { Label("Show Servers in Files", systemImage: "folder") }
                    if isTurnedOff {
                        Label {
                            VStack(alignment: .leading, spacing: 6) {
                                Text("Starport is off in Files")
                                Text("In Files, go to Browse, tap •••, then Edit. Turn on Starport.")
                                    .font(.footnote).foregroundStyle(.secondary)
                                Button("Open Files") { openURL(URL(string: "shareddocuments://")!) }
                                    .buttonStyle(.borderless).padding(.top, 2)
                            }
                        } icon: {
                            Image(systemName: "exclamationmark.triangle").foregroundStyle(.orange)
                        }
                    }
                } footer: {
                    Text(
                        "Changes in other apps upload automatically. If you turn this off, servers stay in Files until uploads finish."
                    )
                }
                Section("Browsing") {
                    Toggle(isOn: setting(\.foldersOnTop) { .foldersOnTop(value: $0) }) {
                        Label("Folders on Top", systemImage: "arrow.up.to.line")
                    }
                    Toggle(isOn: setting(\.showHiddenFiles) { .showHiddenFiles(value: $0) }) {
                        Label("Show Hidden Files", systemImage: "eye")
                    }
                }
                Section {
                    Picker(selection: setting(\.conflicts) { .conflicts(value: $0) }) {
                        Text("Ask").tag(ConflictRule.ask)
                        Text("Keep Both").tag(ConflictRule.keepBoth)
                        Text("Replace").tag(ConflictRule.replace)
                        Text("Skip").tag(ConflictRule.skip)
                    } label: {
                        Label("If a File Exists", systemImage: "doc.on.doc")
                    }
                    Picker(selection: setting(\.clearTransfers) { .clearTransfers(value: $0) }) {
                        Text("Never").tag(ClearRule.never)
                        Text("Immediately").tag(ClearRule.whenDone)
                        Text("After 5 Minutes").tag(ClearRule.afterFiveMinutes)
                        Text("After 1 Hour").tag(ClearRule.afterOneHour)
                    } label: {
                        Label("Clear Finished Transfers from List", systemImage: "checklist")
                    }
                    Picker(selection: setting(\.transferHistory) { .transferHistory(value: $0) }) {
                        Text("Until Starport Quits").tag(HistoryRule.untilQuit)
                        Text("For 1 Day").tag(HistoryRule.oneDay)
                        Text("For 1 Week").tag(HistoryRule.oneWeek)
                        Text("Forever").tag(HistoryRule.forever)
                    } label: {
                        Label("Keep Finished Transfers", systemImage: "clock.arrow.circlepath")
                    }
                } header: {
                    Text("Transfers")
                } footer: {
                    Text("What is not finished always stays until you remove it.")
                }
                Section {
                    Toggle(isOn: setting(\.resumeTransfers) { .resumeTransfers(value: $0) }) {
                        Label("Resume when Starport Opens", systemImage: "play.circle")
                    }
                    Toggle(isOn: setting(\.retryTransfers) { .retryTransfers(value: $0) }) {
                        Label("Try Again Automatically", systemImage: "arrow.clockwise")
                    }
                    Stepper(value: setting(\.maxTransfers) { .maxTransfers(value: $0) }, in: 1...20) {
                        LabeledContent {
                            Text(settings.maxTransfers.formatted())
                        } label: {
                            Label("Transfers at Once", systemImage: "arrow.up.arrow.down")
                        }
                    }
                    Stepper(value: setting(\.maxTransfersPerServer) { .maxTransfersPerServer(value: $0) }, in: 1...20) {
                        LabeledContent {
                            Text(settings.maxTransfersPerServer.formatted())
                        } label: {
                            Label("At Once per Server", systemImage: "server.rack")
                        }
                    }
                } footer: {
                    Text(
                        "Unfinished transfers go on by themselves when you open Starport. Otherwise, they are paused. iOS only gives apps some time in the background."
                    )
                }
                Section {
                    LabeledContent("Version", value: version)
                }
            }
            .navigationTitle("Settings")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
        }
        // Again when coming back from there.
        .task(id: [phase == .active, settings.showInFiles]) { isTurnedOff = await FilesIntegration.isTurnedOffByUser() }
        .task(id: [phase == .active, isSynced, syncsPasswords]) { needsAccount = await CloudSync.needsAccount() }
        .onReceive(NotificationCenter.default.publisher(for: Preferences.didChange)) { _ in
            settings = Preferences.settings
            isSynced = CloudSync.isOn
            syncsPasswords = CloudSync.syncsPasswords
        }
    }

    private func setting<Value>(
        _ value: KeyPath<AppSettings, Value>, _ change: @escaping (Value) -> SettingChange
    ) -> Binding<Value> {
        Binding { settings[keyPath: value] } set: { Preferences.change(change($0)) }
    }

    private var version: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? ""
    }
}
