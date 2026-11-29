import SwiftUI

struct ConversationControlsView: View {
    @Environment(\.dismiss) private var dismiss
    @Bindable var model: ConversationModel

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    QueueSurfaceView(model: model)
                    WaitControlView(model: model)
                    if model.isRunning {
                        Menu {
                            ForEach(model.deliveryChoices, id: \.self) { choice in
                                Button {
                                    model.selectDelivery(choice)
                                } label: {
                                    if choice == model.delivery {
                                        Label(L10nKey.deliveryKey(for: choice).key, systemImage: "checkmark")
                                    } else {
                                        Text(L10nKey.deliveryKey(for: choice).key)
                                    }
                                }
                                .accessibilityIdentifier("composer.delivery.\(choice.rawValue)")
                            }
                        } label: {
                            Label(L10nKey.deliveryKey(for: model.delivery).key, systemImage: "arrow.up.arrow.down.circle")
                        }
                        .accessibilityIdentifier("composer.delivery")
                        .accessibilityLabel(L10n.conversationDelivery.key)
                        .accessibilityValue(Text(L10nKey.deliveryKey(for: model.delivery).key))
                        Button(role: .destructive) {
                            Task { await model.stopRun() }
                        } label: {
                            Label(L10n.conversationStop.key, systemImage: "stop.circle")
                        }
                        .disabled(!model.canStop)
                        .accessibilityIdentifier("composer.stop")
                    }
                }
                .padding()
            }
            .navigationTitle(Text("conversation.controls"))
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10nKey.commonDone.key) { dismiss() }
                        .accessibilityIdentifier("conversation.controls.done")
                }
            }
        }
    }
}
