#if DEBUG
import SwiftUI

struct BootstrapDeveloperToolsView: View {
    @Environment(\.dismiss) private var dismiss
    let selectScenario: (Scenario) -> Void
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
                            staging: runtime?.legacy.options.staging == true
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
                        owner: runtime.legacy,
                        reopenAfterExit: false
                    )
                } else {
                    Section(DeveloperText.environment) {
                        ProgressView()
                        Text(DeveloperText.startupLoading).foregroundStyle(.secondary)
                    }
                }
                Section {
                    NavigationLink {
                        StateGalleryContent(currentScenario: nil, isApplying: isSelecting, select: selectScenario)
                    } label: {
                        Label("State Gallery", systemImage: "square.grid.2x2")
                    }
                    .accessibilityIdentifier("developer.bootstrap.gallery")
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
                    DiagnosticsView(model: runtime.legacy.diagnostics)
                        .modifier(RuntimeContextMarker(
                            environment: runtime.legacy.activeInstance?.environment,
                            isFixture: runtime.environment.usesFixtures,
                            hidesDeveloperStatus: runtime.hidesDeveloperStatus
                        ))
                }
            }
            .alert(Text(DeveloperText.fixtureError), isPresented: $fixtureLaunchFailed) {
                Button(L10n.commonDone.key, role: .cancel) { }
            }
        }
    }
}
#endif
