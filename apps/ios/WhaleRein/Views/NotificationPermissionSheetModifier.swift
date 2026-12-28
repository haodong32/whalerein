// Root-level owner of the one-time notification permission prompt.
//
// The prompt is only raised from a real user action (first submitted
// instruction or enabling the master switch in Settings). When Settings is
// presenting, its own page owns the prompt so the two surfaces never compete for
// the same sheet slot.

import SwiftUI

struct NotificationPermissionSheetModifier: ViewModifier {
    let runtime: AppRuntime

    private var isPresented: Binding<Bool> {
        Binding(
            get: {
                runtime.notifications.showsPermissionPrompt
                    && runtime.router.presented == nil
            },
            set: { presented in
                if !presented {
                    runtime.notifications.dismissPermissionPrompt()
                }
            }
        )
    }

    func body(content: Content) -> some View {
        content.sheet(isPresented: isPresented, onDismiss: {
            runtime.notifications.dismissPermissionPrompt()
        }) {
            NotificationPermissionPromptView(
                onAllow: {
                    runtime.notifications.actions.requestAuthorization()
                    runtime.notifications.dismissPermissionPrompt(recordBackoff: false)
                },
                onNotNow: {
                    runtime.notifications.dismissPermissionPrompt()
                }
            )
        }
    }
}
