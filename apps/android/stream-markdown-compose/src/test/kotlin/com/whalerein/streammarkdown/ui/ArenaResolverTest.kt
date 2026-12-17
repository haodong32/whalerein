package com.whalerein.streammarkdown.ui

import com.whalerein.streammarkdown.model.MarkdownBlock
import com.whalerein.streammarkdown.model.MarkdownBlockKind
import com.whalerein.streammarkdown.model.MarkdownDocument
import com.whalerein.streammarkdown.model.MarkdownInlineKind
import com.whalerein.streammarkdown.model.MarkdownInlineSpan
import com.whalerein.streammarkdown.model.MarkdownListItem
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

/** Arena resolution: ordering, forward refs, cycles, depth and bad ids. */
class ArenaResolverTest {

    private fun paragraph(text: String) = MarkdownBlockKind.Paragraph(
        inlines = listOf(MarkdownInlineSpan(MarkdownInlineKind.Text(text))),
    )

    private fun quote(vararg children: Int) = MarkdownBlockKind.Quote(
        alert = null,
        childBlockIds = children.toList(),
    )

    @Test
    fun `roots resolve in document order with their children`() {
        val document = MarkdownDocument(
            blocks = listOf(
                MarkdownBlock(1uL, paragraph("first")),
                MarkdownBlock(2uL, quote(0)),
                MarkdownBlock(3uL, paragraph("third")),
            ),
            rootIds = listOf(1, 2),
        )
        val roots = ArenaResolver(document).roots()
        assertEquals(listOf(2uL, 3uL), roots.map { it.block.stableId })
        assertEquals(1, roots[0].children.size)
        assertEquals(1uL, roots[0].children[0].block.stableId)
        assertTrue(roots[1].children.isEmpty())
    }

    @Test
    fun `forward references resolve`() {
        val document = MarkdownDocument(
            blocks = listOf(
                MarkdownBlock(7uL, paragraph("target")),
                MarkdownBlock(8uL, quote(0)),
            ),
            rootIds = listOf(1),
        )
        val roots = ArenaResolver(document).roots()
        assertEquals(8uL, roots.single().block.stableId)
        assertEquals(7uL, roots.single().children.single().block.stableId)
    }

    @Test
    fun `cycles are broken instead of recursing forever`() {
        val document = MarkdownDocument(
            blocks = listOf(
                MarkdownBlock(1uL, quote(1)),
                MarkdownBlock(2uL, quote(0)),
            ),
            rootIds = listOf(0),
        )
        val roots = ArenaResolver(document).roots()
        assertEquals(1, roots.size)
        val child = roots.single().children.single()
        assertEquals(2uL, child.block.stableId)
        assertTrue(child.children.isEmpty(), "self/ancestor reference must be dropped")
    }

    @Test
    fun `depth guard stops deep nesting`() {
        // A chain: 0 -> 1 -> 2 -> 3 -> 4, each a quote of the next.
        val blocks = (0..4).map { index ->
            MarkdownBlock(
                stableId = (index + 1).toULong(),
                kind = if (index < 4) quote(index + 1) else paragraph("leaf"),
            )
        }
        val document = MarkdownDocument(blocks = blocks, rootIds = listOf(0))
        val shallow = ArenaResolver(document, maxDepth = 2).roots().single()
        assertEquals(1uL, shallow.block.stableId)
        assertEquals(2uL, shallow.children.single().block.stableId)
        assertEquals(3uL, shallow.children.single().children.single().block.stableId)
        assertTrue(shallow.children.single().children.single().children.isEmpty())
        assertNull(ArenaResolver(document, maxDepth = 0).resolve(0, depth = 1))
    }

    @Test
    fun `out of range ids are dropped`() {
        val document = MarkdownDocument(
            blocks = listOf(MarkdownBlock(1uL, quote(9, 0))),
            rootIds = listOf(5, 0),
        )
        val roots = ArenaResolver(document).roots()
        assertEquals(1, roots.size)
        assertEquals(1uL, roots.single().block.stableId)
        // Both children are unusable: id 9 is out of range, id 0 is the block
        // itself and is dropped by the cycle guard.
        assertTrue(roots.single().children.isEmpty())
        assertNull(ArenaResolver(document).resolve(42))
    }

    @Test
    fun `list items keep their own child blocks`() {
        val document = MarkdownDocument(
            blocks = listOf(
                MarkdownBlock(
                    stableId = 10uL,
                    kind = MarkdownBlockKind.ListBlock(
                        ordered = true,
                        startIndex = 3,
                        items = listOf(
                            MarkdownListItem(checked = null, childBlockIds = listOf(1)),
                            MarkdownListItem(checked = true, childBlockIds = listOf(2)),
                        ),
                    ),
                ),
                MarkdownBlock(11uL, paragraph("one")),
                MarkdownBlock(12uL, paragraph("two")),
            ),
            rootIds = listOf(0),
        )
        val list = ArenaResolver(document).roots().single()
        assertEquals(2, list.listItems.size)
        assertEquals(3, (list.block.kind as MarkdownBlockKind.ListBlock).startIndex)
        assertEquals(11uL, list.listItems[0].children.single().block.stableId)
        assertEquals(12uL, list.listItems[1].children.single().block.stableId)
        assertEquals(true, list.listItems[1].item.checked)
        assertEquals(2, list.children.size)
    }

    @Test
    fun `child id helper covers every container kind`() {
        assertEquals(listOf(1, 2), ArenaResolver.childIdsOf(quote(1, 2)))
        assertEquals(
            listOf(4, 5),
            ArenaResolver.childIdsOf(
                MarkdownBlockKind.ListBlock(
                    ordered = false,
                    startIndex = 1,
                    items = listOf(
                        MarkdownListItem(checked = null, childBlockIds = listOf(4)),
                        MarkdownListItem(checked = null, childBlockIds = listOf(5)),
                    ),
                ),
            ),
        )
        assertEquals(emptyList<Int>(), ArenaResolver.childIdsOf(paragraph("x")))
    }

    @Test
    fun `empty document has no roots`() {
        assertTrue(ArenaResolver(MarkdownDocument.Empty).isEmpty())
        assertFalse(ArenaResolver(MarkdownDocument(listOf(MarkdownBlock(1uL, paragraph("x"))), listOf(0))).isEmpty())
    }
}
