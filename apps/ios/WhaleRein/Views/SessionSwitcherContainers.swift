// Session switcher shared by the compact bottom sheet and the persistent
// wide-layout sidebar. Sessions are the primary content: the current Host is a
// single compact picker row, and sessions are grouped by workspace with one
// title, a running state and the last-active time per row.

import SwiftUI

/// Presentation variant for the shared switcher list. The sheet keeps a Close
/// control; the sidebar uses native sidebar list styling over a material
/// background and has no dismiss control.
enum SessionSwitcherStyle {
    case sheet
    case sidebar
}

/// Models and intents the switcher needs. The shell builds this once.
struct SessionSwitcherView: View {
    let models: SessionSwitcherModels
    let actions: SessionSwitcherActions
    @State private var managementSheet: SessionManagementSheet?

    var body: some View {
        NavigationStack {
            SessionSwitcherContent(models: models, actions: actions, style: .sheet, managementSheet: $managementSheet)
                .navigationTitle(L10n.switcherTitle.key)
                .inlineNavigationTitle()
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button(L10n.commonClose.key) {
                            actions.close()
                        }
                        .accessibilityIdentifier("switcher.close")
                    }
                    ToolbarItem(placement: .primaryAction) {
                        SessionSwitcherCreateButton(models: models, managementSheet: $managementSheet)
                    }
                }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
        .presentationContentInteraction(.scrolls)
    }
}

/// Persistent left sidebar for iPhone landscape, iPad and wide Mac Catalyst
/// windows. It uses the same list content and model actions as the sheet.
struct SessionSwitcherSidebar: View {
    let models: SessionSwitcherModels
    let actions: SessionSwitcherActions
    @State private var managementSheet: SessionManagementSheet?

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text(L10n.switcherTitle.key)
                    .font(.title3.weight(.semibold))
                Spacer(minLength: 0)
                SessionSwitcherCreateButton(models: models, managementSheet: $managementSheet)
            }
            .padding(.horizontal, 20)
            .padding(.top, 8)
            .padding(.bottom, 4)

            SessionSwitcherContent(models: models, actions: actions, style: .sidebar, managementSheet: $managementSheet)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(.regularMaterial)
        .accessibilityIdentifier("session.sidebar")
    }
}
