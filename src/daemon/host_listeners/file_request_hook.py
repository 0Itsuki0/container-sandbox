"""The agent's prompt hook: files the prompt names on the Mac and missing in the container, copied to the same
paths once allowed on the Mac (see file_requests.rs). Always exits 0, so it never blocks a prompt."""

import http.client
import json
import os
import shutil
import subprocess
import sys
import urllib.request

# Prose punctuation a path may be followed by: "see /a/b." names /a/b.
TRAILING_PUNCTUATION = ".,;:)!?"


def absolute_paths_in(prompt):
    """The absolute paths in `prompt`, as terminals type dropped files:
    /a/b, /a/my\\ file, '/a/my file', "/a/my file"."""
    found = []
    i = 0
    while i < len(prompt):
        starts_word = i == 0 or prompt[i - 1].isspace() or prompt[i - 1] in "(["
        if starts_word and prompt[i] in "'\"" and prompt[i + 1 : i + 2] == "/":
            end = prompt.find(prompt[i], i + 1)
            if end != -1:
                found.append(prompt[i + 1 : end])
                i = end + 1
                continue
        if starts_word and prompt[i] == "/":
            path = ""
            while i < len(prompt) and not prompt[i].isspace():
                # A backslash escapes the next character, e.g. a space.
                if prompt[i] == "\\" and i + 1 < len(prompt):
                    i += 1
                path += prompt[i]
                i += 1
            found.append(path)
            continue
        i += 1
    return found


def paths_missing_in_container(prompt):
    """The absolute paths in `prompt` that don't exist in this container. With trailing
    punctuation, both spellings: which one is real is decided on the Mac, by what exists there."""
    missing = set()
    for path in absolute_paths_in(prompt):
        spellings = {path, path.rstrip(TRAILING_PUNCTUATION)}
        spellings = {s for s in spellings if len(s) > 1 and "\n" not in s}
        if spellings and not any(os.path.lexists(s) for s in spellings):
            missing |= spellings
    return sorted(missing)


def main():
    prompt = json.load(sys.stdin).get("prompt", "")
    missing_in_container = paths_missing_in_container(prompt)
    if not missing_in_container:
        return
    request = urllib.request.Request(
        os.environ["CONTAINER_SANDBOX_FILE_REQUESTS"],
        data="\n".join(missing_in_container).encode(),
        headers={"Content-Type": "text/plain; charset=utf-8"},
    )
    # The daemon is on the host, not through the egress proxy.
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(request, timeout=120) as response:
        first_byte = response.read(1)
        if not first_byte:
            return  # denied, or nothing on the Mac
        tar = subprocess.Popen(
            ["sudo", "-n", "tar", "-x", "--no-same-owner", "-C", "/"],
            stdin=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        tar.stdin.write(first_byte)
        shutil.copyfileobj(response, tar.stdin)
        tar.stdin.close()
        tar.wait()


if __name__ == "__main__":
    try:
        main()
    # The failures it can meet: unreadable hook input or env, the daemon unreachable or cut off, tar
    # missing. Reported, not raised: the prompt still goes through. On stderr, as stdout would be
    # added to the prompt.
    except (OSError, ValueError, KeyError, http.client.HTTPException) as error:
        print(f"container-sandbox file requests: {error}", file=sys.stderr)
    sys.exit(0)
