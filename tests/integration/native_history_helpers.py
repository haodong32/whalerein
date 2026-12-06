"""Bounded source history pages and public continuation traversal."""

from hashlib import sha256

from environment import wait


def wait_for_cached_window(device, host, session, message_ids=()):
    """Watch state can arrive before its encrypted baseline is written."""
    expected = set(message_ids)
    page = None

    def installed():
        nonlocal page
        if not device.cached_recent_history_digest(host, session):
            return False
        page = device.call("session", "history", session, "--cache", "--host", host)
        return page["projection"] and expected <= {message["message_id"] for message in page["messages"]}

    wait(installed, timeout=12)
    return page


def observe_cached_window(device, host, session, message_ids=()):
    """Observe one scoped baseline and retain the typed page after the watcher exits."""
    watch = device.start_watch("session", "watch", session, "--host", host, "--timeout", "20")
    try:
        state = watch.wait_for_baseline(session, host=host)
        page = wait_for_cached_window(device, host, session, message_ids)
        return state, page
    finally:
        watch.close()


def public_history_page(device, session, continuation=None, *, messages=200):
    args = ["session", "history", session, "--max-messages", str(messages), "--max-bytes", "32768"]
    if continuation is not None:
        args.extend(["--continuation", continuation])
    return device.call(*args)


def public_cut_facts(device, session, first, *, messages=200):
    """Follow one public cut, recording only stable identities and text digests."""
    identities = set()
    prompts = set()
    page = first
    for _ in range(512):
        for message in page["messages"]:
            identity = message["message_id"]
            assert identity and identity not in identities
            identities.add(identity)
            if message["role"] == "USER":
                text = "".join(block["text"] for block in message["blocks"] if block["type"] == "text")
                prompts.add(sha256(text.encode()).hexdigest())
        if page["complete"]:
            assert page["continuation"] is None
            return identities, prompts
        token = page["continuation"]
        assert token
        page = public_history_page(device, session, token, messages=messages)
    raise AssertionError("History exceeded the bounded fixture continuation count")
