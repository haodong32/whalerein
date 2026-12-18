#if ENABLE_DEV_TOOLS
import SwiftUI

/// Developer sheet shown while the app is bootstrapping or after a startup
/// failure. Fixture scenario selection is Debug-only; Preview keeps build
/// metadata, diagnostics and the environment switch.
struct BootstrapDeveloperToolsView: View {
    @Environment(\.dismiss) private var dismiss
    var selectScenario: ((Scenario) -> Void)? = nil
    let isSelecting: Bool
    let isRetryingStartup: Bool
    let runtime: AppRuntime?
    @Binding var fixtureLaunchFailed: Bool
    let openApp: () -> Void
    let canOpenApp: Bool
    @State private var showsDiagnostics = false

    var body: some View {
        NavigationStack {
            List {
                Section {
                    LabeledContent(
                        DeveloperText.build,
                        value: DeveloperText.buildLabel(
                            staging: runtime?.options.staging == true
                                || Bundle.main.bundleIdentifier?.hasSuffix(".staging") == true
                        )
                    )
                    if runtime == nil {
                        Button(canOpenApp ? DeveloperText.continueApp : DeveloperText.retryStartup, action: openApp)
                            .disabled(isSelecting || isRetryingStartup)
                            .accessibilityIdentifier("developer.bootstrap.continue")
                    }
                }
                if let runtime {
                    DeveloperEnvironmentSection(
                        runtime: runtime,
                        serviceSelection: runtime.serviceSelectionContext,
                        reopenAfterExit: false
                    )
                } else {
                    Section(DeveloperText.environment) {
                        ProgressView()
                        Text(DeveloperText.startupLoading).foregroundStyle(.secondary)
                    }
                }
                #if DEBUG
                if let selectScenario {
                    Section {
                        NavigationLink {
                            StateGalleryContent(
                                currentScenario: nil,
                                isApplying: isSelecting,
                                select: selectScenario
                            )
                        } label: {
                            Label("State Gallery", systemImage: "square.grid.2x2")
                        }
                        .accessibilityIdentifier("developer.bootstrap.gallery")
                    }
                }
                #endif
                Section {
                    if runtime != nil {
                        Button {
                            showsDiagnostics = true
                        } label: {
                            Label(L10n.diagnosticsTitle.key, systemImage: "stethoscope")
                        }
                    }
                }
                if let runtime {
                    DeveloperInformationSection(runtime: runtime)
                }
            }
            .navigationTitle(DeveloperText.title)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10n.commonDone.key) { dismiss() }
                }
            }
            .sheet(isPresented: $showsDiagnostics) {
                if let runtime {
                    DiagnosticsView(model: runtime.diagnostics)
                        .modifier(RuntimeContextMarker(
                            environment: runtime.activeInstance?.environment,
                            isFixture: runtime.environment.usesFixtures,
                            hidesDeveloperStatus: runtime.hidesDeveloperStatus
                        ))
                }
            }
            #if DEBUG
            .alert(Text(DeveloperText.fixtureError), isPresented: $fixtureLaunchFailed) {
                Button(L10n.commonDone.key, role: .cancel) { }
            }
            #endif
        }
    }
}
#endif
