// Signed-in Cloud devices sheet. Lets the user inspect active client devices
// and revoke old ones — both from the account menu and directly when hitting
// the workspace device quota limit.

import SwiftUI
import WhaleReinMobile

struct CloudDevicesSheet: View {
    let cloud: CloudSignInModel
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            Group {
                switch cloud.directory.devicesPresentation {
                case .loading:
                    ProgressView(L10n.commonLoading.key)
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                case .unavailable(let code):
                    unavailableState(code)
                case .empty:
                    ContentUnavailableView(
                        L10n.cloudDevicesEmpty.key,
                        systemImage: "iphone"
                    )
                    .accessibilityIdentifier("cloud.devices.empty")
                case .list:
                    deviceList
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

    /// A failed read is an error with its own retry, never the empty state: the
    /// quota-recovery flow depends on the user seeing why the list is missing.
    private func unavailableState(_ code: ErrorCode) -> some View {
        ContentUnavailableView {
            Label(L10n.cloudDevicesUnavailableTitle.key, systemImage: "exclamationmark.triangle")
        } description: {
            Text(L10nKey.errorKey(for: code, surface: .cloudService).key)
        } actions: {
            Button(L10n.commonRetry.key) {
                Task { await cloud.directory.loadDevices() }
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("cloud.devices.retry")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("cloud.devices.unavailable")
    }

    private var deviceList: some View {
        List {
            if let errorKey = cloud.directory.devicesErrorKey {
                Section {
                    Label(errorKey.key, systemImage: "exclamationmark.triangle.fill")
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("cloud.devices.error")
                }
            }

            Section {
                ForEach(cloud.directory.activeDevices) { device in
                    deviceRow(device)
                }
            } header: {
                if cloud.directory.deviceLimit > 0 {
                    Text(verbatim: "\(cloud.directory.activeDeviceCount) / \(cloud.directory.deviceLimit)")
                        .accessibilityLabel(Text(verbatim: String(
                            format: L10n.cloudDevicesUsage.string,
                            Int(cloud.directory.activeDeviceCount),
                            Int(cloud.directory.deviceLimit)
                        )))
                }
            }
        }
        .listStyle(.insetGrouped)
        .refreshable {
            await cloud.directory.loadDevices()
        }
    }

    private func deviceRow(_ device: CloudClientDeviceInfo) -> some View {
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
            // Read the name, current-device marker and short id as one item so
            // VoiceOver identifies the device before the action button.
            .accessibilityElement(children: .combine)

            Spacer(minLength: 8)

            if cloud.directory.revokingDeviceId == device.clientId {
                ProgressView()
                    .controlSize(.small)
                    .accessibilityLabel(Text(verbatim: String(
                        format: L10n.cloudDevicesRemoving.string,
                        device.displayLabel
                    )))
            } else if !device.isCurrent {
                Button(L10n.cloudDeviceRemove.key, role: .destructive) {
                    Task { await cloud.directory.revokeDevice(device) }
                }
                .font(.callout)
                .disabled(cloud.directory.revokingDeviceId != nil)
                .accessibilityLabel(Text(verbatim: String(
                    format: L10n.cloudDeviceRemoveTarget.string,
                    device.displayLabel
                )))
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

/// Hosts the devices sheet for a signed-in Cloud root. Closing the sheet is
/// presentation only: a device-quota retry Core holds stays with Core, and the
/// next confirmed removal performs it. Both the directory and the paired
/// workbench present it, so quota recovery and account-menu management behave
/// identically from either root.
struct CloudDevicesSheetPresentation: ViewModifier {
    let cloud: CloudSignInModel?

    func body(content: Content) -> some View {
        content.sheet(
            isPresented: Binding(
                get: { cloud?.directory.isPresentingDevicesSheet ?? false },
                set: { cloud?.directory.isPresentingDevicesSheet = $0 }
            )
        ) {
            if let cloud {
                CloudDevicesSheet(cloud: cloud)
            }
        }
    }
}

extension View {
    func cloudDevicesSheet(_ cloud: CloudSignInModel?) -> some View {
        modifier(CloudDevicesSheetPresentation(cloud: cloud))
    }
}
