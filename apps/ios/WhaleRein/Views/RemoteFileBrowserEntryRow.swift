// One row of the remote Host directory listing.
//
// Split from `RemoteFileBrowserView.swift` to stay inside the view-size budget.
// Selection state and navigation are pure presentation inputs: Core owns which
// paths are selected and which directory is open.

import SwiftUI

struct RemoteFileBrowserEntryRow: View {
    let entry: RemoteBrowserEntry
    let mode: RemoteBrowserMode
    let isSelected: Bool
    /// Shows the workspace-relative path under the name while searching.
    let showsRelativePath: Bool
    let onToggleSelection: () -> Void
    let onNavigate: () -> Void

    private var isDirectory: Bool { entry.kind == .directory }

    /// Pure label/trait/chevron projection for this row's mode, kind and
    /// selection. The view only applies these values to the controls.
    private var rowAccessibility: RemoteBrowserRowAccessibility {
        RemoteBrowserRowAccessibility(
            mode: mode,
            kind: entry.kind,
            name: entry.name,
            isSelected: isSelected
        )
    }

    var body: some View {
        Group {
            if rowAccessibility.usesSeparateSelectionControl {
                HStack(spacing: 6) {
                    selectionButton
                        .buttonStyle(.borderless)
                    Button(action: onNavigate) {
                        rowContent
                    }
                    .buttonStyle(.borderless)
                    .opacity(rowOpacity)
                }
            } else {
                Button {
                    if isDirectory {
                        onNavigate()
                    } else if mode == .multiSelectReference {
                        onToggleSelection()
                    }
                } label: {
                    HStack(spacing: 6) {
                        if mode == .multiSelectReference {
                            selectionIndicator
                        }
                        rowContent
                    }
                }
                .tint(.primary)
                .disabled(!isDirectory && mode == .singleDirectory)
                .opacity(rowOpacity)
                .accessibilityAddTraits(
                    rowAccessibility.announcesSelected ? .isSelected : []
                )
            }
        }
        .listRowInsets(EdgeInsets(
            top: 0,
            leading: mode == .multiSelectReference ? 6 : 14,
            bottom: 0,
            trailing: 14
        ))
        .alignmentGuide(.listRowSeparatorLeading) { dimensions in
            dimensions[.leading] + (mode == .multiSelectReference ? 80 : 34)
        }
    }

    private var rowContent: some View {
        HStack(spacing: 10) {
            Image(systemName: entry.kind.symbolName)
                .font(.system(size: 16, weight: .medium))
                .foregroundStyle(isDirectory ? Color.accentColor : Color.secondary)
                .frame(width: 24)
                .accessibilityHidden(true)

            VStack(alignment: .leading, spacing: 2) {
                Text(verbatim: entry.name)
                    .font(.subheadline.weight(isDirectory ? .medium : .regular))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                if showsRelativePath {
                    Text(verbatim: entry.relativePath)
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
            }

            Spacer(minLength: 8)

            if !isDirectory && entry.sizeBytes > 0 {
                Text(verbatim: ByteCountFormatter.string(
                    fromByteCount: Int64(clamping: entry.sizeBytes),
                    countStyle: .file
                ))
                .font(.caption2)
                .foregroundStyle(.tertiary)
            }

            if isDirectory {
                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.tertiary)
                    .accessibilityHidden(rowAccessibility.hidesDecorativeChevron)
            }
        }
        .padding(.vertical, 11)
        .contentShape(Rectangle())
    }

    private var rowOpacity: Double {
        if !isDirectory && mode == .singleDirectory { return 0.38 }
        return entry.isHidden ? 0.72 : 1
    }

    private var selectionIndicator: some View {
        Image(systemName: isSelected ? "checkmark.circle.fill" : "circle")
            .font(.system(size: 20))
            .foregroundStyle(isSelected ? Color.accentColor : Color(.tertiaryLabel))
            .frame(width: 40, height: 40)
            .accessibilityHidden(true)
    }

    private var selectionButton: some View {
        Button(action: onToggleSelection) {
            selectionIndicator
                .contentShape(Rectangle())
        }
        .accessibilityLabel(rowAccessibility.selectionLabel ?? entry.name)
        .accessibilityAddTraits(rowAccessibility.announcesSelected ? .isSelected : [])
    }
}
