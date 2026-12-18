"""Local, observe-only Yara Gate peer. Run in a trusted venv with yara-gate installed.

Usage: python -I scripts/observe-web.py HOME [--rules PATH]
Use a short, private, disposable Harness home. Start after data/ exists.
Ctrl-C removes this process's socket. If a crash leaves a stale socket,
confirm the old observer has stopped before removing it. Never share a home.

Only new HTML responses (including Google public listings) have source
samples. A source can be observed even when extraction or model delivery
later fails. Structured APIs, cache hits, PDFs and fallback text do not
supply HTML. A successful chat/loop model call contributes fitted search
and fetch tool strings or individual restored passages, never user prompts.
Direct research, /web and /browse are outside this path.

One active scan, eight waiting, 1 MiB each. Full or oversized submissions
are dropped with a warning. Missing peers, timeouts (10 s), revocations and
incomplete scans leave coverage gaps. Only observed inputs have results.
Match hashes to web_observation audit rows. A source-only finding does
not establish model exposure. No text is written by this script.
"""
import argparse
import json
import os
from pathlib import Path
import socket

from yara_gate.scanner import scan_bytes


CHANNELS = {
    "search-html": ("source.html", "agent-document"),
    "fetch-html": ("source.html", "agent-document"),
    "search-listing": ("tool-result.json", "agent-ingest"),
    "cached-passages": ("tool-result.json", "agent-document"),
    "fetched-passages": ("tool-result.json", "agent-document"),
    "restored-passages": ("passage.json", "agent-document"),
}


def observe(stream, rules):
    header = json.loads(stream.readline(128))
    channel = header["channel"]
    name, policy = CHANNELS[channel]
    size = header["bytes"]
    if type(size) is not int or not 0 <= size <= 1_048_576:
        return b"I"
    data = stream.read(size + 1)
    if len(data) != size:
        return b"I"
    result = scan_bytes(data, name=name, policy=policy, rules_dir=rules, timeout_s=5)
    # Only fixed metadata and rule identifiers. Findings can contain source text.
    print(json.dumps({
        "channel": channel, "sha256": result.sha256, "policy": policy,
        "verdict": result.verdict, "detector_sha256": result.detector_sha256,
        "ruleset_sha256": result.ruleset_sha256, "scan_seconds": result.scan_seconds,
        "rules": sorted({finding.rule_id for finding in result.findings}),
    }), flush=True)
    return {"clean": b"C", "advisory": b"A", "block": b"B"}.get(result.verdict, b"I")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("home", type=Path, help="Disposable single-user Harness home")
    parser.add_argument("--rules", type=Path)
    args = parser.parse_args()
    path = args.home / "data" / "web-observer.sock"
    os.umask(0o077)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind(str(path))
        identity = path.lstat()
        try:
            listener.listen(1)
            while True:
                peer, _ = listener.accept()
                with peer:
                    peer.settimeout(5)
                    try:
                        with peer.makefile("rb") as stream:
                            peer.sendall(observe(stream, args.rules))
                    except (OSError, ValueError, KeyError, TypeError):
                        # Closing without a verdict records a coverage gap.
                        continue
        except KeyboardInterrupt:
            pass
        finally:
            if path.exists() and path.lstat().st_ino == identity.st_ino:
                path.unlink()


if __name__ == "__main__":
    main()
