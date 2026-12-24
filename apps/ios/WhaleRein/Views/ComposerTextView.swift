// Native UIKit UITextView host for the conversation composer.
//
// Using `textContainerInset` rather than outer SwiftUI padding keeps the entire
// leading, top, and bottom visual margin inside `UITextView`'s own hit-test
// bounds so tapping or long-pressing any edge focuses natively, raises the
// keyboard, and supports cursor placement and Paste menus without gesture
// conflicts.

import SwiftUI
import UIKit

struct ComposerTextView: UIViewRepresentable {
    static let defaultMinHeight: CGFloat = 44
    static let defaultMaxLines: Int = 6
    static let defaultInsets = UIEdgeInsets(top: 10, left: 14, bottom: 10, right: 0)

    @Binding var text: String
    let placeholder: String
    @Binding var isFocused: Bool
    var minHeight: CGFloat = Self.defaultMinHeight
    var maxLines: Int = Self.defaultMaxLines
    var textInsets: UIEdgeInsets = Self.defaultInsets
    var accessibilityIdentifier: String = "composer.input"

    func makeCoordinator() -> Coordinator {
        Coordinator(self)
    }

    func makeUIView(context: Context) -> ComposerUITextView {
        let textView = ComposerUITextView(textInsets: textInsets)
        context.coordinator.textView = textView
        textView.delegate = context.coordinator
        textView.text = text
        textView.placeholder = placeholder
        textView.accessibilityIdentifier = accessibilityIdentifier
        textView.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        textView.setContentHuggingPriority(.defaultLow, for: .horizontal)
        return textView
    }

    func updateUIView(_ uiView: ComposerUITextView, context: Context) {
        context.coordinator.parent = self

        if uiView.textContainerInset != textInsets {
            uiView.textContainerInset = textInsets
        }
        if uiView.placeholder != placeholder {
            uiView.placeholder = placeholder
        }
        if uiView.accessibilityIdentifier != accessibilityIdentifier {
            uiView.accessibilityIdentifier = accessibilityIdentifier
        }
        // Never overwrite text while IME composition (e.g. Pinyin) is active.
        if uiView.markedTextRange == nil, uiView.text != text {
            uiView.text = text
            uiView.updatePlaceholderVisibility()
            uiView.invalidateIntrinsicContentSize()
        }

        syncFocus(uiView)
    }

    func sizeThatFits(
        _ proposal: ProposedViewSize,
        uiView: ComposerUITextView,
        context: Context
    ) -> CGSize? {
        let fallbackWidth = uiView.bounds.width > 0 ? uiView.bounds.width : 200
        let targetWidth = max(proposal.width ?? fallbackWidth, 1)
        let metrics = uiView.measuredLayout(
            forWidth: targetWidth,
            minHeight: minHeight,
            maxLines: maxLines
        )
        uiView.applyScrollBehavior(shouldScroll: metrics.shouldScroll)
        return CGSize(width: targetWidth, height: metrics.height)
    }

    private func syncFocus(_ uiView: ComposerUITextView) {
        if isFocused, !uiView.isFirstResponder {
            DispatchQueue.main.async {
                guard self.isFocused, !uiView.isFirstResponder, uiView.window != nil else {
                    return
                }
                uiView.becomeFirstResponder()
            }
        } else if !isFocused, uiView.isFirstResponder {
            DispatchQueue.main.async {
                guard !self.isFocused, uiView.isFirstResponder else { return }
                uiView.resignFirstResponder()
            }
        }
    }

    final class Coordinator: NSObject, UITextViewDelegate {
        var parent: ComposerTextView
        weak var textView: ComposerUITextView?

        init(_ parent: ComposerTextView) {
            self.parent = parent
        }

        func textViewDidBeginEditing(_ textView: UITextView) {
            if !parent.isFocused {
                DispatchQueue.main.async {
                    if !self.parent.isFocused {
                        self.parent.isFocused = true
                    }
                }
            }
        }

        func textViewDidEndEditing(_ textView: UITextView) {
            if parent.isFocused {
                DispatchQueue.main.async {
                    if self.parent.isFocused {
                        self.parent.isFocused = false
                    }
                }
            }
        }

        func textViewDidChange(_ textView: UITextView) {
            self.textView?.updatePlaceholderVisibility()
            let updated = textView.text ?? ""
            if parent.text != updated {
                parent.text = updated
            }
            textView.invalidateIntrinsicContentSize()
        }
    }
}

/// `UITextView` subclass that owns an aligned placeholder label, native
/// internal insets, and deterministic 1...N line height measurement.
final class ComposerUITextView: UITextView {
    struct MeasuredLayout: Equatable {
        let height: CGFloat
        let shouldScroll: Bool
    }

    private let placeholderLabel: UILabel = {
        let label = UILabel()
        label.textColor = .placeholderText
        label.numberOfLines = 1
        label.lineBreakMode = .byTruncatingTail
        label.isUserInteractionEnabled = false
        label.isAccessibilityElement = false
        return label
    }()

    var placeholder: String = "" {
        didSet {
            placeholderLabel.text = placeholder
            accessibilityPlaceholderHint = placeholder
            setNeedsLayout()
        }
    }

    private var accessibilityPlaceholderHint: String = "" {
        didSet {
            updateAccessibilityHint()
        }
    }

    init(textInsets: UIEdgeInsets = ComposerTextView.defaultInsets) {
        super.init(frame: .zero, textContainer: nil)
        let bodyFont = UIFont.preferredFont(forTextStyle: .body)
        font = bodyFont
        adjustsFontForContentSizeCategory = true
        textColor = .label
        backgroundColor = .clear
        isScrollEnabled = false
        showsHorizontalScrollIndicator = false
        alwaysBounceHorizontal = false
        textContainer.lineFragmentPadding = 0
        textContainerInset = textInsets

        placeholderLabel.font = bodyFont
        placeholderLabel.adjustsFontForContentSizeCategory = true
        addSubview(placeholderLabel)
        updatePlaceholderVisibility()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override var text: String! {
        didSet {
            updatePlaceholderVisibility()
        }
    }

    override var font: UIFont? {
        didSet {
            placeholderLabel.font = font
            setNeedsLayout()
        }
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        let x = textContainerInset.left + textContainer.lineFragmentPadding
        let y = textContainerInset.top
        let availableWidth = max(
            bounds.width - x - textContainerInset.right - textContainer.lineFragmentPadding,
            0
        )
        let lineHeight = ceil((font ?? UIFont.preferredFont(forTextStyle: .body)).lineHeight)
        placeholderLabel.frame = CGRect(x: x, y: y, width: availableWidth, height: lineHeight)
    }

    func updatePlaceholderVisibility() {
        let empty = (text ?? "").isEmpty && markedTextRange == nil
        placeholderLabel.isHidden = !empty
        updateAccessibilityHint()
    }

    func measuredLayout(
        forWidth width: CGFloat,
        minHeight: CGFloat,
        maxLines: Int
    ) -> MeasuredLayout {
        let activeFont = font ?? UIFont.preferredFont(forTextStyle: .body)
        let maxHeight = ceil(
            activeFont.lineHeight * CGFloat(max(maxLines, 1))
                + textContainerInset.top
                + textContainerInset.bottom
        )
        let fitted = sizeThatFits(CGSize(width: max(width, 1), height: .greatestFiniteMagnitude))
        let clampedHeight = min(max(ceil(fitted.height), minHeight), maxHeight)
        let shouldScroll = fitted.height > maxHeight + 0.5
        return MeasuredLayout(height: clampedHeight, shouldScroll: shouldScroll)
    }

    func applyScrollBehavior(shouldScroll: Bool) {
        if isScrollEnabled != shouldScroll {
            isScrollEnabled = shouldScroll
        }
        if !shouldScroll, contentOffset != .zero {
            contentOffset = .zero
        }
    }

    private func updateAccessibilityHint() {
        let empty = (text ?? "").isEmpty
        accessibilityHint = empty ? accessibilityPlaceholderHint : nil
    }
}
