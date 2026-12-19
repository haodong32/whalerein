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

    private var row: SessionRow? {
        bridge?.sessionRows.first { $0.hostId == hostId && $0.sessionId == sessionId }
    }

    private var inspection: AppSessionInspection? {
        bridge?.inspection(for: hostId, sessionId: sessionId)
    }

    private var detail: AppSessionDetail? {
        guard let detail = inspection?.details,
              detail.hostId == hostId,
              detail.sessionId == sessionId
        else { return nil }
        return detail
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
                        .privacyShieldFromEnvironment()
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
                LabeledContent(L10nKey.sessionsDetailsCwd.key) {
                    Text(verbatim: absolutePath)
                        .lineLimit(3)
                        .multilineTextAlignment(.trailing)
                        .accessibilityIdentifier("details.cwd")
                }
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
        if let title = row?.title, !title.isEmpty { return title }
        if let title = detail?.title, !title.isEmpty { return title }
        return L10nKey.commonUnknown.string
    }

    private var hostName: String {
        guard let host = bridge?.host(hostId) else { return hostId }
        return host.displayName.isEmpty ? hostId : host.displayName
    }

    private var agentName: String {
        if let name = row?.agentName, !name.isEmpty { return name }
        if let instanceId = row?.instanceId,
           let name = bridge?.agentName(forInstanceId: instanceId, hostId: hostId),
           !name.isEmpty {
            return name
        }
        return L10nKey.commonUnknown.string
    }

    private var absolutePath: String {
        if let cwd = row?.cwd, !cwd.isEmpty { return cwd }
        return detail?.cwd ?? ""
    }

    private var createdAt: Date {
        let milliseconds = row?.createdAtUnixMs ?? detail?.createdAtUnixMs ?? 0
        return Date(timeIntervalSince1970: TimeInterval(milliseconds) / 1000)
    }

    private var updatedAt: Date {
        let milliseconds = row?.updatedAtUnixMs ?? detail?.updatedAtUnixMs ?? 0
        return Date(timeIntervalSince1970: TimeInterval(milliseconds) / 1000)
    }

    private var statusKey: L10nKey {
        guard let row else { return .sessionsStatusIdle }
        switch row.status {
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

    private var modelSummary: String {
        guard let effective = effectiveModel else { return L10nKey.modelUnavailable.string }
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

    // MARK: - Technical details

    private var technicalSection: some View {
        Section {
            DisclosureGroup(isExpanded: $showsTechnical) {
                clipboardRow(L10nKey.sessionsDetailsHost.string, value: hostId, key: "host")
                clipboardRow(L10nKey.sessionsTitle.string, value: sessionId, key: "session")
                if let instanceId = row?.instanceId, !instanceId.isEmpty {
                    clipboardRow(L10nKey.sessionsDetailsAgent.string, value: instanceId, key: "instance")
                }
                if let origin = row?.agentOrigin ?? inspection?.details?.origin, !origin.isEmpty {
                    clipboardRow(L10nKey.sessionsDetailsOrigin.string, value: origin, key: "origin")
                }
                if let parent = detail?.parentSessionId, !parent.isEmpty {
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
