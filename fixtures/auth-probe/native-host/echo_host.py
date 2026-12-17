#!/usr/bin/env python3
"""Minimal Chrome Native Messaging echo host for Omasium Phase 3 probes."""
import json
import os
import struct
import sys


def read_message():
    raw_len = sys.stdin.buffer.read(4)
    if len(raw_len) < 4:
        return None
    (msg_len,) = struct.unpack("<I", raw_len)
    if msg_len == 0 or msg_len > 1024 * 1024:
        return None
    data = sys.stdin.buffer.read(msg_len)
    if len(data) < msg_len:
        return None
    return json.loads(data.decode("utf-8"))


def write_message(payload):
    encoded = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    sys.stdout.buffer.write(struct.pack("<I", len(encoded)))
    sys.stdout.buffer.write(encoded)
    sys.stdout.buffer.flush()


def main():
    while True:
        msg = read_message()
        if msg is None:
            break
        write_message(
            {
                "ok": True,
                "host": "com.omasium.auth_probe_echo",
                "protocol": "chrome-native-messaging-v1",
                "pid": os.getpid(),
                "argv": sys.argv[1:],
                "echo": msg,
            }
        )


if __name__ == "__main__":
    main()
