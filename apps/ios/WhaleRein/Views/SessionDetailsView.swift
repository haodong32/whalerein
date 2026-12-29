// Human-readable session details. Raw identifiers live in one collapsed
// technical disclosure at the bottom; the only model surface is the shared
// ComposerOptionsView sheet.

import SwiftUI
import WhaleReinMobile

struct SessionDetailsView: View {
    @Environment(\.dismiss) private var dismiss

    let hostId: String
    let sessionId: String
    let bridge: AppStateBridge?
    var cached: Bool = false

    @State private var showsModelOptions = false
    @State private var showsTechnical = false
    @State private var copyFeedback = CopyFeedback()

    private var inspection: AppSessionInspection? {
        bridge?.inspection(for: hostId, sessionId: sessionId)
    }

    /// Core resolves every display field for this page (title, Host, Agent,
    /// folder, status and identity), so the sheet joins no sibling store.
    private var display: AppSessionDisplay? {
        inspection?.display
    }

    var body: some View {
        NavigationStack {
            List {
                overviewSection
                modelSection
                technicalSection
            }
            .navigationTitle(L10nKey.sessionsDetailsTitle.string)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10nKey.commonDone.key) { dismiss() }
                        .accessibilityIdentifier("details.done")
                }
            }
            .task(id: "\(hostId)/\(sessionId)") {
                guard let bridge else { return }
                guard !Task.isCancelled else { return }
                await bridge.loadSessionDetails(hostId: hostId, sessionId: sessionId)
                guard !Task.isCancelled else { return }
                await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId)
            }
            .onChange(of: "\(hostId)/\(sessionId)") { _, _ in
                copyFeedback.reset()
                showsTechnical = false
                showsModelOptions = false
            }
            .sheet(isPresented: $showsModelOptions) {
                if let bridge {
                    ComposerOptionsView(
                        bridge: bridge,
                        hostId: hostId,
                        sessionId: sessionId,
                        source: .inspection
                    )
                }
            }
        }
    }

    // MARK: - Overview

    private var overviewSection: some View {
        Section {
            LabeledContent(L10nKey.sessionsTitle.key) {
                Text(verbatim: title)
                    .accessibilityIdentifier("details.title")
            }
            LabeledContent(L10nKey.sessionsDetailsHost.key) {
                Text(verbatim: hostName)
                    .accessibilityIdentifier("details.host")
            }
            LabeledContent(L10nKey.sessionsDetailsAgent.key) {
                Text(verbatim: agentName)
                    .accessibilityIdentifier("details.agent")
            }
            if !absolutePath.isEmpty {
                Button {
                    PlatformPasteboard.setString(absolutePath)
                    copyFeedback.markCopied("cwd")
                } label: {
                    LabeledContent(L10nKey.sessionsDetailsCwd.key) {
                        HStack(spacing: 6) {
                            Text(verbatim: absolutePath)
                                .foregroundStyle(.secondary)
                                .lineLimit(3)
                                .multilineTextAlignment(.trailing)
                            Image(systemName: copyFeedback.copiedKey == "cwd" ? "checkmark" : "doc.on.doc")
                                .font(.caption2)
                                .foregroundStyle(
                                    copyFeedback.copiedKey == "cwd" ? Color.green : Color.secondary
                                )
                                .accessibilityHidden(true)
                        }
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("details.cwd")
            }
            LabeledContent(L10nKey.sessionsDetailsStatus.key) {
                Text(statusKey.key)
                    .accessibilityIdentifier("details.status")
            }
            LabeledContent(L10nKey.sessionsDetailsCreated.key) {
                Text(createdAt, format: .dateTime)
            }
            LabeledContent(L10nKey.sessionsDetailsUpdated.key) {
                Text(updatedAt, format: .dateTime)
            }
        } header: {
            Text(L10nKey.sessionsDetailsOverview.key)
        } footer: {
            if cached {
                Label(L10nKey.sessionsDetailsCached.string, systemImage: "internaldrive")
                    .accessibilityIdentifier("details.cached")
            }
        }
    }

    private var title: String {
        guard let title = display?.title, !title.isEmpty else {
            return L10nKey.commonUnknown.string
        }
        return title
    }

    private var hostName: String {
        guard let name = display?.hostName, !name.isEmpty else { return hostId }
        return name
    }

    private var agentName: String {
        guard let name = display?.agentName, !name.isEmpty else {
            return L10nKey.commonUnknown.string
        }
        return name
    }

    private var absolutePath: String {
        display?.cwd ?? ""
    }

    private var createdAt: Date {
        Date(timeIntervalSince1970: TimeInterval(display?.createdAtUnixMs ?? 0) / 1000)
    }

    private var updatedAt: Date {
        Date(timeIntervalSince1970: TimeInterval(display?.updatedAtUnixMs ?? 0) / 1000)
    }

    private var statusKey: L10nKey {
        switch display?.status ?? .idle {
        case .needsConfirmation: return .sessionsNeedsConfirmation
        case .running: return .sessionsRunning
        case .queued: return .sessionsQueued
        case .unread: return .sessionsUnread
        case .idle: return .sessionsStatusIdle
        }
    }

    // MARK: - Active model

    private var modelSection: some View {
        Section {
            Button {
                showsModelOptions = true
            } label: {
                HStack(spacing: 8) {
                    Text(L10nKey.sessionsDetailsModel.key)
                        .foregroundStyle(.primary)
                    Spacer(minLength: 8)
                    Text(verbatim: modelSummary)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    Image(systemName: "chevron.right")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.tertiary)
                        .accessibilityHidden(true)
                }
                .contentShape(Rectangle())
                .frame(minHeight: 44)
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("details.model")
        } footer: {
            if effectiveModel?.isFallback == true {
                Text(L10nKey.modelFallback.key)
            }
        }
    }

    private var effectiveModel: EffectiveModelView? {
        inspection?.picker?.effective ?? inspection?.effectiveModel
    }

    var modelSummary: String {
        if let effective = effectiveModel {
            var parts: [String] = []
            if effective.disambiguateProvider, let provider = effective.providerName, !provider.isEmpty {
                parts.append(provider)
            }
            parts.append(effective.modelName)
            if let effort = effective.effortName, !effort.isEmpty {
                parts.append(effort)
            }
            return parts.joined(separator: " · ")
        }
        switch inspection?.modelBadgeState ?? .loading {
        case .loading:
            return L10nKey.modelLoading.string
        case .failed:
            if inspection?.sessionModelError?.code == .unsupported
                || inspection?.catalogError?.code == .unsupported
            {
                return L10nKey.modelUnavailable.string
            }
            return L10nKey.modelLoadFailed.string
        case .unselected, .known:
            return L10nKey.modelChoose.string
        }
    }

    // MARK: - Technical details

    private var technicalSection: some View {
        Section {
            DisclosureGroup(isExpanded: $showsTechnical) {
                clipboardRow(L10nKey.sessionsDetailsHost.string, value: hostId, key: "host")
                clipboardRow(L10nKey.sessionsTitle.string, value: sessionId, key: "session")
                if let instanceId = display?.instanceId, !instanceId.isEmpty {
                    clipboardRow(L10nKey.sessionsDetailsAgent.string, value: instanceId, key: "instance")
                }
                if let origin = display?.origin, !origin.isEmpty {
                    clipboardRow(L10nKey.sessionsDetailsOrigin.string, value: origin, key: "origin")
                }
                if let parent = display?.parentSessionId, !parent.isEmpty {
                    clipboardRow(L10nKey.sessionsDetailsParent.string, value: parent, key: "parent")
                }
                Text(L10nKey.sessionsDetailsTechnicalNote.key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } label: {
                Label(L10nKey.sessionsDetailsTechnical.string, systemImage: "number")
                    .foregroundStyle(.primary)
            }
            .accessibilityIdentifier("details.technical")
        }
    }

    private func clipboardRow(_ label: String, value: String, key: String) -> some View {
        Button {
            PlatformPasteboard.setString(value)
            copyFeedback.markCopied(key)
        } label: {
            HStack(spacing: 8) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: label)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text(verbatim: value)
                        .font(.caption.monospaced())
                        .foregroundStyle(.primary)
                        .lineLimit(2)
                        .truncationMode(.middle)
                }
                Spacer(minLength: 8)
                Image(systemName: copyFeedback.copiedKey == key ? "checkmark" : "doc.on.doc")
                    .font(.caption2)
                    .foregroundStyle(
                        copyFeedback.copiedKey == key ? Color.green : Color.secondary
                    )
                    .accessibilityHidden(true)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(verbatim: "\(label), \(value)"))
        .accessibilityIdentifier("details.copy.\(key)")
    }
}
