"""Native DSH integration scenarios for support."""


def events(values):
    return [item.get("data", {}).get("event", {}) for item in values]


def text_fields(value):
    if isinstance(value, dict):
        for key, child in value.items():
            if key == "text" and isinstance(child, str):
                yield child
            else:
                yield from text_fields(child)
    elif isinstance(value, list):
        for child in value:
            yield from text_fields(child)


def message_text(message):
    """Plain text of one normalized RFC v1 history message (its text blocks)."""
    text = "".join(
        block["text"] for block in message.get("blocks") or ()
        if block.get("type") == "text" and isinstance(block.get("text"), str)
    )
    if text:
        return text
    return message.get("text", "") if isinstance(message.get("text"), str) else ""
