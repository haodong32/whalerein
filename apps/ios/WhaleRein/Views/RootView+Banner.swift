import SwiftUI

extension RootView {
    @ViewBuilder
    var runtimeBanner: some View {
        #if DEBUG
        if developerStatusHidden {
            if !app.isPrivacyShieldVisible && (!app.isPaired || app.conversation == nil) {
                Button {
                    runtime.router.showsDeveloperTools = true
                } label: {
                    Label(DeveloperText.title, systemImage: "hammer")
                        .font(.caption.weight(.medium))
                        .padding(10)
                        .background(.ultraThinMaterial, in: Capsule())
                        .overlay(Capsule().strokeBorder(.primary.opacity(0.12)))
                }
                .accessibilityIdentifier("developer.open")
            }
        } else {
            statusBanner
        }
        #else
        statusBanner
        #endif
    }

    var developerStatusHidden: Bool {
        #if DEBUG
        runtime.hidesDeveloperStatus
        #else
        false
        #endif
    }

    @ViewBuilder
    private var statusBanner: some View {
        if !app.isPrivacyShieldVisible && (showsDeveloperBanner
            || app.activeInstance?.environment == .staging || app.activeInstance?.environment == .local) {
            HStack(spacing: 8) {
                #if DEBUG
                Text("DEBUG")
                    .fontWeight(.bold)
                #endif
                if app.activeInstance?.environment == .staging {
                    Text("Staging")
                        .accessibilityIdentifier("developer.staging")
                } else if app.activeInstance?.environment == .local {
                    Text("Local")
                        .accessibilityIdentifier("developer.local")
                }
                #if DEBUG
                if app.options.staging || Bundle.main.bundleIdentifier?.hasSuffix(".staging") == true {
                    Text(DeveloperText.stagingBuild)
                        .accessibilityIdentifier("developer.stagingBuild")
                }
                if runtime.environment.usesFixtures {
                    Text(DeveloperText.fixture)
                        .accessibilityIdentifier("developer.fixture")
                    if runtime.isRestoringLive {
                        ProgressView().controlSize(.small)
                        Text(DeveloperText.restoringLive)
                    } else {
                        Button(DeveloperText.exitFixture) {
                            let generation = app.activationGeneration
                            Task { await runtime.exitFixture(for: app, generation: generation) }
                        }
                        .disabled(runtime.isTransitioning)
                        .accessibilityIdentifier("developer.exitFixture")
                    }
                }
                if !app.isPaired || app.conversation == nil {
                    Button {
                        runtime.router.showsDeveloperTools = true
                    } label: {
                        Label(DeveloperText.title, systemImage: "hammer")
                        Text("DEBUG")
                    }
                    .accessibilityIdentifier("developer.open")
                }
                #endif
            }
            .font(.caption.weight(.medium))
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(.ultraThinMaterial, in: Capsule())
            .overlay(Capsule().strokeBorder(.primary.opacity(0.12)))
            .shadow(color: .black.opacity(0.12), radius: 8, y: 3)
        }
    }

    private var showsDeveloperBanner: Bool {
        #if DEBUG
        return !app.isPaired || app.conversation == nil || runtime.environment.usesFixtures
            || app.options.staging || Bundle.main.bundleIdentifier?.hasSuffix(".staging") == true
        #else
        return false
        #endif
    }
}
