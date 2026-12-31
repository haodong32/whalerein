// UIKit text input for the composer.
//
// Split from the SwiftUI wrapper in `ComposerTextView.swift` to stay inside the
// 300-line view budget. This file owns the `UITextView` subclass: native
// insets, the aligned placeholder, deterministic 1...N line measurement and the
// hardware-keyboard shortcuts.

import SwiftUI
import UIKit

/// Hardware-keyboard shortcut for the composer text view.
///
/// The resolution rule is a pure function so the two contracts that matter can
/// be unit-tested without a first responder: plain Return still inserts a
/// newline, and `Esc` can never be mapped to the stop/cancel action.
enum ComposerKeyCommand: Equatable {
    case submit
    case escape

    static func resolve(
        input: String,
        modifierFlags: UIKeyModifierFlags
    ) -> ComposerKeyCommand? {
        if input == "\r", modifierFlags == .command { return .submit }
        if input == UIKeyCommand.inputEscape, modifierFlags.isEmpty { return .escape }
        return nil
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

    /// Hardware-keyboard `⌘+Return` handler supplied by the SwiftUI wrapper.
    var onSubmit: (() -> Void)?
    /// Hardware-keyboard `Esc` handler supplied by the SwiftUI wrapper.
    var onEscape: (() -> Void)?
    /// Image-only clipboard paste handler supplied by the SwiftUI wrapper.
    var onPasteImage: ((UIImage) -> Void)?
    /// Reports `(text, UTF-16 cursor offset)` after edits and caret moves.
    var onSelectionChange: ((String, Int) -> Void)?

    /// Hardware-keyboard shortcuts. `canPerformAction(_:withSender:)` disables
    /// both while `markedTextRange != nil` so UIKit yields Return and Escape to
    /// an active Pinyin/CJK IME candidate bar without swallowing them.
    override var keyCommands: [UIKeyCommand]? {
        let submit = UIKeyCommand(
            title: L10n.composerShortcutSubmit.string,
            action: #selector(handleSubmitKeyCommand),
            input: "\r",
            modifierFlags: .command
        )
        submit.wantsPriorityOverSystemBehavior = true
        let escape = UIKeyCommand(
            title: L10n.composerShortcutDismiss.string,
            action: #selector(handleEscapeKeyCommand),
            input: UIKeyCommand.inputEscape,
            modifierFlags: []
        )
        return (super.keyCommands ?? []) + [submit, escape]
    }

    override func canPerformAction(_ action: Selector, withSender sender: Any?) -> Bool {
        if action == #selector(paste(_:)),
           Self.shouldInterceptImagePaste(
               hasImages: UIPasteboard.general.hasImages,
               hasStrings: UIPasteboard.general.hasStrings,
               hasHandler: onPasteImage != nil
           ) {
            return true
        }
        if let decision = shortcutActionAvailability(for: action, isComposing: isComposingText) {
            return decision
        }
        return super.canPerformAction(action, withSender: sender)
    }

    /// A clipboard holding only an image is staged as an attachment instead of
    /// being inserted as text. `hasImages`/`hasStrings` are non-reading probes,
    /// so deciding whether to show the Paste item never raises iOS's paste
    /// banner; only the explicit paste action reads the image.
    static func shouldInterceptImagePaste(
        hasImages: Bool,
        hasStrings: Bool,
        hasHandler: Bool
    ) -> Bool {
        hasHandler && hasImages && !hasStrings
    }

    override func paste(_ sender: Any?) {
        if Self.shouldInterceptImagePaste(
            hasImages: UIPasteboard.general.hasImages,
            hasStrings: UIPasteboard.general.hasStrings,
            hasHandler: onPasteImage != nil
        ), let onPasteImage, let image = UIPasteboard.general.image {
            onPasteImage(image)
            return
        }
        super.paste(sender)
    }

    /// Returns whether a composer shortcut selector is currently enabled, or
    /// `nil` for unrelated responder actions. Returning `false` during IME
    /// composition lets the text input system handle Return and Escape itself.
    func shortcutActionAvailability(for action: Selector, isComposing: Bool) -> Bool? {
        if action == #selector(handleSubmitKeyCommand) || action == #selector(handleEscapeKeyCommand) {
            return !isComposing
        }
        return nil
    }

    @objc func handleSubmitKeyCommand() {
        handleKeyCommand(.submit, isComposing: isComposingText)
    }

    @objc func handleEscapeKeyCommand() {
        handleKeyCommand(.escape, isComposing: isComposingText)
    }

    var isComposingText: Bool { markedTextRange != nil }

    /// Applies one shortcut decision and reports whether it was handled.
    /// Extracted from the responder overrides so tests can exercise the
    /// composition gate without a live IME or keyboard.
    @discardableResult
    func handleKeyCommand(_ command: ComposerKeyCommand, isComposing: Bool) -> Bool {
        // Composition always wins: never submit or dismiss mid-composition.
        guard !isComposing else { return false }
        switch command {
        case .submit:
            guard let onSubmit else { return false }
            onSubmit()
        case .escape:
            // Escape only ends editing. It must never interrupt a running
            // Agent turn; callers cannot route it into a cancel action.
            if let onEscape {
                onEscape()
            } else {
                resignFirstResponder()
            }
        }
        return true
    }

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

    private var appliedHighlightText: String?
    private var appliedHighlightRanges: [NSRange] = []

    /// Applies Core-projected inline command/skill highlights (`tintColor` +
    /// semibold) without disrupting caret placement or default typing styles.
    func applyHighlightedRanges(_ ranges: [NSRange]) {
        guard markedTextRange == nil else { return }
        let current = text ?? ""
        guard current != appliedHighlightText || ranges != appliedHighlightRanges else { return }
        if ranges.isEmpty && appliedHighlightRanges.isEmpty {
            appliedHighlightText = current
            return
        }
        appliedHighlightText = current
        appliedHighlightRanges = ranges

        let baseFont = UIFont.preferredFont(forTextStyle: .body)
        let baseAttributes: [NSAttributedString.Key: Any] = [
            .font: baseFont,
            .foregroundColor: UIColor.label
        ]
        guard !current.isEmpty else {
            typingAttributes = baseAttributes
            return
        }

        let attributed = NSMutableAttributedString(string: current, attributes: baseAttributes)
        if !ranges.isEmpty {
            let tokenAttrs: [NSAttributedString.Key: Any] = [
                .font: UIFont.systemFont(ofSize: baseFont.pointSize, weight: .semibold),
                .foregroundColor: tintColor ?? UIColor.tintColor
            ]
            for range in ranges where range.location >= 0 && range.location + range.length <= attributed.length {
                attributed.addAttributes(tokenAttrs, range: range)
            }
        }

        let savedSelection = selectedRange
        attributedText = attributed
        selectedRange = savedSelection
        typingAttributes = baseAttributes
    }

    private func updateAccessibilityHint() {
        let empty = (text ?? "").isEmpty
        accessibilityHint = empty ? accessibilityPlaceholderHint : nil
    }
}
