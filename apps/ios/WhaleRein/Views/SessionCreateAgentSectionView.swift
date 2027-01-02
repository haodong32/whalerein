// Agent picker rows for the create sheet. The selector is hidden when the Host
// has exactly one, online Agent; offline Agents stay visible but disabled.

import SwiftUI

struct SessionCreateAgentSectionView: View {
    let options: [SessionCreateAgentOption]
    let selectedAgentId: String?
    let onSelect: (String) -> Void

    var body: some View {
        Section {
            if options.isEmpty {
                Text(L10nKey.sessionsAgentOffline.key)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(options) { option in
                    agentRow(option)
                }
            }
        } header: {
            Text(L10nKey.sessionsCreateAgent.key)
        }
    }

    private func agentRow(_ option: SessionCreateAgentOption) -> some View {
        Button {
            onSelect(option.id)
        } label: {
            HStack(spacing: 10) {
                Circle()
                    .fill(option.isOnline ? Color.green : Color(.tertiaryLabel))
                    .frame(width: 8, height: 8)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: option.name)
                        .foregroundStyle(option.isOnline ? .primary : .secondary)
                    if let subtitle = option.subtitle {
                        Text(verbatim: subtitle)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer(minLength: 8)
                if option.id == selectedAgentId {
                    Image(systemName: "checkmark")
                        .foregroundStyle(Color.accentColor)
                }
            }
            .contentShape(Rectangle())
        }
        .tint(Color(.label))
        .disabled(!option.isOnline)
        .accessibilityIdentifier("create.agent.\(option.id)")
    }
}
