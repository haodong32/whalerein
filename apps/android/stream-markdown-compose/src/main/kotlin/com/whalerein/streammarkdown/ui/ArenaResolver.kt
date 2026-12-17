package com.whalerein.streammarkdown.ui

import com.whalerein.streammarkdown.model.MarkdownBlock
import com.whalerein.streammarkdown.model.MarkdownBlockKind
import com.whalerein.streammarkdown.model.MarkdownDocument
import com.whalerein.streammarkdown.model.MarkdownListItem

/** One list item with its resolved child blocks. */
data class ResolvedListItem(
    val item: MarkdownListItem,
    val children: List<ResolvedBlockNode>,
)

/** One block with its resolved child blocks, ready for recursive rendering. */
data class ResolvedBlockNode(
    val block: MarkdownBlock,
    val children: List<ResolvedBlockNode>,
    val listItems: List<ResolvedListItem> = emptyList(),
)

/**
 * Resolves the flat arena IR into a render tree.
 *
 * The Rust core emits a flat arena and ids may point forward ("every root id /
 * child block id is a valid index, nested containers may appear before
 * nothing in particular"). This resolver:
 * - resolves ids recursively in order, tolerating forward references;
 * - drops out-of-range ids instead of crashing on a malformed document;
 * - breaks cycles with a visited set on the current path;
 * - enforces a maximum depth as a second safety net behind the core's flattening;
 * - never mutates the document, so it is safe to call from composition.
 */
class ArenaResolver(
    private val document: MarkdownDocument,
    private val maxDepth: Int = DEFAULT_MAX_DEPTH,
) {
    /** Resolves the document roots. */
    fun roots(): List<ResolvedBlockNode> = resolveChildren(document.rootIds, depth = 0, path = emptySet())

    /** Resolves a list of child ids at [depth]; exposed for tests and custom slots. */
    fun resolveChildren(
        ids: List<Int>,
        depth: Int = 0,
        path: Set<Int> = emptySet(),
    ): List<ResolvedBlockNode> {
        if (depth > maxDepth) return emptyList()
        return ids.mapNotNull { id -> resolve(id, depth, path) }
    }

    /** Resolves one id, or null when missing, cyclic or too deep. */
    fun resolve(id: Int, depth: Int = 0, path: Set<Int> = emptySet()): ResolvedBlockNode? {
        if (depth > maxDepth) return null
        val block = document.blocks.getOrNull(id) ?: return null
        if (id in path) return null
        val nextPath = path + id
        val kind = block.kind
        if (kind is MarkdownBlockKind.ListBlock) {
            val items = kind.items.map { item ->
                ResolvedListItem(item, resolveChildren(item.childBlockIds, depth + 1, nextPath))
            }
            val children = items.flatMap { it.children }
            return ResolvedBlockNode(block, children, items)
        }
        val children = resolveChildren(childIdsOf(kind), depth + 1, nextPath)
        return ResolvedBlockNode(block, children)
    }

    /** True when the document has no drawable roots. */
    fun isEmpty(): Boolean = document.rootIds.isEmpty() || document.blocks.isEmpty()

    companion object {
        const val DEFAULT_MAX_DEPTH: Int = 32

        /** Child block ids referenced by a container block, in render order. */
        fun childIdsOf(kind: MarkdownBlockKind): List<Int> = when (kind) {
            is MarkdownBlockKind.Quote -> kind.childBlockIds
            is MarkdownBlockKind.Details -> kind.childBlockIds
            is MarkdownBlockKind.FootnoteDefinition -> kind.childBlockIds
            is MarkdownBlockKind.ListBlock -> kind.items.flatMap { it.childBlockIds }
            else -> emptyList()
        }
    }
}
