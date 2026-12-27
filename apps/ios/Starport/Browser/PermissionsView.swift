import StarportCore
import SwiftUI

/// Asks for permissions. They are there twice: as boxes to check, and as a number.
struct PermissionsView: View {
    let title: String
    /// Whoever shows this also puts it away then.
    let onApply: (ModeEdit) -> Void
    @State private var edit: ModeEdit
    @State private var octal: String
    @Environment(\.dismiss) private var dismiss

    init(title: String, edit: ModeEdit, onApply: @escaping (ModeEdit) -> Void) {
        self.title = title
        self.onApply = onApply
        _edit = State(initialValue: edit)
        _octal = State(initialValue: edit.octal)
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Grid(horizontalSpacing: 12, verticalSpacing: 4) {
                        GridRow {
                            Color.clear.gridCellUnsizedAxes([.horizontal, .vertical])
                            ForEach(Permissions.rights, id: \.self) { Text($0) }
                        }
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .accessibilityHidden(true)
                        ForEach(Permissions.classes.indices, id: \.self) { row in
                            GridRow {
                                Text(Permissions.classes[row]).gridColumnAlignment(.leading).accessibilityHidden(true)
                                ForEach(Permissions.rights.indices, id: \.self) { column in
                                    PermissionBox(
                                        name: "\(Permissions.classes[row]): \(Permissions.rights[column])",
                                        isOn: edit.isOn(Permissions.bit(class: row, right: column))
                                    ) { toggle(Permissions.bit(class: row, right: column)) }
                                }
                            }
                        }
                    }
                    .frame(maxWidth: .infinity)
                }
                Section {
                    ForEach(Permissions.special.indices, id: \.self) { index in
                        let permission = Permissions.bit(special: index)
                        LabeledContent {
                            PermissionBox(name: Permissions.special[index], isOn: edit.isOn(permission)) {
                                toggle(permission)
                            }
                        } label: {
                            Text(Permissions.special[index]).accessibilityHidden(true)
                        }
                    }
                }
                Section {
                    LabeledContent("Octal") {
                        TextField("Mixed", text: $octal)
                            .keyboardType(.numberPad)
                            .multilineTextAlignment(.trailing)
                            .monospacedDigit()
                            .accessibilityLabel("Octal")
                    }
                }
            }
            .navigationTitle(title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Apply") { onApply(edit) }.disabled(edit.typing(octal) == nil)
                }
            }
        }
        // What a box has changed is there already, and stays as it is.
        .onChange(of: octal) { edit = edit.typing(octal) ?? edit }
    }

    private func toggle(_ permission: UInt32) {
        edit = edit.toggling(permission)
        octal = edit.octal
    }
}

/// A box to check. Switches cannot show that files differ.
private struct PermissionBox: View {
    let name: String
    let isOn: Bool?
    let action: () -> Void

    private var symbol: String {
        switch isOn {
        case true?: "checkmark.square.fill"
        case false?: "square"
        case nil: "minus.square.fill"
        }
    }

    var body: some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.title2)
                .foregroundStyle(isOn == false ? AnyShapeStyle(.secondary) : AnyShapeStyle(.tint))
                .frame(minWidth: 44, minHeight: 44)
                .contentShape(.rect)
        }
        // Otherwise the whole row is one button.
        .buttonStyle(.borderless)
        .accessibilityLabel(name)
        .accessibilityValue(
            isOn.map { $0 ? String(localized: "On") : String(localized: "Off") } ?? String(localized: "Mixed"))
        .accessibilityAddTraits(.isToggle)
    }
}
