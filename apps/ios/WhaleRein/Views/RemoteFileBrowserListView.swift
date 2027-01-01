// Scrollable entry list, pagination footer and unavailable state views for
// `RemoteFileBrowserView`. Extracted to stay well inside the 300-line view
// budget while owning interactive keyboard dismissal and pull-to-refresh.

import SwiftUI

struct RemoteFileBrowserListView: View {
    let hostName: String
    let mode: RemoteBrowserMode
    let selectedAnchor: RemoteBrowserAnchor
    let entries: [RemoteBrowserEntry]
    let totalEntryCount: Int
    let truncatedTotal: Int?
    let hasMore: Bool
    let isLoadingMore: Bool
    let loadMoreErrorKey: L10nKey?
    let searchText: String
    let filter: RemoteBrowserFilter
    let selectedPaths: Set<String>
    let onToggleSelection: (String) -> Void
    let onNavigatePath: (String) -> Void
    let onRefresh: (() async -> Void)?
    let onLoadMore: (() -> Void)?
    let onDismissKeyboard: () -> Void

    var body: some View {
        if entries.isEmpty {
            ScrollView {
                VStack(spacing: 12) {
                    ContentUnavailableView(
                        L10nKey.remoteBrowserEmptyTitle.string,
                        systemImage: filter == .all ? "folder" : "line.3.horizontal.decrease.circle",
                        description: Text(emptyDescription)
                    )
                    loadMoreSection
                }
                .padding(.top, 40)
                .frame(maxWidth: .infinity)
                .contentShape(Rectangle())
                .onTapGesture(perform: onDismissKeyboard)
            }
            .scrollDismissesKeyboard(.interactively)
            .refreshable {
                await onRefresh?()
            }
        } else {
            List {
                Section {
                    ForEach(entries) { entry in
                        RemoteFileBrowserEntryRow(
                            entry: entry,
                            mode: mode,
                            isSelected: selectedPaths.contains(entry.fullPath),
                            showsRelativePath: selectedAnchor == .recent
                                || (mode == .multiSelectReference
                                    && !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty),
                            onToggleSelection: { onToggleSelection(entry.fullPath) },
                            onNavigate: {
                                onDismissKeyboard()
                                onNavigatePath(entry.fullPath)
                            }
                        )
                    }
                } footer: {
                    listFooter
                }
            }
            .listStyle(.insetGrouped)
            .listSectionSpacing(.compact)
            .scrollContentBackground(.hidden)
            .contentMargins(.top, 0, for: .scrollContent)
            .scrollDismissesKeyboard(.interactively)
            .refreshable {
                await onRefresh?()
            }
        }
    }

    @ViewBuilder
    private var listFooter: some View {
        if hasMore || (truncatedTotal != nil && filter == .all) {
            VStack(spacing: 8) {
                loadMoreSection
                if let truncatedTotal, !hasMore, filter == .all {
                    HStack(spacing: 6) {
                        Image(systemName: "info.circle")
                            .font(.caption)
                        Text(verbatim: String(
                            format: L10nKey.remoteBrowserTruncated.string,
                            totalEntryCount,
                            truncatedTotal
                        ))
                        .font(.caption)
                    }
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .center)
                }
            }
            .frame(maxWidth: .infinity)
            .padding(.top, 8)
            .textCase(nil)
        }
    }

    @ViewBuilder
    private var loadMoreSection: some View {
        if hasMore, let onLoadMore {
            VStack(spacing: 6) {
                Button(action: onLoadMore) {
                    if isLoadingMore {
                        ProgressView().controlSize(.small)
                    } else {
                        Text(L10nKey.remoteBrowserLoadMore.key)
                            .font(.footnote.weight(.medium))
                    }
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .disabled(isLoadingMore)
                .accessibilityIdentifier("remoteBrowser.loadMore")

                if let loadMoreErrorKey {
                    Text(loadMoreErrorKey.key)
                        .font(.caption)
                        .foregroundStyle(.red)
                }
            }
        }
    }

    private var emptyDescription: String {
        if filter != .all || !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return L10nKey.composerCompletionNoMatches.string
        }
        return mode == .singleDirectory
            ? L10nKey.remoteBrowserEmptySingle.string
            : L10nKey.remoteBrowserEmptyMulti.string
    }
}
