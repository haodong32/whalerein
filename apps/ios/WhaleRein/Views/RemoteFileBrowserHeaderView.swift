// Header controls for RemoteFileBrowserView: location segmented control,
// directory-scoped search bar, optional manual path / new-folder entry,
// generous-target breadcrumbs with edge fade mask, cross-directory selected
// pills strip, and filter/options pills.

import SwiftUI

struct RemoteFileBrowserHeaderView: View {
    let hostName: String
    let mode: RemoteBrowserMode
    let currentLeafName: String
    let pathComponents: [(name: String, fullPath: String)]
    let selectedAnchor: RemoteBrowserAnchor
    @Binding var searchText: String
    @Binding var filter: RemoteBrowserFilter
    @Binding var selectedPaths: Set<String>
    @Binding var showsManualPath: Bool
    @Binding var manualPathDraft: String
    @Binding var showsNewFolder: Bool
    @Binding var newFolderDraft: String
    let onSelectAnchor: (RemoteBrowserAnchor) -> Void
    let onNavigatePath: (String) -> Void
    let onCreateFolder: ((String) -> Void)?

    private var sortedSelectedPaths: [String] {
        selectedPaths.sorted()
    }

    var body: some View {
        VStack(spacing: 10) {
            if mode == .multiSelectReference {
                Picker("Location", selection: Binding(
                    get: { selectedAnchor },
                    set: { onSelectAnchor($0) }
                )) {
                    ForEach(RemoteBrowserAnchor.allCases, id: \.self) { anchor in
                        Text(anchor.title).tag(anchor)
                    }
                }
                .pickerStyle(.segmented)
            }

            HStack(spacing: 8) {
                Image(systemName: "magnifyingglass")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                TextField(
                    mode == .singleDirectory
                        ? "Filter folders in \(currentLeafName)"
                        : "Search in \(currentLeafName)",
                    text: $searchText
                )
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .font(.subheadline)
                if !searchText.isEmpty {
                    Button {
                        searchText = ""
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 12, style: .continuous))

            if showsManualPath {
                HStack(spacing: 8) {
                    TextField("/path/on/host", text: $manualPathDraft)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .font(.footnote.monospaced())
                        .padding(.horizontal, 10)
                        .padding(.vertical, 8)
                        .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    Button("Go") {
                        let trimmed = manualPathDraft.trimmingCharacters(in: .whitespacesAndNewlines)
                        if !trimmed.isEmpty {
                            onNavigatePath(trimmed)
                            showsManualPath = false
                        }
                    }
                    .glassButtonStyle(prominent: true, controlSize: .small)
                }
            }

            if showsNewFolder, let onCreateFolder {
                HStack(spacing: 8) {
                    TextField("New folder name", text: $newFolderDraft)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .font(.subheadline)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 8)
                        .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    Button("Create") {
                        let trimmed = newFolderDraft.trimmingCharacters(in: .whitespacesAndNewlines)
                        if !trimmed.isEmpty {
                            onCreateFolder(trimmed)
                            newFolderDraft = ""
                            showsNewFolder = false
                        }
                    }
                    .glassButtonStyle(prominent: true, controlSize: .small)
                }
            }

            HStack(spacing: 8) {
                ViewThatFits(in: .horizontal) {
                    breadcrumbRow
                        .frame(maxWidth: .infinity, alignment: .leading)
                    ScrollView(.horizontal, showsIndicators: false) {
                        breadcrumbRow
                            .padding(.leading, 12)
                    }
                    .defaultScrollAnchor(.trailing)
                    .mask(
                        LinearGradient(
                            stops: [
                                .init(color: .clear, location: 0),
                                .init(color: .black, location: 0.08),
                                .init(color: .black, location: 1),
                            ],
                            startPoint: .leading,
                            endPoint: .trailing
                        )
                    )
                }

                HStack(spacing: 6) {
                    if mode == .multiSelectReference {
                        Button {
                            filter = filter.next
                        } label: {
                            Text(filter.title)
                                .font(.caption.weight(.medium))
                                .foregroundStyle(.secondary)
                                .padding(.horizontal, 9)
                                .padding(.vertical, 5)
                                .background(Color(.secondarySystemGroupedBackground), in: Capsule())
                        }
                        .buttonStyle(.plain)
                    }

                    Menu {
                        Button {
                            manualPathDraft = pathComponents.last?.fullPath ?? "/"
                            withAnimation(.snappy(duration: 0.2)) {
                                showsManualPath.toggle()
                            }
                        } label: {
                            Label("Go to Path…", systemImage: "arrow.right.doc.on.clipboard")
                        }
                        if onCreateFolder != nil {
                            Button {
                                withAnimation(.snappy(duration: 0.2)) {
                                    showsNewFolder.toggle()
                                }
                            } label: {
                                Label("New Folder", systemImage: "folder.badge.plus")
                            }
                        }
                    } label: {
                        Image(systemName: "ellipsis")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .frame(width: 28, height: 24)
                            .background(Color(.secondarySystemGroupedBackground), in: Capsule())
                    }
                    .accessibilityLabel("Path options")
                }
            }

            if mode == .multiSelectReference, !sortedSelectedPaths.isEmpty {
                selectedStrip
            }
        }
        .padding(.horizontal, 16)
        .padding(.top, 8)
        .padding(.bottom, 8)
    }

    private var breadcrumbRow: some View {
        HStack(spacing: 4) {
            Image(systemName: "laptopcomputer")
                .font(.caption)
                .foregroundStyle(.secondary)
            ForEach(Array(pathComponents.enumerated()), id: \.element.fullPath) { index, component in
                if index > 0 {
                    Text("/")
                        .font(.caption.monospaced())
                        .foregroundStyle(.tertiary)
                }
                Button {
                    onNavigatePath(component.fullPath)
                } label: {
                    Text(verbatim: component.name)
                        .font(.caption.monospaced().weight(index == pathComponents.count - 1 ? .semibold : .regular))
                        .foregroundStyle(index == pathComponents.count - 1 ? .primary : .secondary)
                        .fixedSize()
                        .padding(.vertical, 6)
                        .padding(.horizontal, 2)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
    }

    private var selectedStrip: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 6) {
                ForEach(sortedSelectedPaths, id: \.self) { path in
                    let leaf = path.split(separator: "/").last.map(String.init) ?? path
                    HStack(spacing: 5) {
                        Text(verbatim: leaf)
                            .font(.caption.weight(.medium))
                            .foregroundStyle(Color.accentColor)
                            .lineLimit(1)
                        Button {
                            selectedPaths.remove(path)
                        } label: {
                            Image(systemName: "xmark")
                                .font(.system(size: 9, weight: .bold))
                                .foregroundStyle(Color.accentColor.opacity(0.8))
                                .frame(width: 18, height: 18)
                                .contentShape(Circle())
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("Deselect \(leaf)")
                    }
                    .padding(.leading, 9)
                    .padding(.trailing, 5)
                    .padding(.vertical, 4)
                    .background(Color.accentColor.opacity(0.12), in: Capsule())
                }

                if sortedSelectedPaths.count >= 2 {
                    Button("Clear") {
                        selectedPaths.removeAll()
                    }
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.secondary)
                    .buttonStyle(.plain)
                    .padding(.horizontal, 6)
                }
            }
        }
        .accessibilityIdentifier("remoteBrowser.selectedStrip")
    }
}
