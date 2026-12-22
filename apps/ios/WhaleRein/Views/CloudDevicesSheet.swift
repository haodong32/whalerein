// Signed-in Cloud devices sheet. Lets the user inspect active client devices
// and revoke old ones — both from the account menu and directly when hitting
// the workspace device quota limit.

import SwiftUI

struct CloudDevicesSheet: View {
    let cloud: CloudSignInModel
    @Environment(\.dismiss) private var dismiss

    private var activeDevices: [CloudClientDevice] {
        cloud.devices.filter(\.isActive)
    }

    var body: some View {
        NavigationStack {
            Group {
                if cloud.isLoadingDevices && activeDevices.isEmpty {
                    ProgressView(L10n.commonLoading.key)
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else if activeDevices.isEmpty {
                    ContentUnavailableView(
                        L10n.cloudDevicesEmpty.key,
                        systemImage: "iphone"
                    )
                } else {
                    List {
                        if let errorKey = cloud.devicesErrorCode.map({ L10nKey.errorKey(for: $0) }) {
                            Section {
                                Label(errorKey.key, systemImage: "exclamationmark.triangle.fill")
                                    .font(.footnote)
                                    .foregroundStyle(.red)
                            }
                        }

                        Section {
                            ForEach(activeDevices) { device in
                                deviceRow(device)
                            }
                        } header: {
                            if cloud.deviceLimit > 0 {
                                Text(verbatim: "\(cloud.activeDeviceCount) / \(cloud.deviceLimit)")
                            }
                        }
                    }
                    .listStyle(.insetGrouped)
                    .refreshable {
                        await cloud.loadDevices()
                    }
                }
            }
            .navigationTitle(L10n.cloudDevicesTitle.key)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button(L10n.commonClose.key) {
                        dismiss()
                    }
                }
            }
        }
        .accessibilityIdentifier("cloud.devicesSheet")
    }

    private func deviceRow(_ device: CloudClientDevice) -> some View {
        HStack(spacing: 12) {
            Image(systemName: iconName(for: device.platform))
                .font(.title3)
                .foregroundStyle(.secondary)
                .frame(width: 26)
                .accessibilityHidden(true)

            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(verbatim: device.displayLabel)
                        .font(.body.weight(.medium))
                        .lineLimit(1)
                    if device.isCurrent {
                        Text(L10n.cloudDevicesCurrent.key)
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(.secondary)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Color(.tertiarySystemFill), in: Capsule())
                    }
                }
                Text(verbatim: String(device.clientId.suffix(8)))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Spacer(minLength: 8)

            if cloud.revokingDeviceId == device.clientId {
                ProgressView()
                    .controlSize(.small)
            } else if !device.isCurrent {
                Button(L10n.cloudDeviceRemove.key, role: .destructive) {
                    Task { await cloud.revokeDevice(device) }
                }
                .font(.callout)
                .disabled(cloud.revokingDeviceId != nil)
                .accessibilityIdentifier("cloud.device.remove.\(device.clientId)")
            }
        }
        .padding(.vertical, 2)
        .accessibilityIdentifier("cloud.device.\(device.clientId)")
    }

    private func iconName(for platform: String) -> String {
        switch platform {
        case "ios": return "iphone"
        case "android": return "smartphone"
        case "cli", "macos", "linux", "windows": return "terminal"
        default: return "laptopcomputer.and.iphone"
        }
    }
}
