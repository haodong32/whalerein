//! GitHub alert detection.
//!
//! Alerts are `[!NOTE]`, `[!TIP]`, `[!IMPORTANT]`, `[!WARNING]` and
//! `[!CAUTION]` markers on the first line of a quote. `pulldown-cmark` detects
//! and strips the marker itself when `Options::ENABLE_GFM` is set (the parser
//! enables it only while [`crate::ParseOptions::enable_alerts`] is on), so this
//! module owns the stable mapping into the kernel's [`AlertKind`] plus the
//! quote-level fallback that strips a stray marker when GFM did not classify
//! the quote (for example a marker preceded by unrelated text is *not* an
//! alert on GitHub and must stay literal).

use pulldown_cmark::BlockQuoteKind;

use crate::ir::AlertKind;

/// Map pulldown's block-quote flavour onto the kernel alert kind.
pub(crate) fn alert_from_kind(kind: Option<BlockQuoteKind>) -> Option<AlertKind> {
    kind.map(|kind| match kind {
        BlockQuoteKind::Note => AlertKind::Note,
        BlockQuoteKind::Tip => AlertKind::Tip,
        BlockQuoteKind::Important => AlertKind::Important,
        BlockQuoteKind::Warning => AlertKind::Warning,
        BlockQuoteKind::Caution => AlertKind::Caution,
    })
}

#[cfg(test)]
mod tests {
    use super::alert_from_kind;
    use crate::ir::AlertKind;
    use pulldown_cmark::BlockQuoteKind;

    #[test]
    fn maps_every_alert_flavour() {
        assert_eq!(
            alert_from_kind(Some(BlockQuoteKind::Note)),
            Some(AlertKind::Note)
        );
        assert_eq!(
            alert_from_kind(Some(BlockQuoteKind::Tip)),
            Some(AlertKind::Tip)
        );
        assert_eq!(
            alert_from_kind(Some(BlockQuoteKind::Important)),
            Some(AlertKind::Important)
        );
        assert_eq!(
            alert_from_kind(Some(BlockQuoteKind::Warning)),
            Some(AlertKind::Warning)
        );
        assert_eq!(
            alert_from_kind(Some(BlockQuoteKind::Caution)),
            Some(AlertKind::Caution)
        );
        assert_eq!(alert_from_kind(None), None);
    }
}
