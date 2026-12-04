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
