// Breadcrumb trail, filter menu and path options menu for RemoteFileBrowserHeaderView.
//
// Extracted so `RemoteFileBrowserHeaderView.swift` stays well within the
// 300-line `*View.swift` budget while adding root `/` navigation, a clear
// filter menu affordance, and the Show Hidden Files toggle.

import SwiftUI

struct RemoteFileBrowserBreadcrumbsView: View {
    let mode: RemoteBrowserMode
    let breadcrumbs: [RemoteBrowserBreadcrumb]
    let selectedAnchor: RemoteBrowserAnchor
    @Binding var filter: RemoteBrowserFilter
    @Binding var showHiddenFiles: Bool
    @Binding var showsManualPath: Bool
    @Binding var manualPathDraft: String
    let folderCreation: RemoteFolderCreationModel
    let canCreateFolder: Bool
    let onNavigatePath: (String) -> Void
    let onDismissKeyboard: () -> Void

    var body: some View {
        HStack(spacing: 8) {
            if selectedAnchor == .recent {
                HStack(spacing: 6) {
                    Image(systemName: "clock")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text(RemoteBrowserAnchor.recent.title)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.vertical, 6)
            } else {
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
            }

            HStack(spacing: 6) {
                if mode == .multiSelectReference && selectedAnchor != .recent {
                    filterMenu
                }
                optionsMenu
            }
        }
    }

    private var filterMenu: some View {
        Menu {
            ForEach(RemoteBrowserFilter.allCases, id: \.self) { option in
                Button {
                    filter = option
                } label: {
                    if filter == option {
                        Label(option.title, systemImage: "checkmark")
                    } else {
                        Text(option.title)
                    }
                }
            }
        } label: {
            HStack(spacing: 3) {
                Image(systemName: "line.3.horizontal.decrease")
                    .font(.system(size: 10, weight: .semibold))
                Text(filter.title)
                    .font(.caption.weight(.medium))
            }
            .foregroundStyle(filter == .all ? Color.secondary : Color.accentColor)
            .padding(.horizontal, 9)
            .padding(.vertical, 5)
            .background(
                filter == .all
                    ? Color(.secondarySystemGroupedBackground)
                    : Color.accentColor.opacity(0.14),
                in: Capsule()
            )
        }
    }

    private var optionsMenu: some View {
        Menu {
            Button {
                onDismissKeyboard()
                manualPathDraft = breadcrumbs.last?.fullPath ?? "/"
                withAnimation(.snappy(duration: 0.2)) {
                    showsManualPath.toggle()
                }
            } label: {
                Label(
                    L10nKey.remoteBrowserMenuGoToPath.string,
                    systemImage: "arrow.right.doc.on.clipboard"
                )
            }
            if canCreateFolder && selectedAnchor != .recent {
                Button {
                    onDismissKeyboard()
                    withAnimation(.snappy(duration: 0.2)) {
                        folderCreation.toggleRow()
                    }
                } label: {
                    Label(
                        L10nKey.remoteBrowserMenuNewFolder.string,
                        systemImage: "folder.badge.plus"
                    )
                }
                .disabled(folderCreation.isCreating)
            }
            if selectedAnchor != .recent {
                Divider()
                Button {
                    showHiddenFiles.toggle()
                } label: {
                    Label(
                        showHiddenFiles
                            ? L10nKey.remoteBrowserMenuHideHidden.string
                            : L10nKey.remoteBrowserMenuShowHidden.string,
                        systemImage: showHiddenFiles ? "eye.slash" : "eye"
                    )
                }
            }
        } label: {
            Image(systemName: "ellipsis")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
                .frame(width: 28, height: 24)
                .background(Color(.secondarySystemGroupedBackground), in: Capsule())
                .frame(minWidth: 36, minHeight: 32)
                .contentShape(Rectangle())
        }
        .accessibilityLabel(L10nKey.remoteBrowserMenuPathOptions.string)
    }

    private var rootBreadcrumb: RemoteBrowserBreadcrumb? {
        breadcrumbs.first
    }

    private var visibleBreadcrumbs: [RemoteBrowserBreadcrumb] {
        let visible = breadcrumbs.filter { !$0.name.isEmpty && $0.name != "/" }
        if visible.isEmpty {
            return breadcrumbs.map {
                RemoteBrowserBreadcrumb(name: "/", fullPath: $0.fullPath)
            }
        }
        return visible
    }

    private var breadcrumbRow: some View {
        HStack(spacing: 4) {
            if let root = rootBreadcrumb {
                Button {
                    onDismissKeyboard()
                    onNavigatePath(root.fullPath)
                } label: {
                    Image(systemName: "laptopcomputer")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .padding(.vertical, 6)
                        .padding(.trailing, 2)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(root.fullPath)
            } else {
                Image(systemName: "laptopcomputer")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            ForEach(Array(visibleBreadcrumbs.enumerated()), id: \.element.fullPath) { index, component in
                if index > 0 {
                    Text(verbatim: separator)
                        .font(.caption.monospaced())
                        .foregroundStyle(.tertiary)
                }
                Button {
                    onDismissKeyboard()
                    onNavigatePath(component.fullPath)
                } label: {
                    Text(verbatim: component.name)
                        .font(.caption.monospaced().weight(index == visibleBreadcrumbs.count - 1 ? .semibold : .regular))
                        .foregroundStyle(index == visibleBreadcrumbs.count - 1 ? .primary : .secondary)
                        .fixedSize()
                        .padding(.vertical, 6)
                        .padding(.horizontal, 2)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
    }

    private var separator: String {
        RemoteBrowserPath.displaySeparator(for: breadcrumbs)
    }
}
