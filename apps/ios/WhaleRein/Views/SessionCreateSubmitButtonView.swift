// Create-sheet confirmation action. The spinner replaces the label while the
// submit is in flight and the button disables itself when the selection is not
// submittable.

import SwiftUI

struct SessionCreateSubmitButtonView: View {
    let isSubmitting: Bool
    let canSubmit: Bool
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            if isSubmitting {
                ProgressView()
                    .controlSize(.small)
            } else {
                Text(L10nKey.sessionsCreateAction.key)
                    .fontWeight(.semibold)
            }
        }
        .disabled(!canSubmit)
        .accessibilityIdentifier("create.submit")
    }
}
