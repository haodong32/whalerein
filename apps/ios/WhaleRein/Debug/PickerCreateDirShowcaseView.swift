#if DEBUG
// Debug-only New Session sheet showcasing push-based remote folder selection.

import SwiftUI

struct PickerCreateDirShowcaseView: View {
    @Environment(\.dismiss) private var dismiss
    let hostName: String
    @Binding var selectedCwd: String
    @Binding var remoteTree: [String: [RemoteBrowserEntry]]

    @State private var browsePath = PickerUIShowcaseData.workspaceRoot
    @State private var searchText = ""
    @State private var filter: RemoteBrowserFilter = .all
    @State private var unusedSelection: Set<String> = []

    var body: some View {
        NavigationStack {
            Form {
                Section("Host & Agent") {
                    LabeledContent("Host", value: hostName)
                    LabeledContent("Agent", value: "Claude Code")
                }
                Section("Workspace (Remote Only)") {
                    LabeledContent("Selected") {
                        Text(verbatim: PickerUIShowcaseData.relativePath(for: selectedCwd))
                            .font(.caption.monospaced())
                    }
                    NavigationLink("Browse \(hostName) Folders…") {
                        RemoteFileBrowserView(
                            hostName: hostName,
                            mode: .singleDirectory,
                            breadcrumbs: RemoteBrowserPath.breadcrumbs(for: browsePath),
                            selectedAnchor: .workspace,
                            entries: remoteTree[browsePath] ?? [],
                            searchText: $searchText,
                            filter: $filter,
                            selectedPaths: $unusedSelection,
                            onSelectAnchor: { _ in },
                            onNavigatePath: { browsePath = $0 },
                            onCreateFolder: createFolder,
                            onConfirm: {
                                selectedCwd = browsePath
                                dismiss()
                            },
                            onCancel: nil
                        )
                    }
                }
            }
            .navigationTitle("New Session")
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }
                }
            }
        }
    }

    private func createFolder(_ name: String) async -> String? {
        let full = browsePath + "/" + name
        let created = RemoteBrowserEntry(
            name: name,
            fullPath: full,
            relativePath: PickerUIShowcaseData.relativePath(for: full),
            kind: .directory
        )
        remoteTree[browsePath, default: []].insert(created, at: 0)
        remoteTree[full] = []
        browsePath = full
        return nil
    }
}
#endif
