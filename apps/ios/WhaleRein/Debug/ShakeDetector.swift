// Developer-only shake gesture. The detector is inert in product builds.

import SwiftUI

#if ENABLE_DEV_TOOLS
import UIKit
#endif

extension View {
    /// Invokes a developer action when the device is shaken.
    func onShake(perform action: @escaping () -> Void) -> some View {
        #if ENABLE_DEV_TOOLS
        return background(ShakeDetector(action: action).frame(width: 0, height: 0))
        #else
        return self
        #endif
    }
}

extension View {
    /// Developer-only entry point kept out of the product body.
    @ViewBuilder
    func developerShake(runtime: AppRuntime) -> some View {
        #if ENABLE_DEV_TOOLS
        onShake { runtime.router.showsDeveloperTools = true }
        #else
        self
        #endif
    }
}

#if ENABLE_DEV_TOOLS
private struct ShakeDetector: UIViewControllerRepresentable {
    let action: () -> Void

    func makeUIViewController(context: Context) -> ShakeViewController {
        ShakeViewController(action: action)
    }

    func updateUIViewController(_ controller: ShakeViewController, context: Context) {
        controller.action = action
    }
}

private final class ShakeViewController: UIViewController {
    var action: () -> Void

    init(action: @escaping () -> Void) {
        self.action = action
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override var canBecomeFirstResponder: Bool { true }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        becomeFirstResponder()
    }

    override func motionEnded(_ motion: UIEvent.EventSubtype, with event: UIEvent?) {
        guard motion == .motionShake else { return }
        action()
    }
}
#endif
