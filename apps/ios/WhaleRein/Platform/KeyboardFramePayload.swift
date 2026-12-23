// Typed parser for UIKit keyboard frame notifications so view coordinators
// never probe `Notification.userInfo` with ad-hoc optional casts.

import UIKit

struct KeyboardFramePayload {
    let endFrame: CGRect
    let duration: Double
    let animationOptions: UIView.AnimationOptions

    init?(notification: Notification) {
        guard let userInfo = notification.userInfo,
              let endFrame = userInfo[UIResponder.keyboardFrameEndUserInfoKey] as? CGRect
        else { return nil }
        self.endFrame = endFrame
        self.duration = (userInfo[UIResponder.keyboardAnimationDurationUserInfoKey] as? Double) ?? 0.25
        let rawCurve = (userInfo[UIResponder.keyboardAnimationCurveUserInfoKey] as? UInt) ?? 7
        self.animationOptions = UIView.AnimationOptions(rawValue: rawCurve << 16)
    }
}
